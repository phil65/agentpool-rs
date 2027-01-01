//! Plain-Rust Rune application state and action/event orchestration over `agentpool-core`.
//!
//! No `Entity<T>`, no `WeakEntity`, no `Subscription` boilerplate: all workspace, connection,
//! session, modal, and inspector state lives directly in [`AppState`], mutated synchronously
//! by Rune handlers and `AppState::poll`.

mod connections;
mod delegation;
mod elicitation;
mod events;
mod hooks;
mod modals;
mod session_state;
mod sessions;
mod shared_server;
mod shared_sessions;
mod workspace;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use agentpool_core::{
    delegation::{ConnectionId, PendingDelegation},
    file_preview::language_for_path,
    services::{
        agent::{
            AcpLaunchConfig, AgentProfileStore, RegistryIndex, SessionSetupOptions,
            WorkspaceMcpTarget,
        },
        workspace_mcp::{WorkspaceMcpAction, WorkspaceMcpHttpServer, WorkspaceMcpServer},
    },
    settings::{AppSettingsStore, ThemePreference},
    shared_server::SharedSession,
    speech::merge_dictation_text,
    thread::GitChangesSnapshot,
};
use async_channel::{Receiver, Sender, bounded, unbounded};
use mcp_registry::ServerResponse;
use rune::{Image, ImageCache, Key, KeyEvent, TextEdit, Tx, Waker};
use rune_kit::shell::{DockAxis, PaneState};
use rune_kit::{ImageZoom, math};

use crate::speech::{AudioPlayer, MicRecorder};
use crate::worker::{SpeechOutcome, UI_INBOX_CAPACITY, UiInboxEvent, WorkerRuntime};

pub use hooks::{
    HookAction, HookPlace, HookView, HooksState, HooksView, act_on_hook, look_at_hooks,
};
pub use modals::{
    AgentFormMode, AgentsModalState, AgentsTab, FormModalState, McpAddMode, ProvidersModalState,
    SettingsFormState, SetupModalState, SetupTab, find_registry_preset,
};
pub use session_state::{
    ConnectionState, OpenSessionState, TelemetryMetric, TraceViewMode, diff_state_key,
};
pub use shared_server::{SharedServerAction, SharedServerState, SharedServerView, act, look};
pub use shared_sessions::Place;
pub use workspace::{
    PaneGroup, PaneId, PaneTarget, WorkspaceDock, WorkspaceDragPayload, WorkspaceTab,
};

pub enum VoiceState {
    Idle,
    Recording(MicRecorder),
    Transcribing,
}

impl VoiceState {
    pub fn is_recording(&self) -> bool {
        matches!(self, Self::Recording(_))
    }

    pub fn is_transcribing(&self) -> bool {
        matches!(self, Self::Transcribing)
    }
}

