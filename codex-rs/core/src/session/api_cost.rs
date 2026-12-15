//! Restores the durable API cost ledger alongside the session's usage history

use super::session::Session;
use super::turn_context::TurnContext;
use crate::ThreadUsageSnapshot;
use crate::api_cost::ApiCostLedger;
use crate::api_cost::UsageReplay;
use crate::api_cost::linked::CostWatch;
use crate::state::SessionState;
use codex_history::ApiUsageCheckpoint;
use codex_history::CheckpointTurnUsage;
use codex_history::RolloutItem;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageRecord;
use codex_thread_store::CompactedApiQuery;
use std::collections::HashSet;
use tracing::warn;

// Each cost update gets its own marker. A cancelled send can't acknowledge the
// update, and an older send can't acknowledge a newer one.
#[derive(Default)]
pub(super) struct ApiCostUpdate {
    pub(super) announced: std::sync::OnceLock<()>,
}

// An older client could append a background response between capturing and
// writing a checkpoint. File order alone doesn't tell us which total is newer.
fn furthest_cost_record<'a>(
    owner: ThreadId,
    records: impl Iterator<Item = &'a TokenUsageRecord>,
) -> Option<&'a TokenUsageRecord> {
    records
        .filter(|record| record.thread_id == owner)
        .filter_map(|record| record.api_cost.as_ref().map(|cost| (record, &cost.total)))
        .max_by_key(|(record, total)| {
            (
                total.response_count(),
                record.thread_token_usage.total_tokens,
                total.history_incomplete,
            )
        })
        .map(|(record, _)| record)
}

// Old rollouts can have token counts without receipts. Only flag a possible
// pricing gap if the thread added input or output. The first status update on a
// fork can repeat its parent's totals, and a full window used to overwrite the
// total without reporting any usage.
fn has_unrecorded_usage(owner: ThreadId, items: &[RolloutItem]) -> bool {
    let [RolloutItem::SessionMeta(meta), items @ ..] = items else {
        return false;
    };
    if meta.meta.id != owner {
        return false;
    }
    let mut local = meta.meta.forked_from_id.is_none();
    let mut input = 0;
    let mut output = 0;
    for item in items {
        let RolloutItem::EventMsg { event, metadata } = item else {
            continue;
        };
        match event {
            EventMsg::ThreadSettingsApplied(settings) if settings.thread_id.is_some() => {
                local = settings.thread_id == Some(owner);
            }
            EventMsg::TokenCount(count) => {
                let Some(info) = &count.info else { continue };
                let usage = &info.total_token_usage;
                let owned = metadata
                    .as_ref()
                    .and_then(|m| m.usage_replay.as_deref())
                    .map_or(local, |sender| sender.thread_id == owner);
                if owned && (usage.input_tokens > input || usage.output_tokens > output) {
                    return true;
                }
                input = input.max(usage.input_tokens);
                output = output.max(usage.output_tokens);
            }
            _ => {}
        }
    }
    false
}

