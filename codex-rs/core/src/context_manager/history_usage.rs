//! Reuse a live usage report only when it describes the same projected input

use super::ContextManager;
use super::estimate_item_token_count_with_audio;
use super::is_instruction_turn_boundary;
use super::is_model_generated_item;
use crate::compact::user_history::QuoteProjection;
use codex_history::ResponseItemEnvelope;
use codex_history::RolloutItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct MeasuredContextUsage {
    model: Arc<CatalogModel>,
    input_item_count: usize,
    quotes: QuoteProjection,
}

impl ContextManager {
    /// Estimate each item as the receiving model will see it, without rewriting
    /// the checkpoint or opening attachments under the session lock. Keep an
    /// entry even when all the audio in a message was rejected.
    pub(crate) fn replacement_costs(
        &self,
        items: &[ResponseItemEnvelope],
        modalities: &[InputModality],
        rejected: &BTreeSet<String>,
    ) -> Vec<i64> {
        let estimate = |entry: &ResponseItemEnvelope| {
            estimate_item_token_count_with_audio(&entry.item, &self.file_audio_durations)
        };
        items
            .iter()
            .map(|entry| {
                if crate::compact_remote_history::has_stable_text_projection(entry) {
                    return estimate(entry);
                }
                let mut projected = vec![entry.clone()];
                super::normalize::strip_unsupported_media(modalities, &mut projected);
                for ids in [self.rejected_audio_file_ids.as_ref(), rejected] {
                    if !ids.is_empty() {
                        super::rejected_audio::project_file_audio(&mut projected, ids);
                    }
                }
                projected.first().map_or(0, estimate)
            })
            .collect()
    }

    pub(crate) fn update_token_info_from_sampling(
        &mut self,
        usage: &TokenUsage,
        model: &Arc<CatalogModel>,
        includes_reasoning: bool,
        input_item_count: usize,
    ) {
        self.update_token_info(
            usage,
            model.usable_context_window(),
            includes_reasoning,
            input_item_count,
        );
        self.measured_context_usage = Some(MeasuredContextUsage {
            model: Arc::clone(model),
            input_item_count,
            quotes: QuoteProjection::Absent,
        });
    }

    pub(crate) fn record_quote_projection(&mut self, projection: QuoteProjection) {
        if let QuoteProjection::Omitted { version } = projection {
            self.reject_user_quotes(version);
        }
        if let Some(receipt) = &mut self.measured_context_usage {
            receipt.quotes = projection;
        }
    }

    pub(crate) fn usage_through_sequence(&self) -> Option<u64> {
        match self.last_server_reported_usage_item_count {
            0 => Some(0),
            n => self.items.get(n - 1)?.metadata.as_ref()?.history_sequence,
        }
    }

