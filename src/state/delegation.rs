//! Workspace MCP runtime sync, snapshot publishing, and cross-agent delegation (`ask_agent`).

use std::path::{Component, Path, PathBuf};

use agentpool_core::{
    delegation::{ConnectionId, DelegationPhase, PendingDelegation, extract_transcript_messages},
    services::{
        agent::{
            AgentRequest, AgentSource, ConnectionStatus, HookSetup, SessionSetupOptions,
            WorkspaceMcpTarget,
        },
        workspace_mcp::{
            DelegationOutcome, WorkspaceAgentProfileInfo, WorkspaceConnectionInfo,
            WorkspaceMcpAction, WorkspaceMcpHttpServer, WorkspaceSessionInfo,
            WorkspaceSessionTranscript, WorkspaceSnapshot,
        },
    },
    thread::DebugDirection,
    workspace::{
        DelegationTargetCandidate, connection_status_label, find_delegation_connection,
        truncate_prompt_summary,
    },
};
use async_channel::{Sender, unbounded};
use rune_kit::shell::DockAxis;

use super::{AppState, ConnectionState, PaneGroup, WorkspaceTab};

impl AppState {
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
            self.session_setup.workspace_mcp = Some(Box::new(WorkspaceMcpTarget {
                http_url: self
                    .workspace_mcp_http
                    .as_ref()
                    .map(|h| h.url().to_string()),
                http_bearer_token: self
                    .workspace_mcp_http
                    .as_ref()
                    .map(|h| h.bearer_token().to_string()),
            }));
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
                status: connection_status_label(&c.status).to_string(),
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

        let default_id = self.agent_profiles.default_profile().map(|p| p.id.clone());
        let agent_profiles = self
            .agent_profiles
            .enabled()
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

