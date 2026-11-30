//! Connection-scoped ACP workspace state (`AgentConnection`).
//!
//! Each `AgentConnection` owns one independent ACP v2 worker/subprocess channel,
//! working directory, negotiated capabilities, session catalog, concurrently open
//! [`OpenSession`] map, debug log, and foreground event consumer task so `ChatAI`
//! can host multiple live ACP agents side-by-side.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use async_channel::Sender;
use gpui_kit::{App, Context, Entity, Task};

use super::OpenSession;
use crate::{
    services::agent::{
        AgentLaunchTarget, AgentRequest, AuthStatusInfo, ConfigOptionUi, ConnectionStatus,
        ProviderInfoUi, SessionCapabilitiesInfo, SessionStatusUi, SlashCommandUi,
    },
    thread::{DebugDirection, DebugLog, LocalSkill, SessionListState},
};

/// Agent stderr lines kept per connection for the connection error banner.
pub(crate) const STDERR_TAIL_LINES: usize = 40;

/// Unique identifier for one live ACP agent connection in a multi-connection workspace.
pub(crate) type ConnectionId = u64;

/// Connection-level runtime and workspace state for one ACP v2 agent transport.
pub(crate) struct AgentConnection {
    pub(crate) id: ConnectionId,
    /// Fallback label shown before an agent connects (e.g. "Agent 1" or profile name).
    pub(crate) label: String,
    pub(crate) cwd: PathBuf,
    pub(crate) request_tx: Sender<AgentRequest>,
    pub(crate) status: ConnectionStatus,
    pub(crate) active_profile_id: Option<String>,
    /// Most recent launch target used on this connection (enables one-click Reconnect).
    pub(crate) last_connect_target: Option<AgentLaunchTarget>,
    /// Session ID that was active prior to disconnect, auto-resumed on Reconnect.
    pub(crate) pending_reconnect_session_id: Option<String>,
    /// Cached relative file paths under `cwd` for inline `@file` composer autocomplete.
    pub(crate) workspace_files: Vec<String>,
    /// Locally discovered Agent Skills (`.agents/skills`, `.claude/skills`) for `workspace_files_cwd`.
    pub(crate) local_skills: Vec<LocalSkill>,
    pub(crate) workspace_files_cwd: Option<PathBuf>,
    pub(crate) workspace_files_scanning: bool,
    pub(crate) capabilities: SessionCapabilitiesInfo,
    /// Live account/auth status reported by `auth/status` or `auth/status_update`.
    pub(crate) auth_status: Option<AuthStatusInfo>,
    /// Remote session lifecycle status reported by `session/status`, keyed by `session_id`.
    pub(crate) remote_session_statuses: HashMap<String, SessionStatusUi>,
    /// Pre-open config options & advisory commands returned by `session/options`.
    #[allow(dead_code)]
    pub(crate) preopen_options: Option<(Vec<ConfigOptionUi>, Vec<SlashCommandUi>)>,
    /// Configurable LLM providers reported by `providers/list`.
    pub(crate) providers: Vec<ProviderInfoUi>,
    pub(crate) session_list: SessionListState,
    /// Concurrently open ACP v2 sessions keyed by top-level `session_id`.
    pub(crate) open_sessions: HashMap<String, OpenSession>,
    /// Focused top-level `session_id` displayed when this connection is active.
    pub(crate) active_session_id: Option<String>,
    /// Placeholder session state used while disconnected or awaiting authentication.
    pub(crate) fallback_session: OpenSession,
    /// Parent session IDs whose subagent tree nodes are collapsed in the sidebar.
    pub(crate) collapsed_subagent_nodes: HashSet<String>,
    /// Normalized working-directory paths whose sidebar folder groups are collapsed.
    pub(crate) collapsed_dir_groups: HashSet<PathBuf>,
    pub(crate) debug_log: Entity<DebugLog>,
    pub(crate) last_error: Option<String>,
    /// Last [`STDERR_TAIL_LINES`] lines the agent process wrote to stderr since it was launched,
    /// shown with a connection error to explain why the agent failed.
    pub(crate) stderr_tail: VecDeque<String>,
    /// Spawned by an `ask_agent` delegation: its worker has no workspace MCP server, so every
    /// session on it is safe to delegate into (depth = 1 guard).
    pub(crate) delegated: bool,
    /// Sessions opened on this connection for `ask_agent` delegations (no workspace MCP).
    pub(crate) delegated_sessions: HashSet<String>,
    /// Foreground event loop task; dropped/cancelled automatically when this connection closes.
    pub(crate) _incoming_task: Task<()>,
}

