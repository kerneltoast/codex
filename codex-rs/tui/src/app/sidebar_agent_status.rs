//! Retain observed subagent outcomes across later idle/unloaded notifications.
//! Only explicit work starts clear an outcome; idle alone never implies completion.

use super::Overview;
use codex_app_server_protocol::CollabAgentStatus;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::SubAgentActivityKind;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadStatus;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::ThreadId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Starting,
    Running,
    Waiting,
    Idle,
    Completed,
    Stopped,
    Failed,
    Closed,
    Unavailable,
}

impl State {
    pub(super) fn active(self) -> bool {
        matches!(self, Self::Starting | Self::Running | Self::Waiting)
    }

    pub(super) fn supersedes(self, previous: Option<Self>, start_hint: bool) -> bool {
        // A delayed start or observation cannot revive finished/idle work or replace a newer
        // live state. Pending initialization may advance before a direct child event arrives.
        if start_hint && !self.done() && previous.is_some_and(|previous| previous != Self::Starting)
        {
            return false;
        }
        !previous.is_some_and(|previous| {
            (previous.done()
                && (matches!(self, Self::Idle | Self::Unavailable) || start_hint && !self.done()))
                || (matches!(previous, Self::Running | Self::Waiting) && self == Self::Starting)
        })
    }

    pub(super) fn done(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Stopped | Self::Failed | Self::Closed
        )
    }

    pub(super) fn label(self) -> (&'static str, &'static str) {
        match self {
            Self::Starting => ("●", "Starting"),
            Self::Running => ("●", "Running"),
            Self::Waiting => ("●", "Waiting"),
            Self::Idle => ("○", "Idle"),
            Self::Completed => ("○", "Completed"),
            Self::Stopped => ("○", "Stopped"),
            Self::Failed => ("!", "Failed"),
            Self::Closed => ("○", "Closed"),
            Self::Unavailable => ("○", "Unavailable"),
        }
    }
}

pub(super) fn thread_status(status: &ThreadStatus) -> State {
    match status {
        ThreadStatus::Active { active_flags } if !active_flags.is_empty() => State::Waiting,
        ThreadStatus::Active { .. } => State::Running,
        ThreadStatus::Idle => State::Idle,
        ThreadStatus::SystemError => State::Failed,
        ThreadStatus::NotLoaded => State::Unavailable,
    }
}

// Thread status can become idle before the child reports the outcome. Keep the
// turn ID across both events. New activity without an ID and a gap in the
// stream cannot be attributed to the last known turn.
pub(super) enum TurnObservation {
    Identified(String),
    Unidentified,
    Gap,
}

impl Overview {
    pub(super) fn observe_liveness(&mut self, id: ThreadId, state: State) {
        if !state.active() {
            return;
        }
        let previous = self.states.get(&id).copied().or_else(|| {
            self.recent_status
                .iter()
                .find(|(child, _)| *child == id)
                .map(|(_, state)| *state)
        });
        // A fresh Idle snapshot establishes inactivity, not which turn ended.
        // Once a second turn may have run, wait for a child turn ID before
        // attributing a delayed result from the parent.
        match self.turns.get_mut(&id) {
            Some(turn) if !previous.is_some_and(State::active) => *turn = TurnObservation::Gap,
            Some(_) => {}
            None => {
                self.turns.insert(id, TurnObservation::Unidentified);
            }
        }
    }
}

