use std::collections::BTreeMap;

use crate::compact_remote_v2::should_retain_client_item;
use crate::context::ContextualUserFragment;
use crate::context::ImageResizeNotice;
use crate::context_manager::ContextManager;
use crate::context_manager::estimate_item_token_count_with_audio;
use crate::session::FileAudioDurations;
use crate::session::turn_context::TurnContext;
use crate::tools::is_matching_tool_output;
use codex_history::CodexHarnessMetadata;
use codex_history::ResponseItemEnvelope;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::CatalogModel;
use codex_tools::ToolSpec;

mod budget;
mod clipped_output;

pub(crate) use budget::HistoryFit;
use budget::PromptBudget;
pub(crate) use budget::local_instruction_budget;
pub(crate) use budget::measured_text_usage;
pub(crate) use budget::prepare_summary_request;
pub(crate) use budget::prompt_tool_token_count;
pub(crate) use clipped_output::ClippedToolOutput;
pub(crate) use clipped_output::has_stable_text_projection;

const CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE: &str = "Tool output omitted for compaction";

pub(crate) struct HistoryItemGroup<'a> {
    pub(crate) source_position: usize,
    pub(crate) source: &'a ResponseItemEnvelope,
    pub(crate) attached_notice: Option<&'a ResponseItemEnvelope>,
    pub(crate) tool_call: Option<&'a ResponseItemEnvelope>,
}

impl HistoryItemGroup<'_> {
    pub(crate) fn keep(
        &self,
        selected: &mut BTreeMap<usize, ResponseItemEnvelope>,
        source: ResponseItemEnvelope,
    ) {
        if let Some(call) = self.tool_call {
            selected.insert(self.source_position - 1, call.clone());
        }
        selected.insert(self.source_position, source);
        if let Some(notice) = self.attached_notice {
            selected.insert(self.source_position + 1, notice.clone());
        }
    }

    pub(crate) fn estimated_token_count(&self, audio_durations: &FileAudioDurations) -> i128 {
        self.tool_call
            .into_iter()
            .chain(std::iter::once(self.source))
            .chain(self.attached_notice)
            .map(|item| i128::from(estimate_item_token_count_with_audio(item, audio_durations)))
            .fold(0, i128::saturating_add)
    }
}

pub(crate) fn newest_history_item_groups(
    mut items: &[ResponseItemEnvelope],
    is_pinned: fn(&ResponseItemEnvelope) -> bool,
) -> impl Iterator<Item = HistoryItemGroup<'_>> {
    std::iter::from_fn(move || {
        let (last, preceding) = items.split_last()?;
        let (source, attached_notice, rest) = match preceding.split_last() {
            Some((source, rest)) if is_attached_notice(source, last) => (source, Some(last), rest),
            _ => (last, None, preceding),
        };
        let source_position = rest.len();
        // Injection requires explicitly retained exchanges to be adjacent in the request.
        let (tool_call, rest) = match rest.split_last() {
            Some((call, rest))
                if is_pinned(source)
                    && is_pinned(call)
                    && is_matching_tool_output(&call.item, &source.item) =>
            {
                (Some(call), rest)
            }
            _ => (None, rest),
        };
        items = rest;
        Some(HistoryItemGroup {
            source_position,
            source,
            attached_notice,
            tool_call,
        })
    })
}

fn is_attached_notice(source: &ResponseItemEnvelope, notice: &ResponseItemEnvelope) -> bool {
    let can_have_resize_notice = match &source.item {
        ResponseItem::Message { role, .. } => role == "user",
        ResponseItem::FunctionCallOutput { .. } | ResponseItem::CustomToolCallOutput { .. } => true,
        _ => false,
    };
    // A client may send the same text as a resize notice with its own policy.
    if !can_have_resize_notice
        || notice.metadata.as_ref().is_some_and(|metadata| {
            metadata.client_authored || metadata.retain_across_windows.is_some()
        })
    {
        return false;
    }
    matches!(
        &notice.item,
        ResponseItem::Message { role, content, .. }
            if role == "developer"
                && matches!(
                    content.as_slice(),
                    [ContentItem::InputText { text }]
                        if ImageResizeNotice::matches_text(text)
                )
    )
}

