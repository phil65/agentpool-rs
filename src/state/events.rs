//! Incoming ACP v2 event batch handling for [`AppState`].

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

impl AppState {
    // -------------------------------------------------------------------------
    // Incoming ACP event batch handling
    // -------------------------------------------------------------------------

    pub fn handle_agent_events_for(&mut self, conn_id: ConnectionId, events: Vec<AgentEvent>) {
        let is_active_conn = conn_id == self.active_connection_id;
        let setup_dirs = self.session_setup.additional_directories.clone();
        let profile_id = self
            .connections
            .iter()
            .find(|c| c.id == conn_id)
            .and_then(|c| c.active_profile_id.clone());
        let mut reconnect_setup = self.session_setup_for_profile(profile_id.as_deref());
        // Resuming after reconnect keeps each session's own model/config rather than applying
        // new-session defaults.
        reconnect_setup.initial_config_options.clear();
        let notify_enabled = self.settings_store.settings().desktop_notifications;
        let mut notify_messages: Vec<(String, String)> = Vec::new();
        let mut queued_dispatches: Vec<(String, agentpool_core::thread::queue::QueuedMessage)> =
            Vec::new();
        let mut completed_delegations: Vec<(u64, String)> = Vec::new();
        let mut accepted_prompts: Vec<(String, String)> = Vec::new();
        let mut idle_sessions: Vec<String> = Vec::new();
        let mut connected_session_ids: Vec<String> = Vec::new();
        let mut created_delegated_sessions: Vec<(u64, String)> = Vec::new();
        let mut failed_delegated_sessions: Vec<(u64, String)> = Vec::new();
        let mut delegation_conn_failure: Option<String> = None;
        let mut created_user_sessions: Vec<String> = Vec::new();
        let mut resumed_sessions: Vec<String> = Vec::new();
        let mut removed_sessions: Vec<String> = Vec::new();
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
                        session.needs_resume = false;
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
                        let active_reconnect_sid = conn.pending_reconnect_session_id.take();
                        let mut to_resume = std::mem::take(&mut conn.pending_reconnect_sessions);
                        if let Some(ref active_sid) = active_reconnect_sid
                            && !to_resume.contains(active_sid)
                        {
                            to_resume.push(active_sid.clone());
                        }
                        if let Some(ref active_sid) = active_reconnect_sid
                            && active_sid != &session_id
                        {
                            conn.pending_focus_session_id = Some(active_sid.clone());
                        }
                        for reconnect_sid in to_resume {
                            if reconnect_sid == session_id {
                                continue;
                            }
                            let resume_cwd = conn
                                .open_sessions
                                .get(&reconnect_sid)
                                .and_then(|s| s.thread.cwd().map(std::path::Path::to_path_buf))
                                .or_else(|| {
                                    conn.session_list
                                        .find(&reconnect_sid)
                                        .map(|s| s.cwd.clone())
                                })
                                .unwrap_or_else(|| conn.cwd.clone());
                            let resume_title = conn
                                .open_sessions
                                .get(&reconnect_sid)
                                .and_then(|s| s.thread.title().map(str::to_string))
                                .or_else(|| {
                                    conn.session_list
                                        .find(&reconnect_sid)
                                        .and_then(|s| s.title.clone())
                                });
                            if let Some(sess) = conn.open_sessions.get_mut(&reconnect_sid) {
                                sess.needs_resume = false;
                            }
                            conn.send(AgentRequest::ResumeSession {
                                session_id: reconnect_sid,
                                cwd: resume_cwd,
                                title: resume_title,
                                cursor: None,
                                setup: reconnect_setup.clone(),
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
                        if conn.pending_reconnect_session_id.is_none() {
                            conn.pending_reconnect_session_id = conn.active_session_id.clone();
                        }
                        let mut open_ids: Vec<String> = conn
                            .open_sessions
                            .keys()
                            .filter(|sid| !conn.delegated_sessions.contains(*sid))
                            .cloned()
                            .collect();
                        open_ids.sort();
                        for sid in open_ids {
                            if !conn.pending_reconnect_sessions.contains(&sid) {
                                conn.pending_reconnect_sessions.push(sid);
                            }
                        }
                        for sess in conn.open_sessions.values_mut() {
                            sess.thread.on_disconnected_preserve_transcript();
                            sess.sync_elicitation_form();
                            sess.needs_resume = true;
                        }
                        conn.fallback_session
                            .thread
                            .on_disconnected_preserve_transcript();
                        conn.fallback_session.sync_elicitation_form();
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
                        let should_focus = match conn.pending_focus_session_id.as_deref() {
                            Some(target) => target == session_id.as_str(),
                            None => true,
                        };
                        if should_focus {
                            conn.active_session_id = Some(session_id.clone());
                            resumed_sessions.push(session_id);
                        }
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
                        s.thread.apply_event(&AgentEvent::SessionResumed {
                            session_id: session_id.clone(),
                            title,
                            config_options,
                            available_commands,
                        });
                        s.sync_diff_states();
                        s.sync_elicitation_form();
                        let should_focus = match conn.pending_focus_session_id.as_deref() {
                            Some(target) if target == session_id.as_str() => {
                                conn.pending_focus_session_id = None;
                                true
                            }
                            Some(_) => false,
                            None => true,
                        };
                        if should_focus {
                            conn.active_session_id = Some(session_id.clone());
                            resumed_sessions.push(session_id);
                        }
                    }
                    AgentEvent::SessionClosed { session_id } => {
                        conn.open_sessions.remove(&session_id);
                        if conn.active_session_id.as_deref() == Some(session_id.as_str()) {
                            conn.active_session_id = conn.open_sessions.keys().next().cloned();
                        }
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
                        conn.open_sessions.remove(&session_id);
                        removed_sessions.push(session_id);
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
                            idle_sessions.push(session_id.clone());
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
                            conn.last_error = Some(err_msg);
                            conn.failed_prompt = Some(retry);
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
        for sid in &connected_session_ids {
            self.bind_unbound_tabs_on(conn_id, sid);
        }
        for sid in created_user_sessions {
            let bound = self.bind_first_unbound_tab_on(conn_id, &sid);
            if !bound
                && is_active_conn
                && let Some(tab) = self.workspace.focused_tab_mut()
            {
                *tab = super::WorkspaceTab::session(conn_id, Some(sid), None);
            }
        }
        for sid in resumed_sessions {
            self.bind_unbound_tabs_on(conn_id, &sid);
            if is_active_conn
                && !self.is_session_visible_in_any_pane(conn_id, &sid)
                && let Some(tab) = self.workspace.focused_tab_mut()
            {
                *tab = super::WorkspaceTab::session(conn_id, Some(sid), None);
            }
        }
        for sid in removed_sessions {
            self.on_session_removed_in_workspace(conn_id, &sid);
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

        if let Some(rt) = &self.runtime {
            for (title, body) in notify_messages {
                rt.notify_desktop(title, body);
            }
        }
        if had_idle_turn && is_active_conn {
            self.scan_active_workspace();
        }

        self.sync_workspace_mcp_snapshot();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use agentpool_core::services::agent::{
        AgentEvent, AgentRequest, ElicitationModeUi, PendingElicitation, PendingPermission,
        PermissionOptionUi, SessionActivity, SessionCapabilitiesInfo,
    };

    use crate::state::AppState;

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
                            title: None,
                            description: None,
                            fields: vec![],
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
