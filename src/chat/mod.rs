mod connection;
mod events;
mod profiles;
mod session_view;
mod sessions;
#[cfg(test)]
mod ui_tests;

pub(crate) use connection::{AgentConnection, ConnectionId};
pub(crate) use session_view::OpenSession;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use async_channel::{Receiver, Sender, unbounded};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window,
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
    actions::WORKSPACE_CONTEXT,
    handler::{handle_incoming, handle_outgoing},
    services::agent::{
        AcpLaunchConfig, AgentEvent, AgentLaunchTarget, AgentProfileStore, AgentRequest,
        ConnectionStatus, RegistryIndex, SessionCapabilitiesInfo, SessionSetupOptions,
    },
    settings::{AppSettingsStore, ThemePreference},
    theme::{apply_font_scale, change_color_mode},
    thread::{AcpThread, DebugLog, SessionListState},
    ui::{
        agents::render_connect_bar,
        composer::render_composer,
        overlays::{
            render_auth_card, render_elicitation_card, render_message_queue_bar,
            render_permission_bar, render_plan_bar,
        },
        sidebar::render_sessions_sidebar,
        status_bar::render_status_bar,
        transcript::{render_empty_state, render_entry, render_transcript_search_bar},
    },
};

/// Viewport width (in logical pixels) below which the sessions sidebar auto-collapses.
pub(crate) const NARROW_SIDEBAR_BREAKPOINT_PX: f32 = 840.0;

/// Compute updated `(sidebar_open, narrow_auto_collapsed)` when the window viewport
/// crosses [`NARROW_SIDEBAR_BREAKPOINT_PX`], preserving the user's persisted setting.
pub(crate) fn apply_responsive_sidebar_width(
    width_px: f32,
    prev_width_px: Option<f32>,
    sidebar_open: bool,
    narrow_auto_collapsed: bool,
) -> (bool, bool) {
    let is_narrow = width_px < NARROW_SIDEBAR_BREAKPOINT_PX;
    let was_narrow = prev_width_px.is_some_and(|w| w < NARROW_SIDEBAR_BREAKPOINT_PX);
    if is_narrow && (!was_narrow || prev_width_px.is_none()) {
        if sidebar_open {
            return (false, true);
        }
    } else if !is_narrow && was_narrow && narrow_auto_collapsed {
        return (true, false);
    }
    (sidebar_open, narrow_auto_collapsed)
}

pub struct ChatAI {
    focus_handle: FocusHandle,
    pub(crate) command_input: Entity<InputState>,
    pub(crate) profile_select: Entity<SelectState<Vec<SharedString>>>,
    pub(crate) agent_profiles: AgentProfileStore,
    pub(crate) settings_store: AppSettingsStore,
    pub(crate) settings_save_lock: Arc<Mutex<()>>,
    pub(crate) settings_save_gen: Arc<AtomicU64>,
    pub(crate) registry_cache: Option<RegistryIndex>,
    pub(crate) registry_icons: BTreeMap<String, PathBuf>,
    pub(crate) mcp_registry_cache: Vec<mcp_registry::ServerResponse>,
    pub(crate) mcp_registry_next_cursor: Option<String>,
    pub(crate) mcp_registry_base_url: Option<String>,
    pub(crate) selected_profile_id: Option<String>,
    pub(crate) session_setup: SessionSetupOptions,
    pub(crate) renaming_session_id: Option<String>,
    pub(crate) rename_session_input: Entity<InputState>,
    pub(crate) sidebar_search_input: Entity<InputState>,
    /// Live parallel ACP v2 agent connections hosted in this workspace (always non-empty).
    pub(crate) connections: Vec<AgentConnection>,
    /// Currently focused agent connection displayed in the main workspace & sidebar.
    pub(crate) active_connection_id: ConnectionId,
    next_connection_id: ConnectionId,
    pub(crate) sidebar_open: bool,
    /// True when the sidebar was automatically hidden by narrow-window responsive layout.
    pub(crate) narrow_auto_collapsed: bool,
    last_viewport_size: Option<(f32, f32)>,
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

        // Apply persisted theme preference and font scale on startup
        match settings_store.settings().theme {
            ThemePreference::Light => change_color_mode(ThemeMode::Light, window, cx),
            ThemePreference::Dark => change_color_mode(ThemeMode::Dark, window, cx),
            ThemePreference::System => {}
        }
        apply_font_scale(settings_store.settings().font_scale, cx);

