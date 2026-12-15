//! Subagents follow the primary conversation's spawn tree and retain observed outcomes
use super::sidebar::PaneFocus;
use super::sidebar::SidebarContent;
use super::*;
use crate::backend_id::BackendId;
use crate::backend_id::ThreadKey;
use crate::keymap::ListAction;
use crate::sidebar_chooser::AgentRow;
use crate::sidebar_tab_strip::SidebarTab;
use codex_app_server_protocol::CollabAgentStatus;
use codex_app_server_protocol::CollabAgentTool;
use codex_app_server_protocol::SubAgentActivityKind;
use codex_app_server_protocol::ThreadStatus;
use std::collections::HashSet;

mod observed;
pub(super) use observed::AgentSettings;

#[path = "sidebar_agent_status.rs"]
mod status;
use status::State;

pub(super) fn affects_agent_picker(event: &ServerNotification) -> bool {
    matches!(
        event,
        ServerNotification::ThreadStarted(_)
            | ServerNotification::ThreadStatusChanged(_)
            | ServerNotification::ThreadSettingsUpdated(_)
            | ServerNotification::ThreadClosed(_)
            | ServerNotification::ThreadArchived(_)
            | ServerNotification::ThreadUnarchived(_)
            | ServerNotification::ThreadDeleted(_)
            | ServerNotification::TurnStarted(_)
            | ServerNotification::TurnCompleted(_)
            | ServerNotification::ItemStarted(_)
            | ServerNotification::ItemCompleted(_)
    )
}

pub(super) enum OutcomeReplay {
    History,
    Reconnect,
}

pub(super) struct PendingLink {
    pub(super) backend: BackendId,
    pub(super) source: ThreadId,
    pub(super) agent: ThreadId,
}

#[derive(Default)]
pub(super) struct Overview {
    members: HashSet<ThreadId>,
    // Replay can contain activity inherited from another thread. Only backend ancestry
    // can authorize navigation from a transcript link.
    confirmed_members: HashSet<ThreadId>,
    pub(super) pending_link: Option<PendingLink>,
    states: HashMap<ThreadId, State>,
    turns: HashMap<ThreadId, status::TurnObservation>,
    // Discovery can establish inactivity without knowing how the last turn ended
    discovered_inactive: HashSet<ThreadId>,
    settings: HashMap<ThreadId, AgentSettings>,
    // The child can finish before the spawning tool publishes its thread ID
    recent_status: VecDeque<(ThreadId, State)>,
    recent_settings: VecDeque<(ThreadId, AgentSettings)>,
    // A nested spawn can arrive before its parent's own spawn notification
    nested_parent_candidates: HashSet<ThreadId>,
    pub(super) rows: Vec<AgentRow>,
    pub(super) detail: Option<ThreadId>,
    pub(super) pending_reading: Option<Box<crate::transcript_view::TranscriptView>>,
}

impl Overview {
    /// Returns whether the child still needs ancestry confirmation.
    pub(super) fn observe_parked_child(
        &mut self,
        root: ThreadId,
        parent: ThreadId,
        child: ThreadId,
        confirmed: bool,
    ) -> bool {
        let mut needs_discovery = false;
        if child != root && (root == parent || self.members.contains(&parent)) {
            self.members.insert(child);
            if confirmed && (root == parent || self.confirmed_members.contains(&parent)) {
                needs_discovery |= self.confirm(child);
            }
        }
        needs_discovery || self.members.contains(&child) && !self.confirmed_members.contains(&child)
    }

