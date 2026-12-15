//! Replays persisted token usage snapshots when a client attaches to an existing thread.
//!
//! The message processor decides when replay is allowed and preserves JSON-RPC response
//! ordering. This module owns notification construction and the attribution rules that
//! map the latest persisted `TokenCount` back to a v2 turn id.
//!
//! Rollout histories can contain explicit turn ids or generated turn ids. When explicit
//! ids do not match the rebuilt thread, replay falls back to the active turn position at
//! the time the `TokenCount` was persisted so the notification still targets the
//! corresponding rebuilt turn.

use std::sync::Arc;

use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadHistoryBuilder;
use codex_app_server_protocol::ThreadTokenUsage;
use codex_app_server_protocol::ThreadTokenUsageUpdatedNotification;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStatus;
use codex_core::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::protocol::EventMsg;
use codex_rollout::RolloutItem;

use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingMessageSender;

// Cold resume and revert publish usage outside the listener. If a child
// finishes during replay, a live update can reach a subscriber first. Order the
// price read and all its enqueues together so the older price can't land last.
// Don't hold the manager's cost index lock while waiting for the outgoing
// queue.
#[derive(Default)]
struct UsageDelivery(Arc<tokio::sync::Mutex<()>>);

pub(crate) async fn lock_usage_delivery(thread: &CodexThread) -> tokio::sync::OwnedMutexGuard<()> {
    let delivery = thread
        .thread_extension_data()
        .get_or_init(UsageDelivery::default);
    Arc::clone(&delivery.0).lock_owned().await
}

/// Send the recovered snapshot to the new connection on attach, or to every
/// subscriber after a revert replaces the thread for all of them. Going through
/// the event path would save a duplicate count to disk.
pub(super) async fn send_restored_token_usage(
    outgoing: &Arc<OutgoingMessageSender>,
    connections: &[ConnectionId],
    thread_id: ThreadId,
    conversation: &CodexThread,
    token_usage_turn_id: Option<String>,
) {
    if connections.is_empty() {
        return;
    }
    let delivery = lock_usage_delivery(conversation).await;
    let Some(snapshot) = conversation.usage_for_replay(token_usage_turn_id).await else {
        return;
    };
    send_snapshot(
        outgoing,
        connections,
        thread_id,
        conversation,
        snapshot,
        delivery,
    )
    .await;
}

pub(super) async fn send_snapshot(
    outgoing: &Arc<OutgoingMessageSender>,
    connections: &[ConnectionId],
    thread_id: ThreadId,
    conversation: &CodexThread,
    snapshot: codex_core::ThreadUsageSnapshot,
    _delivery: tokio::sync::OwnedMutexGuard<()>,
) {
    // An empty destination list would broadcast to unrelated clients
    if connections.is_empty() {
        return;
    }
    let tree = conversation.api_cost_tree(snapshot.api_cost.clone());
    let Some(token_usage) =
        ThreadTokenUsage::with_api_cost_tree(snapshot.info, snapshot.api_cost, tree)
    else {
        return;
    };
    let notification = ThreadTokenUsageUpdatedNotification {
        thread_id: thread_id.to_string(),
        turn_id: snapshot.turn_id,
        token_usage,
    };
    outgoing
        .send_server_notification_to_connections(
            connections,
            ServerNotification::ThreadTokenUsageUpdated(notification),
        )
        .await;
}

pub(super) fn restored_token_usage_turn_id(
    rollout_items: &[RolloutItem],
    turns: &[Turn],
) -> String {
    latest_token_usage_turn_id_from_rollout_items(rollout_items, turns)
        .unwrap_or_else(|| latest_token_usage_turn_id(turns))
}