// Page boundaries don't tell us which turn emitted the count. A fork can even
// show an ancestor's whole turn. Follow the owned suffix already in memory,
// using a receipt only if we haven't got a count to replay.
fn restored_usage_replay(owner: ThreadId, items: &[RolloutItem]) -> (UsageReplay, bool) {
    let [RolloutItem::SessionMeta(meta), items @ ..] = items else {
        return (UsageReplay::Unattributed, false);
    };
    if meta.meta.id != owner || meta.meta.history_mode != ThreadHistoryMode::Paginated {
        return (UsageReplay::Unattributed, false);
    }
    let mut local = meta.meta.forked_from_id.is_none();
    let mut last = None;
    let mut active = None;
    let mut receipt = None;
    let mut count = None;
    let mut rolled_back = false;
    let mut latest = false;
    for (i, item) in items.iter().enumerate() {
        match item {
            RolloutItem::Compacted(checkpoint) => {
                // TurnStarted can precede the checkpoint. The installing turn's
                // context follows any world state, but the last usage receipt
                // can belong to a different turn.
                let mut tail = &items[i + 1..];
                if let [RolloutItem::WorldState(_), rest @ ..] = tail {
                    tail = rest;
                }
                let saved = checkpoint
                    .latest_token_usage_record
                    .as_ref()
                    .filter(|r| r.thread_id == owner);
                let usage = checkpoint
                    .resume_metadata
                    .as_ref()
                    .and_then(|m| m.api_usage.as_deref())
                    .filter(|usage| usage.thread_id == owner);
                local |= saved.is_some() || usage.is_some();
                count = None;
                latest = false;
                last = match tail {
                    [RolloutItem::TurnContext(ctx), ..] if local => {
                        ctx.turn_id.as_deref().filter(|id| !id.trim().is_empty())
                    }
                    _ => None,
                };
                active = last;
                if let Some(usage) = usage {
                    receipt = usage
                        .replay_turn_id
                        .as_deref()
                        .filter(|id| !id.trim().is_empty());
                } else if let Some(saved) = saved
                    && saved.api_cost.is_some()
                    && !saved.turn_id.trim().is_empty()
                {
                    // A manual reset can save the last regular turn's receipt
                    // before reporting the new window. Older checkpoints can
                    // identify that turn independently of the context that
                    // follows the reset.
                    let regular = checkpoint
                        .resume_metadata
                        .as_ref()
                        .filter(|meta| meta.api_usage.is_none())
                        .and_then(|meta| meta.turn_attribution.as_ref());
                    if last == Some(saved.turn_id.as_str())
                        || regular.is_some_and(|turn| turn.turn_id == saved.turn_id)
                    {
                        receipt = Some(&saved.turn_id);
                    }
                }
            }
            RolloutItem::TokenUsageRecord(record)
                if record.thread_id == owner
                    && record.api_cost.is_some()
                    && last == Some(record.turn_id.as_str()) =>
            {
                receipt = last;
            }
            RolloutItem::EventMsg { event, metadata } => match event {
                EventMsg::ThreadSettingsApplied(settings) if settings.thread_id.is_some() => {
                    local = settings.thread_id == Some(owner);
                    if !local {
                        active = None;
                        last = None;
                    }
                }
                EventMsg::TurnStarted(start) => {
                    last = (local && !start.turn_id.trim().is_empty())
                        .then_some(start.turn_id.as_str());
                    active = last;
                }
                EventMsg::TurnComplete(done) if Some(done.turn_id.as_str()) == active => {
                    active = None
                }
                EventMsg::TurnAborted(done)
                    if done.turn_id.is_none() || done.turn_id.as_deref() == active =>
                {
                    active = None
                }
                EventMsg::TokenCount(update) => {
                    if let Some(info) = &update.info {
                        let sender = match metadata.as_ref().and_then(|m| m.usage_replay.as_deref())
                        {
                            Some(target) if target.thread_id == owner => {
                                target.turn_id.as_deref().filter(|id| !id.trim().is_empty())
                            }
                            Some(_) => None,
                            // Only old writers need a positional fallback
                            None => active,
                        };
                        latest = sender.is_some();
                        if let Some(id) = sender {
                            count = Some((id, info));
                        }
                    }
                }
                EventMsg::ThreadRolledBack(event) if event.num_turns > 0 => {
                    // Don't reconstruct discarded turns just to replay a price
                    last = None;
                    active = None;
                    count = None;
                    receipt = None;
                    rolled_back = true;
                }
                _ => {}
            },
            _ => {}
        }
    }
    let replay = if let Some((id, info)) = count {
        UsageReplay::Count(id.to_owned(), info.clone())
    } else if let Some(id) = receipt {
        UsageReplay::Receipt(id.to_owned())
    } else if rolled_back {
        UsageReplay::Invalidated
    } else {
        UsageReplay::Unattributed
    };
    (replay, latest)
}

