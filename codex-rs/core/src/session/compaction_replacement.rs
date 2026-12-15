//! Assembles prepared compaction prefixes under the session-state lock.
//! Validation, suffix retention, and window advancement stay atomic with installation.

use super::CompactionPrefix;
use super::turn_context::TurnContext;
use crate::compact;
use crate::compact::CompactedHistoryMetadata;
use crate::context::ContextualUserFragment;
use crate::context::DeveloperInstructions;
use crate::context::world_state::ActiveInputContext;
use crate::context::world_state::WorldStateSnapshot;
use crate::context_manager::ContextManager;
use crate::state::SessionState;
use codex_history::ResponseItemEnvelope;
use codex_login::AuthOwner;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;

pub(crate) struct PrefixCompactionInstallation<'a> {
    pub(crate) prefix: CompactionPrefix,
    pub(crate) message: String,
    pub(crate) replacement_plan: Option<compact::user_history::ReplacementPlan>,
    pub(crate) retained_images: Option<&'a mut usize>,
    pub(crate) clipped_output: Option<crate::compact_remote_history::ClippedToolOutput>,
    pub(crate) prefix_context: Vec<ResponseItem>,
    pub(crate) initial_context: Vec<ResponseItemEnvelope>,
    pub(crate) prepared: bool,
    pub(crate) window_prefix_ids: Vec<&'static str>,
    pub(crate) reset_world_state_sections: Vec<&'static str>,
    pub(crate) model_info: &'a ModelInfo,
    pub(crate) compaction_response_id: String,
    pub(crate) reviewer_compaction_hash: Option<String>,
    pub(crate) turn_context: &'a TurnContext,
    pub(crate) started_item: Option<&'a TurnItem>,
}

pub(super) struct CompactedHistoryReplacement<'a> {
    pub(super) items: Vec<ResponseItemEnvelope>,
    pub(super) world_state_baseline: WorldStateSnapshot,
    pub(super) metadata: CompactedHistoryMetadata,
    pub(super) started_item: Option<(&'a TurnContext, &'a TurnItem)>,
}