    pub(super) fn chooser_rows(&self, nav: &AgentNavigationState) -> Vec<AgentRow> {
        let mut rows: Vec<_> = nav
            .visible_threads()
            .into_iter()
            .filter(|(id, _)| self.members.contains(id))
            .map(|(id, entry)| {
                let state = self.states.get(&id).copied().unwrap_or(if entry.is_closed {
                    State::Unavailable
                } else if entry.is_running && !self.discovered_inactive.contains(&id) {
                    State::Running
                } else {
                    State::Idle
                });
                (id, entry, state)
            })
            .collect();
        rows.sort_by_key(|(_, _, state)| (!state.active(), state.done()));
        rows.into_iter()
            .map(|(id, entry, state)| {
                let (symbol, label) = state.label();
                let confirmed = self.confirmed_members.contains(&id);
                let selectable = confirmed && state != State::Starting;
                let status = if selectable || state == State::Starting {
                    label
                } else if nav.picker_refresh.is_some() {
                    "Loading transcript…"
                } else {
                    "Transcript unavailable"
                };
                AgentRow {
                    id,
                    name: agent_name(id, entry),
                    symbol,
                    status,
                    selectable,
                }
            })
            .collect()
    }
}

fn agent_name(id: ThreadId, entry: &crate::multi_agents::AgentPickerThreadEntry) -> String {
    entry
        .agent_path
        .as_deref()
        .map(|path| path.strip_prefix("/root/").unwrap_or(path).to_owned())
        .unwrap_or_else(|| {
            if entry.agent_nickname.is_none() && entry.agent_role.is_none() {
                id.to_string()
            } else {
                format_agent_picker_item_name(
                    entry.agent_nickname.as_deref(),
                    entry.agent_role.as_deref(),
                    /*is_primary*/ false,
                )
            }
        })
}

// A wait or message can report another thread's status without spawning it.
// Only the receivers of an actual spawn identify new children.
fn legacy_spawn_receivers(item: &ThreadItemPayload) -> Option<impl Iterator<Item = ThreadId> + '_> {
    let ThreadItemPayload::CollabAgentToolCall {
        tool: CollabAgentTool::SpawnAgent,
        receiver_thread_ids,
        agents_states,
        ..
    } = item
    else {
        return None;
    };
    Some(receiver_thread_ids.iter().filter_map(move |raw| {
        if agents_states
            .get(raw)
            .is_some_and(|state| state.status == CollabAgentStatus::NotFound)
        {
            return None;
        }
        ThreadId::from_string(raw).ok()
    }))
}

impl App {
    pub(super) fn observe_parked_spawn(&mut self, parent: ThreadKey, item: &ThreadItemPayload) {
        let Some(children) = legacy_spawn_receivers(item) else {
            return;
        };
        for id in children {
            self.update_parked_child(parent, id, /*confirmed*/ false, |navigation, _| {
                if navigation.get(&id).is_none() {
                    navigation.upsert(
                        id, /*agent_nickname*/ None, /*agent_role*/ None,
                        /*is_closed*/ false,
                    );
                }
            });
        }
    }

    pub(super) async fn handle_docked_agent_input(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        event: &TuiEvent,
    ) -> bool {
        let Some((root, agent)) = self.displayed_docked_agent() else {
            return false;
        };
        let TuiEvent::Key(key) = event else {
            return false;
        };
        if !self.chat_widget.no_modal_or_popup_active()
            || self.transcript_view.has_active_interaction()
        {
            return false;
        }
        let parent_owned = self.agents().is_parent_owned(agent);
        let thread_view = self.thread_views.current_mut();
        if parent_owned
            && thread_view.transcript_view.navigate_pager(
                *key,
                &thread_view.transcript_cells,
                &self.keymap.pager,
            )
        {
            tui.frame_requester().schedule_frame();
            return true;
        }
        if key.kind != KeyEventKind::Press
            || self.keymap.list.action_for(*key) != Some(ListAction::Cancel)
        {
            return false;
        }
        if self.has_sidebar_link_history() {
            if let Err(error) =
                Box::pin(self.close_sidebar_tab(tui, server, SidebarTab::Subagents)).await
            {
                self.chat_widget.add_error_message(error.to_string());
            }
            return true;
        }
        if let Err(error) = Box::pin(self.select_agent_thread(tui, server, root)).await {
            self.chat_widget.add_error_message(error.to_string());
        }
        if self.current_displayed_thread_id() == Some(root) {
            let pane = self.sidebar_mut();
            if let Some(index) = pane.chat_tabs().agent_index(agent) {
                pane.choice = index;
                pane.chooser_scroll = Default::default();
            }
            self.close_sidebar_agent();
            self.sidebar_mut()
                .show(SidebarContent::Chooser, PaneFocus::Sidebar);
        }
        tui.frame_requester().schedule_frame();
        true
    }

