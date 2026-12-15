use super::session::Session;
use super::turn_context::TurnContext;
use codex_history::RolloutItem;

impl Session {
    pub(super) async fn restore_token_usage(
        &self,
        turn_context: &TurnContext,
        rollout_items: &[RolloutItem],
    ) {
        let info = crate::context_manager::ContextManager::last_usage_report(rollout_items);
        let record = Self::last_token_usage_record_from_rollout(rollout_items);
        let mut state = self.state.lock().await;
        if let Some((count_index, mut info)) = info {
            // Don't replace a full-window rejection with a smaller local
            // estimate of the same rejected input on resume. The new model can
            // still have a different window.
            let last = &info.last_token_usage;
            let local_estimate = info.model_context_window != Some(last.total_tokens)
                && info.last_usage_includes_reasoning == Some(true)
                && last.input_tokens == 0
                && last.output_tokens == 0
                && last.total_tokens > 0;
            info.model_context_window = turn_context.model_context_window();
            let checkpoint = rollout_items
                .iter()
                .enumerate()
                .rev()
                .find_map(|(index, item)| {
                    let RolloutItem::Compacted(compacted) = item else {
                        return None;
                    };
                    Some((index, compacted.replacement_history.as_deref()))
                });
            let estimate = if let Some((index, Some(items))) = checkpoint
                && (count_index < index || local_estimate)
                && !items.is_empty()
                && state.history.annotated_items().starts_with(items)
            {
                // The local count can precede or include a later append.
                // Estimate the checkpoint and count the tail exactly once.
                Some(items.len())
            } else if !state
                .history
                .restore_usage_boundary(rollout_items, count_index)
            {
                Some(state.history.annotated_items().len())
            } else {
                None
            };
            if let Some(len) = estimate {
                info.last_token_usage = Default::default();
                info.last_token_usage.total_tokens = state
                    .history
                    .estimate_prefix_tokens(len, &state.session_configuration.base_instructions);
                info.last_usage_includes_reasoning = Some(true);
                state.history.set_estimated_token_info(info, len);
            } else if info.last_usage_includes_reasoning.is_none()
                && info.last_token_usage == Default::default()
            {
                // A discarded response can be the first bill since a checkpoint.
                // The charge doesn't measure any of the restored input.
                state.history.set_token_info_with_boundary(Some(info), 0);
            } else {
                state.set_token_info(Some(info));
            }
        } else {
            // Without a saved count no part of the restored history has a measured token baseline.
            // Include it all when checking the window before the next request.
            state.history.set_token_info_with_boundary(None, 0);
        }
        state.latest_token_usage_record = record;
    }
}