pub(crate) fn trim_function_call_history_to_fit_context_window(
    history: &mut ContextManager,
    turn_context: &TurnContext,
    context_window: Option<i64>,
    base_instructions: &BaseInstructions,
    prompt_tools: &[ToolSpec],
    model_info: &CatalogModel,
    summary_instruction: &ResponseItem,
) -> HistoryFit {
    let Some(context_window) = context_window else {
        if history.suppress_user_quotes() {
            history.omit_user_quotes();
        }
        return HistoryFit::default();
    };
    let mut budget = PromptBudget::measure(
        history,
        turn_context,
        context_window,
        base_instructions,
        prompt_tools,
        model_info,
        summary_instruction,
    );
    // With a measured prefix the quote-free request might already fit.
    // Don't spend uncertain savings on another index or clip a tool result
    // unless the provider actually rejects the smaller request.
    if (budget.initial_tokens > i128::from(context_window) || history.suppress_user_quotes())
        && budget.omit_quotes(history)
        && budget.initial_tokens > i128::from(context_window)
    {
        let mut fit = budget.fit(0, budget.initial_tokens, None);
        fit.deferred = Some(Box::new(budget));
        return fit;
    }
    let (fit, selected) = fit_outputs(
        history.annotated_items(),
        &history.file_audio_durations,
        turn_context,
        &budget,
    );
    if let Some((&retained_len, _)) = selected.first_key_value() {
        let mut items = history.annotated_items()[..retained_len].to_vec();
        items.extend(selected.into_values());
        history.replace_annotated(items);
    }
    fit
}

impl HistoryFit {
    pub(crate) fn deferred(&self) -> bool {
        self.deferred.is_some()
    }

    /// Only a stable text projection can have a measured prefix. Reuse the
    /// exact request that failed instead of recapturing live session state.
    pub(crate) fn refit(
        &mut self,
        input: &mut Vec<ResponseItem>,
        metadata: &mut Vec<Option<CodexHarnessMetadata>>,
        turn: &TurnContext,
    ) -> bool {
        let Some(budget) = self.deferred.take() else {
            return false;
        };
        if input.len() != metadata.len() {
            return false;
        }
        let mut items: Vec<_> = input
            .drain(..)
            .zip(metadata.drain(..))
            .map(|(item, metadata)| ResponseItemEnvelope { item, metadata })
            .collect();
        let (fit, selected) = fit_outputs(&items, &FileAudioDurations::default(), turn, &budget);
        let smaller = fit.trimmed.0 > 0;
        if let Some((&retained_len, _)) = selected.first_key_value() {
            items.truncate(retained_len);
            items.extend(selected.into_values());
        }
        for entry in items {
            input.push(entry.item);
            metadata.push(entry.metadata);
        }
        *self = fit;
        smaller
    }
}

