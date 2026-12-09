//! Plain-Rust Rune application state and action/event orchestration over `agentpool-core`.
//!
//! No `Entity<T>`, no `WeakEntity`, no `Subscription` boilerplate: all workspace, connection,
//! session, modal, and inspector state lives directly in [`AppState`], mutated synchronously
//! by Rune handlers and `AppState::poll`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use agentpool_core::{
    completion::match_slash_commands,
    delegation::{
        ConnectionId, DelegationPhase, PendingDelegation, extract_transcript_messages,
        extract_turn_outcome,
    },
    entry_view_state::EntryViewState,
    events::{SessionBatchSummary, describe_incoming_event},
    file_preview::language_for_path,
    notifications::{NotificationEventKind, should_notify},
    services::{
        agent::{
            AcpLaunchConfig, AgentEvent, AgentLaunchTarget, AgentProfile, AgentProfileStore,
            AgentRequest, AgentSource, AuthStatusInfo, ConfigOptionValueUi, ConnectionStatus,
            ElicitationDecision, ElicitationFieldKind, ElicitationModeUi, ElicitationValue,
            McpServerConfig, PermissionDecision, ProviderInfoUi, RegistryAgent,
            RegistryIndex, SessionActivity, SessionCapabilitiesInfo, SessionSetupOptions,
            SessionStatusUi, SlashCommandUi, ToolCallBlock, WorkspaceMcpTarget, parse_args_line,
            parse_env_lines, parse_header_lines, spawn_terminal_auth,
        },
        workspace_mcp::{
            DelegationOutcome, WorkspaceAgentProfileInfo, WorkspaceConnectionInfo,
            WorkspaceMcpAction, WorkspaceMcpHttpServer, WorkspaceMcpServer, WorkspaceSessionInfo,
            WorkspaceSessionTranscript, WorkspaceSnapshot,
        },
    },
    settings::{AppSettings, AppSettingsStore, McpServerPreset, SessionGrouping, ThemePreference},
    thread::{
        AcpThread, DebugDirection, DebugLog, ExportFormat, GitChangesSnapshot,
        LocalSkill, MessageQueue, PromptHistory, QueueEntryId, SessionListState, ThreadEntry,
        TranscriptSearchMatch, export_thread_json, export_thread_markdown, extract_at_file_query,
        match_workspace_files, normalize_dir_key, search_thread_entries, strip_at_file_query,
        suggested_export_filename,
    },
};
use async_channel::{Receiver, Sender, unbounded};
use mcp_registry::ServerResponse;
use rune::{Key, KeyEvent, TextEdit, Tx, Waker};
use rune_kit::diff::{DiffMode, DiffState, parse as parse_unified_diff};
use rune_kit::shell::PaneState;

use crate::worker::{UiInboxEvent, WorkerRuntime};