    pub(super) fn handle_workspace_mcp_action(&mut self, action: WorkspaceMcpAction) {
        match action {
            WorkspaceMcpAction::OpenFile { path, .. } => {
                self.open_file_in_viewer(path);
            }
            WorkspaceMcpAction::OpenSplitSession {
                connection_id,
                session_id,
            } => {
                let cid = connection_id.unwrap_or(self.active_connection_id);
                self.open_session_in_split(cid, session_id);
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
        let summary = truncate_prompt_summary(&content);
        conn.record_outgoing("session/prompt", summary);
        conn.send(AgentRequest::Prompt {
            session_id: target_sid,
            content,
            files,
            skills,
        });
    }

    /// The folder of a new connection is open to the Local tools of its agent, without a question
    /// for reading. So the agent that calls `ask_agent` may only name one inside `own_cwd` or the
    /// additional directories, which the user has chosen.
    pub(super) fn check_delegated_cwd(
        &self,
        cwd: Option<&Path>,
        own_cwd: &Path,
    ) -> Result<(), String> {
        let Some(cwd) = cwd else {
            return Ok(());
        };
        let cwd = match std::fs::canonicalize(cwd) {
            Ok(cwd) => cwd,
            // `new/../../..` leads somewhere as soon as somebody creates `new`.
            Err(_) if cwd.components().any(|c| c == Component::ParentDir) => {
                return Err("`cwd` does not exist here and must not contain `..`.".into());
            }
            // A folder that does not exist here is one of the agent's machine.
            Err(_) => return Ok(()),
        };
        let chosen = &self.session_setup.additional_directories;
        let inside = std::iter::once(own_cwd)
            .chain(chosen.iter().map(PathBuf::as_path))
            .filter_map(|dir| std::fs::canonicalize(dir).ok())
            .any(|dir| cwd.starts_with(dir));
        if inside {
            return Ok(());
        }
        Err(format!(
            "The target agent has Local tools, so `cwd` must lie inside `{}`.",
            own_cwd.display()
        ))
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
        let display_names: Vec<String> =
            self.connections.iter().map(|c| c.display_name()).collect();
        let candidates: Vec<DelegationTargetCandidate<'_>> = self
            .connections
            .iter()
            .zip(display_names.iter())
            .map(|(c, display_name)| DelegationTargetCandidate {
                id: c.id,
                active_profile_id: c.active_profile_id.as_deref(),
                display_name: display_name.as_str(),
                label: c.label.as_str(),
                is_connected: c.is_connected(),
                is_connecting: c.is_connecting(),
                delegated: c.delegated,
            })
            .collect();
        let existing_conn_id = find_delegation_connection(target_trimmed, &candidates);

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
                            cwd,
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
                self.start_delegated_prompt_on(
                    delegation_id,
                    conn_id,
                    sid,
                    prompt,
                    open_in_split,
                    reply_tx,
                );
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
            .enabled()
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

        let own_cwd = self.own_cwd();
        if profile.local_tools
            && let Err(err) = self.check_delegated_cwd(cwd.as_deref(), own_cwd)
        {
            let _ = reply_tx.try_send(Err(err));
            return;
        }
        let target_cwd = cwd.unwrap_or_else(|| own_cwd.to_path_buf());
        let mut delegated_setup = self.delegated_session_setup();
        let hooks = HookSetup::new(self.agent_profiles.path(), Some(&profile));
        delegated_setup.hooks = Some(Box::new(hooks));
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
        // Until the worker says so: another `ask_agent` call for this agent waits for it.
        connection.status = ConnectionStatus::Connecting(profile.name.clone());
        connection.last_connect_target = Some(launch_target.clone());
        connection.debug_log.push(
            DebugDirection::Incoming,
            "workspace-mcp",
            format!("ask_agent -> spawning profile `{}`", profile.name),
        );
        connection.send(AgentRequest::Connect {
            target: launch_target,
            cwd: target_cwd.clone(),
            setup: delegated_setup,
        });
        self.connections.push(connection);
        self.pending_delegations.insert(
            delegation_id,
            PendingDelegation {
                phase: DelegationPhase::WaitingForConnect {
                    connection_id: conn_id,
                    cwd: Some(target_cwd.clone()),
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
        open_in_split: bool,
        reply_tx: Sender<Result<DelegationOutcome, String>>,
    ) {
        if open_in_split {
            self.show_delegated_session(connection_id, &session_id);
        }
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
                    prompt_message_id: None,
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

    /// Show a delegated session next to the pane the user works in, which keeps the focus. All
    /// delegated sessions share one pane.
    fn show_delegated_session(&mut self, connection_id: ConnectionId, session_id: &str) {
        if self.is_session_visible_in_any_pane(connection_id, session_id) {
            return;
        }
        let focused = self.workspace.focused_pane;
        let maximized = self.workspace.layout.maximized().copied();
        let tab = WorkspaceTab::session(connection_id, Some(session_id.to_string()), None);
        let shared = self.workspace.layout.panes().into_iter().copied();
        let shared = shared.filter(|&pane| pane != focused).find(|&pane| {
            let shown = self.workspace.pane(pane).and_then(PaneGroup::active_tab);
            matches!(shown, Some(WorkspaceTab::Session { connection_id, session_id: Some(sid), .. })
                if self.is_delegated_session(*connection_id, sid))
        });
        match shared {
            Some(pane) => {
                self.workspace.open_tab_in_pane(pane, tab);
            }
            None => {
                self.workspace
                    .split_pane(focused, DockAxis::Horizontal, tab);
            }
        }
        if let Some(pane) = maximized {
            self.workspace.layout.maximize(pane);
        }
        self.focus_pane(focused);
    }

    fn is_delegated_session(&self, connection_id: ConnectionId, session_id: &str) -> bool {
        self.connections.iter().any(|c| {
            c.id == connection_id && (c.delegated || c.delegated_sessions.contains(session_id))
        })
    }

    pub(super) fn on_delegation_connected(
        &mut self,
        connection_id: ConnectionId,
        session_id: &str,
    ) {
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

        let opened_in = self.connections.iter().find(|c| c.id == connection_id);
        let opened_in = opened_in.map(|c| c.cwd.clone());
        let mut first_session = Some(session_id.to_string());
        for delegation_id in waiting {
            let Some(pending) = self.pending_delegations.remove(&delegation_id) else {
                continue;
            };
            let DelegationPhase::WaitingForConnect {
                cwd,
                prompt,
                open_in_split,
                ..
            } = pending.phase
            else {
                continue;
            };
            if (cwd.is_none() || cwd == opened_in)
                && let Some(session_id) = first_session.take()
            {
                self.start_delegated_prompt_on(
                    delegation_id,
                    connection_id,
                    session_id,
                    prompt,
                    open_in_split,
                    pending.reply_tx,
                );
                continue;
            }
            let setup = self.delegated_session_setup();
            if let Some(conn) = self.connection_mut(connection_id) {
                conn.send(AgentRequest::NewSession {
                    cwd,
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

    pub(super) fn on_delegation_session_ready(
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
        if let DelegationPhase::WaitingForNewSession {
            prompt,
            open_in_split,
            ..
        } = pending.phase
        {
            self.start_delegated_prompt_on(
                delegation_id,
                connection_id,
                session_id.to_string(),
                prompt,
                open_in_split,
                pending.reply_tx,
            );
        }
    }

    /// The agent has refused a prompt. Once it has accepted the delegated one, it was another.
    pub(super) fn on_delegation_prompt_rejected(
        &mut self,
        connection_id: ConnectionId,
        session_id: &str,
        error: &str,
    ) {
        self.fail_delegations(error, |phase| {
            matches!(phase, DelegationPhase::Running {
                connection_id: cid,
                session_id: sid,
                prompt_message_id: None,
                ..
            } if *cid == connection_id && sid == session_id)
        });
    }

    /// The session is closed: its turn will not end any more.
    pub(super) fn on_delegation_session_closed(
        &mut self,
        connection_id: ConnectionId,
        session_id: &str,
    ) {
        self.fail_delegations("The delegated session was closed.", |phase| {
            matches!(phase, DelegationPhase::Running { connection_id: cid, session_id: sid, .. }
                if *cid == connection_id && sid == session_id)
        });
    }

    fn fail_delegations(&mut self, reason: &str, failed: impl Fn(&DelegationPhase) -> bool) {
        self.pending_delegations.retain(|_, pending| {
            let failed = failed(&pending.phase);
            if failed {
                let _ = pending.reply_tx.try_send(Err(reason.to_string()));
            }
            !failed
        });
    }

    pub(super) fn on_delegation_session_failed(&mut self, delegation_id: u64, error: &str) {
        if let Some(pending) = self.pending_delegations.remove(&delegation_id) {
            let _ = pending.reply_tx.try_send(Err(error.to_string()));
        }
    }

    pub(super) fn on_delegation_connection_failed(
        &mut self,
        connection_id: ConnectionId,
        reason: &str,
    ) {
        self.fail_delegations(reason, |phase| {
            let cid = match phase {
                DelegationPhase::WaitingForConnect { connection_id, .. }
                | DelegationPhase::WaitingForNewSession { connection_id, .. }
                | DelegationPhase::Running { connection_id, .. } => *connection_id,
            };
            cid == connection_id
        });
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
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::{AgentEvent, AgentProfile, SessionActivity};
    use async_channel::Receiver;

    use super::*;
    use crate::demo;

    type Reply = Receiver<Result<DelegationOutcome, String>>;

    fn app() -> AppState {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let settings = s.settings_store.settings_mut();
        settings.workspace_mcp_allow_delegation = true;
        s
    }

    fn ask(s: &mut AppState, id: u64, target: &str, cwd: Option<&str>, in_split: bool) -> Reply {
        let (reply_tx, reply) = unbounded();
        let cwd = cwd.map(PathBuf::from);
        let (target, prompt) = (target.to_string(), format!("task {id}"));
        s.handle_mcp_ask_agent(id, target, prompt, cwd, None, in_split, reply_tx);
        reply
    }

    fn on(session_id: &str, event: AgentEvent) -> AgentEvent {
        AgentEvent::SessionEvent {
            session_id: session_id.into(),
            event: Box::new(event),
        }
    }

    /// The agent on connection 1 has opened `session_id` for delegation `id`.
    fn opened(s: &mut AppState, id: u64, session_id: &str) {
        let created = AgentEvent::SessionCreated {
            session_id: session_id.into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: Some(id),
        };
        s.handle_agent_events_for(1, vec![created]);
    }

    fn rejected() -> AgentEvent {
        AgentEvent::PromptRejected {
            error: "Prompt rejected: no credit left".into(),
            idempotency_key: "key".into(),
            fallback_content: "task".into(),
            raw_blocks: vec![],
        }
    }

    #[test]
    fn a_refused_prompt_is_the_answer_of_a_delegation() {
        let mut s = app();
        let (first, second) = (
            ask(&mut s, 1, "1", None, false),
            ask(&mut s, 2, "1", None, false),
        );
        opened(&mut s, 1, "task-1");
        opened(&mut s, 2, "task-2");
        s.handle_agent_events_for(1, vec![on("task-1", rejected())]);
        let error = first.try_recv().unwrap().unwrap_err();
        assert_eq!(error, "Prompt rejected: no credit left");
        assert!(second.try_recv().is_err(), "the other one goes on");

        // The agent works on the task and refuses a message the user has sent in between.
        let accepted = AgentEvent::PromptAccepted {
            message_id: "m-1".into(),
        };
        s.handle_agent_events_for(1, vec![on("task-2", accepted), on("task-2", rejected())]);
        assert!(second.try_recv().is_err());
        assert_eq!(s.pending_delegations.len(), 1);
    }

    #[test]
    fn closing_the_session_or_connection_ends_its_delegations() {
        let ways: [fn(&mut AppState); 3] = [
            |s| {
                let session_id = "task-1".into();
                s.handle_agent_events_for(1, vec![AgentEvent::SessionClosed { session_id }]);
            },
            |s| s.close_session("task-1"),
            |s| s.close_connection(1),
        ];
        for close in ways {
            let mut s = app();
            s.switch_connection(1);
            let reply = ask(&mut s, 1, "1", None, false);
            opened(&mut s, 1, "task-1");
            assert!(reply.try_recv().is_err());
            close(&mut s);
            assert!(reply.try_recv().unwrap().is_err());
            assert!(s.pending_delegations.is_empty());
        }
    }

    #[test]
    fn delegated_sessions_are_shown_next_to_the_pane_in_use() {
        let mut s = app();
        let own = s.workspace.focused_pane;
        let session = s.active_connection().active_session_id.clone();

        ask(&mut s, 1, "1", None, false);
        opened(&mut s, 1, "hidden");
        assert_eq!(s.workspace.pane_count(), 1);

        for (id, session_id) in [(2, "task-2"), (3, "task-3")] {
            ask(&mut s, id, "1", None, true);
            opened(&mut s, id, session_id);
            // The next one becomes a tab next to the one before.
            assert_eq!(s.workspace.pane_count(), 2);
            assert!(s.is_session_visible_in_any_pane(1, session_id));
        }
        assert_eq!(s.workspace.focused_pane, own);
        assert_eq!(s.active_connection().active_session_id, session);
        assert_eq!(s.focused_pane_target().session_id, session);
    }

    #[test]
    fn tasks_for_an_agent_that_is_starting_wait_for_it() {
        let mut s = app();
        s.agent_profiles.upsert(AgentProfile {
            id: "helper".into(),
            name: "Helper".into(),
            icon_path: None,
            source: AgentSource::Remote {
                url: "ws://127.0.0.1:1".into(),
                bearer_token: None,
                headers: Default::default(),
            },
            default_config_options: Default::default(),
            meta: None,
            local_tools: false,
            local_tools_trust_agent: false,
            disabled: false,
            permissions: Default::default(),
            secret_keys: Vec::new(),
            bearer_token_in_keyring: false,
        });
        let before = s.connections.len();
        let mut replies = vec![ask(&mut s, 1, "helper", None, false)];
        let (tx, sent) = unbounded();
        s.connections.last_mut().unwrap().request_tx = tx;
        replies.push(ask(&mut s, 2, "Helper", None, false));
        replies.push(ask(&mut s, 3, "helper", Some("/other/folder"), false));
        assert_eq!(s.connections.len(), before + 1);

        let id = s.connections.last().unwrap().id;
        let connected = AgentEvent::Connected {
            agent_name: "Helper".into(),
            agent_version: None,
            session_id: "first".into(),
            capabilities: Default::default(),
            config_options: vec![],
            available_commands: vec![],
            auth_methods: vec![],
        };
        s.handle_agent_events_for(id, vec![connected]);
        let (mut prompts, mut folders) = (Vec::new(), Vec::new());
        while let Ok(request) = sent.try_recv() {
            match request {
                AgentRequest::Prompt { content, .. } => prompts.push(content),
                AgentRequest::NewSession { cwd, .. } => folders.push(cwd),
                _ => {}
            }
        }
        assert_eq!(prompts, ["task 1"]);
        assert_eq!(folders, [None, Some(PathBuf::from("/other/folder"))]);

        let idle = SessionActivity::Idle { stop_reason: None };
        s.handle_agent_events_for(id, vec![on("first", AgentEvent::SessionState(idle))]);
        assert_eq!(replies[0].try_recv().unwrap().unwrap().session_id, "first");
        assert!(replies[1].try_recv().is_err() && replies[2].try_recv().is_err());
    }
}