impl<'a> PrefixCompactionInstallation<'a> {
    /// The caller holds session state through assembly and history replacement.
    pub(super) fn assemble_replacement(
        self,
        state: &mut SessionState,
        mut items: Vec<ResponseItemEnvelope>,
        mut world_state_baseline: WorldStateSnapshot,
        auth_owner: Option<AuthOwner>,
        rejected_audio: &std::collections::BTreeSet<String>,
    ) -> CodexResult<Option<CompactedHistoryReplacement<'a>>> {
        // A task answer can revoke an earlier instruction even if the tool was
        // interrupted before it published its output in the suffix. Check the
        // acceptance order without reading privileged answer text.
        if state.history.history_version() != self.prefix.generation
            || state.history.annotated_items().len() < self.prefix.len
            || state.history.latest_reply_order() != self.prefix.reply_order
            || auth_owner != self.prefix.auth_owner
        {
            return Ok(None);
        }
        let current = state.history.annotated_items();
        let (replaced, suffix) = current.split_at(self.prefix.len);
        let mut initial_context = self.initial_context;
        // A prepared prefix or a live suffix can refer to short paths from
        // the previous window. A fresh foreground window with no suffix can
        // assign new paths when rebuilding its catalog.
        let mut clipped_output = self.clipped_output;
        if self.prepared || !suffix.is_empty() || clipped_output.is_some() {
            let previous = state.history.world_state_baseline();
            if self.window_prefix_ids.iter().any(|id| {
                world_state_baseline.section(id)
                    != previous.and_then(|baseline| baseline.section(id))
            }) {
                if self.prepared || !suffix.is_empty() {
                    return Ok(None);
                }
                clipped_output = None;
            }
        }
        // Keep freshly rendered cutoff sections unless a later publication changed them.
        // A user-only suffix does not advance state; repeated values still count when published.
        state.history.rebase_compaction_world_state(
            &mut world_state_baseline,
            self.prefix.world_state_revision,
        );
        let active = ActiveInputContext::from_snapshot(&world_state_baseline, current);
        initial_context.extend(active.restore(replaced, &mut items));
        if suffix.iter().any(|envelope| {
            crate::compact_retained_tool_outputs::is_retained_tool_output(envelope)
                || compact::is_real_user_or_agent_message(&envelope.item)
        }) {
            items.extend(initial_context);
        } else {
            items = compact::insert_initial_context_before_last_real_user_or_summary(
                items,
                initial_context,
            );
        }
        items.splice(
            0..0,
            self.prefix_context
                .into_iter()
                .map(ResponseItemEnvelope::new),
        );
        retain_crossing_calls(&mut items, replaced, suffix);
        let before_suffix = items.len();
        let mut retained = suffix
            .iter()
            .filter(|entry| !matches!(entry.item, ResponseItem::Reasoning { .. }))
            .peekable();
        // Frame only the newer conversation, leaving rebuilt context outside the pair.
        let framing = ResolvedModelMessages::from_model(self.model_info)
            .async_compaction_framing()
            .filter(|_| retained.peek().is_some());
        let instruction = |text: &str| {
            let item = ContextualUserFragment::into(DeveloperInstructions::new(text));
            ResponseItemEnvelope::new(item)
        };
        if let Some((before, _)) = framing {
            items.push(instruction(before));
        }
        items.extend(retained.cloned());
        if let Some((_, after)) = framing {
            items.push(instruction(after));
        }
        let suffix_len = items.len() - before_suffix;
        let mut plan = self.replacement_plan;
        let fit = if let Some(history) = &mut plan {
            match history.fit_replacement(
                &state.history,
                &active,
                replaced,
                before_suffix,
                &mut items,
                rejected_audio,
            ) {
                Ok(fit) => {
                    if let Some(images) = self.retained_images {
                        *images = images.saturating_sub(fit.dropped_images);
                    }
                    Some(fit)
                }
                Err(_) if self.prepared => return Ok(None),
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        // Only the actual suffix belongs inside the asynchronous framing. The clipped
        // exchange predates it, and must not displace anything that arrived in flight.
        if let Some(clipped) = clipped_output
            && let Some(pair) = clipped.recover(
                replaced,
                &items,
                self.model_info,
                self.turn_context
                    .config
                    .model_auto_compact_token_limit_scope,
                &state.history.file_audio_durations,
            )
            && plan
                .as_ref()
                .zip(fit.as_ref())
                .is_none_or(|(history, fit)| {
                    history.fits_extra(fit, &state.history, &pair, rejected_audio)
                })
        {
            let start = items.len() - suffix_len;
            items.splice(start..start, pair);
        }
        if let Some(history) = plan {
            history.restore(
                suffix,
                &mut items,
                state.history.latest_reply_order(),
                &state.history.file_audio_durations,
            );
        }
        // Volatile sections must refresh in the new window even if their
        // previous messages and comparison state survived in the suffix.
        for section_id in self.reset_world_state_sections {
            world_state_baseline.remove_section(section_id);
        }
        let (window_number, window_ids) = state.advance_auto_compact_window();
        Ok(Some(CompactedHistoryReplacement {
            items,
            world_state_baseline,
            metadata: CompactedHistoryMetadata {
                message: self.message,
                window_number,
                window_ids,
                compaction_response_id: Some(self.compaction_response_id),
                compaction_model_hash: self.model_info.comp_hash.clone(),
                reviewer_compaction_hash: self.reviewer_compaction_hash,
            },
            started_item: self.started_item.map(|item| (self.turn_context, item)),
        }))
    }
}

pub(super) fn assemble_reset(
    state: &SessionState,
    mut items: Vec<ResponseItemEnvelope>,
    mut world_state_baseline: WorldStateSnapshot,
    input: Option<&ContextManager>,
) -> CodexResult<(Vec<ResponseItemEnvelope>, WorldStateSnapshot)> {
    let current = state.history.annotated_items();

    // A reset doesn't sample the model, but input can still arrive while we
    // render the new context. A rewrite invalidates the snapshot. Carry any
    // appends into the new window instead of discarding them with the prefix.
    let (replaced, suffix) = if let Some(input) = input {
        if input.history_version() != state.history.history_version()
            || input.latest_reply_order() != state.history.latest_reply_order()
            || input.annotated_items().len() > current.len()
        {
            return Err(CodexErr::TurnAborted);
        }
        state
            .history
            .rebase_compaction_world_state(&mut world_state_baseline, input.world_state_revision());
        current.split_at(input.annotated_items().len())
    } else {
        if let Some(previous) = state.history.world_state_baseline() {
            world_state_baseline.retain_input_context(previous);
        }
        (current, &[][..])
    };
    let context = ActiveInputContext::from_snapshot(&world_state_baseline, current)
        .restore(replaced, &mut items);
    if !context.is_empty() {
        items = compact::insert_initial_context_before_last_real_user_or_summary(items, context);
    }
    retain_crossing_calls(&mut items, replaced, suffix);
    items.extend_from_slice(suffix);
    Ok((items, world_state_baseline))
}

fn retain_crossing_calls(
    items: &mut Vec<ResponseItemEnvelope>,
    replaced: &[ResponseItemEnvelope],
    suffix: &[ResponseItemEnvelope],
) {
    // Ordinary sampling drains tools before compaction, but injected output can
    // still complete a call in the replaced prefix. Keep that call so prompt
    // normalization cannot discard the newly arrived output.
    let mut crossing_calls = std::collections::BTreeMap::new();
    for (position, output) in suffix.iter().enumerate() {
        if crate::tools::output_call_id(&output.item).is_none()
            || items
                .iter()
                .chain(&suffix[..position])
                .any(|call| crate::tools::is_matching_tool_output(&call.item, &output.item))
        {
            continue;
        }
        if let Some((index, call)) = replaced
            .iter()
            .enumerate()
            .rev()
            .find(|(_, call)| crate::tools::is_matching_tool_output(&call.item, &output.item))
        {
            crossing_calls.insert(index, call.clone());
        }
    }
    // These calls originally preceded the entire suffix; keep that order
    items.extend(crossing_calls.into_values());
}
