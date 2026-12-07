//! Cross-agent delegation & transcript inspection engine for the built-in
//! `agentpool-workspace` MCP server (Phase 2).
//!
//! Enforces a strict **depth = 1 recursion guard**: every connection or session
//! created for a delegated `ask_agent` call explicitly strips `workspace_mcp`
//! (`setup.workspace_mcp = None`, worker `workspace_mcp = None`), and an explicit
//! `session_id` target is only accepted for such delegated sessions, so a delegated
//! agent never has `ask_agent` itself and A -> B -> C chains are impossible.
//!
//! Sessions opened for a delegation are correlated by `delegation_id`, echoed back by
//! the worker on `SessionCreated` / `DelegatedSessionFailed`, so a session the user
//! creates on the same connection at the same time is never mistaken for it.

use std::path::PathBuf;

use async_channel::{Sender, unbounded};
use gpui_kit::{AppContext as _, Context, Window};

use super::{ChatAI, ConnectionId, OpenSession};
use crate::{
    handler::{handle_incoming, handle_outgoing_with_workspace_mcp},
    services::{
        agent::{AgentEvent, AgentRequest, SessionSetupOptions},
        workspace_mcp::{
            DelegationOutcome, WorkspaceSessionTranscript, WorkspaceTranscriptMessage,
        },
    },
    thread::{AssistantChunk, DebugLog, SessionListState, ThreadEntry},
};

/// State machine for one in-flight `ask_agent` delegation.
pub(crate) struct PendingDelegation {
    pub(crate) phase: DelegationPhase,
    pub(crate) reply_tx: Sender<Result<DelegationOutcome, String>>,
}

pub(crate) enum DelegationPhase {
    /// Waiting for a newly spawned connection to emit `Connected`.
    WaitingForConnect {
        connection_id: ConnectionId,
        prompt: String,
        open_in_split: bool,
    },
    /// Waiting for `SessionChanged` after requesting `NewSession` on an existing connection.
    WaitingForNewSession {
        connection_id: ConnectionId,
        prompt: String,
        open_in_split: bool,
    },
    /// Prompt has been dispatched to `(connection_id, session_id)`; awaiting `Idle`.
    Running {
        connection_id: ConnectionId,
        session_id: String,
        entries_before: usize,
    },
}

/// Whether `entry` always opens a new message in [`extract_transcript_messages`] (tool calls
/// may instead attach to the preceding assistant message).
fn starts_transcript_message(entry: &ThreadEntry) -> bool {
    match entry {
        ThreadEntry::User(_) | ThreadEntry::Error(_) | ThreadEntry::Notice(_) => true,
        ThreadEntry::Assistant(msg) => msg.chunks.iter().any(|chunk| {
            matches!(chunk, AssistantChunk::Text { content, .. }
                if !content.as_arc_str().trim().is_empty())
        }),
        ThreadEntry::ToolCall(_) | ThreadEntry::SessionMessage(_) | ThreadEntry::Compaction(_) => {
            false
        }
    }
}

/// Extract the last `max_messages` structured messages from an `AcpThread` entry slice.
///
/// Starts at the `max_messages`-th message-opening entry from the end, so a long session is
/// not copied in full just to keep its tail.
pub(crate) fn extract_transcript_messages(
    entries: &[ThreadEntry],
    max_messages: usize,
) -> Vec<WorkspaceTranscriptMessage> {
    if max_messages == 0 {
        return Vec::new();
    }
    let start = entries
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, entry)| starts_transcript_message(entry))
        .nth(max_messages - 1)
        .map_or(0, |(ix, _)| ix);
    let mut messages: Vec<WorkspaceTranscriptMessage> = Vec::new();
    for entry in &entries[start..] {
        match entry {
            ThreadEntry::User(user) => {
                messages.push(WorkspaceTranscriptMessage {
                    role: "user".into(),
                    text: user.content.as_arc_str().to_string(),
                    tool_calls: Vec::new(),
                });
            }
            ThreadEntry::Assistant(msg) => {
                let text = collect_assistant_text(&msg.chunks);
                if !text.is_empty() {
                    messages.push(WorkspaceTranscriptMessage {
                        role: "assistant".into(),
                        text,
                        tool_calls: Vec::new(),
                    });
                }
            }
            ThreadEntry::ToolCall(tc) => {
                let label = format!("{} [{}]", tc.title, tc.status);
                if let Some(last) = messages.last_mut()
                    && last.role == "assistant"
                {
                    last.tool_calls.push(label);
                } else {
                    messages.push(WorkspaceTranscriptMessage {
                        role: "assistant".into(),
                        text: String::new(),
                        tool_calls: vec![label],
                    });
                }
            }
            ThreadEntry::Error(err) => {
                messages.push(WorkspaceTranscriptMessage {
                    role: "error".into(),
                    text: err.content.as_arc_str().to_string(),
                    tool_calls: Vec::new(),
                });
            }
            ThreadEntry::Notice(notice) => {
                messages.push(WorkspaceTranscriptMessage {
                    role: "system".into(),
                    text: notice.content.as_arc_str().to_string(),
                    tool_calls: Vec::new(),
                });
            }
            ThreadEntry::SessionMessage(_) | ThreadEntry::Compaction(_) => {}
        }
    }
    if messages.len() > max_messages {
        let start = messages.len() - max_messages;
        messages.drain(..start);
    }
    messages
}