    /// Return the latest totals and the position of the measurement they still
    /// carry. Rate limit updates can repeat a count, and discarded responses
    /// add to spending without measuring any more history.
    pub(crate) fn last_usage_report(rollout: &[RolloutItem]) -> Option<(usize, TokenUsageInfo)> {
        let mut counts = rollout
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, item)| {
                let RolloutItem::EventMsg {
                    event: EventMsg::TokenCount(event),
                    ..
                } = item
                else {
                    return None;
                };
                Some((index, event.info.as_ref()?))
            });
        let (mut index, latest) = counts.next()?;
        if usage_sequence(&rollout[index]).is_some() {
            return Some((index, latest.clone()));
        }
        let last = &latest.last_token_usage;
        for (earlier, info) in counts {
            if &info.last_token_usage != last
                || info.last_usage_includes_reasoning != latest.last_usage_includes_reasoning
            {
                break;
            }
            // A discarded response can cost exactly as many tokens as the last
            // sample. Without a new boundary, count the intervening history
            // rather than lose it.
            index = earlier;
            if usage_sequence(&rollout[index]).is_some() {
                break;
            }
        }
        Some((index, latest.clone()))
    }

    /// A retained item without a new measurement doesn't advance the covered
    /// prefix. Fall back to an estimate if replay removed or rewrote the anchor
    /// or left its identity ambiguous.
    pub(crate) fn restore_usage_boundary(&mut self, rollout: &[RolloutItem], count: usize) -> bool {
        let tail = &rollout[count + 1..];
        if tail.iter().any(|item| {
            matches!(
                item,
                RolloutItem::Compacted(_)
                    | RolloutItem::EventMsg {
                        event: EventMsg::ThreadRolledBack(_),
                        ..
                    }
            )
        }) {
            return false;
        }
        if let Some(sequence) = usage_sequence(&rollout[count]) {
            if sequence == 0 {
                self.last_server_reported_usage_item_count = 0;
                return true;
            }
            let mut matches = self.items.iter().enumerate().filter(|(_, item)| {
                item.metadata.as_ref().and_then(|m| m.history_sequence) == Some(sequence)
            });
            let Some((index, _)) = matches.next() else {
                return false;
            };
            if matches.next().is_some() {
                return false;
            }
            self.last_server_reported_usage_item_count = index + 1;
            return true;
        }
        let appended = tail.iter().any(|item| {
            matches!(
                item,
                RolloutItem::ResponseItem(_)
                    | RolloutItem::InterAgentCommunication(_)
                    | RolloutItem::RealtimeItem(_)
            )
        });
        if !appended && self.last_server_reported_usage_item_count == self.items.len() {
            return true;
        }

        // Older rollouts didn't record which prefix the count measured. Prefer
        // the last model output since the previous report. If there wasn't any,
        // match the input instead of an earlier reply so we don't double count
        // that input or omit a later append, e.g., a fork's interruption
        // marker.
        let mut inputs = rollout[..count]
            .iter()
            .rev()
            .take_while(|item| match item {
                RolloutItem::Compacted(_) => false,
                RolloutItem::EventMsg {
                    event: EventMsg::TokenCount(event),
                    ..
                } => event.info.is_none(),
                RolloutItem::EventMsg {
                    event: EventMsg::ThreadRolledBack(_),
                    ..
                } => false,
                _ => true,
            })
            .filter_map(|item| match item {
                RolloutItem::ResponseItem(entry) => Some(entry),
                _ => None,
            });
        let Some(anchor) = inputs
            .clone()
            .find(|entry| is_model_generated_item(&entry.item))
            .or_else(|| inputs.next())
        else {
            return !appended;
        };
        // Replay fills in missing content annotations, even for old text
        // messages without an ID. Apply that same conversion to the anchor
        // alone. Any other content change still invalidates the count.
        let mut projected = None;
        if let codex_protocol::models::ResponseItem::Message {
            internal_chat_message_metadata_passthrough: None,
            ..
        } = &anchor.item
        {
            let mut item = anchor.item.clone();
            if let Some(content) = codex_context_fragments::to_annotated_content(&mut item) {
                codex_context_fragments::set_annotated_content(&mut item, content);
                projected = Some(item);
            }
        }
        let unchanged = |entry: &codex_history::ResponseItemEnvelope| {
            anchor.item == entry.item || projected.as_ref() == Some(&entry.item)
        };
        let same_anchor = |entry: &codex_history::ResponseItemEnvelope| match anchor.id() {
            Some(id) => entry.id() == Some(id),
            None => unchanged(entry),
        };
        if anchor.id().is_none()
            && rollout
                .iter()
                .filter_map(|item| match item {
                    RolloutItem::ResponseItem(entry) if same_anchor(entry) => Some(entry),
                    _ => None,
                })
                .nth(1)
                .is_some()
        {
            return false;
        }
        let mut matches = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, entry)| same_anchor(entry));
        let Some((index, entry)) = matches.next() else {
            return false;
        };
        if matches.next().is_some() || !unchanged(entry) {
            return false;
        }
        self.last_server_reported_usage_item_count = index + 1;
        true
    }

    /// A discarded response costs tokens, but doesn't replace the measurement
    /// of the input we'll reuse. Report the charge separately to contributors.
    pub(crate) fn record_spending_only(
        &mut self,
        usage: &TokenUsage,
        model_context_window: Option<i64>,
    ) -> TokenUsageInfo {
        let info = self.token_info.get_or_insert_with(|| TokenUsageInfo {
            total_token_usage: TokenUsage::default(),
            last_usage_includes_reasoning: None,
            last_token_usage: TokenUsage::default(),
            model_context_window,
        });
        info.total_token_usage.add_assign(usage);
        TokenUsageInfo {
            total_token_usage: info.total_token_usage.clone(),
            last_token_usage: usage.clone(),
            last_usage_includes_reasoning: None,
            model_context_window: model_context_window.or(info.model_context_window),
        }
    }

    /// Before the first receipt in a window, the new input or a switch to a
    /// smaller model can crowd out the quotations. Omit them rather than
    /// compacting again. Never subtract an estimate from a provider count.
    pub(crate) fn compaction_usage(&self) -> (i64, i64) {
        let active = self.get_total_token_usage();
        if active == i64::MAX {
            return (active, active);
        }
        let start = if self.estimated_prefix {
            0
        } else {
            self.last_server_reported_usage_item_count
        };
        let required = self.items[start..]
            .iter()
            .filter(|entry| crate::compact::user_history::is_quote(entry))
            .map(|entry| super::estimate_item_token_count(&entry.item))
            .fold(active, i64::saturating_sub);
        (active, required.max(0))
    }

    pub(crate) fn measured_quote_prefix(&self) -> usize {
        self.measured_context_usage
            .as_ref()
            .filter(|receipt| !matches!(receipt.quotes, QuoteProjection::Omitted { .. }))
            .map_or(0, |receipt| receipt.input_item_count)
    }

    /// A restored receipt doesn't say whether the server counted the quotes.
    /// Reserve space for them again without changing the provider's total or
    /// subtracting an estimate from a measured compaction threshold.
    pub(crate) fn usage_with_quotes(&self, overhead: i64) -> i64 {
        if let Some(receipt) = &self.measured_context_usage {
            let usage = self.usage_with_pending_input(receipt);
            // The receipt includes the previous schema and tool inventory.
            // Reserve growth without assuming savings from smaller definitions.
            return match receipt.quotes {
                QuoteProjection::Included { overhead: old } => {
                    usage.saturating_add(overhead.saturating_sub(old).max(0))
                }
                QuoteProjection::Absent => usage,
                QuoteProjection::Omitted { .. } => i64::MAX,
            };
        }
        let usage = self.get_total_token_usage();
        if self
            .token_info
            .as_ref()
            .is_none_or(|info| info.last_token_usage.input_tokens <= 0)
        {
            return usage;
        }
        self.items
            .iter()
            .filter(|entry| crate::compact::user_history::is_quote(entry))
            .map(|entry| super::estimate_item_token_count(&entry.item))
            .fold(usage, i64::saturating_add)
    }

    /// Returns a live measurement plus unsampled input, and the prefix it covers.
    /// Callers must also verify that their request uses the same history projection.
    pub(crate) fn measured_context_tokens(&self, model: &CatalogModel) -> Option<(i64, usize)> {
        let measured = self.measured_context_usage.as_ref()?;
        let info = self.token_info.as_ref()?;
        let usage = &info.last_token_usage;
        let covered = self.last_server_reported_usage_item_count;
        if measured.model.as_ref() != model
            || info.last_usage_includes_reasoning != Some(true)
            || usage.input_tokens <= 0
            || usage.output_tokens < 0
            || usage.total_tokens < usage.input_tokens.saturating_add(usage.output_tokens)
            || measured.input_item_count == 0
            || measured.input_item_count > covered
            || covered > self.items.len()
            || !has_complete_call_pairs(&self.items[..measured.input_item_count])
            || !has_complete_call_pairs(&self.items)
        {
            return None;
        }
        // The receipt still covers the same raw item boundary. Add back
        // only the optional items the next request may project differently.
        let omitted = if matches!(measured.quotes, QuoteProjection::Omitted { .. }) {
            self.items[..measured.input_item_count]
                .iter()
                .filter(|item| crate::compact::user_history::is_quote(item))
                .map(|item| {
                    estimate_item_token_count_with_audio(&item.item, &self.file_audio_durations)
                })
                .fold(0i64, i64::saturating_add)
        } else {
            0
        };
        Some((
            self.usage_with_pending_input(measured)
                .saturating_add(omitted),
            covered,
        ))
    }

    // A tool hook can add input before the last model output. The usage
    // boundary includes that input even though the provider didn't see it.
    fn usage_with_pending_input(&self, measured: &MeasuredContextUsage) -> i64 {
        self.items
            .get(measured.input_item_count..self.last_server_reported_usage_item_count)
            .unwrap_or_default()
            .iter()
            .filter(|envelope| {
                !is_model_generated_item(&envelope.item)
                    || is_instruction_turn_boundary(envelope)
                    || envelope
                        .metadata
                        .as_ref()
                        .is_some_and(|meta| meta.client_authored)
            })
            .map(|envelope| {
                estimate_item_token_count_with_audio(&envelope.item, &self.file_audio_durations)
            })
            .fold(self.get_total_token_usage(), i64::saturating_add)
    }
}

