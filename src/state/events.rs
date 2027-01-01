//! Incoming ACP v2 event batch handling for [`AppState`].

use std::collections::HashMap;

use agentpool_core::{
    delegation::{ConnectionId, DelegationPhase, extract_turn_outcome},
    events::{
        SessionBatchSummary, describe_incoming_event, event_touches_diffs,
        event_touches_elicitations,
    },
    notifications::{NotificationEventKind, should_notify},
    services::{
        agent::{AgentEvent, AgentRequest, ConnectionStatus, SessionActivity},
        workspace_mcp::DelegationOutcome,
    },
};

use super::{AppState, OpenSessionState};

/// Why the agent waits for the user after `event`, if it does.
fn needs_attention(event: &AgentEvent) -> Option<&'static str> {
    match event {
        AgentEvent::PermissionRequested(_) => Some("Permission needed"),
        AgentEvent::ElicitationRequested(_) => Some("Answer needed"),
        _ => None,
    }
}

impl AppState {
    // -------------------------------------------------------------------------
    // Incoming ACP event batch handling
    // -------------------------------------------------------------------------

    pub fn handle_agent_events_for(&mut self, conn_id: ConnectionId, events: Vec<AgentEvent>) {
        let is_active_conn = conn_id == self.active_connection_id;
        let setup_dirs = self.session_setup.additional_directories.clone();
        let notify_enabled = self.settings_store.settings().desktop_notifications;
        let window_focused = self.window_focused;
        let mut notify_messages: Vec<(String, String)> = Vec::new();
        let mut queued_dispatches: Vec<(String, agentpool_core::thread::queue::QueuedMessage)> =
            Vec::new();
        let mut completed_delegations: Vec<(u64, String)> = Vec::new();
        let mut accepted_prompts: Vec<(String, String)> = Vec::new();
        let mut rejected_prompts: Vec<(String, String)> = Vec::new();
        let mut idle_sessions: Vec<String> = Vec::new();
        let mut connected_session_ids: Vec<String> = Vec::new();
        let mut created_delegated_sessions: Vec<(u64, String)> = Vec::new();
        let mut failed_delegated_sessions: Vec<(u64, String)> = Vec::new();
        let mut delegation_conn_failure: Option<String> = None;
        let mut created_user_sessions: Vec<String> = Vec::new();
        let mut reconnected_session: Option<String> = None;
        let mut removed_sessions: Vec<String> = Vec::new();
        let is_new_connection = events.iter().any(|e| {
            matches!(
                e,
                AgentEvent::Connected { .. } | AgentEvent::Initialized { .. }
            )
        });
        let visible_sessions: Vec<String> = self
            .workspace
            .panes
            .values()
            .filter_map(|g| match g.active_tab()? {
                super::WorkspaceTab::Session {
                    connection_id,
                    session_id: Some(sid),
                    ..
                } if *connection_id == conn_id => Some(sid.clone()),
                _ => None,
            })
            .collect();

        // Built before the events: they borrow the connection.
        let mut reconnect_requests: HashMap<String, AgentRequest> = HashMap::new();
        if is_new_connection && let Some(conn) = self.connections.iter().find(|c| c.id == conn_id) {
            for sid in conn.open_sessions.keys() {
                reconnect_requests.insert(sid.clone(), self.resume_request(conn, sid));
            }
        }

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
                        // A connection that waits for a sign-in is replaced without `Disconnected`.
                        conn.lose_sessions();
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
                        if !conn.open_sessions.is_empty() {
                            conn.send(AgentRequest::ListSessions {
                                filter_cwd: conn.session_list.filter_cwd(),
                                cursor: None,
                                show_archived: conn.session_list.show_archived(),
                            });
                        }
                        let (to_resume, to_forget) = conn.lost_sessions();
                        for sid in to_forget {
                            conn.forget_lost_session(&sid);
                            removed_sessions.push(sid);
                        }
                        for sid in to_resume {
                            conn.resume_lost_session(&sid, &mut reconnect_requests);
                        }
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
                        session.needs_resume = false;
                        session.never_loaded = false;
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
                        let (to_resume, to_forget) = conn.lost_sessions();
                        let active_before = conn.active_session_id.replace(session_id.clone());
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
                        for sid in to_forget {
                            conn.forget_lost_session(&sid);
                            removed_sessions.push(sid);
                        }
                        conn.take_waiting_draft(&session_id);
                        for sid in to_resume {
                            if !conn.resume_lost_session(&sid, &mut reconnect_requests) {
                                continue;
                            }
                            if active_before.as_deref() == Some(sid.as_str()) {
                                conn.active_session_id = Some(sid.clone());
                                reconnected_session = Some(sid);
                            }
                        }
                    }
                    AgentEvent::Disconnected { reason } => {
                        let fail_msg = reason
                            .clone()
                            .unwrap_or_else(|| "Target agent disconnected.".into());
                        delegation_conn_failure = Some(fail_msg);
                        conn.status = ConnectionStatus::Disconnected;
                        conn.quota = None;
                        conn.lose_sessions();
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
                            conn.active_session_id = Some(session_id.clone());
                            conn.take_waiting_draft(&session_id);
                            created_user_sessions.push(session_id);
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
                        s.needs_resume = false;
                        s.thread.apply_event(&AgentEvent::SessionResuming {
                            session_id: session_id.clone(),
                            title,
                        });
                        // Whoever asked for it has put it on screen; the user may have moved on.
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
                        s.needs_resume = false;
                        s.never_loaded = false;
                        s.thread.apply_event(&AgentEvent::SessionResumed {
                            session_id: session_id.clone(),
                            title,
                            config_options,
                            available_commands,
                        });
                        s.sync_diff_states();
                        s.sync_elicitation_form();
                    }
                    AgentEvent::SessionClosed { session_id } => {
                        conn.remove_open_session(&session_id);
                        removed_sessions.push(session_id);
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
                        conn.remove_open_session(&session_id);
                        removed_sessions.push(session_id);
                    }
                    AgentEvent::SessionArchived {
                        session_id,
                        archived,
                    } => {
                        conn.session_list.set_archived(&session_id, archived);
                        // The worker has closed it.
                        if archived {
                            conn.remove_open_session(&session_id);
                            removed_sessions.push(session_id);
                        }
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
                    AgentEvent::PromptRejected {
                        error,
                        idempotency_key,
                        fallback_content,
                        raw_blocks,
                    } => {
                        conn.last_error = Some(error.clone());
                        if let Some(sid) = conn.active_session_id.clone() {
                            conn.failed_prompt = Some(super::session_state::RetryablePrompt {
                                session_id: sid,
                                idempotency_key: idempotency_key.clone(),
                                fallback_content: fallback_content.clone(),
                                raw_blocks: raw_blocks.clone(),
                            });
                        }
                        conn.active_session_mut()
                            .thread
                            .apply_event(&AgentEvent::PromptRejected {
                                error,
                                idempotency_key,
                                fallback_content,
                                raw_blocks,
                            });
                    }
                    AgentEvent::Error(err) => {
                        conn.last_error = Some(err.clone());
                        conn.active_session_mut()
                            .thread
                            .apply_event(&AgentEvent::Error(err));
                    }
                    AgentEvent::SessionEvent { session_id, event } => {
                        let is_focused = (is_active_conn
                            && conn.active_session_id.as_deref() == Some(session_id.as_str()))
                            || visible_sessions.iter().any(|s| s == &session_id);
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
                        if let AgentEvent::PromptAccepted { message_id } = event.as_ref() {
                            accepted_prompts.push((session_id.clone(), message_id.clone()));
                        }
                        let prompt_accepted_ok =
                            matches!(event.as_ref(), AgentEvent::PromptAccepted { .. });
                        let session_rejected_prompt = if let AgentEvent::PromptRejected {
                            error,
                            idempotency_key,
                            fallback_content,
                            raw_blocks,
                        } = event.as_ref()
                        {
                            Some((
                                error.clone(),
                                super::session_state::RetryablePrompt {
                                    session_id: session_id.clone(),
                                    idempotency_key: idempotency_key.clone(),
                                    fallback_content: fallback_content.clone(),
                                    raw_blocks: raw_blocks.clone(),
                                },
                            ))
                        } else {
                            None
                        };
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
                                window_focused,
                                NotificationEventKind::TurnCompleted,
                            ) {
                                notify_messages.push((
                                    conn_name.clone(),
                                    format!(
                                        "Turn completed in {}",
                                        session.thread.title().unwrap_or(&session_id)
                                    ),
                                ));
                            }
                            idle_sessions.push(session_id.clone());
                        }
                        if let Some(reason) = needs_attention(&event)
                            && should_notify(
                                notify_enabled,
                                is_focused,
                                window_focused,
                                NotificationEventKind::AttentionRequired,
                            )
                        {
                            let title = session.thread.title().unwrap_or(&session_id);
                            notify_messages.push((conn_name, format!("{reason} in {title}")));
                        }
                        if prompt_accepted_ok {
                            if conn
                                .failed_prompt
                                .as_ref()
                                .is_some_and(|fp| fp.session_id == session_id)
                            {
                                conn.failed_prompt = None;
                            }
                        } else if let Some((err_msg, retry)) = session_rejected_prompt {
                            rejected_prompts.push((session_id, err_msg.clone()));
                            conn.last_error = Some(err_msg);
                            conn.failed_prompt = Some(retry);
                        }
                    }
                    other => {
                        let touches_diffs = event_touches_diffs(&other);
                        let touches_elicit = event_touches_elicitations(&other);
                        // Approvals of the local tools come without a session.
                        if let Some(reason) = needs_attention(&other)
                            && should_notify(
                                notify_enabled,
                                is_active_conn
                                    || conn
                                        .active_session_id
                                        .as_ref()
                                        .is_some_and(|sid| visible_sessions.contains(sid)),
                                window_focused,
                                NotificationEventKind::AttentionRequired,
                            )
                        {
                            let name = conn.display_name();
                            notify_messages.push((name, reason.to_string()));
                        }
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

            for session in conn.open_sessions.values_mut() {
                session.refresh_search();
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

        // Record canonical prompt message IDs for running delegations
        for (sid, msg_id) in accepted_prompts {
            for del in self.pending_delegations.values_mut() {
                if let DelegationPhase::Running {
                    connection_id,
                    session_id,
                    prompt_message_id,
                    ..
                } = &mut del.phase
                    && *connection_id == conn_id
                    && *session_id == sid
                    && prompt_message_id.is_none()
                {
                    *prompt_message_id = Some(msg_id.clone());
                }
            }
        }

        for (sid, error) in rejected_prompts {
            self.on_delegation_prompt_rejected(conn_id, &sid, &error);
        }

        let had_idle_turn = !idle_sessions.is_empty();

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

        // Keep workspace dock tabs synchronized with session lifecycle events
        if is_new_connection {
            self.release_closed_session_tabs(conn_id);
        }
        for sid in &connected_session_ids {
            self.bind_unbound_tabs_on(conn_id, sid);
        }
        for sid in created_user_sessions {
            if !self.bind_first_unbound_tab_on(conn_id, &sid) && is_active_conn {
                self.set_active_session_tab(conn_id, Some(sid), None);
            }
        }
        if let Some(sid) = reconnected_session {
            self.bind_unbound_tabs_on(conn_id, &sid);
            // An open file or diff stays in front.
            if is_active_conn
                && !self.is_session_visible_in_any_pane(conn_id, &sid)
                && let Some(tab) = self.workspace.focused_tab_mut()
                && tab.is_session()
            {
                *tab = super::WorkspaceTab::session(conn_id, Some(sid), None);
            }
        }
        for sid in removed_sessions {
            self.on_session_removed_in_workspace(conn_id, &sid);
            self.on_delegation_session_closed(conn_id, &sid);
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
                    prompt_message_id,
                    ..
                } = del.phase
                && let Some(conn) = self.connections.iter().find(|c| c.id == connection_id)
                && let Some(sess) = conn.open_sessions.get(&sid)
            {
                let (response_text, tool_calls, last_error) = extract_turn_outcome(
                    sess.thread.entries(),
                    entries_before,
                    prompt_message_id.as_deref(),
                );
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

        for (title, body) in notify_messages {
            #[cfg(test)]
            self.notified.push(body.clone());
            if let Some(rt) = &self.runtime {
                rt.notify_desktop(title, body);
            }
        }
        if had_idle_turn {
            self.refresh_open_files();
        }
        if had_idle_turn && is_active_conn {
            self.scan_active_workspace();
        }

        self.follow_session_folder();
        self.sync_workspace_mcp_snapshot();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use agentpool_core::services::agent::{
        AgentProfile, ElicitationModeUi, PendingElicitation, PendingPermission, PermissionOptionUi,
        SessionCapabilitiesInfo, SessionSetupOptions,
    };
    use async_channel::Receiver;
    use rune::TextEdit;

    use super::*;
    use crate::demo;

    /// The full demo workspace with `sess-arch` on screen and `sess-mcp` open too, and the
    /// requests it sends.
    fn app() -> (AppState, Receiver<AgentRequest>) {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let created = AgentEvent::SessionCreated {
            session_id: "sess-mcp".into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: None,
        };
        s.handle_agent_events_for(1, vec![created]);
        s.resume_or_switch_session("sess-arch");
        let (tx, sent) = async_channel::unbounded();
        s.connection_mut(1).unwrap().request_tx = tx;
        (s, sent)
    }

    fn on(id: &str, event: AgentEvent) -> AgentEvent {
        AgentEvent::SessionEvent {
            session_id: id.into(),
            event: Box::new(event),
        }
    }

    fn state(id: &str, activity: SessionActivity) -> AgentEvent {
        on(id, AgentEvent::SessionState(activity))
    }

    fn send(s: &mut AppState, text: &str) {
        let pane = s.focused_pane_target();
        pane.session_mut(s).composer = TextEdit::new(text);
        s.submit_prompt_for(&pane);
    }

    fn sent_prompts(sent: &Receiver<AgentRequest>) -> Vec<String> {
        std::iter::from_fn(|| sent.try_recv().ok())
            .filter_map(|r| match r {
                AgentRequest::Prompt { content, .. } => Some(content),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_failed_request_during_a_turn_keeps_the_queue_working() {
        let (mut s, sent) = app();
        send(&mut s, "long task");
        s.handle_agent_events_for(1, vec![state("sess-arch", SessionActivity::Running)]);
        send(&mut s, "follow-up");
        assert_eq!(sent_prompts(&sent), ["long task"]);

        s.handle_agent_events_for(
            1,
            vec![
                on("sess-arch", AgentEvent::Error("option refused".into())),
                // Without a session id: renaming another session, for example.
                AgentEvent::Error("rename failed".into()),
            ],
        );
        assert!(s.active_session().thread.is_running());

        let idle = SessionActivity::Idle { stop_reason: None };
        s.handle_agent_events_for(1, vec![state("sess-arch", idle)]);
        assert_eq!(sent_prompts(&sent), ["follow-up"]);
    }

    #[test]
    fn a_message_refused_during_a_turn_keeps_the_queue_working() {
        let (mut s, sent) = app();
        send(&mut s, "long task");
        let accepted = AgentEvent::PromptAccepted {
            message_id: "m-1".into(),
        };
        s.handle_agent_events_for(1, vec![on("sess-arch", accepted)]);
        s.handle_agent_events_for(1, vec![state("sess-arch", SessionActivity::Running)]);
        send(&mut s, "one");
        send(&mut s, "two");
        let pane = s.focused_pane_target();
        let first = pane.session(&s).message_queue.iter().next().unwrap().id;
        s.steer_queued_message_for(&pane, first);
        assert_eq!(sent_prompts(&sent), ["long task", "one"]);

        let busy = AgentEvent::PromptRejected {
            error: "Prompt rejected: a turn is running".into(),
            idempotency_key: "key".into(),
            fallback_content: "one".into(),
            raw_blocks: vec![],
        };
        s.handle_agent_events_for(1, vec![on("sess-arch", busy)]);
        assert!(s.active_session().thread.is_running(), "Stop stays there");
        let idle = SessionActivity::Idle { stop_reason: None };
        s.handle_agent_events_for(1, vec![state("sess-arch", idle)]);
        assert_eq!(sent_prompts(&sent), ["two"]);
    }

    #[test]
    fn a_disconnect_ends_the_turns_of_all_sessions() {
        let (mut s, _sent) = app();
        s.handle_agent_events_for(
            1,
            vec![
                state("sess-arch", SessionActivity::Running),
                state("sess-mcp", SessionActivity::Running),
                AgentEvent::Disconnected { reason: None },
            ],
        );
        for (id, session) in &s.connections[0].open_sessions {
            assert!(!session.thread.is_running(), "{id}");
        }
    }

    #[test]
    fn connecting_anew_withdraws_the_open_requests_of_all_sessions() {
        let (mut s, _sent) = app();
        let ask = |request_id| {
            AgentEvent::PermissionRequested(agentpool_core::services::agent::PendingPermission {
                request_id,
                title: "Run command".into(),
                description: None,
                options: vec![],
                tool_call_id: None,
                command: None,
            })
        };
        // Reconnect while the agent wants a sign-in: the worker does not report a disconnect.
        let connecting = AgentEvent::Connecting {
            command: "agent".into(),
        };
        s.handle_agent_events_for(
            1,
            vec![on("sess-arch", ask(1)), on("sess-mcp", ask(2)), connecting],
        );
        for (id, session) in &s.connections[0].open_sessions {
            assert!(session.thread.pending_permissions().is_empty(), "{id}");
        }
    }

    /// The session the next message goes to, or `None` if none can be sent.
    fn next_prompt_session(s: &mut AppState, sent: &Receiver<AgentRequest>) -> Option<String> {
        while sent.try_recv().is_ok() {}
        send(s, "one more thing");
        std::iter::from_fn(|| sent.try_recv().ok()).find_map(|r| match r {
            AgentRequest::Prompt { session_id, .. } => session_id,
            _ => None,
        })
    }

    #[test]
    fn a_session_the_worker_has_closed_is_not_kept_open() {
        let gone = "sess-arch".to_string();
        for event in [
            AgentEvent::SessionArchived {
                session_id: gone.clone(),
                archived: true,
            },
            AgentEvent::SessionDeleted {
                session_id: gone.clone(),
            },
        ] {
            let (mut s, sent) = app();
            s.handle_agent_events_for(1, vec![event]);
            assert!(!s.connections[0].open_sessions.contains_key(&gone));
            assert_eq!(
                next_prompt_session(&mut s, &sent).as_deref(),
                Some("sess-mcp")
            );
        }
    }

    fn connected(id: &str) -> AgentEvent {
        AgentEvent::Connected {
            agent_name: "Claude Code".into(),
            agent_version: None,
            session_id: id.into(),
            capabilities: Default::default(),
            config_options: vec![],
            available_commands: vec![],
            auth_methods: vec![],
        }
    }

    /// Folder, title and setup of the one resume request in `sent`.
    fn resume_sent(
        sent: &Receiver<AgentRequest>,
        id: &str,
    ) -> (PathBuf, Option<String>, SessionSetupOptions) {
        let mut found: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok())
            .filter_map(|r| match r {
                AgentRequest::ResumeSession {
                    session_id,
                    cwd,
                    title,
                    setup,
                    ..
                } if session_id == id => Some((cwd, title, setup)),
                _ => None,
            })
            .collect();
        assert_eq!(found.len(), 1);
        found.remove(0)
    }

    #[test]
    fn reconnect_resumes_the_session_as_it_was_opened() {
        let (mut s, sent) = app();
        s.session_setup.system_prompt = Some("Answer in German.".into());
        s.connections[0].cwd = "/projects/other".into();

        s.resume_or_switch_session("sess-perf");
        let opened = resume_sent(&sent, "sess-perf");
        assert_eq!(opened.0, PathBuf::from("/workspace/agentpool-rs"));
        assert_eq!(opened.2.system_prompt.as_deref(), Some("Answer in German."));

        s.stop_connection(1);
        s.handle_agent_events_for(
            1,
            vec![
                AgentEvent::Disconnected { reason: None },
                connected("sess-new"),
            ],
        );
        assert_eq!(resume_sent(&sent, "sess-perf"), opened);
    }

    /// The sessions of the resume requests in `sent`.
    fn resumed_ids(sent: &Receiver<AgentRequest>) -> Vec<String> {
        std::iter::from_fn(|| sent.try_recv().ok())
            .filter_map(|r| match r {
                AgentRequest::ResumeSession { session_id, .. } => Some(session_id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn reconnect_loads_the_sessions_that_are_open_then() {
        let (mut s, sent) = app();
        s.handle_agent_events_for(1, vec![AgentEvent::Disconnected { reason: None }]);
        // While there is no connection, one session is closed and another one opened.
        s.close_session("sess-mcp");
        s.resume_or_switch_session("sess-perf");
        assert_eq!(resumed_ids(&sent), [""; 0]);

        s.handle_agent_events_for(1, vec![connected("sess-new")]);
        assert_eq!(resumed_ids(&sent), ["sess-arch", "sess-perf"]);
        let conn = s.active_connection();
        assert!(!conn.open_sessions.contains_key("sess-mcp"));
        assert_eq!(conn.active_session_id.as_deref(), Some("sess-perf"));
        let pane = s.focused_pane_target();
        assert_eq!(pane.session_id.as_deref(), Some("sess-perf"));

        // Connecting again while the agent wants a sign-in: there is no `Disconnected`.
        let connecting = AgentEvent::Connecting {
            command: "agent".into(),
        };
        s.handle_agent_events_for(1, vec![connecting, connected("sess-newer")]);
        assert_eq!(resumed_ids(&sent), ["sess-arch", "sess-perf"]);
    }

    #[test]
    fn a_delegated_session_next_to_the_chat_is_loaded_when_it_gets_the_focus() {
        let (mut s, sent) = app();
        let created = AgentEvent::SessionCreated {
            session_id: "task".into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: Some(1),
        };
        s.handle_agent_events_for(1, vec![created]);
        let own = s.workspace.focused_pane;
        let pane = s.open_session_in_split(1, "task".into());
        s.focus_pane(own);
        let lost = AgentEvent::Disconnected { reason: None };
        s.handle_agent_events_for(1, vec![lost, connected("sess-new")]);
        assert_eq!(resumed_ids(&sent), ["sess-arch", "sess-mcp"]);
        s.focus_pane(pane);
        assert_eq!(resumed_ids(&sent), ["task"]);
        s.focus_pane(own);
        s.focus_pane(pane);
        assert_eq!(resumed_ids(&sent), [""; 0]);
    }

    /// The agent starts every connection with a new session. It does not know the ones that were
    /// never used, and loading them would only give an error for each.
    #[test]
    fn reconnect_forgets_unused_sessions() {
        let (mut s, sent) = app();
        for n in 1..=3 {
            let lost = AgentEvent::Disconnected { reason: None };
            s.handle_agent_events_for(1, vec![lost, connected(&format!("unused-{n}"))]);
        }
        let open = &s.active_connection().open_sessions;
        assert!(open.contains_key("unused-3"));
        assert!(!open.contains_key("unused-1") && !open.contains_key("unused-2"));
        assert!(!resumed_ids(&sent).iter().any(|id| id.starts_with("unused")));

        // One with a draft is kept.
        s.resume_or_switch_session("unused-3");
        let pane = s.focused_pane_target();
        pane.session_mut(&mut s).composer = TextEdit::new("draft");
        s.resume_or_switch_session("sess-arch");
        let lost = AgentEvent::Disconnected { reason: None };
        s.handle_agent_events_for(1, vec![lost, connected("unused-4")]);
        assert!(resumed_ids(&sent).contains(&"unused-3".to_string()));
    }

    fn resumed(id: &str) -> Vec<AgentEvent> {
        vec![
            AgentEvent::SessionResuming {
                session_id: id.into(),
                title: None,
            },
            AgentEvent::SessionResumed {
                session_id: id.into(),
                title: None,
                config_options: vec![],
                available_commands: vec![],
            },
        ]
    }

    #[test]
    fn a_slowly_loading_session_does_not_take_over_the_pane() {
        let (mut s, _sent) = app();
        s.resume_or_switch_session("sess-perf");
        s.resume_or_switch_session("sess-arch");
        for event in resumed("sess-perf") {
            s.handle_agent_events_for(1, vec![event]);
            let pane = s.focused_pane_target();
            assert_eq!(pane.session_id.as_deref(), Some("sess-arch"));
            let active = s.active_connection().active_session_id.as_deref();
            assert_eq!(active, Some("sess-arch"));
        }

        // Reconnect still brings back the session that was on screen.
        s.stop_connection(1);
        let stopped = AgentEvent::Disconnected { reason: None };
        s.handle_agent_events_for(1, vec![stopped, connected("sess-new")]);
        s.handle_agent_events_for(1, resumed("sess-arch"));
        let pane = s.focused_pane_target();
        assert_eq!(pane.session_id.as_deref(), Some("sess-arch"));
        let active = s.active_connection().active_session_id.as_deref();
        assert_eq!(active, Some("sess-arch"));
    }

    fn test_app(sessions: &[&str]) -> (AppState, async_channel::Receiver<AgentRequest>) {
        let mut s = AppState::init();
        let (tx, sent) = async_channel::unbounded();
        s.active_connection_mut().request_tx = tx;
        s.handle_agent_events_for(
            1,
            vec![AgentEvent::Connected {
                agent_name: "agent".into(),
                agent_version: None,
                session_id: sessions[0].into(),
                config_options: vec![],
                available_commands: vec![],
                auth_methods: vec![],
                capabilities: SessionCapabilitiesInfo::default(),
            }],
        );
        for id in &sessions[1..] {
            s.handle_agent_events_for(
                1,
                vec![AgentEvent::SessionCreated {
                    session_id: (*id).to_string(),
                    cwd: Some(PathBuf::from(format!("/projects/{id}"))),
                    config_options: vec![],
                    available_commands: vec![],
                    delegation_id: None,
                }],
            );
        }
        while sent.try_recv().is_ok() {}
        (s, sent)
    }

    fn initialized() -> AgentEvent {
        AgentEvent::Initialized {
            agent_name: "agent".into(),
            agent_version: None,
            auth_methods: vec![],
            capabilities: Default::default(),
        }
    }

    fn said(id: &str, text: &str) -> AgentEvent {
        let message_id = format!("m-{id}");
        let text = text.into();
        on(id, AgentEvent::AgentMessageChunk { message_id, text })
    }

    #[test]
    fn restored_tabs_load_their_sessions_when_the_agent_is_connected() {
        let (mut s, _sent) = test_app(&["s1", "s2", "unused"]);
        s.connections[0].active_profile_id = Some("claude".into());
        s.handle_agent_events_for(1, vec![said("s1", "one"), said("s2", "two")]);
        s.resume_or_switch_session("s1");
        s.open_session_in_split(1, "s2".into());
        s.open_session_in_split(1, "unused".into());
        let layout = s.snapshot_workspace_layout();

        // The agent of the selected profile opens a session, the others only when it is needed.
        for event in [connected("new"), initialized()] {
            let mut s = AppState::init();
            let (tx, sent) = async_channel::unbounded();
            let conn = s.active_connection_mut();
            conn.request_tx = tx;
            conn.active_profile_id = Some("claude".into());
            let start_cwd = conn.cwd.clone();
            s.settings_store.settings_mut().workspace_layout = layout.clone();
            s.restore_saved_workspace_layout();
            let connecting = AgentEvent::Connecting {
                command: "agent".into(),
            };
            s.handle_agent_events_for(1, vec![connecting, event]);

            let mut loaded: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok())
                .filter_map(|r| match r {
                    AgentRequest::ResumeSession {
                        session_id, cwd, ..
                    } => Some((session_id, cwd)),
                    _ => None,
                })
                .collect();
            loaded.sort();
            let folder = PathBuf::from("/projects/s2");
            assert_eq!(
                loaded,
                [("s1".into(), start_cwd), ("s2".into(), folder.clone())]
            );
            for event in resumed("s2") {
                s.handle_agent_events_for(1, vec![event]);
            }
            for id in ["s1", "s2"] {
                assert!(s.is_session_visible_in_any_pane(1, id), "{id}");
            }
            let session = &s.connections[0].open_sessions["s2"];
            assert_eq!(session.thread.cwd(), Some(folder.as_path()));
        }
    }

    #[test]
    fn messages_that_were_not_sent_are_back_after_a_restart() {
        let (mut s, _sent) = test_app(&["s1", "s2", "new"]);
        s.connections[0].active_profile_id = Some("claude".into());
        s.handle_agent_events_for(1, vec![said("s1", "one"), said("s2", "two")]);
        s.resume_or_switch_session("s1");
        s.open_session_in_split(1, "s2".into());
        s.open_session_in_split(1, "new".into());
        for (id, text) in [("s1", "one\nmore"), ("s2", " "), ("new", "to begin with")] {
            let open = &mut s.active_connection_mut().open_sessions;
            open.get_mut(id).unwrap().composer = TextEdit::new(text);
        }
        let layout = s.snapshot_workspace_layout();

        let mut s = AppState::init();
        s.connections[0].active_profile_id = Some("claude".into());
        s.settings_store.settings_mut().workspace_layout = layout.clone();
        s.restore_saved_workspace_layout();
        assert_eq!(
            s.snapshot_workspace_layout(),
            layout,
            "quit before connected"
        );
        // The agent does not know the session without a message any more.
        s.handle_agent_events_for(1, vec![connected("other")]);
        s.handle_agent_events_for(1, resumed("s1"));
        let open = &s.connections[0].open_sessions;
        let draft = |id: &str| open[id].composer.text.as_str();
        assert_eq!(
            (draft("s1"), draft("s2"), draft("other")),
            ("one\nmore", "", "to begin with")
        );
        assert!(!open.contains_key("new"));
        assert!(s.connections[0].fallback_session.composer.text.is_empty());
    }

    /// The session of the pane in use, and the one the next message goes to.
    fn session_in_use(
        s: &mut AppState,
        sent: &Receiver<AgentRequest>,
    ) -> (Option<String>, Option<String>) {
        let shown = s.focused_pane_target().session_id;
        (shown, next_prompt_session(s, sent))
    }

    /// An agent that opens sessions only when they are needed: all but the default one.
    #[test]
    fn a_restored_message_goes_to_the_first_session_of_an_agent_started_without_one() {
        let (mut s, _sent) = test_app(&["new"]);
        s.connections[0].active_profile_id = Some("codex".into());
        s.active_session_mut().composer = TextEdit::new("to begin with");
        let layout = s.snapshot_workspace_layout();

        let mut s = AppState::init();
        s.connections[0].active_profile_id = Some("codex".into());
        s.settings_store.settings_mut().workspace_layout = layout;
        s.restore_saved_workspace_layout();
        s.handle_agent_events_for(1, vec![initialized()]);
        assert_eq!(s.active_session().composer.text, "to begin with");
        for (id, delegation_id) in [("task", Some(1)), ("first", None), ("second", None)] {
            let created = AgentEvent::SessionCreated {
                session_id: id.into(),
                cwd: None,
                config_options: vec![],
                available_commands: vec![],
                delegation_id,
            };
            s.handle_agent_events_for(1, vec![created]);
        }
        let open = &s.connections[0].open_sessions;
        let drafts = ["task", "first", "second"].map(|id| open[id].composer.text.as_str());
        assert_eq!(drafts, ["", "to begin with", ""]);
    }

    fn claude() -> AgentProfile {
        AgentProfile::custom(
            "claude",
            "Claude",
            "claude-agent-acp",
            vec![],
            Default::default(),
        )
    }

    const WAYS_TO_START: [fn(&mut AppState); 2] = [
        |s| s.start_connection(1),
        |s| s.start_agent_profile("claude"),
    ];

    /// The agent `claude` with open sessions.
    fn claude_app(sessions: &[&str]) -> (AppState, Receiver<AgentRequest>) {
        let (mut s, sent) = test_app(sessions);
        let conn = s.active_connection_mut();
        conn.active_profile_id = Some("claude".into());
        conn.last_connect_target = claude().to_launch_target().ok();
        s.agent_profiles.upsert(claude());
        (s, sent)
    }

    /// Whether the agent was asked to start without a session.
    fn started_without_session(sent: &Receiver<AgentRequest>) -> bool {
        std::iter::from_fn(|| sent.try_recv().ok())
            .find_map(|r| match r {
                AgentRequest::Connect { setup, .. } => Some(setup.defer_initial_session),
                _ => None,
            })
            .expect("started")
    }

    #[test]
    fn what_is_allowed_is_for_the_command_that_is_launched() {
        for start in [
            |s: &mut AppState| s.start_connection(1),
            |s: &mut AppState| s.reconnect_connection(1),
        ] {
            let (mut s, sent) = claude_app(&["s1"]);
            let mut replaced = claude();
            replaced.source =
                AgentProfile::custom("", "", "other", vec![], Default::default()).source;
            s.agent_profiles.upsert(replaced);
            s.stop_connection(1);
            s.handle_agent_events_for(1, vec![AgentEvent::Disconnected { reason: None }]);
            start(&mut s);
            let connect = std::iter::from_fn(|| sent.try_recv().ok()).find_map(|r| match r {
                AgentRequest::Connect { target, setup, .. } => Some((target, setup)),
                _ => None,
            });
            let (target, setup) = connect.expect("started");
            assert_eq!(Some(&target), claude().to_launch_target().ok().as_ref());
            assert_eq!(setup.hooks.unwrap().target, Some(target));
        }
    }

    #[test]
    fn starting_an_agent_again_replaces_an_unused_session() {
        for start in WAYS_TO_START {
            let (mut s, sent) = claude_app(&["s1", "unused"]);
            s.handle_agent_events_for(1, vec![said("s1", "one")]);
            let session = s.active_session_mut();
            session.composer = TextEdit::new("draft");
            session.attached_files = vec!["/work/plan.md".into()];
            s.stop_connection(1);
            s.handle_agent_events_for(1, vec![AgentEvent::Disconnected { reason: None }]);
            start(&mut s);
            assert!(!started_without_session(&sent));

            s.handle_agent_events_for(1, vec![connected("new")]);
            assert_eq!(resumed_ids(&sent), ["s1"]);
            let session = s.active_session();
            assert_eq!(session.composer.text, "draft");
            assert_eq!(session.attached_files, [PathBuf::from("/work/plan.md")]);
            let new = Some("new".to_string());
            assert_eq!(session_in_use(&mut s, &sent), (new.clone(), new));
        }
    }

    #[test]
    fn a_changed_agent_starts_with_a_session_if_the_old_one_had_any() {
        for had_session in [true, false] {
            let (mut s, sent) = claude_app(&["s1"]);
            if !had_session {
                s.active_connection_mut().remove_open_session("s1");
            }
            s.handle_agent_events_for(1, vec![AgentEvent::Disconnected { reason: None }]);
            let mut profile = claude();
            profile.source =
                AgentProfile::custom("", "", "other", vec![], Default::default()).source;
            s.agent_profiles.upsert(profile);
            s.start_agent_profile("claude");
            assert_eq!(started_without_session(&sent), !had_session);
        }
    }

    #[test]
    fn stopping_and_starting_an_agent_keeps_its_sessions() {
        for start in WAYS_TO_START {
            let (mut s, sent) = claude_app(&["s1", "s2"]);
            s.handle_agent_events_for(1, vec![said("s1", "one"), said("s2", "two")]);
            s.resume_or_switch_session("s1");
            s.active_session_mut().composer = TextEdit::new("draft");

            s.stop_connection(1);
            s.handle_agent_events_for(1, vec![AgentEvent::Disconnected { reason: None }]);
            start(&mut s);
            assert!(started_without_session(&sent));
            assert!(s.active_connection().is_connecting());
            assert_eq!(s.active_session().composer.text, "draft");
            s.handle_agent_events_for(1, vec![initialized()]);
            let asked: Vec<_> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
            let listed = |r: &AgentRequest| matches!(r, AgentRequest::ListSessions { .. });
            assert!(asked.iter().any(listed), "the list is up to date");
            let resumed_now = asked.iter().filter_map(|r| match r {
                AgentRequest::ResumeSession { session_id, .. } => Some(session_id.as_str()),
                _ => None,
            });
            assert_eq!(resumed_now.collect::<Vec<_>>(), ["s1", "s2"]);
            s.handle_agent_events_for(1, resumed("s1"));
            let s1 = Some("s1".to_string());
            assert_eq!(session_in_use(&mut s, &sent), (s1.clone(), s1));
        }
    }

    #[test]
    fn another_agent_in_the_place_of_a_stopped_one_gets_the_pane() {
        let (mut s, sent) = test_app(&["s1"]);
        s.handle_agent_events_for(1, vec![said("s1", "one")]);
        s.stop_connection(1);
        s.handle_agent_events_for(1, vec![AgentEvent::Disconnected { reason: None }]);
        s.connect_quick_command("other-agent");
        s.handle_agent_events_for(1, vec![connected("other")]);
        let other = Some("other".to_string());
        assert_eq!(session_in_use(&mut s, &sent), (other.clone(), other));
    }

    #[test]
    fn a_new_session_leaves_an_open_file_or_diff_alone() {
        let (mut s, _sent) = test_app(&["s1"]);
        let created = |id: &str| AgentEvent::SessionCreated {
            session_id: id.into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: None,
        };
        let titles = |s: &AppState| -> Vec<Vec<String>> {
            let panes = s.workspace.layout.panes().into_iter();
            let groups = panes.map(|id| s.workspace.pane(*id).unwrap());
            groups
                .map(|g| g.tabs.iter().map(|t| s.tab_title(t)).collect())
                .collect()
        };
        // Next to the chat, and as a tab of the only pane.
        s.open_diff_in_tab("Diff · a".into(), "patch".into(), true);
        s.focus_pane_by_index(1);
        s.handle_agent_events_for(1, vec![created("s2")]);
        assert_eq!(titles(&s), [["s2"], ["Diff · a"]]);
        assert_eq!(s.focused_pane_target().session_id.as_deref(), Some("s2"));

        s.close_workspace_pane(s.workspace.focused_pane);
        s.handle_agent_events_for(1, vec![created("s3")]);
        assert_eq!(titles(&s), [["Diff · a", "s3"]]);
        assert_eq!(s.focused_pane_target().session_id.as_deref(), Some("s3"));

        // The agent is back, and its last session behind the diff.
        s.handle_agent_events_for(1, vec![said("s3", "hello")]);
        s.workspace.focused_group_mut().unwrap().active = 0;
        s.handle_agent_events_for(1, vec![AgentEvent::Disconnected { reason: None }]);
        s.handle_agent_events_for(1, vec![connected("s4")]);
        assert_eq!(titles(&s), [["Diff · a", "s3"]]);
    }

    fn session_ev(id: &str, event: AgentEvent) -> Vec<AgentEvent> {
        vec![AgentEvent::SessionEvent {
            session_id: id.into(),
            event: Box::new(event),
        }]
    }

    #[test]
    fn unexpected_disconnect_resets_all_sessions_and_reconnect_resumes_all_of_them() {
        let (mut s, sent) = test_app(&["s1", "s2"]);
        for (sid, req_id) in [("s1", 1), ("s2", 2)] {
            s.handle_agent_events_for(
                1,
                session_ev(
                    sid,
                    AgentEvent::AgentMessageChunk {
                        message_id: format!("m-{sid}"),
                        text: format!("history for {sid}"),
                    },
                ),
            );
            s.handle_agent_events_for(
                1,
                session_ev(sid, AgentEvent::SessionState(SessionActivity::Running)),
            );
            s.handle_agent_events_for(
                1,
                session_ev(
                    sid,
                    AgentEvent::PermissionRequested(PendingPermission {
                        request_id: req_id,
                        title: "Allow?".into(),
                        description: None,
                        options: vec![PermissionOptionUi {
                            option_id: "y".into(),
                            name: "Allow".into(),
                            is_allow: true,
                            allows_once: true,
                            refuses_once: false,
                        }],
                        tool_call_id: None,
                        command: None,
                    }),
                ),
            );
            s.handle_agent_events_for(
                1,
                session_ev(
                    sid,
                    AgentEvent::ElicitationRequested(PendingElicitation {
                        request_id: req_id + 10,
                        message: "Fill form".into(),
                        mode: ElicitationModeUi::Form {
                            schema: serde_json::json!({ "type": "object", "properties": {} }),
                        },
                    }),
                ),
            );
        }

        // Unexpected crash disconnect (without calling stop_connection).
        s.handle_agent_events_for(
            1,
            vec![AgentEvent::Disconnected {
                reason: Some("Process exited with exit status: 1".into()),
            }],
        );

        for sid in ["s1", "s2"] {
            let sess = &s.active_connection().open_sessions[sid];
            assert!(
                !sess.thread.is_running(),
                "session {sid} should be idle after disconnect"
            );
            assert!(
                sess.thread.pending_permissions().is_empty(),
                "session {sid} should clear pending permissions on disconnect"
            );
            assert!(
                sess.thread.pending_elicitations().is_empty(),
                "session {sid} should clear pending elicitations on disconnect"
            );
            assert_eq!(
                sess.thread.entries().len(),
                1,
                "session {sid} should preserve its rendered transcript"
            );
        }

        // Reconnect succeeds with a new default session `s3`; both `s1` and `s2` must be resumed.
        s.handle_agent_events_for(
            1,
            vec![AgentEvent::Connected {
                agent_name: "agent".into(),
                agent_version: None,
                session_id: "s3".into(),
                config_options: vec![],
                available_commands: vec![],
                auth_methods: vec![],
                capabilities: SessionCapabilitiesInfo::default(),
            }],
        );
        let resumed: Vec<(String, PathBuf)> = std::iter::from_fn(|| sent.try_recv().ok())
            .filter_map(|r| match r {
                AgentRequest::ResumeSession {
                    session_id, cwd, ..
                } => Some((session_id, cwd)),
                _ => None,
            })
            .collect();
        assert!(
            resumed.iter().any(|(id, _)| id == "s1"),
            "expected background session s1 to be resumed after reconnect: {resumed:?}"
        );
        assert!(
            resumed
                .iter()
                .any(|(id, cwd)| id == "s2" && cwd == &PathBuf::from("/projects/s2")),
            "expected active session s2 to be resumed in its own cwd after reconnect: {resumed:?}"
        );

        // Background session `s1` finishes resuming first and must NOT steal focus from `s2`.
        s.handle_agent_events_for(
            1,
            vec![AgentEvent::SessionResumed {
                session_id: "s1".into(),
                title: None,
                config_options: vec![],
                available_commands: vec![],
            }],
        );
        assert_ne!(
            s.active_connection().active_session_id.as_deref(),
            Some("s1")
        );

        // Previously active session `s2` finishes resuming and restores focus.
        s.handle_agent_events_for(
            1,
            vec![AgentEvent::SessionResumed {
                session_id: "s2".into(),
                title: None,
                config_options: vec![],
                available_commands: vec![],
            }],
        );
        assert_eq!(
            s.active_connection().active_session_id.as_deref(),
            Some("s2")
        );
    }
}