// Older writers could restart a turn's subtotal when a late response settled
// for another turn. Add each observed delta once, retaining any larger saved
// subtotal that covers receipts we can no longer see.
fn turn_subtotal<'a>(
    owner: ThreadId,
    turn_id: &str,
    seed: Option<&TokenUsage>,
    records: impl Iterator<Item = &'a TokenUsageRecord>,
) -> Option<TokenUsage> {
    let mut subtotal = seed.cloned();
    let mut seen = HashSet::new();
    for record in records {
        if record.thread_id != owner
            || record.turn_id != turn_id
            || !seen.insert(&record.response_id)
        {
            continue;
        }
        let usage = subtotal.get_or_insert_default();
        if let Some(combined) = combine_usage(usage, &record.usage)
            && combined.total_tokens > record.turn_token_usage.total_tokens
            && combined.total_tokens <= record.thread_token_usage.total_tokens
        {
            *usage = combined;
        } else if record.turn_token_usage.total_tokens >= usage.total_tokens {
            *usage = record.turn_token_usage.clone();
        }
    }
    subtotal
}

// Don't let a corrupt field wrap a reconstructed subtotal
fn combine_usage(a: &TokenUsage, b: &TokenUsage) -> Option<TokenUsage> {
    Some(TokenUsage {
        input_tokens: a.input_tokens.checked_add(b.input_tokens)?,
        cached_input_tokens: a.cached_input_tokens.checked_add(b.cached_input_tokens)?,
        cache_write_input_tokens: a
            .cache_write_input_tokens
            .checked_add(b.cache_write_input_tokens)?,
        output_tokens: a.output_tokens.checked_add(b.output_tokens)?,
        reasoning_output_tokens: a
            .reasoning_output_tokens
            .checked_add(b.reasoning_output_tokens)?,
        total_tokens: a.total_tokens.checked_add(b.total_tokens)?,
        ..Default::default()
    })
}

impl Session {
    pub(super) async fn register_api_costs(
        &self,
        parent: Option<crate::api_cost::linked::CostParent>,
    ) {
        let Ok(manager) = self.services.local_agent_runtime.upgrade() else {
            return;
        };
        let own = self.api_token_cost().await;
        let saved = if self.is_resumed
            && let Some(store) = self
                .services
                .thread_store
                .as_any()
                .downcast_ref::<codex_thread_store::LocalThreadStore>()
        {
            store.linked_api_costs(self.thread_id).await
        } else {
            Default::default()
        };
        let watch = self
            .services
            .thread_extension_data
            .get_or_init(CostWatch::default);
        manager
            .api_costs
            .register(self.thread_id, parent, &watch, own, saved);
    }

    pub(super) fn publish_api_cost(&self, record: &TokenUsageRecord) {
        if let Some(receipt) = &record.api_cost
            && let Some(watch) = self.services.thread_extension_data.get::<CostWatch>()
            && let Ok(manager) = self.services.local_agent_runtime.upgrade()
        {
            manager
                .api_costs
                .publish(self.thread_id, &watch, receipt.total.clone());
        }
    }

    pub(crate) async fn linked_cost_update(&self) -> Option<ThreadUsageSnapshot> {
        // A count can be visible in state while the writer is still saving it.
        // Wait for the writer to enqueue the event before the listener checks
        // its queue.
        let _checkpoint = super::thread_settings::acquire_persistence_lock(self).await;
        let state = self.state.lock().await;
        if state.defer_linked_cost {
            return None;
        }
        // Older clients can mistake a price-only update for a zero count
        let UsageReplay::Count(turn_id, info) = &state.usage_replay else {
            return None;
        };
        (!turn_id.trim().is_empty()).then(|| ThreadUsageSnapshot {
            turn_id: turn_id.clone(),
            info: Some(info.clone()),
            api_cost: state.api_cost.total(),
        })
    }