        let (event_tx, event_rx) = unbounded::<AgentEvent>();
        let (request_tx, request_rx) = unbounded::<AgentRequest>();

        // Spawn ACP v2 worker on background executor
        cx.background_executor()
            .spawn(handle_outgoing(request_rx, event_tx))
            .detach();

        let auto_cmd = launch_config.agent_command.clone();
        let mut this = Self::new_with_channels(
            launch_config,
            agent_profiles,
            settings_store,
            request_tx,
            event_rx,
            window,
            cx,
        );

        this.maybe_auto_connect_on_startup(auto_cmd, cx);

        this
    }

    /// Auto-connect on startup using `--agent`/`ACP_AGENT` when explicitly passed,
    /// or the saved default agent profile when `settings.auto_connect_default_agent` is enabled.
    pub(crate) fn maybe_auto_connect_on_startup(
        &mut self,
        cli_agent_command: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(command) = cli_agent_command
            && !command.trim().is_empty()
        {
            let setup = self.session_setup.clone();
            let target = AgentLaunchTarget::CommandLine(command.clone());
            let conn = self.active_connection_mut();
            conn.active_profile_id = None;
            conn.last_connect_target = Some(target.clone());
            conn.pending_reconnect_session_id = None;
            conn.label = command.clone();
            let cwd = conn.cwd.clone();
            conn.record_outgoing("connect", command, cx);
            let _ = conn.send(AgentRequest::Connect { target, cwd, setup });
            cx.notify();
            return;
        }

        if self.settings_store.settings().auto_connect_default_agent
            && let Some(default_id) = self.agent_profiles.default_profile().map(|p| p.id.clone())
        {
            self.connect_profile_by_id(&default_id, cx);
        }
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
        let first_conn_id: ConnectionId = 1;
        // Spawn foreground event consumer for the initial connection
        let incoming_task = cx.spawn_in(window, async move |this, cx| {
            handle_incoming(this, first_conn_id, event_rx, cx).await;
        });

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
            |this, entity, event: &SelectEvent<Vec<SharedString>>, _window, cx| {
                if let SelectEvent::Confirm(Some(selected_name)) = event {
                    let selected_row = entity.read(cx).selected_index(cx).map(|ix| ix.row);
                    let matched = selected_row
                        .and_then(|row| this.agent_profiles.profiles().get(row))
                        .or_else(|| {
                            this.agent_profiles
                                .profiles()
                                .iter()
                                .find(|p| p.name == selected_name.as_ref())
                        });
                    if let Some(profile) = matched {
                        this.selected_profile_id = Some(profile.id.clone());
                        cx.notify();
                    }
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

        let sidebar_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter sessions..."));
        cx.subscribe_in(
            &sidebar_search_input,
            window,
            |_this, _entity, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        )
        .detach();

        let initial_settings = settings_store.settings().clone();
        let mut session_list = SessionListState::default();
        session_list.set_show_archived(initial_settings.show_archived_sessions);

        let initial_setup = SessionSetupOptions {
            additional_directories: initial_settings.default_additional_directories.clone(),
            system_prompt: initial_settings.default_system_prompt.clone(),
            mcp_servers: initial_settings.enabled_mcp_servers(),
        };

        let fallback_session = OpenSession::new(first_conn_id, None, None, window, cx);
        let mut connection = AgentConnection::new(
            first_conn_id,
            "Agent 1".to_string(),
            launch_config.cwd,
            request_tx,
            session_list,
            fallback_session,
            debug_log,
            incoming_task,
        );
        connection.collapsed_dir_groups = initial_settings
            .collapsed_dir_groups
            .iter()
            .map(|p| crate::thread::normalize_dir_key(p))
            .collect();
        let focus_handle = cx.focus_handle();

        Self {
            focus_handle,
            command_input,
            profile_select,
            agent_profiles,
            settings_store,
            settings_save_lock: Arc::new(Mutex::new(())),
            settings_save_gen: Arc::new(AtomicU64::new(0)),
            registry_cache: None,
            registry_icons: BTreeMap::new(),
            mcp_registry_cache: Vec::new(),
            mcp_registry_next_cursor: None,
            mcp_registry_base_url: None,
            selected_profile_id,
            session_setup: initial_setup,
            renaming_session_id: None,
            rename_session_input,
            sidebar_search_input,
            connections: vec![connection],
            active_connection_id: first_conn_id,
            next_connection_id: first_conn_id + 1,
            sidebar_open: initial_settings.sidebar_open,
            narrow_auto_collapsed: false,
            last_viewport_size: None,
        }
    }

    // ========================================================================
    // Multi-Connection & Multi-Session Accessors
    // ========================================================================

    pub(crate) fn active_connection(&self) -> &AgentConnection {
        self.connections
            .iter()
            .find(|c| c.id == self.active_connection_id)
            .unwrap_or_else(|| self.connections.first().expect("at least one connection"))
    }

    pub(crate) fn active_connection_mut(&mut self) -> &mut AgentConnection {
        let target = self.active_connection_id;
        if let Some(pos) = self.connections.iter().position(|c| c.id == target) {
            return &mut self.connections[pos];
        }
        self.connections
            .first_mut()
            .expect("at least one connection")
    }

    pub(crate) fn connection_by_id(&self, id: ConnectionId) -> Option<&AgentConnection> {
        self.connections.iter().find(|c| c.id == id)
    }

    pub(crate) fn connection_by_id_mut(&mut self, id: ConnectionId) -> Option<&mut AgentConnection> {
        self.connections.iter_mut().find(|c| c.id == id)
    }

    pub(crate) fn capabilities(&self) -> &SessionCapabilitiesInfo {
        &self.active_connection().capabilities
    }

    /// Stable element-ID namespace scoped by `(active_connection_id, viewed_session_or_subagent)`
    /// so `TextView` and `MessageScroller` states never bleed across sessions or connections.
    pub(crate) fn active_transcript_scope(&self) -> String {
        let conn = self.active_connection();
        let session = conn.active_session();
        let thread_key = session
            .viewed_subagent_id
            .as_deref()
            .or(session.session_id.as_deref())
            .unwrap_or("fallback");
        format!("c{}-{thread_key}", conn.id)
    }

    /// Spawn a new independent ACP v2 worker + connection tab and switch focus to it.
    pub(crate) fn new_connection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ConnectionId {
        let (event_tx, event_rx) = unbounded::<AgentEvent>();
        let (request_tx, request_rx) = unbounded::<AgentRequest>();
        cx.background_executor()
            .spawn(handle_outgoing(request_rx, event_tx))
            .detach();
        let cwd = self.active_connection().cwd.clone();
        self.add_connection_with_channels(cwd, request_tx, event_rx, window, cx)
    }

    /// Add a new connection backed by caller-provided channels (used by [`new_connection`]
    /// and headless multi-connection UI tests) and switch focus to it.
    pub(crate) fn add_connection_with_channels(
        &mut self,
        cwd: PathBuf,
        request_tx: Sender<AgentRequest>,
        event_rx: Receiver<AgentEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ConnectionId {
        let id = self.next_connection_id;
        self.next_connection_id += 1;

        let incoming_task = cx.spawn_in(window, async move |this, cx| {
            handle_incoming(this, id, event_rx, cx).await;
        });
        let debug_log = cx.new(|_cx| DebugLog::default());
        let mut session_list = SessionListState::default();
        session_list.set_show_archived(self.settings_store.settings().show_archived_sessions);
        let fallback_session = OpenSession::new(id, None, None, window, cx);
        let label = format!("Agent {id}");

        let mut connection = AgentConnection::new(
            id,
            label,
            cwd,
            request_tx,
            session_list,
            fallback_session,
            debug_log,
            incoming_task,
        );
        connection.collapsed_dir_groups = self
            .settings_store
            .settings()
            .collapsed_dir_groups
            .iter()
            .map(|p| crate::thread::normalize_dir_key(p))
            .collect();
        self.connections.push(connection);
        self.active_connection_id = id;
        self.renaming_session_id = None;
        cx.notify();
        id
    }

    pub(crate) fn switch_connection(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        if self.active_connection_id == id || self.connection_by_id(id).is_none() {
            return;
        }
        self.active_connection_id = id;
        self.renaming_session_id = None;
        if let Some(conn) = self.connection_by_id_mut(id) {
            if let Some(active_sid) = conn.active_session_id.clone()
                && let Some(session) = conn.open_sessions.get_mut(&active_sid)
            {
                session.has_unread = false;
            }
            if let Some(pid) = conn.active_profile_id.clone() {
                self.selected_profile_id = Some(pid);
            }
        }
        cx.notify();
    }

    pub(crate) fn cycle_connection(&mut self, cx: &mut Context<Self>) {
        if self.connections.len() <= 1 {
            return;
        }
        let current_ix = self
            .connections
            .iter()
            .position(|c| c.id == self.active_connection_id)
            .unwrap_or(0);
        let next_id = self.connections[(current_ix + 1) % self.connections.len()].id;
        self.switch_connection(next_id, cx);
    }

    pub(crate) fn close_connection(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        if self.connections.len() <= 1 {
            return;
        }
        let Some(pos) = self.connections.iter().position(|c| c.id == id) else {
            return;
        };
        let conn = self.connections.remove(pos);
        if conn.is_connected() || conn.is_connecting() || conn.is_auth_required() {
            let _ = conn.send(AgentRequest::Disconnect);
        }
        // Dropping `conn` closes its `request_tx` (exiting the background worker) and
        // cancels `_incoming_task`.
        drop(conn);

        if self.active_connection_id == id {
            let next_ix = pos.min(self.connections.len().saturating_sub(1));
            self.active_connection_id = self.connections[next_ix].id;
            self.renaming_session_id = None;
            if let Some(active_sid) = self.active_connection().active_session_id.clone()
                && let Some(session) = self
                    .active_connection_mut()
                    .open_sessions
                    .get_mut(&active_sid)
            {
                session.has_unread = false;
            }
        }
        cx.notify();
    }

    pub(crate) fn active_session(&self) -> &OpenSession {
        self.active_connection().active_session()
    }

    pub(crate) fn active_session_mut(&mut self) -> &mut OpenSession {
        self.active_connection_mut().active_session_mut()
    }

    pub(crate) fn open_session(&self, session_id: &str) -> Option<&OpenSession> {
        self.active_connection().open_session(session_id)
    }

    pub(crate) fn active_thread_entity(&self) -> &Entity<AcpThread> {
        &self.active_session().thread
    }

    /// Return the thread currently displayed in the transcript pane (either the root active
    /// session or an inspected child/descendant subagent session).
    pub(crate) fn viewed_thread<'a>(&self, root: &'a AcpThread) -> &'a AcpThread {
        self.active_session().viewed_thread(root)
    }

    pub(super) fn ensure_open_session_on(
        &mut self,
        connection_id: ConnectionId,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(conn) = self.connection_by_id(connection_id) else {
            return false;
        };
        if conn.open_sessions.contains_key(session_id) {
            return true;
        }
        let caps = conn.capabilities.clone();
        let session = OpenSession::new(
            connection_id,
            Some(session_id.to_string()),
            Some(caps),
            window,
            cx,
        );
        if let Some(conn) = self.connection_by_id_mut(connection_id) {
            conn.open_sessions.insert(session_id.to_string(), session);
            true
        } else {
            false
        }
    }

    pub(crate) fn focus_open_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let switched = {
            let conn = self.active_connection_mut();
            if let Some(session) = conn.open_sessions.get_mut(session_id) {
                session.has_unread = false;
                conn.active_session_id = Some(session_id.to_string());
                true
            } else {
                false
            }
        };
        if switched {
            self.ensure_workspace_files_scanned(cx);
            cx.notify();
        }
    }
    #[inline(never)]
    fn render_title_bar(&self, viewport_width: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let conn = self.active_connection();
        let active_title = conn
            .active_session()
            .thread
            .read(cx)
            .title()
            .map(str::to_string);
        let is_connected = conn.is_connected();
        let is_auth_required = conn.is_auth_required();
        let can_logout = conn.can_logout();
        let can_llm_providers = conn.capabilities.can_llm_providers;

        let title_text = match &conn.status {
            ConnectionStatus::Disconnected => "AgentPool (ACP v2)".to_string(),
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

        let providers_btn = Button::new("open-llm-providers")
            .icon(Icon::new(IconName::Settings2))
            .small()
            .outline()
            .cursor_pointer()
            .label("Providers")
            .tooltip("Configure LLM provider endpoints & headers (providers/*)")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_providers_sheet(window, cx);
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

        TitleBar::new()
            .child(
                h_flex()
                    .w_full()
                    .max_w((viewport_width - px(8.0)).max(px(320.0)))
                    .min_w_0()
                    .overflow_hidden()
                    .py_1()
                    .pr_1()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .items_center()
                            .gap_1()
                            .child(sidebar_toggle)
                            .child(
                                div()
                                    .flex_1()
                                    .w_full()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(
                                        Label::new(title_text)
                                            .id("header-title")
                                            .w_full()
                                            .truncate(),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .pr(px(5.0))
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(palette_btn)
                            .child(setup_btn)
                            .child(agents_btn)
                            .when(is_connected && can_llm_providers, |d| {
                                d.child(providers_btn)
                            })
                            .when(is_connected, |d| d.child(new_session_btn))
                            .when(can_logout, |d| d.child(logout_btn))
                            .when(is_connected || is_auth_required, |d| {
                                d.child(disconnect_btn)
                            })
                            .child(settings_btn)
                            .child(theme_toggle),
                    ),
            )
            .into_any_element()
    }

    #[inline(never)]
    fn render_subagent_chrome(
        &self,
        sub_sid: &str,
        cx: &mut Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let root = self.active_thread_entity().read(cx);
        let crumbs = root.breadcrumb_path(sub_sid).unwrap_or_else(|| {
            vec![
                (String::new(), "Main session".to_string()),
                (sub_sid.to_string(), sub_sid.to_string()),
            ]
        });
        let parent_sub_id = root.find_parent_subagent_id(sub_sid);
        let viewed = self.viewed_thread(root);
        let is_running = viewed.is_running();
        let requires_action = viewed.requires_action();
        let can_cancel = viewed.can_cancel();
        let description = viewed.description().map(str::to_string);
        let cancel_sid = sub_sid.to_string();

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
            })
            .into_any_element();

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
            )
            .into_any_element();

        (header_bar, readonly_footer)
    }

    #[inline(never)]
    fn render_overlays_stack(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let last_error = self.active_connection().last_error.clone();
        let auth_card = render_auth_card(self, cx);
        let permission_bar = render_permission_bar(self, cx);
        let elicitation_card = render_elicitation_card(self, cx);
        let plan_bar = render_plan_bar(self, cx);
        let queue_bar = render_message_queue_bar(self, cx);

        let has_overlays = last_error.is_some()
            || auth_card.is_some()
            || permission_bar.is_some()
            || elicitation_card.is_some()
            || plan_bar.is_some()
            || queue_bar.is_some();

        has_overlays.then(|| {
            div()
                .id("workspace-overlays-stack")
                .flex_shrink_0()
                .max_h(px(340.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .when_some(last_error, |d, err| {
                    d.child(div().mb_2().child(Alert::error("acp-error", err)))
                })
                .when_some(auth_card, |d, card| d.child(card))
                .when_some(permission_bar, |d, bar| d.child(bar))
                .when_some(elicitation_card, |d, card| d.child(card))
                .when_some(plan_bar, |d, bar| d.child(bar))
                .when_some(queue_bar, |d, bar| d.child(bar))
                .into_any_element()
        })
    }
}

impl Render for ChatAI {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let viewport_width = viewport.width;
        let width_px = f32::from(viewport.width);
        let height_px = f32::from(viewport.height);
        if width_px > 0.0 && height_px > 0.0 {
            let prev = self.last_viewport_size;
            let prev_width = prev.map(|(w, _)| w);
            if prev_width != Some(width_px) {
                let (next_open, next_auto) = apply_responsive_sidebar_width(
                    width_px,
                    prev_width,
                    self.sidebar_open,
                    self.narrow_auto_collapsed,
                );
                self.sidebar_open = next_open;
                self.narrow_auto_collapsed = next_auto;
            }
            // Persist user-resized window dimensions off-thread (only after initial paint).
            if let Some((pw, ph)) = prev
                && ((pw - width_px).abs() >= 8.0 || (ph - height_px).abs() >= 8.0)
                && width_px >= 640.0
                && height_px >= 480.0
            {
                let w_u32 = width_px.round() as u32;
                let h_u32 = height_px.round() as u32;
                let settings = self.settings_store.settings_mut();
                if settings.window_width != Some(w_u32) || settings.window_height != Some(h_u32) {
                    settings.window_width = Some(w_u32);
                    settings.window_height = Some(h_u32);
                    self.persist_settings(cx);
                }
            }
            self.last_viewport_size = Some((width_px, height_px));
        }

        let transcript_scope = self.active_transcript_scope();
        let conn = self.active_connection();
        let active = conn.active_session();
        let items_len = active.viewed_thread(active.thread.read(cx)).entries().len();
        let viewed_subagent_id = active.viewed_subagent_id.clone();
        let active_scroller = active.scroller.clone();
        let show_connect_bar = !conn.is_connected() && !conn.is_auth_required();

        let header = self.render_title_bar(viewport_width, cx);
        let connect_bar = show_connect_bar.then(|| render_connect_bar(self, cx));
        let sidebar = self
            .sidebar_open
            .then(|| render_sessions_sidebar(self, cx));
        let search_bar = render_transcript_search_bar(self, cx);
        let empty_content = (items_len == 0).then(|| render_empty_state(self, cx));
        let overlays_stack = self.render_overlays_stack(cx);
        let (subagent_header, subagent_footer) = match viewed_subagent_id.as_deref() {
            Some(sub_sid) => {
                let (h, f) = self.render_subagent_chrome(sub_sid, cx);
                (Some(h), Some(f))
            }
            None => (None, None),
        };
        let composer = viewed_subagent_id
            .is_none()
            .then(|| render_composer(self, cx));
        let status_bar = render_status_bar(self, cx);

        let scroller_id: SharedString = format!("chat-scroller-{transcript_scope}").into();
        let main_pane = div()
            .p_2()
            .v_flex()
            .flex_grow(1.0)
            .min_w_0()
            .min_h_0()
            .h_full()
            .overflow_hidden()
            .when_some(connect_bar, |d, bar| d.child(bar))
            .when_some(subagent_header, |d, bar| d.child(bar))
            .when_some(search_bar, |d, bar| d.child(bar))
            .when_some(empty_content, |d, empty| d.child(empty))
            .when(items_len > 0, |d| {
                d.child(
                    div()
                        .p_2()
                        .flex_grow(1.0)
                        .min_h_0()
                        .size_full()
                        .flex()
                        .child(
                            MessageScroller::new(
                                scroller_id,
                                active_scroller,
                                cx.processor(|this, ix, _window, cx| render_entry(this, ix, cx)),
                            )
                            .with_bottom_fade(cx.theme().background)
                            .size_full(),
                        ),
                )
            })
            .when_some(overlays_stack, |d, stack| d.child(stack))
            .when_some(subagent_footer, |d, footer| d.child(footer))
            .when_some(composer, |d, c| d.child(c));

        div()
            .v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .key_context(WORKSPACE_CONTEXT)
            .on_action(cx.listener(Self::on_action_open_command_palette))
            .on_action(cx.listener(Self::on_action_new_connection))
            .on_action(cx.listener(Self::on_action_next_connection))
            .on_action(cx.listener(Self::on_action_new_session))
            .on_action(cx.listener(Self::on_action_close_active_session))
            .on_action(cx.listener(Self::on_action_fork_active_session))
            .on_action(cx.listener(Self::on_action_find_in_transcript))
            .on_action(cx.listener(Self::on_action_toggle_sidebar))
            .on_action(cx.listener(Self::on_action_open_settings))
            .on_action(cx.listener(Self::on_action_open_agents_manager))
            .on_action(cx.listener(Self::on_action_open_session_setup))
            .on_action(cx.listener(Self::on_action_open_debug_log))
            .on_action(cx.listener(Self::on_action_toggle_theme))
            .on_action(cx.listener(Self::on_action_select_workspace_dir))
            .on_action(cx.listener(Self::on_action_focus_composer))
            .on_action(cx.listener(Self::on_action_cancel_or_dismiss))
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

impl Focusable for ChatAI {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod responsive_tests {
    use super::*;

    #[test]
    fn responsive_sidebar_collapses_below_breakpoint_and_restores_when_widened() {
        // Starts wide with sidebar open -> narrows -> auto-collapses
        let (open, auto) = apply_responsive_sidebar_width(780.0, Some(1080.0), true, false);
        assert!(!open);
        assert!(auto);

        // Widening back above breakpoint restores the auto-collapsed sidebar
        let (open, auto) = apply_responsive_sidebar_width(1080.0, Some(780.0), open, auto);
        assert!(open);
        assert!(!auto);

        // If user explicitly hid the sidebar while wide, narrowing + widening stays closed
        let (open, auto) = apply_responsive_sidebar_width(780.0, Some(1080.0), false, false);
        assert!(!open);
        assert!(!auto);
        let (open, auto) = apply_responsive_sidebar_width(1080.0, Some(780.0), open, auto);
        assert!(!open);
        assert!(!auto);

        // Starting directly in a narrow window auto-collapses an initially-open sidebar
        let (open, auto) = apply_responsive_sidebar_width(720.0, None, true, false);
        assert!(!open);
        assert!(auto);
    }
}