pub const STDERR_TAIL_LINES: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTab {
    DebugLog,
    Files,
    GitChanges,
    FileViewer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveModal {
    CommandPalette,
    AgentsManager,
    SessionSetup,
    Settings,
    Providers,
    SkillsInspector,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentsTab {
    Saved,
    Registry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentFormMode {
    Local,
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupTab {
    Configured,
    Registry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpAddMode {
    Stdio,
    Http,
    Acp,
}

pub struct FileViewerState {
    pub path: PathBuf,
    pub language: &'static str,
    pub content: Option<String>,
    pub truncated: bool,
    pub error: Option<String>,
    pub loading: bool,
}

pub struct AgentsModalState {
    pub tab: AgentsTab,
    pub form_mode: AgentFormMode,
    pub editing_id: Option<String>,
    pub name: TextEdit,
    pub command: TextEdit,
    pub args: TextEdit,
    pub env: TextEdit,
    pub url: TextEdit,
    pub bearer_token: TextEdit,
    pub headers: TextEdit,
    pub local_tools: bool,
    pub local_tools_trust_agent: bool,
    pub form_error: Option<String>,
    pub registry_search: TextEdit,
    pub registry_loading: bool,
    pub registry_error: Option<String>,
}

impl Default for AgentsModalState {
    fn default() -> Self {
        Self {
            tab: AgentsTab::Saved,
            form_mode: AgentFormMode::Local,
            editing_id: None,
            name: TextEdit::new(""),
            command: TextEdit::new(""),
            args: TextEdit::new(""),
            env: TextEdit::new(""),
            url: TextEdit::new(""),
            bearer_token: TextEdit::new(""),
            headers: TextEdit::new(""),
            local_tools: false,
            local_tools_trust_agent: false,
            form_error: None,
            registry_search: TextEdit::new(""),
            registry_loading: false,
            registry_error: None,
        }
    }
}

pub struct SetupModalState {
    pub tab: SetupTab,
    pub system_prompt: TextEdit,
    pub mcp_mode: McpAddMode,
    pub mcp_name: TextEdit,
    pub mcp_command_or_url: TextEdit,
    pub mcp_args: TextEdit,
    pub mcp_error: Option<String>,
    pub registry_search: TextEdit,
    pub registry_loading: bool,
    pub registry_error: Option<String>,
    pub registry_gen: u64,
}

impl Default for SetupModalState {
    fn default() -> Self {
        Self {
            tab: SetupTab::Configured,
            system_prompt: TextEdit::new(""),
            mcp_mode: McpAddMode::Stdio,
            mcp_name: TextEdit::new(""),
            mcp_command_or_url: TextEdit::new(""),
            mcp_args: TextEdit::new(""),
            mcp_error: None,
            registry_search: TextEdit::new(""),
            registry_loading: false,
            registry_error: None,
            registry_gen: 0,
        }
    }
}

pub struct SettingsFormState {
    pub default_system_prompt: TextEdit,
    pub speech_endpoint: TextEdit,
    pub speech_model: TextEdit,
    pub speech_api_key: TextEdit,
    pub speech_language: TextEdit,
}

impl SettingsFormState {
    pub fn from_settings(s: &AppSettings) -> Self {
        Self {
            default_system_prompt: TextEdit::new(
                s.default_system_prompt.clone().unwrap_or_default(),
            ),
            speech_endpoint: TextEdit::new(s.speech.endpoint_url.clone()),
            speech_model: TextEdit::new(s.speech.model.clone()),
            speech_api_key: TextEdit::new(s.speech.api_key.clone().unwrap_or_default()),
            speech_language: TextEdit::new(s.speech.language.clone().unwrap_or_default()),
        }
    }
}

/// Complete state for one open ACP v2 session.
pub struct OpenSessionState {
    pub thread: AcpThread,
    pub composer: TextEdit,
    pub attached_files: Vec<PathBuf>,
    pub selected_skills: Vec<String>,
    pub slash_dismissed: bool,
    pub at_dismissed: bool,
    pub prompt_history: PromptHistory,
    pub message_queue: MessageQueue,
    pub entry_view_state: EntryViewState,
    pub viewed_subagent_id: Option<String>,
    pub plan_expanded: bool,
    pub stderr_expanded: bool,
    pub has_unread: bool,
    pub search_open: bool,
    pub search_input: TextEdit,
    pub search_matches: Vec<TranscriptSearchMatch>,
    pub search_cursor: usize,
    /// Structured elicitation form field buffers keyed by field name.
    pub elicitation_request_id: Option<u64>,
    pub elicitation_texts: HashMap<String, TextEdit>,
    pub elicitation_bools: HashMap<String, bool>,
    pub elicitation_choices: HashMap<String, Vec<String>>,
    pub elicitation_error: Option<String>,
    /// Native Rune `DiffState`s keyed by `"{tool_call_id}:{block_index}"`.
    pub diff_states: HashMap<String, (String, DiffState)>,
    pub diff_mode: DiffMode,
}

impl OpenSessionState {
    pub fn new(session_id: Option<String>, capabilities: Option<SessionCapabilitiesInfo>) -> Self {
        let mut thread = AcpThread::new();
        if let Some(caps) = capabilities {
            thread.set_capabilities(caps);
        }
        if let Some(sid) = session_id {
            thread.set_session_id(Some(sid));
        }
        Self {
            thread,
            composer: TextEdit::new(""),
            attached_files: Vec::new(),
            selected_skills: Vec::new(),
            slash_dismissed: false,
            at_dismissed: false,
            prompt_history: PromptHistory::default(),
            message_queue: MessageQueue::default(),
            entry_view_state: EntryViewState::new(),
            viewed_subagent_id: None,
            plan_expanded: true,
            stderr_expanded: false,
            has_unread: false,
            search_open: false,
            search_input: TextEdit::new(""),
            search_matches: Vec::new(),
            search_cursor: 0,
            elicitation_request_id: None,
            elicitation_texts: HashMap::new(),
            elicitation_bools: HashMap::new(),
            elicitation_choices: HashMap::new(),
            elicitation_error: None,
            diff_states: HashMap::new(),
            diff_mode: DiffMode::Unified,
        }
    }

    pub fn viewed_thread(&self) -> &AcpThread {
        if let Some(sub_id) = self.viewed_subagent_id.as_deref()
            && let Some(sub) = self.thread.find_thread(sub_id)
        {
            return sub;
        }
        &self.thread
    }

    pub fn view_scope(&self) -> &str {
        self.viewed_subagent_id.as_deref().unwrap_or("")
    }

    /// Synchronize native Rune `DiffState`s for any `ToolCallBlock::Diff` blocks in the thread.
    pub fn sync_diff_states(&mut self) {
        let mode = self.diff_mode;
        for entry in self.thread.entries() {
            if let ThreadEntry::ToolCall(tc) = entry {
                for (bix, block) in tc.blocks.iter().enumerate() {
                    if let ToolCallBlock::Diff {
                        patch: Some(patch), ..
                    } = block
                    {
                        let key = format!("{}:{bix}", tc.id);
                        let sig = format!("{}:{}", patch.len(), patch.as_bytes().first().copied().unwrap_or(0));
                        let needs_update = self
                            .diff_states
                            .get(&key)
                            .is_none_or(|(prev_sig, _)| prev_sig != &sig);
                        if needs_update {
                            let files = parse_unified_diff(patch);
                            if !files.is_empty() {
                                let mut state = DiffState::new(files);
                                state.set_mode(mode);
                                self.diff_states.insert(key, (sig, state));
                            }
                        }
                    }
                }
            }
        }
    }

    /// Synchronize elicitation form field buffers with the head pending elicitation in `self.thread`.
    pub fn sync_elicitation_form(&mut self) {
        let Some(pending) = self.thread.pending_elicitations().first().cloned() else {
            self.elicitation_request_id = None;
            self.elicitation_texts.clear();
            self.elicitation_bools.clear();
            self.elicitation_choices.clear();
            self.elicitation_error = None;
            return;
        };
        if self.elicitation_request_id == Some(pending.request_id) {
            return;
        }
        self.elicitation_request_id = Some(pending.request_id);
        self.elicitation_texts.clear();
        self.elicitation_bools.clear();
        self.elicitation_choices.clear();
        self.elicitation_error = None;

        if let ElicitationModeUi::Form { fields, .. } = &pending.mode {
            for field in fields {
                match &field.kind {
                    ElicitationFieldKind::Boolean { default } => {
                        self.elicitation_bools
                            .insert(field.name.clone(), default.unwrap_or(false));
                    }
                    ElicitationFieldKind::SingleSelect { default, .. } => {
                        let initial = default.clone().into_iter().collect();
                        self.elicitation_choices.insert(field.name.clone(), initial);
                    }
                    ElicitationFieldKind::MultiSelect { defaults, .. } => {
                        self.elicitation_choices
                            .insert(field.name.clone(), defaults.clone());
                    }
                    ElicitationFieldKind::Text { default, .. } => {
                        self.elicitation_texts.insert(
                            field.name.clone(),
                            TextEdit::new(default.clone().unwrap_or_default()),
                        );
                    }
                    ElicitationFieldKind::Integer { default, .. } => {
                        self.elicitation_texts.insert(
                            field.name.clone(),
                            TextEdit::new(default.map(|v| v.to_string()).unwrap_or_default()),
                        );
                    }
                    ElicitationFieldKind::Number { default, .. } => {
                        self.elicitation_texts.insert(
                            field.name.clone(),
                            TextEdit::new(default.map(|v| v.to_string()).unwrap_or_default()),
                        );
                    }
                }
            }
        }
    }

    pub fn recompute_search(&mut self) {
        let q = self.search_input.text.trim().to_string();
        if q.is_empty() {
            self.search_matches.clear();
            self.search_cursor = 0;
        } else {
            self.search_matches = search_thread_entries(self.viewed_thread(), &q);
            if self.search_cursor >= self.search_matches.len() {
                self.search_cursor = 0;
            }
        }
    }
}

/// Connection-scoped ACP workspace state.
pub struct ConnectionState {
    pub id: ConnectionId,
    pub label: String,
    pub cwd: PathBuf,
    pub request_tx: Sender<AgentRequest>,
    pub status: ConnectionStatus,
    pub active_profile_id: Option<String>,
    pub last_connect_target: Option<AgentLaunchTarget>,
    pub pending_reconnect_session_id: Option<String>,
    pub capabilities: SessionCapabilitiesInfo,
    pub auth_status: Option<AuthStatusInfo>,
    pub remote_session_statuses: HashMap<String, SessionStatusUi>,
    pub providers: Vec<ProviderInfoUi>,
    pub session_list: SessionListState,
    pub open_sessions: HashMap<String, OpenSessionState>,
    pub active_session_id: Option<String>,
    pub fallback_session: OpenSessionState,
    pub workspace_files: Vec<String>,
    pub local_skills: Vec<LocalSkill>,
    pub workspace_files_cwd: Option<PathBuf>,
    pub collapsed_subagents: HashSet<String>,
    pub collapsed_dirs: HashSet<PathBuf>,
    pub debug_log: DebugLog,
    pub debug_search: TextEdit,
    pub last_error: Option<String>,
    pub stderr_tail: VecDeque<String>,
    pub delegated_sessions: HashSet<String>,
}

impl ConnectionState {
    pub fn new(
        id: ConnectionId,
        label: String,
        cwd: PathBuf,
        request_tx: Sender<AgentRequest>,
    ) -> Self {
        Self {
            id,
            label,
            cwd,
            request_tx,
            status: ConnectionStatus::Disconnected,
            active_profile_id: None,
            last_connect_target: None,
            pending_reconnect_session_id: None,
            capabilities: SessionCapabilitiesInfo::default(),
            auth_status: None,
            remote_session_statuses: HashMap::new(),
            providers: Vec::new(),
            session_list: SessionListState::default(),
            open_sessions: HashMap::new(),
            active_session_id: None,
            fallback_session: OpenSessionState::new(None, None),
            workspace_files: Vec::new(),
            local_skills: Vec::new(),
            workspace_files_cwd: None,
            collapsed_subagents: HashSet::new(),
            collapsed_dirs: HashSet::new(),
            debug_log: DebugLog::default(),
            debug_search: TextEdit::new(""),
            last_error: None,
            stderr_tail: VecDeque::new(),
            delegated_sessions: HashSet::new(),
        }
    }

    pub fn agent_scope_key(&self) -> String {
        if let Some(pid) = &self.active_profile_id {
            return format!("profile:{pid}");
        }
        format!("agent:{}", self.display_name())
    }

    pub fn display_name(&self) -> String {
        match &self.status {
            ConnectionStatus::Connected { agent_name, .. }
            | ConnectionStatus::AuthRequired { agent_name, .. } => agent_name.clone(),
            ConnectionStatus::Connecting(target) => target.clone(),
            ConnectionStatus::Disconnected => self.label.clone(),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.status.is_connected()
    }

    pub fn is_connecting(&self) -> bool {
        self.status.is_connecting()
    }

    pub fn is_auth_required(&self) -> bool {
        self.status.is_auth_required()
    }

    pub fn active_session(&self) -> &OpenSessionState {
        self.active_session_id
            .as_deref()
            .and_then(|sid| self.open_sessions.get(sid))
            .unwrap_or(&self.fallback_session)
    }

    pub fn active_session_mut(&mut self) -> &mut OpenSessionState {
        if let Some(sid) = self.active_session_id.as_deref()
            && self.open_sessions.contains_key(sid)
        {
            return self.open_sessions.get_mut(sid).expect("checked");
        }
        &mut self.fallback_session
    }

    pub fn active_session_cwd(&self) -> PathBuf {
        if let Some(dir) = self.active_session().thread.cwd() {
            return dir.to_path_buf();
        }
        if let Some(sid) = self.active_session_id.as_deref()
            && let Some(summary) = self.session_list.find(sid)
        {
            return summary.cwd.clone();
        }
        self.cwd.clone()
    }

    pub fn push_stderr_line(&mut self, line: &str) {
        if self.stderr_tail.len() >= STDERR_TAIL_LINES {
            self.stderr_tail.pop_front();
        }
        self.stderr_tail.push_back(line.to_string());
    }

    pub fn send(&self, req: AgentRequest) {
        let _ = self.request_tx.try_send(req);
    }

    pub fn record_outgoing(&mut self, kind: &str, summary: impl Into<String>) {
        self.debug_log
            .push(DebugDirection::Outgoing, kind, summary.into());
    }
}

/// Root Rune application state.
pub struct AppState {
    pub agent_profiles: AgentProfileStore,
    pub settings_store: AppSettingsStore,
    pub session_setup: SessionSetupOptions,
    pub selected_profile_id: Option<String>,
    pub connections: Vec<ConnectionState>,
    pub active_connection_id: ConnectionId,
    pub next_connection_id: ConnectionId,

    // Layout & chrome state
    pub sidebar_pane: PaneState,
    pub inspector_pane: PaneState,
    pub inspector_tab: InspectorTab,
    pub active_modal: Option<ActiveModal>,
    pub open_select: Option<String>,

    // Shared inputs
    pub connect_command: TextEdit,
    pub sidebar_search: TextEdit,
    pub palette_query: TextEdit,
    pub skills_search: TextEdit,

    // Modal state
    pub agents_modal: AgentsModalState,
    pub setup_modal: SetupModalState,
    pub settings_form: SettingsFormState,

    // Caches & inspector data
    pub registry_cache: Option<RegistryIndex>,
    pub registry_icons: BTreeMap<String, PathBuf>,
    pub mcp_registry_cache: Vec<ServerResponse>,
    pub mcp_registry_next_cursor: Option<String>,
    pub file_viewer: Option<FileViewerState>,
    pub git_changes: Option<GitChangesSnapshot>,
    pub toast: Option<String>,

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

        let cli_has_cwd = std::env::args().any(|a| a == "--cwd" || a.starts_with("--cwd="));
        if !cli_has_cwd
            && let Some(saved_cwd) = settings_store.settings().last_cwd.clone()
            && saved_cwd.is_dir()
        {
            launch_config.cwd = saved_cwd;
        }

        let settings = settings_store.settings().clone();
        let mut session_setup = SessionSetupOptions {
            additional_directories: Vec::new(),
            system_prompt: settings.default_system_prompt.clone(),
            mcp_servers: settings.enabled_mcp_servers(),
            workspace_mcp: None,
            local_tools: false,
            local_tools_trust_agent: false,
        };
        if settings.workspace_mcp_enabled {
            session_setup.workspace_mcp = Some(WorkspaceMcpTarget {
                http_url: None,
                http_bearer_token: None,
            });
        }

        let selected_profile_id = agent_profiles.default_profile().map(|p| p.id.clone());
        let (workspace_mcp_server, workspace_mcp_rx) = WorkspaceMcpServer::new();
        workspace_mcp_server.set_allow_delegation(settings.workspace_mcp_allow_delegation);

        let (inbox_tx, inbox_rx) = unbounded();
        let (dummy_tx, _dummy_rx) = unbounded();

        let initial_conn = ConnectionState::new(
            1,
            "Agent 1".to_string(),
            launch_config.cwd,
            dummy_tx,
        );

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
            connections: vec![initial_conn],
            active_connection_id: 1,
            next_connection_id: 2,
            sidebar_pane,
            inspector_pane,
            inspector_tab: InspectorTab::DebugLog,
            active_modal: None,
            open_select: None,
            connect_command: TextEdit::new(
                launch_config.agent_command.clone().unwrap_or_default(),
            ),
            sidebar_search: TextEdit::new(""),
            palette_query: TextEdit::new(""),
            skills_search: TextEdit::new(""),
            agents_modal: AgentsModalState::default(),
            setup_modal,
            registry_cache: None,
            registry_icons: BTreeMap::new(),
            mcp_registry_cache: Vec::new(),
            mcp_registry_next_cursor: None,
            file_viewer: None,
            git_changes: None,
            toast: None,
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
        if state.demo_mode {
            return;
        }
        let runtime = WorkerRuntime::start(state.inbox_tx.clone(), waker);
        if let Some(rx) = state.workspace_mcp_rx.take() {
            runtime.bridge_workspace_mcp(rx);
        }
        // Spawn real ACP worker for the initial connection
        let initial_id = state.connections[0].id;
        let req_tx =
            runtime.spawn_connection(initial_id, Some(state.workspace_mcp_server.clone()));
        state.connections[0].request_tx = req_tx;

        let cwd = state.connections[0].cwd.clone();
        runtime.scan_workspace(initial_id, cwd);
        state.runtime = Some(runtime);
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
    }

    /// Called at the start of every frame when woken; drains background batches.
    pub fn poll(state: &mut Self, _time: f64, _tx: &mut Tx) -> bool {
        let mut changed = false;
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
                    if let Some(conn) = state.connection_mut(conn_id) {
                        conn.workspace_files = files;
                        conn.local_skills = skills;
                        conn.workspace_files_cwd = Some(cwd);
                    }
                }
                UiInboxEvent::AcpRegistryLoaded(res) => {
                    state.agents_modal.registry_loading = false;
                    match res {
                        Ok((index, icons)) => {
                            state.registry_cache = Some(index);
                            state.registry_icons = icons;
                            state.agents_modal.registry_error = None;
                        }
                        Err(err) => {
                            state.agents_modal.registry_error = Some(err);
                        }
                    }
                }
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
                    state.file_viewer = Some(match result {
                        Ok((content, truncated)) => FileViewerState {
                            path,
                            language: lang,
                            content: Some(content),
                            truncated,
                            error: None,
                            loading: false,
                        },
                        Err(err) => FileViewerState {
                            path,
                            language: lang,
                            content: None,
                            truncated: false,
                            error: Some(err),
                            loading: false,
                        },
                    });
                }
                UiInboxEvent::ExportFinished(res) => match res {
                    Ok(path) => {
                        state.toast = Some(format!("Exported transcript to {}", path.display()));
                    }
                    Err(err) => {
                        state.toast = Some(format!("Export failed: {err}"));
                    }
                },
            }
        }
        changed
    }

    /// Global keyboard shortcuts when no text control consumes the key.
    pub fn on_key(state: &mut Self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        match ev.key {
            Key::Escape => {
                if state.open_select.take().is_some() {
                    return true;
                }
                if state.active_modal.take().is_some() {
                    return true;
                }
                let session = state.active_connection_mut().active_session_mut();
                if session.search_open {
                    session.search_open = false;
                    return true;
                }
                if session.viewed_subagent_id.take().is_some() {
                    return true;
                }
                if session.thread.is_running() {
                    state.cancel_active_turn();
                    return true;
                }
                false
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

    pub fn toggle_theme(&mut self, system_dark: bool) {
        let next = if self.is_dark(system_dark) {
            ThemePreference::Light
        } else {
            ThemePreference::Dark
        };
        self.settings_store.settings_mut().theme = next;
        self.persist_settings();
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

    // -------------------------------------------------------------------------
    // Connections & profiles
    // -------------------------------------------------------------------------

    pub fn active_connection(&self) -> &ConnectionState {
        self.connections
            .iter()
            .find(|c| c.id == self.active_connection_id)
            .unwrap_or(&self.connections[0])
    }

    pub fn active_connection_mut(&mut self) -> &mut ConnectionState {
        let active_id = self.active_connection_id;
        let idx = self
            .connections
            .iter()
            .position(|c| c.id == active_id)
            .unwrap_or(0);
        &mut self.connections[idx]
    }

    pub fn connection_mut(&mut self, id: ConnectionId) -> Option<&mut ConnectionState> {
        self.connections.iter_mut().find(|c| c.id == id)
    }

    pub fn active_session(&self) -> &OpenSessionState {
        self.active_connection().active_session()
    }

    pub fn active_session_mut(&mut self) -> &mut OpenSessionState {
        self.active_connection_mut().active_session_mut()
    }

    pub fn add_connection(&mut self) -> ConnectionId {
        let id = self.next_connection_id;
        self.next_connection_id += 1;
        let cwd = self.active_connection().cwd.clone();
        let req_tx = if let Some(rt) = &self.runtime {
            rt.spawn_connection(id, Some(self.workspace_mcp_server.clone()))
        } else {
            unbounded().0
        };
        let label = format!("Agent {id}");
        self.connections
            .push(ConnectionState::new(id, label, cwd.clone(), req_tx));
        self.active_connection_id = id;
        if let Some(rt) = &self.runtime {
            rt.scan_workspace(id, cwd);
        }
        self.sync_workspace_mcp_snapshot();
        id
    }

    pub fn switch_connection(&mut self, id: ConnectionId) {
        if self.connections.iter().any(|c| c.id == id) {
            self.active_connection_id = id;
            self.active_connection_mut().active_session_mut().has_unread = false;
            self.sync_workspace_mcp_snapshot();
        }
    }

    pub fn session_setup_for_profile(&self, profile_id: Option<&str>) -> SessionSetupOptions {
        let mut setup = self.session_setup.clone();
        let profile = profile_id.and_then(|id| self.agent_profiles.find(id));
        setup.local_tools = profile.is_some_and(|p| p.local_tools);
        setup.local_tools_trust_agent = profile.is_some_and(|p| p.local_tools_trust_agent);
        setup
    }

    pub fn connect_quick_command(&mut self, command: &str) {
        let command = command.trim();
        if command.is_empty() {
            self.active_connection_mut().last_error =
                Some("Enter an ACP v2 agent command or ws:// / https:// URL.".to_string());
            return;
        }
        let setup = self.session_setup_for_profile(None);
        let target = AgentLaunchTarget::from_quick_input(command);
        let conn = self.active_connection_mut();
        conn.active_profile_id = None;
        conn.last_connect_target = Some(target.clone());
        conn.pending_reconnect_session_id = None;
        conn.last_error = None;
        conn.stderr_tail.clear();
        conn.label = command.to_string();
        let cwd = conn.cwd.clone();
        conn.record_outgoing("connect", command);
        conn.send(AgentRequest::Connect { target, cwd, setup });
    }

    pub fn connect_profile_by_id(&mut self, id: &str) {
        let Some(profile) = self.agent_profiles.find(id).cloned() else {
            return;
        };
        let setup = self.session_setup_for_profile(Some(&profile.id));
        match profile.to_launch_target() {
            Ok(target) => {
                let conn = self.active_connection_mut();
                conn.active_profile_id = Some(profile.id.clone());
                conn.last_connect_target = Some(target.clone());
                conn.pending_reconnect_session_id = None;
                conn.last_error = None;
                conn.stderr_tail.clear();
                conn.label = profile.name.clone();
                let cwd = conn.cwd.clone();
                conn.record_outgoing("connect", profile.name.clone());
                conn.send(AgentRequest::Connect { target, cwd, setup });
                self.selected_profile_id = Some(profile.id);
            }
            Err(err) => {
                self.active_connection_mut().last_error = Some(err.to_string());
            }
        }
    }

    pub fn disconnect_active(&mut self) {
        let conn = self.active_connection_mut();
        conn.pending_reconnect_session_id = conn.active_session_id.clone();
        conn.record_outgoing("disconnect", conn.display_name());
        conn.send(AgentRequest::Disconnect);
    }

    pub fn reconnect_active(&mut self) {
        let Some(target) = self.active_connection().last_connect_target.clone() else {
            return;
        };
        let setup =
            self.session_setup_for_profile(self.active_connection().active_profile_id.as_deref());
        let conn = self.active_connection_mut();
        conn.last_error = None;
        conn.stderr_tail.clear();
        let cwd = conn.cwd.clone();
        conn.record_outgoing("reconnect", target.display_label());
        conn.send(AgentRequest::Connect { target, cwd, setup });
    }

    // -------------------------------------------------------------------------
    // Sessions & composer actions
    // -------------------------------------------------------------------------

    pub fn create_new_session(&mut self) {
        let setup =
            self.session_setup_for_profile(self.active_connection().active_profile_id.as_deref());
        let cwd = self.active_connection().cwd.clone();
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/new", cwd.display().to_string());
        conn.send(AgentRequest::NewSession {
            cwd: Some(cwd),
            setup,
            delegation_id: None,
        });
    }

    pub fn resume_or_switch_session(&mut self, session_id: &str) {
        if self
            .active_connection()
            .open_sessions
            .contains_key(session_id)
        {
            let conn = self.active_connection_mut();
            conn.active_session_id = Some(session_id.to_string());
            if let Some(s) = conn.open_sessions.get_mut(session_id) {
                s.has_unread = false;
                s.viewed_subagent_id = None;
            }
            self.sync_workspace_mcp_snapshot();
            return;
        }
        let summary = self.active_connection().session_list.find(session_id).cloned();
        let cwd = summary
            .as_ref()
            .map(|s| s.cwd.clone())
            .unwrap_or_else(|| self.active_connection().cwd.clone());
        let title = summary.and_then(|s| s.title);
        let setup =
            self.session_setup_for_profile(self.active_connection().active_profile_id.as_deref());
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/resume", session_id);
        conn.send(AgentRequest::ResumeSession {
            session_id: session_id.to_string(),
            cwd,
            title,
            cursor: None,
            setup,
        });
    }

    pub fn close_session(&mut self, session_id: &str) {
        let conn = self.active_connection_mut();
        if conn.open_sessions.len() <= 1 {
            return;
        }
        conn.open_sessions.remove(session_id);
        conn.record_outgoing("session/close", session_id);
        conn.send(AgentRequest::CloseSession {
            session_id: session_id.to_string(),
        });
        if conn.active_session_id.as_deref() == Some(session_id) {
            conn.active_session_id = conn.open_sessions.keys().next().cloned();
        }
        self.sync_workspace_mcp_snapshot();
    }

    pub fn fork_active_session(&mut self) {
        let Some(sid) = self.active_connection().active_session_id.clone() else {
            return;
        };
        let cwd = self.active_connection().active_session_cwd();
        let setup =
            self.session_setup_for_profile(self.active_connection().active_profile_id.as_deref());
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/fork", &sid);
        conn.send(AgentRequest::ForkSession {
            session_id: sid,
            cwd: Some(cwd),
            cursor_id: None,
            setup,
        });
    }

    pub fn is_session_pinned(&self, session_id: &str) -> bool {
        let scope = self.active_connection().agent_scope_key();
        self.settings_store
            .settings()
            .is_session_pinned_for(&scope, session_id)
    }

    pub fn toggle_pin_session(&mut self, session_id: &str) {
        let scope = self.active_connection().agent_scope_key();
        let pinned = self
            .settings_store
            .settings_mut()
            .toggle_pin_session_for(&scope, session_id);
        self.persist_settings();
        self.toast = Some(if pinned {
            "Pinned session".into()
        } else {
            "Unpinned session".into()
        });
    }

    pub fn inspect_subagent(&mut self, subagent_id: Option<String>) {
        let session = self.active_session_mut();
        session.viewed_subagent_id = subagent_id;
        session.recompute_search();
    }

    pub fn cancel_subagent(&mut self, subagent_id: String) {
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/cancel", format!("subagent {subagent_id}"));
        conn.send(AgentRequest::CancelSubagent {
            session_id: subagent_id,
        });
    }

    pub fn active_slash_matches(&self) -> Vec<SlashCommandUi> {
        let conn = self.active_connection();
        let session = conn.active_session();
        if session.slash_dismissed || !conn.is_connected() {
            return Vec::new();
        }
        match_slash_commands(&session.composer.text, session.thread.available_commands(), 8)
    }

    pub fn active_at_file_matches(&self) -> Option<(usize, Vec<String>)> {
        let conn = self.active_connection();
        let session = conn.active_session();
        if session.at_dismissed || !conn.is_connected() {
            return None;
        }
        let (at_pos, query) = extract_at_file_query(&session.composer.text)?;
        let matches: Vec<String> = match_workspace_files(&conn.workspace_files, query, 8)
            .into_iter()
            .map(str::to_string)
            .collect();
        if matches.is_empty() {
            None
        } else {
            Some((at_pos, matches))
        }
    }

    pub fn select_slash_command(&mut self, cmd: &SlashCommandUi) {
        if cmd.is_skill {
            let session = self.active_session_mut();
            if !session.selected_skills.contains(&cmd.name) {
                session.selected_skills.push(cmd.name.clone());
            }
            session.composer = TextEdit::new("");
            session.slash_dismissed = true;
        } else {
            let next = if cmd.input_hint.is_some() {
                format!("/{} ", cmd.name)
            } else {
                format!("/{}", cmd.name)
            };
            let session = self.active_session_mut();
            session.composer = TextEdit::new(next);
            session.slash_dismissed = true;
        }
    }

    pub fn select_at_file(&mut self, at_pos: usize, rel_path: String) {
        let cwd = self.active_connection().active_session_cwd();
        let full = cwd.join(&rel_path);
        let session = self.active_session_mut();
        if !session.attached_files.contains(&full) {
            session.attached_files.push(full);
        }
        let stripped = strip_at_file_query(&session.composer.text, at_pos);
        session.composer = TextEdit::new(stripped);
        session.at_dismissed = true;
    }

    pub fn submit_prompt(&mut self) {
        // Apply top autocomplete match on Enter if active
        if let Some(top) = self.active_slash_matches().first().cloned() {
            self.select_slash_command(&top);
            return;
        }
        if let Some((at_pos, files)) = self.active_at_file_matches()
            && let Some(first) = files.into_iter().next()
        {
            self.select_at_file(at_pos, first);
            return;
        }

        let conn_connected = self.active_connection().is_connected();
        if !conn_connected {
            return;
        }

        let (text, files, skills, is_running) = {
            let session = self.active_session_mut();
            let text = session.composer.text.trim().to_string();
            if text.is_empty() && session.attached_files.is_empty() && session.selected_skills.is_empty() {
                return;
            }
            let files = std::mem::take(&mut session.attached_files);
            let skills = std::mem::take(&mut session.selected_skills);
            session.composer = TextEdit::new("");
            session.slash_dismissed = false;
            session.at_dismissed = false;
            if !text.is_empty() {
                session.prompt_history.push(&text);
            }
            let is_running = session.thread.is_running();
            (text, files, skills, is_running)
        };

        if is_running {
            self.active_session_mut()
                .message_queue
                .enqueue(text, files, skills);
        } else {
            self.dispatch_prompt(text, files, skills);
        }
    }

    pub fn submit_prompt_suggestion(&mut self, suggestion: String) {
        if !self.active_connection().is_connected() {
            return;
        }
        self.dispatch_prompt(suggestion, Vec::new(), Vec::new());
    }

    pub fn dispatch_prompt(&mut self, content: String, files: Vec<PathBuf>, skills: Vec<String>) {
        let conn = self.active_connection_mut();
        let target_sid = conn.active_session_id.clone();
        conn.active_session_mut()
            .thread
            .push_user_message(&content, files.clone());
        let summary = if content.len() > 60 {
            format!("{}…", content.chars().take(59).collect::<String>())
        } else {
            content.clone()
        };
        conn.record_outgoing("session/prompt", summary);
        conn.send(AgentRequest::Prompt {
            session_id: target_sid,
            content,
            files,
            skills,
        });
    }

    pub fn cancel_active_turn(&mut self) {
        let conn = self.active_connection_mut();
        let sid = conn.active_session_id.clone();
        conn.record_outgoing("session/cancel", sid.as_deref().unwrap_or("active"));
        conn.send(AgentRequest::Cancel { session_id: sid });
    }

    pub fn steer_queued_message(&mut self, id: QueueEntryId) {
        let Some(entry) = self.active_session_mut().message_queue.remove(id) else {
            return;
        };
        self.dispatch_prompt(entry.content, entry.files, entry.skills);
    }

    pub fn remove_queued_message(&mut self, id: QueueEntryId) {
        self.active_session_mut().message_queue.remove(id);
    }

    pub fn set_config_option(&mut self, config_id: String, value: ConfigOptionValueUi) {
        let conn = self.active_connection_mut();
        let sid = conn.active_session_id.clone();
        conn.record_outgoing("session/set_config_option", format!("{config_id}={value:?}"));
        conn.send(AgentRequest::SetConfigOption {
            session_id: sid,
            config_id,
            value,
        });
    }

    // -------------------------------------------------------------------------
    // Permissions, Auth & Elicitation
    // -------------------------------------------------------------------------

    pub fn respond_permission(&mut self, request_id: u64, decision: PermissionDecision) {
        let conn = self.active_connection_mut();
        for s in conn
            .open_sessions
            .values_mut()
            .chain(std::iter::once(&mut conn.fallback_session))
        {
            s.thread.resolve_permission(request_id);
        }
        conn.record_outgoing("permission/respond", format!("#{request_id}"));
        conn.send(AgentRequest::RespondPermission {
            request_id,
            decision,
        });
    }

    pub fn authenticate_method(&mut self, method_id: String, method_name: String) {
        let conn = self.active_connection_mut();
        conn.record_outgoing("auth/login", &method_id);
        conn.send(AgentRequest::Authenticate {
            method_id,
            method_name,
        });
    }

    pub fn launch_terminal_auth(
        &mut self,
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    ) {
        let cwd = self.active_connection().cwd.clone();
        let env_pairs: Vec<(String, String)> = env.into_iter().collect();
        match spawn_terminal_auth(&command, &args, &env_pairs, &cwd) {
            Ok(()) => self.toast = Some(format!("Launched terminal auth: {command}")),
            Err(err) => self.active_connection_mut().last_error = Some(err.to_string()),
        }
    }

    pub fn submit_elicitation(&mut self, request_id: u64) {
        let pending = self
            .active_session()
            .thread
            .pending_elicitations()
            .iter()
            .find(|e| e.request_id == request_id)
            .cloned();
        let Some(pending) = pending else {
            return;
        };

        let mut values = BTreeMap::new();
        if let ElicitationModeUi::Form { fields, .. } = &pending.mode {
            let session = self.active_session();
            for field in fields {
                match &field.kind {
                    ElicitationFieldKind::Boolean { .. } => {
                        let b = session
                            .elicitation_bools
                            .get(&field.name)
                            .copied()
                            .unwrap_or(false);
                        values.insert(field.name.clone(), ElicitationValue::Boolean(b));
                    }
                    ElicitationFieldKind::SingleSelect { .. } => {
                        if let Some(choice) = session
                            .elicitation_choices
                            .get(&field.name)
                            .and_then(|v| v.first())
                        {
                            values.insert(
                                field.name.clone(),
                                ElicitationValue::String(choice.clone()),
                            );
                        } else if field.required {
                            self.active_session_mut().elicitation_error =
                                Some(format!("`{}` is required.", field.label));
                            return;
                        }
                    }
                    ElicitationFieldKind::MultiSelect { .. } => {
                        let selected = session
                            .elicitation_choices
                            .get(&field.name)
                            .cloned()
                            .unwrap_or_default();
                        if field.required && selected.is_empty() {
                            self.active_session_mut().elicitation_error =
                                Some(format!("Select at least one option for `{}`.", field.label));
                            return;
                        }
                        values.insert(field.name.clone(), ElicitationValue::StringArray(selected));
                    }
                    ElicitationFieldKind::Text { .. } => {
                        let raw = session
                            .elicitation_texts
                            .get(&field.name)
                            .map(|t| t.text.trim().to_string())
                            .unwrap_or_default();
                        if field.required && raw.is_empty() {
                            self.active_session_mut().elicitation_error =
                                Some(format!("`{}` is required.", field.label));
                            return;
                        }
                        if !raw.is_empty() {
                            values.insert(field.name.clone(), ElicitationValue::String(raw));
                        }
                    }
                    ElicitationFieldKind::Integer { .. } => {
                        let raw = session
                            .elicitation_texts
                            .get(&field.name)
                            .map(|t| t.text.trim().to_string())
                            .unwrap_or_default();
                        if raw.is_empty() {
                            if field.required {
                                self.active_session_mut().elicitation_error =
                                    Some(format!("`{}` is required.", field.label));
                                return;
                            }
                        } else if let Ok(n) = raw.parse::<i64>() {
                            values.insert(field.name.clone(), ElicitationValue::Integer(n));
                        } else {
                            self.active_session_mut().elicitation_error =
                                Some(format!("`{}` must be an integer.", field.label));
                            return;
                        }
                    }
                    ElicitationFieldKind::Number { .. } => {
                        let raw = session
                            .elicitation_texts
                            .get(&field.name)
                            .map(|t| t.text.trim().to_string())
                            .unwrap_or_default();
                        if raw.is_empty() {
                            if field.required {
                                self.active_session_mut().elicitation_error =
                                    Some(format!("`{}` is required.", field.label));
                                return;
                            }
                        } else if let Ok(n) = raw.parse::<f64>() {
                            values.insert(field.name.clone(), ElicitationValue::Number(n));
                        } else {
                            self.active_session_mut().elicitation_error =
                                Some(format!("`{}` must be a number.", field.label));
                            return;
                        }
                    }
                }
            }
        }
        self.respond_elicitation(
            request_id,
            ElicitationDecision::Accept(values.into_iter().collect()),
        );
    }

    pub fn respond_elicitation(&mut self, request_id: u64, decision: ElicitationDecision) {
        let conn = self.active_connection_mut();
        for s in conn
            .open_sessions
            .values_mut()
            .chain(std::iter::once(&mut conn.fallback_session))
        {
            s.thread.resolve_elicitation(request_id);
            s.sync_elicitation_form();
        }
        conn.record_outgoing("elicitation/respond", format!("#{request_id}"));
        conn.send(AgentRequest::RespondElicitation {
            request_id,
            decision,
        });
    }

    // -------------------------------------------------------------------------
    // Incoming ACP event batch handling
    // -------------------------------------------------------------------------

    pub fn handle_agent_events_for(&mut self, conn_id: ConnectionId, events: Vec<AgentEvent>) {
        let is_active_conn = conn_id == self.active_connection_id;
        let notify_enabled = self.settings_store.settings().desktop_notifications;
        let mut notify_messages: Vec<(String, String)> = Vec::new();
        let mut queued_dispatches: Vec<(String, agentpool_core::thread::queue::QueuedMessage)> =
            Vec::new();
        let mut completed_delegations: Vec<(u64, String)> = Vec::new();
        let mut idle_sessions: Vec<String> = Vec::new();

        {
            let Some(conn) = self.connection_mut(conn_id) else {
                return;
            };
            let mut batch_summary = SessionBatchSummary::default();

            for event in events {
                let (dir, kind, sum) = describe_incoming_event(&event);
                conn.debug_log.push(dir, kind, sum);

                match event {
                    AgentEvent::Connecting { command } => {
                        conn.status = ConnectionStatus::Connecting(command);
                        conn.last_error = None;
                    }
                    AgentEvent::AuthRequired {
                        agent_name,
                        agent_version,
                        methods,
                        message,
                    } => {
                        conn.status = ConnectionStatus::AuthRequired {
                            agent_name,
                            agent_version,
                            methods,
                            message,
                            in_progress: None,
                        };
                    }
                    AgentEvent::AuthStatusUpdated(status) => {
                        conn.auth_status = Some(status);
                    }
                    AgentEvent::ProvidersListed(providers) => {
                        conn.providers = providers;
                    }
                    AgentEvent::SessionStatusReported { session_id, status } => {
                        conn.remote_session_statuses.insert(session_id, status);
                    }
                    AgentEvent::Connected {
                        agent_name,
                        agent_version,
                        session_id,
                        capabilities,
                        config_options,
                        available_commands,
                        auth_methods,
                    } => {
                        conn.status = ConnectionStatus::Connected {
                            agent_name,
                            agent_version,
                            auth_methods,
                        };
                        conn.capabilities = capabilities.clone();
                        conn.last_error = None;

                        let session = conn
                            .open_sessions
                            .entry(session_id.clone())
                            .or_insert_with(|| {
                                OpenSessionState::new(
                                    Some(session_id.clone()),
                                    Some(capabilities.clone()),
                                )
                            });
                        session.thread.set_capabilities(capabilities);
                        session.thread.set_session_id(Some(session_id.clone()));
                        if !config_options.is_empty() {
                            session
                                .thread
                                .apply_event(&AgentEvent::ConfigOptionsUpdated(config_options));
                        }
                        if !available_commands.is_empty() {
                            session
                                .thread
                                .apply_event(&AgentEvent::AvailableCommandsUpdated(
                                    available_commands,
                                ));
                        }
                        conn.active_session_id = Some(session_id.clone());

                        conn.send(AgentRequest::ListSessions {
                            filter_cwd: false,
                            cursor: None,
                            show_archived: false,
                        });
                        if conn.capabilities.can_llm_providers {
                            conn.send(AgentRequest::ListProviders);
                        }
                        if let Some(reconnect_sid) = conn.pending_reconnect_session_id.take()
                            && reconnect_sid != session_id
                        {
                            conn.send(AgentRequest::ResumeSession {
                                session_id: reconnect_sid,
                                cwd: conn.cwd.clone(),
                                title: None,
                                cursor: None,
                                setup: SessionSetupOptions::default(),
                            });
                        }
                    }
                    AgentEvent::Disconnected { reason } => {
                        conn.status = ConnectionStatus::Disconnected;
                        if let Some(r) = reason {
                            conn.last_error = Some(r);
                        }
                    }
                    AgentEvent::SessionCreated {
                        session_id,
                        cwd,
                        config_options,
                        available_commands,
                        delegation_id,
                    } => {
                        let caps = conn.capabilities.clone();
                        let s = conn
                            .open_sessions
                            .entry(session_id.clone())
                            .or_insert_with(|| {
                                OpenSessionState::new(Some(session_id.clone()), Some(caps))
                            });
                        s.thread.set_cwd(cwd);
                        if !config_options.is_empty() {
                            s.thread
                                .apply_event(&AgentEvent::ConfigOptionsUpdated(config_options));
                        }
                        if !available_commands.is_empty() {
                            s.thread
                                .apply_event(&AgentEvent::AvailableCommandsUpdated(
                                    available_commands,
                                ));
                        }
                        if delegation_id.is_none() {
                            conn.active_session_id = Some(session_id);
                        } else {
                            conn.delegated_sessions.insert(session_id);
                        }
                    }
                    AgentEvent::SessionResuming { session_id, title } => {
                        let caps = conn.capabilities.clone();
                        let s = conn
                            .open_sessions
                            .entry(session_id.clone())
                            .or_insert_with(|| {
                                OpenSessionState::new(Some(session_id.clone()), Some(caps))
                            });
                        s.thread.apply_event(&AgentEvent::SessionResuming {
                            session_id: session_id.clone(),
                            title,
                        });
                        conn.active_session_id = Some(session_id);
                    }
                    AgentEvent::SessionResumed {
                        session_id,
                        title,
                        config_options,
                        available_commands,
                    } => {
                        let caps = conn.capabilities.clone();
                        let s = conn
                            .open_sessions
                            .entry(session_id.clone())
                            .or_insert_with(|| {
                                OpenSessionState::new(Some(session_id.clone()), Some(caps))
                            });
                        s.thread.apply_event(&AgentEvent::SessionResumed {
                            session_id: session_id.clone(),
                            title,
                            config_options,
                            available_commands,
                        });
                        s.sync_diff_states();
                        s.sync_elicitation_form();
                        conn.active_session_id = Some(session_id);
                    }
                    AgentEvent::SessionClosed { session_id } => {
                        conn.open_sessions.remove(&session_id);
                        if conn.active_session_id.as_deref() == Some(session_id.as_str()) {
                            conn.active_session_id = conn.open_sessions.keys().next().cloned();
                        }
                    }
                    AgentEvent::SessionsListed {
                        sessions,
                        next_cursor,
                        append,
                    } => {
                        conn.session_list.apply_listed(sessions, next_cursor, append);
                    }
                    AgentEvent::SessionDeleted { session_id } => {
                        conn.session_list.remove(&session_id);
                        conn.open_sessions.remove(&session_id);
                    }
                    AgentEvent::SessionArchived {
                        session_id,
                        archived,
                    } => {
                        conn.session_list.set_archived(&session_id, archived);
                    }
                    AgentEvent::SessionInfoUpdated {
                        session_id,
                        title,
                        updated_at,
                    } => {
                        conn.session_list
                            .apply_info_update(&session_id, &title, &updated_at);
                        if let Some(s) = conn.open_sessions.get_mut(&session_id) {
                            let ev = AgentEvent::SessionInfoUpdated {
                                session_id: session_id.clone(),
                                title,
                                updated_at,
                            };
                            s.thread.apply_event(&ev);
                        }
                    }
                    AgentEvent::AgentStderr(line) => {
                        conn.push_stderr_line(&line);
                    }
                    AgentEvent::Error(err) => {
                        conn.last_error = Some(err.clone());
                        conn.active_session_mut()
                            .thread
                            .apply_event(&AgentEvent::Error(err));
                    }
                    AgentEvent::SessionEvent { session_id, event } => {
                        let is_focused = is_active_conn
                            && conn.active_session_id.as_deref() == Some(session_id.as_str());
                        let conn_name = conn.display_name();
                        let caps = conn.capabilities.clone();
                        let session = conn
                            .open_sessions
                            .entry(session_id.clone())
                            .or_insert_with(|| {
                                OpenSessionState::new(Some(session_id.clone()), Some(caps))
                            });
                        let was_running = session.thread.is_running();
                        let change = session.thread.apply_event(&event);
                        batch_summary.record_change(&event, change);
                        let scope = session.view_scope().to_string();
                        if session.viewed_thread().is_running() {
                            let thread_ref =
                                if let Some(sub) = session.viewed_subagent_id.as_deref() {
                                    session.thread.find_thread(sub).unwrap_or(&session.thread)
                                } else {
                                    &session.thread
                                };
                            session
                                .entry_view_state
                                .sync_auto_expand_thought(&scope, thread_ref);
                        }
                        session.sync_diff_states();
                        session.sync_elicitation_form();
                        if !is_focused && batch_summary.had_entry_change {
                            session.has_unread = true;
                        }
                        if matches!(*event, AgentEvent::SessionState(SessionActivity::Idle { .. }))
                            && was_running
                        {
                            if let Some(next_msg) = session.message_queue.on_turn_idle() {
                                queued_dispatches.push((session_id.clone(), next_msg));
                            }
                            if should_notify(
                                notify_enabled,
                                is_focused,
                                true,
                                NotificationEventKind::TurnCompleted,
                            ) {
                                notify_messages.push((
                                    conn_name,
                                    format!(
                                        "Turn completed in {}",
                                        session.thread.title().unwrap_or(&session_id)
                                    ),
                                ));
                            }
                            idle_sessions.push(session_id);
                        }
                    }
                    other => {
                        let session = conn.active_session_mut();
                        let change = session.thread.apply_event(&other);
                        batch_summary.record_change(&other, change);
                        session.sync_diff_states();
                        session.sync_elicitation_form();
                    }
                }
            }
        }

        // Match any running delegations whose turn settled to idle
        for sid in idle_sessions {
            for (&did, del) in &self.pending_delegations {
                if let DelegationPhase::Running {
                    connection_id,
                    session_id: dsid,
                    ..
                } = &del.phase
                    && *connection_id == conn_id
                    && dsid == &sid
                {
                    completed_delegations.push((did, sid.clone()));
                }
            }
        }

        // Dispatch queued follow-ups after releasing mutable borrow on `conn`
        for (sid, msg) in queued_dispatches {
            if let Some(conn) = self.connection_mut(conn_id) {
                if let Some(s) = conn.open_sessions.get_mut(&sid) {
                    s.thread.push_user_message(&msg.content, msg.files.clone());
                }
                conn.send(AgentRequest::Prompt {
                    session_id: Some(sid),
                    content: msg.content,
                    files: msg.files,
                    skills: msg.skills,
                });
            }
        }

        // Complete any delegations whose turn finished
        for (did, sid) in completed_delegations {
            if let Some(del) = self.pending_delegations.remove(&did)
                && let DelegationPhase::Running {
                    connection_id,
                    entries_before,
                    ..
                } = del.phase
                && let Some(conn) = self.connections.iter().find(|c| c.id == connection_id)
                && let Some(sess) = conn.open_sessions.get(&sid)
            {
                let (response_text, tool_calls, error) =
                    extract_turn_outcome(sess.thread.entries(), entries_before);
                let result = if let Some(err) = error {
                    Err(err)
                } else {
                    Ok(DelegationOutcome {
                        connection_id,
                        session_id: sid,
                        agent_name: conn.display_name(),
                        status: "completed".into(),
                        response_text,
                        tool_calls,
                    })
                };
                let _ = del.reply_tx.try_send(result);
            }
        }

        if let Some(rt) = &self.runtime {
            for (title, body) in notify_messages {
                rt.notify_desktop(title, body);
            }
        }

        self.sync_workspace_mcp_snapshot();
    }

    // -------------------------------------------------------------------------
    // Workspace MCP & Inspection helpers
    // -------------------------------------------------------------------------

    pub fn sync_workspace_mcp_runtime(&mut self) {
        let enabled = self.settings_store.settings().workspace_mcp_enabled;
        let allow_del = self.settings_store.settings().workspace_mcp_allow_delegation;
        self.workspace_mcp_server.set_allow_delegation(allow_del);
        if enabled {
            if self.workspace_mcp_http.is_none()
                && let Ok(http) = WorkspaceMcpHttpServer::start(self.workspace_mcp_server.clone())
            {
                self.workspace_mcp_http = Some(http);
            }
            self.session_setup.workspace_mcp = Some(WorkspaceMcpTarget {
                http_url: self.workspace_mcp_http.as_ref().map(|h| h.url().to_string()),
                http_bearer_token: self
                    .workspace_mcp_http
                    .as_ref()
                    .map(|h| h.bearer_token().to_string()),
            });
        } else {
            self.workspace_mcp_http = None;
            self.session_setup.workspace_mcp = None;
        }
    }

    pub fn sync_workspace_mcp_snapshot(&self) {
        let connections = self
            .connections
            .iter()
            .map(|c| WorkspaceConnectionInfo {
                id: c.id,
                label: c.label.clone(),
                agent_name: Some(c.display_name()),
                status: match &c.status {
                    ConnectionStatus::Connected { .. } => "connected",
                    ConnectionStatus::Connecting(_) => "connecting",
                    ConnectionStatus::AuthRequired { .. } => "auth_required",
                    ConnectionStatus::Disconnected => "disconnected",
                }
                .to_string(),
                cwd: c.cwd.display().to_string(),
                active_session_id: c.active_session_id.clone(),
                open_session_ids: c.open_sessions.keys().cloned().collect(),
                is_active: c.id == self.active_connection_id,
            })
            .collect();

        let mut sessions = Vec::new();
        for c in &self.connections {
            let scope = c.agent_scope_key();
            for (sid, s) in &c.open_sessions {
                sessions.push(WorkspaceSessionInfo {
                    connection_id: c.id,
                    session_id: sid.clone(),
                    title: s.thread.title().unwrap_or(sid.as_str()).to_string(),
                    cwd: s
                        .thread
                        .cwd()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| c.cwd.display().to_string()),
                    archived: false,
                    pinned: self
                        .settings_store
                        .settings()
                        .is_session_pinned_for(&scope, sid),
                    is_open: true,
                });
            }
        }

        let default_id = self.agent_profiles.default_agent_id().map(str::to_string);
        let agent_profiles = self
            .agent_profiles
            .profiles()
            .iter()
            .map(|p| WorkspaceAgentProfileInfo {
                id: p.id.clone(),
                name: p.name.clone(),
                is_default: default_id.as_deref() == Some(p.id.as_str()),
                source_kind: match &p.source {
                    AgentSource::Custom { .. } => "custom",
                    AgentSource::Registry { .. } => "registry",
                    AgentSource::Remote { .. } => "remote",
                }
                .to_string(),
                target: p.display_command(),
            })
            .collect();

        self.workspace_mcp_server.update_snapshot(WorkspaceSnapshot {
            active_connection_id: self.active_connection_id,
            connections,
            sessions,
            agent_profiles,
        });
    }

    fn handle_workspace_mcp_action(&mut self, action: WorkspaceMcpAction) {
        match action {
            WorkspaceMcpAction::OpenFile { path, .. } => {
                self.open_file_in_viewer(path);
            }
            WorkspaceMcpAction::OpenSplitSession {
                connection_id,
                session_id,
            } => {
                if let Some(cid) = connection_id {
                    self.switch_connection(cid);
                }
                self.resume_or_switch_session(&session_id);
            }
            WorkspaceMcpAction::NotifyUser { title, message } => {
                self.toast = Some(format!("{title}: {message}"));
                if let Some(rt) = &self.runtime {
                    rt.notify_desktop(title, message);
                }
            }
            WorkspaceMcpAction::ReadSession {
                connection_id,
                session_id,
                max_messages,
                reply_tx,
            } => {
                let found = self.connections.iter().find_map(|conn| {
                    if connection_id.is_some_and(|cid| cid != conn.id) {
                        return None;
                    }
                    conn.open_sessions.get(&session_id).map(|sess| {
                        WorkspaceSessionTranscript {
                            connection_id: conn.id,
                            session_id: session_id.clone(),
                            title: sess
                                .thread
                                .title()
                                .unwrap_or(session_id.as_str())
                                .to_string(),
                            is_running: sess.thread.is_running(),
                            total_entries: sess.thread.entries().len(),
                            messages: extract_transcript_messages(
                                sess.thread.entries(),
                                max_messages,
                            ),
                        }
                    })
                });
                let _ = reply_tx.try_send(found.ok_or_else(|| {
                    format!("Session `{session_id}` is not currently open in the workspace.")
                }));
            }
            WorkspaceMcpAction::AskAgent { reply_tx, .. } => {
                let _ = reply_tx.try_send(Err(
                    "Cross-agent delegation is available once connected to a target agent.".into(),
                ));
            }
            WorkspaceMcpAction::CancelDelegation { delegation_id } => {
                self.pending_delegations.remove(&delegation_id);
            }
            WorkspaceMcpAction::CancelAgentTask {
                connection_id,
                session_id,
                reply_tx,
            } => {
                if let Some(conn) = self.connection_mut(connection_id) {
                    let sid = session_id.or_else(|| conn.active_session_id.clone());
                    conn.send(AgentRequest::Cancel { session_id: sid });
                    let _ = reply_tx.try_send(Ok(format!(
                        "Cancelled active task on connection {connection_id}."
                    )));
                } else {
                    let _ = reply_tx.try_send(Err(format!("Unknown connection {connection_id}.")));
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Inspector, Files, Git, Export & Modals
    // -------------------------------------------------------------------------

    pub fn scan_active_workspace(&mut self) {
        let id = self.active_connection_id;
        let cwd = self.active_connection().active_session_cwd();
        if let Some(rt) = &self.runtime {
            rt.scan_workspace(id, cwd);
        }
    }

    pub fn refresh_git_changes(&mut self) {
        let cwd = self.active_connection().active_session_cwd();
        if let Some(rt) = &self.runtime {
            rt.load_git_changes(cwd);
        }
    }

    pub fn open_file_in_viewer(&mut self, path: PathBuf) {
        let lang = language_for_path(&path);
        self.inspector_tab = InspectorTab::FileViewer;
        self.inspector_pane.set_open(true);
        self.file_viewer = Some(FileViewerState {
            path: path.clone(),
            language: lang,
            content: None,
            truncated: false,
            error: None,
            loading: true,
        });
        if let Some(rt) = &self.runtime {
            rt.load_file_preview(path);
        }
    }

    pub fn export_active_transcript(&mut self, format: ExportFormat) {
        let conn = self.active_connection();
        let thread = conn.active_session().viewed_thread();
        let content = match format {
            ExportFormat::Markdown => export_thread_markdown(thread),
            ExportFormat::Json => match export_thread_json(thread) {
                Ok(json) => json,
                Err(err) => {
                    self.active_connection_mut().last_error = Some(err.to_string());
                    return;
                }
            },
        };
        let filename = suggested_export_filename(thread, format);
        let dest = conn.cwd.join(filename);
        if let Some(rt) = &self.runtime {
            rt.write_export(dest, content);
        } else {
            self.toast = Some(format!("Prepared export ({} bytes)", content.len()));
        }
    }

    pub fn open_settings_modal(&mut self) {
        self.settings_form = SettingsFormState::from_settings(self.settings_store.settings());
        self.active_modal = Some(ActiveModal::Settings);
    }

    pub fn save_settings_form(&mut self) {
        let s = self.settings_store.settings_mut();
        let sp = self.settings_form.default_system_prompt.text.trim().to_string();
        s.default_system_prompt = (!sp.is_empty()).then_some(sp);
        s.speech.endpoint_url = self.settings_form.speech_endpoint.text.trim().to_string();
        s.speech.model = self.settings_form.speech_model.text.trim().to_string();
        let key = self.settings_form.speech_api_key.text.trim().to_string();
        s.speech.api_key = (!key.is_empty()).then_some(key);
        let lang = self.settings_form.speech_language.text.trim().to_string();
        s.speech.language = (!lang.is_empty()).then_some(lang);
        self.persist_settings();
        self.toast = Some("Settings saved".into());
        self.active_modal = None;
    }

    pub fn open_agents_modal(&mut self) {
        self.active_modal = Some(ActiveModal::AgentsManager);
        if self.registry_cache.is_none() && !self.agents_modal.registry_loading {
            self.fetch_acp_registry(false);
        }
    }

    pub fn fetch_acp_registry(&mut self, force_refresh: bool) {
        if let Some(rt) = &self.runtime {
            self.agents_modal.registry_loading = true;
            self.agents_modal.registry_error = None;
            rt.fetch_acp_registry(force_refresh);
        }
    }

    pub fn save_agent_profile_form(&mut self) {
        let name = self.agents_modal.name.text.trim().to_string();
        if name.is_empty() {
            self.agents_modal.form_error = Some("Profile name is required.".into());
            return;
        }
        let source = match self.agents_modal.form_mode {
            AgentFormMode::Local => {
                let cmd = self.agents_modal.command.text.trim().to_string();
                if cmd.is_empty() {
                    self.agents_modal.form_error = Some("Command is required.".into());
                    return;
                }
                let args = parse_args_line(&self.agents_modal.args.text);
                let env = match parse_env_lines(&self.agents_modal.env.text) {
                    Ok(map) => map,
                    Err(err) => {
                        self.agents_modal.form_error = Some(err);
                        return;
                    }
                };
                AgentSource::Custom {
                    command: PathBuf::from(cmd),
                    args,
                    env,
                }
            }
            AgentFormMode::Remote => {
                let url = self.agents_modal.url.text.trim().to_string();
                if url.is_empty() {
                    self.agents_modal.form_error = Some("Remote URL is required.".into());
                    return;
                }
                let bearer = self.agents_modal.bearer_token.text.trim().to_string();
                let headers = match parse_header_lines(&self.agents_modal.headers.text) {
                    Ok(map) => map,
                    Err(err) => {
                        self.agents_modal.form_error = Some(err);
                        return;
                    }
                };
                AgentSource::Remote {
                    url,
                    bearer_token: (!bearer.is_empty()).then_some(bearer),
                    headers,
                }
            }
        };

        let id = self
            .agents_modal
            .editing_id
            .clone()
            .unwrap_or_else(|| self.agent_profiles.unique_id_for_name(&name));
        let was_empty = self.agent_profiles.profiles().is_empty();
        let profile = AgentProfile {
            id: id.clone(),
            name,
            source,
            default_config_options: BTreeMap::new(),
            local_tools: self.agents_modal.local_tools,
            local_tools_trust_agent: self.agents_modal.local_tools_trust_agent,
        };
        self.agent_profiles.upsert(profile);
        if was_empty {
            self.agent_profiles.set_default(Some(id));
        }
        let _ = self.agent_profiles.save();
        self.agents_modal.editing_id = None;
        self.agents_modal.name = TextEdit::new("");
        self.agents_modal.command = TextEdit::new("");
        self.agents_modal.args = TextEdit::new("");
        self.agents_modal.env = TextEdit::new("");
        self.agents_modal.url = TextEdit::new("");
        self.agents_modal.bearer_token = TextEdit::new("");
        self.agents_modal.headers = TextEdit::new("");
        self.agents_modal.form_error = None;
        self.sync_workspace_mcp_snapshot();
    }

    pub fn add_registry_agent_profile(&mut self, agent: &RegistryAgent) {
        let id = self.agent_profiles.unique_id_for_name(&agent.name);
        let profile =
            AgentProfile::registry(id.clone(), &agent.name, &agent.id, BTreeMap::new());
        self.agent_profiles.upsert(profile);
        let _ = self.agent_profiles.save();
        self.selected_profile_id = Some(id);
        self.toast = Some(format!("Added `{}` to saved profiles", agent.name));
        self.sync_workspace_mcp_snapshot();
    }

    pub fn open_setup_modal(&mut self) {
        self.setup_modal.system_prompt =
            TextEdit::new(self.session_setup.system_prompt.clone().unwrap_or_default());
        self.active_modal = Some(ActiveModal::SessionSetup);
    }

    pub fn fetch_mcp_registry(&mut self, append: bool) {
        let Some(rt) = self.runtime.clone() else {
            return;
        };
        self.setup_modal.registry_gen = self.setup_modal.registry_gen.wrapping_add(1);
        let generation = self.setup_modal.registry_gen;
        let query = self.setup_modal.registry_search.text.trim().to_string();
        let cursor = if append {
            self.mcp_registry_next_cursor.clone()
        } else {
            None
        };
        self.setup_modal.registry_loading = true;
        self.setup_modal.registry_error = None;
        rt.fetch_mcp_registry(generation, query, cursor, append);
    }

    pub fn add_mcp_preset_from_form(&mut self) {
        let name = self.setup_modal.mcp_name.text.trim().to_string();
        let target = self.setup_modal.mcp_command_or_url.text.trim().to_string();
        if name.is_empty() || target.is_empty() {
            self.setup_modal.mcp_error = Some("Name and command/URL are required.".into());
            return;
        }
        let config = match self.setup_modal.mcp_mode {
            McpAddMode::Stdio => McpServerConfig::Stdio {
                name,
                command: PathBuf::from(target),
                args: parse_args_line(&self.setup_modal.mcp_args.text),
                env: BTreeMap::new(),
            },
            McpAddMode::Http => McpServerConfig::Http {
                name,
                url: target,
                headers: BTreeMap::new(),
            },
            McpAddMode::Acp => McpServerConfig::Acp {
                name,
                command: PathBuf::from(target),
                args: parse_args_line(&self.setup_modal.mcp_args.text),
                env: BTreeMap::new(),
            },
        };
        self.settings_store
            .settings_mut()
            .mcp_server_presets
            .push(McpServerPreset::enabled(config));
        self.session_setup.mcp_servers = self.settings_store.settings().enabled_mcp_servers();
        self.persist_settings();
        self.setup_modal.mcp_name = TextEdit::new("");
        self.setup_modal.mcp_command_or_url = TextEdit::new("");
        self.setup_modal.mcp_args = TextEdit::new("");
        self.setup_modal.mcp_error = None;
    }

    pub fn toggle_dir_collapsed(&mut self, dir: &Path) {
        let key = normalize_dir_key(dir);
        let set = &mut self.active_connection_mut().collapsed_dirs;
        if !set.remove(&key) {
            set.insert(key);
        }
    }

    pub fn toggle_session_grouping(&mut self) {
        let next = match self.settings_store.settings().session_grouping {
            SessionGrouping::Flat => SessionGrouping::ByDirectory,
            SessionGrouping::ByDirectory => SessionGrouping::Flat,
        };
        self.settings_store.settings_mut().session_grouping = next;
        self.persist_settings();
    }
}