/// Extract assistant text, tool calls, and optional error produced after `entries_before`.
pub(crate) fn extract_turn_outcome(
    entries: &[ThreadEntry],
    entries_before: usize,
) -> (String, Vec<String>, Option<String>) {
    let slice = entries.get(entries_before..).unwrap_or(&[]);
    let mut text_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<String> = Vec::new();
    let mut last_error: Option<String> = None;

    for entry in slice {
        match entry {
            ThreadEntry::Assistant(msg) => {
                let text = collect_assistant_text(&msg.chunks);
                if !text.is_empty() {
                    text_parts.push(text);
                }
            }
            ThreadEntry::ToolCall(tc) => {
                tool_calls.push(format!("{} [{}]", tc.title, tc.status));
            }
            ThreadEntry::Error(err) => {
                last_error = Some(err.content.as_arc_str().to_string());
            }
            _ => {}
        }
    }

    (text_parts.join("\n\n"), tool_calls, last_error)
}

fn collect_assistant_text(chunks: &[AssistantChunk]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        if let AssistantChunk::Text { content, .. } = chunk {
            out.push_str(&content.as_arc_str());
        }
    }
    out.trim().to_string()
}

impl ChatAI {
    /// Build a [`SessionSetupOptions`] clone with `workspace_mcp` stripped (depth = 1 guard).
    fn delegated_session_setup(&self) -> SessionSetupOptions {
        let mut setup = self.session_setup.clone();
        setup.workspace_mcp = None;
        setup
    }

    /// Serve the `read_session` MCP tool from live `AcpThread` state.
    pub(crate) fn handle_mcp_read_session(
        &self,
        connection_id: Option<ConnectionId>,
        session_id: String,
        max_messages: usize,
        reply_tx: Sender<Result<WorkspaceSessionTranscript, String>>,
        cx: &Context<Self>,
    ) {
        let found = self.connections.iter().find_map(|conn| {
            if connection_id.is_some_and(|cid| cid != conn.id) {
                return None;
            }
            if let Some(session) = conn.open_sessions.get(&session_id) {
                return Some((conn, session));
            }
            if conn.active_session_id.as_deref() == Some(session_id.as_str()) {
                return Some((conn, &conn.fallback_session));
            }
            None
        });

        let Some((conn, session)) = found else {
            let _ = reply_tx.try_send(Err(format!(
                "Open session `{session_id}` was not found in the workspace (resume it first to inspect its transcript)."
            )));
            return;
        };

        let thread = session.thread.read(cx);
        let entries = thread.entries();
        let title = conn
            .session_list
            .sessions()
            .iter()
            .find(|s| s.session_id == session_id)
            .map(|s| s.display_title())
            .unwrap_or_else(|| session_id.clone());

        let transcript = WorkspaceSessionTranscript {
            connection_id: conn.id,
            session_id,
            title,
            is_running: thread.is_running(),
            total_entries: entries.len(),
            messages: extract_transcript_messages(entries, max_messages),
        };
        let _ = reply_tx.try_send(Ok(transcript));
    }

    /// Serve the `ask_agent` MCP tool by targeting an existing connection or spawning a saved profile.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_mcp_ask_agent(
        &mut self,
        delegation_id: u64,
        target: String,
        prompt: String,
        cwd: Option<PathBuf>,
        requested_session_id: Option<String>,
        open_in_split: bool,
        reply_tx: Sender<Result<DelegationOutcome, String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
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

