//! Plain-Rust Rune application state and action/event orchestration over `agentpool-core`.
//!
//! No `Entity<T>`, no `WeakEntity`, no `Subscription` boilerplate: all workspace, connection,
//! session, modal, and inspector state lives directly in [`AppState`], mutated synchronously
//! by Rune handlers and `AppState::poll`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use agentpool_core::thread::outline::{OutlineCache, TurnOutline};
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
            AgentRequest, AgentSource, AuthStatusInfo, ConfigOptionUi, ConfigOptionValueUi,
            ConnectionStatus, ElicitationDecision, ElicitationFieldKind, ElicitationModeUi,
            ElicitationValue, LlmProtocolUi, McpServerConfig, PermissionDecision, ProviderInfoUi,
            QuotaPoolUi, RegistryAgent, RegistryIndex, SessionActivity, SessionCapabilitiesInfo,
            SessionSetupOptions, SessionStatusUi, SlashCommandUi, ToolCallBlock,
            WorkspaceMcpTarget, format_args_line, format_env_lines, format_header_lines,
            parse_args_line, parse_env_lines, parse_header_lines, spawn_terminal_auth,
        },
        workspace_mcp::{
            DelegationOutcome, WorkspaceAgentProfileInfo, WorkspaceConnectionInfo,
            WorkspaceMcpAction, WorkspaceMcpHttpServer, WorkspaceMcpServer, WorkspaceSessionInfo,
            WorkspaceSessionTranscript, WorkspaceSnapshot,
        },
    },
    settings::{AppSettings, AppSettingsStore, SessionGrouping, ThemePreference},
    speech::merge_dictation_text,
    thread::{
        AcpThread, DebugDirection, DebugLog, ExportFormat, GitChangesSnapshot, LocalSkill,
        MessageQueue, PromptHistory, QueueEntryId, RowProjectionCache, SessionListState,
        ThreadEntry, TranscriptSearchMatch, export_thread_json, export_thread_markdown,
        extract_at_file_query, match_workspace_files, normalize_dir_key, search_thread_entries,
        strip_at_file_query, suggested_export_filename,
    },
};
use async_channel::{Receiver, Sender, unbounded};
use mcp_registry::{
    ConfigField, ResolveValues, ResolvedServer, ServerDetail, ServerResponse,
    collect_option_fields, preferred_option, resolve_server,
};
use rune::{Image, ImageCache, Key, KeyEvent, TextEdit, Tx, Waker};
use rune_kit::diff::{DiffMode, DiffState, parse as parse_unified_diff};
use rune_kit::shell::PaneState;
use rune_kit::{FileNode, FileTree, ImageZoom, TreeModel, math};

use crate::speech::MicRecorder;
use crate::worker::{SpeechOutcome, UiInboxEvent, WorkerRuntime};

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

pub const STDERR_TAIL_LINES: usize = 40;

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
    /// Editing a profile added from the ACP Registry: its name and env vars only.
    Registry,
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

pub struct LightboxImage {
    pub image: Image,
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
    pub icon_path: TextEdit,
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
            icon_path: TextEdit::new(""),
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
    /// The registry server being configured before it is added (its required env vars,
    /// headers and arguments).
    pub registry_draft: Option<RegistryConfigDraft>,
    /// Whether each launcher a registry package needs (`npx`, `uvx`, `docker`, …) is on PATH.
    pub runtime_available: HashMap<String, bool>,
}

/// A registry server being configured in the MCP Registry tab.
pub struct RegistryConfigDraft {
    pub server: ServerDetail,
    pub fields: Vec<(ConfigField, TextEdit)>,
    /// Run a stdio server through the ACP connection (`mcp/message`) instead of by the agent.
    pub use_acp_tunnel: bool,
    pub error: Option<String>,
}

/// Launchers registry packages use, probed once when the registry tab opens.
const MCP_RUNTIMES: &[&str] = &["npx", "uvx", "docker", "dnx"];

/// Preset name for a server added from the MCP Registry: the short part of its reverse-DNS
/// name (`io.github.user/weather` → `weather`).
pub fn registry_preset_name(server: &ServerDetail) -> String {
    server
        .name
        .rsplit_once('/')
        .map(|(_, tail)| tail)
        .filter(|s| !s.is_empty())
        .unwrap_or(&server.name)
        .to_string()
}

/// Turn a resolved registry server into a preset config (stdio optionally tunnelled over ACP).
pub fn resolved_server_to_mcp_config(
    name: String,
    resolved: ResolvedServer,
    use_acp_tunnel: bool,
) -> McpServerConfig {
    match resolved {
        ResolvedServer::Stdio { command, args, env } if use_acp_tunnel => McpServerConfig::Acp {
            name,
            command: PathBuf::from(command),
            args,
            env,
        },
        ResolvedServer::Stdio { command, args, env } => McpServerConfig::Stdio {
            name,
            command: PathBuf::from(command),
            args,
            env,
        },
        ResolvedServer::Http { url, headers, .. } => McpServerConfig::Http { name, url, headers },
    }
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
            registry_draft: None,
            runtime_available: HashMap::new(),
        }
    }
}

pub struct ProvidersModalState {
    pub editing_id: Option<String>,
    pub protocol: LlmProtocolUi,
    pub base_url: TextEdit,
    pub headers: TextEdit,
    pub error: Option<String>,
}

impl Default for ProvidersModalState {
    fn default() -> Self {
        Self {
            editing_id: None,
            protocol: LlmProtocolUi::OpenAi,
            base_url: TextEdit::new(""),
            headers: TextEdit::new(""),
            error: None,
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
            speech_api_key: TextEdit::new(if s.speech.api_key_in_keyring {
                agentpool_core::secrets::MASK.to_string()
            } else {
                s.speech.api_key.clone().unwrap_or_default()
            }),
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
    pub completion_index: usize,
    pub prompt_history: PromptHistory,
    pub message_queue: MessageQueue,
    pub entry_view_state: EntryViewState,
    pub viewed_subagent_id: Option<String>,
    /// Whether the plan pill above the composer shows the whole checklist (collapsed by default).
    pub plan_expanded: bool,
    pub stderr_expanded: bool,
    pub has_unread: bool,
    pub search_open: bool,
    pub search_input: TextEdit,
    pub search_matches: Vec<TranscriptSearchMatch>,
    pub search_cursor: usize,
    /// The query `search_matches` were computed for (Enter on it again steps to the next hit).
    pub search_query_applied: Option<String>,
    /// Structured elicitation form field buffers keyed by field name.
    pub elicitation_request_id: Option<u64>,
    pub elicitation_texts: HashMap<String, TextEdit>,
    pub elicitation_bools: HashMap<String, bool>,
    pub elicitation_choices: HashMap<String, Vec<String>>,
    pub elicitation_error: Option<String>,
    /// Native Rune `DiffState`s keyed by `"{tool_call_id}:{block_index}"`.
    pub diff_states: HashMap<String, (String, DiffState)>,
    pub diff_mode: DiffMode,
    /// The transcript viewport is scrolled far above its bottom ("Jump to latest" shows).
    pub transcript_far_from_bottom: bool,
    /// Keys of long user prompts unfolded with "Read more".
    pub expanded_prompts: HashSet<String>,
    /// Tool call whose shell command's hover card is open.
    pub shell_hover: Option<String>,
    /// Entries of the viewed thread whose rows are on screen (from the virtual list).
    pub visible_entries: std::ops::Range<usize>,
    /// Visible entry range last drawn by a committed view, used to skip redundant scroll commits.
    pub committed_visible_entries: std::cell::Cell<(usize, usize)>,
    /// The viewed thread's outline, kept between views (see [`Self::turn_outline`]).
    outline_cache: std::cell::RefCell<(String, OutlineCache)>,
    /// The viewed thread's row projection, kept between views (see [`Self::with_row_projection`]).
    row_cache: std::cell::RefCell<(String, RowProjectionCache)>,
    /// Height of the turn rail as last laid out (0 before its first layout).
    pub rail_height: f32,
    /// Turn under the pointer on the turn rail, whose hover card is open.
    pub rail_hover: Option<usize>,
    /// A drag on the turn rail is under way.
    pub rail_dragging: bool,
    /// Entry the running rail drag last scrolled to (`None` until it moves: a click).
    pub rail_scrub_entry: Option<usize>,
    /// The last Alt+Up / Alt+Down target and the entries on screen when it was made, so key
    /// repeats faster than the frames step on from it.
    pub rail_key_jump: Option<(usize, std::ops::Range<usize>)>,
    /// Turn under the pointer in the turn strip below the composer (its hover card is open).
    pub strip_hover: Option<usize>,
    /// Laid-out width of the turn strip, for placing its overlays.
    pub strip_width: f32,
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
            completion_index: 0,
            prompt_history: PromptHistory::default(),
            message_queue: MessageQueue::default(),
            entry_view_state: EntryViewState::new(),
            viewed_subagent_id: None,
            plan_expanded: false,
            stderr_expanded: false,
            has_unread: false,
            search_open: false,
            search_input: TextEdit::new(""),
            search_matches: Vec::new(),
            search_cursor: 0,
            search_query_applied: None,
            elicitation_request_id: None,
            elicitation_texts: HashMap::new(),
            elicitation_bools: HashMap::new(),
            elicitation_choices: HashMap::new(),
            elicitation_error: None,
            diff_states: HashMap::new(),
            diff_mode: DiffMode::Unified,
            transcript_far_from_bottom: false,
            expanded_prompts: HashSet::new(),
            shell_hover: None,
            visible_entries: 0..0,
            committed_visible_entries: std::cell::Cell::new((0, 0)),
            outline_cache: std::cell::RefCell::new((String::new(), OutlineCache::new())),
            row_cache: std::cell::RefCell::new((String::new(), RowProjectionCache::new())),
            rail_height: 0.0,
            rail_hover: None,
            rail_dragging: false,
            rail_scrub_entry: None,
            rail_key_jump: None,
            strip_hover: None,
            strip_width: 0.0,
        }
    }

