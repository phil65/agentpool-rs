//! Workspace MCP runtime sync, snapshot publishing, and cross-agent delegation (`ask_agent`).

use std::path::{Component, Path, PathBuf};

use agentpool_core::{
    delegation::{ConnectionId, DelegationPhase, PendingDelegation, extract_transcript_messages},
    services::{
        agent::{AgentRequest, AgentSource, SessionSetupOptions, WorkspaceMcpTarget},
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

use super::{AppState, ConnectionState};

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

        let own_cwd = self.own_cwd();
        if profile.local_tools
            && let Err(err) = self.check_delegated_cwd(cwd.as_deref(), own_cwd)
        {
            let _ = reply_tx.try_send(Err(err));
            return;
        }
        let target_cwd = cwd.unwrap_or_else(|| own_cwd.to_path_buf());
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
}