/// Pair repair must not change either the sampled prefix or the current projection.
/// Keep this conservative check aligned with `normalize`: named external outputs without
/// call IDs and server tool-search results do not require a client call in history.
fn has_complete_call_pairs(items: &[ResponseItemEnvelope]) -> bool {
    let mut calls = BTreeSet::new();
    let mut outputs = BTreeSet::new();
    let mut outputs_requiring_calls = BTreeSet::new();
    for envelope in items {
        let (kind, id, is_call, needs_call) = match &envelope.item {
            ResponseItem::FunctionCall { call_id, .. }
            | ResponseItem::LocalShellCall {
                call_id: Some(call_id),
                ..
            } => ("function", call_id, true, false),
            ResponseItem::FunctionCallOutput {
                call_id: Some(call_id),
                ..
            } => ("function", call_id, false, true),
            ResponseItem::CustomToolCall { call_id, .. } => ("custom", call_id, true, false),
            ResponseItem::CustomToolCallOutput { call_id, .. } => ("custom", call_id, false, true),
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                ..
            } => ("search", call_id, true, false),
            ResponseItem::ToolSearchOutput {
                call_id: Some(call_id),
                execution,
                ..
            } => ("search", call_id, false, execution != "server"),
            _ => continue,
        };
        if is_call {
            calls.insert((kind, id));
        } else {
            outputs.insert((kind, id));
            if needs_call {
                outputs_requiring_calls.insert((kind, id));
            }
        }
    }
    calls.is_subset(&outputs) && outputs_requiring_calls.is_subset(&calls)
}

fn usage_sequence(item: &RolloutItem) -> Option<u64> {
    match item {
        RolloutItem::EventMsg { metadata, .. } => metadata.as_ref()?.usage_through_sequence,
        _ => None,
    }
}