    /// One summary per turn of the viewed thread (root or subagent), for session navigators.
    /// Only turns whose entries changed are summarized again.
    pub fn turn_outline(&self) -> Rc<Vec<TurnOutline>> {
        let mut cache = self.outline_cache.borrow_mut();
        let scope = self.transcript_scroll_key();
        if cache.0 != scope {
            *cache = (scope, OutlineCache::new());
        }
        cache.1.update(self.viewed_thread())
    }

    /// Borrow the viewed thread's incrementally updated [`RowProjectionCache`].
    pub fn with_row_projection<R>(&self, f: impl FnOnce(&RowProjectionCache) -> R) -> R {
        let mut cache = self.row_cache.borrow_mut();
        let scope = self.transcript_scroll_key();
        if cache.0 != scope {
            *cache = (scope, RowProjectionCache::new());
        }
        cache.1.update(self.viewed_thread());
        f(&cache.1)
    }

    /// Turns with rows on screen, as a range of turn indices.
    #[cfg(test)]
    pub fn visible_turns(&self) -> std::ops::Range<usize> {
        agentpool_core::thread::outline::turns_in_view(
            &self.turn_outline(),
            self.visible_entries.clone(),
        )
    }

    /// Key of this session's transcript scroll viewport. Scoped by session and viewed subagent
    /// so switching sessions opens a fresh viewport (at the bottom) instead of inheriting the
    /// previous session's scroll offset.
    pub fn transcript_scroll_key(&self) -> String {
        format!(
            "transcript-scroller:{}:{}",
            self.thread.session_id().unwrap_or("new"),
            self.view_scope()
        )
    }

    /// Step the search cursor by `delta` entries (wrapping) and return the new hit's entry index.
    pub fn step_search(&mut self, delta: isize) -> Option<usize> {
        let len = self.search_matches.len();
        if len == 0 {
            return None;
        }
        let next = (self.search_cursor as isize + delta).rem_euclid(len as isize) as usize;
        self.search_cursor = next;
        self.search_matches.get(next).map(|m| m.entry_ix)
    }

