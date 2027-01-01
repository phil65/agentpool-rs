//! Per-session (`OpenSessionState`) and per-connection (`ConnectionState`) state.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;

use agentpool_core::{
    delegation::ConnectionId,
    entry_view_state::EntryViewState,
    services::agent::{
        AgentLaunchTarget, AgentRequest, AuthStatusInfo, ConfigOptionUi, ConnectionStatus,
        ElicitationModeUi, ProviderInfoUi, QuotaPoolUi, SessionCapabilitiesInfo, SessionStatusUi,
        ToolCallBlock,
    },
    settings::ChatViewMode,
    thread::{
        AcpThread, DebugDirection, DebugLog, LocalSkill, MessageQueue, PromptHistory,
        RowProjectionCache, SessionListState, ThreadEntry, TranscriptSearchMatch,
        outline::{OutlineCache, TurnOutline},
        search_thread_entries, update_search_matches,
    },
};
use async_channel::Sender;
use rune::TextEdit;
use rune_kit::diff::{DiffMode, DiffState, parse as parse_unified_diff};
use rune_kit::{FileNode, FileTree, TreeModel};
use schema_form::Form;

use super::STDERR_TAIL_LINES;
use super::elicitation::elicitation_form;

/// Metric plotted in the Overview telemetry line chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TelemetryMetric {
    #[default]
    Context,
    Cost,
    Tokens,
}

impl TelemetryMetric {
    pub fn label(self) -> &'static str {
        match self {
            Self::Context => "Context",
            Self::Cost => "Cost",
            Self::Tokens => "Tokens",
        }
    }
}

