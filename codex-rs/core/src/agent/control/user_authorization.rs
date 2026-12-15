//! Projects bounded retained root evidence for worker reviewers.
//! Retained root instructions stay authoritative while old checkpoints use legacy review.
//! Selects recent user and assistant evidence together by source order.
//! Explicit assistant commentary is excluded; confirmed messaging survives compaction.
//! Projection omissions keep missing authorization and assistant context explicit.
//! Retained-history reconciliation owns recovery order and missing-instruction provenance.
//! Known positions preserve host order, not delivery order or inferred question-answer pairs.
//! Unmatched legacy instructions supplement retained facts without claiming a known ordering.
//! Optional handoff filtering narrows assistant context using surviving calls as relevance boundaries.
//! Handoff projection preserves saved heartbeat instructions and the active turn's skills.

use std::borrow::Cow;

use super::LocalAgentControl;
use crate::codex_thread::GuardianRootMessage;
use crate::codex_thread::GuardianRootSnapshot;
use crate::compact::is_summary_message;
use crate::context::ContextualUserFragment;
use crate::context::UserGoalUpdate;
use crate::context::has_attributed_user_input;
use crate::context::is_contextual_user_text;
use crate::context_manager::ContextManager;
use codex_guardian_context::ContextBudgeting;
use codex_guardian_context::PreparedRootCandidates;
use codex_guardian_context::RootAssistantCandidate;
use codex_guardian_context::RootAssistantContent;
use codex_guardian_context::RootConversationCandidates;
use codex_guardian_context::RootDeliveredMessage;
use codex_guardian_context::RootMessageCandidate;
use codex_guardian_context::RootRetainedAssistant;
use codex_history::ReconciledRetainedContext;
use codex_history::RetainedContextEntry;
use codex_history::RetainedContextOrder;
use codex_history::RetainedUserMessage;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::MultiAgentVersion;

fn matches_original_text(item: &ResponseItem, text: &str, complete: bool) -> bool {
    if !has_attributed_user_input(item) {
        return false;
    }
    // A fixed review can store a bounded rendering of either the
    // newline-separated record or the undelimited display text.
    let matches = |original: String| {
        original == text
            || (!complete
                && crate::guardian::guardian_truncate_text(
                    &original,
                    crate::guardian::GUARDIAN_MAX_ROOT_MESSAGE_TOKENS,
                )
                .0 == text)
    };
    ContextManager::guardian_record_text(item).is_some_and(matches)
        || ContextManager::guardian_user_text(item).is_some_and(matches)
}

