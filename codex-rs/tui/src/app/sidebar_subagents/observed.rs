//! Tracks live subagent settings and event ordering for active and parked roots

use super::*;
use codex_protocol::openai_models::ReasoningEffort;

pub(super) const RECENT_UNCONFIRMED_STATUS_LIMIT: usize = 128;

/// The thread's last observed configured model and reasoning effort
#[derive(Clone, Default, PartialEq)]
pub(in crate::app) struct AgentSettings {
    pub(in crate::app) model: Option<String>,
    pub(in crate::app) effort: Option<ReasoningEffort>,
}

impl Overview {
    pub(in crate::app) fn observe_parked_event(
        &mut self,
        root: ThreadId,
        event: &ServerNotification,
        navigation: &mut AgentNavigationState,
    ) {
        let mut settings_update = None;
        match event {
            ServerNotification::ThreadStarted(event) => {
                if let Ok(child) = ThreadId::from_string(&event.thread.id)
                    && child != root
                {
                    if self.confirmed_members.contains(&child) {
                        let settings = AgentSettings {
                            model: event.thread.model.clone(),
                            effort: event.thread.reasoning_effort.clone(),
                        };
                        if let Some(previous) = self.settings.get(&child) {
                            // A live settings update can precede this startup snapshot
                            navigation.needs_discovery |= previous != &settings;
                        } else {
                            settings_update = Some((child, settings));
                        }
                    } else if let Some(parent) =
                        crate::app::loaded_threads::thread_spawn_parent_thread_id(
                            &event.thread.source,
                        )
                        && parent != root
                        && self.nested_parent_candidates.len() < RECENT_UNCONFIRMED_STATUS_LIMIT
                    {
                        self.nested_parent_candidates.insert(parent);
                    }
                }
            }
            ServerNotification::ThreadSettingsUpdated(event) => {
                if let Ok(child) = ThreadId::from_string(&event.thread_id)
                    && child != root
                {
                    settings_update = Some((
                        child,
                        AgentSettings {
                            model: Some(event.thread_settings.model.clone()),
                            effort: event.thread_settings.effort.clone(),
                        },
                    ));
                }
            }
            ServerNotification::ItemStarted(event) => {
                self.observe_parked_item(root, &event.thread_id, &event.item.payload, navigation);
            }
            ServerNotification::ItemCompleted(event) => {
                self.observe_parked_item(root, &event.thread_id, &event.item.payload, navigation);
            }
            _ => {}
        }
        if let Some((child, settings)) = settings_update {
            if self.confirmed_members.contains(&child) {
                self.record_settings(child, settings);
            } else {
                self.remember_unconfirmed_settings(child, settings);
            }
            if let Some(refresh) = navigation.picker_refresh.as_mut()
                && refresh.root == root
            {
                refresh.settings_changed_threads.insert(child);
            }
        }
        let item_parent = match event {
            ServerNotification::ItemStarted(event) => Some(&event.thread_id),
            ServerNotification::ItemCompleted(event) => Some(&event.thread_id),
            _ => None,
        };
        if item_parent.is_some_and(|parent| {
            !ThreadId::from_string(parent)
                .is_ok_and(|parent| parent == root || self.confirmed_members.contains(&parent))
        }) {
            return;
        }
        let (_, ambiguous) = status::observe(event, self, Some(root), |id, state| {
            navigation.record_liveness(id, state.active());
            if let Some(refresh) = navigation.picker_refresh.as_mut()
                && refresh.root == root
            {
                refresh.status_changed_threads.insert(id);
            }
        });
        navigation.needs_discovery |= ambiguous;
        if let ServerNotification::ThreadStarted(event) = event
            && let Ok(child) = ThreadId::from_string(&event.thread.id)
            && let Some(running) = self.observed_running(child)
        {
            navigation.record_liveness(child, running);
        }
    }

