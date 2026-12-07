mod connection;
mod delegation;
mod events;
mod profiles;
mod session_view;
mod sessions;
#[cfg(test)]
mod ui_tests;

pub(crate) use connection::{AgentConnection, ConnectionId};
use delegation::PendingDelegation;
pub(crate) use session_view::OpenSession;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use async_channel::{Receiver, Sender, unbounded};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window,
    component::{
        ActiveTheme as _, Icon, IconName, IndexPath, Placement, Sizable as _, StyledExt as _,
        ThemeMode, TitleBar,
        alert::Alert,
        button::*,
        dock::{
            DockArea, DockEvent, DockLayout, DockPlacement, DockSkin, DockToggleEvent,
            InsertTarget, NodeId, PaneRef, PanelId, panel_handle,
        },
        h_flex,
        input::{InputEvent, InputState},
        label::Label,
        message_scroller::MessageScroller,
        select::{SelectEvent, SelectState},
        speech::{SpeechEvent, SpeechState},
        spinner::Spinner,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    actions::WORKSPACE_CONTEXT,
    handler::{handle_incoming, handle_outgoing_with_workspace_mcp},
    services::{
        agent::{
            AcpLaunchConfig, AgentEvent, AgentLaunchTarget, AgentProfileStore, AgentRequest,
            AgentSource, ConnectionStatus, RegistryIndex, SessionCapabilitiesInfo,
            SessionSetupOptions, WorkspaceMcpTarget,
        },
        workspace_mcp::{
            WorkspaceAgentProfileInfo, WorkspaceConnectionInfo, WorkspaceMcpAction,
            WorkspaceMcpHttpServer, WorkspaceMcpServer, WorkspaceSessionInfo, WorkspaceSnapshot,
        },
    },
    settings::{AppSettingsStore, SpeechBackend, SpeechSettings, ThemePreference},
    speech::{build_speech_state, merge_dictation_text},
    theme::{apply_font_scale, change_color_mode},
    thread::{AcpThread, DebugLog, SessionListState},
    ui::{
        agents::render_connect_bar,
        composer::render_composer,
        overlays::{
            render_agent_stderr_tail, render_auth_card, render_elicitation_card,
            render_message_queue_bar, render_permission_bar, render_plan_bar,
        },
        panels::{DebugLogPanel, FileViewerPanel, SessionPanel, SidebarPanel},
        status_bar::render_status_bar,
        transcript::{render_empty_state, render_entry, render_transcript_search_bar},
        workspace_panels::{FilesPanel, GitChangesPanel},
    },
};

