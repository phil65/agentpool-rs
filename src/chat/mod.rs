mod connection;
mod session_view;
#[cfg(test)]
mod ui_tests;

pub(crate) use connection::AgentConnection;
pub(crate) use session_view::OpenSession;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use async_channel::{Receiver, Sender, unbounded};
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Entity, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, PathPromptOptions, Render, SharedString, Styled as _, Window,
    component::{
        ActiveTheme as _, Icon, IconName, IndexPath, Sizable as _, StyledExt as _, ThemeMode,
        TitleBar,
        alert::Alert,
        button::*,
        h_flex,
        input::{InputEvent, InputState},
        label::Label,
        message_scroller::MessageScroller,
        select::{SelectEvent, SelectState},
        spinner::Spinner,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    handler::{handle_incoming, handle_outgoing},
    services::agent::{
        AcpLaunchConfig, AgentEvent, AgentLaunchTarget, AgentProfile, AgentProfileStore,
        AgentRequest, ConfigOptionKindUi, ConfigOptionUi, ConfigOptionValueUi, ConnectionStatus,
        ElicitationDecision, FieldPatch, PermissionDecision, RegistryAgent, RegistryIndex,
        SessionActivity, SessionCapabilitiesInfo, SessionSetupOptions, SessionSummary,
        SlashCommandUi,
    },
    settings::{AppSettings, AppSettingsStore, ThemePreference},
    theme::change_color_mode,
    thread::{
        AcpThread, DebugDirection, DebugLog, QueueEntryId, SessionListState, ThreadChange,
    },
    ui::{
        agents::{open_agents_manager_sheet, render_connect_bar},
        command_palette::{PaletteAction, PaletteSnapshot, open_command_palette},
        composer::{active_slash_matches, render_composer},
        file_viewer::open_file_viewer_sheet,
        overlays::{
            open_debug_log_sheet, render_auth_card, render_elicitation_card,
            render_message_queue_bar, render_permission_bar, render_plan_bar,
        },
        session_setup::open_session_setup_sheet,
        settings::{SettingsSheetContext, open_settings_sheet},
        sidebar::render_sessions_sidebar,
        status_bar::render_status_bar,
        transcript::{render_empty_state, render_entry},
    },
};

pub struct ChatAI {
    pub(crate) command_input: Entity<InputState>,
    pub(crate) profile_select: Entity<SelectState<Vec<SharedString>>>,
    pub(crate) agent_profiles: AgentProfileStore,
    pub(crate) settings_store: AppSettingsStore,
    pub(crate) registry_cache: Option<RegistryIndex>,
    pub(crate) registry_icons: BTreeMap<String, PathBuf>,
    pub(crate) selected_profile_id: Option<String>,
    pub(crate) session_setup: SessionSetupOptions,
    pub(crate) renaming_session_id: Option<String>,
    pub(crate) rename_session_input: Entity<InputState>,
    /// Connection-scoped ACP runtime state (ready for multi-connection workspaces).
    pub(crate) connection: AgentConnection,
    /// Latest capabilities advertised by the connected agent.
    pub(crate) capabilities: SessionCapabilitiesInfo,
    /// Concurrently open ACP v2 sessions keyed by top-level `session_id`.
    pub(crate) open_sessions: HashMap<String, OpenSession>,
    /// Focused top-level `session_id` currently displayed in the main workspace.
    pub(crate) active_session_id: Option<String>,
    /// Placeholder session state used while disconnected or awaiting authentication.
    pub(crate) fallback_session: OpenSession,
    /// Parent session IDs whose subagent tree nodes are collapsed in the sidebar.
    pub(crate) collapsed_subagent_nodes: HashSet<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) sidebar_open: bool,
}

impl ChatAI {
    pub fn view(window: &mut Window, cx: &mut App) -> Entity<ChatAI> {
        cx.new(|cx| ChatAI::new(window, cx))
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut launch_config = AcpLaunchConfig::from_env();
        let agent_profiles = AgentProfileStore::load_default();
        let settings_store = AppSettingsStore::load_default();

        // Apply saved last_cwd unless the user passed --cwd explicitly on CLI
        let cli_has_cwd = std::env::args().any(|a| a == "--cwd" || a.starts_with("--cwd="));
        if !cli_has_cwd
            && let Some(saved_cwd) = settings_store.settings().last_cwd.clone()
            && saved_cwd.is_dir()
        {
            launch_config.cwd = saved_cwd;
        }

        // Apply persisted theme preference on startup
        match settings_store.settings().theme {
            ThemePreference::Light => change_color_mode(ThemeMode::Light, window, cx),
            ThemePreference::Dark => change_color_mode(ThemeMode::Dark, window, cx),
            ThemePreference::System => {}
        }

        let (event_tx, event_rx) = unbounded::<AgentEvent>();
        let (request_tx, request_rx) = unbounded::<AgentRequest>();

        // Spawn ACP v2 worker on background executor
        cx.background_executor()
            .spawn(handle_outgoing(request_rx, event_tx))
            .detach();

        let auto_cmd = launch_config.agent_command.clone();
        let auto_cwd = launch_config.cwd.clone();
        let this = Self::new_with_channels(
            launch_config,
            agent_profiles,
            settings_store,
            request_tx.clone(),
            event_rx,
            window,
            cx,
        );

        // Auto-connect if --agent / ACP_AGENT was provided
        if let Some(command) = auto_cmd {
            let _ = request_tx.try_send(AgentRequest::Connect {
                target: AgentLaunchTarget::CommandLine(command),
                cwd: auto_cwd,
                setup: this.session_setup.clone(),
            });
        }

        this
    }