    fn release_detached_peer(&mut self, agent: ThreadId) {
        if self.inactive_view_key(agent).is_none() {
            self.thread_views.remove(self.thread_view_key(agent));
        }
    }

    pub(super) fn close_sidebar_agent(&mut self) -> bool {
        let pane = self.sidebar_mut();
        let agent = pane.agents.detail;
        pane.agents.pending_reading = None;
        let active = pane.close_agents();
        if !active {
            // A background close dismisses the shared tab, including its earlier readers.
            pane.link_history.retain(|entry| entry.agent.is_none());
        }
        if let Some(agent) = agent {
            self.release_detached_peer(agent);
        }
        active
    }

    pub(super) fn displayed_docked_agent(&self) -> Option<(ThreadId, ThreadId)> {
        self.docked_agent()
            .filter(|(_, agent)| Some(*agent) == self.current_displayed_thread_id())
    }

    pub(super) fn docked_agent(&self) -> Option<(ThreadId, ThreadId)> {
        let parent = self.root_thread_id()?;
        let pane = self.threads.sidebars.get(&Some(parent))?;
        (pane.visible_content() == Some(SidebarContent::Subagents))
            .then_some((parent, pane.agents.detail?))
    }

    pub(super) async fn open_sidebar_agent(
        &mut self,
        tui: &mut tui::Tui,
        server: &mut AppServerSession,
        agent: ThreadId,
    ) -> Result<()> {
        let Some(parent) = self.root_thread_id() else {
            return Ok(());
        };
        if self.chat_widget.has_misalignment_policy_violation()
            || !self.is_confirmed_sidebar_agent(parent, agent)
            || self.sidebar_parent() != Some(parent)
        {
            return Ok(());
        }
        let pane = self.threads.sidebars.entry(Some(parent)).or_default();
        let previous_content = pane.visible_content();
        let previous_agent = pane.agents.detail.replace(agent);
        pane.show(SidebarContent::Subagents, PaneFocus::Sidebar);
        let result = Box::pin(self.select_agent_thread(tui, server, agent)).await;
        if self.current_displayed_thread_id() != Some(agent) {
            let pane = self.threads.sidebars.entry(Some(parent)).or_default();
            if previous_agent.is_none() {
                pane.close_agents();
            }
            pane.agents.detail = previous_agent;
            pane.show(
                previous_content.unwrap_or(SidebarContent::Chooser),
                PaneFocus::Sidebar,
            );
        } else if let Some(previous) = previous_agent {
            let reading = self.sidebar_mut().agents.pending_reading.take();
            if previous == agent
                && let Some(reading) = reading
            {
                self.before_replay = Some(*reading);
            }
            self.release_detached_peer(previous);
        }
        tui.frame_requester().schedule_frame();
        result
    }

    pub(super) fn sidebar_agent_link_root(
        &self,
        tui: &tui::Tui,
        source: ThreadId,
    ) -> Option<ThreadId> {
        let root = self.root_thread_id()?;
        if self.sidebar_parent() != Some(root) || !self.conversation_focus_available(tui) {
            return None;
        }
        let docked = self.docked_agent();
        if source != root && docked != Some((root, source)) {
            return None;
        }
        let screen = tui.terminal.last_known_screen_size.into();
        (self.current_displayed_thread_id() == Some(source)
            || (docked.is_some()
                && super::side_pane::layout(self, tui, screen)
                    .is_some_and(|layout| layout.passive_thread == source)))
        .then_some(root)
    }

