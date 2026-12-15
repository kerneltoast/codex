//! Captures original user/assistant exchanges and adopts copied context when a worker becomes a root.
//! Inherited history remains excluded for workers; roots also recover it from checkpoints.
//! Oversized originals retain bounded, incomplete excerpts for root review.
//! Checkpoint copies cannot establish original completeness, even when their text is short.

use std::sync::Arc;

use super::ContextManager;
use crate::context::CompactionSummary;
use crate::context::UserGoalUpdate;
use crate::context::has_attributed_user_input;
use crate::context::has_user_provenance;
use crate::context::is_contextual_user_text;
use crate::context::is_guardian_context_message;
use crate::event_mapping::user_message_parts;
use crate::guardian::GUARDIAN_MAX_ROOT_MESSAGE_TOKENS;
use crate::guardian::guardian_truncate_text;
use codex_history::CodexHarnessMetadata;
use codex_history::GuardianHistoryCheckpoint;
use codex_history::ReconciledRetainedContext;
use codex_history::ResponseItemEnvelope;
use codex_history::RetainedContext;
use codex_history::RetainedInputSource;
use codex_history::RetainedUserMessage;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_string::serialized_json_bytes;

/// Checkpoint items may have been shortened while preserving their original metadata.
pub(super) enum RetainedMessageSource {
    Original,
    Checkpoint,
}

impl ContextManager {
    pub(super) fn has_legacy_user_messages(&self) -> bool {
        ReconciledRetainedContext::new(Some(&self.retained_context), std::iter::empty())
            .unmatched_user_messages(self.legacy_user_messages())
            .next()
            .is_some()
    }