pub use agentpool_core::workspace::STDERR_TAIL_LINES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTab {
    Activity,
    DebugLog,
    Files,
    GitChanges,
    FileViewer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveModal {
    CommandPalette,
    AgentPicker,
    AgentsManager,
    SessionSetup,
    Settings,
    Providers,
    SkillsInspector,
    /// [`AppState::form_modal`].
    Form,
}

pub struct LightboxImage {
    pub image: Image,
}

#[derive(Debug, Clone)]
pub struct FileViewerState {
    pub path: PathBuf,
    pub language: &'static str,
    pub content: Option<String>,
    pub truncated: bool,
    pub error: Option<String>,
    pub loading: bool,
}

/// Root Rune application state.
pub struct AppState {
    pub agent_profiles: AgentProfileStore,
    pub settings_store: AppSettingsStore,
    pub session_setup: SessionSetupOptions,
    pub selected_profile_id: Option<String>,
    pub agent_picker_query: TextEdit,
    pub connections: Vec<ConnectionState>,
    pub active_connection_id: ConnectionId,
    /// Sidebar agent filter, independent of the composer target. `None` shows all agents.
    pub sidebar_connection_filter_id: Option<ConnectionId>,
    pub next_connection_id: ConnectionId,
    /// Those of the shared server's agents, the last used first.
    pub shared_sessions: Vec<SharedSession>,
    /// Whether the sidebar shows all of them.
    pub shared_sessions_expanded: bool,
    /// The folder of the last connection of the user that was closed, or the one the app started in.
    pub(crate) closed_own_cwd: PathBuf,

    // Layout & chrome state
    pub workspace: WorkspaceDock,
    pub sidebar_pane: PaneState,
    pub inspector_pane: PaneState,
    /// Width of the transcript's text column as last laid out (0 before the first layout),
    /// for content that has to fit it (drawings).
    pub transcript_text_width: f32,
    pub inspector_tab: InspectorTab,
    /// Last memo version computed while `inspector_pane` was open/resizing (`0` before first open).
    pub inspector_frozen_version: std::cell::Cell<u64>,
    pub active_modal: Option<ActiveModal>,
    pub open_select: Option<String>,

    // Shared inputs
    pub connect_command: TextEdit,
    pub sidebar_search: TextEdit,
    pub palette_query: TextEdit,
    pub skills_search: TextEdit,
    pub renaming_session_id: Option<String>,
    pub rename_input: TextEdit,

    // Modal state
    pub agents_modal: AgentsModalState,
    pub setup_modal: SetupModalState,
    pub settings_form: SettingsFormState,
    pub providers_modal: ProvidersModalState,
    pub form_modal: Option<FormModalState>,

    // Caches & inspector data
    pub registry_cache: Option<RegistryIndex>,
    pub registry_icons: BTreeMap<String, PathBuf>,
    pub agent_picker_icons: BTreeMap<String, Image>,
    pub mcp_registry_cache: Vec<ServerResponse>,
    pub mcp_registry_next_cursor: Option<String>,
    pub file_viewer: Option<FileViewerState>,
    /// Per-path file preview cache shared across open workspace `File` tabs.
    pub file_previews: HashMap<PathBuf, FileViewerState>,
    pub git_changes: Option<GitChangesSnapshot>,
    pub image_cache: ImageCache,
    pub math_client: math::Client,
    pub lightbox: Option<LightboxImage>,
    pub image_zoom: ImageZoom,
    pub voice_state: VoiceState,
    /// Where the current recording was started, and where its text goes.
    pub voice_target: Option<PaneTarget>,
    pub audio_playback: Option<(u64, AudioPlayer)>,
    pub waker: Option<Waker>,
    pub toast: Option<String>,
    /// Whether the app window has the keyboard focus.
    pub window_focused: bool,
    /// Texts of the desktop notifications sent so far.
    #[cfg(test)]
    pub notified: Vec<String>,

    // Workspace MCP & delegation
    pub workspace_mcp_server: WorkspaceMcpServer,
    pub workspace_mcp_rx: Option<Receiver<WorkspaceMcpAction>>,
    pub workspace_mcp_http: Option<WorkspaceMcpHttpServer>,
    pub pending_delegations: HashMap<u64, PendingDelegation>,

    // Background bridge
    pub inbox_tx: Sender<UiInboxEvent>,
    pub inbox_rx: Receiver<UiInboxEvent>,
    pub runtime: Option<WorkerRuntime>,
    pub cli_agent_command: Option<String>,
    pub demo_mode: bool,
}

impl AppState {
    pub fn init() -> Self {
        let mut launch_config = AcpLaunchConfig::from_env();
        let agent_profiles = AgentProfileStore::load_default();
        let settings_store = AppSettingsStore::load_default();
        // Tests never reach the system keyring. Plain-text secrets move into the keyring in
        // the background once the runtime runs (`setup`), never in tests.
        if cfg!(test) {
            agentpool_core::secrets::install_memory_store();
        }

        let cli_has_cwd = std::env::args().any(|a| a == "--cwd" || a.starts_with("--cwd="));
        if !cli_has_cwd
            && let Some(saved_cwd) = settings_store.settings().last_cwd.clone()
            && saved_cwd.is_dir()
        {
            launch_config.cwd = saved_cwd;
        }

        let settings = settings_store.settings().clone();
        let (mcp_servers, secret_refs) = settings.enabled_mcp_setup();
        let mut session_setup = SessionSetupOptions {
            meta: None,
            additional_directories: Vec::new(),
            system_prompt: settings.default_system_prompt.clone(),
            system_prompt_mode: settings.default_system_prompt_mode,
            initial_config_options: Vec::new(),
            defer_initial_session: false,
            mcp_servers,
            workspace_mcp: None,
            local_tools: false,
            local_tools_trust_agent: false,
            secret_refs,
            hooks: None,
            hub: None,
            joins_only: false,
        };
        if settings.workspace_mcp_enabled {
            session_setup.workspace_mcp = Some(Box::new(WorkspaceMcpTarget {
                http_url: None,
                http_bearer_token: None,
            }));
        }

        let selected_profile_id = agent_profiles.default_profile().map(|p| p.id.clone());
        let (workspace_mcp_server, workspace_mcp_rx) = WorkspaceMcpServer::new();
        workspace_mcp_server.set_allow_delegation(settings.workspace_mcp_allow_delegation);

        let (inbox_tx, inbox_rx) = bounded(UI_INBOX_CAPACITY);
        let (dummy_tx, _dummy_rx) = unbounded();

        let closed_own_cwd = launch_config.cwd.clone();
        let mut initial_conn =
            ConnectionState::new(1, "Agent 1".to_string(), launch_config.cwd, dummy_tx);
        initial_conn
            .session_list
            .set_show_archived(settings.show_archived_sessions);
        initial_conn
            .session_list
            .set_filter_cwd(settings.filter_sessions_by_cwd);

        let mut sidebar_pane = PaneState::new(268.0).range(210.0, 420.0);
        if !settings.sidebar_open {
            sidebar_pane = sidebar_pane.collapsed();
        }
        let inspector_pane = PaneState::new(340.0).range(260.0, 560.0).collapsed();

        let mut setup_modal = SetupModalState::default();
        if let Some(sp) = &session_setup.system_prompt {
            setup_modal.system_prompt = TextEdit::new(sp.clone());
        }

        Self {
            agent_profiles,
            settings_form: SettingsFormState::from_settings(&settings),
            settings_store,
            session_setup,
            selected_profile_id,
            agent_picker_query: TextEdit::new(""),
            connections: vec![initial_conn],
            active_connection_id: 1,
            sidebar_connection_filter_id: None,
            next_connection_id: 2,
            shared_sessions: Vec::new(),
            shared_sessions_expanded: false,
            closed_own_cwd,
            workspace: WorkspaceDock::new(1),
            sidebar_pane,
            inspector_pane,
            transcript_text_width: 0.0,
            inspector_tab: InspectorTab::DebugLog,
            inspector_frozen_version: std::cell::Cell::new(0),
            active_modal: None,
            open_select: None,
            connect_command: TextEdit::new(launch_config.agent_command.clone().unwrap_or_default()),
            sidebar_search: TextEdit::new(""),
            palette_query: TextEdit::new(""),
            skills_search: TextEdit::new(""),
            renaming_session_id: None,
            rename_input: TextEdit::new(""),
            agents_modal: AgentsModalState::default(),
            setup_modal,
            providers_modal: ProvidersModalState::default(),
            form_modal: None,
            registry_cache: None,
            registry_icons: BTreeMap::new(),
            agent_picker_icons: BTreeMap::new(),
            mcp_registry_cache: Vec::new(),
            mcp_registry_next_cursor: None,
            file_viewer: None,
            file_previews: HashMap::new(),
            git_changes: None,
            image_cache: ImageCache::new(Arc::new(|| {})),
            math_client: math::Client::default(),
            lightbox: None,
            image_zoom: ImageZoom::new(),
            voice_state: VoiceState::Idle,
            voice_target: None,
            audio_playback: None,
            waker: None,
            toast: None,
            window_focused: true,
            #[cfg(test)]
            notified: Vec::new(),
            workspace_mcp_server,
            workspace_mcp_rx: Some(workspace_mcp_rx),
            workspace_mcp_http: None,
            pending_delegations: HashMap::new(),
            inbox_tx,
            inbox_rx,
            runtime: None,
            cli_agent_command: launch_config.agent_command,
            demo_mode: false,
        }
    }

    /// Called once by Rune at startup with a `Waker` for background threads.
    pub fn setup(state: &mut Self, waker: Waker) {
        state.waker = Some(waker.clone());
        state.image_cache = ImageCache::new(waker.clone());
        state.math_client.set_waker(waker.clone());
        if state.demo_mode {
            return;
        }
        let runtime = WorkerRuntime::start(state.inbox_tx.clone(), waker);
        if let Some(rx) = state.workspace_mcp_rx.take() {
            runtime.bridge_workspace_mcp(rx);
        }
        // Spawn real ACP worker for the initial connection
        let initial_id = state.connections[0].id;
        let req_tx = runtime.spawn_connection(initial_id, Some(state.workspace_mcp_server.clone()));
        state.connections[0].request_tx = req_tx;

        let cwd = state.connections[0].cwd.clone();
        runtime.scan_workspace(initial_id, cwd);
        runtime.watch_agent_profiles(state.agent_profiles.path().to_owned());
        runtime.watch_shared_sessions(state.agent_profiles.path().to_owned());
        state.runtime = Some(runtime);
        state.refresh_agent_picker_icons();
        state.start_secrets_migration();
        state.sync_workspace_mcp_runtime();
        state.sync_workspace_mcp_snapshot();

        // Auto-connect CLI agent or default profile
        if let Some(cmd) = state.cli_agent_command.clone()
            && !cmd.trim().is_empty()
        {
            state.connect_quick_command(&cmd);
        } else if state.settings_store.settings().auto_connect_default_agent
            && let Some(def_id) = state.agent_profiles.default_profile().map(|p| p.id.clone())
        {
            state.connect_profile_by_id(&def_id);
        }
        state.ensure_saved_agent_connections();
        state.restore_saved_workspace_layout();
    }

    /// Called at the start of every frame when woken; drains background batches.
    pub fn poll(state: &mut Self, now: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        if state.math_client.changed() {
            changed = true;
        }
        if state.image_zoom.gliding() && state.image_zoom.poll(now, tx) {
            changed = true;
        }
        if state.workspace.poll_media_zooms(now, tx) {
            changed = true;
        }
        while let Ok(msg) = state.inbox_rx.try_recv() {
            changed = true;
            match msg {
                UiInboxEvent::AgentBatch { conn_id, events } => {
                    state.handle_agent_events_for(conn_id, events);
                }
                UiInboxEvent::WorkspaceMcpAction(action) => {
                    state.handle_workspace_mcp_action(action);
                }
                UiInboxEvent::WorkspaceFilesScanned {
                    conn_id,
                    cwd,
                    files,
                    skills,
                } => {
                    // The session in use may be in another folder by now.
                    if let Some(conn) = state.connection_mut(conn_id)
                        && *conn.scanned_cwd() == cwd
                    {
                        conn.set_workspace_files(files);
                        conn.local_skills = skills;
                    }
                }
                UiInboxEvent::AcpRegistryLoaded(res) => {
                    state.agents_modal.registry_loading = false;
                    match res {
                        Ok((index, icons)) => {
                            state.registry_cache = Some(index);
                            state.registry_icons = icons;
                            state.agent_picker_icons.clear();
                            state.refresh_agent_picker_icons();
                            state.agents_modal.registry_error = None;
                        }
                        Err(err) => {
                            state.agents_modal.registry_error = Some(err);
                        }
                    }
                }
                UiInboxEvent::SharedServerSeen(view) => state.shared_server_seen(view),
                UiInboxEvent::SharedServerActed(result, view) => {
                    state.shared_server_acted(result, view);
                }
                UiInboxEvent::SharedSessions(sessions) => state.shared_sessions_seen(sessions),
                UiInboxEvent::AgentProfilesWritten => state.refresh_agent_profiles(),
                UiInboxEvent::HooksSeen(view) => state.hooks_seen(view),
                UiInboxEvent::HookChanged(result, view) => state.hook_changed(result, view),
                UiInboxEvent::McpRegistryLoaded {
                    generation,
                    append,
                    result,
                } => {
                    if generation == state.setup_modal.registry_gen {
                        state.setup_modal.registry_loading = false;
                        match result {
                            Ok((servers, cursor)) => {
                                if append {
                                    state.mcp_registry_cache.extend(servers);
                                } else {
                                    state.mcp_registry_cache = servers;
                                }
                                state.mcp_registry_next_cursor = cursor;
                                state.setup_modal.registry_error = None;
                            }
                            Err(err) => {
                                state.setup_modal.registry_error = Some(err);
                            }
                        }
                    }
                }
                UiInboxEvent::GitChangesLoaded { cwd, snapshot } => {
                    if state.active_connection().active_session_cwd() == cwd {
                        state.git_changes = Some(snapshot);
                    }
                }
                UiInboxEvent::FilePreviewLoaded { path, result } => {
                    let lang = language_for_path(&path);
                    let viewer_state = match result {
                        Ok((content, truncated)) => FileViewerState {
                            path: path.clone(),
                            language: lang,
                            content: Some(content),
                            truncated,
                            error: None,
                            loading: false,
                        },
                        Err(err) => FileViewerState {
                            path: path.clone(),
                            language: lang,
                            content: None,
                            truncated: false,
                            error: Some(err),
                            loading: false,
                        },
                    };
                    state.file_previews.insert(path, viewer_state.clone());
                    if state
                        .file_viewer
                        .as_ref()
                        .is_none_or(|v| v.path == viewer_state.path)
                    {
                        state.file_viewer = Some(viewer_state);
                    }
                }
                UiInboxEvent::ExportFinished(res) => match res {
                    Ok(path) => {
                        state.toast = Some(format!("Exported transcript to {}", path.display()));
                    }
                    Err(err) => {
                        state.toast = Some(format!("Export failed: {err}"));
                    }
                },
                UiInboxEvent::SecretsWritten(results) => state.on_secrets_written(results),
                UiInboxEvent::AudioPlaybackFinished(key) => {
                    if state
                        .audio_playback
                        .as_ref()
                        .is_some_and(|(k, _)| *k == key)
                    {
                        state.audio_playback = None;
                    }
                }
                UiInboxEvent::SpeechFinished(res) => {
                    state.voice_state = VoiceState::Idle;
                    let focused = state.focused_pane_target();
                    let target = state
                        .voice_target
                        .take()
                        .filter(|t| state.is_session_open(t))
                        .unwrap_or_else(|| focused.clone());
                    match res {
                        Ok(SpeechOutcome::Transcript(transcript)) => {
                            let on_screen = target.is_same_session(&focused);
                            let session = target.session_mut(state);
                            let merged = merge_dictation_text(&session.composer.text, &transcript);
                            session.composer = TextEdit::new(merged);
                            session.composer.focused = on_screen;
                            state.toast = Some(match session.thread.title() {
                                Some(title) if !on_screen => {
                                    format!("Voice dictation inserted in {title}")
                                }
                                _ => "Voice dictation inserted".into(),
                            });
                        }
                        Ok(SpeechOutcome::AudioClip(path)) => {
                            state.attach_files_for(&target, vec![path]);
                        }
                        Err(err) => {
                            state.toast = Some(format!("Voice input failed: {err}"));
                        }
                    }
                }
            }
        }
        changed
    }

    /// The app window got or lost the keyboard focus.
    pub fn on_window_focus(state: &mut Self, focused: bool, tx: &mut Tx) {
        state.window_focused = focused;
        tx.live_only();
    }

    /// The app quits. Rune ends the process without dropping the state, so what is not written now
    /// is lost.
    pub fn on_quit(state: &mut Self, _tx: &mut Tx) {
        state.save_workspace_layout();
        if let Some(rt) = &state.runtime {
            rt.flush_settings_sync(state.settings_store.path(), state.settings_store.settings());
        }
    }

    /// Global keyboard shortcuts when no text control consumes the key.
    pub fn on_key(state: &mut Self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        if crate::ui::turn_strip::on_key(state, ev, tx) {
            return true;
        }
        match ev.key {
            Key::Escape => {
                if state.lightbox.is_some() {
                    if !state.image_zoom.owns_escape() {
                        state.lightbox = None;
                        return true;
                    }
                    return false;
                }
                if state.open_select.take().is_some() {
                    return true;
                }
                if state.active_modal.take().is_some() {
                    return true;
                }
                if state.renaming_session_id.take().is_some() {
                    return true;
                }
                if let Some(WorkspaceTab::Media { zoom, .. }) = state.workspace.focused_tab_mut()
                    && zoom.owns_escape()
                {
                    zoom.fit(tx);
                    return true;
                }
                let target = state.focused_pane_target();
                if target.session(state).search_open {
                    target.session_mut(state).search_open = false;
                    return true;
                }
                if target.effective_subagent_id(state).is_some() {
                    state.inspect_subagent_for(&target, None);
                    return true;
                }
                if target.session(state).thread.is_running() {
                    state.cancel_turn_for(&target);
                    return true;
                }
                state.restore_maximized_pane()
            }
            Key::Command('k') => {
                if state.active_modal == Some(ActiveModal::CommandPalette) {
                    state.active_modal = None;
                } else {
                    state.palette_query = TextEdit::new("");
                    state.active_modal = Some(ActiveModal::CommandPalette);
                }
                true
            }
            Key::Command('b') => {
                state.toggle_sidebar();
                true
            }
            Key::Command('n') => {
                if state.active_connection().is_connected() {
                    state.create_new_session();
                    return true;
                }
                false
            }
            Key::Command('f') => {
                let session = state.active_connection_mut().active_session_mut();
                session.search_open = !session.search_open;
                if session.search_open {
                    session.recompute_search();
                }
                true
            }
            Key::Command('\\') if ev.mods.shift => {
                state.split_focused_pane(DockAxis::Vertical);
                true
            }
            Key::Command('|') => {
                state.split_focused_pane(DockAxis::Vertical);
                true
            }
            Key::Command('\\') => {
                state.split_focused_pane(DockAxis::Horizontal);
                true
            }
            Key::Command('w') => state.close_active_tab_in_focused_pane(),
            Key::Command('z') if ev.mods.shift => state.toggle_maximize_focused_pane(),
            Key::Command('Z') => state.toggle_maximize_focused_pane(),
            Key::Command('o') if ev.mods.shift => {
                let target = state.focused_pane_target();
                let sess = target.session_mut(state);
                sess.view_mode = match sess.view_mode {
                    agentpool_core::settings::ChatViewMode::Overview => {
                        agentpool_core::settings::ChatViewMode::Transcript
                    }
                    agentpool_core::settings::ChatViewMode::Transcript => {
                        agentpool_core::settings::ChatViewMode::Overview
                    }
                };
                true
            }
            Key::Command('O') => {
                let target = state.focused_pane_target();
                let sess = target.session_mut(state);
                sess.view_mode = match sess.view_mode {
                    agentpool_core::settings::ChatViewMode::Overview => {
                        agentpool_core::settings::ChatViewMode::Transcript
                    }
                    agentpool_core::settings::ChatViewMode::Transcript => {
                        agentpool_core::settings::ChatViewMode::Overview
                    }
                };
                true
            }
            Key::Tab if ev.mods.ctrl && ev.mods.shift => state.cycle_tab_in_focused_pane(-1),
            Key::Tab if ev.mods.ctrl => state.cycle_tab_in_focused_pane(1),
            Key::Command('[') if ev.mods.shift => state.cycle_tab_in_focused_pane(-1),
            Key::Command('{') => state.cycle_tab_in_focused_pane(-1),
            Key::Command(']') if ev.mods.shift => state.cycle_tab_in_focused_pane(1),
            Key::Command('}') => state.cycle_tab_in_focused_pane(1),
            Key::Command(ch @ '1'..='9') if state.workspace.pane_count() > 1 => {
                let idx = (ch as usize) - ('1' as usize);
                state.focus_pane_by_index(idx)
            }
            Key::Command(',') => {
                state.open_settings_modal();
                true
            }
            Key::Command('q') => {
                tx.quit();
                true
            }
            _ => false,
        }
    }

    // -------------------------------------------------------------------------
    // Theme & settings
    // -------------------------------------------------------------------------

    pub fn is_dark(&self, system_dark: bool) -> bool {
        match self.settings_store.settings().theme {
            ThemePreference::Dark => true,
            ThemePreference::Light => false,
            ThemePreference::System => system_dark,
        }
    }

    pub fn persist_settings(&self) {
        if let Some(rt) = &self.runtime {
            rt.persist_settings(
                self.settings_store.path().to_path_buf(),
                self.settings_store.settings().clone(),
            );
        }
    }

    pub fn toggle_sidebar(&mut self) {
        self.sidebar_pane.toggle();
        let open = self.sidebar_pane.is_open();
        self.settings_store.settings_mut().sidebar_open = open;
        self.persist_settings();
    }

    pub fn is_audio_playing(&self, audio_key: u64) -> bool {
        self.audio_playback
            .as_ref()
            .is_some_and(|(k, _)| *k == audio_key)
    }

    pub fn stop_audio_playback(&mut self) {
        if let Some((_, player)) = self.audio_playback.take() {
            player.stop();
        }
    }

    pub fn toggle_audio_playback(&mut self, audio_key: u64, wav_bytes: &[u8]) {
        if self.is_audio_playing(audio_key) {
            self.stop_audio_playback();
            return;
        }
        self.stop_audio_playback();
        let Some(decoded) = agentpool_core::thread::decode_wav_pcm(wav_bytes) else {
            self.toast =
                Some("Inline playback supports PCM WAV clips; use Save to open externally.".into());
            return;
        };
        let tx = self.inbox_tx.clone();
        let waker = self.waker.clone();
        match AudioPlayer::start(
            decoded,
            Box::new(move || {
                let _ = tx.try_send(UiInboxEvent::AudioPlaybackFinished(audio_key));
                if let Some(wake) = waker {
                    wake();
                }
            }),
        ) {
            Ok(player) => {
                self.audio_playback = Some((audio_key, player));
            }
            Err(err) => {
                self.toast = Some(format!("Audio playback failed: {err}"));
            }
        }
    }

    pub fn toggle_inspector_tab(&mut self, tab: InspectorTab) {
        if self.inspector_pane.is_open() && self.inspector_tab == tab {
            self.inspector_pane.set_open(false);
        } else {
            self.inspector_tab = tab;
            self.inspector_pane.set_open(true);
            match tab {
                InspectorTab::GitChanges => self.refresh_git_changes(),
                InspectorTab::Files => self.scan_active_workspace(),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::{AgentEvent, PendingPermission, SessionActivity};

    use super::*;
    use crate::demo;

    #[test]
    fn dictation_goes_to_the_session_it_was_started_in() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let recorded = |s: &mut AppState, outcome| {
            let event = UiInboxEvent::SpeechFinished(Ok(outcome));
            s.inbox_tx.try_send(event).unwrap();
            AppState::poll(s, 0.0, &mut Tx::default());
        };
        let text = || SpeechOutcome::Transcript("dictated".into());

        // What starting a recording in `sess-arch` stores.
        let start = s.focused_pane_target();
        assert_eq!(start.session_id.as_deref(), Some("sess-arch"));
        s.resume_or_switch_session("sess-mcp");
        for outcome in [text(), SpeechOutcome::AudioClip("clip.wav".into())] {
            s.voice_target = Some(start.clone());
            recorded(&mut s, outcome);
        }
        let sessions = &s.connections[0].open_sessions;
        assert_eq!(sessions["sess-arch"].composer.text, "dictated");
        assert_eq!(sessions["sess-arch"].attached_files.len(), 1);
        assert_eq!(sessions["sess-mcp"].composer.text, "");
        assert!(sessions["sess-mcp"].attached_files.is_empty());

        // The text is not lost if that session is closed by then.
        s.voice_target = Some(start);
        s.close_session("sess-arch");
        recorded(&mut s, text());
        assert_eq!(s.active_session().composer.text, "dictated");
    }

    #[test]
    fn quitting_saves_the_tabs_and_settings() {
        let dir = std::env::temp_dir().join(format!("agentpool-quit-{}", std::process::id()));
        let path = dir.join("settings.json");
        let mut s = AppState::init();
        s.settings_store = AppSettingsStore::empty(path.clone());
        s.runtime = Some(WorkerRuntime::start(s.inbox_tx.clone(), Arc::new(|| {})));
        let quit = |s: &mut AppState| {
            AppState::on_quit(s, &mut Tx::default());
            AppSettingsStore::load_from(path.clone()).settings().clone()
        };
        // The tab gets another session without a change of the settings.
        for id in ["first", "second"] {
            s.set_active_session_tab(1, Some(id.into()), None);
            assert_ne!(
                s.settings_store.settings().workspace_layout,
                s.snapshot_workspace_layout()
            );
            let saved = quit(&mut s);
            assert!(saved.workspace_layout.is_some());
            assert_eq!(saved.workspace_layout, s.snapshot_workspace_layout());
        }
        // The background thread may not have written this one yet.
        s.toggle_filter_cwd();
        assert!(quit(&mut s).filter_sessions_by_cwd);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn waiting_agents_and_unseen_turns_notify() {
        let ask = || {
            AgentEvent::PermissionRequested(PendingPermission {
                request_id: 1,
                title: "Run make?".into(),
                description: None,
                options: vec![],
                tool_call_id: None,
                command: None,
            })
        };
        let state = AgentEvent::SessionState;
        let idle = SessionActivity::Idle { stop_reason: None };
        for (id, window_focused, wanted) in [
            // `sess-arch` is on screen.
            ("sess-arch", true, false),
            ("sess-arch", false, true),
            ("sess-mcp", true, true),
        ] {
            let mut s = AppState::init();
            demo::scene_full(&mut s);
            s.settings_store.settings_mut().desktop_notifications = true;
            AppState::on_window_focus(&mut s, window_focused, &mut rune::Tx::default());
            let on = |event| AgentEvent::SessionEvent {
                session_id: id.into(),
                event: Box::new(event),
            };
            let events = [state(SessionActivity::Running), ask(), state(idle.clone())];
            s.handle_agent_events_for(1, events.map(on).into());
            let kinds: Vec<&str> = s
                .notified
                .iter()
                .map(|text| text.split(" in ").next().unwrap())
                .collect();
            let all = ["Permission needed", "Turn completed"];
            assert_eq!(kinds, if wanted { &all[..] } else { &[] }, "{id}");
        }

        // An approval for the local tools of an agent that is not on screen.
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        s.settings_store.settings_mut().desktop_notifications = true;
        s.handle_agent_events_for(1, vec![ask()]);
        assert!(s.notified.is_empty());
        s.handle_agent_events_for(2, vec![ask()]);
        assert_eq!(s.notified, ["Permission needed"]);
    }
}