    pub(super) fn is_confirmed_sidebar_agent(&self, root: ThreadId, agent: ThreadId) -> bool {
        self.threads
            .sidebars
            .get(&Some(root))
            .is_some_and(|pane| pane.agents.confirmed_members.contains(&agent))
    }

    pub(super) fn confirm_sidebar_agent(&mut self, parent: ThreadId, agent: ThreadId) -> bool {
        let Some(root) = self.root_thread_id() else {
            return false;
        };
        if (parent == root || self.is_confirmed_sidebar_agent(root, parent))
            && self.register_sidebar_agent(parent, agent)
        {
            if self
                .threads
                .sidebars
                .entry(Some(root))
                .or_default()
                .agents
                .confirm(agent)
            {
                self.queue_sidebar_agent_discovery();
            }
            return true;
        }
        false
    }

    pub(super) fn is_sidebar_agent(&self, id: ThreadId) -> bool {
        self.root_thread_id()
            .and_then(|root| self.threads.sidebars.get(&Some(root)))
            .is_some_and(|pane| pane.agents.members.contains(&id))
    }
    pub(in crate::app) fn restore_sidebar_agent_outcomes(
        &mut self,
        root: ThreadId,
        turns: &[codex_app_server_protocol::Turn],
        source: OutcomeReplay,
    ) {
        let mut restored = HashMap::new();
        for item in turns.iter().flat_map(|turn| &turn.items) {
            status::visit_item(&item.payload, |raw, state, start_hint| {
                if let Ok(id) = ThreadId::from_string(raw)
                    && state.supersedes(restored.get(&id).copied(), start_hint)
                {
                    restored.insert(id, state);
                }
            });
        }
        for (id, state) in restored {
            if state.done()
                && self.register_sidebar_agent(root, id)
                && let Some(tabs) = self.threads.sidebars.get_mut(&Some(root))
                // Disconnect already cleared active work. Keep any newer live observations.
                && (!tabs.agents.states.contains_key(&id)
                    || matches!(source, OutcomeReplay::Reconnect)
                        && tabs.agents.discovered_inactive.contains(&id))
            {
                tabs.agents.states.insert(id, state);
                tabs.agents.discovered_inactive.remove(&id);
            }
        }
    }

    pub(super) fn seed_discovered_sidebar_agent(
        &mut self,
        root: ThreadId,
        child: ThreadId,
        status: &ThreadStatus,
        settings: AgentSettings,
        preserve_live_status: bool,
        preserve_live_settings: bool,
    ) {
        if let Some(pane) = self.threads.sidebars.get_mut(&Some(root)) {
            if !preserve_live_settings {
                pane.agents.record_settings(child, settings);
            }
            let state = status::thread_status(status);
            if !preserve_live_status
                && state.supersedes(
                    pane.agents.states.get(&child).copied(),
                    /*start_hint*/ false,
                )
            {
                pane.agents.observe_liveness(child, state);
                pane.agents.states.insert(child, state);
                if matches!(state, State::Idle | State::Unavailable) {
                    pane.agents.discovered_inactive.insert(child);
                } else {
                    pane.agents.discovered_inactive.remove(&child);
                }
            }
        }
    }

    pub(in crate::app) fn register_sidebar_agent(
        &mut self,
        parent: ThreadId,
        child: ThreadId,
    ) -> bool {
        let Some(root) = self.root_thread_id() else {
            return false;
        };
        if root == child {
            return false;
        }
        let parents = &mut self.threads.sidebars;
        if parent != root
            && !parents
                .get(&Some(root))
                .is_some_and(|t| t.agents.members.contains(&parent))
        {
            return false;
        }
        let tabs = parents.entry(Some(root)).or_default();
        if tabs.agents.members.insert(child) {
            self.chat_widget.request_redraw();
        }
        true
    }