    /// Bounded instruction candidates from the legacy backup; their ordering is unknown.
    pub(crate) fn legacy_user_messages(&self) -> impl Iterator<Item = RetainedUserMessage> + '_ {
        self.original_legacy_user_messages().map(|mut message| {
            message.text =
                guardian_truncate_text(&message.text, GUARDIAN_MAX_ROOT_MESSAGE_TOKENS).0;
            message
        })
    }

    pub(crate) fn guardian_user_text(item: &ResponseItem) -> Option<String> {
        if !crate::context::is_user_authorization_message(item) || is_guardian_context_message(item)
        {
            return None;
        }
        let text = user_message_parts(item)?
            .filter_map(|(_, part)| match part {
                ContentItem::InputText { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        if !has_attributed_user_input(item) && is_contextual_user_text(&text) {
            return None;
        }
        Some(text)
    }

    pub(crate) fn guardian_backup(&self) -> impl Iterator<Item = &ResponseItemEnvelope> {
        self.review_history
            .iter()
            .flat_map(|history| history.reviewable_items())
    }

    pub(crate) fn guardian_record_text(item: &ResponseItem) -> Option<String> {
        let parts = user_message_parts(item)?;
        Some(
            parts
                .filter_map(|(_, part)| match part {
                    ContentItem::InputText { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    /// Original legacy candidates for request preparation; storage remains independently bounded.
    pub(crate) fn original_legacy_user_messages(
        &self,
    ) -> impl Iterator<Item = RetainedUserMessage> + '_ {
        self.guardian_history_items()
            .into_iter()
            .flatten()
            .filter_map(move |item| {
                let text = Self::guardian_user_text(item)?;
                Some(RetainedUserMessage {
                    phase: None,
                    origin: codex_history::UserInputOrigin::from_message(item),
                    turn_id: item.turn_id().unwrap_or_default().to_owned(),
                    message_id: item.id().map(|id| id.as_str().to_owned()),
                    text,
                    complete: false,
                })
            })
    }

    pub(crate) fn restore_retained_context(
        &mut self,
        checkpoint: Option<&RetainedContext>,
        original_history: Option<&GuardianHistoryCheckpoint>,
    ) {
        Arc::make_mut(&mut self.retained_context).restore(checkpoint, &self.items);
        let items = Arc::clone(&self.items);
        for envelope in items.iter().filter(|envelope| {
            envelope
                .metadata
                .as_ref()
                .and_then(CodexHarnessMetadata::confirmed_delivery)
                .is_some()
        }) {
            let _ = self.record_retained_message(
                &envelope.item,
                envelope.metadata.as_ref(),
                RetainedMessageSource::Checkpoint,
            );
        }
        if !self.retain_inherited_user_messages {
            return;
        }
        // Workers don't adopt their parents' instructions. A standalone fork
        // needs the inherited questions and replies in their original order.
        let original = original_history.map(|history| history.0.as_slice());
        for source in original.into_iter().chain([items.as_slice()]) {
            if self.retained_context.has_inherited_user_messages() {
                break;
            }
            for envelope in source.iter().filter(|envelope| {
                envelope
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.inherited_user_message)
            }) {
                let captured = self.record_retained_message(
                    &envelope.item,
                    envelope.metadata.as_ref(),
                    RetainedMessageSource::Checkpoint,
                );
                // The worker kept the source on the inherited message, not in
                // its own retained set. Adoption doesn't create a new version
                // or prove the checkpoint copy is complete.
                if let Some(mut adopted) = captured
                    && let Some(source) = envelope
                        .metadata
                        .as_ref()
                        .and_then(|m| m.retained_source.as_ref())
                    && source.id == adopted.id
                {
                    adopted.revision = source.revision.clone();
                    Arc::make_mut(&mut self.retained_context).restore_source_revision(&adopted);
                }
            }
        }
    }

    pub(super) fn retained_direct_delivery(
        &self,
        item: &ResponseItem,
        metadata: Option<&CodexHarnessMetadata>,
    ) -> Option<(RetainedUserMessage, RetainedInputSource)> {
        let ResponseItem::FunctionCallOutput {
            call_id: Some(call_id),
            ..
        } = item
        else {
            return None;
        };
        let (text, incomplete) = metadata?.confirmed_delivery()?;
        let call = self.items.iter().rev().find(|envelope| {
            matches!(&envelope.item, ResponseItem::FunctionCall { call_id: id, .. } if id == call_id)
        })?;
        let source = RetainedInputSource::from(call.metadata.as_ref());
        if source == RetainedInputSource::Inherited && !self.retain_inherited_user_messages {
            return None;
        }
        // The host captured the confirmed text before post-tool hooks. Use the
        // original call's position even when its output is delayed or aborted.
        let mut message = RetainedUserMessage {
            phase: None,
            origin: codex_history::UserInputOrigin::User,
            turn_id: call.item.turn_id().unwrap_or_default().to_owned(),
            message_id: call.item.id().map(|id| id.as_str().to_owned()),
            text: text.to_owned(),
            complete: !incomplete,
        };
        if message.complete
            && let Some(limit) = self.retained_context.elastic_assistant_record_bytes()
            && !serialized_json_bytes(&message).is_ok_and(|bytes| bytes <= limit)
        {
            message.text = String::new();
            message.complete = false;
        }
        Some((message, source))
    }

    pub(super) fn record_retained_message(
        &mut self,
        item: &ResponseItem,
        metadata: Option<&CodexHarnessMetadata>,
        source: RetainedMessageSource,
    ) -> Option<codex_history::RetainedSource> {
        if let Some((message, source)) = self.retained_direct_delivery(item, metadata) {
            Arc::make_mut(&mut self.retained_context).record_assistant_message(
                message,
                source,
                &self.context_ids,
            );
            return None;
        }
        let is_assistant =
            matches!(item, ResponseItem::Message { role, .. } if role == "assistant");
        if metadata.is_some_and(|metadata| metadata.compaction_output)
            || CompactionSummary::is_item(item)
            || (!is_assistant
                && !crate::context::is_user_authorization_message(item)
                && !(item.is_user_message() && metadata.is_some_and(|m| m.accepted_user_media)))
        {
            return None;
        }
        // A new instruction invalidates an outstanding review even when its
        // text can't be admitted into the retained evidence.
        if !is_assistant {
            self.user_message_revision = self.user_message_revision.saturating_add(1);
        }
        let mut captured = None;
        let inherited = metadata.is_some_and(|metadata| metadata.inherited_user_message);
        if (!inherited || self.retain_inherited_user_messages)
            && !is_guardian_context_message(item)
            && let ResponseItem::Message {
                content,
                phase,
                internal_chat_message_metadata_passthrough,
                ..
            } = item
        {
            let mut complete = matches!(source, RetainedMessageSource::Original)
                && (is_assistant
                    || internal_chat_message_metadata_passthrough
                        .as_ref()
                        .and_then(|metadata| metadata.content_item_kinds.as_ref())
                        .is_some_and(|kinds| {
                            kinds.len() == content.len()
                                && kinds.iter().all(|kind| {
                                    kind.0.starts_with("user.")
                                        && kind.0 != UserGoalUpdate::OMITTED_OBJECTIVE_KIND
                                })
                        }));
            complete &= metadata
                .and_then(|metadata| metadata.retained_source.as_ref())
                .is_none_or(|source| source.complete);
            let text = if let Some(goal) = UserGoalUpdate::message_text(item) {
                goal.to_owned()
            } else if !is_assistant && !has_user_provenance(item) {
                complete &= content
                    .iter()
                    .all(|part| matches!(part, ContentItem::InputText { .. }));
                Self::guardian_record_text(item)?
            } else {
                content
                    .iter()
                    .filter_map(|content| match content {
                        ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                            Some(text.as_str())
                        }
                        _ => {
                            complete = false;
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let retain_original = if is_assistant {
                self.retained_context.retains_original_assistant_messages()
            } else {
                self.retained_context.retains_original_user_messages()
            };
            let text = if retain_original {
                // The recorder applies the configured byte limit to the source text.
                text
            } else {
                let (text, truncated) =
                    guardian_truncate_text(&text, GUARDIAN_MAX_ROOT_MESSAGE_TOKENS);
                complete &= !truncated;
                text
            };
            let message = RetainedUserMessage {
                phase: phase.clone(),
                origin: codex_history::UserInputOrigin::from_message(item),
                turn_id: item.turn_id().unwrap_or_default().to_owned(),
                message_id: item.id().map(|id| id.as_str().to_owned()),
                text,
                complete,
            };
            let retained = Arc::make_mut(&mut self.retained_context);
            captured = if is_assistant {
                retained.record_assistant_message(message, metadata.into(), &self.context_ids)
            } else {
                retained.record_user_message(message, metadata.into(), &self.context_ids)
            };
        }
        captured
    }
}
