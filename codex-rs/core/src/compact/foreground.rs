//! Freeze the local writer's input and derive the replacement from that same
//! history. A retry can omit optional quotations and indexes or shed audio that
//! was already heard, but it can't move the installation boundary.

use std::sync::Arc;

use super::COMPACT_USER_MESSAGE_MAX_TOKENS;
use super::is_real_user_or_agent_message;
use super::retained_local_messages;
use super::summary::ChildCompactionBudget;
use super::summary::RestoredContext;
use super::summary::SummaryRequest;
use super::summary::build_summary_prompt;
use super::user_history;
use crate::Prompt;
use crate::compact_pending_input::PendingInput;
use crate::compact_remote_v2::RetainedImageBudget;
use crate::compact_remote_v2::build_structured_compacted_history;
use crate::context::BaseInstructionsFragment;
use crate::context::CompactionSummary;
use crate::context::world_state::ActiveInputContext;
use crate::context::world_state::WorldState;
use crate::context_manager::ContextManager;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;

pub(super) struct LocalSummary {
    pub(super) request: SummaryRequest,
    pub(super) prompt: Arc<Prompt>,
    metadata: Vec<Option<CodexHarnessMetadata>>,
    budget_audio: bool,
    audio_retries: usize,
}

impl LocalSummary {
    pub(super) async fn prepare(
        sess: &Session,
        step_context: &StepContext,
        world_state: &WorldState,
        history: &mut ContextManager,
        budget: Option<ChildCompactionBudget>,
    ) -> Self {
        let turn_context = &step_context.turn;
        let mut summary_request = SummaryRequest::for_turn(turn_context, budget)
            .with_restored_context(RestoredContext::from_world_state(world_state));
        summary_request.capture_source_boundary(history);
        let tools_in_history = history.has_tool_declarations();
        let base_instructions = if tools_in_history
            || history
                .raw_items()
                .any(|item| BaseInstructionsFragment::text_from_item(item).is_some())
        {
            // Incremental windows already carry the instructions in history
            BaseInstructions {
                text: String::new(),
                provenance: None,
            }
        } else {
            sess.get_prompt_base_instructions().await
        };
        let mut prompt = build_summary_prompt(
            Vec::new(),
            step_context,
            base_instructions,
            step_context.incremental_tools_feature().is_some() && tools_in_history,
        );
        let source_budget = if summary_request.has_user_history(history.annotated_items()) {
            crate::compact_remote_history::local_instruction_budget(
                &summary_request,
                history,
                step_context,
                &prompt,
            )
        } else {
            None
        };
        summary_request = summary_request.with_history(history.annotated_items());

        let budget_audio = crate::compact_audio::applies(
            turn_context,
            &turn_context.model_info().input_modalities,
        );
        let mut turn_input = history
            .clone()
            .for_prompt_annotated(
                &turn_context.model_info().input_modalities,
                sess.services.image_store.as_ref(),
            )
            .await;
        if budget_audio {
            crate::compact_audio::trim_request(&mut turn_input, &history.file_audio_durations);
        }
        let (mut turn_input, mut metadata): (Vec<_>, Vec<_>) = turn_input
            .into_iter()
            .map(|entry| (entry.item, entry.metadata))
            .unzip();
        sess.services
            .executed_tool_calls
            .attach_to_compaction_prompt(&mut turn_input);
        summary_request.push_instruction(&mut turn_input, &metadata, source_budget);
        metadata.push(None);
        prompt.input = turn_input;
        Self {
            request: summary_request,
            prompt: Arc::new(prompt),
            metadata,
            budget_audio,
            audio_retries: 0,
        }
    }

    pub(super) fn retry_audio(&mut self, error: &CodexErrorDetails, turn_start: u64) -> bool {
        self.budget_audio
            && crate::compact_audio::retry_compaction(
                error,
                &mut self.audio_retries,
                turn_start,
                &mut Arc::make_mut(&mut self.prompt).input,
                &mut self.metadata,
            )
    }

    pub(super) fn omit_optional_context(&mut self) -> bool {
        let input = &mut Arc::make_mut(&mut self.prompt).input;
        let omitted = user_history::omit_from_request(input, &mut self.metadata);
        if !self.request.disable_reuse() && !omitted {
            return false;
        }
        let Some(instruction) = input.last_mut() else {
            return false;
        };
        *instruction = self.request.instruction();
        true
    }
}

pub(super) fn replacement(
    sess: &Session,
    history: &ContextManager,
    summary: ResponseItem,
    custom: bool,
    budget: Option<ChildCompactionBudget>,
) -> Vec<ResponseItemEnvelope> {
    if custom {
        if let Some(budget) = budget {
            crate::compact_remote_v2::build_capped_child_history(
                &ActiveInputContext::from_history(history),
                history.annotated_items(),
                summary,
                budget,
                COMPACT_USER_MESSAGE_MAX_TOKENS,
                &history.file_audio_durations,
                |item| {
                    !CompactionSummary::is_item(&item.item)
                        && (item.is_always_retained()
                            || matches!(&item.item, ResponseItem::Message { role, .. } if role == "user")
                                && is_real_user_or_agent_message(&item.item))
                },
            )
        } else {
            build_local_replacement_history(history, summary)
        }
    } else {
        build_structured_compacted_history(
            &ActiveInputContext::from_history(history),
            history.annotated_items(),
            summary,
            ResponseItemEnvelope::is_always_retained,
            Some(COMPACT_USER_MESSAGE_MAX_TOKENS),
            budget,
            if sess.enabled(codex_features::Feature::CompactionImageBudget) {
                RetainedImageBudget::Enabled
            } else {
                RetainedImageBudget::Disabled
            },
            &history.file_audio_durations,
        )
        .0
    }
}

fn build_local_replacement_history(
    history: &ContextManager,
    summary: ResponseItem,
) -> Vec<ResponseItemEnvelope> {
    let items = history.annotated_items();
    let mut remaining = COMPACT_USER_MESSAGE_MAX_TOKENS;
    let pending =
        PendingInput::reserve(items, false, &mut remaining, &history.file_audio_durations);
    let selected = retained_local_messages(
        items,
        remaining,
        &history.file_audio_durations,
        Some(&pending),
    );
    pending.finish(
        &ActiveInputContext::from_history(history),
        items,
        selected,
        summary,
    )
}