    pub(crate) fn new_with_channels(
        launch_config: AcpLaunchConfig,
        agent_profiles: AgentProfileStore,
        settings_store: AppSettingsStore,
        request_tx: Sender<AgentRequest>,
        event_rx: Receiver<AgentEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Spawn foreground event consumer with window access
        cx.spawn_in(window, async move |this, cx| {
            handle_incoming(this, event_rx, cx).await;
        })
        .detach();

        let debug_log = cx.new(|_cx| DebugLog::default());

        let selected_profile_id = agent_profiles.default_profile().map(|p| p.id.clone());
        let profile_labels: Vec<SharedString> = agent_profiles
            .profiles()
            .iter()
            .map(|p| SharedString::from(p.name.clone()))
            .collect();
        let selected_profile_ix = selected_profile_id.as_deref().and_then(|id| {
            agent_profiles
                .profiles()
                .iter()
                .position(|p| p.id == id)
                .map(IndexPath::new)
        });
        let profile_select =
            cx.new(|cx| SelectState::new(profile_labels, selected_profile_ix, window, cx));

        cx.subscribe_in(
            &profile_select,
            window,
            |this, _entity, event: &SelectEvent<Vec<SharedString>>, _window, cx| {
                if let SelectEvent::Confirm(Some(selected_name)) = event
                    && let Some(profile) = this
                        .agent_profiles
                        .profiles()
                        .iter()
                        .find(|p| p.name == selected_name.as_ref())
                {
                    this.selected_profile_id = Some(profile.id.clone());
                    cx.notify();
                }
            },
        )
        .detach();

        let initial_cmd = launch_config.agent_command.clone().unwrap_or_default();
        let command_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder("Quick ACP v2 command (e.g. agentpool serve-acp)");
            if !initial_cmd.is_empty() {
                input.set_value(&initial_cmd, window, cx);
            }
            input
        });

        // Connect when pressing Enter in the agent command input
        cx.subscribe_in(
            &command_input,
            window,
            |this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.connect_agent(cx);
                }
            },
        )
        .detach();

        let rename_session_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New session title..."));
        cx.subscribe_in(
            &rename_session_input,
            window,
            |this, _entity, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_rename_session(window, cx);
                }
            },
        )
        .detach();

        let initial_settings = settings_store.settings().clone();
        let mut session_list = SessionListState::default();
        session_list.set_show_archived(initial_settings.show_archived_sessions);

        let initial_setup = SessionSetupOptions {
            additional_directories: initial_settings.default_additional_directories,
            system_prompt: initial_settings.default_system_prompt,
            mcp_servers: Vec::new(),
        };

        let fallback_session = OpenSession::new(None, None, window, cx);
        let connection = AgentConnection::new(request_tx, session_list, debug_log);

        Self {
            command_input,
            profile_select,
            agent_profiles,
            settings_store,
            registry_cache: None,
            registry_icons: BTreeMap::new(),
            selected_profile_id,
            session_setup: initial_setup,
            renaming_session_id: None,
            rename_session_input,
            connection,
            capabilities: SessionCapabilitiesInfo::default(),
            open_sessions: HashMap::new(),
            active_session_id: None,
            fallback_session,
            collapsed_subagent_nodes: HashSet::new(),
            cwd: launch_config.cwd,
            sidebar_open: initial_settings.sidebar_open,
        }
    }

    // ========================================================================
    // Multi-Session Accessors
    // ========================================================================

    pub(crate) fn active_session(&self) -> &OpenSession {
        self.active_session_id
            .as_deref()
            .and_then(|sid| self.open_sessions.get(sid))
            .unwrap_or(&self.fallback_session)
    }

    pub(crate) fn active_session_mut(&mut self) -> &mut OpenSession {
        if let Some(sid) = self.active_session_id.as_deref()
            && self.open_sessions.contains_key(sid)
        {
            return self
                .open_sessions
                .get_mut(sid)
                .expect("active session exists");
        }
        &mut self.fallback_session
    }

    pub(crate) fn session_for_id(&self, session_id: Option<&str>) -> &OpenSession {
        session_id
            .and_then(|sid| self.open_sessions.get(sid))
            .unwrap_or_else(|| self.active_session())
    }

    pub(crate) fn open_session(&self, session_id: &str) -> Option<&OpenSession> {
        self.open_sessions.get(session_id)
    }

    pub(crate) fn active_thread_entity(&self) -> &Entity<AcpThread> {
        &self.active_session().thread
    }

    /// Return the thread currently displayed in the transcript pane (either the root active
    /// session or an inspected child/descendant subagent session).
    pub(crate) fn viewed_thread<'a>(&self, root: &'a AcpThread) -> &'a AcpThread {
        self.active_session().viewed_thread(root)
    }

    fn ensure_open_session(
        &mut self,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut OpenSession {
        if !self.open_sessions.contains_key(session_id) {
            let session = OpenSession::new(
                Some(session_id.to_string()),
                Some(self.capabilities.clone()),
                window,
                cx,
            );
            self.open_sessions.insert(session_id.to_string(), session);
        }
        self.open_sessions
            .get_mut(session_id)
            .expect("open session inserted")
    }

    pub(crate) fn focus_open_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if let Some(session) = self.open_sessions.get_mut(session_id) {
            session.has_unread = false;
            self.active_session_id = Some(session_id.to_string());
            self.connection.set_active_session_id(session_id.to_string());
            cx.notify();
        }
    }

    // ========================================================================
    // Incoming Event Handling (Batched for Multi-Session Streaming)
    // ========================================================================

    #[cfg(test)]
    pub fn handle_agent_event(
        &mut self,
        event: AgentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_agent_events(vec![event], window, cx);
    }

    pub fn handle_agent_events(
        &mut self,
        events: Vec<AgentEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if events.is_empty() {
            return;
        }
        for event in events {
            self.apply_single_agent_event(event, window, cx);
        }
        cx.notify();
    }

    fn apply_single_agent_event(
        &mut self,
        event: AgentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 0. Record incoming ACP event in debug log
        self.record_incoming_event(&event, cx);

        // 1. Handle session-routed multi-session events deterministically
        if let AgentEvent::SessionEvent {
            session_id,
            event: inner,
        } = event
        {
            self.apply_routed_session_event(session_id, *inner, window, cx);
            return;
        }

        // 2. Connection-level & lifecycle events (plus legacy bare session events in unit tests)
        match &event {
            AgentEvent::Connecting { command } => {
                self.connection.status = ConnectionStatus::Connecting(command.clone());
                self.connection.last_error = None;
                self.fallback_session.thread.update(cx, |t, cx| {
                    t.apply_event(&event);
                    cx.notify();
                });
            }
            AgentEvent::AuthRequired {
                agent_name,
                agent_version,
                methods,
                message,
            } => {
                self.connection.status = ConnectionStatus::AuthRequired {
                    agent_name: agent_name.clone(),
                    agent_version: agent_version.clone(),
                    methods: methods.clone(),
                    message: message.clone(),
                    in_progress: None,
                };
                for session in self.open_sessions.values_mut() {
                    session.message_queue.pause();
                }
                self.connection.last_error = None;
            }
            AgentEvent::AuthInProgress { method_name } => {
                if let ConnectionStatus::AuthRequired { in_progress, .. } =
                    &mut self.connection.status
                {
                    *in_progress = Some(method_name.clone());
                }
            }
            AgentEvent::Connected {
                agent_name,
                agent_version,
                session_id,
                config_options,
                auth_methods,
                capabilities,
                ..
            } => {
                self.capabilities = capabilities.clone();
                self.connection.status = ConnectionStatus::Connected {
                    agent_name: agent_name.clone(),
                    agent_version: agent_version.clone(),
                    session_id: session_id.clone(),
                    auth_methods: auth_methods.clone(),
                };
                self.connection
                    .session_list
                    .ensure_present(session_id, &self.cwd, None);
                self.connection.last_error = None;

                let sid = session_id.clone();
                let opts = config_options.clone();
                self.active_session_id = Some(sid.clone());
                let session = self.ensure_open_session(&sid, window, cx);
                session.has_unread = false;
                let change = session.thread.update(cx, |t, cx| {
                    let c = t.apply_event(&event);
                    cx.notify();
                    c
                });
                if matches!(change, ThreadChange::Reset) {
                    session.reset_ui_caches(cx);
                }
                session.apply_config_options(opts.clone(), window, cx);
                self.apply_profile_default_config_options(&sid, &opts, cx);
            }
            AgentEvent::Disconnected { reason } => {
                self.connection.status = ConnectionStatus::Disconnected;
                self.connection.active_profile_id = None;
                self.renaming_session_id = None;
                self.active_session_id = None;
                self.open_sessions.clear();
                self.collapsed_subagent_nodes.clear();
                self.connection.session_list.clear();
                self.fallback_session.reset_ui_caches(cx);
                self.fallback_session.thread.update(cx, |t, cx| {
                    t.apply_event(&event);
                    cx.notify();
                });
                if let Some(reason) = reason {
                    self.connection.last_error = Some(reason.clone());
                }
            }
            AgentEvent::SessionCreated {
                session_id,
                config_options,
                ..
            } => {
                let sid = session_id.clone();
                let opts = config_options.clone();
                self.connection.set_active_session_id(sid.clone());
                self.connection
                    .session_list
                    .ensure_present(&sid, &self.cwd, None);
                self.active_session_id = Some(sid.clone());
                let session = self.ensure_open_session(&sid, window, cx);
                session.has_unread = false;
                let change = session.thread.update(cx, |t, cx| {
                    let c = t.apply_event(&event);
                    cx.notify();
                    c
                });
                if matches!(change, ThreadChange::Reset) {
                    session.reset_ui_caches(cx);
                }
                session.apply_config_options(opts, window, cx);
            }
            AgentEvent::SessionResuming { session_id, title } => {
                let sid = session_id.clone();
                self.connection.set_active_session_id(sid.clone());
                self.connection
                    .session_list
                    .ensure_present(&sid, &self.cwd, title.clone());
                self.active_session_id = Some(sid.clone());
                let session = self.ensure_open_session(&sid, window, cx);
                session.has_unread = false;
                let change = session.thread.update(cx, |t, cx| {
                    let c = t.apply_event(&event);
                    cx.notify();
                    c
                });
                if matches!(change, ThreadChange::Reset) {
                    session.reset_ui_caches(cx);
                }
            }
            AgentEvent::SessionResumed {
                session_id,
                title,
                config_options,
                ..
            } => {
                let sid = session_id.clone();
                let opts = config_options.clone();
                self.connection.set_active_session_id(sid.clone());
                self.connection
                    .session_list
                    .ensure_present(&sid, &self.cwd, title.clone());
                self.active_session_id = Some(sid.clone());
                let session = self.ensure_open_session(&sid, window, cx);
                session.has_unread = false;
                session.thread.update(cx, |t, cx| {
                    t.apply_event(&event);
                    cx.notify();
                });
                session.apply_config_options(opts, window, cx);
            }
            AgentEvent::SessionClosed { session_id } => {
                self.remove_open_session(session_id);
            }
            AgentEvent::SessionsListed {
                sessions,
                next_cursor,
                append,
            } => {
                self.connection.session_list.apply_listed(
                    sessions.clone(),
                    next_cursor.clone(),
                    *append,
                );
                if let Some(active_sid) = self.connection.active_session_id().map(str::to_string) {
                    let active_title = self
                        .active_thread_entity()
                        .read(cx)
                        .title()
                        .map(str::to_string);
                    self.connection
                        .session_list
                        .ensure_present(&active_sid, &self.cwd, active_title);
                }
            }
            AgentEvent::SessionDeleted { session_id } => {
                if self.renaming_session_id.as_deref() == Some(session_id.as_str()) {
                    self.renaming_session_id = None;
                }
                self.connection.session_list.remove(session_id);
                self.remove_open_session(session_id);
            }
            AgentEvent::SessionArchived {
                session_id,
                archived,
            } => {
                self.connection.session_list.set_archived(session_id, *archived);
                if *archived {
                    self.remove_open_session(session_id);
                }
            }
            AgentEvent::SessionInfoUpdated {
                session_id,
                title,
                updated_at,
            } => {
                self.connection
                    .session_list
                    .apply_info_update(session_id, title, updated_at);
                if let Some(session) = self.open_sessions.get(session_id) {
                    session.thread.update(cx, |t, cx| {
                        t.apply_event(&event);
                        cx.notify();
                    });
                }
            }
            AgentEvent::ElicitationCompleted { .. } => {
                for session in self.open_sessions.values_mut() {
                    let change = session.thread.update(cx, |t, cx| {
                        let c = t.apply_event(&event);
                        cx.notify();
                        c
                    });
                    if !matches!(change, ThreadChange::None) {
                        session.sync_active_elicitation(window, cx);
                    }
                }
            }
            AgentEvent::Error(err) => {
                self.connection.session_list.set_loading(false);
                if !self.connection.is_connected() {
                    self.connection.last_error = Some(err.clone());
                } else if let Some(sid) = self.active_session_id.clone() {
                    self.apply_routed_session_event(sid, event, window, cx);
                }
            }
            AgentEvent::McpMessageHandled { .. } => {}
            // Bare session-scoped event (e.g., from headless UI tests or unrouted elicitation):
            // route to the currently active session.
            _ => {
                if let Some(sid) = self.active_session_id.clone() {
                    self.apply_routed_session_event(sid, event, window, cx);
                } else {
                    self.apply_event_to_fallback(event, window, cx);
                }
            }
        }
    }

    fn apply_routed_session_event(
        &mut self,
        session_id: String,
        event: AgentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_focused = self.active_session_id.as_deref() == Some(session_id.as_str());
        let became_idle = matches!(
            &event,
            AgentEvent::SessionState(SessionActivity::Idle { .. })
        );
        let updated_config_opts = match &event {
            AgentEvent::ConfigOptionsUpdated(opts) => Some(opts.clone()),
            _ => None,
        };
        let is_error = matches!(&event, AgentEvent::Error(_));

        let queued_to_dispatch = {
            let session = self.ensure_open_session(&session_id, window, cx);
            if is_error {
                session.message_queue.cancel_pending_steer();
            }
            if let Some(opts) = updated_config_opts {
                session.apply_config_options(opts, window, cx);
            }

            let viewed_sid = session.viewed_subagent_id.clone();
            let change = session.thread.update(cx, |thread, cx| {
                let c = thread.apply_event_for_view(&event, viewed_sid.as_deref());
                cx.notify();
                c
            });

            if matches!(change, ThreadChange::Reset) {
                session.reset_ui_caches(cx);
            } else {
                session.sync_tool_diff_state(&change, cx);
                session.sync_active_elicitation(window, cx);
                let auto_changed = {
                    let root = session.thread.read(cx);
                    let viewed = session.viewed_thread(root);
                    session.entry_view_state.sync_auto_expand_thought(viewed)
                };
                let expected_len = session
                    .viewed_thread(session.thread.read(cx))
                    .entries()
                    .len();
                session.sync_scroller(change.clone(), &auto_changed, expected_len, cx);

                if !is_focused
                    && matches!(change, ThreadChange::Appended(_) | ThreadChange::Updated(_))
                    && !session.thread.read(cx).is_replaying()
                {
                    session.has_unread = true;
                }
            }

            if became_idle
                && !session.thread.read(cx).is_replaying()
                && let Some(queued) = session.message_queue.on_turn_idle()
            {
                Some(queued)
            } else {
                None
            }
        };

        if self.connection.is_connected()
            && let Some(queued) = queued_to_dispatch
        {
            self.dispatch_prompt_for_session(
                Some(session_id),
                queued.content,
                queued.files,
                queued.skills,
                cx,
            );
        }
    }

    fn apply_event_to_fallback(
        &mut self,
        event: AgentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let viewed_sid = self.fallback_session.viewed_subagent_id.clone();
        let change = self.fallback_session.thread.update(cx, |thread, cx| {
            let c = thread.apply_event_for_view(&event, viewed_sid.as_deref());
            cx.notify();
            c
        });
        self.fallback_session.sync_tool_diff_state(&change, cx);
        self.fallback_session.sync_active_elicitation(window, cx);
        let expected_len = self
            .fallback_session
            .viewed_thread(self.fallback_session.thread.read(cx))
            .entries()
            .len();
        self.fallback_session
            .sync_scroller(change, &[], expected_len, cx);
    }

    fn remove_open_session(&mut self, session_id: &str) {
        self.open_sessions.remove(session_id);
        self.collapsed_subagent_nodes.remove(session_id);
        if self.active_session_id.as_deref() == Some(session_id) {
            let next = self.open_sessions.keys().next().cloned();
            self.active_session_id = next.clone();
            if let Some(next_sid) = next {
                if let Some(s) = self.open_sessions.get_mut(&next_sid) {
                    s.has_unread = false;
                }
                self.connection.set_active_session_id(next_sid);
            }
        }
    }

    fn record_incoming_event(&mut self, event: &AgentEvent, cx: &mut Context<Self>) {
        let (direction, kind, summary) = match event {
            AgentEvent::SessionEvent {
                session_id,
                event: inner,
            } => {
                let (dir, k, sum) = describe_incoming_event(inner);
                (dir, k, format!("[{}] {sum}", short_sid(session_id)))
            }
            other => describe_incoming_event(other),
        };

        self.connection.debug_log.update(cx, |log, cx| {
            log.push(direction, kind, summary);
            cx.notify();
        });
    }

    pub(crate) fn record_outgoing(
        &mut self,
        kind: &str,
        summary: impl Into<String>,
        cx: &mut Context<Self>,
    ) {
        self.connection.record_outgoing(kind, summary, cx);
    }

    pub(crate) fn respond_elicitation(
        &mut self,
        request_id: u64,
        decision: ElicitationDecision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for session in self.open_sessions.values_mut() {
            session.thread.update(cx, |thread, cx| {
                if thread.resolve_elicitation(request_id).is_some() {
                    cx.notify();
                }
            });
            if session
                .active_elicitation
                .as_ref()
                .is_some_and(|(id, _, _)| *id == request_id)
            {
                session.active_elicitation = None;
            }
            session.sync_active_elicitation(window, cx);
        }
        let label = match &decision {
            ElicitationDecision::Accept(vals) => {
                format!("#{request_id} accept ({} fields)", vals.len())
            }
            ElicitationDecision::Decline => format!("#{request_id} decline"),
            ElicitationDecision::Cancel => format!("#{request_id} cancel"),
        };
        self.record_outgoing("elicitation/respond", label, cx);
        let _ = self.connection.send(AgentRequest::RespondElicitation {
            request_id,
            decision,
        });
        cx.notify();
    }

    fn dispatch_prompt(
        &mut self,
        content: String,
        files: Vec<PathBuf>,
        skills: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let target_sid = self.active_session_id.clone();
        self.dispatch_prompt_for_session(target_sid, content, files, skills, cx);
    }

    fn dispatch_prompt_for_session(
        &mut self,
        session_id: Option<String>,
        content: String,
        files: Vec<PathBuf>,
        skills: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.record_outgoing(
            "session/prompt",
            if skills.is_empty() {
                format!("{} chars, {} file(s)", content.len(), files.len())
            } else {
                format!(
                    "{} chars, {} file(s), {} skill(s): {}",
                    content.len(),
                    files.len(),
                    skills.len(),
                    skills.join(", ")
                )
            },
            cx,
        );
        let display_content = if skills.is_empty() {
            content.clone()
        } else {
            let prefix = skills
                .iter()
                .map(|s| format!("[skill: {s}]"))
                .collect::<Vec<_>>()
                .join(" ");
            if content.trim().is_empty() {
                prefix
            } else {
                format!("{prefix}\n{content}")
            }
        };
        let send_res = self.connection.send(AgentRequest::Prompt {
            session_id: session_id.clone(),
            content,
            files: files.clone(),
            skills,
        });

        let session = match session_id.as_deref() {
            Some(sid) if self.open_sessions.contains_key(sid) => {
                self.open_sessions.get_mut(sid).expect("open session")
            }
            _ => self.active_session_mut(),
        };

        let change = match send_res {
            Ok(_) => session.thread.update(cx, |thread, cx| {
                let c = thread.push_user_message(display_content, files);
                cx.notify();
                c
            }),
            Err(e) => session.thread.update(cx, |thread, cx| {
                let c = thread.push_error(format!("Failed to send prompt: {e}"));
                cx.notify();
                c
            }),
        };
        let is_viewing_root = session.viewed_subagent_id.is_none();
        if is_viewing_root {
            let auto_changed = session
                .entry_view_state
                .sync_auto_expand_thought(session.thread.read(cx));
            let expected_len = session.thread.read(cx).entries().len();
            session.sync_scroller(change, &auto_changed, expected_len, cx);
        }
    }

    pub(crate) fn set_boolean_config_option(
        &mut self,
        config_id: String,
        value: bool,
        cx: &mut Context<Self>,
    ) {
        let session_id = self.active_session_id.clone();
        self.record_outgoing(
            "session/set_config_option",
            format!("{config_id}={value}"),
            cx,
        );
        let _ = self.connection.send(AgentRequest::SetConfigOption {
            session_id,
            config_id,
            value: ConfigOptionValueUi::Boolean(value),
        });
        cx.notify();
    }

    pub(crate) fn cancel_tool_call(&mut self, tool_call_id: String, cx: &mut Context<Self>) {
        let session_id = self.active_session_id.clone();
        self.record_outgoing("tool_call/cancel", tool_call_id.clone(), cx);
        let _ = self.connection.send(AgentRequest::CancelToolCall {
            session_id,
            tool_call_id,
        });
        cx.notify();
    }

    pub(crate) fn cancel_terminal(&mut self, terminal_id: String, cx: &mut Context<Self>) {
        let session_id = self.active_session_id.clone();
        self.record_outgoing("terminal/cancel", terminal_id.clone(), cx);
        let _ = self.connection.send(AgentRequest::CancelTerminal {
            session_id,
            terminal_id,
        });
        cx.notify();
    }

    pub(crate) fn inspect_subagent(
        &mut self,
        session_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let session = self.active_session_mut();
        let next =
            session_id.filter(|sid| session.thread.read(cx).session_id() != Some(sid.as_str()));
        if session.viewed_subagent_id == next {
            return;
        }
        session.viewed_subagent_id = next;
        let len = session
            .viewed_thread(session.thread.read(cx))
            .entries()
            .len();
        if len > 0 {
            session.sync_tool_diff_state(&ThreadChange::Appended(0..len), cx);
        }
        session.scroller.update(cx, |scroller, cx| {
            scroller.reset(len, cx);
        });
        cx.notify();
    }

    pub(crate) fn inspect_subagent_in_session(
        &mut self,
        root_session_id: &str,
        subagent_id: String,
        cx: &mut Context<Self>,
    ) {
        if self.active_session_id.as_deref() != Some(root_session_id) {
            self.focus_open_session(root_session_id, cx);
        }
        self.inspect_subagent(Some(subagent_id), cx);
    }

    pub(crate) fn toggle_sidebar_tree_node(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.collapsed_subagent_nodes.remove(&session_id) {
            self.collapsed_subagent_nodes.insert(session_id);
        }
        cx.notify();
    }

    pub(crate) fn cancel_subagent(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        self.record_outgoing("session/cancel", format!("subagent {session_id}"), cx);
        let _ = self
            .connection
            .send(AgentRequest::CancelSubagent { session_id });
        cx.notify();
    }

    pub(crate) fn toggle_compaction(
        &mut self,
        entry_ix: usize,
        compaction_id: &str,
        cx: &mut Context<Self>,
    ) {
        let session = self.active_session_mut();
        session.entry_view_state.toggle_compaction(compaction_id);
        session.scroller.update(cx, |scroller, cx| {
            if entry_ix < scroller.item_count() {
                scroller.remeasure_items(entry_ix..entry_ix + 1, cx);
            }
        });
        cx.notify();
    }

    pub(crate) fn open_file_location(
        &mut self,
        path: PathBuf,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        open_file_viewer_sheet(path, line, window, cx);
    }

    // ========================================================================
    // User Actions (Connection, Sessions, Composer, Overlays)
    // ========================================================================

    pub(crate) fn connect_agent(&mut self, cx: &mut Context<Self>) {
        let command = self.command_input.read(cx).value().trim().to_string();
        if command.is_empty() {
            self.connection.last_error =
                Some("Enter an ACP v2 agent command to connect.".to_string());
            cx.notify();
            return;
        }
        self.connection.active_profile_id = None;
        self.connection.last_error = None;
        self.record_outgoing("connect", command.clone(), cx);
        let _ = self.connection.send(AgentRequest::Connect {
            target: AgentLaunchTarget::CommandLine(command),
            cwd: self.cwd.clone(),
            setup: self.session_setup.clone(),
        });
        cx.notify();
    }

    pub(crate) fn connect_selected_profile(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected_profile_id.clone() else {
            return;
        };
        self.connect_profile_by_id(&id, cx);
    }

    pub(crate) fn connect_profile_by_id(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(profile) = self.agent_profiles.find(id).cloned() else {
            return;
        };
        match profile.to_launch_target() {
            Ok(target) => {
                self.selected_profile_id = Some(profile.id.clone());
                self.connection.active_profile_id = Some(profile.id);
                self.connection.last_error = None;
                self.record_outgoing("connect", target.display_label(), cx);
                let _ = self.connection.send(AgentRequest::Connect {
                    target,
                    cwd: self.cwd.clone(),
                    setup: self.session_setup.clone(),
                });
            }
            Err(err) => {
                self.connection.last_error = Some(err.to_string());
            }
        }
        cx.notify();
    }

    fn apply_profile_default_config_options(
        &mut self,
        session_id: &str,
        options: &[ConfigOptionUi],
        cx: &mut Context<Self>,
    ) {
        let Some(profile_id) = self.connection.active_profile_id.as_deref() else {
            return;
        };
        let Some(profile) = self.agent_profiles.find(profile_id) else {
            return;
        };
        if profile.default_config_options.is_empty() {
            return;
        }
        let defaults = profile.default_config_options.clone();
        for opt in options {
            let Some(saved_val) = defaults.get(&opt.id) else {
                continue;
            };
            match (&opt.kind, saved_val) {
                (
                    ConfigOptionKindUi::Select {
                        current_value,
                        options: items,
                    },
                    serde_json::Value::String(target_val),
                ) if target_val != current_value
                    && items.iter().any(|item| &item.value == target_val) =>
                {
                    self.record_outgoing(
                        "session/set_config_option",
                        format!("{}={target_val} (profile default)", opt.id),
                        cx,
                    );
                    let _ = self.connection.send(AgentRequest::SetConfigOption {
                        session_id: Some(session_id.to_string()),
                        config_id: opt.id.clone(),
                        value: ConfigOptionValueUi::Id(target_val.clone()),
                    });
                }
                (
                    ConfigOptionKindUi::Boolean { current_value },
                    serde_json::Value::Bool(target_val),
                ) if target_val != current_value => {
                    self.record_outgoing(
                        "session/set_config_option",
                        format!("{}={target_val} (profile default)", opt.id),
                        cx,
                    );
                    let _ = self.connection.send(AgentRequest::SetConfigOption {
                        session_id: Some(session_id.to_string()),
                        config_id: opt.id.clone(),
                        value: ConfigOptionValueUi::Boolean(*target_val),
                    });
                }
                _ => {}
            }
        }
    }

    pub(crate) fn save_active_config_as_profile_defaults(&mut self, cx: &mut Context<Self>) {
        let Some(profile_id) = self.connection.active_profile_id.clone() else {
            return;
        };
        let Some(mut profile) = self.agent_profiles.find(&profile_id).cloned() else {
            return;
        };
        let config_options = self
            .active_thread_entity()
            .read(cx)
            .config_options()
            .to_vec();
        let mut defaults = BTreeMap::new();
        for opt in config_options {
            match opt.kind {
                ConfigOptionKindUi::Select { current_value, .. } => {
                    defaults.insert(opt.id, serde_json::Value::String(current_value));
                }
                ConfigOptionKindUi::Boolean { current_value } => {
                    defaults.insert(opt.id, serde_json::Value::Bool(current_value));
                }
            }
        }
        profile.default_config_options = defaults;
        self.agent_profiles.upsert(profile);
        if let Err(err) = self.agent_profiles.save() {
            self.connection.last_error = Some(format!("Failed to save profile defaults: {err}"));
        }
        cx.notify();
    }

    pub(crate) fn upsert_agent_profile(
        &mut self,
        profile: AgentProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let id = profile.id.clone();
        self.agent_profiles.upsert(profile);
        self.agent_profiles.save()?;
        self.selected_profile_id = Some(id);
        self.sync_profile_select(window, cx);
        cx.notify();
        Ok(())
    }

    pub(crate) fn ensure_registry_agent_profile(
        &mut self,
        agent: &RegistryAgent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<String> {
        if let Some(existing) = self.agent_profiles.find_by_registry_id(&agent.id) {
            return Ok(existing.id.clone());
        }
        let id = self.agent_profiles.unique_id_for_name(&agent.id);
        let profile = AgentProfile::registry(
            id.clone(),
            agent.name.clone(),
            agent.id.clone(),
            BTreeMap::new(),
        );
        self.upsert_agent_profile(profile, window, cx)?;
        Ok(id)
    }

    pub(crate) fn delete_agent_profile(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        if self.agent_profiles.remove(id) {
            self.agent_profiles.save()?;
            if self.selected_profile_id.as_deref() == Some(id) {
                self.selected_profile_id = self
                    .agent_profiles
                    .default_profile()
                    .map(|p| p.id.clone());
            }
            self.sync_profile_select(window, cx);
            cx.notify();
        }
        Ok(())
    }

    pub(crate) fn set_default_agent_profile(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        self.agent_profiles.set_default(Some(id.clone()));
        self.agent_profiles.save()?;
        self.selected_profile_id = Some(id);
        self.sync_profile_select(window, cx);
        cx.notify();
        Ok(())
    }

    fn sync_profile_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let labels: Vec<SharedString> = self
            .agent_profiles
            .profiles()
            .iter()
            .map(|p| SharedString::from(p.name.clone()))
            .collect();
        let selected_ix = self.selected_profile_id.as_deref().and_then(|id| {
            self.agent_profiles
                .profiles()
                .iter()
                .position(|p| p.id == id)
                .map(IndexPath::new)
        });
        self.profile_select.update(cx, |state, cx| {
            state.set_items(labels, window, cx);
            state.set_selected_index(selected_ix, window, cx);
        });
    }

    pub(crate) fn open_agents_manager_sheet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = cx.entity().clone();
        let config_path = self.agent_profiles.path().display().to_string();
        open_agents_manager_sheet(chat, config_path, window, cx);
    }

    pub(crate) fn open_session_setup_sheet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = cx.entity().clone();
        let initial = self.session_setup.clone();
        open_session_setup_sheet(chat, initial, window, cx);
    }

    pub(crate) fn open_settings_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chat = cx.entity().clone();
        let chat_for_defaults = chat.clone();
        let connected_agent_name = match &self.connection.status {
            ConnectionStatus::Connected { agent_name, .. } => Some(agent_name.clone()),
            _ => None,
        };
        let can_save_agent_defaults = self.connection.is_connected()
            && self.connection.active_profile_id.is_some()
            && !self
                .active_thread_entity()
                .read(cx)
                .config_options()
                .is_empty();
        let ctx = SettingsSheetContext {
            settings: self.settings_store.settings().clone(),
            settings_path: self.settings_store.path().display().to_string(),
            connected_agent_name,
            can_save_agent_defaults,
        };

        let on_save = Rc::new(
            move |new_settings: AppSettings, window: &mut Window, cx: &mut gpui_kit::App| {
                chat.update(cx, |this, cx| {
                    this.apply_settings(new_settings, window, cx);
                });
            },
        );

        let on_save_defaults = can_save_agent_defaults.then(|| {
            Rc::new(move |_window: &mut Window, cx: &mut gpui_kit::App| {
                chat_for_defaults.update(cx, |this, cx| {
                    this.save_active_config_as_profile_defaults(cx);
                });
            }) as Rc<dyn Fn(&mut Window, &mut gpui_kit::App)>
        });

        open_settings_sheet(ctx, on_save, on_save_defaults, window, cx);
    }

    pub(crate) fn apply_settings(
        &mut self,
        new_settings: AppSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_open = new_settings.sidebar_open;
        let show_archived_changed =
            self.connection.session_list.show_archived() != new_settings.show_archived_sessions;
        self.connection
            .session_list
            .set_show_archived(new_settings.show_archived_sessions);
        match new_settings.theme {
            ThemePreference::Light => change_color_mode(ThemeMode::Light, window, cx),
            ThemePreference::Dark => change_color_mode(ThemeMode::Dark, window, cx),
            ThemePreference::System => {}
        }
        self.session_setup.additional_directories =
            new_settings.default_additional_directories.clone();
        self.session_setup.system_prompt = new_settings.default_system_prompt.clone();

        *self.settings_store.settings_mut() = new_settings;
        if let Err(err) = self.settings_store.save() {
            self.connection.last_error = Some(format!("Failed to save settings: {err}"));
        }
        if show_archived_changed && self.connection.is_connected() {
            self.refresh_sessions(cx);
        }
        cx.notify();
    }

    pub(crate) fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chat = cx.entity().clone();
        let thread = self.active_thread_entity().read(cx);
        let snapshot = PaletteSnapshot {
            is_connected: self.connection.is_connected(),
            can_fork: self.capabilities.can_fork_session,
            is_dark_mode: cx.theme().mode.is_dark(),
            sidebar_open: self.sidebar_open,
            profiles: self
                .agent_profiles
                .profiles()
                .iter()
                .map(|p| (p.id.clone(), p.name.clone(), p.display_command()))
                .collect(),
            sessions: self
                .connection
                .session_list
                .sessions()
                .iter()
                .map(|s| (s.session_id.clone(), s.display_title()))
                .collect(),
            slash_commands: thread
                .available_commands()
                .iter()
                .filter(|c| !c.is_skill)
                .map(|c| (c.name.clone(), c.description.clone()))
                .collect(),
            skills: thread
                .available_commands()
                .iter()
                .filter(|c| c.is_skill)
                .map(|c| (c.name.clone(), c.description.clone()))
                .collect(),
        };

        let on_action = Rc::new(
            move |action: PaletteAction, window: &mut Window, cx: &mut gpui_kit::App| {
                chat.update(cx, |this, cx| {
                    this.handle_palette_action(action, window, cx);
                });
            },
        );
        open_command_palette(snapshot, on_action, window, cx);
    }

    pub(crate) fn handle_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PaletteAction::ConnectProfile(id) => self.connect_profile_by_id(&id, cx),
            PaletteAction::ResumeSession(sid) => {
                if let Some(summary) = self
                    .connection
                    .session_list
                    .sessions()
                    .iter()
                    .find(|s| s.session_id == sid)
                    .cloned()
                {
                    self.resume_session(summary, cx);
                }
            }
            PaletteAction::NewSession => {
                if self.connection.is_connected() {
                    self.record_outgoing("session/new", "", cx);
                    let _ = self.connection.send(AgentRequest::NewSession {
                        setup: self.session_setup.clone(),
                    });
                    cx.notify();
                }
            }
            PaletteAction::ForkSession => {
                if let Some(sid) = self.connection.active_session_id().map(str::to_string) {
                    self.fork_session(sid, cx);
                }
            }
            PaletteAction::RunSlashCommand(name) => {
                self.insert_slash_command(&name, window, cx);
            }
            PaletteAction::AttachSkill(name) => {
                self.attach_skill(name, cx);
            }
            PaletteAction::ToggleThemeMode => {
                let new_mode = if cx.theme().mode.is_dark() {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                };
                self.set_theme_mode(new_mode, window, cx);
            }
            PaletteAction::ToggleSidebar => {
                self.sidebar_open = !self.sidebar_open;
                self.settings_store.settings_mut().sidebar_open = self.sidebar_open;
                let _ = self.settings_store.save();
                cx.notify();
            }
            PaletteAction::OpenAgentsManager => self.open_agents_manager_sheet(window, cx),
            PaletteAction::OpenSessionSetup => self.open_session_setup_sheet(window, cx),
            PaletteAction::OpenSettings => self.open_settings_sheet(window, cx),
            PaletteAction::OpenDebugLog => self.open_debug_log_sheet(window, cx),
            PaletteAction::SelectCwd => self.prompt_select_cwd(cx),
        }
    }

    pub(crate) fn set_session_setup(
        &mut self,
        setup: SessionSetupOptions,
        start_new_session: bool,
        cx: &mut Context<Self>,
    ) {
        self.settings_store
            .settings_mut()
            .default_additional_directories = setup.additional_directories.clone();
        self.settings_store.settings_mut().default_system_prompt = setup.system_prompt.clone();
        let _ = self.settings_store.save();

        self.session_setup = setup;
        if start_new_session && self.connection.is_connected() {
            self.record_outgoing("session/new", "updated setup", cx);
            let _ = self.connection.send(AgentRequest::NewSession {
                setup: self.session_setup.clone(),
            });
        }
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let is_cmd_or_ctrl = event.keystroke.modifiers.platform || event.keystroke.modifiers.control;
        if is_cmd_or_ctrl && event.keystroke.key.eq_ignore_ascii_case("k") {
            self.open_command_palette(window, cx);
            return;
        }
        if event.keystroke.key == "escape" {
            if self.renaming_session_id.is_some() {
                self.cancel_rename_session(cx);
            } else if !active_slash_matches(self, cx).is_empty() {
                self.active_session_mut().slash_autocomplete_dismissed = true;
                cx.notify();
            } else if self.connection.is_connected()
                && self.active_thread_entity().read(cx).is_running()
            {
                self.cancel_turn(cx);
            }
        }
    }

    fn prompt_select_cwd(&mut self, cx: &mut Context<Self>) {
        let options = PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select working directory".into()),
        };

        let paths_receiver = cx.prompt_for_paths(options);

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths_receiver.await
                && let Some(dir) = paths.into_iter().next()
            {
                cx.update(|cx| {
                    let _ = this.update(cx, |chat, cx| {
                        chat.cwd = dir.clone();
                        chat.settings_store.settings_mut().last_cwd = Some(dir);
                        let _ = chat.settings_store.save();
                        if chat.connection.is_connected() {
                            chat.refresh_sessions(cx);
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    pub(crate) fn on_select_cwd(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompt_select_cwd(cx);
    }

    pub(crate) fn on_connect_click(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.connection.is_connected()
            || self.connection.is_connecting()
            || self.connection.is_auth_required()
        {
            self.record_outgoing("disconnect", "user requested", cx);
            let _ = self.connection.send(AgentRequest::Disconnect);
        } else {
            self.connect_agent(cx);
        }
    }

    fn on_logout_click(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.connection.can_logout() {
            self.record_outgoing("auth/logout", "", cx);
            let _ = self.connection.send(AgentRequest::Logout);
            cx.notify();
        }
    }

    pub(crate) fn on_retry_session(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.record_outgoing("retry_session", "", cx);
        let _ = self.connection.send(AgentRequest::RetrySession);
        cx.notify();
    }

    pub(crate) fn cancel_turn(&mut self, cx: &mut Context<Self>) {
        let session_id = self.active_session_id.clone();
        if !self.active_session().message_queue.is_empty() {
            self.active_session_mut().message_queue.pause();
        }
        self.record_outgoing("session/cancel", "", cx);
        let _ = self.connection.send(AgentRequest::Cancel { session_id });
        cx.notify();
    }

    pub(crate) fn on_cancel_turn(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_turn(cx);
    }

    pub(crate) fn submit_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }

        let mut text = self.active_session().text_input.read(cx).text().to_string();
        let mut skills = std::mem::take(&mut self.active_session_mut().selected_skills);

        // If the user typed `/skill-name ...` where `skill-name` matches an agent-advertised
        // ACP Agent Skill, promote it to a structured `SkillReference` content block.
        if let Some(after_slash) = text.trim_start().strip_prefix('/') {
            let token_end = after_slash
                .find(char::is_whitespace)
                .unwrap_or(after_slash.len());
            let token = &after_slash[..token_end];
            let matched_skill = self
                .active_thread_entity()
                .read(cx)
                .available_commands()
                .iter()
                .find(|c| c.is_skill && c.name.eq_ignore_ascii_case(token))
                .map(|c| c.name.clone());
            if let Some(skill_name) = matched_skill {
                if !skills.iter().any(|s| s == &skill_name) {
                    skills.push(skill_name);
                }
                text = after_slash[token_end..].trim_start().to_string();
            }
        }

        if text.trim().is_empty() && skills.is_empty() {
            return;
        }

        let files = std::mem::take(&mut self.active_session_mut().attached_files);
        let is_running = self.active_thread_entity().read(cx).is_running();

        if is_running {
            self.active_session_mut()
                .message_queue
                .enqueue(text, files, skills);
        } else {
            self.dispatch_prompt(text, files, skills, cx);
        }

        let session = self.active_session_mut();
        session.slash_autocomplete_dismissed = false;
        session.text_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        cx.notify();
    }

    pub(crate) fn on_submit_prompt(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_prompt(window, cx);
    }

    pub(crate) fn select_available_command(
        &mut self,
        cmd: &SlashCommandUi,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if cmd.is_skill {
            self.attach_skill(cmd.name.clone(), cx);
            let current = self.active_session().text_input.read(cx).text().to_string();
            let trimmed = current.trim_start();
            if trimmed.starts_with('/') && !trimmed.chars().any(char::is_whitespace) {
                self.active_session().text_input.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                });
            }
            self.active_session_mut().slash_autocomplete_dismissed = false;
            cx.notify();
        } else {
            self.insert_slash_command(&cmd.name, window, cx);
        }
    }

    pub(crate) fn attach_skill(&mut self, name: String, cx: &mut Context<Self>) {
        let skills = &mut self.active_session_mut().selected_skills;
        if !name.trim().is_empty() && !skills.iter().any(|s| s == &name) {
            skills.push(name);
            cx.notify();
        }
    }

    pub(crate) fn remove_selected_skill(&mut self, index: usize, cx: &mut Context<Self>) {
        let skills = &mut self.active_session_mut().selected_skills;
        if index < skills.len() {
            skills.remove(index);
            cx.notify();
        }
    }

    pub(crate) fn insert_slash_command(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.active_session().text_input.read(cx).text().to_string();
        let trimmed = current.trim_start();
        let next = if trimmed.is_empty() || (trimmed.starts_with('/') && !trimmed.contains(' ')) {
            format!("/{name} ")
        } else {
            format!("/{name} {trimmed}")
        };
        let session = self.active_session_mut();
        session.slash_autocomplete_dismissed = true;
        session.text_input.update(cx, |input, cx| {
            input.set_value(&next, window, cx);
        });
        cx.notify();
    }

    pub(crate) fn send_queued_now(&mut self, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        let session_id = self.active_session_id.clone();
        let is_running = self.active_thread_entity().read(cx).is_running();
        if let Some(queued) = self
            .active_session_mut()
            .message_queue
            .request_send_front_now(is_running)
        {
            self.dispatch_prompt(queued.content, queued.files, queued.skills, cx);
        } else if is_running {
            let _ = self.connection.send(AgentRequest::Cancel { session_id });
        }
        cx.notify();
    }

    pub(crate) fn toggle_queue_paused(&mut self, cx: &mut Context<Self>) {
        let paused = self.active_session().message_queue.is_paused();
        if paused {
            self.active_session_mut().message_queue.resume();
            if self.connection.is_connected()
                && !self.active_thread_entity().read(cx).is_running()
                && let Some(queued) = self.active_session_mut().message_queue.on_turn_idle()
            {
                self.dispatch_prompt(queued.content, queued.files, queued.skills, cx);
            }
        } else {
            self.active_session_mut().message_queue.pause();
        }
        cx.notify();
    }

    pub(crate) fn remove_queued_message(&mut self, id: QueueEntryId, cx: &mut Context<Self>) {
        self.active_session_mut().message_queue.remove(id);
        cx.notify();
    }

    pub(crate) fn respond_permission(
        &mut self,
        request_id: u64,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        for session in self.open_sessions.values() {
            session.thread.update(cx, |thread, cx| {
                if thread.resolve_permission(request_id).is_some() {
                    cx.notify();
                }
            });
        }
        let _ = self.connection.send(AgentRequest::RespondPermission {
            request_id,
            decision,
        });
        cx.notify();
    }

    pub(crate) fn toggle_tool_call(
        &mut self,
        entry_ix: usize,
        tool_call_id: &str,
        default_open: bool,
        cx: &mut Context<Self>,
    ) {
        let session = self.active_session_mut();
        session
            .entry_view_state
            .toggle_tool_call(tool_call_id, default_open);
        session.scroller.update(cx, |scroller, cx| {
            if entry_ix < scroller.item_count() {
                scroller.remeasure_items(entry_ix..entry_ix + 1, cx);
            }
        });
        cx.notify();
    }

    pub(crate) fn toggle_thinking_block(
        &mut self,
        entry_ix: usize,
        chunk_ix: usize,
        cx: &mut Context<Self>,
    ) {
        let session = self.active_session_mut();
        session
            .entry_view_state
            .toggle_thinking_block((entry_ix, chunk_ix));
        session.scroller.update(cx, |scroller, cx| {
            if entry_ix < scroller.item_count() {
                scroller.remeasure_items(entry_ix..entry_ix + 1, cx);
            }
        });
        cx.notify();
    }

    pub(crate) fn open_debug_log_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        open_debug_log_sheet(self, window, cx);
    }

    pub fn toggle_sidebar(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.settings_store.settings_mut().sidebar_open = self.sidebar_open;
        let _ = self.settings_store.save();
        cx.notify();
    }

    fn set_theme_mode(&mut self, new_mode: ThemeMode, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_store.settings_mut().theme = if new_mode.is_dark() {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        };
        let _ = self.settings_store.save();
        change_color_mode(new_mode, window, cx);
    }

    pub fn change_mode(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let new_mode = if cx.theme().mode.is_dark() {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        self.set_theme_mode(new_mode, window, cx);
    }

    pub fn new_session(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        self.record_outgoing("session/new", "", cx);
        let _ = self.connection.send(AgentRequest::NewSession {
            setup: self.session_setup.clone(),
        });
        cx.notify();
    }

    pub(crate) fn close_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        self.record_outgoing("session/close", session_id.clone(), cx);
        let _ = self
            .connection
            .send(AgentRequest::CloseSession { session_id });
        cx.notify();
    }

    pub(crate) fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        let filter_cwd = self.connection.session_list.filter_cwd();
        let show_archived = self.connection.session_list.show_archived();
        self.connection.session_list.set_loading(true);
        self.record_outgoing(
            "session/list",
            if filter_cwd { "cwd" } else { "all" },
            cx,
        );
        let _ = self.connection.send(AgentRequest::ListSessions {
            filter_cwd,
            cursor: None,
            show_archived,
        });
        cx.notify();
    }

    pub(crate) fn load_more_sessions(&mut self, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        let Some(cursor) = self
            .connection
            .session_list
            .next_cursor()
            .map(str::to_string)
        else {
            return;
        };
        let filter_cwd = self.connection.session_list.filter_cwd();
        let show_archived = self.connection.session_list.show_archived();
        self.connection.session_list.set_loading(true);
        self.record_outgoing("session/list", "next page", cx);
        let _ = self.connection.send(AgentRequest::ListSessions {
            filter_cwd,
            cursor: Some(cursor),
            show_archived,
        });
        cx.notify();
    }

    pub(crate) fn toggle_session_cwd_filter(&mut self, cx: &mut Context<Self>) {
        let next = !self.connection.session_list.filter_cwd();
        self.connection.session_list.set_filter_cwd(next);
        self.refresh_sessions(cx);
    }

    pub(crate) fn toggle_show_archived_sessions(&mut self, cx: &mut Context<Self>) {
        let next = !self.connection.session_list.show_archived();
        self.connection.session_list.set_show_archived(next);
        self.settings_store.settings_mut().show_archived_sessions = next;
        let _ = self.settings_store.save();
        self.refresh_sessions(cx);
    }

    pub(crate) fn resume_session(&mut self, session: SessionSummary, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        if self.active_session_id.as_deref() == Some(session.session_id.as_str()) {
            if self.active_session().viewed_subagent_id.is_some() {
                self.inspect_subagent(None, cx);
            }
            return;
        }
        // Instant in-memory switch if this session is already open!
        if self.open_sessions.contains_key(&session.session_id) {
            self.focus_open_session(&session.session_id, cx);
            return;
        }
        self.record_outgoing("session/resume", session.session_id.clone(), cx);
        let _ = self.connection.send(AgentRequest::ResumeSession {
            session_id: session.session_id,
            cwd: session.cwd,
            title: session.title,
            cursor: None,
            setup: self.session_setup.clone(),
        });
        cx.notify();
    }

    pub(crate) fn fork_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        let cursor_id = self
            .open_sessions
            .get(&session_id)
            .and_then(|s| s.thread.read(cx).replay_cursor().map(str::to_string));
        let cwd = self
            .connection
            .session_list
            .sessions()
            .iter()
            .find(|s| s.session_id == session_id)
            .map(|s| s.cwd.clone());
        self.record_outgoing("session/fork", session_id.clone(), cx);
        let _ = self.connection.send(AgentRequest::ForkSession {
            session_id,
            cwd,
            cursor_id,
            setup: self.session_setup.clone(),
        });
        cx.notify();
    }

    pub(crate) fn start_rename_session(
        &mut self,
        session_id: String,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.renaming_session_id = Some(session_id);
        self.rename_session_input.update(cx, |input, cx| {
            input.set_value(current_title, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn commit_rename_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.renaming_session_id.take() else {
            return;
        };
        let title = self
            .rename_session_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        self.rename_session_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        if title.is_empty() || !self.connection.is_connected() {
            cx.notify();
            return;
        }
        self.record_outgoing("session/set_title", format!("{session_id} -> {title}"), cx);
        let _ = self
            .connection
            .send(AgentRequest::SetSessionTitle { session_id, title });
        cx.notify();
    }

    pub(crate) fn cancel_rename_session(&mut self, cx: &mut Context<Self>) {
        self.renaming_session_id = None;
        cx.notify();
    }

    pub(crate) fn archive_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        self.record_outgoing("session/archive", session_id.clone(), cx);
        let _ = self
            .connection
            .send(AgentRequest::ArchiveSession { session_id });
        cx.notify();
    }

    pub(crate) fn unarchive_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        self.record_outgoing("session/unarchive", session_id.clone(), cx);
        let _ = self
            .connection
            .send(AgentRequest::UnarchiveSession { session_id });
        cx.notify();
    }

    pub(crate) fn submit_prompt_suggestion(&mut self, prompt: String, cx: &mut Context<Self>) {
        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() || !self.connection.is_connected() {
            return;
        }
        if self.active_thread_entity().read(cx).is_running() {
            self.active_session_mut()
                .message_queue
                .enqueue(trimmed, Vec::new(), Vec::new());
            cx.notify();
        } else {
            self.dispatch_prompt(trimmed, Vec::new(), Vec::new(), cx);
            cx.notify();
        }
    }

    pub(crate) fn delete_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if !self.connection.is_connected() {
            return;
        }
        self.record_outgoing("session/delete", session_id.clone(), cx);
        let _ = self
            .connection
            .send(AgentRequest::DeleteSession { session_id });
        cx.notify();
    }

    pub(crate) fn attachment_label(&self) -> String {
        match self.active_session().attached_files.len() {
            0 => "Attach file".to_string(),
            1 => "1 file".to_string(),
            n => format!("{n} files"),
        }
    }

    pub(crate) fn on_attach_file(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let options = PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Select files to attach".into()),
        };

        let paths_receiver = cx.prompt_for_paths(options);

        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths_receiver.await {
                cx.update(|cx| {
                    let _ = this.update(cx, |chat, cx| {
                        chat.active_session_mut().attached_files.extend(paths);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    pub(crate) fn remove_attached_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let files = &mut self.active_session_mut().attached_files;
        if index < files.len() {
            files.remove(index);
            cx.notify();
        }
    }
}

fn short_sid(sid: &str) -> &str {
    sid.get(..8).unwrap_or(sid)
}

fn describe_incoming_event(event: &AgentEvent) -> (DebugDirection, &'static str, String) {
    match event {
        AgentEvent::Connecting { command } => {
            (DebugDirection::System, "connecting", command.clone())
        }
        AgentEvent::AuthRequired { agent_name, .. } => {
            (DebugDirection::Incoming, "auth_required", agent_name.clone())
        }
        AgentEvent::AuthInProgress { method_name } => {
            (DebugDirection::System, "auth_login", method_name.clone())
        }
        AgentEvent::Connected {
            agent_name,
            session_id,
            ..
        } => (
            DebugDirection::Incoming,
            "connected",
            format!("{agent_name} (session {session_id})"),
        ),
        AgentEvent::Disconnected { reason } => (
            DebugDirection::System,
            "disconnected",
            reason.clone().unwrap_or_else(|| "clean".to_string()),
        ),
        AgentEvent::SessionCreated { session_id, .. } => {
            (DebugDirection::Incoming, "session/new", session_id.clone())
        }
        AgentEvent::SessionResuming { session_id, .. } => (
            DebugDirection::System,
            "session/resume",
            format!("replaying {session_id}"),
        ),
        AgentEvent::SessionResumed { session_id, .. } => (
            DebugDirection::Incoming,
            "session/resumed",
            session_id.clone(),
        ),
        AgentEvent::SessionClosed { session_id } => (
            DebugDirection::Incoming,
            "session/close",
            session_id.clone(),
        ),
        AgentEvent::SessionEvent {
            session_id,
            event: inner,
        } => {
            let (dir, kind, sum) = describe_incoming_event(inner);
            (dir, kind, format!("[{}] {sum}", short_sid(session_id)))
        }
        AgentEvent::SessionsListed {
            sessions,
            next_cursor,
            ..
        } => (
            DebugDirection::Incoming,
            "session/list",
            format!(
                "{} session(s){}",
                sessions.len(),
                if next_cursor.is_some() { " (+more)" } else { "" }
            ),
        ),
        AgentEvent::SessionDeleted { session_id } => (
            DebugDirection::Incoming,
            "session/delete",
            session_id.clone(),
        ),
        AgentEvent::SessionArchived {
            session_id,
            archived,
        } => (
            DebugDirection::Incoming,
            if *archived {
                "session/archive"
            } else {
                "session/unarchive"
            },
            session_id.clone(),
        ),
        AgentEvent::SessionInfoUpdated { session_id, .. } => (
            DebugDirection::Incoming,
            "session_info_update",
            session_id.clone(),
        ),
        AgentEvent::PromptAccepted { message_id } => (
            DebugDirection::Incoming,
            "prompt_accepted",
            message_id.clone(),
        ),
        AgentEvent::UserMessageChunk { message_id, text } => (
            DebugDirection::Incoming,
            "user_message_chunk",
            format!("{message_id} (+{} chars)", text.len()),
        ),
        AgentEvent::UserMessagePatch { message_id, .. } => (
            DebugDirection::Incoming,
            "user_message",
            message_id.clone(),
        ),
        AgentEvent::AgentMessageChunk { message_id, text } => (
            DebugDirection::Incoming,
            "agent_message_chunk",
            format!("{message_id} (+{} chars)", text.len()),
        ),
        AgentEvent::AgentImageChunk {
            message_id,
            mime_type,
            ..
        } => (
            DebugDirection::Incoming,
            "agent_image",
            format!("{message_id} ({mime_type})"),
        ),
        AgentEvent::AgentMessagePatch { message_id, .. } => (
            DebugDirection::Incoming,
            "agent_message",
            message_id.clone(),
        ),
        AgentEvent::AgentThoughtChunk { message_id, text } => (
            DebugDirection::Incoming,
            "agent_thought_chunk",
            format!("{message_id} (+{} chars)", text.len()),
        ),
        AgentEvent::AgentThoughtPatch { message_id, .. } => (
            DebugDirection::Incoming,
            "agent_thought",
            message_id.clone(),
        ),
        AgentEvent::ToolCallUpdate { id, .. } => {
            (DebugDirection::Incoming, "tool_call_update", id.clone())
        }
        AgentEvent::ToolCallContentChunk { id, .. } => (
            DebugDirection::Incoming,
            "tool_call_content_chunk",
            id.clone(),
        ),
        AgentEvent::TerminalUpdated { terminal_id, .. } => (
            DebugDirection::Incoming,
            "terminal_update",
            terminal_id.clone(),
        ),
        AgentEvent::TerminalOutputChunk { terminal_id, bytes } => (
            DebugDirection::Incoming,
            "terminal_output_chunk",
            format!("{terminal_id} (+{} bytes)", bytes.len()),
        ),
        AgentEvent::CompactionUpdate { id, .. } => {
            (DebugDirection::Incoming, "compaction_update", id.clone())
        }
        AgentEvent::CompactionSummaryChunk { id, text } => (
            DebugDirection::Incoming,
            "compaction_summary_chunk",
            format!("{id} (+{} chars)", text.len()),
        ),
        AgentEvent::SessionState(activity) => (
            DebugDirection::Incoming,
            "state_update",
            match activity {
                SessionActivity::Running => "running".to_string(),
                SessionActivity::RequiresAction => "requires_action".to_string(),
                SessionActivity::Idle { stop_reason } => {
                    format!("idle ({})", stop_reason.as_deref().unwrap_or("none"))
                }
            },
        ),
        AgentEvent::ReplayComplete => (
            DebugDirection::Incoming,
            "replay_complete",
            "history replayed".to_string(),
        ),
        AgentEvent::ConfigOptionsUpdated(opts) => (
            DebugDirection::Incoming,
            "config_option_update",
            format!("{} option(s)", opts.len()),
        ),
        AgentEvent::AvailableCommandsUpdated(cmds) => (
            DebugDirection::Incoming,
            "available_commands_update",
            format!("{} command(s)", cmds.len()),
        ),
        AgentEvent::PromptSuggestionsUpdated(suggestions) => (
            DebugDirection::Incoming,
            "prompt_suggestions_update",
            format!("{} suggestion(s)", suggestions.len()),
        ),
        AgentEvent::CursorUpdated { session_id, cursor } => (
            DebugDirection::Incoming,
            "cursor_update",
            format!("{session_id} -> {}", cursor.as_deref().unwrap_or("none")),
        ),
        AgentEvent::UsageUpdated { used, size, .. } => (
            DebugDirection::Incoming,
            "usage_update",
            format!("{used} / {size} tokens"),
        ),
        AgentEvent::PlanUpdated(p) => (
            DebugDirection::Incoming,
            "plan_update",
            p.plan_id.clone(),
        ),
        AgentEvent::PlanRemoved { plan_id } => (
            DebugDirection::Incoming,
            "plan_removed",
            plan_id.clone(),
        ),
        AgentEvent::PermissionRequested(p) => (
            DebugDirection::Incoming,
            "request_permission",
            format!("#{} {}", p.request_id, p.title),
        ),
        AgentEvent::PermissionCancelled { request_id } => (
            DebugDirection::Incoming,
            "$/cancel_request",
            format!("permission #{request_id}"),
        ),
        AgentEvent::ElicitationRequested(e) => (
            DebugDirection::Incoming,
            "elicitation/create",
            format!("#{} {}", e.request_id, e.message),
        ),
        AgentEvent::ElicitationCancelled { request_id } => (
            DebugDirection::Incoming,
            "$/cancel_request",
            format!("elicitation #{request_id}"),
        ),
        AgentEvent::ElicitationCompleted { elicitation_id } => (
            DebugDirection::Incoming,
            "elicitation/complete",
            elicitation_id.clone(),
        ),
        AgentEvent::SubagentUpdated {
            parent_session_id,
            session_id,
            title,
            ..
        } => (
            DebugDirection::Incoming,
            "subagent_update",
            match title {
                FieldPatch::Set(t) => format!("{parent_session_id} -> {session_id} ({t})"),
                _ => format!("{parent_session_id} -> {session_id}"),
            },
        ),
        AgentEvent::SessionMessagePatch { message_id, .. } => (
            DebugDirection::Incoming,
            "session_message",
            message_id.clone(),
        ),
        AgentEvent::SessionMessageChunk { message_id, text } => (
            DebugDirection::Incoming,
            "session_message_chunk",
            format!("{message_id} (+{} chars)", text.len()),
        ),
        AgentEvent::SubagentEvent { session_id, event } => (
            DebugDirection::Incoming,
            "subagent/update",
            format!("{session_id}: {}", summarize_subagent_event(event)),
        ),
        AgentEvent::McpMessageHandled {
            server_id,
            method,
            is_error,
        } => (
            DebugDirection::Incoming,
            "mcp/message",
            format!(
                "{server_id}: {method}{}",
                if *is_error { " (error)" } else { "" }
            ),
        ),
        AgentEvent::Notice(msg) => (DebugDirection::Incoming, "notice", msg.clone()),
        AgentEvent::Error(err) => (DebugDirection::System, "error", err.clone()),
    }
}

fn summarize_subagent_event(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentMessageChunk { .. } => "agent_message_chunk",
        AgentEvent::AgentMessagePatch { .. } => "agent_message",
        AgentEvent::AgentThoughtChunk { .. } => "agent_thought_chunk",
        AgentEvent::AgentThoughtPatch { .. } => "agent_thought",
        AgentEvent::ToolCallUpdate { .. } => "tool_call_update",
        AgentEvent::ToolCallContentChunk { .. } => "tool_call_content_chunk",
        AgentEvent::TerminalUpdated { .. } => "terminal_update",
        AgentEvent::TerminalOutputChunk { .. } => "terminal_output_chunk",
        AgentEvent::SessionState(_) => "state_update",
        AgentEvent::SubagentUpdated { .. } => "subagent_update",
        AgentEvent::SessionMessagePatch { .. } => "session_message",
        AgentEvent::SessionMessageChunk { .. } => "session_message_chunk",
        AgentEvent::UsageUpdated { .. } => "usage_update",
        AgentEvent::PlanUpdated(_) => "plan_update",
        AgentEvent::PlanRemoved { .. } => "plan_removed",
        AgentEvent::Notice(_) => "notice",
        _ => "update",
    }
}

impl Render for ChatAI {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.active_session();
        let items_len = active.viewed_thread(active.thread.read(cx)).entries().len();
        let viewed_subagent_id = active.viewed_subagent_id.clone();
        let active_scroller = active.scroller.clone();
        let active_title = active.thread.read(cx).title().map(str::to_string);

        let is_connected = self.connection.is_connected();
        let is_auth_required = self.connection.is_auth_required();
        let can_logout = self.connection.can_logout();

        let cwd_label = self
            .cwd
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| self.cwd.display().to_string());
        let cwd_tooltip = format!("Working directory: {} (click to change)", self.cwd.display());

        let title_text = match &self.connection.status {
            ConnectionStatus::Disconnected => "ChatAI (ACP v2)".to_string(),
            ConnectionStatus::Connecting(cmd) => format!("Connecting: {cmd}..."),
            ConnectionStatus::AuthRequired {
                agent_name,
                agent_version,
                ..
            } => match agent_version {
                Some(ver) => format!("{agent_name} v{ver} (Sign in required)"),
                None => format!("{agent_name} (Sign in required)"),
            },
            ConnectionStatus::Connected {
                agent_name,
                agent_version,
                ..
            } => {
                let base = match agent_version {
                    Some(ver) => format!("{agent_name} v{ver}"),
                    None => agent_name.clone(),
                };
                match active_title {
                    Some(t) if !t.trim().is_empty() => format!("{base} — {t}"),
                    _ => base,
                }
            }
        };

        let sidebar_toggle = Button::new("toggle-sidebar")
            .icon(Icon::new(if self.sidebar_open {
                IconName::PanelLeftClose
            } else {
                IconName::PanelLeftOpen
            }))
            .small()
            .ghost()
            .cursor_pointer()
            .tooltip(if self.sidebar_open {
                "Hide sessions sidebar"
            } else {
                "Show sessions sidebar"
            })
            .on_click(cx.listener(Self::toggle_sidebar));

        let theme_toggle = Button::new("theme-mode")
            .map(|this| {
                if cx.theme().mode.is_dark() {
                    this.icon(Icon::empty().path("icons/sun.svg"))
                } else {
                    this.icon(Icon::empty().path("icons/moon.svg"))
                }
            })
            .small()
            .tooltip("Change mode")
            .ghost()
            .cursor_pointer()
            .on_click(cx.listener(Self::change_mode));

        let new_session_btn = Button::new("new-session")
            .icon(Icon::empty().path("icons/square-pen.svg"))
            .tooltip("New ACP session")
            .small()
            .ghost()
            .cursor_pointer()
            .on_click(cx.listener(Self::new_session));

        let logout_btn = Button::new("logout-agent")
            .small()
            .outline()
            .cursor_pointer()
            .label("Sign out")
            .on_click(cx.listener(Self::on_logout_click));

        let disconnect_btn = Button::new("disconnect-agent")
            .small()
            .outline()
            .cursor_pointer()
            .label("Disconnect")
            .on_click(cx.listener(Self::on_connect_click));

        let palette_btn = Button::new("open-command-palette")
            .icon(Icon::new(IconName::Search))
            .small()
            .ghost()
            .cursor_pointer()
            .tooltip("Command Palette (Cmd+K / Ctrl+K)")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_command_palette(window, cx);
            }));

        let cwd_btn = Button::new("select-cwd")
            .icon(Icon::new(IconName::Folder))
            .small()
            .outline()
            .cursor_pointer()
            .label(cwd_label)
            .tooltip(cwd_tooltip)
            .on_click(cx.listener(Self::on_select_cwd));

        let setup_btn = Button::new("open-session-setup")
            .icon(Icon::new(IconName::FolderOpen))
            .small()
            .outline()
            .cursor_pointer()
            .label("Context")
            .tooltip("Configure additional directories, system prompt & MCP servers")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_session_setup_sheet(window, cx);
            }));

        let agents_btn = Button::new("open-agents-manager")
            .icon(Icon::new(IconName::Bot))
            .small()
            .outline()
            .cursor_pointer()
            .label("Agents")
            .tooltip("Manage saved ACP agents & browse ACP Registry")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_agents_manager_sheet(window, cx);
            }));

        let settings_btn = Button::new("open-settings")
            .icon(Icon::new(IconName::Settings))
            .small()
            .ghost()
            .cursor_pointer()
            .tooltip("Application settings")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_settings_sheet(window, cx);
            }));

        let header = TitleBar::new().child(
            h_flex()
                .w_full()
                .py_1()
                .pr_1()
                .justify_between()
                .items_center()
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(sidebar_toggle)
                        .child(Label::new(title_text).id("header-title")),
                )
                .child(
                    div()
                        .pr(px(5.0))
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(palette_btn)
                        .child(cwd_btn)
                        .child(setup_btn)
                        .child(agents_btn)
                        .when(is_connected, |d| d.child(new_session_btn))
                        .when(can_logout, |d| d.child(logout_btn))
                        .when(is_connected || is_auth_required, |d| {
                            d.child(disconnect_btn)
                        })
                        .child(settings_btn)
                        .child(theme_toggle),
                ),
        );

        let connect_bar = render_connect_bar(self, cx);

        let sidebar = self
            .sidebar_open
            .then(|| render_sessions_sidebar(self, cx));
        let empty_content = render_empty_state(self, cx);
        let auth_card = render_auth_card(self, cx);
        let permission_bar = render_permission_bar(self, cx);
        let elicitation_card = render_elicitation_card(self, cx);
        let plan_bar = render_plan_bar(self, cx);
        let queue_bar = render_message_queue_bar(self, cx);
        let composer = render_composer(self, cx);
        let status_bar = render_status_bar(self, cx);

        let subagent_chrome = viewed_subagent_id.as_ref().map(|sub_sid| {
            let root = self.active_thread_entity().read(cx);
            let crumbs = root.breadcrumb_path(sub_sid).unwrap_or_else(|| {
                vec![
                    (String::new(), "Main session".to_string()),
                    (sub_sid.clone(), sub_sid.clone()),
                ]
            });
            let parent_sub_id = root.find_parent_subagent_id(sub_sid);
            let viewed = self.viewed_thread(root);
            let is_running = viewed.is_running();
            let requires_action = viewed.requires_action();
            let can_cancel = viewed.can_cancel();
            let description = viewed.description().map(str::to_string);
            let cancel_sid = sub_sid.clone();

            let mut crumb_row = h_flex().items_center().gap_1().flex_wrap().min_w_0();
            let last_ix = crumbs.len().saturating_sub(1);
            for (ix, (cid, label)) in crumbs.into_iter().enumerate() {
                if ix > 0 {
                    crumb_row = crumb_row.child(
                        Icon::new(IconName::ChevronRight)
                            .xsmall()
                            .text_color(cx.theme().muted_foreground),
                    );
                }
                if ix == last_ix {
                    crumb_row = crumb_row.child(
                        Label::new(label)
                            .id(("subagent-crumb-active", ix))
                            .text_xs(),
                    );
                } else {
                    let target = if ix == 0 { None } else { Some(cid) };
                    crumb_row = crumb_row.child(
                        Button::new(SharedString::from(format!("subagent-crumb-{ix}")))
                            .xsmall()
                            .outline()
                            .cursor_pointer()
                            .label(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.inspect_subagent(target.clone(), cx);
                            })),
                    );
                }
            }

            let status_tag = if requires_action {
                Tag::warning().outline().xsmall().child("Needs action")
            } else if is_running {
                Tag::info().outline().xsmall().child("Running")
            } else {
                Tag::secondary().outline().xsmall().child("Idle")
            };

            let back_target = parent_sub_id.clone();
            let header_bar = div()
                .id("subagent-breadcrumb-bar")
                .mb_2()
                .px_3()
                .py_2()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().secondary)
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .min_w_0()
                                .child(
                                    Button::new("subagent-back-to-parent")
                                        .xsmall()
                                        .outline()
                                        .cursor_pointer()
                                        .icon(Icon::new(IconName::ArrowLeft))
                                        .label("Back")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.inspect_subagent(back_target.clone(), cx);
                                        })),
                                )
                                .when(is_running && !requires_action, |r| {
                                    r.child(Spinner::new().xsmall())
                                })
                                .child(crumb_row)
                                .child(status_tag),
                        )
                        .when(can_cancel && is_running, |r| {
                            r.child(
                                Button::new("subagent-view-cancel")
                                    .xsmall()
                                    .danger()
                                    .cursor_pointer()
                                    .label("Cancel subagent")
                                    .tooltip("Cancel this subagent's current work (session/cancel)")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cancel_subagent(cancel_sid.clone(), cx);
                                    })),
                            )
                        }),
                )
                .when_some(description.filter(|d| !d.trim().is_empty()), |d, desc| {
                    d.child(
                        Label::new(desc)
                            .id("subagent-view-desc")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                });

            let footer_back = parent_sub_id;
            let readonly_footer = div()
                .id("subagent-readonly-footer")
                .px_3()
                .py_2()
                .rounded_xl()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().secondary)
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .child(Icon::new(IconName::Bot).xsmall())
                        .child(
                            Label::new(
                                "Inspecting subagent session (read-only) — prompts are sent to the parent session.",
                            )
                            .id("subagent-readonly-label")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                        ),
                )
                .child(
                    Button::new("subagent-return-parent")
                        .xsmall()
                        .outline()
                        .cursor_pointer()
                        .label("Return to parent")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.inspect_subagent(footer_back.clone(), cx);
                        })),
                );

            (header_bar, readonly_footer)
        });

        let (subagent_header, subagent_footer) = match subagent_chrome {
            Some((h, f)) => (Some(h), Some(f)),
            None => (None, None),
        };

        let main_pane = div()
            .p_2()
            .v_flex()
            .flex_grow(1.0)
            .min_w_0()
            .h_full()
            .when(!is_connected && !is_auth_required, |d| d.child(connect_bar))
            .when_some(subagent_header, |d, bar| d.child(bar))
            .when(items_len == 0, |d| d.child(empty_content))
            .when(items_len > 0, |d| {
                d.child(
                    div().p_2().flex_grow(1.0).size_full().flex().child(
                        MessageScroller::new(
                            "chat-scroller",
                            active_scroller,
                            cx.processor(|this, ix, _window, cx| render_entry(this, ix, cx)),
                        )
                        .with_bottom_fade(cx.theme().background)
                        .size_full(),
                    ),
                )
            })
            .when_some(self.connection.last_error.clone(), |d, err| {
                d.child(div().mb_2().child(Alert::error("acp-error", err)))
            })
            .when_some(auth_card, |d, card| d.child(card))
            .when_some(permission_bar, |d, bar| d.child(bar))
            .when_some(elicitation_card, |d, card| d.child(card))
            .when_some(plan_bar, |d, bar| d.child(bar))
            .when_some(queue_bar, |d, bar| d.child(bar))
            .when_some(subagent_footer, |d, footer| d.child(footer))
            .when(viewed_subagent_id.is_none(), |d| d.child(composer));

        div()
            .v_flex()
            .size_full()
            .on_key_down(cx.listener(Self::on_key_down))
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_grow(1.0)
                    .min_h_0()
                    .w_full()
                    .when_some(sidebar, |d, sb| d.child(sb))
                    .child(main_pane),
            )
            .child(status_bar)
    }
}