    pub(super) fn observe_parked_item(
        &mut self,
        root: ThreadId,
        parent: &str,
        item: &ThreadItemPayload,
        navigation: &mut AgentNavigationState,
    ) {
        let Ok(parent) = ThreadId::from_string(parent) else {
            return;
        };
        let spawned = matches!(
            item,
            ThreadItemPayload::SubAgentActivity {
                kind: SubAgentActivityKind::Started,
                ..
            } | ThreadItemPayload::CollabAgentToolCall {
                tool: CollabAgentTool::SpawnAgent,
                ..
            }
        );
        if !spawned {
            return;
        }
        if parent != root && !self.confirmed_members.contains(&parent) {
            if self.nested_parent_candidates.len() < RECENT_UNCONFIRMED_STATUS_LIMIT {
                self.nested_parent_candidates.insert(parent);
            }
            return;
        }
        if let ThreadItemPayload::SubAgentActivity {
            agent_thread_id,
            model,
            reasoning_effort,
            ..
        } = item
            && let Ok(child) = ThreadId::from_string(agent_thread_id)
            && child != root
        {
            self.confirm_parked(child, navigation);
            if !self.settings.contains_key(&child) {
                self.record_settings(
                    child,
                    AgentSettings {
                        model: model.clone(),
                        effort: reasoning_effort.clone(),
                    },
                );
            }
        } else if let Some(children) = legacy_spawn_receivers(item) {
            for child in children {
                if child == root {
                    continue;
                }
                if navigation.get(&child).is_none() {
                    navigation.upsert(
                        child, /*agent_nickname*/ None, /*agent_role*/ None,
                        /*is_closed*/ false,
                    );
                    navigation.needs_discovery = true;
                }
                self.confirm_parked(child, navigation);
            }
        }
    }

    fn confirm_parked(&mut self, child: ThreadId, navigation: &mut AgentNavigationState) {
        self.members.insert(child);
        navigation.needs_discovery |= self.confirm(child);
        // The child can start and even finish before the parent reports
        // spawning it. Navigation didn't have an entry for those events.
        if let Some(running) = self.observed_running(child) {
            navigation.record_liveness(child, running);
        }
    }

    pub(in crate::app) fn observed_running(&self, agent: ThreadId) -> Option<bool> {
        self.states
            .get(&agent)
            .map(|state| state.active())
            .or_else(|| {
                matches!(self.turns.get(&agent), Some(status::TurnObservation::Gap))
                    .then_some(false)
            })
    }

    pub(in crate::app) fn active_count(&self, navigation: &AgentNavigationState) -> usize {
        self.active_subagents(navigation).count()
    }

    pub(super) fn active_subagents<'a>(
        &'a self,
        nav: &'a AgentNavigationState,
    ) -> impl Iterator<
        Item = (
            ThreadId,
            &'a crate::multi_agents::AgentPickerThreadEntry,
            State,
        ),
    > {
        nav.visible_threads().into_iter().filter_map(|(id, entry)| {
            let state = self.states.get(&id).copied()?;
            (self.confirmed_members.contains(&id) && state.active()).then_some((id, entry, state))
        })
    }

    pub(super) fn confirm(&mut self, agent: ThreadId) -> bool {
        if !self.confirmed_members.insert(agent) {
            return false;
        }
        if let Some(index) = self.recent_status.iter().position(|(id, _)| *id == agent)
            && let Some((_, state)) = self.recent_status.remove(index)
            && state.supersedes(self.states.get(&agent).copied(), /*start_hint*/ false)
        {
            self.states.insert(agent, state);
            self.discovered_inactive.remove(&agent);
        }
        if let Some(index) = self.recent_settings.iter().position(|(id, _)| *id == agent)
            && let Some((_, settings)) = self.recent_settings.remove(index)
        {
            self.record_settings(agent, settings);
        }
        self.nested_parent_candidates.remove(&agent)
    }

    pub(super) fn remember_unconfirmed_status(
        &mut self,
        id: ThreadId,
        state: State,
        start_hint: bool,
    ) {
        if let Some(index) = self
            .recent_status
            .iter()
            .position(|(known, _)| *known == id)
        {
            let previous = self.recent_status[index].1;
            if !state.supersedes(Some(previous), start_hint) {
                return;
            }
            self.recent_status.remove(index);
        }
        if self.recent_status.len() == RECENT_UNCONFIRMED_STATUS_LIMIT
            && let Some((evicted, _)) = self.recent_status.pop_front()
            && !self.members.contains(&evicted)
        {
            self.turns.remove(&evicted);
        }
        self.recent_status.push_back((id, state));
    }

    pub(super) fn remember_unconfirmed_settings(&mut self, id: ThreadId, settings: AgentSettings) {
        if let Some(index) = self
            .recent_settings
            .iter()
            .position(|(known, _)| *known == id)
        {
            self.recent_settings.remove(index);
        }
        if self.recent_settings.len() == RECENT_UNCONFIRMED_STATUS_LIMIT {
            self.recent_settings.pop_front();
        }
        self.recent_settings.push_back((id, settings));
    }

    pub(super) fn record_settings(&mut self, id: ThreadId, settings: AgentSettings) -> bool {
        if (settings.model.is_some() || settings.effort.is_some())
            && self.settings.get(&id) != Some(&settings)
        {
            self.settings.insert(id, settings);
            return true;
        }
        false
    }
}