pub(super) fn observe(
    event: &ServerNotification,
    overview: &mut Overview,
    primary: Option<ThreadId>,
    mut observe_status: impl FnMut(ThreadId, State),
) -> (bool, bool) {
    let item = match event {
        ServerNotification::ItemStarted(e) => Some(&e.item.payload),
        ServerNotification::ItemCompleted(e) => Some(&e.item.payload),
        _ => None,
    };
    let mut changed = false;
    let mut reconcile = false;
    let mut update = |raw: &str, state: State, start_hint: bool, direct: bool| {
        let Ok(id) = ThreadId::from_string(raw) else {
            return;
        };
        let member = overview.members.contains(&id);
        if !member && (!direct || primary.is_none_or(|root| root == id)) {
            return;
        }
        let turn = overview.turns.get(&id);
        if matches!(turn, Some(TurnObservation::Gap)) && (!direct || start_hint) {
            // A parent result can predate the gap, but it may also be the only
            // sign a child has finished since discovery. Recheck a running
            // child without attributing the result to its turn.
            reconcile |= !direct
                && !state.active()
                && overview.states.get(&id).is_some_and(|old| old.active());
            return;
        }
        if let ServerNotification::TurnCompleted(e) = event
            && let Some(TurnObservation::Identified(current)) = turn
            && *current != e.turn.id
        {
            return;
        }
        if !direct && !state.active() {
            // The modern completion ID names the child turn. The enclosing
            // notification names the parent's turn, and a legacy tool result
            // can be a snapshot from before the child started more work.
            let terminal = match item {
                Some(ThreadItemPayload::SubAgentActivity {
                    id,
                    kind: SubAgentActivityKind::Completed,
                    ..
                }) => id.strip_prefix("subagent-completed-"),
                _ => None,
            };
            match (turn, terminal) {
                (Some(TurnObservation::Identified(current)), Some(ended)) => {
                    if current != ended {
                        return;
                    }
                }
                (Some(_), _)
                    if start_hint || overview.states.get(&id).is_some_and(|old| old.active()) =>
                {
                    reconcile |= overview.states.get(&id).is_some_and(|old| old.active());
                    return;
                }
                _ => {}
            }
        }
        if direct && !start_hint {
            match event {
                ServerNotification::TurnStarted(e) => {
                    overview
                        .turns
                        .insert(id, TurnObservation::Identified(e.turn.id.clone()));
                }
                ServerNotification::TurnCompleted(e) => {
                    overview
                        .turns
                        .insert(id, TurnObservation::Identified(e.turn.id.clone()));
                }
                _ => overview.observe_liveness(id, state),
            }
        }
        if !member {
            overview.remember_unconfirmed_status(id, state, start_hint);
            observe_status(id, state);
            return;
        }
        if !state.supersedes(overview.states.get(&id).copied(), start_hint) {
            return;
        }
        observe_status(id, state);
        overview.discovered_inactive.remove(&id);
        changed |= overview.states.insert(id, state) != Some(state);
    };
    match event {
        ServerNotification::ThreadStarted(e) => {
            update(
                &e.thread.id,
                thread_status(&e.thread.status),
                /*start_hint*/ true,
                /*direct*/ true,
            )
        }
        ServerNotification::ThreadStatusChanged(e) => {
            update(
                &e.thread_id,
                thread_status(&e.status),
                /*start_hint*/ false,
                /*direct*/ true,
            )
        }
        ServerNotification::ThreadClosed(e) => {
            update(
                &e.thread_id,
                State::Unavailable,
                /*start_hint*/ false,
                /*direct*/ true,
            )
        }
        ServerNotification::ThreadArchived(e) => {
            update(
                &e.thread_id,
                State::Unavailable,
                /*start_hint*/ false,
                /*direct*/ true,
            )
        }
        ServerNotification::ThreadDeleted(e) => {
            update(
                &e.thread_id,
                State::Unavailable,
                /*start_hint*/ false,
                /*direct*/ true,
            )
        }
        ServerNotification::TurnStarted(e) => {
            update(
                &e.thread_id,
                State::Running,
                /*start_hint*/ false,
                /*direct*/ true,
            )
        }
        ServerNotification::TurnCompleted(e) => update(
            &e.thread_id,
            match e.turn.status {
                TurnStatus::Completed => State::Completed,
                TurnStatus::Interrupted => State::Stopped,
                TurnStatus::Failed => State::Failed,
                TurnStatus::InProgress => State::Running,
            },
            /*start_hint*/ false,
            /*direct*/ true,
        ),
        _ => {}
    }
    if let Some(item) = item {
        visit_item(item, |id, state, start_hint| {
            update(id, state, start_hint, /*direct*/ false)
        });
    }
    // An interrupt item acknowledges the request, not a child outcome
    if let Some(ThreadItemPayload::SubAgentActivity {
        kind: SubAgentActivityKind::Interrupted,
        agent_thread_id,
        ..
    }) = item
        && let Ok(id) = ThreadId::from_string(agent_thread_id)
        && overview.states.get(&id).is_some_and(|state| state.active())
    {
        reconcile = true;
    }
    (changed, reconcile)
}

pub(super) fn visit_item(item: &ThreadItemPayload, mut update: impl FnMut(&str, State, bool)) {
    match item {
        ThreadItemPayload::SubAgentActivity {
            agent_thread_id,
            kind,
            ..
        } => match kind {
            SubAgentActivityKind::Started => {
                update(agent_thread_id, State::Running, /*start_hint*/ true)
            }
            SubAgentActivityKind::Completed => {
                update(agent_thread_id, State::Completed, /*start_hint*/ false)
            }
            // Neither delivery nor an accepted interrupt establishes liveness
            SubAgentActivityKind::Interacted | SubAgentActivityKind::Interrupted => {}
        },
        ThreadItemPayload::CollabAgentToolCall { agents_states, .. } => {
            // Even a tool that starts work reports a snapshot taken before its completion
            // arrives. Treat active snapshots as hints so newer child state wins.
            for (id, state) in agents_states {
                update(
                    id,
                    match state.status {
                        CollabAgentStatus::PendingInit => State::Starting,
                        CollabAgentStatus::Running => State::Running,
                        CollabAgentStatus::Interrupted => State::Stopped,
                        CollabAgentStatus::Completed => State::Completed,
                        CollabAgentStatus::Errored => State::Failed,
                        CollabAgentStatus::Shutdown => State::Closed,
                        CollabAgentStatus::NotFound => State::Unavailable,
                    },
                    /*start_hint*/ true,
                );
            }
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "sidebar_agent_status_tests.rs"]
mod tests;