/// Identifies the turn that was active when the latest `TokenCount` record appeared.
///
/// The id is preferred when it still appears in the rebuilt thread. The position is a
/// fallback for histories whose implicit turn ids are regenerated during reconstruction.
fn latest_token_usage_turn_id_from_rollout_items(
    rollout_items: &[RolloutItem],
    turns: &[Turn],
) -> Option<String> {
    let token_count_index = rollout_items.iter().rposition(|item| {
        matches!(
            item,
            RolloutItem::EventMsg {
                event: EventMsg::TokenCount(_),
                ..
            }
        )
    })?;
    let mut builder = ThreadHistoryBuilder::new();
    for item in &rollout_items[..token_count_index] {
        builder.handle_rollout_item(item);
    }

    if turns.is_empty() {
        return builder.active_turn_id_if_explicit().or_else(|| {
            // A compaction checkpoint can cut off TurnStarted. Only trust a
            // saved context from the turn that owns this count.
            let start = builder.active_turn_start_index()?;
            let [RolloutItem::Compacted(_), rest @ ..] = &rollout_items[start..token_count_index]
            else {
                return None;
            };
            let context = rest.iter().rev().find_map(|item| match item {
                RolloutItem::TurnContext(context) => Some(context),
                _ => None,
            })?;
            context.turn_id.clone()
        });
    }

    let active_turn_id = builder.active_turn_id()?;
    if turns.iter().any(|turn| turn.id == active_turn_id) {
        Some(active_turn_id.to_string())
    } else {
        builder
            .active_turn_position()
            .and_then(|position| turns.get(position))
            .map(|turn| turn.id.clone())
    }
}

/// Chooses a fallback turn id that should own a replayed token usage update.
///
/// Normal replay derives the owner from the rollout position of the latest
/// `TokenCount` event. This fallback only preserves a stable wire shape for
/// unusual histories where that rollout information cannot be read.
fn latest_token_usage_turn_id(turns: &[Turn]) -> String {
    turns
        .iter()
        .rev()
        .find(|turn| matches!(turn.status, TurnStatus::Completed | TurnStatus::Failed))
        .or_else(|| turns.last())
        .map(|turn| turn.id.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_app_server_protocol::build_turns_from_rollout_items;
    use codex_protocol::protocol::AgentMessageEvent;
    use codex_protocol::protocol::TokenCountEvent;
    use codex_protocol::protocol::UserMessageEvent;
    use pretty_assertions::assert_eq;

    #[test]
    fn replay_attribution_uses_already_loaded_history() {
        let rollout_items = token_usage_history();
        let turns = build_turns_from_rollout_items(&rollout_items);

        assert_eq!(
            latest_token_usage_turn_id_from_rollout_items(&rollout_items, turns.as_slice()),
            Some(turns[0].id.clone())
        );
    }

    #[test]
    fn replay_attribution_falls_back_to_rebuilt_turn_position() {
        let rollout_items = token_usage_history();
        let mut turns = build_turns_from_rollout_items(&rollout_items);
        turns[0].id = "rebuilt-turn-id".to_string();

        assert_eq!(
            latest_token_usage_turn_id_from_rollout_items(&rollout_items, turns.as_slice()),
            Some("rebuilt-turn-id".to_string())
        );
    }

    #[test]
    fn replay_attribution_rejects_suffix_generated_turn_ids() {
        let rollout_items = token_usage_history();

        assert_eq!(
            latest_token_usage_turn_id_from_rollout_items(&rollout_items, /*turns*/ &[]),
            None
        );
    }

    #[test]
    fn replay_attribution_uses_latest_token_count_and_ignores_tail_turn() {
        let mut rollout_items = token_usage_history();
        rollout_items.extend(token_usage_history());
        let turns = build_turns_from_rollout_items(&rollout_items);

        assert_eq!(
            latest_token_usage_turn_id_from_rollout_items(&rollout_items, turns.as_slice()),
            Some(turns[2].id.clone())
        );
    }

    fn token_usage_history() -> Vec<RolloutItem> {
        vec![
            RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "first turn".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
                ..Default::default()
            })),
            RolloutItem::EventMsg(EventMsg::AgentMessage(AgentMessageEvent {
                moderation: None,
                message: "first answer".to_string(),
                phase: None,
                memory_citation: None,
                delivery: None,
                questions: None,
            })),
            RolloutItem::EventMsg(EventMsg::TokenCount(TokenCountEvent {
                info: None,
                rate_limits: None,
            })),
            RolloutItem::EventMsg(EventMsg::UserMessage(UserMessageEvent {
                client_id: None,
                message: "second turn".to_string(),
                images: None,
                local_images: Vec::new(),
                text_elements: Vec::new(),
                ..Default::default()
            })),
        ]
    }
}