    pub(crate) async fn usage_for_replay(
        &self,
        count_turn_id: Option<String>,
    ) -> Option<ThreadUsageSnapshot> {
        let state = self.state.lock().await;
        let api_cost = state.api_cost.total();
        if state.session_configuration.history_mode == ThreadHistoryMode::Paginated {
            let (turn_id, info) = match &state.usage_replay {
                UsageReplay::Count(id, info) => (id, Some(info.clone())),
                UsageReplay::Receipt(id) => (id, None),
                UsageReplay::Invalidated => return None,
                UsageReplay::Unattributed => {
                    // Preserve ordinary count replay without guessing which
                    // turn to label with the recovered price.
                    return Some(ThreadUsageSnapshot {
                        turn_id: count_turn_id.filter(|id| !id.is_empty())?,
                        info: state.token_info(),
                        api_cost: None,
                    });
                }
            };
            return Some(ThreadUsageSnapshot {
                turn_id: turn_id.clone(),
                info,
                api_cost,
            });
        }
        Some(ThreadUsageSnapshot {
            turn_id: count_turn_id.filter(|id| !id.is_empty())?,
            info: state.token_info(),
            api_cost,
        })
    }

    pub(crate) async fn api_token_cost(&self) -> Option<codex_protocol::ApiTokenCost> {
        self.state.lock().await.api_cost.total()
    }

    // The caller holds the receipt persistence permit and the session lock. The
    // last regular attribution survives a manual reset, so it only owns the
    // checkpoint when the installing and started turn IDs also match.
    pub(super) fn api_usage_checkpoint(
        &self,
        state: &SessionState,
        turn_id: Option<&str>,
    ) -> Box<ApiUsageCheckpoint> {
        let regular_turn = state
            .turn_attribution
            .as_ref()
            .filter(|turn| {
                Some(turn.turn_id.as_str()) == turn_id
                    && state.last_started_turn_id.as_deref() == turn_id
            })
            .map(|turn| CheckpointTurnUsage {
                turn_id: turn.turn_id.clone(),
                usage: state
                    .turn_usage(self.thread_id, &turn.turn_id)
                    .unwrap_or_default(),
            });
        Box::new(ApiUsageCheckpoint {
            thread_id: self.thread_id,
            history_incomplete: state.api_cost.history_incomplete(),
            replay_turn_id: state.usage_replay.turn_id().map(str::to_owned),
            regular_turn,
        })
    }

