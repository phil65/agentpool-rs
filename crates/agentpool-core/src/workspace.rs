//! UI-framework-agnostic multi-session connection controller and workspace helpers.
//!
//! [`HeadlessConnection`] drives an ACP v2 worker (`run_acp_worker`) with zero GUI dependencies:
//! it owns the connection lifecycle, capabilities, session catalog, concurrent [`AcpThread`]
//! instances, protocol debug log, and stderr tail. Any non-GUI frontend (CLI, TUI, automation
//! harness, or integration test) can interact with a live ACP v2 agent directly through it.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

use async_channel::Sender;

use crate::{
    delegation::ConnectionId,
    events::describe_incoming_event,
    services::agent::{
        AgentEvent, AgentLaunchTarget, AgentRequest, AuthStatusInfo, ConfigOptionUi,
        ConnectionStatus, ElicitationDecision, PermissionDecision, ProviderInfoUi, QuotaPoolUi,
        SessionActivity, SessionCapabilitiesInfo, SessionSetupOptions, SessionStatusUi,
    },
    thread::{AcpThread, DebugDirection, DebugLog, SessionListState},
};

/// Default number of stderr lines retained per agent connection.
pub const STDERR_TAIL_LINES: usize = 40;

/// Append a line into a bounded ring buffer (dropping the oldest line when full).
pub fn push_bounded_tail(tail: &mut VecDeque<String>, line: &str, max_lines: usize) {
    if max_lines == 0 {
        return;
    }
    while tail.len() >= max_lines {
        tail.pop_front();
    }
    tail.push_back(line.to_string());
}

/// Produce a single-line debug-log summary for an outgoing prompt (at most 60 chars).
pub fn truncate_prompt_summary(content: &str) -> String {
    if content.chars().count() > 60 {
        format!("{}…", content.chars().take(59).collect::<String>())
    } else {
        content.to_string()
    }
}

/// Stable wire-format label for a [`ConnectionStatus`] (used by workspace snapshots).
pub fn connection_status_label(status: &ConnectionStatus) -> &'static str {
    match status {
        ConnectionStatus::Connected { .. } => "connected",
        ConnectionStatus::Connecting(_) => "connecting",
        ConnectionStatus::AuthRequired { .. } => "auth_required",
        ConnectionStatus::Disconnected => "disconnected",
    }
}

/// Metadata view of an existing connection for matching `ask_agent` delegation targets.
#[derive(Debug, Clone, Copy)]
pub struct DelegationTargetCandidate<'a> {
    pub id: ConnectionId,
    pub active_profile_id: Option<&'a str>,
    pub display_name: &'a str,
    pub label: &'a str,
    pub is_connected: bool,
    pub is_connecting: bool,
    pub delegated: bool,
}

/// Resolve an `ask_agent` target string (numeric connection ID, profile ID, display name, or
/// connection label) against currently open workspace connections.
pub fn find_delegation_connection(
    target: &str,
    candidates: &[DelegationTargetCandidate<'_>],
) -> Option<ConnectionId> {
    let trimmed = target.trim();
    if let Ok(id) = trimmed.parse::<ConnectionId>() {
        return candidates.iter().find(|c| c.id == id).map(|c| c.id);
    }
    candidates
        .iter()
        .find(|c| {
            (c.is_connected || (c.delegated && c.is_connecting))
                && (c.active_profile_id == Some(trimmed)
                    || c.display_name.eq_ignore_ascii_case(trimmed)
                    || c.label.eq_ignore_ascii_case(trimmed))
        })
        .map(|c| c.id)
}

/// High-level lifecycle notification returned by [`HeadlessConnection::apply_event`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionEventEffect {
    None,
    Connected {
        session_id: String,
    },
    SessionCreated {
        session_id: String,
    },
    TurnFinished {
        session_id: Option<String>,
    },
    PermissionRequested {
        session_id: Option<String>,
        request_id: u64,
    },
    ElicitationRequested {
        session_id: Option<String>,
        request_id: u64,
    },
    Disconnected {
        reason: Option<String>,
    },
}