/// Key identifying a pinned split/tab [`SessionPanel`] so opening the same session or
/// subagent again focuses the existing pane instead of duplicating it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PinnedPaneKey {
    pub(crate) conn_id: ConnectionId,
    pub(crate) session_id: String,
    pub(crate) subagent_id: Option<String>,
}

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
    /// Multi-pane dockable workspace (`DockArea` + `DockSkin`).
    pub(crate) dock_area: Entity<DockArea>,
    /// The primary center [`SessionPanel`], which renders the active session's composer:
    /// composer edits redraw just this pane ([`ChatAI::notify_primary_pane`]).
    pub(crate) primary_panel: gpui_kit::WeakEntity<SessionPanel>,
    _dock_skin: Rc<DockSkin>,
    next_pane_uid: u64,
    /// Open pinned session/subagent split panes indexed by target key.
    pub(crate) open_pinned_panes: HashMap<PinnedPaneKey, PanelId>,
    /// Open docked read-only file viewers indexed by file path.
    pub(crate) open_file_panels: HashMap<PathBuf, PanelId>,
    /// Optional docked right-hand Project Files tree panel.
    pub(crate) files_panel: Option<(PanelId, Entity<FilesPanel>)>,
    /// Optional docked right-hand Git Changes diff panel.
    pub(crate) changes_panel: Option<(PanelId, Entity<GitChangesPanel>)>,
    /// Voice input session state (`gpui-kit` `SpeechState`) driving composer mic & waveform.
    pub(crate) speech_state: Entity<SpeechState>,
    _speech_sub: Subscription,
    /// Composer text snapshot taken when a dictation session started (for live merging / cancel restore).
    pub(crate) speech_draft_prefix: String,
    /// Most recent voice input error shown inline in the composer until dismissed or retried.
    pub(crate) speech_error: Option<String>,
    /// Built-in opt-in `agentpool-workspace` MCP server shared with ACP workers & loopback HTTP.
    pub(crate) workspace_mcp_server: WorkspaceMcpServer,
    /// Ephemeral loopback Streamable HTTP server running while `workspace_mcp_enabled` is true.
    pub(crate) workspace_mcp_http: Option<WorkspaceMcpHttpServer>,
    /// Foreground task draining UI actions dispatched from the built-in workspace MCP server.
    _workspace_mcp_task: Task<()>,
    /// In-flight cross-agent delegations keyed by monotonic `delegation_id`.
    pub(crate) pending_delegations: HashMap<u64, PendingDelegation>,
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
        let (workspace_mcp_server, workspace_mcp_rx) = WorkspaceMcpServer::new();

        // Spawn ACP v2 worker on background executor
        cx.background_executor()
            .spawn(handle_outgoing_with_workspace_mcp(
                request_rx,
                event_tx,
                Some(workspace_mcp_server.clone()),
            ))
            .detach();

        let auto_cmd = launch_config.agent_command.clone();
        let mut this = Self::new_with_channels_and_workspace_mcp(
            launch_config,
            agent_profiles,
            settings_store,
            request_tx,
            event_rx,
            workspace_mcp_server,
            workspace_mcp_rx,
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
            let target = AgentLaunchTarget::from_quick_input(&command);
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
        let (workspace_mcp_server, workspace_mcp_rx) = WorkspaceMcpServer::new();
        Self::new_with_channels_and_workspace_mcp(
            launch_config,
            agent_profiles,
            settings_store,
            request_tx,
            event_rx,
            workspace_mcp_server,
            workspace_mcp_rx,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_channels_and_workspace_mcp(
        launch_config: AcpLaunchConfig,
        agent_profiles: AgentProfileStore,
        settings_store: AppSettingsStore,
        request_tx: Sender<AgentRequest>,
        event_rx: Receiver<AgentEvent>,
        workspace_mcp_server: WorkspaceMcpServer,
        workspace_mcp_rx: Receiver<WorkspaceMcpAction>,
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
                .placeholder("Quick ACP v2 command or ws:// / https:// URL");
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
            workspace_mcp: None,
            local_tools: false,
            local_tools_trust_agent: false,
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
        let chat_entity = cx.entity().clone();

        let (dock_area, dock_skin) = DockSkin::dock_area("workspace-dock", Some(1), window, cx);
        dock_skin.set_close_button_visible(true, cx);
        dock_skin.set_collapsed_tab_bar_visible(false, cx);
        dock_skin.set_toggle_button_visible(false, cx);

        let sidebar_panel = cx.new(|cx| SidebarPanel::new(chat_entity.clone(), cx));
        let primary_panel = cx.new(|cx| SessionPanel::new_primary(chat_entity.clone(), cx));
        let primary_panel_weak = primary_panel.downgrade();
        let debug_panel = cx.new(|cx| DebugLogPanel::new(chat_entity.clone(), window, cx));

        let left_width = px(initial_settings.left_dock_width.unwrap_or(250) as f32);
        let bottom_height = px(initial_settings.bottom_dock_height.unwrap_or(240) as f32);
        let initial_sidebar_open = initial_settings.sidebar_open;
        let initial_bottom_open = initial_settings.bottom_dock_open;

        dock_area.update(cx, |area, cx| {
            area.set_center(
                DockLayout::tabs().panel_view(panel_handle(primary_panel), cx),
                window,
                cx,
            );
            area.set_dock(
                DockPlacement::Left,
                DockLayout::tabs().panel_view(panel_handle(sidebar_panel), cx),
                window,
                cx,
            );
            area.set_dock_size(DockPlacement::Left, left_width, window, cx);
            area.set_dock_collapsible(DockPlacement::Left, true, window, cx);
            if !initial_sidebar_open && area.is_dock_open(DockPlacement::Left) {
                area.toggle_dock(DockPlacement::Left, window, cx);
            }

            area.set_dock(
                DockPlacement::Bottom,
                DockLayout::tabs().panel_view(panel_handle(debug_panel), cx),
                window,
                cx,
            );
            area.set_dock_size(DockPlacement::Bottom, bottom_height, window, cx);
            area.set_dock_collapsible(DockPlacement::Bottom, true, window, cx);
            if !initial_bottom_open && area.is_dock_open(DockPlacement::Bottom) {
                area.toggle_dock(DockPlacement::Bottom, window, cx);
            }
        });

        cx.subscribe_in(
            &dock_area,
            window,
            |this, area, event: &DockEvent, _window, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    this.sync_dock_state_to_settings(area, cx);
                }
            },
        )
        .detach();

        cx.subscribe_in(
            &dock_area,
            window,
            |this, area, event: &DockToggleEvent, _window, cx| {
                if event.placement() == DockPlacement::Left {
                    this.sidebar_open = event.is_open();
                    this.narrow_auto_collapsed = false;
                }
                this.sync_dock_state_to_settings(area, cx);
                cx.notify();
            },
        )
        .detach();

        let (speech_state, speech_sub) =
            Self::create_speech_state(&initial_settings.speech, window, cx);

        let workspace_mcp_task = cx.spawn_in(window, async move |this, cx| {
            while let Ok(action) = workspace_mcp_rx.recv().await {
                let updated = this.update_in(cx, |chat, window, cx| {
                    chat.handle_workspace_mcp_action(action, window, cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        });

        let mut this = Self {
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
            sidebar_open: initial_sidebar_open,
            narrow_auto_collapsed: false,
            last_viewport_size: None,
            dock_area,
            primary_panel: primary_panel_weak,
            _dock_skin: dock_skin,
            next_pane_uid: 1,
            open_pinned_panes: HashMap::new(),
            open_file_panels: HashMap::new(),
            files_panel: None,
            changes_panel: None,
            speech_state,
            _speech_sub: speech_sub,
            speech_draft_prefix: String::new(),
            speech_error: None,
            workspace_mcp_server,
            workspace_mcp_http: None,
            _workspace_mcp_task: workspace_mcp_task,
            pending_delegations: HashMap::new(),
        };
        this.sync_workspace_mcp_runtime();
        this.sync_workspace_mcp_snapshot();
        this
    }

    // ========================================================================
    // Built-In `agentpool-workspace` MCP Server
    // ========================================================================

    /// Start or stop the ephemeral loopback HTTP fallback server and keep
    /// `self.session_setup.workspace_mcp` in sync with `settings.workspace_mcp_enabled`.
    pub(crate) fn sync_workspace_mcp_runtime(&mut self) {
        let enabled = self.settings_store.settings().workspace_mcp_enabled;
        let allow_delegation = enabled
            && self
                .settings_store
                .settings()
                .workspace_mcp_allow_delegation;
        self.workspace_mcp_server
            .set_allow_delegation(allow_delegation);
        if enabled {
            if self.workspace_mcp_http.is_none() {
                match WorkspaceMcpHttpServer::start(self.workspace_mcp_server.clone()) {
                    Ok(http) => {
                        tracing::info!(url = %http.url(), "Started built-in agentpool-workspace MCP HTTP server");
                        self.workspace_mcp_http = Some(http);
                    }
                    Err(err) => {
                        tracing::warn!(
                            "Failed to start built-in workspace MCP loopback HTTP server (in-process MCP-over-ACP still available): {err}"
                        );
                    }
                }
            }
            let target = match &self.workspace_mcp_http {
                Some(http) => WorkspaceMcpTarget {
                    http_url: Some(http.url().to_string()),
                    http_bearer_token: Some(http.bearer_token().to_string()),
                },
                None => WorkspaceMcpTarget::default(),
            };
            self.session_setup.workspace_mcp = Some(target);
        } else {
            self.workspace_mcp_http = None;
            self.session_setup.workspace_mcp = None;
        }
    }

    /// Push the latest connections, sessions, and agent profiles into [`WorkspaceMcpServer`].
    pub(crate) fn sync_workspace_mcp_snapshot(&self) {
        let settings = self.settings_store.settings();
        let default_profile_id = self.agent_profiles.default_profile().map(|p| p.id.as_str());

        let connections: Vec<WorkspaceConnectionInfo> = self
            .connections
            .iter()
            .map(|conn| {
                let (agent_name, status) = match &conn.status {
                    ConnectionStatus::Connected { agent_name, .. } => {
                        (Some(agent_name.clone()), "connected".to_string())
                    }
                    ConnectionStatus::AuthRequired { agent_name, .. } => {
                        (Some(agent_name.clone()), "auth_required".to_string())
                    }
                    ConnectionStatus::Connecting(_) => (None, "connecting".to_string()),
                    ConnectionStatus::Disconnected => (None, "disconnected".to_string()),
                };
                let mut open_session_ids: Vec<String> =
                    conn.open_sessions.keys().cloned().collect();
                open_session_ids.sort();
                WorkspaceConnectionInfo {
                    id: conn.id,
                    label: conn.display_name(),
                    agent_name,
                    status,
                    cwd: conn.cwd.display().to_string(),
                    is_active: conn.id == self.active_connection_id,
                    active_session_id: conn.active_session_id.clone(),
                    open_session_ids,
                }
            })
            .collect();

        let mut sessions = Vec::new();
        for conn in &self.connections {
            let scope = conn.pin_scope_key();
            for s in conn.session_list.sessions() {
                sessions.push(WorkspaceSessionInfo {
                    connection_id: conn.id,
                    session_id: s.session_id.clone(),
                    title: s.display_title(),
                    cwd: s.cwd.display().to_string(),
                    archived: s.archived,
                    pinned: settings.is_session_pinned_for(&scope, &s.session_id),
                    is_open: conn.open_sessions.contains_key(&s.session_id),
                });
            }
        }

        let agent_profiles: Vec<WorkspaceAgentProfileInfo> = self
            .agent_profiles
            .profiles()
            .iter()
            .map(|p| {
                let source_kind = match &p.source {
                    AgentSource::Custom { .. } => "local",
                    AgentSource::Registry { .. } => "registry",
                    AgentSource::Remote { .. } => "remote",
                };
                WorkspaceAgentProfileInfo {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    source_kind: source_kind.to_string(),
                    target: p.display_command(),
                    is_default: default_profile_id == Some(p.id.as_str()),
                }
            })
            .collect();

        self.workspace_mcp_server
            .update_snapshot(WorkspaceSnapshot {
                active_connection_id: self.active_connection_id,
                connections,
                sessions,
                agent_profiles,
            });
    }

    /// Execute a UI action dispatched by a tool call on the built-in workspace MCP server.
    pub(crate) fn handle_workspace_mcp_action(
        &mut self,
        action: WorkspaceMcpAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            WorkspaceMcpAction::OpenFile { path, line } => {
                self.active_connection().record_incoming(
                    "workspace-mcp",
                    format!("open_file_in_viewer {}", path.display()),
                    cx,
                );
                self.open_file_location(path, line, window, cx);
            }
            WorkspaceMcpAction::OpenSplitSession {
                connection_id,
                session_id,
            } => {
                let conn_id = connection_id.unwrap_or(self.active_connection_id);
                self.active_connection().record_incoming(
                    "workspace-mcp",
                    format!("open_session_in_split {session_id}"),
                    cx,
                );
                self.open_session_in_split(conn_id, session_id, None, window, cx);
            }
            WorkspaceMcpAction::NotifyUser { title, message } => {
                self.active_connection().record_incoming(
                    "workspace-mcp",
                    format!("notify_user: {title}"),
                    cx,
                );
                cx.background_executor()
                    .spawn(crate::notifications::send_desktop_notification(
                        title, message,
                    ))
                    .detach();
            }
            WorkspaceMcpAction::ReadSession {
                connection_id,
                session_id,
                max_messages,
                reply_tx,
            } => {
                self.handle_mcp_read_session(connection_id, session_id, max_messages, reply_tx, cx);
            }
            WorkspaceMcpAction::AskAgent {
                delegation_id,
                target,
                prompt,
                cwd,
                session_id,
                open_in_split,
                reply_tx,
            } => {
                self.handle_mcp_ask_agent(
                    delegation_id,
                    target,
                    prompt,
                    cwd,
                    session_id,
                    open_in_split,
                    reply_tx,
                    window,
                    cx,
                );
            }
            WorkspaceMcpAction::CancelDelegation { delegation_id } => {
                self.handle_mcp_cancel_delegation(delegation_id, cx);
            }
            WorkspaceMcpAction::CancelAgentTask {
                connection_id,
                session_id,
                reply_tx,
            } => {
                self.handle_mcp_cancel_agent_task(connection_id, session_id, reply_tx, cx);
            }
        }
    }

    // ========================================================================
    // Voice Input (`gpui-kit::component::speech`)
    // ========================================================================

    pub(crate) fn create_speech_state(
        speech_settings: &SpeechSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<SpeechState>, Subscription) {
        let chat_weak = cx.weak_entity();
        let on_audio_clip: crate::speech::OnAudioClipCallback = Rc::new(move |path, cx| {
            let _ = chat_weak.update(cx, |chat, cx| {
                chat.attach_files(vec![path], cx);
            });
        });
        let state = cx.new(|cx| build_speech_state(speech_settings, on_audio_clip, cx));
        let sub = cx.subscribe_in(
            &state,
            window,
            |this, _entity, event: &SpeechEvent, window, cx| {
                this.handle_speech_event(event, window, cx);
            },
        );
        (state, sub)
    }

    pub(crate) fn rebuild_speech_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.speech_state.update(cx, |state, cx| state.cancel(cx));
        let settings = self.settings_store.settings().speech.clone();
        let (state, sub) = Self::create_speech_state(&settings, window, cx);
        self.speech_state = state;
        self._speech_sub = sub;
        self.speech_draft_prefix.clear();
        self.speech_error = None;
        cx.notify();
    }

    pub(crate) fn toggle_voice_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.speech_state.read(cx).has_recognizer() {
            self.open_settings_sheet(window, cx);
            return;
        }
        self.speech_error = None;
        self.speech_state.update(cx, |state, cx| state.toggle(cx));
        cx.notify();
    }

    pub(crate) fn cancel_voice_input(&mut self, cx: &mut Context<Self>) {
        self.speech_state.update(cx, |state, cx| state.cancel(cx));
        cx.notify();
    }

    pub(crate) fn handle_speech_event(
        &mut self,
        event: &SpeechEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_audio_clip =
            self.settings_store.settings().speech.backend == SpeechBackend::AudioClip;
        match event {
            SpeechEvent::Started => {
                self.speech_error = None;
                self.speech_draft_prefix =
                    self.active_session().text_input.read(cx).text().to_string();
                cx.notify();
            }
            SpeechEvent::Partial(text) => {
                if !is_audio_clip {
                    let merged = merge_dictation_text(&self.speech_draft_prefix, text.as_ref());
                    self.active_session()
                        .text_input
                        .update(cx, |input, cx| input.set_value(&merged, window, cx));
                }
                cx.notify();
            }
            SpeechEvent::Final(text) => {
                if !is_audio_clip && !text.trim().is_empty() {
                    let merged = merge_dictation_text(&self.speech_draft_prefix, text.as_ref());
                    let input = self.active_session().text_input.clone();
                    input.update(cx, |state, cx| state.set_value(&merged, window, cx));
                    input.focus_handle(cx).focus(window, cx);
                }
                self.speech_draft_prefix.clear();
                cx.notify();
            }
            SpeechEvent::Cancelled => {
                if !is_audio_clip {
                    let prefix = std::mem::take(&mut self.speech_draft_prefix);
                    let current = self.active_session().text_input.read(cx).text().to_string();
                    if current != prefix {
                        self.active_session()
                            .text_input
                            .update(cx, |input, cx| input.set_value(&prefix, window, cx));
                    }
                } else {
                    self.speech_draft_prefix.clear();
                }
                cx.notify();
            }
            SpeechEvent::Error(err) => {
                if !is_audio_clip {
                    let prefix = std::mem::take(&mut self.speech_draft_prefix);
                    let current = self.active_session().text_input.read(cx).text().to_string();
                    if !prefix.is_empty() && current != prefix {
                        self.active_session()
                            .text_input
                            .update(cx, |input, cx| input.set_value(&prefix, window, cx));
                    }
                } else {
                    self.speech_draft_prefix.clear();
                }
                self.speech_error = Some(err.to_string());
                cx.notify();
            }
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

    pub(crate) fn thread_entity_for(
        &self,
        conn_id: ConnectionId,
        session_id: Option<&str>,
    ) -> Option<Entity<AcpThread>> {
        let conn = self.connection_by_id(conn_id)?;
        Some(conn.session_for_id(session_id).thread.clone())
    }

    // ========================================================================
    // Multi-Pane DockArea Coordination
    // ========================================================================

    fn sync_dock_state_to_settings(&mut self, area: &Entity<DockArea>, cx: &mut Context<Self>) {
        let (left_open, left_width, bottom_open, bottom_height, right_width) = {
            let a = area.read(cx);
            (
                a.is_dock_open(DockPlacement::Left),
                a.dock_size(DockPlacement::Left)
                    .map(|p| f32::from(p).round() as u32),
                a.is_dock_open(DockPlacement::Bottom),
                a.dock_size(DockPlacement::Bottom)
                    .map(|p| f32::from(p).round() as u32),
                a.dock_size(DockPlacement::Right)
                    .map(|p| f32::from(p).round() as u32),
            )
        };
        let mut changed = false;
        let settings = self.settings_store.settings_mut();
        if !self.narrow_auto_collapsed && settings.sidebar_open != left_open {
            settings.sidebar_open = left_open;
            changed = true;
        }
        if left_open
            && let Some(w) = left_width
            && w >= 160
            && settings.left_dock_width != Some(w)
        {
            settings.left_dock_width = Some(w);
            changed = true;
        }
        if settings.bottom_dock_open != bottom_open {
            settings.bottom_dock_open = bottom_open;
            changed = true;
        }
        if bottom_open
            && let Some(h) = bottom_height
            && h >= 120
            && settings.bottom_dock_height != Some(h)
        {
            settings.bottom_dock_height = Some(h);
            changed = true;
        }
        if let Some(rw) = right_width
            && rw >= 240
            && settings.right_dock_width != Some(rw)
        {
            settings.right_dock_width = Some(rw);
            changed = true;
        }
        if changed {
            self.persist_settings(cx);
        }
    }

    /// Synchronize the Left dock open state to match `open`.
    pub(crate) fn sync_sidebar_dock_open(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dock_area.update(cx, |area, cx| {
            if area.is_dock_open(DockPlacement::Left) != open {
                area.toggle_dock(DockPlacement::Left, window, cx);
            }
        });
    }

    /// Toggle the Bottom ACP Debug Log dock open or closed.
    pub(crate) fn toggle_debug_log_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dock_area.update(cx, |area, cx| {
            area.toggle_dock(DockPlacement::Bottom, window, cx);
        });
        let area = self.dock_area.clone();
        self.sync_dock_state_to_settings(&area, cx);
        cx.notify();
    }

    /// Return whether the Bottom ACP Debug Log dock is currently visible.
    #[cfg(test)]
    pub(crate) fn is_debug_log_dock_open(&self, cx: &App) -> bool {
        self.dock_area.read(cx).is_dock_open(DockPlacement::Bottom)
    }

    /// Open (or focus if already open) a session or subagent side-by-side in a split pane
    /// in the Center dock region.
    pub(crate) fn open_session_in_split(
        &mut self,
        conn_id: ConnectionId,
        session_id: String,
        subagent_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = PinnedPaneKey {
            conn_id,
            session_id: session_id.clone(),
            subagent_id: subagent_id.clone(),
        };
        if let Some(&existing_id) = self.open_pinned_panes.get(&key) {
            let still_present = self.dock_area.read(cx).panel(existing_id).is_some();
            if still_present {
                self.dock_area.update(cx, |area, cx| {
                    area.select_panel(existing_id, window, cx);
                });
                cx.notify();
                return;
            }
            self.open_pinned_panes.remove(&key);
        }

        // If the session isn't open in memory yet on that connection, request resume first.
        if let Some(conn) = self.connection_by_id(conn_id)
            && !conn.open_sessions.contains_key(&session_id)
            && conn.is_connected()
            && let Some(summary) = conn
                .session_list
                .sessions()
                .iter()
                .find(|s| s.session_id == session_id)
                .cloned()
        {
            let setup = self.session_setup.clone();
            let _ = conn.send(AgentRequest::ResumeSession {
                session_id: summary.session_id,
                cwd: summary.cwd,
                title: summary.title,
                cursor: None,
                setup,
            });
        }

        let initial_count = self
            .thread_entity_for(conn_id, Some(session_id.as_str()))
            .map(|entity| {
                let root = entity.read(cx);
                let viewed = match subagent_id.as_deref() {
                    Some(sub) => root.find_thread(sub).unwrap_or(root),
                    None => root,
                };
                viewed.entries().len()
            })
            .unwrap_or(0);

        let pane_uid = self.next_pane_uid;
        self.next_pane_uid = self.next_pane_uid.wrapping_add(1);
        let chat_entity = cx.entity().clone();
        let panel = cx.new(|cx| {
            SessionPanel::new_pinned(
                chat_entity,
                pane_uid,
                conn_id,
                session_id,
                subagent_id,
                initial_count,
                window,
                cx,
            )
        });
        let panel_id = PanelId::from(panel.entity_id());
        let handle = panel_handle(panel);

        self.dock_area.update(cx, |area, cx| {
            // Find the rightmost tab group in Center to split beside.
            let mut last_center_tabs: Option<NodeId> = None;
            if let Some(tree) = area.layout(DockPlacement::Center) {
                tree.root().walk(&mut |node| {
                    if matches!(node.kind(), PaneRef::Tabs { .. }) {
                        last_center_tabs = Some(node.id());
                    }
                });
            }
            area.add_panel_view(handle, DockPlacement::Center, None, window, cx);
            if let Some(target_node) = last_center_tabs {
                area.move_panel(
                    panel_id,
                    InsertTarget::Split {
                        node: target_node,
                        placement: Placement::Right,
                        size: None,
                    },
                    window,
                    cx,
                );
            }
            area.select_panel(panel_id, window, cx);
        });

        self.open_pinned_panes.insert(key, panel_id);
        cx.notify();
    }

    /// Focus a pinned pane's `(conn_id, session_id, subagent_id)` in the Primary pane.
    pub(crate) fn focus_pinned_target_in_primary(
        &mut self,
        conn_id: ConnectionId,
        session_id: &str,
        subagent_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.active_connection_id != conn_id {
            self.switch_connection(conn_id, cx);
        }
        if self
            .active_connection()
            .open_sessions
            .contains_key(session_id)
        {
            self.focus_open_session(session_id, cx);
            if let Some(sub) = subagent_id {
                self.inspect_subagent(Some(sub), cx);
            }
        }
    }

    pub(crate) fn on_pinned_pane_removed(&mut self, key: &PinnedPaneKey, cx: &mut Context<Self>) {
        self.open_pinned_panes.remove(key);
        cx.notify();
    }

    /// Open a read-only syntax-highlighted file viewer inside the Right dock (reusing an
    /// existing tab if the same path is already open).
    pub(crate) fn open_file_in_dock(
        &mut self,
        path: PathBuf,
        title_override: Option<String>,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(&existing_id) = self.open_file_panels.get(&path) {
            let still_present = self.dock_area.read(cx).panel(existing_id).is_some();
            if still_present {
                self.dock_area.update(cx, |area, cx| {
                    if area.has_dock(DockPlacement::Right)
                        && !area.is_dock_open(DockPlacement::Right)
                    {
                        area.toggle_dock(DockPlacement::Right, window, cx);
                    }
                    area.select_panel(existing_id, window, cx);
                });
                cx.notify();
                return;
            }
            self.open_file_panels.remove(&path);
        }

        let chat_entity = cx.entity().clone();
        let panel = cx.new(|cx| {
            FileViewerPanel::new(chat_entity, path.clone(), title_override, line, window, cx)
        });
        let panel_id = PanelId::from(panel.entity_id());
        let handle = panel_handle(panel);
        let right_width = px(self
            .settings_store
            .settings()
            .right_dock_width
            .unwrap_or(480) as f32);

        self.dock_area.update(cx, |area, cx| {
            let had_right = area.has_dock(DockPlacement::Right);
            area.add_panel_view(handle, DockPlacement::Right, Some(right_width), window, cx);
            if !had_right {
                area.set_dock_size(DockPlacement::Right, right_width, window, cx);
                area.set_dock_collapsible(DockPlacement::Right, true, window, cx);
            } else if !area.is_dock_open(DockPlacement::Right) {
                area.toggle_dock(DockPlacement::Right, window, cx);
            }
            area.select_panel(panel_id, window, cx);
        });

        self.open_file_panels.insert(path, panel_id);
        cx.notify();
    }

    pub(crate) fn on_file_panel_removed(
        &mut self,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_file_panels.remove(path);
        self.maybe_remove_empty_right_dock(window, cx);
        cx.notify();
    }

    pub(crate) fn on_workspace_right_panel_removed(
        &mut self,
        is_files: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_files {
            self.files_panel = None;
        } else {
            self.changes_panel = None;
        }
        self.maybe_remove_empty_right_dock(window, cx);
        cx.notify();
    }

    fn maybe_remove_empty_right_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_file_panels.is_empty()
            && self.files_panel.is_none()
            && self.changes_panel.is_none()
        {
            self.dock_area.update(cx, |area, cx| {
                if area.has_dock(DockPlacement::Right) && area.is_empty(DockPlacement::Right, cx) {
                    area.remove_dock(DockPlacement::Right, window, cx);
                }
            });
        }
    }

    /// Open, focus, or toggle the docked right-hand Project Files tree panel.
    pub(crate) fn toggle_files_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((panel_id, panel)) = self.files_panel.clone() {
            let still_present = self.dock_area.read(cx).panel(panel_id).is_some();
            if still_present {
                let is_open = self.dock_area.read(cx).is_dock_open(DockPlacement::Right);
                self.dock_area.update(cx, |area, cx| {
                    if !is_open {
                        area.toggle_dock(DockPlacement::Right, window, cx);
                    }
                    area.select_panel(panel_id, window, cx);
                });
                panel.update(cx, |p, cx| p.refresh(cx));
                cx.notify();
                return;
            }
            self.files_panel = None;
        }

        let chat_entity = cx.entity().clone();
        let initial_cwd = self.active_connection().cwd.clone();
        let panel = cx.new(|cx| FilesPanel::new(chat_entity, initial_cwd, window, cx));
        let panel_id = PanelId::from(panel.entity_id());
        let handle = panel_handle(panel.clone());
        let right_width = px(self
            .settings_store
            .settings()
            .right_dock_width
            .unwrap_or(420) as f32);

        self.dock_area.update(cx, |area, cx| {
            let had_right = area.has_dock(DockPlacement::Right);
            area.add_panel_view(handle, DockPlacement::Right, Some(right_width), window, cx);
            if !had_right {
                area.set_dock_size(DockPlacement::Right, right_width, window, cx);
                area.set_dock_collapsible(DockPlacement::Right, true, window, cx);
            } else if !area.is_dock_open(DockPlacement::Right) {
                area.toggle_dock(DockPlacement::Right, window, cx);
            }
            area.select_panel(panel_id, window, cx);
        });

        self.files_panel = Some((panel_id, panel));
        cx.notify();
    }

    /// Open, focus, or toggle the docked right-hand Git Changes diff panel.
    pub(crate) fn toggle_changes_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((panel_id, panel)) = self.changes_panel.clone() {
            let still_present = self.dock_area.read(cx).panel(panel_id).is_some();
            if still_present {
                let is_open = self.dock_area.read(cx).is_dock_open(DockPlacement::Right);
                self.dock_area.update(cx, |area, cx| {
                    if !is_open {
                        area.toggle_dock(DockPlacement::Right, window, cx);
                    }
                    area.select_panel(panel_id, window, cx);
                });
                panel.update(cx, |p, cx| p.refresh(cx));
                cx.notify();
                return;
            }
            self.changes_panel = None;
        }

        let chat_entity = cx.entity().clone();
        let initial_cwd = self.active_connection().cwd.clone();
        let panel = cx.new(|cx| GitChangesPanel::new(chat_entity, initial_cwd, cx));
        let panel_id = PanelId::from(panel.entity_id());
        let handle = panel_handle(panel.clone());
        let right_width = px(self
            .settings_store
            .settings()
            .right_dock_width
            .unwrap_or(460) as f32);

        self.dock_area.update(cx, |area, cx| {
            let had_right = area.has_dock(DockPlacement::Right);
            area.add_panel_view(handle, DockPlacement::Right, Some(right_width), window, cx);
            if !had_right {
                area.set_dock_size(DockPlacement::Right, right_width, window, cx);
                area.set_dock_collapsible(DockPlacement::Right, true, window, cx);
            } else if !area.is_dock_open(DockPlacement::Right) {
                area.toggle_dock(DockPlacement::Right, window, cx);
            }
            area.select_panel(panel_id, window, cx);
        });

        self.changes_panel = Some((panel_id, panel));
        cx.notify();
    }

    /// Refresh any open right-dock Files / Changes panels off-thread (e.g. when an agent turn completes).
    pub(crate) fn refresh_workspace_right_panels(&mut self, cx: &mut Context<Self>) {
        if let Some((_, panel)) = &self.files_panel {
            panel.update(cx, |p, cx| p.refresh(cx));
        }
        if let Some((_, panel)) = &self.changes_panel {
            panel.update(cx, |p, cx| p.refresh(cx));
        }
    }

    pub(crate) fn connection_by_id_mut(
        &mut self,
        id: ConnectionId,
    ) -> Option<&mut AgentConnection> {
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
            .spawn(handle_outgoing_with_workspace_mcp(
                request_rx,
                event_tx,
                Some(self.workspace_mcp_server.clone()),
            ))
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
        self.sync_workspace_mcp_snapshot();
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
        self.sync_workspace_mcp_snapshot();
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

    /// Redraw only the primary session pane, for state only it shows (the composer: its
    /// text, autocomplete, send button). Notifying `ChatAI` instead would redraw every panel
    /// on each keystroke.
    pub(crate) fn notify_primary_pane(&self, cx: &mut Context<Self>) {
        if let Some(panel) = self.primary_panel.upgrade() {
            panel.update(cx, |_, cx| cx.notify());
        } else {
            cx.notify();
        }
    }

    pub(crate) fn close_connection(&mut self, id: ConnectionId, cx: &mut Context<Self>) {
        if self.connections.len() <= 1 {
            return;
        }
        let Some(pos) = self.connections.iter().position(|c| c.id == id) else {
            return;
        };
        let conn = self.connections.remove(pos);
        // Its event loop is dropped below, so no `Disconnected` will ever arrive for it:
        // fail delegations bound to it now instead of letting `ask_agent` wait for its timeout.
        self.on_delegation_connection_failed(id, "Target connection was closed.");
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
        self.sync_workspace_mcp_snapshot();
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

        let files_panel_btn = Button::new("toggle-files-panel")
            .icon(Icon::new(IconName::Folder))
            .small()
            .ghost()
            .cursor_pointer()
            .tooltip("Project Files (Cmd/Ctrl+Shift+E)")
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_files_panel(window, cx);
            }));

        let changes_panel_btn = Button::new("toggle-changes-panel")
            .icon(Icon::new(gpui_kit::assets::IconName::FileCode))
            .small()
            .ghost()
            .cursor_pointer()
            .tooltip("Git Changes (Cmd/Ctrl+Shift+G)")
            .on_click(cx.listener(|this, _, window, cx| {
                this.toggle_changes_panel(window, cx);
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
                                div().flex_1().w_full().min_w_0().overflow_hidden().child(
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
                            .child(files_panel_btn)
                            .child(changes_panel_btn)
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

        let split_conn = self.active_connection_id;
        let split_root_sid = self
            .active_connection()
            .active_session_id()
            .map(str::to_string);
        let split_sub_sid = sub_sid.to_string();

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
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .when_some(split_root_sid, |r, root_sid| {
                                r.child(
                                    Button::new("subagent-view-split")
                                        .xsmall()
                                        .outline()
                                        .cursor_pointer()
                                        .icon(Icon::new(IconName::LayoutDashboard))
                                        .label("Open in split")
                                        .tooltip("Pin this subagent in a side-by-side split pane")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_session_in_split(
                                                split_conn,
                                                root_sid.clone(),
                                                Some(split_sub_sid.clone()),
                                                window,
                                                cx,
                                            );
                                            this.inspect_subagent(None, cx);
                                        })),
                                )
                            })
                            .when(can_cancel && is_running, |r| {
                                r.child(
                                    Button::new("subagent-view-cancel")
                                        .xsmall()
                                        .danger()
                                        .cursor_pointer()
                                        .label("Cancel subagent")
                                        .tooltip(
                                            "Cancel this subagent's current work (session/cancel)",
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.cancel_subagent(cancel_sid.clone(), cx);
                                        })),
                                )
                            }),
                    ),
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
        let stderr_tail = render_agent_stderr_tail(self, cx);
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
                .when_some(stderr_tail, |d, tail| d.child(tail))
                .when_some(auth_card, |d, card| d.child(card))
                .when_some(permission_bar, |d, bar| d.child(bar))
                .when_some(elicitation_card, |d, card| d.child(card))
                .when_some(plan_bar, |d, bar| d.child(bar))
                .when_some(queue_bar, |d, bar| d.child(bar))
                .into_any_element()
        })
    }
    /// Render the Primary session pane (used by [`SessionPanel`] inside `DockArea::Center`).
    pub(crate) fn render_primary_session_pane(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let transcript_scope = self.active_transcript_scope();
        let conn = self.active_connection();
        let active = conn.active_session();
        let items_len = active.viewed_thread(active.thread.read(cx)).entries().len();
        let viewed_subagent_id = active.viewed_subagent_id.clone();
        let active_scroller = active.scroller.clone();
        let show_connect_bar = !conn.is_connected() && !conn.is_auth_required();

        let connect_bar = show_connect_bar.then(|| render_connect_bar(self, cx));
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

        let scroller_id: SharedString = format!("chat-scroller-{transcript_scope}").into();
        div()
            .p_2()
            .v_flex()
            .flex_grow(1.0)
            .min_w_0()
            .min_h_0()
            .size_full()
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
            .when_some(composer, |d, c| d.child(c))
            .into_any_element()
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
                let sidebar_changed = next_open != self.sidebar_open;
                self.sidebar_open = next_open;
                self.narrow_auto_collapsed = next_auto;
                if sidebar_changed {
                    self.sync_sidebar_dock_open(next_open, window, cx);
                }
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

        let header = self.render_title_bar(viewport_width, cx);
        let status_bar = render_status_bar(self, cx);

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
            .on_action(cx.listener(Self::on_action_toggle_files_panel))
            .on_action(cx.listener(Self::on_action_toggle_changes_panel))
            .on_action(cx.listener(Self::on_action_open_settings))
            .on_action(cx.listener(Self::on_action_open_agents_manager))
            .on_action(cx.listener(Self::on_action_open_session_setup))
            .on_action(cx.listener(Self::on_action_open_debug_log))
            .on_action(cx.listener(Self::on_action_toggle_theme))
            .on_action(cx.listener(Self::on_action_select_workspace_dir))
            .on_action(cx.listener(Self::on_action_focus_composer))
            .on_action(cx.listener(Self::on_action_toggle_voice_input))
            .on_action(cx.listener(Self::on_action_cancel_or_dismiss))
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_grow(1.0)
                    .min_h_0()
                    .w_full()
                    .child(self.dock_area.clone()),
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