impl AgentConnection {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        id: ConnectionId,
        label: String,
        cwd: PathBuf,
        request_tx: Sender<AgentRequest>,
        session_list: SessionListState,
        fallback_session: OpenSession,
        debug_log: Entity<DebugLog>,
        incoming_task: Task<()>,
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
            workspace_files: Vec::new(),
            local_skills: Vec::new(),
            workspace_files_cwd: None,
            workspace_files_scanning: false,
            capabilities: SessionCapabilitiesInfo::default(),
            auth_status: None,
            remote_session_statuses: HashMap::new(),
            preopen_options: None,
            providers: Vec::new(),
            session_list,
            open_sessions: HashMap::new(),
            active_session_id: None,
            fallback_session,
            collapsed_subagent_nodes: HashSet::new(),
            collapsed_dir_groups: HashSet::new(),
            debug_log,
            last_error: None,
            stderr_tail: VecDeque::new(),
            delegated: false,
            delegated_sessions: HashSet::new(),
            _incoming_task: incoming_task,
        }
    }

    pub(crate) fn push_stderr_line(&mut self, line: &str) {
        if self.stderr_tail.len() >= STDERR_TAIL_LINES {
            self.stderr_tail.pop_front();
        }
        self.stderr_tail.push_back(line.to_string());
    }

    pub(crate) fn display_name(&self) -> String {
        match &self.status {
            ConnectionStatus::Connected { agent_name, .. }
            | ConnectionStatus::AuthRequired { agent_name, .. } => agent_name.clone(),
            ConnectionStatus::Connecting(target) => target.clone(),
            ConnectionStatus::Disconnected => self.label.clone(),
        }
    }

    pub(crate) fn cwd_basename(&self) -> String {
        self.cwd
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| self.cwd.display().to_string())
    }

    /// Working directory of the currently focused session, falling back to the connection's
    /// default spawn `cwd` when no session-specific `cwd` is known.
    pub(crate) fn active_session_cwd(&self, cx: &App) -> PathBuf {
        if let Some(dir) = self.active_session().thread.read(cx).cwd() {
            return dir.to_path_buf();
        }
        if let Some(sid) = self.active_session_id.as_deref()
            && let Some(summary) = self.session_list.find(sid)
        {
            return summary.cwd.clone();
        }
        self.cwd.clone()
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.status.is_connected()
    }

    pub(crate) fn is_connecting(&self) -> bool {
        self.status.is_connecting()
    }

    pub(crate) fn is_auth_required(&self) -> bool {
        self.status.is_auth_required()
    }

    pub(crate) fn can_logout(&self) -> bool {
        self.status.can_logout()
    }

    pub(crate) fn active_session_id(&self) -> Option<&str> {
        self.active_session_id.as_deref()
    }

    /// Stable agent-scoped key for client-side pinned sessions in `settings.json`.
    pub(crate) fn pin_scope_key(&self) -> String {
        if let Some(pid) = &self.active_profile_id {
            return format!("profile:{pid}");
        }
        format!("agent:{}", self.display_name())
    }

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

    /// Resolve a human-readable title for `session_id` from its live thread or session catalog.
    pub(crate) fn session_title_for(&self, session_id: &str, cx: &App) -> Option<String> {
        if let Some(open) = self.open_sessions.get(session_id)
            && let Some(title) = open.thread.read(cx).title()
            && !title.trim().is_empty()
        {
            return Some(title.to_string());
        }
        self.session_list
            .sessions()
            .iter()
            .find(|s| s.session_id == session_id)
            .map(|s| s.display_title())
    }

    /// True if any open session (or nested subagent) on this connection is currently running.
    pub(crate) fn is_any_running(&self, cx: &App) -> bool {
        fn thread_running(t: &crate::thread::AcpThread) -> bool {
            t.is_running()
                || t.ordered_subagents()
                    .iter()
                    .any(|(_, sub)| thread_running(sub))
        }
        self.open_sessions
            .values()
            .any(|s| thread_running(s.thread.read(cx)))
    }

    /// True if this connection needs user attention (auth required, permission, or elicitation).
    pub(crate) fn any_needs_attention(&self, cx: &App) -> bool {
        self.is_auth_required()
            || self
                .open_sessions
                .values()
                .any(|s| s.needs_user_attention(cx))
    }

    /// True if any open session on this connection has unread output.
    pub(crate) fn has_any_unread(&self) -> bool {
        self.open_sessions.values().any(|s| s.has_unread)
    }

    pub(crate) fn send(
        &self,
        request: AgentRequest,
    ) -> Result<(), Box<async_channel::TrySendError<AgentRequest>>> {
        self.request_tx.try_send(request).map_err(Box::new)
    }

    pub(crate) fn record_outgoing<V: 'static>(
        &self,
        kind: &str,
        summary: impl Into<String>,
        cx: &mut Context<V>,
    ) {
        let summary = summary.into();
        self.debug_log.update(cx, |log, cx| {
            log.push(DebugDirection::Outgoing, kind, summary);
            cx.notify();
        });
    }

    pub(crate) fn record_incoming<V: 'static>(
        &self,
        kind: &str,
        summary: impl Into<String>,
        cx: &mut Context<V>,
    ) {
        let summary = summary.into();
        self.debug_log.update(cx, |log, cx| {
            log.push(DebugDirection::Incoming, kind, summary);
            cx.notify();
        });
    }
}