    pub(super) async fn restore_token_usage(
        &self,
        turn_context: &TurnContext,
        rollout_items: &[RolloutItem],
    ) {
        let info = crate::context_manager::ContextManager::last_usage_report(rollout_items);
        let record = Self::last_token_usage_record_from_rollout(rollout_items);
        let context_records = || {
            rollout_items.iter().filter_map(|item| match item {
                RolloutItem::TokenUsageRecord(record) => Some(record),
                RolloutItem::Compacted(compacted) => compacted.latest_token_usage_record.as_ref(),
                _ => None,
            })
        };
        let visible_cost = furthest_cost_record(self.thread_id, context_records());
        let recovery_id = {
            let state = self.state.lock().await;
            state
                .turn_attribution
                .as_ref()
                .map(|turn| &turn.turn_id)
                .or(state.last_started_turn_id.as_ref())
                .cloned()
        };
        let paginated = match rollout_items {
            [
                RolloutItem::SessionMeta(meta),
                RolloutItem::Compacted(item),
                ..,
            ] if meta.meta.id == self.thread_id
                && meta.meta.history_mode == ThreadHistoryMode::Paginated
                && item.replacement_history.is_some()
                && item.window_number.is_some() =>
            {
                Some(item)
            }
            _ => None,
        };
        let checkpoint = paginated
            .and_then(|item| item.resume_metadata.as_ref())
            .and_then(|m| m.api_usage.as_deref())
            .filter(|saved| saved.thread_id == self.thread_id);
        let repair = visible_cost
            .and_then(|r| r.api_cost.as_ref())
            .is_some_and(|cost| ApiCostLedger::has_legacy_pricing_gap(&cost.total));
        let legacy = checkpoint.is_none()
            && matches!(
                self.history_initialization,
                codex_history::HistoryInitialization::ColdResume
            );
        // A new checkpoint carries the interrupted turn's subtotal even before
        // its first response. Only old checkpoints and price repairs need
        // receipts from outside the visible history.
        let archived = if paginated.is_some()
            && (legacy || repair)
            && let Some(thread) = self.live_thread()
        {
            let query = if repair {
                CompactedApiQuery::Pricing
            } else {
                CompactedApiQuery::Resume
            };
            Box::pin(thread.load_compacted_api_usage(query))
                .await
                .inspect_err(|err| {
                    warn!("retaining saved API cost after failing to read older usage: {err}")
                })
                .ok()
        } else {
            None
        };
        let scan_complete = !repair || paginated.is_none() || archived.is_some();
        let unfinished = if legacy && let Some(scan) = &archived {
            scan.unfinished_turn
        } else {
            // A long legacy archive can exceed the scan limit. The checkpoint
            // can still identify a regular turn whose start isn't in the
            // suffix. A later turn's close won't settle it.
            let crossing = paginated
                .filter(|_| legacy)
                .and_then(|item| item.resume_metadata.as_ref())
                .and_then(|meta| {
                    let id = meta.last_started_turn_id.as_deref()?;
                    // A fork can carry a parent's attribution. Require an owned
                    // receipt in that case. A reset alone isn't evidence of an
                    // unfinished model request.
                    let regular = meta
                        .turn_attribution
                        .as_ref()
                        .is_some_and(|t| t.turn_id == id)
                        && matches!(rollout_items.first(), Some(RolloutItem::SessionMeta(m))
                            if m.meta.forked_from_id.is_none());
                    let owned_receipt = || {
                        context_records().any(|r| r.thread_id == self.thread_id && r.turn_id == id)
                    };
                    (regular || owned_receipt()).then_some(id)
                });
            self.api_cost_history_has_unfinished_turn(crossing, rollout_items)
        };
        let older = archived.map(|a| a.records).unwrap_or_default();
        let usage_records = || older.iter().chain(context_records());
        let api_cost_record =
            furthest_cost_record(self.thread_id, older.iter().chain(visible_cost));
        let covered_tokens =
            api_cost_record.map_or(0, |record| record.thread_token_usage.total_tokens);
        let has_unmetered_usage = usage_records().any(|record| {
            record.thread_id == self.thread_id
                && record.api_cost.is_none()
                && record.usage.total_tokens > 0
                && record.thread_token_usage.total_tokens > covered_tokens
        });
        // A late replay of an older receipt can't lower the thread's cumulative
        // count, even if pricing wasn't enabled for it.
        let record = if let Some(saved) = &record
            && saved.thread_id == self.thread_id
            && let Some(newer) = usage_records()
                .filter(|r| r.thread_id == self.thread_id)
                .max_by_key(|r| r.thread_token_usage.total_tokens)
            && saved.thread_token_usage.total_tokens < newer.thread_token_usage.total_tokens
        {
            Some(newer.clone())
        } else {
            record
        };
        let recovery_usage = recovery_id.as_deref().and_then(|id| {
            if let Some(turn) = checkpoint
                .and_then(|c| c.regular_turn.as_ref())
                .filter(|turn| turn.turn_id == id)
            {
                // The seed covers all receipts through the checkpoint
                let saved = paginated
                    .and_then(|c| c.latest_token_usage_record.as_ref())
                    .filter(|record| record.thread_id == self.thread_id);
                let suffix = rollout_items[2..].iter().filter_map(|item| match item {
                    RolloutItem::TokenUsageRecord(record)
                        if saved.is_none_or(|prior| {
                            prior.response_id != record.response_id
                                && prior.thread_token_usage.total_tokens
                                    < record.thread_token_usage.total_tokens
                        }) =>
                    {
                        Some(record)
                    }
                    _ => None,
                });
                turn_subtotal(self.thread_id, id, Some(&turn.usage), suffix)
            } else {
                turn_subtotal(self.thread_id, id, None, usage_records())
            }
        });
        let (mut replay, latest) = restored_usage_replay(self.thread_id, rollout_items);
        let missing_receipts = api_cost_record.is_none()
            && checkpoint.is_none()
            && record
                .as_ref()
                .is_none_or(|r| r.thread_id != self.thread_id)
            && has_unrecorded_usage(self.thread_id, rollout_items);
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
        // We restored the latest report, which can come from an older turn.
        // Don't attach it to a different turn's notification.
        if let UsageReplay::Count(_, published) = &mut replay {
            if latest && let Some(restored) = state.token_info() {
                *published = restored;
            } else {
                published.model_context_window = turn_context.model_context_window();
            }
        }
        state.usage_replay = replay;
        state.api_cost.restore(
            self.thread_id,
            api_cost_record.or(record.as_ref()),
            usage_records().filter(|_| scan_complete),
        );
        if missing_receipts
            || has_unmetered_usage
            || checkpoint.is_some_and(|saved| saved.history_incomplete)
        {
            // A previous client can add usage after the newest cost checkpoint. A later
            // checkpoint covering those cumulative tokens already carries its own gap status.
            state.api_cost.mark_history_incomplete();
        }
        if unfinished {
            // A process crash can prevent the stream owner from recording its missing bill
            state.api_cost.mark_history_incomplete();
        }
        for record in usage_records().filter(|record| record.thread_id == self.thread_id) {
            state
                .recorded_response_usage
                .insert(record.response_id.clone());
        }
        state.regular_turn_usage = recovery_id.zip(recovery_usage);
        state.latest_token_usage_record = record;
    }