    /// Entry index of the current search hit, if any.
    pub fn current_search_entry(&self) -> Option<usize> {
        self.search_matches
            .get(self.search_cursor)
            .map(|m| m.entry_ix)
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

    /// Synchronize native Rune `DiffState`s for any `ToolCallBlock::Diff` blocks in the thread
    /// and in every (nested) subagent thread, so diffs also render while inspecting a subagent.
    pub fn sync_diff_states(&mut self) {
        let mode = self.diff_mode;
        let mut stack = vec![&self.thread];
        while let Some(thread) = stack.pop() {
            stack.extend(thread.subagents().values());
            for entry in thread.entries() {
                let ThreadEntry::ToolCall(tc) = entry else {
                    continue;
                };
                for (bix, block) in tc.blocks.iter().enumerate() {
                    let ToolCallBlock::Diff {
                        patch: Some(patch), ..
                    } = block
                    else {
                        continue;
                    };
                    let key = diff_state_key(&tc.id, bix);
                    let sig = patch_signature(patch);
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
            self.search_query_applied = None;
        } else {
            if self.search_query_applied.as_deref() != Some(q.as_str()) {
                self.search_cursor = 0;
            }
            self.search_query_applied = Some(q.clone());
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
    pub quota: Option<Vec<QuotaPoolUi>>,
    pub remote_session_statuses: HashMap<String, SessionStatusUi>,
    pub providers: Vec<ProviderInfoUi>,
    pub pre_session_options: Vec<ConfigOptionUi>,
    pub pre_session_options_loaded: bool,
    pub model_defaults: BTreeMap<String, serde_json::Value>,
    pub session_list: SessionListState,
    pub open_sessions: HashMap<String, OpenSessionState>,
    pub active_session_id: Option<String>,
    pub fallback_session: OpenSessionState,
    pub workspace_files: Vec<String>,
    pub workspace_file_tree: TreeModel<FileNode<()>>,
    pub workspace_file_tree_rev: u64,
    pub files_search: TextEdit,
    pub local_skills: Vec<LocalSkill>,
    pub workspace_files_cwd: Option<PathBuf>,
    pub collapsed_subagents: HashSet<String>,
    pub collapsed_dirs: HashSet<PathBuf>,
    pub debug_log: DebugLog,
    pub debug_search: TextEdit,
    pub last_error: Option<String>,
    pub stderr_tail: VecDeque<String>,
    pub delegated: bool,
    pub delegated_sessions: HashSet<String>,
}

impl ConnectionState {
    fn reset_for_new_backend(&mut self, label: &str) {
        let show_archived = self.session_list.show_archived();
        let filter_cwd = self.session_list.filter_cwd();
        self.status = ConnectionStatus::Connecting(label.to_string());
        self.capabilities = SessionCapabilitiesInfo::default();
        self.auth_status = None;
        self.quota = None;
        self.remote_session_statuses.clear();
        self.providers.clear();
        self.pre_session_options.clear();
        self.pre_session_options_loaded = false;
        self.model_defaults.clear();
        self.open_sessions.clear();
        self.active_session_id = None;
        self.fallback_session = OpenSessionState::new(None, None);
        self.session_list = SessionListState::default();
        self.session_list.set_show_archived(show_archived);
        self.session_list.set_filter_cwd(filter_cwd);
    }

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
            quota: None,
            remote_session_statuses: HashMap::new(),
            providers: Vec::new(),
            pre_session_options: Vec::new(),
            pre_session_options_loaded: false,
            model_defaults: BTreeMap::new(),
            session_list: SessionListState::default(),
            open_sessions: HashMap::new(),
            active_session_id: None,
            fallback_session: OpenSessionState::new(None, None),
            workspace_files: Vec::new(),
            workspace_file_tree: TreeModel::new().key(format!("files-tree-{id}")),
            workspace_file_tree_rev: 0,
            files_search: TextEdit::new(""),
            local_skills: Vec::new(),
            workspace_files_cwd: None,
            collapsed_subagents: HashSet::new(),
            collapsed_dirs: HashSet::new(),
            debug_log: DebugLog::default(),
            debug_search: TextEdit::new(""),
            last_error: None,
            stderr_tail: VecDeque::new(),
            delegated: false,
            delegated_sessions: HashSet::new(),
        }
    }

    pub fn set_workspace_files(&mut self, files: Vec<String>) {
        let mut tree = FileTree::new()
            .key(format!("files-tree-{}", self.id))
            .build(files.iter().map(|p| (p.as_str(), ())));
        let root_dirs: Vec<String> = tree.children(None).map(str::to_owned).collect();
        if root_dirs.len() <= 10 {
            for dir in root_dirs {
                if tree.is_branch(&dir) {
                    tree.set_expanded(&dir, true);
                }
            }
        }
        self.workspace_files = files;
        self.workspace_file_tree = tree;
        self.apply_files_filter();
    }

    pub fn apply_files_filter(&mut self) {
        let query = self.files_search.text.trim().to_ascii_lowercase();
        if query.is_empty() {
            self.workspace_file_tree.clear_filter();
        } else {
            self.workspace_file_tree
                .filter(|node| !node.dir && node.path.to_ascii_lowercase().contains(&query));
        }
        self.workspace_file_tree_rev = self.workspace_file_tree_rev.wrapping_add(1);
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
    pub agent_picker_query: TextEdit,
    pub connections: Vec<ConnectionState>,
    pub active_connection_id: ConnectionId,
    /// Agent whose sessions appear in the sidebar; independent of the composer target.
    pub sidebar_connection_filter_id: ConnectionId,
    pub next_connection_id: ConnectionId,

    // Layout & chrome state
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

    // Caches & inspector data
    pub registry_cache: Option<RegistryIndex>,
    pub registry_icons: BTreeMap<String, PathBuf>,
    pub agent_picker_icons: BTreeMap<String, Image>,
    pub mcp_registry_cache: Vec<ServerResponse>,
    pub mcp_registry_next_cursor: Option<String>,
    pub file_viewer: Option<FileViewerState>,
    pub git_changes: Option<GitChangesSnapshot>,
    pub image_cache: ImageCache,
    pub math_client: math::Client,
    pub lightbox: Option<LightboxImage>,
    pub image_zoom: ImageZoom,
    pub voice_state: VoiceState,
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
            additional_directories: Vec::new(),
            system_prompt: settings.default_system_prompt.clone(),
            initial_config_options: Vec::new(),
            defer_initial_session: false,
            mcp_servers,
            workspace_mcp: None,
            local_tools: false,
            local_tools_trust_agent: false,
            secret_refs,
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
            sidebar_connection_filter_id: 1,
            next_connection_id: 2,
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
            registry_cache: None,
            registry_icons: BTreeMap::new(),
            agent_picker_icons: BTreeMap::new(),
            mcp_registry_cache: Vec::new(),
            mcp_registry_next_cursor: None,
            file_viewer: None,
            git_changes: None,
            image_cache: ImageCache::new(Arc::new(|| {})),
            math_client: math::Client::default(),
            lightbox: None,
            image_zoom: ImageZoom::new(),
            voice_state: VoiceState::Idle,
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
                        conn.set_workspace_files(files);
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
                            state.agent_picker_icons.clear();
                            state.refresh_agent_picker_icons();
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
                UiInboxEvent::SecretsWritten(results) => state.on_secrets_written(results),
                UiInboxEvent::SpeechFinished(res) => {
                    state.voice_state = VoiceState::Idle;
                    match res {
                        Ok(SpeechOutcome::Transcript(transcript)) => {
                            let session = state.active_session_mut();
                            let merged = merge_dictation_text(&session.composer.text, &transcript);
                            session.composer = TextEdit::new(merged);
                            session.composer.focused = true;
                            state.toast = Some("Voice dictation inserted".into());
                        }
                        Ok(SpeechOutcome::AudioClip(path)) => {
                            state.attach_files(vec![path]);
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

    /// Global keyboard shortcuts when no text control consumes the key.
    pub fn on_key(state: &mut Self, ev: &KeyEvent, tx: &mut Tx) -> bool {
        if crate::ui::session_rail::on_key(state, ev, tx) {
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
        let mut conn = ConnectionState::new(id, label, cwd.clone(), req_tx);
        conn.session_list
            .set_show_archived(self.settings_store.settings().show_archived_sessions);
        conn.session_list
            .set_filter_cwd(self.settings_store.settings().filter_sessions_by_cwd);
        self.connections.push(conn);
        self.active_connection_id = id;
        if let Some(rt) = &self.runtime {
            rt.scan_workspace(id, cwd);
        }
        self.sync_workspace_mcp_snapshot();
        id
    }

    /// Keep one long-running ACP connection per saved agent. Initialization and quota/status
    /// work without creating a session; selecting the agent later reuses this connection.
    pub fn ensure_saved_agent_connections(&mut self) {
        let mut ids: Vec<_> = self
            .agent_profiles
            .profiles()
            .iter()
            .map(|profile| profile.id.clone())
            .collect();
        // Reuse the initial empty connection for the remembered UI selection.
        ids.sort_by_key(|id| (self.selected_profile_id.as_deref() != Some(id.as_str())) as u8);
        for id in ids {
            if self
                .connections
                .iter()
                .any(|conn| conn.active_profile_id.as_deref() == Some(id.as_str()))
            {
                continue;
            }
            let Some(profile) = self.agent_profiles.find(&id).cloned() else {
                continue;
            };
            let Ok(target) = profile.to_launch_target() else {
                continue;
            };
            let mut setup = self.connect_setup_for_profile(Some(&id));
            setup.defer_initial_session = true;

            let reuse_initial = self.connections.len() == 1
                && self.active_connection().active_profile_id.is_none()
                && matches!(
                    self.active_connection().status,
                    ConnectionStatus::Disconnected
                )
                && self.selected_profile_id.as_deref() == Some(id.as_str());
            let conn_id = if reuse_initial {
                self.active_connection_id
            } else {
                let id = self.next_connection_id;
                self.next_connection_id += 1;
                let cwd = self.active_connection().cwd.clone();
                let request_tx = if let Some(rt) = &self.runtime {
                    rt.spawn_connection(id, Some(self.workspace_mcp_server.clone()))
                } else {
                    unbounded().0
                };
                let mut conn =
                    ConnectionState::new(id, profile.name.clone(), cwd.clone(), request_tx);
                conn.session_list
                    .set_show_archived(self.settings_store.settings().show_archived_sessions);
                conn.session_list
                    .set_filter_cwd(self.settings_store.settings().filter_sessions_by_cwd);
                if let Some(rt) = &self.runtime {
                    rt.scan_workspace(id, cwd);
                }
                self.connections.push(conn);
                id
            };
            let Some(conn) = self.connection_mut(conn_id) else {
                continue;
            };
            conn.reset_for_new_backend(&profile.name);
            conn.active_profile_id = Some(profile.id.clone());
            conn.last_connect_target = Some(target.clone());
            conn.label = profile.name.clone();
            let cwd = conn.cwd.clone();
            conn.record_outgoing("connect", profile.name);
            conn.send(AgentRequest::Connect { target, cwd, setup });
        }
    }

    pub fn switch_connection(&mut self, id: ConnectionId) {
        if self.connections.iter().any(|c| c.id == id) {
            self.active_connection_id = id;
            if let Some(profile_id) = self.active_connection().active_profile_id.clone() {
                self.selected_profile_id = Some(profile_id);
            }
            self.active_connection_mut().active_session_mut().has_unread = false;
            self.sync_workspace_mcp_snapshot();
        }
    }

    pub fn open_agent_picker(&mut self) {
        self.agent_picker_query = TextEdit::new("");
        self.active_modal = Some(ActiveModal::AgentPicker);
        self.refresh_agent_picker_icons();
        if self.registry_cache.is_none() && !self.agents_modal.registry_loading {
            self.fetch_acp_registry(false);
        }
        self.query_picker_options();
    }

    fn query_picker_options(&self) {
        let conn = self.active_connection();
        if conn.is_connected() && conn.capabilities.can_session_options {
            conn.send(AgentRequest::QuerySessionOptions {
                cwd: conn.cwd.clone(),
                additional_directories: self.session_setup.additional_directories.clone(),
                session_id: None,
            });
        }
    }

    fn refresh_agent_picker_icons(&mut self) {
        for profile in self.agent_profiles.profiles() {
            if self.agent_picker_icons.contains_key(&profile.id) {
                continue;
            }
            let registry_id = match &profile.source {
                AgentSource::Registry { registry_id, .. } => Some(registry_id.as_str()),
                _ => {
                    let name = profile.name.to_ascii_lowercase();
                    if name.contains("codex") {
                        Some("codex-acp")
                    } else if name.contains("claude") {
                        Some("claude-acp")
                    } else if name.contains("antigravity") {
                        Some("antigravity-acp")
                    } else {
                        None
                    }
                }
            };
            let path = profile
                .icon_path
                .as_ref()
                .or_else(|| registry_id.and_then(|id| self.registry_icons.get(id)));
            if let Some(path) = path
                && std::fs::metadata(path)
                    .is_ok_and(|meta| meta.is_file() && meta.len() <= 2_000_000)
                && let Ok(bytes) = std::fs::read(path)
            {
                self.agent_picker_icons.insert(
                    profile.id.clone(),
                    self.image_cache.load(Arc::<[u8]>::from(bytes)),
                );
            }
        }
    }

    /// Select a saved agent without replacing another live backend.
    pub fn select_picker_profile(&mut self, profile_id: &str) {
        if let Some(id) = self
            .connections
            .iter()
            .find(|c| {
                c.active_profile_id.as_deref() == Some(profile_id)
                    && (c.is_connected() || c.is_connecting() || c.is_auth_required())
            })
            .map(|c| c.id)
        {
            self.switch_connection(id);
            self.query_picker_options();
            return;
        }
        if self.active_connection().is_connected()
            || self.active_connection().is_connecting()
            || self.active_connection().is_auth_required()
        {
            self.add_connection();
        }
        self.connect_profile_by_id(profile_id);
    }

    pub fn choose_picker_model(&mut self, config_id: String, value: String) {
        let current_has_option = self
            .active_connection()
            .active_session()
            .thread
            .config_options()
            .iter()
            .any(|option| option.id == config_id);
        if current_has_option {
            self.set_config_option(config_id.clone(), ConfigOptionValueUi::Id(value.clone()));
        }
        self.active_connection_mut()
            .model_defaults
            .insert(config_id.clone(), serde_json::Value::String(value.clone()));
        if let Some(profile_id) = self.active_connection().active_profile_id.clone()
            && let Some(mut profile) = self.agent_profiles.find(&profile_id).cloned()
        {
            profile
                .default_config_options
                .insert(config_id, serde_json::Value::String(value));
            self.agent_profiles.upsert(profile);
            let _ = self.agent_profiles.save();
        }
        if !current_has_option {
            self.create_new_session();
        }
        self.active_modal = None;
    }

    pub fn close_connection(&mut self, id: ConnectionId) {
        if self.connections.len() <= 1 {
            return;
        }
        if let Some(pos) = self.connections.iter().position(|c| c.id == id) {
            self.connections[pos].send(AgentRequest::Disconnect);
            self.connections.remove(pos);
            if self.active_connection_id == id {
                self.active_connection_id = self.connections[0].id;
            }
            if self.sidebar_connection_filter_id == id {
                self.sidebar_connection_filter_id = self.connections[0].id;
            }
            self.sync_workspace_mcp_snapshot();
        }
    }

    pub fn session_setup_for_profile(&self, profile_id: Option<&str>) -> SessionSetupOptions {
        let mut setup = self.session_setup.clone();
        let profile = profile_id.and_then(|id| self.agent_profiles.find(id));
        setup.local_tools = profile.is_some_and(|p| p.local_tools);
        setup.local_tools_trust_agent = profile.is_some_and(|p| p.local_tools_trust_agent);
        if let Some(profile) = profile {
            setup.initial_config_options = profile
                .default_config_options
                .iter()
                .map(|(id, value)| (id.clone(), value.clone()))
                .collect();
        }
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
        conn.reset_for_new_backend(command);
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
        if let Some(conn_id) = self
            .connections
            .iter()
            .find(|conn| conn.active_profile_id.as_deref() == Some(id))
            .map(|conn| conn.id)
        {
            self.switch_connection(conn_id);
            if self.active_connection().is_connected()
                && self.active_connection().open_sessions.is_empty()
            {
                self.create_new_session();
            } else if matches!(
                self.active_connection().status,
                ConnectionStatus::Disconnected
            ) {
                self.reconnect_active();
            }
            return;
        }
        let Some(profile) = self.agent_profiles.find(id).cloned() else {
            return;
        };
        let mut setup = self.connect_setup_for_profile(Some(&profile.id));
        setup.defer_initial_session = self.active_modal == Some(ActiveModal::AgentPicker);
        match profile.to_launch_target() {
            Ok(target) => {
                let conn = self.active_connection_mut();
                conn.reset_for_new_backend(&profile.name);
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

    /// Stop one saved agent process without changing the selected agent.
    pub fn stop_agent_profile(&mut self, profile_id: &str) {
        let Some(id) = self
            .connections
            .iter()
            .find(|conn| conn.active_profile_id.as_deref() == Some(profile_id) && !conn.delegated)
            .map(|conn| conn.id)
        else {
            return;
        };
        self.stop_connection(id);
    }

    /// Stop a connection's ACP process, retaining its tab and saved profile.
    pub fn stop_connection(&mut self, id: ConnectionId) {
        let Some(conn) = self.connection_mut(id) else {
            return;
        };
        if matches!(conn.status, ConnectionStatus::Disconnected) {
            return;
        }
        conn.pending_reconnect_session_id = conn.active_session_id.clone();
        conn.record_outgoing("disconnect", conn.display_name());
        conn.send(AgentRequest::Disconnect);
    }

    /// Restart a stopped temporary connection without opening a session or changing selection.
    pub fn start_connection(&mut self, id: ConnectionId) {
        let Some(conn) = self.connections.iter().find(|conn| conn.id == id) else {
            return;
        };
        if conn.is_connected() || conn.is_connecting() {
            return;
        }
        let Some(target) = conn.last_connect_target.clone() else {
            return;
        };
        let profile_id = conn.active_profile_id.clone();
        let mut setup = self.connect_setup_for_profile(profile_id.as_deref());
        setup.defer_initial_session = true;
        let Some(conn) = self.connection_mut(id) else {
            return;
        };
        conn.reset_for_new_backend(&target.display_label());
        conn.active_profile_id = profile_id;
        conn.last_connect_target = Some(target.clone());
        conn.pending_reconnect_session_id = None;
        conn.last_error = None;
        let cwd = conn.cwd.clone();
        conn.record_outgoing("connect", target.display_label());
        conn.send(AgentRequest::Connect { target, cwd, setup });
    }

    /// Start a saved agent's ACP connection for quota/status, without opening a session.
    pub fn start_agent_profile(&mut self, profile_id: &str) {
        let Some(profile) = self.agent_profiles.find(profile_id).cloned() else {
            return;
        };
        let Some(conn_id) = self
            .connections
            .iter()
            .find(|conn| conn.active_profile_id.as_deref() == Some(profile_id) && !conn.delegated)
            .map(|conn| conn.id)
        else {
            self.ensure_saved_agent_connections();
            return;
        };
        if self
            .connections
            .iter()
            .any(|conn| conn.id == conn_id && (conn.is_connected() || conn.is_connecting()))
        {
            return;
        }
        let Ok(target) = profile.to_launch_target() else {
            return;
        };
        let mut setup = self.connect_setup_for_profile(Some(profile_id));
        setup.defer_initial_session = true;
        let Some(conn) = self.connection_mut(conn_id) else {
            return;
        };
        conn.reset_for_new_backend(&profile.name);
        conn.active_profile_id = Some(profile.id);
        conn.last_connect_target = Some(target.clone());
        conn.pending_reconnect_session_id = None;
        conn.last_error = None;
        let cwd = conn.cwd.clone();
        conn.record_outgoing("connect", profile.name);
        conn.send(AgentRequest::Connect { target, cwd, setup });
    }

    pub fn reconnect_active(&mut self) {
        let Some(target) = self.active_connection().last_connect_target.clone() else {
            return;
        };
        let setup =
            self.connect_setup_for_profile(self.active_connection().active_profile_id.as_deref());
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
        let mut setup =
            self.session_setup_for_profile(self.active_connection().active_profile_id.as_deref());
        for (id, value) in &self.active_connection().model_defaults {
            if let Some((_, current)) = setup
                .initial_config_options
                .iter_mut()
                .find(|(key, _)| key == id)
            {
                *current = value.clone();
            } else {
                setup
                    .initial_config_options
                    .push((id.clone(), value.clone()));
            }
        }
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
        let summary = self
            .active_connection()
            .session_list
            .find(session_id)
            .cloned();
        let cwd = summary
            .as_ref()
            .map(|s| s.cwd.clone())
            .unwrap_or_else(|| self.active_connection().cwd.clone());
        let title = summary.and_then(|s| s.title);
        let mut setup =
            self.session_setup_for_profile(self.active_connection().active_profile_id.as_deref());
        // A saved default is for new sessions; resuming keeps the session's own model.
        setup.initial_config_options.clear();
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
        if !self.can_fork_active_session() {
            return;
        }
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

    pub fn can_fork_active_session(&self) -> bool {
        let conn = self.active_connection();
        conn.is_connected()
            && conn.capabilities.can_fork_session
            && conn.active_session_id.is_some()
            && !conn.active_session().thread.is_running()
            && !conn.active_session().thread.is_replaying()
            && conn
                .active_session()
                .thread
                .entries()
                .iter()
                .any(|entry| matches!(entry, ThreadEntry::User(_)))
    }

    pub fn is_session_pinned(&self, session_id: &str) -> bool {
        let scope = self
            .connections
            .iter()
            .find(|c| c.id == self.sidebar_connection_filter_id)
            .unwrap_or_else(|| self.active_connection())
            .agent_scope_key();
        self.settings_store
            .settings()
            .is_session_pinned_for(&scope, session_id)
    }

    pub fn toggle_pin_session(&mut self, session_id: &str) {
        let scope = self
            .connections
            .iter()
            .find(|c| c.id == self.sidebar_connection_filter_id)
            .unwrap_or_else(|| self.active_connection())
            .agent_scope_key();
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

    pub fn begin_rename_session(&mut self, session_id: &str, current_title: &str) {
        self.renaming_session_id = Some(session_id.to_string());
        let mut edit = TextEdit::new(current_title);
        edit.focused = true;
        self.rename_input = edit;
    }

    pub fn commit_rename_session(&mut self) {
        let Some(sid) = self.renaming_session_id.take() else {
            return;
        };
        let title = self.rename_input.text.trim().to_string();
        if title.is_empty() {
            return;
        }
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/set_title", format!("{sid} -> {title}"));
        conn.send(AgentRequest::SetSessionTitle {
            session_id: sid,
            title,
        });
    }

    pub fn archive_session(&mut self, session_id: &str, archive: bool) {
        let conn = self.active_connection_mut();
        if archive {
            conn.record_outgoing("session/archive", session_id);
            conn.send(AgentRequest::ArchiveSession {
                session_id: session_id.to_string(),
            });
        } else {
            conn.record_outgoing("session/unarchive", session_id);
            conn.send(AgentRequest::UnarchiveSession {
                session_id: session_id.to_string(),
            });
        }
    }

    pub fn delete_session(&mut self, session_id: &str) {
        let conn = self.active_connection_mut();
        conn.record_outgoing("session/delete", session_id);
        conn.send(AgentRequest::DeleteSession {
            session_id: session_id.to_string(),
        });
    }

    pub fn toggle_show_archived(&mut self) {
        let next = !self.settings_store.settings().show_archived_sessions;
        self.settings_store.settings_mut().show_archived_sessions = next;
        self.persist_settings();
        for conn in &mut self.connections {
            conn.session_list.set_show_archived(next);
            if conn.is_connected() {
                conn.send(AgentRequest::ListSessions {
                    filter_cwd: conn.session_list.filter_cwd(),
                    cursor: None,
                    show_archived: next,
                });
            }
        }
    }

    pub fn toggle_filter_cwd(&mut self) {
        let next = !self.settings_store.settings().filter_sessions_by_cwd;
        self.settings_store.settings_mut().filter_sessions_by_cwd = next;
        self.persist_settings();
        for conn in &mut self.connections {
            conn.session_list.set_filter_cwd(next);
            if conn.is_connected() {
                conn.send(AgentRequest::ListSessions {
                    filter_cwd: next,
                    cursor: None,
                    show_archived: conn.session_list.show_archived(),
                });
            }
        }
        self.toast = Some(if next {
            "Showing sessions in current folder only".into()
        } else {
            "Showing sessions across all folders".into()
        });
    }

    pub fn attach_files(&mut self, paths: Vec<PathBuf>) {
        let session = self.active_session_mut();
        let mut added = 0usize;
        for p in paths {
            if !session.attached_files.contains(&p) {
                session.attached_files.push(p);
                added += 1;
            }
        }
        if added > 0 {
            self.toast = Some(if added == 1 {
                "Attached 1 file".into()
            } else {
                format!("Attached {added} files")
            });
        }
    }

    pub fn toggle_voice_recording(&mut self) {
        let prev = std::mem::replace(&mut self.voice_state, VoiceState::Idle);
        match prev {
            VoiceState::Idle => match MicRecorder::start() {
                Ok(rec) => {
                    self.voice_state = VoiceState::Recording(rec);
                    self.toast = Some("Recording audio… click Stop to transcribe".into());
                }
                Err(err) => {
                    self.voice_state = VoiceState::Idle;
                    self.toast = Some(err);
                }
            },
            VoiceState::Recording(rec) => {
                let settings = self.settings_store.settings().speech.clone();
                let attach_as_audio = self.active_connection().capabilities.prompt.audio
                    && settings.endpoint_url.trim().is_empty();
                if let Some(rt) = &self.runtime {
                    self.voice_state = VoiceState::Transcribing;
                    self.toast = Some(if attach_as_audio {
                        "Saving audio clip…".into()
                    } else {
                        "Transcribing voice input…".into()
                    });
                    rt.finish_voice_recording(rec, settings, attach_as_audio);
                } else {
                    let _ = rec.stop();
                    self.voice_state = VoiceState::Idle;
                }
            }
            VoiceState::Transcribing => {
                self.voice_state = VoiceState::Transcribing;
            }
        }
    }

    /// Handle keyboard navigation inside the composer (`Up`/`Down`/`Tab`/`Enter`/`Escape`
    /// for `/slash` & `@file` popups and `Up`/`Down` for submitted `PromptHistory`).
    pub fn handle_composer_key(&mut self, ev: &KeyEvent) -> bool {
        let slash_matches = self.active_slash_matches();
        if !slash_matches.is_empty() {
            let count = slash_matches.len();
            match ev.key {
                Key::Down => {
                    let sess = self.active_session_mut();
                    sess.completion_index = (sess.completion_index + 1) % count;
                    return true;
                }
                Key::Up => {
                    let sess = self.active_session_mut();
                    sess.completion_index =
                        sess.completion_index.checked_sub(1).unwrap_or(count - 1);
                    return true;
                }
                Key::Tab | Key::Enter => {
                    let ix = self.active_session().completion_index.min(count - 1);
                    let chosen = slash_matches[ix].clone();
                    self.select_slash_command(&chosen);
                    self.active_session_mut().completion_index = 0;
                    return true;
                }
                Key::Escape => {
                    self.active_session_mut().slash_dismissed = true;
                    return true;
                }
                _ => {}
            }
        }

        if let Some((at_pos, files)) = self.active_at_file_matches()
            && !files.is_empty()
        {
            let count = files.len();
            match ev.key {
                Key::Down => {
                    let sess = self.active_session_mut();
                    sess.completion_index = (sess.completion_index + 1) % count;
                    return true;
                }
                Key::Up => {
                    let sess = self.active_session_mut();
                    sess.completion_index =
                        sess.completion_index.checked_sub(1).unwrap_or(count - 1);
                    return true;
                }
                Key::Tab | Key::Enter => {
                    let ix = self.active_session().completion_index.min(count - 1);
                    let chosen = files[ix].clone();
                    self.select_at_file(at_pos, chosen);
                    self.active_session_mut().completion_index = 0;
                    return true;
                }
                Key::Escape => {
                    self.active_session_mut().at_dismissed = true;
                    return true;
                }
                _ => {}
            }
        }

        match ev.key {
            Key::Up => {
                let sess = self.active_session_mut();
                if let Some(prev) = sess.prompt_history.prev(&sess.composer.text) {
                    sess.composer = TextEdit::new(prev);
                    sess.composer.focused = true;
                    return true;
                }
                false
            }
            Key::Down => {
                let sess = self.active_session_mut();
                if let Some(next) = sess.prompt_history.next() {
                    sess.composer = TextEdit::new(next);
                    sess.composer.focused = true;
                    return true;
                }
                false
            }
            _ => false,
        }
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
        match_slash_commands(
            &session.composer.text,
            session.thread.available_commands(),
            8,
        )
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

        let conn_connected = self.active_connection().is_connected()
            && self.active_connection().active_session_id.is_some();
        if !conn_connected {
            return;
        }

        let (text, files, skills, is_running) = {
            let session = self.active_session_mut();
            let text = session.composer.text.trim().to_string();
            if text.is_empty()
                && session.attached_files.is_empty()
                && session.selected_skills.is_empty()
            {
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
        if !self.active_connection().is_connected()
            || self.active_connection().active_session_id.is_none()
        {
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
        conn.record_outgoing(
            "session/set_config_option",
            format!("{config_id}={value:?}"),
        );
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
        fn event_touches_diffs(ev: &AgentEvent) -> bool {
            match ev {
                AgentEvent::ToolCallUpdate { .. } | AgentEvent::ToolCallContentChunk { .. } => true,
                AgentEvent::SubagentEvent { event, .. }
                | AgentEvent::SessionEvent { event, .. } => event_touches_diffs(event),
                _ => false,
            }
        }

        fn event_touches_elicitations(ev: &AgentEvent) -> bool {
            match ev {
                AgentEvent::ElicitationRequested(_)
                | AgentEvent::ElicitationCancelled { .. }
                | AgentEvent::ElicitationCompleted { .. } => true,
                AgentEvent::SubagentEvent { event, .. }
                | AgentEvent::SessionEvent { event, .. } => event_touches_elicitations(event),
                _ => false,
            }
        }
        let is_active_conn = conn_id == self.active_connection_id;
        let setup_dirs = self.session_setup.additional_directories.clone();
        let notify_enabled = self.settings_store.settings().desktop_notifications;
        let mut notify_messages: Vec<(String, String)> = Vec::new();
        let mut queued_dispatches: Vec<(String, agentpool_core::thread::queue::QueuedMessage)> =
            Vec::new();
        let mut completed_delegations: Vec<(u64, String)> = Vec::new();
        let mut idle_sessions: Vec<String> = Vec::new();
        let mut connected_session_ids: Vec<String> = Vec::new();
        let mut created_delegated_sessions: Vec<(u64, String)> = Vec::new();
        let mut failed_delegated_sessions: Vec<(u64, String)> = Vec::new();
        let mut delegation_conn_failure: Option<String> = None;

        {
            let Some(conn) = self.connection_mut(conn_id) else {
                return;
            };
            let mut batch_summary = SessionBatchSummary::default();
            let mut diff_dirty_sessions: Vec<Option<String>> = Vec::new();
            let mut elicit_dirty_sessions: Vec<Option<String>> = Vec::new();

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
                        delegation_conn_failure = Some(format!(
                            "Target agent `{agent_name}` requires interactive authentication."
                        ));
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
                    AgentEvent::QuotaUpdated(pools) => {
                        conn.quota = Some(pools);
                    }
                    AgentEvent::ProvidersListed(providers) => {
                        conn.providers = providers;
                    }
                    AgentEvent::Initialized {
                        agent_name,
                        agent_version,
                        auth_methods,
                        capabilities,
                    } => {
                        conn.status = ConnectionStatus::Connected {
                            agent_name,
                            agent_version,
                            auth_methods,
                        };
                        conn.capabilities = capabilities;
                        conn.last_error = None;
                        conn.send(AgentRequest::QuerySessionOptions {
                            cwd: conn.cwd.clone(),
                            additional_directories: setup_dirs.clone(),
                            session_id: None,
                        });
                    }
                    AgentEvent::SessionOptionsLoaded {
                        session_id: None,
                        config_options,
                        ..
                    } => {
                        conn.pre_session_options = config_options;
                        conn.pre_session_options_loaded = true;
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

                        let session =
                            conn.open_sessions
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
                        connected_session_ids.push(session_id.clone());

                        conn.send(AgentRequest::ListSessions {
                            filter_cwd: conn.session_list.filter_cwd(),
                            cursor: None,
                            show_archived: conn.session_list.show_archived(),
                        });
                        if conn.capabilities.can_session_options {
                            conn.send(AgentRequest::QuerySessionOptions {
                                cwd: conn.cwd.clone(),
                                additional_directories: setup_dirs.clone(),
                                session_id: None,
                            });
                        }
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
                        let fail_msg = reason
                            .clone()
                            .unwrap_or_else(|| "Target agent disconnected.".into());
                        delegation_conn_failure = Some(fail_msg);
                        conn.status = ConnectionStatus::Disconnected;
                        conn.quota = None;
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
                            s.thread.apply_event(&AgentEvent::AvailableCommandsUpdated(
                                available_commands,
                            ));
                        }
                        if let Some(did) = delegation_id {
                            conn.delegated_sessions.insert(session_id.clone());
                            created_delegated_sessions.push((did, session_id));
                        } else {
                            conn.active_session_id = Some(session_id);
                        }
                    }
                    AgentEvent::DelegatedSessionFailed {
                        delegation_id,
                        error,
                    } => {
                        failed_delegated_sessions.push((delegation_id, error));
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
                        conn.session_list
                            .apply_listed(sessions, next_cursor, append);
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
                        let session =
                            conn.open_sessions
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
                        let touches_diffs = event_touches_diffs(&event);
                        let touches_elicit = event_touches_elicitations(&event);
                        if touches_diffs
                            && !diff_dirty_sessions
                                .iter()
                                .any(|s| s.as_deref() == Some(session_id.as_str()))
                        {
                            diff_dirty_sessions.push(Some(session_id.clone()));
                        }
                        if touches_elicit
                            && !elicit_dirty_sessions
                                .iter()
                                .any(|s| s.as_deref() == Some(session_id.as_str()))
                        {
                            elicit_dirty_sessions.push(Some(session_id.clone()));
                        }
                        if !is_focused && batch_summary.had_entry_change {
                            session.has_unread = true;
                        }
                        if matches!(
                            *event,
                            AgentEvent::SessionState(SessionActivity::Idle { .. })
                        ) && was_running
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
                        let touches_diffs = event_touches_diffs(&other);
                        let touches_elicit = event_touches_elicitations(&other);
                        let session = conn.active_session_mut();
                        let change = session.thread.apply_event(&other);
                        batch_summary.record_change(&other, change);
                        if touches_diffs && !diff_dirty_sessions.contains(&None) {
                            diff_dirty_sessions.push(None);
                        }
                        if touches_elicit && !elicit_dirty_sessions.contains(&None) {
                            elicit_dirty_sessions.push(None);
                        }
                    }
                }
            }

            for target in diff_dirty_sessions {
                match target {
                    Some(sid) => {
                        if let Some(s) = conn.open_sessions.get_mut(&sid) {
                            s.sync_diff_states();
                        }
                    }
                    None => conn.active_session_mut().sync_diff_states(),
                }
            }
            for target in elicit_dirty_sessions {
                match target {
                    Some(sid) => {
                        if let Some(s) = conn.open_sessions.get_mut(&sid) {
                            s.sync_elicitation_form();
                        }
                    }
                    None => conn.active_session_mut().sync_elicitation_form(),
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

        // Advance any cross-agent delegations waiting on connect / new session / disconnect
        for sid in connected_session_ids {
            self.on_delegation_connected(conn_id, &sid);
        }
        for (did, sid) in created_delegated_sessions {
            self.on_delegation_session_ready(did, conn_id, &sid);
        }
        for (did, err) in failed_delegated_sessions {
            self.on_delegation_session_failed(did, &err);
        }
        if let Some(reason) = delegation_conn_failure {
            self.on_delegation_connection_failed(conn_id, &reason);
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
                let (response_text, tool_calls, last_error) =
                    extract_turn_outcome(sess.thread.entries(), entries_before);
                let status = if last_error.is_some() && response_text.is_empty() {
                    "error"
                } else {
                    "completed"
                };
                let final_text = if response_text.is_empty() {
                    last_error.unwrap_or_default()
                } else {
                    response_text
                };
                let _ = del.reply_tx.try_send(Ok(DelegationOutcome {
                    connection_id,
                    session_id: sid,
                    agent_name: conn.display_name(),
                    status: status.to_string(),
                    response_text: final_text,
                    tool_calls,
                }));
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
        let allow_del = self
            .settings_store
            .settings()
            .workspace_mcp_allow_delegation;
        self.workspace_mcp_server.set_allow_delegation(allow_del);
        if enabled {
            if self.workspace_mcp_http.is_none()
                && let Ok(http) = WorkspaceMcpHttpServer::start(self.workspace_mcp_server.clone())
            {
                self.workspace_mcp_http = Some(http);
            }
            self.session_setup.workspace_mcp = Some(WorkspaceMcpTarget {
                http_url: self
                    .workspace_mcp_http
                    .as_ref()
                    .map(|h| h.url().to_string()),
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

        self.workspace_mcp_server
            .update_snapshot(WorkspaceSnapshot {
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
                    conn.open_sessions
                        .get(&session_id)
                        .map(|sess| WorkspaceSessionTranscript {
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
                        })
                });
                let _ = reply_tx.try_send(found.ok_or_else(|| {
                    format!("Session `{session_id}` is not currently open in the workspace.")
                }));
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
                );
            }
            WorkspaceMcpAction::CancelDelegation { delegation_id } => {
                self.handle_mcp_cancel_delegation(delegation_id);
            }
            WorkspaceMcpAction::CancelAgentTask {
                connection_id,
                session_id,
                reply_tx,
            } => {
                let Some(conn) = self.connection_mut(connection_id) else {
                    let _ = reply_tx.try_send(Err(format!("Unknown connection {connection_id}.")));
                    return;
                };
                let target_sid = session_id.or_else(|| conn.active_session_id.clone());
                let agent_name = conn.display_name();
                conn.record_outgoing(
                    "session/cancel",
                    format!("workspace-mcp cancel_agent_task ({target_sid:?})"),
                );
                conn.send(AgentRequest::Cancel {
                    session_id: target_sid.clone(),
                });

                let matching_ids: Vec<u64> = self
                    .pending_delegations
                    .iter()
                    .filter_map(|(&id, p)| match &p.phase {
                        DelegationPhase::Running {
                            connection_id: cid,
                            session_id: sid,
                            ..
                        } if *cid == connection_id
                            && target_sid.as_deref().is_none_or(|t| t == sid) =>
                        {
                            Some(id)
                        }
                        _ => None,
                    })
                    .collect();
                for id in matching_ids {
                    if let Some(pending) = self.pending_delegations.remove(&id)
                        && let DelegationPhase::Running { session_id, .. } = pending.phase
                    {
                        let _ = pending.reply_tx.try_send(Ok(DelegationOutcome {
                            connection_id,
                            session_id,
                            agent_name: agent_name.clone(),
                            status: "cancelled".into(),
                            response_text: String::new(),
                            tool_calls: Vec::new(),
                        }));
                    }
                }
                let _ = reply_tx.try_send(Ok(format!(
                    "Cancelled active task on connection {connection_id} ({agent_name})."
                )));
            }
        }
    }

    fn delegated_session_setup(&self) -> SessionSetupOptions {
        let mut setup = self.session_setup.clone();
        setup.workspace_mcp = None;
        setup
    }

    fn dispatch_prompt_on(
        &mut self,
        conn_id: ConnectionId,
        session_id: Option<String>,
        content: String,
        files: Vec<PathBuf>,
        skills: Vec<String>,
    ) {
        let Some(conn) = self.connection_mut(conn_id) else {
            return;
        };
        let target_sid = session_id.or_else(|| conn.active_session_id.clone());
        if let Some(sid) = target_sid.as_deref()
            && let Some(sess) = conn.open_sessions.get_mut(sid)
        {
            sess.thread.push_user_message(&content, files.clone());
        } else {
            conn.active_session_mut()
                .thread
                .push_user_message(&content, files.clone());
        }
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

    #[allow(clippy::too_many_arguments)]
    pub fn handle_mcp_ask_agent(
        &mut self,
        delegation_id: u64,
        target: String,
        prompt: String,
        cwd: Option<PathBuf>,
        requested_session_id: Option<String>,
        open_in_split: bool,
        reply_tx: Sender<Result<DelegationOutcome, String>>,
    ) {
        if !self
            .settings_store
            .settings()
            .workspace_mcp_allow_delegation
        {
            let _ = reply_tx.try_send(Err(
                "Cross-agent delegation is disabled in workspace settings.".into(),
            ));
            return;
        }

        let target_trimmed = target.trim();
        let existing_conn_id = if let Ok(id) = target_trimmed.parse::<ConnectionId>() {
            self.connections.iter().find(|c| c.id == id).map(|c| c.id)
        } else {
            self.connections
                .iter()
                .find(|c| {
                    (c.is_connected() || (c.delegated && c.is_connecting()))
                        && (c.active_profile_id.as_deref() == Some(target_trimmed)
                            || c.display_name().eq_ignore_ascii_case(target_trimmed)
                            || c.label.eq_ignore_ascii_case(target_trimmed))
                })
                .map(|c| c.id)
        };

        if let Some(conn_id) = existing_conn_id {
            let Some(conn) = self.connections.iter().find(|c| c.id == conn_id) else {
                let _ = reply_tx.try_send(Err(format!("Connection `{conn_id}` not found.")));
                return;
            };
            if conn.delegated && conn.is_connecting() && requested_session_id.is_none() {
                self.pending_delegations.insert(
                    delegation_id,
                    PendingDelegation {
                        phase: DelegationPhase::WaitingForConnect {
                            connection_id: conn_id,
                            prompt,
                            open_in_split,
                        },
                        reply_tx,
                    },
                );
                return;
            }
            if !conn.is_connected() {
                let _ = reply_tx.try_send(Err(format!(
                    "Target connection `{}` (id {conn_id}) is not connected.",
                    conn.display_name()
                )));
                return;
            }

            if let Some(sid) = requested_session_id {
                let Some(session) = conn.open_sessions.get(&sid) else {
                    let _ = reply_tx.try_send(Err(format!(
                        "Session `{sid}` is not open on connection {conn_id}."
                    )));
                    return;
                };
                if !conn.delegated && !conn.delegated_sessions.contains(&sid) {
                    let _ = reply_tx.try_send(Err(format!(
                        "Session `{sid}` on connection {conn_id} was not opened by `ask_agent`; \
                         omit `session_id` to start a fresh delegated session."
                    )));
                    return;
                }
                if session.thread.is_running() {
                    let _ = reply_tx.try_send(Err(format!(
                        "Session `{sid}` on connection {conn_id} is currently busy."
                    )));
                    return;
                }
                self.start_delegated_prompt_on(delegation_id, conn_id, sid, prompt, reply_tx);
                return;
            }

            let delegated_setup = self.delegated_session_setup();
            let target_cwd = cwd.unwrap_or_else(|| conn.cwd.clone());
            if let Some(conn_mut) = self.connection_mut(conn_id) {
                conn_mut.debug_log.push(
                    DebugDirection::Incoming,
                    "workspace-mcp",
                    format!("ask_agent -> conn {conn_id} ({} chars)", prompt.len()),
                );
                conn_mut.send(AgentRequest::NewSession {
                    cwd: Some(target_cwd),
                    setup: delegated_setup,
                    delegation_id: Some(delegation_id),
                });
            }
            self.pending_delegations.insert(
                delegation_id,
                PendingDelegation {
                    phase: DelegationPhase::WaitingForNewSession {
                        connection_id: conn_id,
                        prompt,
                        open_in_split,
                    },
                    reply_tx,
                },
            );
            return;
        }

        let matched_profile = self
            .agent_profiles
            .profiles()
            .iter()
            .find(|p| p.id == target_trimmed || p.name.eq_ignore_ascii_case(target_trimmed))
            .cloned();

        let Some(profile) = matched_profile else {
            let _ = reply_tx.try_send(Err(format!(
                "No open connection or saved agent profile matched `{target_trimmed}`. Call list_connections or list_agent_profiles first."
            )));
            return;
        };

        let launch_target = match profile.to_launch_target() {
            Ok(t) => t,
            Err(err) => {
                let _ = reply_tx.try_send(Err(format!(
                    "Failed to build launch target for profile `{}`: {err}",
                    profile.name
                )));
                return;
            }
        };

        let target_cwd = cwd.unwrap_or_else(|| self.active_connection().cwd.clone());
        let mut delegated_setup = self.delegated_session_setup();
        delegated_setup.local_tools = profile.local_tools;
        delegated_setup.local_tools_trust_agent = profile.local_tools_trust_agent;
        delegated_setup.secret_refs.extend(profile.secret_refs());

        let conn_id = self.next_connection_id;
        self.next_connection_id += 1;

        // Depth = 1 recursion guard: spawn worker with workspace_mcp = None
        let request_tx = if let Some(rt) = &self.runtime {
            rt.spawn_connection(conn_id, None)
        } else {
            let (tx, _rx) = unbounded();
            tx
        };

        let mut connection = ConnectionState::new(
            conn_id,
            profile.name.clone(),
            target_cwd.clone(),
            request_tx,
        );
        connection
            .session_list
            .set_show_archived(self.settings_store.settings().show_archived_sessions);
        connection
            .session_list
            .set_filter_cwd(self.settings_store.settings().filter_sessions_by_cwd);
        connection.active_profile_id = Some(profile.id.clone());
        connection.delegated = true;
        connection.last_connect_target = Some(launch_target.clone());
        connection.debug_log.push(
            DebugDirection::Incoming,
            "workspace-mcp",
            format!("ask_agent -> spawning profile `{}`", profile.name),
        );
        connection.send(AgentRequest::Connect {
            target: launch_target,
            cwd: target_cwd,
            setup: delegated_setup,
        });
        self.connections.push(connection);
        self.pending_delegations.insert(
            delegation_id,
            PendingDelegation {
                phase: DelegationPhase::WaitingForConnect {
                    connection_id: conn_id,
                    prompt,
                    open_in_split,
                },
                reply_tx,
            },
        );
        self.sync_workspace_mcp_snapshot();
    }

    fn start_delegated_prompt_on(
        &mut self,
        delegation_id: u64,
        connection_id: ConnectionId,
        session_id: String,
        prompt: String,
        reply_tx: Sender<Result<DelegationOutcome, String>>,
    ) {
        let entries_before = self
            .connections
            .iter()
            .find(|c| c.id == connection_id)
            .and_then(|c| c.open_sessions.get(&session_id))
            .map(|s| s.thread.entries().len())
            .unwrap_or(0);

        self.pending_delegations.insert(
            delegation_id,
            PendingDelegation {
                phase: DelegationPhase::Running {
                    connection_id,
                    session_id: session_id.clone(),
                    entries_before,
                },
                reply_tx,
            },
        );
        self.dispatch_prompt_on(
            connection_id,
            Some(session_id),
            prompt,
            Vec::new(),
            Vec::new(),
        );
    }

    fn on_delegation_connected(&mut self, connection_id: ConnectionId, session_id: &str) {
        let mut waiting: Vec<u64> = self
            .pending_delegations
            .iter()
            .filter_map(|(&id, p)| {
                matches!(
                    p.phase,
                    DelegationPhase::WaitingForConnect {
                        connection_id: cid, ..
                    } if cid == connection_id
                )
                .then_some(id)
            })
            .collect();
        waiting.sort_unstable();

        for (ix, delegation_id) in waiting.into_iter().enumerate() {
            let Some(pending) = self.pending_delegations.remove(&delegation_id) else {
                continue;
            };
            let DelegationPhase::WaitingForConnect {
                prompt,
                open_in_split,
                ..
            } = pending.phase
            else {
                continue;
            };
            if ix == 0 {
                self.start_delegated_prompt_on(
                    delegation_id,
                    connection_id,
                    session_id.to_string(),
                    prompt,
                    pending.reply_tx,
                );
                continue;
            }
            let setup = self.delegated_session_setup();
            if let Some(conn) = self.connection_mut(connection_id) {
                conn.send(AgentRequest::NewSession {
                    cwd: None,
                    setup,
                    delegation_id: Some(delegation_id),
                });
                self.pending_delegations.insert(
                    delegation_id,
                    PendingDelegation {
                        phase: DelegationPhase::WaitingForNewSession {
                            connection_id,
                            prompt,
                            open_in_split,
                        },
                        reply_tx: pending.reply_tx,
                    },
                );
            } else {
                let _ = pending
                    .reply_tx
                    .try_send(Err("Target connection closed.".into()));
            }
        }
    }

    fn on_delegation_session_ready(
        &mut self,
        delegation_id: u64,
        connection_id: ConnectionId,
        session_id: &str,
    ) {
        let is_waiting = self
            .pending_delegations
            .get(&delegation_id)
            .is_some_and(|p| {
                matches!(
                    p.phase,
                    DelegationPhase::WaitingForNewSession { connection_id: cid, .. }
                        if cid == connection_id
                )
            });
        if !is_waiting {
            return;
        }
        let Some(pending) = self.pending_delegations.remove(&delegation_id) else {
            return;
        };
        if let DelegationPhase::WaitingForNewSession { prompt, .. } = pending.phase {
            self.start_delegated_prompt_on(
                delegation_id,
                connection_id,
                session_id.to_string(),
                prompt,
                pending.reply_tx,
            );
        }
    }

    fn on_delegation_session_failed(&mut self, delegation_id: u64, error: &str) {
        if let Some(pending) = self.pending_delegations.remove(&delegation_id) {
            let _ = pending.reply_tx.try_send(Err(error.to_string()));
        }
    }

    fn on_delegation_connection_failed(&mut self, connection_id: ConnectionId, reason: &str) {
        let failed_ids: Vec<u64> = self
            .pending_delegations
            .iter()
            .filter_map(|(&id, p)| {
                let cid = match &p.phase {
                    DelegationPhase::WaitingForConnect { connection_id, .. }
                    | DelegationPhase::WaitingForNewSession { connection_id, .. }
                    | DelegationPhase::Running { connection_id, .. } => *connection_id,
                };
                (cid == connection_id).then_some(id)
            })
            .collect();
        for id in failed_ids {
            if let Some(pending) = self.pending_delegations.remove(&id) {
                let _ = pending.reply_tx.try_send(Err(reason.to_string()));
            }
        }
    }

    fn handle_mcp_cancel_delegation(&mut self, delegation_id: u64) {
        let Some(pending) = self.pending_delegations.remove(&delegation_id) else {
            return;
        };
        if let DelegationPhase::Running {
            connection_id,
            session_id,
            ..
        } = pending.phase
            && let Some(conn) = self.connection_mut(connection_id)
        {
            conn.record_outgoing(
                "session/cancel",
                format!("delegation #{delegation_id} cancelled"),
            );
            conn.send(AgentRequest::Cancel {
                session_id: Some(session_id),
            });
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

    pub fn open_lightbox(&mut self, image: Image) {
        self.image_zoom.reset();
        self.lightbox = Some(LightboxImage { image });
    }

    pub fn save_image_to_path(&mut self, path: PathBuf, bytes: Arc<[u8]>) {
        match agentpool_core::persistence::write_atomic(&path, &bytes) {
            Ok(()) => self.toast = Some(format!("Saved image to {}", path.display())),
            Err(err) => self.toast = Some(format!("Failed to save image: {err}")),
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

    pub fn open_provider_editor(&mut self, provider_id: &str) {
        let Some(prov) = self
            .active_connection()
            .providers
            .iter()
            .find(|p| p.provider_id == provider_id)
            .cloned()
        else {
            return;
        };
        let protocol = prov
            .current
            .as_ref()
            .map(|c| c.api_type.clone())
            .or_else(|| prov.supported.first().cloned())
            .unwrap_or(LlmProtocolUi::OpenAi);
        let base_url = prov
            .current
            .as_ref()
            .map(|c| c.base_url.clone())
            .unwrap_or_default();
        self.providers_modal = ProvidersModalState {
            editing_id: Some(prov.provider_id),
            protocol,
            base_url: TextEdit::new(base_url),
            headers: TextEdit::new(""),
            error: None,
        };
    }

    pub fn save_provider_form(&mut self) {
        let Some(provider_id) = self.providers_modal.editing_id.clone() else {
            return;
        };
        let base_url = self.providers_modal.base_url.text.trim().to_string();
        if base_url.is_empty() {
            self.providers_modal.error = Some("Base URL is required.".into());
            return;
        }
        let headers = match parse_header_lines(&self.providers_modal.headers.text) {
            Ok(h) => h,
            Err(err) => {
                self.providers_modal.error = Some(err);
                return;
            }
        };
        let api_type = self.providers_modal.protocol.clone();
        let conn = self.active_connection_mut();
        conn.record_outgoing(
            "providers/set",
            format!("{provider_id} ({}, {base_url})", api_type.wire_id()),
        );
        conn.send(AgentRequest::SetProvider {
            provider_id: provider_id.clone(),
            api_type,
            base_url,
            headers,
        });
        self.providers_modal.editing_id = None;
        self.providers_modal.error = None;
        self.toast = Some(format!("Updated provider `{provider_id}`"));
    }

    pub fn disable_provider(&mut self, provider_id: String) {
        let conn = self.active_connection_mut();
        conn.record_outgoing("providers/disable", &provider_id);
        conn.send(AgentRequest::DisableProvider {
            provider_id: provider_id.clone(),
        });
        if self.providers_modal.editing_id.as_deref() == Some(provider_id.as_str()) {
            self.providers_modal.editing_id = None;
        }
        self.toast = Some(format!("Disabled provider `{provider_id}`"));
    }

    pub fn refresh_providers(&mut self) {
        let conn = self.active_connection_mut();
        conn.record_outgoing("providers/list", "refresh");
        conn.send(AgentRequest::ListProviders);
    }

    pub fn save_settings_form(&mut self) {
        let s = self.settings_store.settings_mut();
        let sp = self
            .settings_form
            .default_system_prompt
            .text
            .trim()
            .to_string();
        s.default_system_prompt = (!sp.is_empty()).then_some(sp);
        s.speech.endpoint_url = self.settings_form.speech_endpoint.text.trim().to_string();
        s.speech.model = self.settings_form.speech_model.text.trim().to_string();
        let key_writes = s.set_speech_api_key(&self.settings_form.speech_api_key.text);
        let lang = self.settings_form.speech_language.text.trim().to_string();
        s.speech.language = (!lang.is_empty()).then_some(lang);
        self.persist_settings();
        self.submit_secret_writes(key_writes);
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

    /// Load a saved profile into the form to edit it; saving replaces it under the same id.
    /// Values in the keyring show masked and stay as they are unless changed.
    pub fn open_agent_profile_editor(&mut self, id: &str) {
        let Some(profile) = self.agent_profiles.find(id).cloned() else {
            return;
        };
        let m = &mut self.agents_modal;
        m.tab = AgentsTab::Saved;
        m.editing_id = Some(profile.id.clone());
        m.name = TextEdit::new(profile.name.clone());
        m.icon_path = TextEdit::new(
            profile
                .icon_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        m.command = TextEdit::new("");
        m.args = TextEdit::new("");
        m.env = TextEdit::new("");
        m.url = TextEdit::new("");
        m.bearer_token = TextEdit::new("");
        m.headers = TextEdit::new("");
        m.local_tools = profile.local_tools;
        m.local_tools_trust_agent = profile.local_tools_trust_agent;
        m.form_error = None;
        let secrets = format_env_lines(&profile.masked_secret_map());
        match &profile.source {
            AgentSource::Custom { command, args, .. } => {
                m.form_mode = AgentFormMode::Local;
                m.command = TextEdit::new(command.display().to_string());
                m.args = TextEdit::new(format_args_line(args));
                m.env = TextEdit::new(secrets);
            }
            AgentSource::Registry { .. } => {
                m.form_mode = AgentFormMode::Registry;
                m.env = TextEdit::new(secrets);
            }
            AgentSource::Remote { url, .. } => {
                m.form_mode = AgentFormMode::Remote;
                m.url = TextEdit::new(url.clone());
                m.bearer_token = TextEdit::new(profile.masked_bearer_token());
                m.headers = TextEdit::new(format_header_lines(&profile.masked_secret_map()));
            }
        }
    }

    /// Leave the profile editor without saving; the form is empty again for a new profile.
    pub fn cancel_agent_profile_edit(&mut self) {
        self.reset_agent_profile_form();
    }

    fn reset_agent_profile_form(&mut self) {
        let m = &mut self.agents_modal;
        if m.form_mode == AgentFormMode::Registry {
            m.form_mode = AgentFormMode::Local;
        }
        m.editing_id = None;
        m.name = TextEdit::new("");
        m.icon_path = TextEdit::new("");
        m.command = TextEdit::new("");
        m.args = TextEdit::new("");
        m.env = TextEdit::new("");
        m.url = TextEdit::new("");
        m.bearer_token = TextEdit::new("");
        m.headers = TextEdit::new("");
        m.local_tools = false;
        m.local_tools_trust_agent = false;
        m.form_error = None;
    }

    pub fn save_agent_profile_form(&mut self) {
        let name = self.agents_modal.name.text.trim().to_string();
        if name.is_empty() {
            self.agents_modal.form_error = Some("Profile name is required.".into());
            return;
        }
        let old = self
            .agents_modal
            .editing_id
            .as_deref()
            .and_then(|id| self.agent_profiles.find(id))
            .cloned();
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
            AgentFormMode::Registry => {
                let Some(AgentSource::Registry {
                    registry_id,
                    auto_approve,
                    ..
                }) = old.as_ref().map(|p| &p.source)
                else {
                    self.agents_modal.form_error =
                        Some("Registry profiles are added from the ACP Registry tab.".into());
                    return;
                };
                let env = match parse_env_lines(&self.agents_modal.env.text) {
                    Ok(map) => map,
                    Err(err) => {
                        self.agents_modal.form_error = Some(err);
                        return;
                    }
                };
                AgentSource::Registry {
                    registry_id: registry_id.clone(),
                    env,
                    auto_approve: *auto_approve,
                }
            }
        };

        let id = self
            .agents_modal
            .editing_id
            .clone()
            .unwrap_or_else(|| self.agent_profiles.unique_id_for_name(&name));
        let was_empty = self.agent_profiles.profiles().is_empty();
        let mut profile = AgentProfile {
            id: id.clone(),
            name,
            icon_path: (!self.agents_modal.icon_path.text.trim().is_empty())
                .then(|| PathBuf::from(self.agents_modal.icon_path.text.trim())),
            source,
            default_config_options: old
                .as_ref()
                .map(|p| p.default_config_options.clone())
                .unwrap_or_default(),
            local_tools: self.agents_modal.local_tools,
            local_tools_trust_agent: self.agents_modal.local_tools_trust_agent,
            secret_keys: Vec::new(),
            bearer_token_in_keyring: false,
        };
        // Values the edit form left masked stay in the keyring.
        let kept = match &old {
            Some(old) => profile.keep_masked_secrets(old),
            None => Ok(()),
        };
        if let Err(err) = kept {
            self.agents_modal.form_error = Some(err);
            return;
        }
        // The bearer token and secret-looking env vars / headers go to the keyring.
        let writes = self.agent_profiles.upsert_secured(profile, &[]);
        self.agent_picker_icons.remove(&id);
        self.refresh_agent_picker_icons();
        if was_empty {
            self.agent_profiles.set_default(Some(id));
        }
        let _ = self.agent_profiles.save();
        let awaiting_secrets = !writes.is_empty();
        self.submit_secret_writes(writes);
        if self.runtime.is_some() && !awaiting_secrets {
            self.ensure_saved_agent_connections();
        }
        if old.is_some() {
            self.toast = Some("Agent profile updated".into());
        }
        self.reset_agent_profile_form();
        self.sync_workspace_mcp_snapshot();
    }

    pub fn add_registry_agent_profile(&mut self, agent: &RegistryAgent) {
        let id = self.agent_profiles.unique_id_for_name(&agent.name);
        let profile = AgentProfile::registry(id.clone(), &agent.name, &agent.id, BTreeMap::new());
        self.agent_profiles.upsert(profile);
        self.refresh_agent_picker_icons();
        let _ = self.agent_profiles.save();
        self.selected_profile_id = Some(id);
        self.toast = Some(format!("Added `{}` to saved profiles", agent.name));
        if self.runtime.is_some() {
            self.ensure_saved_agent_connections();
        }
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

    /// Open the MCP Registry tab: fetch the first page and probe launchers once.
    pub fn open_mcp_registry_tab(&mut self) {
        self.setup_modal.tab = SetupTab::Registry;
        if self.mcp_registry_cache.is_empty() && !self.setup_modal.registry_loading {
            self.fetch_mcp_registry(false);
        }
        if self.setup_modal.runtime_available.is_empty() {
            self.setup_modal.runtime_available = MCP_RUNTIMES
                .iter()
                .map(|bin| {
                    (
                        bin.to_string(),
                        agentpool_core::services::agent::is_command_available(Path::new(bin)),
                    )
                })
                .collect();
        }
    }

    /// Whether the connected agent can host stdio MCP servers tunnelled over ACP.
    pub fn can_mcp_over_acp(&self) -> bool {
        self.active_connection().capabilities.can_mcp_acp
    }

    /// Add a registry server as a preset, or open its configuration form first when it needs
    /// values (env vars, headers, arguments) without defaults.
    pub fn begin_add_registry_server(&mut self, server: ServerDetail) {
        let Some(option) = preferred_option(&server) else {
            self.setup_modal.registry_error = Some(format!(
                "`{}` has no supported package or remote transport.",
                server.name
            ));
            return;
        };
        let fields = collect_option_fields(option);
        let is_stdio = matches!(option, mcp_registry::ServerOption::Package(_));
        let use_acp_tunnel = is_stdio && self.can_mcp_over_acp();
        let needs_input = fields.iter().any(|f| f.is_required && f.default.is_none());
        if !needs_input && let Ok(resolved) = resolve_server(&server, &ResolveValues::new()) {
            self.upsert_registry_preset(&server, resolved, use_acp_tunnel, &[]);
            self.setup_modal.registry_draft = None;
            return;
        }
        let fields = fields
            .into_iter()
            .map(|field| {
                let value = field.default.clone().unwrap_or_default();
                (field, TextEdit::new(value))
            })
            .collect();
        self.setup_modal.registry_error = None;
        self.setup_modal.registry_draft = Some(RegistryConfigDraft {
            server,
            fields,
            use_acp_tunnel,
            error: None,
        });
    }

    /// Resolve the configured draft and add it as a preset (or show what is missing).
    pub fn confirm_registry_draft(&mut self) {
        let Some(draft) = self.setup_modal.registry_draft.as_mut() else {
            return;
        };
        let mut values = ResolveValues::new();
        let mut secret_values = Vec::new();
        for (field, edit) in &draft.fields {
            let value = edit.text.trim();
            if !value.is_empty() {
                values.values.insert(field.key.clone(), value.to_string());
                if field.is_secret {
                    secret_values.push(value.to_string());
                }
            }
        }
        match resolve_server(&draft.server, &values) {
            Ok(resolved) => {
                let draft = self
                    .setup_modal
                    .registry_draft
                    .take()
                    .expect("draft present");
                self.upsert_registry_preset(
                    &draft.server,
                    resolved,
                    draft.use_acp_tunnel,
                    &secret_values,
                );
            }
            Err(err) => draft.error = Some(err.to_string()),
        }
    }

    /// Add (or replace) the preset; values of `secret_values` (inputs the registry marks
    /// secret) and secret-looking env vars / headers go to the system keyring.
    fn upsert_registry_preset(
        &mut self,
        server: &ServerDetail,
        resolved: ResolvedServer,
        use_acp_tunnel: bool,
        secret_values: &[String],
    ) {
        let name = registry_preset_name(server);
        let config = resolved_server_to_mcp_config(name.clone(), resolved, use_acp_tunnel);
        let secret_values: Vec<&str> = secret_values.iter().map(String::as_str).collect();
        let writes = self
            .settings_store
            .settings_mut()
            .upsert_mcp_preset(config, &secret_values);
        self.refresh_mcp_setup();
        self.persist_settings();
        self.setup_modal.registry_error = None;
        self.toast = Some(format!("Added MCP server `{name}`"));
        self.submit_secret_writes(writes);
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
        let writes = self
            .settings_store
            .settings_mut()
            .upsert_mcp_preset(config, &[]);
        self.refresh_mcp_setup();
        self.persist_settings();
        self.submit_secret_writes(writes);
        self.setup_modal.mcp_name = TextEdit::new("");
        self.setup_modal.mcp_command_or_url = TextEdit::new("");
        self.setup_modal.mcp_args = TextEdit::new("");
        self.setup_modal.mcp_error = None;
    }

    pub fn toggle_dir_collapsed(&mut self, dir: &Path) {
        let key = normalize_dir_key(dir);
        let filter_id = self.sidebar_connection_filter_id;
        let Some(conn) = self.connection_mut(filter_id) else {
            return;
        };
        let set = &mut conn.collapsed_dirs;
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

/// Key of a tool call's diff block in `OpenSessionState::diff_states`.
pub fn diff_state_key(tool_call_id: &str, block_ix: usize) -> String {
    format!("{tool_call_id}:{block_ix}")
}

/// Content signature of a unified patch: changes whenever any byte of the patch changes.
fn patch_signature(patch: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    patch.hash(&mut hasher);
    format!("{}:{:016x}", patch.len(), hasher.finish())
}