/// Headless multi-session state machine for a single ACP v2 agent connection.
pub struct HeadlessConnection {
    pub id: ConnectionId,
    pub label: String,
    pub cwd: PathBuf,
    pub request_tx: Sender<AgentRequest>,
    pub status: ConnectionStatus,
    pub capabilities: SessionCapabilitiesInfo,
    pub auth_status: Option<AuthStatusInfo>,
    pub quota: Option<Vec<QuotaPoolUi>>,
    pub providers: Vec<ProviderInfoUi>,
    pub pre_session_options: Vec<ConfigOptionUi>,
    pub remote_session_statuses: HashMap<String, SessionStatusUi>,
    pub session_list: SessionListState,
    pub sessions: HashMap<String, AcpThread>,
    pub active_session_id: Option<String>,
    pub fallback_thread: AcpThread,
    pub debug_log: DebugLog,
    pub stderr_tail: VecDeque<String>,
    pub last_error: Option<String>,
}

impl HeadlessConnection {
    pub fn new(
        id: ConnectionId,
        label: impl Into<String>,
        cwd: PathBuf,
        request_tx: Sender<AgentRequest>,
    ) -> Self {
        Self {
            id,
            label: label.into(),
            cwd,
            request_tx,
            status: ConnectionStatus::Disconnected,
            capabilities: SessionCapabilitiesInfo::default(),
            auth_status: None,
            quota: None,
            providers: Vec::new(),
            pre_session_options: Vec::new(),
            remote_session_statuses: HashMap::new(),
            session_list: SessionListState::default(),
            sessions: HashMap::new(),
            active_session_id: None,
            fallback_thread: AcpThread::new(),
            debug_log: DebugLog::default(),
            stderr_tail: VecDeque::new(),
            last_error: None,
        }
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

    pub fn active_thread(&self) -> &AcpThread {
        self.active_session_id
            .as_deref()
            .and_then(|sid| self.sessions.get(sid))
            .unwrap_or(&self.fallback_thread)
    }

    pub fn active_thread_mut(&mut self) -> &mut AcpThread {
        if let Some(sid) = self.active_session_id.as_deref()
            && self.sessions.contains_key(sid)
        {
            return self.sessions.get_mut(sid).expect("checked");
        }
        &mut self.fallback_thread
    }

    pub fn active_session_cwd(&self) -> PathBuf {
        if let Some(dir) = self.active_thread().cwd() {
            return dir.to_path_buf();
        }
        if let Some(sid) = self.active_session_id.as_deref()
            && let Some(summary) = self.session_list.find(sid)
        {
            return summary.cwd.clone();
        }
        self.cwd.clone()
    }

    pub fn send(&self, req: AgentRequest) {
        let _ = self.request_tx.try_send(req);
    }

    pub fn record_outgoing(&mut self, kind: &str, summary: impl Into<String>) {
        self.debug_log
            .push(DebugDirection::Outgoing, kind, summary.into());
    }

    /// Initiate a connection to `target` using `setup`.
    pub fn connect(&mut self, target: AgentLaunchTarget, setup: SessionSetupOptions) {
        let label = target.display_label();
        self.status = ConnectionStatus::Connecting(label.clone());
        self.last_error = None;
        self.stderr_tail.clear();
        self.record_outgoing("connect", label);
        self.send(AgentRequest::Connect {
            target,
            cwd: self.cwd.clone(),
            setup,
        });
    }

    /// Send a prompt on the active session (or `session_id` if provided).
    pub fn prompt(
        &mut self,
        session_id: Option<String>,
        content: impl Into<String>,
        files: Vec<PathBuf>,
        skills: Vec<String>,
    ) {
        let content = content.into();
        let target_sid = session_id.or_else(|| self.active_session_id.clone());
        if let Some(sid) = target_sid.as_deref()
            && let Some(thread) = self.sessions.get_mut(sid)
        {
            thread.push_user_message(&content, files.clone());
        } else {
            self.active_thread_mut()
                .push_user_message(&content, files.clone());
        }
        let summary = truncate_prompt_summary(&content);
        self.record_outgoing("session/prompt", summary);
        self.send(AgentRequest::Prompt {
            session_id: target_sid,
            content,
            files,
            skills,
        });
    }

    /// Request a new session in `cwd` (or the connection's default `cwd`).
    pub fn new_session(&mut self, cwd: Option<PathBuf>, setup: SessionSetupOptions) {
        let dir = cwd.unwrap_or_else(|| self.cwd.clone());
        self.record_outgoing("session/new", dir.display().to_string());
        self.send(AgentRequest::NewSession {
            cwd: Some(dir),
            setup,
            delegation_id: None,
        });
    }

    /// Cancel the currently running turn on the active session.
    pub fn cancel_active_turn(&mut self) {
        let sid = self.active_session_id.clone();
        self.record_outgoing("session/cancel", sid.as_deref().unwrap_or("active"));
        self.send(AgentRequest::Cancel { session_id: sid });
    }

    /// Respond to a pending permission request on the active session.
    pub fn respond_permission(&mut self, request_id: u64, decision: PermissionDecision) {
        for thread in self
            .sessions
            .values_mut()
            .chain(std::iter::once(&mut self.fallback_thread))
        {
            thread.resolve_permission(request_id);
        }
        self.record_outgoing("permission/respond", format!("#{request_id}"));
        self.send(AgentRequest::RespondPermission {
            request_id,
            decision,
        });
    }

    /// Respond to a pending elicitation request on the active session.
    pub fn respond_elicitation(&mut self, request_id: u64, decision: ElicitationDecision) {
        for thread in self
            .sessions
            .values_mut()
            .chain(std::iter::once(&mut self.fallback_thread))
        {
            thread.resolve_elicitation(request_id);
        }
        self.record_outgoing("elicitation/respond", format!("#{request_id}"));
        self.send(AgentRequest::RespondElicitation {
            request_id,
            decision,
        });
    }

    /// Apply a batch of incoming [`AgentEvent`]s, returning any notable lifecycle effects.
    pub fn apply_events(
        &mut self,
        events: impl IntoIterator<Item = AgentEvent>,
    ) -> Vec<ConnectionEventEffect> {
        let mut effects = Vec::new();
        for ev in events {
            let eff = self.apply_event(ev);
            if eff != ConnectionEventEffect::None {
                effects.push(eff);
            }
        }
        effects
    }

    /// Apply a single incoming [`AgentEvent`] from the ACP worker.
    pub fn apply_event(&mut self, event: AgentEvent) -> ConnectionEventEffect {
        let (dir, kind, sum) = describe_incoming_event(&event);
        self.debug_log.push(dir, kind, sum);

        match event {
            AgentEvent::Connecting { command } => {
                self.status = ConnectionStatus::Connecting(command);
                self.last_error = None;
                self.abort_turns();
                ConnectionEventEffect::None
            }
            AgentEvent::AuthRequired {
                agent_name,
                agent_version,
                methods,
                message,
            } => {
                self.status = ConnectionStatus::AuthRequired {
                    agent_name,
                    agent_version,
                    methods,
                    message,
                    in_progress: None,
                };
                ConnectionEventEffect::None
            }
            AgentEvent::AuthStatusUpdated(status) => {
                self.auth_status = Some(status);
                ConnectionEventEffect::None
            }
            AgentEvent::QuotaUpdated(pools) => {
                self.quota = Some(pools);
                ConnectionEventEffect::None
            }
            AgentEvent::ProvidersListed(providers) => {
                self.providers = providers;
                ConnectionEventEffect::None
            }
            AgentEvent::Initialized {
                agent_name,
                agent_version,
                auth_methods,
                capabilities,
            } => {
                self.status = ConnectionStatus::Connected {
                    agent_name,
                    agent_version,
                    auth_methods,
                };
                self.capabilities = capabilities;
                self.last_error = None;
                ConnectionEventEffect::None
            }
            AgentEvent::SessionOptionsLoaded {
                session_id: None,
                config_options,
                ..
            } => {
                self.pre_session_options = config_options;
                ConnectionEventEffect::None
            }
            AgentEvent::SessionStatusReported { session_id, status } => {
                self.remote_session_statuses.insert(session_id, status);
                ConnectionEventEffect::None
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
                self.status = ConnectionStatus::Connected {
                    agent_name,
                    agent_version,
                    auth_methods,
                };
                self.capabilities = capabilities.clone();
                self.last_error = None;

                let thread = self.sessions.entry(session_id.clone()).or_default();
                thread.set_capabilities(capabilities);
                thread.set_session_id(Some(session_id.clone()));
                if !config_options.is_empty() {
                    thread.apply_event(&AgentEvent::ConfigOptionsUpdated(config_options));
                }
                if !available_commands.is_empty() {
                    thread.apply_event(&AgentEvent::AvailableCommandsUpdated(available_commands));
                }
                self.active_session_id = Some(session_id.clone());
                ConnectionEventEffect::Connected { session_id }
            }
            AgentEvent::Disconnected { reason } => {
                self.status = ConnectionStatus::Disconnected;
                self.quota = None;
                self.abort_turns();
                if let Some(r) = &reason {
                    self.last_error = Some(r.clone());
                }
                ConnectionEventEffect::Disconnected { reason }
            }
            AgentEvent::SessionCreated {
                session_id,
                cwd,
                config_options,
                available_commands,
                ..
            } => {
                let caps = self.capabilities.clone();
                let thread = self.sessions.entry(session_id.clone()).or_default();
                thread.set_capabilities(caps);
                thread.set_session_id(Some(session_id.clone()));
                thread.set_cwd(cwd);
                if !config_options.is_empty() {
                    thread.apply_event(&AgentEvent::ConfigOptionsUpdated(config_options));
                }
                if !available_commands.is_empty() {
                    thread.apply_event(&AgentEvent::AvailableCommandsUpdated(available_commands));
                }
                self.active_session_id = Some(session_id.clone());
                ConnectionEventEffect::SessionCreated { session_id }
            }
            AgentEvent::SessionResuming { session_id, title } => {
                let caps = self.capabilities.clone();
                let thread = self.sessions.entry(session_id.clone()).or_default();
                thread.set_capabilities(caps);
                thread.apply_event(&AgentEvent::SessionResuming {
                    session_id: session_id.clone(),
                    title,
                });
                self.active_session_id = Some(session_id);
                ConnectionEventEffect::None
            }
            AgentEvent::SessionClosed { session_id } => {
                self.remove_session(&session_id);
                ConnectionEventEffect::None
            }
            AgentEvent::SessionsListed {
                sessions,
                next_cursor,
                append,
            } => {
                self.session_list
                    .apply_listed(sessions, next_cursor, append);
                ConnectionEventEffect::None
            }
            AgentEvent::SessionDeleted { session_id } => {
                self.session_list.remove(&session_id);
                self.remove_session(&session_id);
                ConnectionEventEffect::None
            }
            AgentEvent::SessionArchived {
                session_id,
                archived,
            } => {
                self.session_list.set_archived(&session_id, archived);
                // The worker has closed it.
                if archived {
                    self.remove_session(&session_id);
                }
                ConnectionEventEffect::None
            }
            AgentEvent::AgentStderr(line) => {
                push_bounded_tail(&mut self.stderr_tail, &line, STDERR_TAIL_LINES);
                ConnectionEventEffect::None
            }
            AgentEvent::SessionEvent { session_id, event } => {
                self.apply_session_event(Some(session_id), *event)
            }
            other => {
                let sid = self.active_session_id.clone();
                self.apply_session_event(sid, other)
            }
        }
    }

    /// The connection the sessions ran on is gone.
    fn abort_turns(&mut self) {
        for thread in self
            .sessions
            .values_mut()
            .chain(std::iter::once(&mut self.fallback_thread))
        {
            thread.abort_turn();
        }
    }

    /// Forget an open session; another open one becomes active if it was the active one.
    fn remove_session(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
        if self.active_session_id.as_deref() == Some(session_id) {
            self.active_session_id = self.sessions.keys().next().cloned();
        }
    }

    fn apply_session_event(
        &mut self,
        session_id: Option<String>,
        event: AgentEvent,
    ) -> ConnectionEventEffect {
        let caps = self.capabilities.clone();
        let thread = if let Some(sid) = session_id.as_deref() {
            let t = self.sessions.entry(sid.to_string()).or_default();
            if t.session_id().is_none() {
                t.set_capabilities(caps);
                t.set_session_id(Some(sid.to_string()));
            }
            t
        } else {
            &mut self.fallback_thread
        };

        let was_running = thread.is_running();
        let effect = match &event {
            AgentEvent::PermissionRequested(req) => ConnectionEventEffect::PermissionRequested {
                session_id: session_id.clone(),
                request_id: req.request_id,
            },
            AgentEvent::ElicitationRequested(req) => ConnectionEventEffect::ElicitationRequested {
                session_id: session_id.clone(),
                request_id: req.request_id,
            },
            AgentEvent::SessionState(SessionActivity::Idle { .. }) if was_running => {
                ConnectionEventEffect::TurnFinished {
                    session_id: session_id.clone(),
                }
            }
            _ => ConnectionEventEffect::None,
        };

        if let AgentEvent::Error(msg) = &event {
            self.last_error = Some(msg.clone());
        }
        thread.apply_event(&event);
        effect
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent::{
        FieldPatch, PendingPermission, PermissionCommand, PermissionOptionUi,
    };

    #[test]
    fn bounded_tail_evicts_oldest_lines() {
        let mut tail = VecDeque::new();
        for i in 0..5 {
            push_bounded_tail(&mut tail, &format!("line-{i}"), 3);
        }
        let items: Vec<&str> = tail.iter().map(String::as_str).collect();
        assert_eq!(items, vec!["line-2", "line-3", "line-4"]);
    }

    #[test]
    fn prompt_summary_truncates_on_char_boundaries() {
        let short = "hello world";
        assert_eq!(truncate_prompt_summary(short), short);

        let long = "🦀".repeat(70);
        let summary = truncate_prompt_summary(&long);
        assert_eq!(summary.chars().count(), 60);
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn find_delegation_connection_matches_id_profile_name_and_respects_status() {
        let candidates = [
            DelegationTargetCandidate {
                id: 1,
                active_profile_id: Some("claude-acp"),
                display_name: "Claude Code",
                label: "Agent 1",
                is_connected: true,
                is_connecting: false,
                delegated: false,
            },
            DelegationTargetCandidate {
                id: 2,
                active_profile_id: Some("codex"),
                display_name: "Codex",
                label: "Agent 2",
                is_connected: false,
                is_connecting: true,
                delegated: false,
            },
            DelegationTargetCandidate {
                id: 3,
                active_profile_id: Some("reviewer"),
                display_name: "Reviewer",
                label: "Delegated Reviewer",
                is_connected: false,
                is_connecting: true,
                delegated: true,
            },
        ];

        assert_eq!(find_delegation_connection("2", &candidates), Some(2));
        assert_eq!(
            find_delegation_connection("claude-acp", &candidates),
            Some(1)
        );
        assert_eq!(
            find_delegation_connection("claude code", &candidates),
            Some(1)
        );
        // Non-delegated connecting connection is skipped for name matches.
        assert_eq!(find_delegation_connection("codex", &candidates), None);
        // Delegated connecting connection IS matched so follow-ups queue on it.
        assert_eq!(find_delegation_connection("reviewer", &candidates), Some(3));
    }

    #[test]
    fn headless_connection_tracks_sessions_streaming_and_permissions() {
        let (tx, rx) = async_channel::unbounded();
        let mut conn = HeadlessConnection::new(1, "Test Agent", PathBuf::from("/repo"), tx);

        let eff = conn.apply_event(AgentEvent::Connected {
            agent_name: "DemoAgent".into(),
            agent_version: Some("1.0".into()),
            session_id: "sess-1".into(),
            capabilities: SessionCapabilitiesInfo::default(),
            config_options: Vec::new(),
            available_commands: Vec::new(),
            auth_methods: Vec::new(),
        });
        assert_eq!(
            eff,
            ConnectionEventEffect::Connected {
                session_id: "sess-1".into()
            }
        );
        assert!(conn.is_connected());
        assert_eq!(conn.display_name(), "DemoAgent");

        conn.prompt(None, "Say hi", Vec::new(), Vec::new());
        assert!(matches!(
            rx.try_recv().unwrap(),
            AgentRequest::Prompt {
                session_id: Some(ref sid),
                ref content,
                ..
            } if sid == "sess-1" && content == "Say hi"
        ));

        let effects = conn.apply_events([
            AgentEvent::SessionEvent {
                session_id: "sess-1".into(),
                event: Box::new(AgentEvent::SessionState(SessionActivity::Running)),
            },
            AgentEvent::SessionEvent {
                session_id: "sess-1".into(),
                event: Box::new(AgentEvent::PermissionRequested(PendingPermission {
                    request_id: 42,
                    title: "Run command".into(),
                    description: None,
                    options: vec![PermissionOptionUi {
                        option_id: "allow".into(),
                        name: "Allow".into(),
                        is_allow: true,
                    }],
                    tool_call_id: None,
                    command: Some(PermissionCommand {
                        command: "echo hi".into(),
                        cwd: None,
                    }),
                })),
            },
            AgentEvent::SessionEvent {
                session_id: "sess-1".into(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "m1".into(),
                    text: "Hello!".into(),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: "sess-1".into(),
                event: Box::new(AgentEvent::AgentMessagePatch {
                    message_id: "m1".into(),
                    content: FieldPatch::Set("Hello!".into()),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: "sess-1".into(),
                event: Box::new(AgentEvent::SessionState(SessionActivity::Idle {
                    stop_reason: None,
                })),
            },
        ]);

        assert_eq!(
            effects,
            vec![
                ConnectionEventEffect::PermissionRequested {
                    session_id: Some("sess-1".into()),
                    request_id: 42,
                },
                ConnectionEventEffect::TurnFinished {
                    session_id: Some("sess-1".into()),
                },
            ]
        );
        assert_eq!(conn.active_thread().entries().len(), 2);
        assert_eq!(conn.active_thread().pending_permissions().len(), 1);

        conn.respond_permission(42, PermissionDecision::Selected("allow".into()));
        assert!(conn.active_thread().pending_permissions().is_empty());
    }

    #[test]
    fn a_disconnect_ends_the_turns_and_requests_of_all_sessions() {
        let (tx, _rx) = async_channel::unbounded();
        let mut conn = HeadlessConnection::new(1, "Test Agent", PathBuf::from("/repo"), tx);
        for id in ["s1", "s2"] {
            conn.apply_events([
                AgentEvent::SessionCreated {
                    session_id: id.into(),
                    cwd: None,
                    config_options: Vec::new(),
                    available_commands: Vec::new(),
                    delegation_id: None,
                },
                AgentEvent::SessionEvent {
                    session_id: id.into(),
                    event: Box::new(AgentEvent::SessionState(SessionActivity::Running)),
                },
                AgentEvent::SessionEvent {
                    session_id: id.into(),
                    event: Box::new(AgentEvent::PermissionRequested(PendingPermission {
                        request_id: 1,
                        title: "Run command".into(),
                        description: None,
                        options: Vec::new(),
                        tool_call_id: None,
                        command: None,
                    })),
                },
            ]);
        }

        conn.apply_events([
            AgentEvent::Error("exited".into()),
            AgentEvent::Disconnected { reason: None },
        ]);
        for id in ["s1", "s2"] {
            assert!(!conn.sessions[id].is_running(), "{id}");
            assert!(conn.sessions[id].pending_permissions().is_empty(), "{id}");
        }
    }

    #[test]
    fn headless_connection_disconnect_resets_all_sessions_while_preserving_transcript() {
        let (tx, _rx) = async_channel::unbounded();
        let mut conn = HeadlessConnection::new(1, "Agent", PathBuf::from("/tmp"), tx);
        conn.apply_event(AgentEvent::Connected {
            agent_name: "Demo".into(),
            agent_version: None,
            session_id: "s1".into(),
            capabilities: SessionCapabilitiesInfo::default(),
            config_options: Vec::new(),
            available_commands: Vec::new(),
            auth_methods: Vec::new(),
        });
        conn.apply_event(AgentEvent::SessionCreated {
            session_id: "s2".into(),
            cwd: None,
            config_options: Vec::new(),
            available_commands: Vec::new(),
            delegation_id: None,
        });

        for (sid, req_id) in [("s1", 1), ("s2", 2)] {
            conn.apply_event(AgentEvent::SessionEvent {
                session_id: sid.into(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: format!("m-{sid}"),
                    text: format!("msg in {sid}"),
                }),
            });
            conn.apply_event(AgentEvent::SessionEvent {
                session_id: sid.into(),
                event: Box::new(AgentEvent::SessionState(SessionActivity::Running)),
            });
            conn.apply_event(AgentEvent::SessionEvent {
                session_id: sid.into(),
                event: Box::new(AgentEvent::PermissionRequested(PendingPermission {
                    request_id: req_id,
                    title: "Approve?".into(),
                    description: None,
                    options: vec![PermissionOptionUi {
                        option_id: "allow".into(),
                        name: "Allow".into(),
                        is_allow: true,
                    }],
                    tool_call_id: None,
                    command: None,
                })),
            });
        }

        conn.apply_event(AgentEvent::Disconnected {
            reason: Some("crashed".into()),
        });

        for sid in ["s1", "s2"] {
            let thread = &conn.sessions[sid];
            assert!(!thread.is_running(), "{sid} must be idle after disconnect");
            assert!(
                thread.pending_permissions().is_empty(),
                "{sid} must clear pending permissions on disconnect"
            );
            assert_eq!(
                thread.session_id(),
                Some(sid),
                "{sid} must preserve its session_id"
            );
            assert_eq!(
                thread.entries().len(),
                1,
                "{sid} must preserve its transcript entries"
            );
        }
    }

    #[test]
    fn connecting_anew_withdraws_the_open_requests_of_all_sessions() {
        let (tx, _rx) = async_channel::unbounded();
        let mut conn = HeadlessConnection::new(1, "Test Agent", PathBuf::from("/repo"), tx);
        for id in ["s1", "s2"] {
            conn.apply_event(AgentEvent::SessionEvent {
                session_id: id.into(),
                event: Box::new(AgentEvent::PermissionRequested(PendingPermission {
                    request_id: 1,
                    title: "Run command".into(),
                    description: None,
                    options: Vec::new(),
                    tool_call_id: None,
                    command: None,
                })),
            });
        }
        // `Connect` while connected: the worker does not report a disconnect.
        conn.apply_event(AgentEvent::Connecting {
            command: "agent".into(),
        });
        for id in ["s1", "s2"] {
            assert!(conn.sessions[id].pending_permissions().is_empty(), "{id}");
        }
    }
}