/// Execution visualization mode for a single run inside Overview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TraceViewMode {
    #[default]
    Waterfall,
    Graph,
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
    /// The transcript `search_matches` are in (of a subagent, or the session itself), and its
    /// entries revision then.
    search_scope: (Option<String>, u64),
    /// The form of the pending elicitation, with its request id.
    pub elicitation_form: Option<(u64, Form<TextEdit>)>,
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
    /// The viewed thread's outline per view scope, kept between views (see [`Self::turn_outline_for`]).
    outline_cache: std::cell::RefCell<HashMap<String, OutlineCache>>,
    /// The viewed thread's row projection per view scope, kept between views (see [`Self::with_row_projection_for`]).
    row_cache: std::cell::RefCell<HashMap<String, RowProjectionCache>>,
    /// The last Alt+Up / Alt+Down target and the entries on screen when it was made, so key
    /// repeats faster than the frames step on from it.
    pub turn_key_jump: Option<(usize, std::ops::Range<usize>)>,
    /// Turn under the pointer in the turn strip below the composer (its hover card is open).
    pub strip_hover: Option<usize>,
    /// Laid-out width of the turn strip, for placing its overlays.
    pub strip_width: f32,
    /// Per-session primary display mode (`Overview` vs full `Transcript`).
    pub view_mode: ChatViewMode,
    /// Selected turn index in `Overview` (`None` tracks the latest turn automatically).
    pub overview_selected_turn: Option<usize>,
    /// Active metric in the Overview telemetry line plot.
    pub overview_metric: TelemetryMetric,
    /// Active execution trace layout (`Waterfall` Gantt vs `Graph` git-style).
    pub overview_trace_mode: TraceViewMode,
    /// Whether the Run Trace panel is expanded when viewing a completed turn in `Overview`.
    pub overview_trace_expanded: bool,
    /// Hovered turn index in the synced Overview telemetry/turn canvas.
    pub overview_hover_turn: Option<usize>,
    /// The agent process or connection that had this session open is gone, or there was none when
    /// it was opened. It has to be loaded before the next prompt.
    pub needs_resume: bool,
    /// Opened while the agent was not connected: empty because its history was not loaded yet.
    pub never_loaded: bool,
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
            search_scope: (None, 0),
            elicitation_form: None,
            diff_states: HashMap::new(),
            diff_mode: DiffMode::Unified,
            transcript_far_from_bottom: false,
            expanded_prompts: HashSet::new(),
            shell_hover: None,
            visible_entries: 0..0,
            committed_visible_entries: std::cell::Cell::new((0, 0)),
            outline_cache: std::cell::RefCell::new(HashMap::new()),
            row_cache: std::cell::RefCell::new(HashMap::new()),
            turn_key_jump: None,
            strip_hover: None,
            strip_width: 0.0,
            view_mode: ChatViewMode::Overview,
            overview_selected_turn: None,
            overview_metric: TelemetryMetric::Context,
            overview_trace_mode: TraceViewMode::Waterfall,
            overview_trace_expanded: false,
            overview_hover_turn: None,
            needs_resume: false,
            never_loaded: false,
        }
    }

    /// One summary per turn of the viewed thread (root or subagent), for session navigators.
    /// Only turns whose entries changed are summarized again.
    pub fn turn_outline(&self) -> Rc<Vec<TurnOutline>> {
        self.turn_outline_for(self.viewed_subagent_id.as_deref())
    }

    /// One summary per turn of the thread for an explicit `subagent_id` scope.
    pub fn turn_outline_for(&self, subagent_id: Option<&str>) -> Rc<Vec<TurnOutline>> {
        let mut caches = self.outline_cache.borrow_mut();
        let scope = self.transcript_scroll_key_for(subagent_id);
        let cache = caches.entry(scope).or_default();
        cache.update(self.thread_for(subagent_id))
    }

    /// Borrow the incrementally updated [`RowProjectionCache`] for an explicit `subagent_id` scope.
    pub fn with_row_projection_for<R>(
        &self,
        subagent_id: Option<&str>,
        f: impl FnOnce(&RowProjectionCache) -> R,
    ) -> R {
        let mut caches = self.row_cache.borrow_mut();
        let scope = self.transcript_scroll_key_for(subagent_id);
        let cache = caches.entry(scope).or_default();
        cache.update(self.thread_for(subagent_id));
        f(cache)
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
    #[cfg(test)]
    pub fn transcript_scroll_key(&self) -> String {
        self.transcript_scroll_key_for(self.viewed_subagent_id.as_deref())
    }

    /// Key of this session's transcript scroll viewport for an explicit `subagent_id` scope.
    pub fn transcript_scroll_key_for(&self, subagent_id: Option<&str>) -> String {
        format!(
            "transcript-scroller:{}:{}",
            self.thread.session_id().unwrap_or("new"),
            subagent_id.unwrap_or("")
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
        self.thread_for(self.viewed_subagent_id.as_deref())
    }

    pub fn thread_for(&self, subagent_id: Option<&str>) -> &AcpThread {
        if let Some(sub_id) = subagent_id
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

    /// Starts the form of the head pending elicitation in `self.thread`, if it is a new one.
    pub fn sync_elicitation_form(&mut self) {
        let form = self
            .thread
            .pending_elicitations()
            .first()
            .and_then(|p| match &p.mode {
                ElicitationModeUi::Form { fields, .. } => Some((p.request_id, fields)),
                ElicitationModeUi::Url { .. } => None,
            });
        let id = |form: &(u64, _)| form.0;
        if form.as_ref().map(|form| form.0) != self.elicitation_form.as_ref().map(id) {
            self.elicitation_form = form.map(|(id, fields)| (id, elicitation_form(fields)));
        }
    }

    pub fn recompute_search(&mut self) {
        let sub = self.viewed_subagent_id.clone();
        self.recompute_search_for(sub.as_deref());
    }

    pub fn recompute_search_for(&mut self, subagent_id: Option<&str>) {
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
            let thread = self.thread_for(subagent_id);
            let revision = thread.entries_revision();
            self.search_matches = search_thread_entries(thread, &q);
            self.search_scope = (subagent_id.map(str::to_string), revision);
            if self.search_cursor >= self.search_matches.len() {
                self.search_cursor = 0;
            }
        }
    }

    /// Bring the matches of an open search up to date with new and changed messages. The current hit
    /// stays the same.
    pub fn refresh_search(&mut self) {
        let Some(query) = self
            .search_query_applied
            .clone()
            .filter(|_| self.search_open)
        else {
            return;
        };
        let current = self.current_search_entry();
        let mut matches = std::mem::take(&mut self.search_matches);
        let seen = self.search_scope.1;
        let thread = self.thread_for(self.search_scope.0.as_deref());
        let revision = thread.entries_revision();
        if revision != seen {
            let since = (revision > seen).then_some(seen);
            update_search_matches(thread, &query, since, &mut matches);
        }
        self.search_scope.1 = revision;
        self.search_cursor = matches
            .iter()
            .position(|m| Some(m.entry_ix) == current)
            .unwrap_or(0);
        self.search_matches = matches;
    }
}

/// A failed `session/prompt` submission that can be safely retried with its original
/// ACP v2 `idempotencyKey` and content blocks without creating a duplicate turn.
#[derive(Debug, Clone)]
pub struct RetryablePrompt {
    pub session_id: String,
    pub idempotency_key: String,
    pub fallback_content: String,
    pub raw_blocks: Vec<serde_json::Value>,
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
    pub failed_prompt: Option<RetryablePrompt>,
    pub stderr_tail: VecDeque<String>,
    pub delegated: bool,
    pub delegated_sessions: HashSet<String>,
    /// The ID of its agent if that is one of the shared server. Then it is also `delegated`: others have
    /// begun its sessions.
    pub shared: Option<String>,
}

impl OpenSessionState {
    /// An open session whose history is still to be loaded, right now or as soon as the agent is
    /// connected.
    pub(super) fn to_load(
        session_id: &str,
        capabilities: SessionCapabilitiesInfo,
        cwd: Option<PathBuf>,
        connected: bool,
    ) -> Self {
        let mut session = Self::new(Some(session_id.to_string()), Some(capabilities));
        session.thread.set_cwd(cwd);
        session.needs_resume = !connected;
        session.never_loaded = !connected;
        session
    }

    /// Whether nothing is lost when this session is gone.
    pub(super) fn is_unused(&self) -> bool {
        self.has_no_messages() && !self.has_draft()
    }

    pub(super) fn has_draft(&self) -> bool {
        !self.composer.text.trim().is_empty() || !self.attached_files.is_empty()
    }

    /// Move the message that is being written in `from` here, unless there is one already.
    fn take_draft(&mut self, from: &mut Self) {
        if from.has_draft() && !self.has_draft() {
            self.composer = std::mem::replace(&mut from.composer, TextEdit::new(""));
            self.attached_files = std::mem::take(&mut from.attached_files);
            self.selected_skills = std::mem::take(&mut from.selected_skills);
        }
    }

    /// Whether the agent has not got a message in this session.
    pub(super) fn has_no_messages(&self) -> bool {
        !self.never_loaded && !self.thread.is_replaying() && self.thread.entries().is_empty()
    }
}

impl ConnectionState {
    /// The agent process or connection the open sessions ran on is gone.
    pub(super) fn lose_sessions(&mut self) {
        for session in self
            .open_sessions
            .values_mut()
            .chain(std::iter::once(&mut self.fallback_session))
        {
            session.thread.abort_turn();
            session.sync_elicitation_form();
            session.needs_resume = true;
        }
    }

    /// The sessions to load now that the agent is connected again, and those to forget: the agent
    /// starts every connection with a new session, and does not know the unused ones of earlier
    /// connections. One with a draft is tried, unless it is the active one: the new session takes
    /// its place and its draft. Sessions of delegations are loaded when the user opens them.
    pub(super) fn lost_sessions(&self) -> (Vec<String>, Vec<String>) {
        let mut lost: Vec<String> = self
            .open_sessions
            .iter()
            .filter(|(id, s)| s.needs_resume && !self.delegated_sessions.contains(*id))
            .map(|(id, _)| id.clone())
            .collect();
        lost.sort();
        lost.into_iter().partition(|id| {
            !self.is_unknown_to_agent(id)
                || (self.active_session_id.as_ref() != Some(id)
                    && !self.open_sessions[id].is_unused())
        })
    }

    /// Whether the agent does not know this open session after it was stopped: it never got a
    /// message there, and does not list it.
    fn is_unknown_to_agent(&self, session_id: &str) -> bool {
        self.session_list.find(session_id).is_none()
            && self
                .open_sessions
                .get(session_id)
                .is_some_and(|s| s.has_no_messages())
    }

    /// Whether the agent has to begin with a new session when it is started again, because the
    /// one in use cannot be loaded.
    pub(super) fn needs_new_session(&self) -> bool {
        self.active_session_id
            .as_deref()
            .is_some_and(|id| self.is_unknown_to_agent(id))
    }

    /// Forget an open session the agent does not know any more. Its draft waits for the next one.
    pub(super) fn forget_lost_session(&mut self, session_id: &str) {
        if let Some(lost) = self.open_sessions.get_mut(session_id) {
            self.fallback_session.take_draft(lost);
        }
        self.remove_open_session(session_id);
    }

    /// Move what was written before there was a session to the new one.
    pub(super) fn take_waiting_draft(&mut self, session_id: &str) {
        if let Some(session) = self.open_sessions.get_mut(session_id) {
            session.take_draft(&mut self.fallback_session);
        }
    }

    /// Load an open session again with its request from `requests`.
    pub(super) fn resume_lost_session(
        &mut self,
        session_id: &str,
        requests: &mut HashMap<String, AgentRequest>,
    ) -> bool {
        let Some(request) = requests.remove(session_id) else {
            return false;
        };
        self.record_outgoing("session/resume", session_id);
        self.send(request);
        if let Some(session) = self.open_sessions.get_mut(session_id) {
            session.needs_resume = false;
        }
        true
    }

    pub(super) fn reset_for_new_backend(&mut self, label: &str) {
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
            failed_prompt: None,
            stderr_tail: VecDeque::new(),
            delegated: false,
            delegated_sessions: HashSet::new(),
            shared: None,
        }
    }

    /// The folder `workspace_files` and `local_skills` are from.
    pub fn scanned_cwd(&self) -> &PathBuf {
        self.workspace_files_cwd.as_ref().unwrap_or(&self.cwd)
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
        let query = self.files_search.text.trim().to_lowercase();
        if query.is_empty() {
            self.workspace_file_tree.clear_filter();
        } else {
            self.workspace_file_tree
                .filter(|node| !node.dir && node.path.to_lowercase().contains(&query));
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
        if self.shared.is_some() {
            return self.label.clone();
        }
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

    /// Forget an open session; another open one becomes active if it was the active one.
    pub(super) fn remove_open_session(&mut self, session_id: &str) {
        self.open_sessions.remove(session_id);
        if self.active_session_id.as_deref() == Some(session_id) {
            self.active_session_id = self.open_sessions.keys().next().cloned();
        }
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
        agentpool_core::workspace::push_bounded_tail(
            &mut self.stderr_tail,
            line,
            STDERR_TAIL_LINES,
        );
    }

    pub fn send(&self, mut req: AgentRequest) {
        // What the profile has by now can be something else.
        if let AgentRequest::Connect { target, setup, .. } = &mut req
            && let Some(hooks) = &mut setup.hooks
        {
            hooks.target = Some(target.clone());
        }
        let _ = self.request_tx.try_send(req);
    }

    pub fn record_outgoing(&mut self, kind: &str, summary: impl Into<String>) {
        self.debug_log
            .push(DebugDirection::Outgoing, kind, summary.into());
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