    pub(super) fn queue_sidebar_agent_discovery(&mut self) {
        let Some(root) = self.task_root else {
            return;
        };
        self.agents_mut().needs_discovery = true;
        self.app_event_tx
            .send(AppEvent::DiscoverSidebarAgents(root));
    }

    fn discover_observed_sidebar_agent(&mut self, child: ThreadId) {
        if let Some(root) = self.root_thread_id()
            && !self.is_confirmed_sidebar_agent(root, child)
            && !self.agents_mut().queue_picker_refresh(root)
        {
            self.queue_sidebar_agent_discovery();
        }
    }

    pub(in crate::app) fn observe_sidebar_agent_event(&mut self, event: &ServerNotification) {
        let Some(key) = self.task_root else {
            return;
        };
        let root = key.thread_id;
        if !affects_agent_picker(event) {
            return;
        }
        let mut item_parent = None;
        let mut settings_update = None;
        let mut changed = false;
        match event {
            ServerNotification::ThreadStarted(e) => {
                if let Some(parent) =
                    super::loaded_threads::thread_spawn_parent_thread_id(&e.thread.source)
                    && let Ok(child) = ThreadId::from_string(&e.thread.id)
                {
                    if !self.confirm_sidebar_agent(parent, child) {
                        self.remember_possible_nested_spawn(root, parent);
                    } else {
                        changed = true;
                        self.upsert_agent_picker_thread(
                            child,
                            e.thread.agent_nickname.clone(),
                            e.thread.agent_role.clone(),
                            /*is_closed*/ false,
                        );
                        self.agents_mut().set_agent_path(
                            child,
                            crate::app_server_session::source_agent_path(&e.thread.source),
                        );

                        if crate::app_server_session::thread_blocks_direct_input(&e.thread) {
                            self.agents_mut().mark_parent_owned(child);
                        }
                        let settings = AgentSettings {
                            model: e.thread.model.clone(),
                            effort: e.thread.reasoning_effort.clone(),
                        };
                        let previous = self.threads.sidebars[&Some(root)]
                            .agents
                            .settings
                            .get(&child);
                        if previous.is_none() {
                            settings_update = Some((child, settings.model, settings.effort));
                        } else if previous != Some(&settings) {
                            // A settings update can arrive before this startup snapshot. Keep
                            // the observed update and reconcile a resumed runtime by discovery.
                            self.queue_sidebar_agent_discovery();
                        }
                    }
                }
            }
            ServerNotification::ThreadSettingsUpdated(e) => {
                if let Ok(child) = ThreadId::from_string(&e.thread_id)
                    && child != root
                {
                    let settings = AgentSettings {
                        model: Some(e.thread_settings.model.clone()),
                        effort: e.thread_settings.effort.clone(),
                    };
                    if self.is_confirmed_sidebar_agent(root, child) {
                        settings_update = Some((child, settings.model, settings.effort));
                    } else {
                        self.threads
                            .sidebars
                            .entry(Some(root))
                            .or_default()
                            .agents
                            .remember_unconfirmed_settings(child, settings);
                        if let Some(refresh) = self.agents_mut().picker_refresh.as_mut()
                            && refresh.root == root
                        {
                            refresh.settings_changed_threads.insert(child);
                        }
                    }
                }
            }
            ServerNotification::ThreadStatusChanged(e) => {
                if let Ok(id) = ThreadId::from_string(&e.thread_id)
                    && self.is_sidebar_agent(id)
                {
                    let running = matches!(e.status, ThreadStatus::Active { .. });
                    if running {
                        self.discover_observed_sidebar_agent(id);
                    }
                    self.chat_widget.request_redraw();
                }
            }
            ServerNotification::ItemStarted(_) | ServerNotification::ItemCompleted(_) => {
                let (sender, item) = match event {
                    ServerNotification::ItemStarted(e) => (&e.thread_id, &e.item.payload),
                    ServerNotification::ItemCompleted(e) => (&e.thread_id, &e.item.payload),
                    _ => return,
                };
                if !matches!(
                    item,
                    ThreadItemPayload::SubAgentActivity { .. }
                        | ThreadItemPayload::CollabAgentToolCall { .. }
                ) {
                    return;
                }
                let Ok(parent) = ThreadId::from_string(sender) else {
                    return;
                };
                item_parent = Some(parent);
                if parent != root && !self.is_confirmed_sidebar_agent(root, parent) {
                    if matches!(
                        item,
                        ThreadItemPayload::SubAgentActivity {
                            kind: SubAgentActivityKind::Started,
                            ..
                        } | ThreadItemPayload::CollabAgentToolCall {
                            tool: CollabAgentTool::SpawnAgent,
                            ..
                        }
                    ) {
                        self.remember_possible_nested_spawn(root, parent);
                    }
                    return;
                }
                if let Some(activity) = sub_agent_activity_display(item) {
                    let child = activity.thread_id;
                    if let ThreadItemPayload::SubAgentActivity {
                        kind: SubAgentActivityKind::Started,
                        model,
                        reasoning_effort,
                        ..
                    } = item
                        && self.confirm_sidebar_agent(parent, child)
                        && let Some(pane) = self.threads.sidebars.get_mut(&Some(root))
                        && (model.is_some() || reasoning_effort.is_some())
                        && !pane.agents.settings.contains_key(&child)
                    {
                        changed |= pane.agents.record_settings(
                            child,
                            AgentSettings {
                                model: model.clone(),
                                effort: reasoning_effort.clone(),
                            },
                        );
                    }
                    if self.is_confirmed_sidebar_agent(root, child) {
                        self.record_sub_agent_activity(activity);
                        changed = true;
                        self.chat_widget.request_redraw();
                    }
                } else if let Some(children) = legacy_spawn_receivers(item) {
                    for child in children {
                        if self.confirm_sidebar_agent(parent, child) {
                            changed = true;
                            if self.agents().get(&child).is_none() {
                                self.queue_sidebar_agent_discovery();
                                self.upsert_agent_picker_thread(
                                    child, /*agent_nickname*/ None, /*agent_role*/ None,
                                    /*is_closed*/ false,
                                );
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if let Some((child, model, effort)) = settings_update
            && (model.is_some() || effort.is_some())
            && let Some(pane) = self.threads.sidebars.get_mut(&Some(root))
        {
            changed |= pane
                .agents
                .record_settings(child, AgentSettings { model, effort });
            if let Some(refresh) = self.agents_mut().picker_refresh.as_mut()
                && refresh.root == root
            {
                refresh.settings_changed_threads.insert(child);
            }
        }
        self.threads.sidebars.entry(Some(root)).or_default();
        let mut reconcile = false;
        let mut navigation = self.threads.agents.roots.get_mut(&key);
        for (&owner, tabs) in &mut self.threads.sidebars {
            if item_parent.is_some_and(|parent| {
                owner != Some(parent) && !tabs.agents.confirmed_members.contains(&parent)
            }) {
                continue;
            }
            let primary = owner == Some(root);
            let (updated, ambiguous) = status::observe(
                event,
                &mut tabs.agents,
                primary.then_some(root),
                |id, state| {
                    if primary && let Some(nav) = navigation.as_deref_mut() {
                        nav.record_liveness(id, state.active());
                        if let Some(refresh) = &mut nav.picker_refresh {
                            refresh.status_changed_threads.insert(id);
                        }
                    }
                },
            );
            changed |= updated;
            reconcile |= primary && ambiguous;
        }
        if reconcile && !self.agents_mut().queue_picker_refresh(root) {
            self.queue_sidebar_agent_discovery();
        }
        if changed {
            self.refresh_agent_picker();
            self.chat_widget.request_redraw();
        } else {
            self.sync_active_subagent_count();
        }
    }
}