fn fit_outputs(
    original_items: &[ResponseItemEnvelope],
    audio_durations: &FileAudioDurations,
    turn_context: &TurnContext,
    budget: &PromptBudget,
) -> (HistoryFit, BTreeMap<usize, ResponseItemEnvelope>) {
    let context_window = budget.context_window;
    let mut estimated_tokens = budget.initial_tokens;
    if i64::try_from(estimated_tokens).unwrap_or(i64::MAX) <= context_window {
        return (budget.fit(0, estimated_tokens, None), BTreeMap::new());
    }
    let mut selected = BTreeMap::new();
    let mut rewritten_outputs = 0;
    let mut clipped_output = None;
    let sampled = crate::context_manager::sampled_through(original_items);
    for group in
        newest_history_item_groups(original_items, ResponseItemEnvelope::is_always_retained)
    {
        if i64::try_from(estimated_tokens).unwrap_or(i64::MAX) <= context_window {
            break;
        }
        if should_retain_client_item(group.source, &turn_context.config.features)
            || budget.protects(&group, sampled)
        {
            break;
        }
        let original_group_tokens = group.estimated_token_count(audio_durations);
        let original_source_tokens = i128::from(estimate_item_token_count_with_audio(
            &group.source.item,
            audio_durations,
        ));
        let retained_call_tokens = group.tool_call.map_or(0, |call| {
            i128::from(estimate_item_token_count_with_audio(
                &call.item,
                audio_durations,
            ))
        });
        let other_tokens = estimated_tokens.saturating_sub(original_group_tokens);
        let available_tokens = i128::from(context_window)
            .saturating_sub(other_tokens)
            .saturating_sub(retained_call_tokens)
            .max(0);
        let Some(rewritten_item) =
            rewritten_output_for_context_window(group.source, available_tokens)
        else {
            break;
        };
        let rewritten_tokens = i128::from(estimate_item_token_count_with_audio(
            &rewritten_item.item,
            audio_durations,
        ));
        if rewritten_tokens >= original_source_tokens {
            // Parallel results can end with a tiny result that is already smaller than a
            // notice. Keep its entire group and continue to an earlier eligible output.
            group.keep(&mut selected, group.source.clone());
            continue;
        }
        estimated_tokens = other_tokens
            .saturating_add(retained_call_tokens)
            .saturating_add(rewritten_tokens);
        if let Some(call) = group.tool_call {
            selected.insert(group.source_position - 1, call.clone());
        }
        if group.source_position + 1 == original_items.len() {
            clipped_output = budget.clipped_output(&group);
        }
        selected.insert(group.source_position, rewritten_item);
        rewritten_outputs += 1;
    }

    if rewritten_outputs == 0 {
        selected.clear();
    }
    (
        budget.fit(rewritten_outputs, estimated_tokens, clipped_output),
        selected,
    )
}

fn rewritten_output_for_context_window(
    envelope: &ResponseItemEnvelope,
    max_tokens: i128,
) -> Option<ResponseItemEnvelope> {
    let max_bytes = usize::try_from(max_tokens.max(0).saturating_mul(4)).unwrap_or(usize::MAX);
    let item = match &envelope.item {
        ResponseItem::FunctionCallOutput {
            id,
            call_id,
            name,
            namespace,
            output,
            internal_chat_message_metadata_passthrough: metadata,
        } => ResponseItem::FunctionCallOutput {
            id: id.clone(),
            call_id: call_id.clone(),
            name: name.clone(),
            namespace: namespace.clone(),
            output: truncated_output_payload(
                output,
                max_bytes
                    .saturating_sub(call_id.as_deref().unwrap_or_default().len())
                    .saturating_sub(name.as_deref().unwrap_or_default().len())
                    .saturating_sub(namespace.as_deref().unwrap_or_default().len()),
            ),
            internal_chat_message_metadata_passthrough: metadata.clone(),
        },
        ResponseItem::CustomToolCallOutput {
            id,
            call_id,
            name,
            output,
            internal_chat_message_metadata_passthrough: metadata,
        } => ResponseItem::CustomToolCallOutput {
            id: id.clone(),
            call_id: call_id.clone(),
            name: name.clone(),
            output: truncated_output_payload(
                output,
                max_bytes
                    .saturating_sub(call_id.len())
                    .saturating_sub(name.as_deref().unwrap_or_default().len()),
            ),
            internal_chat_message_metadata_passthrough: metadata.clone(),
        },
        ResponseItem::ToolSearchOutput {
            id,
            call_id,
            status,
            execution,
            internal_chat_message_metadata_passthrough: metadata,
            ..
        } => ResponseItem::ToolSearchOutput {
            id: id.clone(),
            call_id: call_id.clone(),
            status: status.clone(),
            execution: execution.clone(),
            tools: Vec::new(),
            internal_chat_message_metadata_passthrough: metadata.clone(),
        },
        _ => return None,
    };
    Some(ResponseItemEnvelope {
        item,
        metadata: envelope.metadata.clone(),
    })
}

fn truncated_output_payload(
    output: &FunctionCallOutputPayload,
    max_bytes: usize,
) -> FunctionCallOutputPayload {
    FunctionCallOutputPayload {
        body: clipped_output::body(output, max_bytes),
        success: output.success,
    }
}

#[cfg(test)]
#[path = "compact_remote_history_tests.rs"]
mod metadata_tests;