        // 1. Try resolving `target` to an existing connection (by numeric ID, profile ID, or name).
        let target_trimmed = target.trim();
        let existing_conn_id = if let Ok(id) = target_trimmed.parse::<ConnectionId>() {
            self.connection_by_id(id).map(|c| c.id)
        } else {
            self.connections
                .iter()
                .find(|c| {
                    // A delegated connection that is still starting is reused (queued until
                    // `Connected`) instead of spawning a duplicate agent process.
                    (c.is_connected() || (c.delegated && c.is_connecting()))
                        && (c.active_profile_id.as_deref() == Some(target_trimmed)
                            || c.display_name().eq_ignore_ascii_case(target_trimmed)
                            || c.label.eq_ignore_ascii_case(target_trimmed))
                })
                .map(|c| c.id)
        };

        if let Some(conn_id) = existing_conn_id {
            let Some(conn) = self.connection_by_id(conn_id) else {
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

            conn.record_incoming(
                "workspace-mcp",
                format!("ask_agent -> conn {conn_id} ({} chars)", prompt.len()),
                cx,
            );

            // If caller specified an existing open session_id, dispatch directly to it.
            if let Some(sid) = requested_session_id {
                let Some(session) = conn.open_sessions.get(&sid) else {
                    let _ = reply_tx.try_send(Err(format!(
                        "Session `{sid}` is not open on connection {conn_id}."
                    )));
                    return;
                };
                // Depth = 1 guard: a user session may carry the workspace MCP server (and
                // with it `ask_agent`), so only sessions opened for a delegation qualify.
                if !conn.delegated && !conn.delegated_sessions.contains(&sid) {
                    let _ = reply_tx.try_send(Err(format!(
                        "Session `{sid}` on connection {conn_id} was not opened by `ask_agent`; \
                         omit `session_id` to start a fresh delegated session."
                    )));
                    return;
                }
                if session.thread.read(cx).is_running() {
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
                    window,
                    cx,
                );
                return;
            }

            // Otherwise open a fresh isolated session on that connection (with workspace_mcp = None!).
            let delegated_setup = self.delegated_session_setup();
            let target_cwd = cwd.unwrap_or_else(|| conn.cwd.clone());
            let send_res = conn.send(AgentRequest::NewSession {
                cwd: Some(target_cwd),
                setup: delegated_setup,
                delegation_id: Some(delegation_id),
            });
            match send_res {
                Ok(()) => {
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
                }
                Err(err) => {
                    let _ = reply_tx.try_send(Err(format!("Failed to request new session: {err}")));
                }
            }
            cx.notify();
            return;
        }

        // 2. Try resolving `target` to a saved AgentProfile and spawn a fresh depth=1 connection.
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

        // Spawn a background connection WITHOUT workspace_mcp (strict depth=1 recursion guard)
        // and WITHOUT stealing the user's active connection tab focus.
        let (event_tx, event_rx) = unbounded::<AgentEvent>();
        let (request_tx, request_rx) = unbounded::<AgentRequest>();
        cx.background_executor()
            .spawn(handle_outgoing_with_workspace_mcp(
                request_rx, event_tx, None,
            ))
            .detach();

        let conn_id = self.next_connection_id;
        self.next_connection_id += 1;

        let incoming_task = cx.spawn_in(window, async move |this, cx| {
            handle_incoming(this, conn_id, event_rx, cx).await;
        });
        let debug_log = cx.new(|_cx| DebugLog::default());
        let mut session_list = SessionListState::default();
        session_list.set_show_archived(self.settings_store.settings().show_archived_sessions);
        let fallback_session = OpenSession::new(conn_id, None, None, window, cx);

        let mut connection = super::AgentConnection::new(
            conn_id,
            profile.name.clone(),
            target_cwd.clone(),
            request_tx,
            session_list,
            fallback_session,
            debug_log,
            incoming_task,
        );
        connection.active_profile_id = Some(profile.id.clone());
        connection.delegated = true;
        connection.last_connect_target = Some(launch_target.clone());
        connection.record_incoming(
            "workspace-mcp",
            format!("ask_agent -> spawning profile `{}`", profile.name),
            cx,
        );
        let send_res = connection.send(AgentRequest::Connect {
            target: launch_target,
            cwd: target_cwd,
            setup: delegated_setup,
        });
        self.connections.push(connection);
        self.sync_workspace_mcp_snapshot();

        if let Err(err) = send_res {
            let _ = reply_tx.try_send(Err(format!(
                "Failed to launch delegated agent `{}`: {err}",
                profile.name
            )));
            cx.notify();
            return;
        }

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
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn start_delegated_prompt_on(
        &mut self,
        delegation_id: u64,
        connection_id: ConnectionId,
        session_id: String,
        prompt: String,
        open_in_split: bool,
        reply_tx: Sender<Result<DelegationOutcome, String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries_before = self
            .connection_by_id(connection_id)
            .and_then(|c| c.open_sessions.get(&session_id))
            .map(|s| s.thread.read(cx).entries().len())
            .unwrap_or(0);

        if open_in_split {
            self.open_session_in_split(connection_id, session_id.clone(), None, window, cx);
        }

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

        self.dispatch_prompt_for_session_on(
            connection_id,
            Some(session_id),
            prompt,
            Vec::new(),
            Vec::new(),
            cx,
        );
    }

    /// Hook called when `connection_id` emits `AgentEvent::Connected`.
    ///
    /// The oldest delegation waiting on this connection takes its initial session; any
    /// others queued while it was starting each get a fresh delegated session.
    pub(crate) fn on_delegation_connected(
        &mut self,
        connection_id: ConnectionId,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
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
                    open_in_split,
                    pending.reply_tx,
                    window,
                    cx,
                );
                continue;
            }
            let setup = self.delegated_session_setup();
            let send_res = self.connection_by_id(connection_id).map(|conn| {
                conn.send(AgentRequest::NewSession {
                    cwd: None,
                    setup,
                    delegation_id: Some(delegation_id),
                })
            });
            match send_res {
                Some(Ok(())) => {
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
                }
                Some(Err(err)) => {
                    let _ = pending
                        .reply_tx
                        .try_send(Err(format!("Failed to request new session: {err}")));
                }
                None => {
                    let _ = pending
                        .reply_tx
                        .try_send(Err("Target connection closed.".into()));
                }
            }
        }
    }

    /// Hook called when `connection_id` emits `AgentEvent::SessionCreated` tagged with
    /// `delegation_id` (the `NewSession` request this delegation sent).
    pub(crate) fn on_delegation_session_ready(
        &mut self,
        delegation_id: u64,
        connection_id: ConnectionId,
        session_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(conn) = self.connection_by_id_mut(connection_id) {
            conn.delegated_sessions.insert(session_id.to_string());
        }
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
            // Timed out or cancelled meanwhile: the session stays open, unprompted.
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
                window,
                cx,
            );
        }
    }

    /// Hook called when the tagged `NewSession` of `delegation_id` failed.
    pub(crate) fn on_delegation_session_failed(&mut self, delegation_id: u64, error: &str) {
        if let Some(pending) = self.pending_delegations.remove(&delegation_id) {
            let _ = pending.reply_tx.try_send(Err(error.to_string()));
        }
    }

    /// Hook called when `(connection_id, session_id)` finishes a turn and transitions to `Idle`.
    pub(crate) fn on_delegation_session_idle(
        &mut self,
        connection_id: ConnectionId,
        session_id: &str,
        cx: &Context<Self>,
    ) {
        let matched_ids: Vec<u64> = self
            .pending_delegations
            .iter()
            .filter_map(|(&id, p)| match &p.phase {
                DelegationPhase::Running {
                    connection_id: cid,
                    session_id: sid,
                    ..
                } if *cid == connection_id && sid == session_id => Some(id),
                _ => None,
            })
            .collect();

        for delegation_id in matched_ids {
            let Some(pending) = self.pending_delegations.remove(&delegation_id) else {
                continue;
            };
            let DelegationPhase::Running { entries_before, .. } = pending.phase else {
                continue;
            };

            let Some(conn) = self.connection_by_id(connection_id) else {
                let _ = pending
                    .reply_tx
                    .try_send(Err("Target connection closed during delegated turn.".into()));
                continue;
            };
            let agent_name = conn.display_name();
            let Some(session) = conn.open_sessions.get(session_id) else {
                let _ = pending
                    .reply_tx
                    .try_send(Err("Target session closed during delegated turn.".into()));
                continue;
            };
            let entries = session.thread.read(cx).entries();
            let (response_text, tool_calls, last_error) =
                extract_turn_outcome(entries, entries_before);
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
            let _ = pending.reply_tx.try_send(Ok(DelegationOutcome {
                connection_id,
                session_id: session_id.to_string(),
                agent_name,
                status: status.to_string(),
                response_text: final_text,
                tool_calls,
            }));
        }
    }

    /// Fail any pending delegations bound to `connection_id` on disconnect or auth requirement.
    pub(crate) fn on_delegation_connection_failed(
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

    /// Cancel an in-flight delegation triggered by caller cancellation or timeout.
    pub(crate) fn handle_mcp_cancel_delegation(
        &mut self,
        delegation_id: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_delegations.remove(&delegation_id) else {
            return;
        };
        if let DelegationPhase::Running {
            connection_id,
            session_id,
            ..
        } = pending.phase
            && let Some(conn) = self.connection_by_id(connection_id)
        {
            conn.record_outgoing(
                "session/cancel",
                format!("delegation #{delegation_id} cancelled"),
                cx,
            );
            let _ = conn.send(AgentRequest::Cancel {
                session_id: Some(session_id),
            });
        }
    }

    /// Explicitly cancel a running turn via `cancel_agent_task` MCP tool.
    pub(crate) fn handle_mcp_cancel_agent_task(
        &mut self,
        connection_id: ConnectionId,
        session_id: Option<String>,
        reply_tx: Sender<Result<String, String>>,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = self.connection_by_id(connection_id) else {
            let _ = reply_tx.try_send(Err(format!("Connection {connection_id} not found.")));
            return;
        };
        let target_sid = session_id.or_else(|| conn.active_session_id.clone());
        let agent_name = conn.display_name();
        conn.record_outgoing(
            "session/cancel",
            format!("workspace-mcp cancel_agent_task ({:?})", target_sid),
            cx,
        );
        let _ = conn.send(AgentRequest::Cancel {
            session_id: target_sid.clone(),
        });

        // Resolve any matching pending delegation as cancelled.
        let matching_ids: Vec<u64> = self
            .pending_delegations
            .iter()
            .filter_map(|(&id, p)| match &p.phase {
                DelegationPhase::Running {
                    connection_id: cid,
                    session_id: sid,
                    ..
                } if *cid == connection_id && target_sid.as_deref().is_none_or(|t| t == sid) => {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent::FieldPatch;
    use crate::thread::AcpThread;

    fn tool_call(id: &str) -> AgentEvent {
        AgentEvent::ToolCallUpdate {
            id: id.into(),
            title: FieldPatch::Set(format!("Tool {id}")),
            kind: FieldPatch::Unchanged,
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Unchanged,
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        }
    }

    fn say(id: &str, text: &str) -> AgentEvent {
        AgentEvent::AgentMessageChunk {
            message_id: id.into(),
            text: text.into(),
        }
    }

    fn key(messages: &[WorkspaceTranscriptMessage]) -> Vec<(String, String, Vec<String>)> {
        messages
            .iter()
            .map(|m| (m.role.clone(), m.text.clone(), m.tool_calls.clone()))
            .collect()
    }

    #[test]
    fn transcript_tail_matches_extracting_everything_then_truncating() {
        let mut thread = AcpThread::new();
        thread.push_user_message("first question", vec![]);
        thread.apply_event(&tool_call("t0")); // tool call right after a user message
        thread.apply_event(&say("m1", "answer one"));
        thread.apply_event(&tool_call("t1")); // attaches to "answer one"
        thread.apply_event(&tool_call("t2"));
        thread.push_user_message("second question", vec![]);
        thread.apply_event(&say("m2", "   ")); // whitespace-only: no message of its own
        thread.apply_event(&tool_call("t3"));
        thread.apply_event(&AgentEvent::Notice("compacted".into()));
        thread.apply_event(&say("m3", "answer three"));
        thread.apply_event(&tool_call("t4"));
        let entries = thread.entries();

        let all = extract_transcript_messages(entries, usize::MAX);
        assert!(all.len() >= 6, "{:?}", key(&all));
        for max in 0..=all.len() + 2 {
            let expected = &all[all.len().saturating_sub(max)..];
            assert_eq!(
                key(&extract_transcript_messages(entries, max)),
                key(expected),
                "max_messages = {max}"
            );
        }
    }
}