impl App {
    pub(in crate::app) fn reset_active_subagents(&mut self, root: ThreadId) {
        if let Some(pane) = self.threads.sidebars.get_mut(&Some(root)) {
            pane.agents.turns = pane
                .agents
                .members
                .iter()
                .map(|&id| (id, status::TurnObservation::Gap))
                .collect();
            pane.agents.states.retain(|id, state| {
                if state.active() {
                    pane.agents.discovered_inactive.insert(*id);
                    return false;
                }
                true
            });
            pane.agents.recent_status.clear();
            pane.agents.recent_settings.clear();
            pane.agents.nested_parent_candidates.clear();
        }
        self.sync_active_subagent_count();
    }

    pub(in crate::app) fn clear_active_subagent(&mut self, child: ThreadId) {
        for pane in self.threads.sidebars.values_mut() {
            if let Some(state) = pane.agents.states.get_mut(&child)
                && state.active()
            {
                *state = State::Unavailable;
                pane.agents.turns.remove(&child);
            }
        }
    }

    pub(in crate::app) fn sync_active_subagent_count(&mut self) {
        let count = self
            .root_thread_id()
            .filter(|_| !self.reconnect.offline)
            .and_then(|root| self.threads.sidebars.get(&Some(root)))
            .map_or(0, |pane| pane.agents.active_count(self.agents()));
        self.chat_widget.set_active_subagent_count(count);
    }

    pub(in crate::app) fn active_subagent_ids(&self) -> HashSet<ThreadId> {
        self.root_thread_id()
            .filter(|_| !self.reconnect.offline)
            .and_then(|root| self.threads.sidebars.get(&Some(root)))
            .map(|pane| {
                pane.agents
                    .active_subagents(self.agents())
                    .map(|(id, _, _)| id)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(in crate::app) fn agent_picker_thread_settings(
        &self,
        thread_id: ThreadId,
    ) -> AgentSettings {
        if let Some(settings) = self
            .root_thread_id()
            .and_then(|root| self.threads.sidebars.get(&Some(root)))
            .and_then(|pane| pane.agents.settings.get(&thread_id))
        {
            return settings.clone();
        }
        // An inferred child session may still contain the parent's defaults. Only use
        // a session snapshot whose settings were confirmed for this exact thread.
        let from_session = |session: &ThreadSessionState| {
            if session.thread_id != thread_id || !session.thread_settings_confirmed {
                return None;
            }
            let (model, effort) = session
                .collaboration_mode
                .as_ref()
                .map_or((&session.model, &session.reasoning_effort), |mode| {
                    (&mode.settings.model, &mode.settings.reasoning_effort)
                });
            Some(AgentSettings {
                model: Some(model.clone()),
                effort: effort.clone(),
            })
        };
        self.threads
            .thread_event_channels
            .get(&thread_id)
            .and_then(|channel| channel.store.try_lock().ok())
            .and_then(|store| store.session.as_ref().and_then(from_session))
            .unwrap_or_default()
    }

    pub(super) fn remember_possible_nested_spawn(&mut self, root: ThreadId, parent: ThreadId) {
        let candidates = &mut self
            .threads
            .sidebars
            .entry(Some(root))
            .or_default()
            .agents
            .nested_parent_candidates;
        if candidates.len() < RECENT_UNCONFIRMED_STATUS_LIMIT {
            candidates.insert(parent);
        }
    }
}