impl ContextManager {
    pub(super) fn guardian_root_candidates(
        &self,
        budgeting: ContextBudgeting,
    ) -> PreparedRootCandidates {
        let root_history = self;
        // Join calls to host-confirmed outputs in this snapshot. Older outputs without
        // captured text cannot establish what was sent, including after a hook rewrite.
        let mut missing_delivered_context = false;
        let delivered_candidates = root_history
            .annotated_items()
            .iter()
            .rev()
            .filter_map(|envelope| {
                let ResponseItem::FunctionCallOutput {
                    call_id: Some(call_id),
                    ..
                } = &envelope.item
                else {
                    return None;
                };
                let (text, incomplete) = envelope.metadata.as_ref()?.confirmed_delivery()?;
                missing_delivered_context |= incomplete;
                (!incomplete).then_some(RootDeliveredMessage { call_id, text })
            })
            .collect::<Vec<_>>();
        let retained_context = budgeting.retained_message_view(root_history.retained_context());
        let reconciled = ReconciledRetainedContext::new(
            Some(&retained_context),
            root_history
                .annotated_items()
                .iter()
                .filter_map(|envelope| {
                    if envelope
                        .metadata
                        .as_ref()
                        .is_some_and(|m| m.compaction_output)
                    {
                        return None;
                    }
                    let item = &envelope.item;
                    let text = Self::guardian_user_text(item)?;
                    let order = envelope
                        .metadata
                        .as_ref()
                        .filter(|metadata| !metadata.inherited_user_message)
                        .and_then(|metadata| metadata.user_input_order);
                    Some((
                        order,
                        RetainedUserMessage {
                            phase: None,
                            origin: codex_history::UserInputOrigin::from_message(item),
                            turn_id: item.turn_id().unwrap_or_default().to_owned(),
                            message_id: item.id().map(|id| id.as_str().to_owned()),
                            text,
                            complete: false,
                        },
                    ))
                }),
        );
        let mut missing_root_instructions = reconciled.missing_user_messages;
        let user_candidates = reconciled
            .ordered_entries()
            .filter_map(|(order, entry)| match entry {
                RetainedContextEntry::UserMessage(message) => {
                    let source = std::cell::LazyCell::new(|| retained_context.source(entry));
                    let text = if message.text.is_empty() && !message.complete {
                        if retained_context.has_conflicting_source(message) {
                            missing_root_instructions = true;
                            return None;
                        }
                        // A Fixed view can omit an Elastic record even when the
                        // original no longer needs a backup.
                        let original = source
                            .as_ref()
                            .and_then(|source| {
                                root_history.retained_context().user_text_at(order, source)
                            })
                            .map(str::to_owned)
                            .or_else(|| {
                                Self::guardian_user_excerpt(
                                    message,
                                    order,
                                    source.as_ref().map(|s| &s.revision),
                                    root_history.guardian_backup(),
                                    root_history.annotated_items(),
                                )
                                .ok()
                                .flatten()
                            });
                        let Some(text) = original else {
                            missing_root_instructions = true;
                            return None;
                        };
                        Cow::Owned(text)
                    } else {
                        Cow::Borrowed(message.text.as_str())
                    };
                    let is_goal_update = UserGoalUpdate::matches_text(&text);
                    missing_root_instructions |= is_goal_update && !message.complete;

                    // A retained copy doesn't carry its original annotations.
                    // Don't promote a harness fragment based on a reused ID.
                    if !is_goal_update
                        && (is_contextual_user_text(&text)
                            || !message.complete && is_summary_message(&text))
                        && !root_history
                            .annotated_items()
                            .iter()
                            .chain(root_history.guardian_backup())
                            .any(|entry| {
                                Self::guardian_source_matches(
                                    entry,
                                    message,
                                    order,
                                    source.as_ref().map(|s| &s.revision),
                                ) && matches_original_text(&entry.item, &text, message.complete)
                            })
                    {
                        missing_root_instructions = true;
                        return None;
                    }
                    Some(RootMessageCandidate {
                        order: Some(order),
                        message: GuardianRootMessage::User(text.into_owned()),
                    })
                }
                RetainedContextEntry::VerifiedAnswer(answer) => Some(RootMessageCandidate {
                    order: Some(order),
                    message: GuardianRootMessage::UserInput(
                        codex_guardian_context::render_original_verified_answer(answer),
                    ),
                }),
                RetainedContextEntry::AssistantMessage(_) => None,
            })
            .collect::<Vec<_>>();
        let original_missing_root_instructions = missing_root_instructions;
        let retained_user_sources = reconciled
            .ordered_entries()
            .filter_map(|(_, entry)| match entry {
                RetainedContextEntry::UserMessage(message) => Some(message.clone()),
                RetainedContextEntry::AssistantMessage(_)
                | RetainedContextEntry::VerifiedAnswer(_) => None,
            })
            .collect();
        let assistant_candidates = root_history
            .annotated_items()
            .iter()
            .filter(|envelope| {
                !envelope
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.compaction_output)
            })
            .filter_map(|envelope| {
                let content = match &envelope.item {
                    ResponseItem::FunctionCall { call_id, .. } => {
                        RootAssistantContent::DeliveredCall {
                            call_id: call_id.clone(),
                        }
                    }
                    ResponseItem::Message {
                        role,
                        content,
                        phase,
                        ..
                    } if role == "assistant" && *phase != Some(MessagePhase::Commentary) => {
                        RootAssistantContent::Text(content)
                    }
                    _ => return None,
                };
                Some(RootAssistantCandidate {
                    message_id: envelope.item.id().map(|id| id.as_str().to_owned()),
                    order: envelope
                        .metadata
                        .as_ref()
                        .filter(|metadata| !metadata.inherited_user_message)
                        .and_then(|metadata| metadata.user_input_order)
                        .map(RetainedContextOrder::Local),
                    content,
                })
            })
            .collect::<Vec<_>>();
        let retained_assistant_candidates = reconciled
            .ordered_entries()
            .filter_map(|(order, entry)| {
                let RetainedContextEntry::AssistantMessage(message) = entry else {
                    return None;
                };
                let standalone_eligible = !(message.phase == Some(MessagePhase::Commentary)
                    || message.message_id.as_deref().is_some_and(|id| {
                        root_history
                            .raw_items()
                            .chain(root_history.guardian_history_items().into_iter().flatten())
                            .any(|item| {
                                matches!(item, ResponseItem::Message {
                                id: Some(source_id), phase: Some(MessagePhase::Commentary), ..
                            } if source_id.as_str() == id)
                            })
                    }));
                Some(RootRetainedAssistant {
                    order,
                    message,
                    standalone_eligible,
                })
            })
            .collect::<Vec<_>>();
        let request_candidates = RootConversationCandidates {
            user_messages: user_candidates,
            assistant_messages: assistant_candidates,
            retained_assistants: retained_assistant_candidates,
            delivered_messages: delivered_candidates,
            retained_user_sources,
            latest_user_turn_id: reconciled.latest_user_turn_id.clone(),
            missing_root_instructions: original_missing_root_instructions,
            missing_assistant_context: missing_delivered_context
                || retained_context.has_omitted_assistant_messages(),
            missing_verified_answers: !retained_context.verified_answers_complete(),
        };
        codex_guardian_context::prepare_root_candidates(
            &request_candidates,
            root_history.original_legacy_user_messages(),
            budgeting,
        )
    }
}

impl LocalAgentControl {
    /// Returns bounded root conversation and authorization state for a MultiAgent V2 worker.
    pub(crate) async fn root_user_authorization(
        &self,
        thread_id: ThreadId,
    ) -> Option<GuardianRootSnapshot> {
        let root_thread_id = self
            .runtime
            .registry
            .agent_id_for_path(&AgentPath::root())?;
        if root_thread_id == thread_id {
            return None;
        }
        let manager = self.runtime.upgrade().ok()?;
        let root_thread = manager.get_thread(root_thread_id).await.ok()?;
        if !root_thread
            .multi_agent_version()
            .is_some_and(MultiAgentVersion::uses_v2_runtime)
        {
            return None;
        }

        let worker_path = root_thread
            .enabled(codex_features::Feature::GuardianRootHandoffContext)
            .then(|| {
                self.runtime
                    .registry
                    .agent_metadata_for_thread(thread_id)?
                    .agent_path
            })
            .flatten();
        Some(
            root_thread
                .local_guardian_snapshot(worker_path.as_ref())
                .await,
        )
    }
}
