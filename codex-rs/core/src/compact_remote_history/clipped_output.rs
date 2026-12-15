use super::CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE;
use super::FunctionCallOutputBody;
use crate::compact_remote_v2::RETAINED_MESSAGE_TOKEN_BUDGET;
use crate::context_manager::estimate_item_token_count_with_audio;
use crate::session::FileAudioDurations;
use crate::tools::is_matching_tool_output;
use codex_history::ResponseItemEnvelope;
use codex_protocol::config_types::AutoCompactTokenLimitScope;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_utils_string::truncate_middle_with_marker;

/// Identifies an actual fit rewrite, not a notice that a tool could have printed
pub(crate) struct ClippedToolOutput {
    pub(super) sequence: u64,
    pub(super) non_history_tokens: i64,
}

impl ClippedToolOutput {
    /// The compactor couldn't see the complete result. Return the original exchange only if
    /// regular inference hasn't seen it either and no other item needs to be displaced.
    pub(crate) fn recover(
        self,
        prefix: &[ResponseItemEnvelope],
        replacement: &[ResponseItemEnvelope],
        model: &ModelInfo,
        scope: AutoCompactTokenLimitScope,
        audio_durations: &FileAudioDurations,
    ) -> Option<[ResponseItemEnvelope; 2]> {
        let [earlier @ .., call, output] = prefix else {
            return None;
        };
        // A new window can move the tool inventory and base instructions out of
        // history. The old prompt's overhead no longer applies after that change.
        let has_declarations = |items: &[ResponseItemEnvelope]| {
            items
                .iter()
                .any(|item| matches!(item.item, ResponseItem::AdditionalTools { .. }))
        };
        if has_declarations(prefix) != has_declarations(replacement) {
            return None;
        }
        let id = crate::tools::output_call_id(&output.item)?;
        if id.is_empty()
            || !matches!(
                call.item,
                ResponseItem::FunctionCall { .. } | ResponseItem::CustomToolCall { .. }
            )
            || !is_matching_tool_output(&call.item, &output.item)
            || !has_stable_text_projection(output)
            || earlier.iter().chain(replacement).any(|item| {
                crate::tools::input_call_id(&item.item) == Some(id)
                    || crate::tools::output_call_id(&item.item) == Some(id)
            })
        {
            return None;
        }
        let sequence = |item: &ResponseItemEnvelope| {
            item.metadata
                .as_ref()
                .filter(|meta| {
                    !meta.client_authored
                        && !meta.additional_context_tool_output
                        && !meta.inherited_user_message
                        && meta.retain_across_windows.is_none()
                        && meta.retain_in_children.is_none()
                })?
                .history_sequence
        };
        let sampled = crate::context_manager::sampled_through(prefix)
            .max(crate::context_manager::sampled_through(replacement));
        let call_sequence = sequence(call)?;
        if sampled == 0
            || call_sequence <= sampled
            || call_sequence >= self.sequence
            || sequence(output)? != self.sequence
        {
            return None;
        }

        // Charge the complete new window, including later arrivals and rebuilt context.
        // The retained-message allowance isn't a limit on the generated summary.
        let mut window = model.usable_context_window()?;
        if scope == AutoCompactTokenLimitScope::Total
            && let Some(trigger) = model.auto_compact_token_limit()
        {
            window = window.min(trigger);
        }
        let mut retained = 0i64;
        let mut total = self.non_history_tokens;
        for item in replacement.iter().chain([call, output]) {
            let cost = estimate_item_token_count_with_audio(&item.item, audio_durations);
            total = total.saturating_add(cost);
            if !item
                .metadata
                .as_ref()
                .is_some_and(|meta| meta.compaction_output)
            {
                retained = retained.saturating_add(cost);
            }
            if total >= window || retained > RETAINED_MESSAGE_TOKEN_BUDGET as i64 {
                return None;
            }
        }
        Some([call.clone(), output.clone()])
    }
}

pub(crate) fn has_stable_text_projection(envelope: &ResponseItemEnvelope) -> bool {
    match &envelope.item {
        ResponseItem::Message { content, .. } => content.iter().all(|part| {
            matches!(
                part,
                ContentItem::InputText { .. } | ContentItem::OutputText { .. }
            )
        }),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => match &output.body {
            FunctionCallOutputBody::Text(_) => true,
            FunctionCallOutputBody::ContentItems(parts) => parts
                .iter()
                .all(|part| matches!(part, FunctionCallOutputContentItem::InputText { .. })),
        },
        ResponseItem::ImageGenerationCall { .. } | ResponseItem::Other => false,
        _ => true,
    }
}

pub(super) fn body(output: &FunctionCallOutputPayload, max_bytes: usize) -> FunctionCallOutputBody {
    let status = match output.success {
        Some(true) => "; tool reported success",
        Some(false) => "; tool reported failure",
        None => "",
    };
    let has_non_text = match &output.body {
        FunctionCallOutputBody::Text(_) => false,
        FunctionCallOutputBody::ContentItems(parts) => parts
            .iter()
            .any(|part| !matches!(part, FunctionCallOutputContentItem::InputText { .. })),
    };
    let non_text = if has_non_text {
        "; non-text content omitted"
    } else {
        ""
    };
    let marker =
        format!("\n[... middle of tool output omitted for compaction{status}{non_text} ...]\n");
    let text = output.body.to_text().unwrap_or_default();
    if !has_non_text && text.len() <= max_bytes {
        output.body.clone()
    } else if max_bytes > marker.len() && !text.is_empty() {
        // If only media caused the overflow, retain all text and still disclose its omission
        let text = if text.len().saturating_add(marker.len()) <= max_bytes {
            format!("{text}{marker}")
        } else if has_non_text && text.len() <= max_bytes {
            // The text alone fits, but the removed media still needs a visible notice
            let content_budget = max_bytes - marker.len();
            let head = content_budget / 2;
            let prefix_end = text.floor_char_boundary(head);
            let suffix_start = text.ceil_char_boundary(text.len() - (content_budget - head));
            format!("{}{marker}{}", &text[..prefix_end], &text[suffix_start..])
        } else {
            truncate_middle_with_marker(&text, max_bytes, &marker)
        };
        FunctionCallOutputBody::Text(text)
    } else {
        // A protected prefix may already exceed the window. Keep the smallest truthful
        // notice and let the existing bounded compaction fallback make forward progress.
        FunctionCallOutputBody::Text(format!(
            "{CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE}{status}{non_text}"
        ))
    }
}