    pub(super) fn api_cost_history_has_unfinished_turn(
        &self,
        crossing: Option<&str>,
        rollout_items: &[RolloutItem],
    ) -> bool {
        let mut owner = None;
        let mut unfinished: HashSet<_> = crossing.into_iter().collect();
        for item in rollout_items {
            match item {
                RolloutItem::SessionMeta(meta) => {
                    // A fork's file can start with its own metadata followed by a copied parent
                    // prefix. Its own settings record establishes where child-owned work begins.
                    owner = (meta.meta.forked_from_id.is_none() || crossing.is_some())
                        .then_some(meta.meta.id);
                }
                RolloutItem::Compacted(item) => {
                    if let Some(saved) = item
                        .resume_metadata
                        .as_ref()
                        .and_then(|m| m.api_usage.as_deref())
                        && saved.thread_id == self.thread_id
                    {
                        owner = Some(self.thread_id);
                        if let Some(turn) = &saved.regular_turn {
                            unfinished.insert(turn.turn_id.as_str());
                        }
                    }
                }
                RolloutItem::EventMsg {
                    event: EventMsg::ThreadSettingsApplied(event),
                    ..
                } => {
                    if let Some(thread_id) = event.thread_id {
                        owner = Some(thread_id);
                    }
                }
                RolloutItem::EventMsg {
                    event: EventMsg::TurnStarted(event),
                    ..
                } if owner == Some(self.thread_id) => {
                    unfinished.insert(event.turn_id.as_str());
                }
                RolloutItem::EventMsg {
                    event: EventMsg::TurnComplete(event),
                    ..
                } if owner == Some(self.thread_id) => {
                    unfinished.remove(event.turn_id.as_str());
                }
                RolloutItem::EventMsg {
                    event: EventMsg::TurnAborted(event),
                    ..
                } if owner == Some(self.thread_id) => {
                    if let Some(turn_id) = &event.turn_id {
                        unfinished.remove(turn_id.as_str());
                    } else {
                        unfinished.clear();
                    }
                }
                _ => {}
            }
        }
        !unfinished.is_empty()
    }
}
