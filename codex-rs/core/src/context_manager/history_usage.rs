//! Reuse a live usage report only when it describes the same projected input

use super::ContextManager;
use super::is_model_generated_item;
use codex_history::RolloutItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageInfo;

impl ContextManager {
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
}

fn usage_sequence(item: &RolloutItem) -> Option<u64> {
    match item {
        RolloutItem::EventMsg { metadata, .. } => metadata.as_ref()?.usage_through_sequence,
        _ => None,
    }
}
