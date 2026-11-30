//! Coalesced incoming ACP v2 event dispatch and debug-log summarization.
//!
//! Batches delivered by `handler::handle_incoming` (up to 64 events per tick) are
//! coalesced per `(connection_id, session_id)` so streaming text, thought, and terminal
//! chunks perform a single `DebugLog` update, a single `AcpThread` update, a single
//! `EntryViewState` auto-expand check, and a single `MessageScrollerState` remeasure per
//! affected session instead of N× per-event passes.

use std::collections::HashMap;
use std::ops::Range;

use gpui_kit::{Context, Window};

use super::{ChatAI, ConnectionId};
use crate::{
    notifications::{NotificationEventKind, send_desktop_notification, should_notify},
    services::agent::{AgentEvent, ConfigOptionUi, ConnectionStatus, FieldPatch, SessionActivity},
    thread::{DebugDirection, ThreadChange},
};

/// Accumulated per-session UI work across a coalesced batch of events.
#[derive(Default)]
struct SessionBatchSummary {
    reset: bool,
    appended: Option<Range<usize>>,
    updated_indices: Vec<usize>,
    diff_indices: Vec<usize>,
    elicitation_dirty: bool,
    latest_config_options: Option<Vec<ConfigOptionUi>>,
    became_idle: bool,
    finished_running_turn: bool,
    had_attention_request: bool,
    had_error: bool,
    had_entry_change: bool,
    /// Thread state outside its entries changed (status, usage, plan, title, ...).
    state_changed: bool,
    /// The session was opened in the workspace by this batch.
    opened: bool,
}

/// Events that only change a thread's transcript entries (text, tool calls, terminals,
/// compactions), which only the panes displaying the thread show. Everything else (state,
/// usage, plans, subagent lifecycle, permissions, ...) may show elsewhere in the workspace,
/// so the classification errs towards a full redraw for anything not listed here.
fn is_transcript_content_event(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::PromptAccepted { .. }
        | AgentEvent::UserMessageChunk { .. }
        | AgentEvent::UserMessagePatch { .. }
        | AgentEvent::AgentMessageChunk { .. }
        | AgentEvent::AgentImageChunk { .. }
        | AgentEvent::AgentMessagePatch { .. }
        | AgentEvent::AgentThoughtChunk { .. }
        | AgentEvent::AgentThoughtPatch { .. }
        | AgentEvent::ToolCallUpdate { .. }
        | AgentEvent::ToolCallContentChunk { .. }
        | AgentEvent::TerminalUpdated { .. }
        | AgentEvent::TerminalOutputChunk { .. }
        | AgentEvent::CompactionUpdate { .. }
        | AgentEvent::CompactionSummaryChunk { .. }
        | AgentEvent::SessionMessagePatch { .. }
        | AgentEvent::SessionMessageChunk { .. }
        | AgentEvent::Notice(_) => true,
        AgentEvent::SubagentEvent { event, .. } | AgentEvent::SessionEvent { event, .. } => {
            is_transcript_content_event(event)
        }
        _ => false,
    }
}

fn event_requests_attention(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::PermissionRequested(_) | AgentEvent::ElicitationRequested(_) => true,
        AgentEvent::SubagentEvent { event, .. } | AgentEvent::SessionEvent { event, .. } => {
            event_requests_attention(event)
        }
        _ => false,
    }
}

impl SessionBatchSummary {
    /// Whether this batch changed anything beyond the session's transcript entries, which
    /// views other than the session's own panes (sidebar, status bar, tabs, composer) show.
    /// Pure content streaming returns `false`: only the panes displaying the thread redraw.
    fn touches_workspace(&self) -> bool {
        self.reset
            || self.state_changed
            || self.opened
            || self.became_idle
            || self.finished_running_turn
            || self.had_attention_request
            || self.had_error
            || self.elicitation_dirty
            || self.latest_config_options.is_some()
    }

    fn record_change(&mut self, event: &AgentEvent, change: ThreadChange) {
        if event_requests_attention(event) {
            self.had_attention_request = true;
        }
        if !is_transcript_content_event(event) {
            self.state_changed = true;
        }
        if matches!(
            event,
            AgentEvent::ElicitationRequested(_)
                | AgentEvent::ElicitationCancelled { .. }
                | AgentEvent::ElicitationCompleted { .. }
        ) {
            self.elicitation_dirty = true;
        }
        let is_tool_diff_event = matches!(
            event,
            AgentEvent::ToolCallUpdate { .. }
                | AgentEvent::ToolCallContentChunk { .. }
                | AgentEvent::SubagentEvent { .. }
        );

        match change {
            ThreadChange::None => {}
            ThreadChange::StateOnly => self.state_changed = true,
            ThreadChange::Reset => {
                self.reset = true;
                self.appended = None;
                self.updated_indices.clear();
                self.diff_indices.clear();
                self.elicitation_dirty = true;
                self.had_entry_change = true;
            }
            ThreadChange::Appended(range) => {
                self.had_entry_change = true;
                if !self.reset {
                    if is_tool_diff_event {
                        self.diff_indices.extend(range.clone());
                    }
                    self.appended = match self.appended.take() {
                        Some(prev) if prev.end == range.start => Some(prev.start..range.end),
                        Some(prev) => Some(prev.start.min(range.start)..prev.end.max(range.end)),
                        None => Some(range),
                    };
                }
            }
            ThreadChange::Updated(ix) => {
                self.had_entry_change = true;
                if !self.reset {
                    if is_tool_diff_event {
                        self.diff_indices.push(ix);
                    }
                    self.updated_indices.push(ix);
                }
            }
        }
    }
}

/// Target for a buffered run of session-level events inside a batch.
#[derive(PartialEq, Eq)]
enum SessionRunTarget {
    Open(String),
    Fallback,
}

impl ChatAI {
    #[cfg(test)]
    pub fn handle_agent_event(
        &mut self,
        event: AgentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conn_id = self.active_connection_id;
        self.handle_agent_events_for(conn_id, vec![event], window, cx);
    }

    #[cfg(test)]
    pub(crate) fn handle_agent_event_for(
        &mut self,
        connection_id: ConnectionId,
        event: AgentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_agent_events_for(connection_id, vec![event], window, cx);
    }

    #[cfg(test)]
    pub fn handle_agent_events(
        &mut self,
        events: Vec<AgentEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conn_id = self.active_connection_id;
        self.handle_agent_events_for(conn_id, events, window, cx);
    }

    pub(crate) fn handle_agent_events_for(
        &mut self,
        connection_id: ConnectionId,
        events: Vec<AgentEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if events.is_empty() || self.connection_by_id(connection_id).is_none() {
            return;
        }

        // 0. Record the entire incoming batch in a single `DebugLog` update + single `cx.notify()`.
        if let Some(conn) = self.connection_by_id(connection_id) {
            let log_entity = conn.debug_log.clone();
            log_entity.update(cx, |log, cx| {
                for event in &events {
                    let (direction, kind, summary) = describe_incoming_event(event);
                    log.push(direction, kind, summary);
                }
                cx.notify();
            });
        }

        // 1. Coalesce consecutive session-routed events targeting the same session into
        //    single `thread.update` + post-sync passes, flushing before any lifecycle event.
        let mut pending_target: Option<SessionRunTarget> = None;
        let mut pending_events: Vec<AgentEvent> = Vec::new();
        let mut dirty_sessions: HashMap<String, SessionBatchSummary> = HashMap::new();
        let mut dirty_order: Vec<String> = Vec::new();
        let mut fallback_dirty: Option<SessionBatchSummary> = None;
        let mut saw_lifecycle = false;
        let mut workspace_dirty = false;

        for event in events {
            // Already in the debug log (step 0); kept as the connection's stderr tail. Agents
            // can log a lot, so this only redraws the workspace while the tail is on screen
            // (with a connection error).
            if let AgentEvent::AgentStderr(line) = &event {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.push_stderr_line(line);
                    workspace_dirty |= conn.last_error.is_some();
                }
                continue;
            }
            match self.classify_session_event(connection_id, event) {
                ClassifiedEvent::Session(target, inner) => {
                    if pending_target.as_ref() != Some(&target) && !pending_events.is_empty() {
                        let prev = pending_target.take().expect("pending target");
                        self.apply_session_event_run(
                            connection_id,
                            prev,
                            std::mem::take(&mut pending_events),
                            &mut dirty_sessions,
                            &mut dirty_order,
                            &mut fallback_dirty,
                            window,
                            cx,
                        );
                    }
                    pending_target = Some(target);
                    pending_events.push(inner);
                }
                ClassifiedEvent::Lifecycle(lifecycle_event) => {
                    if let Some(prev) = pending_target.take() {
                        self.apply_session_event_run(
                            connection_id,
                            prev,
                            std::mem::take(&mut pending_events),
                            &mut dirty_sessions,
                            &mut dirty_order,
                            &mut fallback_dirty,
                            window,
                            cx,
                        );
                    }
                    workspace_dirty |= self.flush_dirty_session_summaries(
                        connection_id,
                        &mut dirty_sessions,
                        &mut dirty_order,
                        &mut fallback_dirty,
                        window,
                        cx,
                    );
                    self.apply_lifecycle_event_for(connection_id, lifecycle_event, window, cx);
                    saw_lifecycle = true;
                }
            }
        }

        if let Some(prev) = pending_target.take() {
            self.apply_session_event_run(
                connection_id,
                prev,
                pending_events,
                &mut dirty_sessions,
                &mut dirty_order,
                &mut fallback_dirty,
                window,
                cx,
            );
        }
        workspace_dirty |= self.flush_dirty_session_summaries(
            connection_id,
            &mut dirty_sessions,
            &mut dirty_order,
            &mut fallback_dirty,
            window,
            cx,
        );

        if saw_lifecycle {
            self.sync_workspace_mcp_snapshot();
        }
        // Every dock panel observes `ChatAI`, so notifying it redraws the whole workspace
        // (and defeats the dock's cached panel views). Streaming content only notifies the
        // thread entity, which the session panes displaying it observe.
        if saw_lifecycle || workspace_dirty {
            cx.notify();
        }
    }

    fn classify_session_event(
        &mut self,
        connection_id: ConnectionId,
        event: AgentEvent,
    ) -> ClassifiedEvent {
        match event {
            AgentEvent::SessionEvent { session_id, event } => {
                ClassifiedEvent::Session(SessionRunTarget::Open(session_id), *event)
            }
            AgentEvent::Connecting { .. }
            | AgentEvent::AuthRequired { .. }
            | AgentEvent::AuthInProgress { .. }
            | AgentEvent::AuthStatusUpdated(_)
            | AgentEvent::SessionStatusReported { .. }
            | AgentEvent::SessionOptionsLoaded { .. }
            | AgentEvent::ProvidersListed(_)
            | AgentEvent::Connected { .. }
            | AgentEvent::Disconnected { .. }
            | AgentEvent::SessionCreated { .. }
            | AgentEvent::DelegatedSessionFailed { .. }
            | AgentEvent::SessionResuming { .. }
            | AgentEvent::SessionResumed { .. }
            | AgentEvent::SessionClosed { .. }
            | AgentEvent::SessionsListed { .. }
            | AgentEvent::SessionDeleted { .. }
            | AgentEvent::SessionArchived { .. }
            | AgentEvent::SessionInfoUpdated { .. }
            | AgentEvent::ElicitationCompleted { .. }
            | AgentEvent::McpMessageHandled { .. } => ClassifiedEvent::Lifecycle(event),
            AgentEvent::Error(ref err) => {
                let target_sid = if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.session_list.set_loading(false);
                    if !conn.is_connected() {
                        conn.last_error = Some(err.clone());
                        return ClassifiedEvent::Lifecycle(AgentEvent::McpMessageHandled {
                            server_id: String::new(),
                            method: String::new(),
                            is_error: false,
                        });
                    }
                    conn.active_session_id.clone()
                } else {
                    None
                };
                match target_sid {
                    Some(sid) => ClassifiedEvent::Session(SessionRunTarget::Open(sid), event),
                    None => ClassifiedEvent::Session(SessionRunTarget::Fallback, event),
                }
            }
            // Bare session-scoped event (e.g. from headless UI tests or request-scoped elicitation)
            other => {
                let target_sid = self
                    .connection_by_id(connection_id)
                    .and_then(|c| c.active_session_id.clone());
                match target_sid {
                    Some(sid) => ClassifiedEvent::Session(SessionRunTarget::Open(sid), other),
                    None => ClassifiedEvent::Session(SessionRunTarget::Fallback, other),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_session_event_run(
        &mut self,
        connection_id: ConnectionId,
        target: SessionRunTarget,
        run: Vec<AgentEvent>,
        dirty_sessions: &mut HashMap<String, SessionBatchSummary>,
        dirty_order: &mut Vec<String>,
        fallback_dirty: &mut Option<SessionBatchSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if run.is_empty() {
            return;
        }
        match target {
            SessionRunTarget::Open(session_id) => {
                let was_open = self
                    .connection_by_id(connection_id)
                    .is_some_and(|c| c.open_sessions.contains_key(&session_id));
                if !self.ensure_open_session_on(connection_id, &session_id, window, cx) {
                    return;
                }
                let Some(conn) = self.connection_by_id_mut(connection_id) else {
                    return;
                };
                let Some(session) = conn.open_sessions.get_mut(&session_id) else {
                    return;
                };

                let entry = dirty_sessions.entry(session_id.clone()).or_insert_with(|| {
                    dirty_order.push(session_id.clone());
                    SessionBatchSummary::default()
                });
                entry.opened |= !was_open;

                let viewed_sid = session.viewed_subagent_id.clone();
                session.thread.update(cx, |thread, cx| {
                    for ev in &run {
                        if matches!(ev, AgentEvent::Error(_)) {
                            entry.had_error = true;
                        }
                        if matches!(ev, AgentEvent::SessionState(SessionActivity::Idle { .. })) {
                            if thread.is_running() {
                                entry.finished_running_turn = true;
                            }
                            entry.became_idle = true;
                        }
                        if let AgentEvent::ConfigOptionsUpdated(opts) = ev {
                            entry.latest_config_options = Some(opts.clone());
                        }
                        // Content for a subagent not seen yet creates its thread (a new node
                        // in the sidebar's subagent tree).
                        if let AgentEvent::SubagentEvent { session_id, .. } = ev
                            && thread.find_thread(session_id).is_none()
                        {
                            entry.state_changed = true;
                        }
                        let change = thread.apply_event_for_view(ev, viewed_sid.as_deref());
                        entry.record_change(ev, change);
                    }
                    cx.notify();
                });
            }
            SessionRunTarget::Fallback => {
                let Some(conn) = self.connection_by_id_mut(connection_id) else {
                    return;
                };
                let entry = fallback_dirty.get_or_insert_with(SessionBatchSummary::default);
                let viewed_sid = conn.fallback_session.viewed_subagent_id.clone();
                conn.fallback_session.thread.update(cx, |thread, cx| {
                    for ev in &run {
                        let change = thread.apply_event_for_view(ev, viewed_sid.as_deref());
                        entry.record_change(ev, change);
                    }
                    cx.notify();
                });
            }
        }
    }

    fn flush_dirty_session_summaries(
        &mut self,
        connection_id: ConnectionId,
        dirty_sessions: &mut HashMap<String, SessionBatchSummary>,
        dirty_order: &mut Vec<String>,
        fallback_dirty: &mut Option<SessionBatchSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut workspace_dirty = false;
        let mut queued_dispatches: Vec<(String, crate::thread::queue::QueuedMessage)> = Vec::new();
        let mut pending_notifications: Vec<(String, String)> = Vec::new();
        let mut idle_delegation_sessions: Vec<String> = Vec::new();
        let is_active_conn = self.active_connection_id == connection_id;
        let desktop_notifications = self.settings_store.settings().desktop_notifications;
        let window_active = window.is_window_active();

        for session_id in dirty_order.drain(..) {
            let Some(summary) = dirty_sessions.remove(&session_id) else {
                continue;
            };
            workspace_dirty |= summary.touches_workspace();
            let Some(conn) = self.connection_by_id_mut(connection_id) else {
                continue;
            };
            let agent_name = conn.display_name();
            let is_connected = conn.is_connected();
            let is_focused =
                is_active_conn && conn.active_session_id.as_deref() == Some(session_id.as_str());
            let Some(session) = conn.open_sessions.get_mut(&session_id) else {
                continue;
            };

            if summary.had_error {
                session.message_queue.cancel_pending_steer();
            }
            if let Some(opts) = summary.latest_config_options {
                session.apply_config_options(opts, window, cx);
            }

            let mut is_replaying_now = session.thread.read(cx).is_replaying();
            if summary.reset {
                session.reset_ui_caches(cx);
                let expected_len = session
                    .viewed_thread(session.thread.read(cx))
                    .entries()
                    .len();
                if expected_len > 0 {
                    session
                        .scroller
                        .update(cx, |s, cx| s.reset(expected_len, cx));
                }
            } else {
                if !summary.diff_indices.is_empty() {
                    let mut diff_ix = summary.diff_indices;
                    diff_ix.sort_unstable();
                    diff_ix.dedup();
                    session.sync_tool_diff_indices(&diff_ix, cx);
                }
                if summary.elicitation_dirty {
                    session.sync_active_elicitation(window, cx);
                }
                let view_scope = session.viewed_scope_key().to_string();
                let (auto_changed, expected_len, is_replaying) = {
                    let root = session.thread.read(cx);
                    let viewed = session.viewed_thread(root);
                    let changed = session
                        .entry_view_state
                        .sync_auto_expand_thought(&view_scope, viewed);
                    (changed, viewed.entries().len(), root.is_replaying())
                };
                is_replaying_now = is_replaying;
                if summary.appended.is_some()
                    || !summary.updated_indices.is_empty()
                    || !auto_changed.is_empty()
                {
                    session.sync_scroller_batch(
                        false,
                        summary.appended,
                        &summary.updated_indices,
                        &auto_changed,
                        expected_len,
                        cx,
                    );
                }
                if session.search_open && summary.had_entry_change {
                    session.refresh_search_matches(cx);
                }
                if !is_focused && summary.had_entry_change && !is_replaying && !session.has_unread {
                    session.has_unread = true;
                    workspace_dirty = true;
                }
            }

            if !is_replaying_now {
                let session_label = session
                    .thread
                    .read(cx)
                    .title()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| "Session".to_string());

                if summary.had_attention_request
                    && should_notify(
                        desktop_notifications,
                        is_focused,
                        window_active,
                        NotificationEventKind::AttentionRequired,
                    )
                {
                    pending_notifications.push((
                        format!("{agent_name} — Action required"),
                        format!("{session_label} is waiting for your approval or input."),
                    ));
                } else if summary.finished_running_turn
                    && should_notify(
                        desktop_notifications,
                        is_focused,
                        window_active,
                        NotificationEventKind::TurnCompleted,
                    )
                {
                    pending_notifications.push((
                        format!("{agent_name} — Turn finished"),
                        format!("{session_label} completed its response."),
                    ));
                }
            }

            if is_connected && summary.became_idle && !is_replaying_now {
                idle_delegation_sessions.push(session_id.clone());
                if let Some(queued) = session.message_queue.on_turn_idle() {
                    queued_dispatches.push((session_id, queued));
                }
            }
        }

        if let Some(summary) = fallback_dirty.take()
            && let Some(conn) = self.connection_by_id_mut(connection_id)
        {
            workspace_dirty |= summary.touches_workspace();
            if !summary.diff_indices.is_empty() {
                let mut diff_ix = summary.diff_indices;
                diff_ix.sort_unstable();
                diff_ix.dedup();
                conn.fallback_session.sync_tool_diff_indices(&diff_ix, cx);
            }
            if summary.elicitation_dirty {
                conn.fallback_session.sync_active_elicitation(window, cx);
            }
            let expected_len = conn
                .fallback_session
                .viewed_thread(conn.fallback_session.thread.read(cx))
                .entries()
                .len();
            if summary.reset || summary.appended.is_some() || !summary.updated_indices.is_empty() {
                conn.fallback_session.sync_scroller_batch(
                    summary.reset,
                    summary.appended,
                    &summary.updated_indices,
                    &[],
                    expected_len,
                    cx,
                );
            }
        }

        for (title, body) in pending_notifications {
            cx.background_executor()
                .spawn(send_desktop_notification(title, body))
                .detach();
        }

        if !idle_delegation_sessions.is_empty() {
            for sid in idle_delegation_sessions {
                self.on_delegation_session_idle(connection_id, &sid, cx);
            }
            if connection_id == self.active_connection_id {
                self.refresh_workspace_right_panels(cx);
            }
        }

        for (session_id, queued) in queued_dispatches {
            workspace_dirty = true;
            self.dispatch_prompt_for_session_on(
                connection_id,
                Some(session_id),
                queued.content,
                queued.files,
                queued.skills,
                cx,
            );
        }
        workspace_dirty
    }

    fn apply_lifecycle_event_for(
        &mut self,
        connection_id: ConnectionId,
        event: AgentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &event {
            AgentEvent::Connecting { command } => {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.status = ConnectionStatus::Connecting(command.clone());
                    conn.last_error = None;
                    conn.stderr_tail.clear();
                    conn.fallback_session.thread.update(cx, |t, cx| {
                        t.apply_event(&event);
                        cx.notify();
                    });
                }
            }
            AgentEvent::AuthRequired {
                agent_name,
                agent_version,
                methods,
                message,
            } => {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.status = ConnectionStatus::AuthRequired {
                        agent_name: agent_name.clone(),
                        agent_version: agent_version.clone(),
                        methods: methods.clone(),
                        message: message.clone(),
                        in_progress: None,
                    };
                    for session in conn.open_sessions.values_mut() {
                        session.message_queue.pause();
                    }
                    conn.last_error = None;
                }
                self.on_delegation_connection_failed(
                    connection_id,
                    "Target agent requires authentication before delegation.",
                );
            }
            AgentEvent::AuthInProgress { method_name } => {
                if let Some(conn) = self.connection_by_id_mut(connection_id)
                    && let ConnectionStatus::AuthRequired { in_progress, .. } = &mut conn.status
                {
                    *in_progress = Some(method_name.clone());
                }
            }
            AgentEvent::AuthStatusUpdated(status) => {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.auth_status = Some(status.clone());
                }
            }
            AgentEvent::SessionStatusReported { session_id, status } => {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.remote_session_statuses
                        .insert(session_id.clone(), *status);
                }
            }
            AgentEvent::SessionOptionsLoaded {
                config_options,
                available_commands,
                ..
            } => {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.preopen_options =
                        Some((config_options.clone(), available_commands.clone()));
                }
            }
            AgentEvent::ProvidersListed(providers) => {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.providers = providers.clone();
                }
            }
            AgentEvent::Connected {
                agent_name,
                agent_version,
                session_id,
                config_options,
                auth_methods,
                capabilities,
                ..
            } => {
                let sid = session_id.clone();
                let opts = config_options.clone();
                let connected_cwd = self.connection_by_id_mut(connection_id).map(|conn| {
                    conn.capabilities = capabilities.clone();
                    conn.status = ConnectionStatus::Connected {
                        agent_name: agent_name.clone(),
                        agent_version: agent_version.clone(),
                        auth_methods: auth_methods.clone(),
                    };
                    let cwd = conn.cwd.clone();
                    conn.session_list.ensure_present(&sid, &cwd, None);
                    conn.last_error = None;
                    conn.active_session_id = Some(sid.clone());
                    cwd
                });
                if self.ensure_open_session_on(connection_id, &sid, window, cx)
                    && let Some(conn) = self.connection_by_id_mut(connection_id)
                    && let Some(session) = conn.open_sessions.get_mut(&sid)
                {
                    session.has_unread = false;
                    let change = session.thread.update(cx, |t, cx| {
                        let c = t.apply_event(&event);
                        if t.cwd().is_none()
                            && let Some(dir) = connected_cwd.clone()
                        {
                            t.set_cwd(Some(dir));
                        }
                        cx.notify();
                        c
                    });
                    if matches!(change, ThreadChange::Reset) {
                        session.reset_ui_caches(cx);
                    }
                    session.apply_config_options(opts.clone(), window, cx);
                }
                self.apply_profile_default_config_options_for(connection_id, &sid, &opts, cx);
                if connection_id == self.active_connection_id {
                    self.ensure_workspace_files_scanned(cx);
                }
                if let Some((resume_sid, cwd)) =
                    self.connection_by_id_mut(connection_id).and_then(|c| {
                        c.pending_reconnect_session_id
                            .take()
                            .map(|r| (r, c.cwd.clone()))
                    })
                    && resume_sid != sid
                {
                    let setup = self.session_setup.clone();
                    if let Some(conn) = self.connection_by_id(connection_id) {
                        conn.record_outgoing(
                            "session/resume",
                            format!("{resume_sid} (reconnect)"),
                            cx,
                        );
                        let _ = conn.send(crate::services::agent::AgentRequest::ResumeSession {
                            session_id: resume_sid,
                            cwd,
                            title: None,
                            cursor: None,
                            setup,
                        });
                    }
                }
                self.on_delegation_connected(connection_id, &sid, window, cx);
            }
            AgentEvent::Disconnected { reason } => {
                if self.active_connection_id == connection_id {
                    self.renaming_session_id = None;
                }
                let disconnect_msg = reason
                    .clone()
                    .unwrap_or_else(|| "Target agent disconnected.".to_string());
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    if conn.active_session_id.is_some() {
                        conn.pending_reconnect_session_id = conn.active_session_id.clone();
                    }
                    conn.status = ConnectionStatus::Disconnected;
                    conn.active_profile_id = None;
                    conn.active_session_id = None;
                    conn.auth_status = None;
                    conn.remote_session_statuses.clear();
                    conn.preopen_options = None;
                    conn.providers.clear();
                    conn.open_sessions.clear();
                    conn.collapsed_subagent_nodes.clear();
                    conn.session_list.clear();
                    conn.fallback_session.reset_ui_caches(cx);
                    conn.fallback_session.thread.update(cx, |t, cx| {
                        t.apply_event(&event);
                        cx.notify();
                    });
                    if let Some(reason) = reason {
                        conn.last_error = Some(reason.clone());
                    }
                }
                self.on_delegation_connection_failed(connection_id, &disconnect_msg);
            }
            AgentEvent::SessionCreated {
                session_id,
                cwd,
                config_options,
                delegation_id,
                ..
            } => {
                let sid = session_id.clone();
                let opts = config_options.clone();
                let delegation_id = *delegation_id;
                let session_cwd = self.connection_by_id_mut(connection_id).map(|conn| {
                    let target_cwd = cwd.clone().unwrap_or_else(|| conn.cwd.clone());
                    conn.session_list.ensure_present(&sid, &target_cwd, None);
                    // A session opened in the background for a delegation must not switch
                    // the session the user is looking at on this connection.
                    if delegation_id.is_none() || conn.active_session_id.is_none() {
                        conn.active_session_id = Some(sid.clone());
                    }
                    target_cwd
                });
                if self.ensure_open_session_on(connection_id, &sid, window, cx)
                    && let Some(conn) = self.connection_by_id_mut(connection_id)
                    && let Some(session) = conn.open_sessions.get_mut(&sid)
                {
                    session.has_unread = false;
                    let change = session.thread.update(cx, |t, cx| {
                        let c = t.apply_event(&event);
                        if t.cwd().is_none()
                            && let Some(dir) = session_cwd.clone()
                        {
                            t.set_cwd(Some(dir));
                        }
                        cx.notify();
                        c
                    });
                    if matches!(change, ThreadChange::Reset) {
                        session.reset_ui_caches(cx);
                    }
                    session.apply_config_options(opts, window, cx);
                }
                if connection_id == self.active_connection_id {
                    self.ensure_workspace_files_scanned(cx);
                }
                if let Some(delegation_id) = delegation_id {
                    self.on_delegation_session_ready(
                        delegation_id,
                        connection_id,
                        &sid,
                        window,
                        cx,
                    );
                }
            }
            AgentEvent::DelegatedSessionFailed {
                delegation_id,
                error,
            } => {
                self.on_delegation_session_failed(*delegation_id, error);
            }
            AgentEvent::SessionResuming { session_id, title } => {
                let sid = session_id.clone();
                let session_cwd = self.connection_by_id_mut(connection_id).map(|conn| {
                    let existing_cwd = conn
                        .session_list
                        .find(&sid)
                        .map(|s| s.cwd.clone())
                        .unwrap_or_else(|| conn.cwd.clone());
                    conn.session_list
                        .ensure_present(&sid, &existing_cwd, title.clone());
                    conn.active_session_id = Some(sid.clone());
                    existing_cwd
                });
                if self.ensure_open_session_on(connection_id, &sid, window, cx)
                    && let Some(conn) = self.connection_by_id_mut(connection_id)
                    && let Some(session) = conn.open_sessions.get_mut(&sid)
                {
                    session.has_unread = false;
                    let change = session.thread.update(cx, |t, cx| {
                        let c = t.apply_event(&event);
                        if let Some(dir) = session_cwd.clone() {
                            t.set_cwd(Some(dir));
                        }
                        cx.notify();
                        c
                    });
                    if matches!(change, ThreadChange::Reset) {
                        session.reset_ui_caches(cx);
                    }
                }
                if connection_id == self.active_connection_id {
                    self.ensure_workspace_files_scanned(cx);
                }
            }
            AgentEvent::SessionResumed {
                session_id,
                title,
                config_options,
                ..
            } => {
                let sid = session_id.clone();
                let opts = config_options.clone();
                let session_cwd = self.connection_by_id_mut(connection_id).map(|conn| {
                    let existing_cwd = conn
                        .session_list
                        .find(&sid)
                        .map(|s| s.cwd.clone())
                        .unwrap_or_else(|| conn.cwd.clone());
                    conn.session_list
                        .ensure_present(&sid, &existing_cwd, title.clone());
                    conn.active_session_id = Some(sid.clone());
                    existing_cwd
                });
                if self.ensure_open_session_on(connection_id, &sid, window, cx)
                    && let Some(conn) = self.connection_by_id_mut(connection_id)
                    && let Some(session) = conn.open_sessions.get_mut(&sid)
                {
                    session.has_unread = false;
                    session.thread.update(cx, |t, cx| {
                        t.apply_event(&event);
                        if t.cwd().is_none()
                            && let Some(dir) = session_cwd.clone()
                        {
                            t.set_cwd(Some(dir));
                        }
                        cx.notify();
                    });
                    session.apply_config_options(opts, window, cx);
                }
                if connection_id == self.active_connection_id {
                    self.ensure_workspace_files_scanned(cx);
                }
            }
            AgentEvent::SessionClosed { session_id } => {
                self.remove_open_session_on(connection_id, session_id);
            }
            AgentEvent::SessionsListed {
                sessions,
                next_cursor,
                append,
            } => {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.session_list
                        .apply_listed(sessions.clone(), next_cursor.clone(), *append);
                    if let Some(active_sid) = conn.active_session_id().map(str::to_string) {
                        let active_title = conn
                            .active_session()
                            .thread
                            .read(cx)
                            .title()
                            .map(str::to_string);
                        let cwd = conn.cwd.clone();
                        conn.session_list
                            .ensure_present(&active_sid, &cwd, active_title);
                    }
                }
            }
            AgentEvent::SessionDeleted { session_id } => {
                if self.active_connection_id == connection_id
                    && self.renaming_session_id.as_deref() == Some(session_id.as_str())
                {
                    self.renaming_session_id = None;
                }
                let pin_scope = self
                    .connection_by_id(connection_id)
                    .map(|c| c.pin_scope_key())
                    .unwrap_or_else(|| "default".to_string());
                if self
                    .settings_store
                    .settings_mut()
                    .unpin_session_for(&pin_scope, session_id)
                {
                    self.persist_settings(cx);
                }
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.session_list.remove(session_id);
                }
                self.remove_open_session_on(connection_id, session_id);
            }
            AgentEvent::SessionArchived {
                session_id,
                archived,
            } => {
                let pin_scope = self
                    .connection_by_id(connection_id)
                    .map(|c| c.pin_scope_key())
                    .unwrap_or_else(|| "default".to_string());
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.session_list.set_archived(session_id, *archived);
                }
                if *archived {
                    if self
                        .settings_store
                        .settings_mut()
                        .unpin_session_for(&pin_scope, session_id)
                    {
                        self.persist_settings(cx);
                    }
                    self.remove_open_session_on(connection_id, session_id);
                }
            }
            AgentEvent::SessionInfoUpdated {
                session_id,
                title,
                updated_at,
            } => {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    conn.session_list
                        .apply_info_update(session_id, title, updated_at);
                    if let Some(session) = conn.open_sessions.get(session_id) {
                        session.thread.update(cx, |t, cx| {
                            t.apply_event(&event);
                            cx.notify();
                        });
                    }
                }
            }
            AgentEvent::ElicitationCompleted { .. } => {
                if let Some(conn) = self.connection_by_id_mut(connection_id) {
                    for session in conn.open_sessions.values_mut() {
                        let change = session.thread.update(cx, |t, cx| {
                            let c = t.apply_event(&event);
                            cx.notify();
                            c
                        });
                        if !matches!(change, ThreadChange::None) {
                            session.sync_active_elicitation(window, cx);
                        }
                    }
                    let fb_change = conn.fallback_session.thread.update(cx, |t, cx| {
                        let c = t.apply_event(&event);
                        cx.notify();
                        c
                    });
                    if !matches!(fb_change, ThreadChange::None) {
                        conn.fallback_session.sync_active_elicitation(window, cx);
                    }
                }
            }
            AgentEvent::McpMessageHandled { .. } => {}
            _ => {}
        }
    }

    fn remove_open_session_on(&mut self, connection_id: ConnectionId, session_id: &str) {
        let Some(conn) = self.connection_by_id_mut(connection_id) else {
            return;
        };
        conn.open_sessions.remove(session_id);
        conn.collapsed_subagent_nodes.remove(session_id);
        if conn.active_session_id.as_deref() == Some(session_id) {
            let next = conn.open_sessions.keys().next().cloned();
            conn.active_session_id = next.clone();
            if let Some(next_sid) = next
                && let Some(s) = conn.open_sessions.get_mut(&next_sid)
            {
                s.has_unread = false;
            }
        }
    }
}

enum ClassifiedEvent {
    Session(SessionRunTarget, AgentEvent),
    Lifecycle(AgentEvent),
}

fn short_sid(sid: &str) -> &str {
    sid.get(..8).unwrap_or(sid)
}

fn describe_incoming_event(event: &AgentEvent) -> (DebugDirection, &'static str, String) {
    match event {
        AgentEvent::Connecting { command } => {
            (DebugDirection::System, "connecting", command.clone())
        }
        AgentEvent::AuthRequired { agent_name, .. } => (
            DebugDirection::Incoming,
            "auth_required",
            agent_name.clone(),
        ),
        AgentEvent::AuthInProgress { method_name } => {
            (DebugDirection::System, "auth_login", method_name.clone())
        }
        AgentEvent::AuthStatusUpdated(status) => (
            DebugDirection::Incoming,
            "auth/status",
            format!(
                "{} ({} account(s))",
                status.state.label(),
                status.accounts.len()
            ),
        ),
        AgentEvent::SessionStatusReported { session_id, status } => (
            DebugDirection::Incoming,
            "session/status",
            format!("{} -> {}", short_sid(session_id), status.label()),
        ),
        AgentEvent::SessionOptionsLoaded {
            session_id,
            config_options,
            available_commands,
        } => (
            DebugDirection::Incoming,
            "session/options",
            format!(
                "{}: {} option(s), {} command(s)",
                session_id.as_deref().map(short_sid).unwrap_or("new"),
                config_options.len(),
                available_commands.len()
            ),
        ),
        AgentEvent::ProvidersListed(providers) => (
            DebugDirection::Incoming,
            "providers/list",
            format!("{} provider(s)", providers.len()),
        ),
        AgentEvent::Connected {
            agent_name,
            session_id,
            ..
        } => (
            DebugDirection::Incoming,
            "connected",
            format!("{agent_name} (session {session_id})"),
        ),
        AgentEvent::Disconnected { reason } => (
            DebugDirection::System,
            "disconnected",
            reason.clone().unwrap_or_else(|| "clean".to_string()),
        ),
        AgentEvent::SessionCreated { session_id, .. } => {
            (DebugDirection::Incoming, "session/new", session_id.clone())
        }
        AgentEvent::DelegatedSessionFailed {
            delegation_id,
            error,
        } => (
            DebugDirection::System,
            "session/new",
            format!("delegation #{delegation_id} failed: {error}"),
        ),
        AgentEvent::SessionResuming { session_id, .. } => (
            DebugDirection::System,
            "session/resume",
            format!("replaying {session_id}"),
        ),
        AgentEvent::SessionResumed { session_id, .. } => (
            DebugDirection::Incoming,
            "session/resumed",
            session_id.clone(),
        ),
        AgentEvent::SessionClosed { session_id } => (
            DebugDirection::Incoming,
            "session/close",
            session_id.clone(),
        ),
        AgentEvent::SessionEvent {
            session_id,
            event: inner,
        } => {
            let (dir, kind, sum) = describe_incoming_event(inner);
            (dir, kind, format!("[{}] {sum}", short_sid(session_id)))
        }
        AgentEvent::SessionsListed {
            sessions,
            next_cursor,
            ..
        } => (
            DebugDirection::Incoming,
            "session/list",
            format!(
                "{} session(s){}",
                sessions.len(),
                if next_cursor.is_some() {
                    " (+more)"
                } else {
                    ""
                }
            ),
        ),
        AgentEvent::SessionDeleted { session_id } => (
            DebugDirection::Incoming,
            "session/delete",
            session_id.clone(),
        ),
        AgentEvent::SessionArchived {
            session_id,
            archived,
        } => (
            DebugDirection::Incoming,
            if *archived {
                "session/archive"
            } else {
                "session/unarchive"
            },
            session_id.clone(),
        ),
        AgentEvent::SessionInfoUpdated { session_id, .. } => (
            DebugDirection::Incoming,
            "session_info_update",
            session_id.clone(),
        ),
        AgentEvent::PromptAccepted { message_id } => (
            DebugDirection::Incoming,
            "prompt_accepted",
            message_id.clone(),
        ),
        AgentEvent::UserMessageChunk { message_id, text } => (
            DebugDirection::Incoming,
            "user_message_chunk",
            format!("{message_id} (+{} chars)", text.len()),
        ),
        AgentEvent::UserMessagePatch { message_id, .. } => {
            (DebugDirection::Incoming, "user_message", message_id.clone())
        }
        AgentEvent::AgentMessageChunk { message_id, text } => (
            DebugDirection::Incoming,
            "agent_message_chunk",
            format!("{message_id} (+{} chars)", text.len()),
        ),
        AgentEvent::AgentImageChunk {
            message_id,
            mime_type,
            ..
        } => (
            DebugDirection::Incoming,
            "agent_image",
            format!("{message_id} ({mime_type})"),
        ),
        AgentEvent::AgentMessagePatch { message_id, .. } => (
            DebugDirection::Incoming,
            "agent_message",
            message_id.clone(),
        ),
        AgentEvent::AgentThoughtChunk { message_id, text } => (
            DebugDirection::Incoming,
            "agent_thought_chunk",
            format!("{message_id} (+{} chars)", text.len()),
        ),
        AgentEvent::AgentThoughtPatch { message_id, .. } => (
            DebugDirection::Incoming,
            "agent_thought",
            message_id.clone(),
        ),
        AgentEvent::ToolCallUpdate { id, .. } => {
            (DebugDirection::Incoming, "tool_call_update", id.clone())
        }
        AgentEvent::ToolCallContentChunk { id, .. } => (
            DebugDirection::Incoming,
            "tool_call_content_chunk",
            id.clone(),
        ),
        AgentEvent::TerminalUpdated { terminal_id, .. } => (
            DebugDirection::Incoming,
            "terminal_update",
            terminal_id.clone(),
        ),
        AgentEvent::TerminalOutputChunk { terminal_id, bytes } => (
            DebugDirection::Incoming,
            "terminal_output_chunk",
            format!("{terminal_id} (+{} bytes)", bytes.len()),
        ),
        AgentEvent::CompactionUpdate { id, .. } => {
            (DebugDirection::Incoming, "compaction_update", id.clone())
        }
        AgentEvent::CompactionSummaryChunk { id, text } => (
            DebugDirection::Incoming,
            "compaction_summary_chunk",
            format!("{id} (+{} chars)", text.len()),
        ),
        AgentEvent::SessionState(activity) => (
            DebugDirection::Incoming,
            "state_update",
            match activity {
                SessionActivity::Running => "running".to_string(),
                SessionActivity::RequiresAction => "requires_action".to_string(),
                SessionActivity::Idle { stop_reason } => {
                    format!("idle ({})", stop_reason.as_deref().unwrap_or("none"))
                }
            },
        ),
        AgentEvent::ReplayComplete => (
            DebugDirection::Incoming,
            "replay_complete",
            "history replayed".to_string(),
        ),
        AgentEvent::ConfigOptionsUpdated(opts) => (
            DebugDirection::Incoming,
            "config_option_update",
            format!("{} option(s)", opts.len()),
        ),
        AgentEvent::AvailableCommandsUpdated(cmds) => (
            DebugDirection::Incoming,
            "available_commands_update",
            format!("{} command(s)", cmds.len()),
        ),
        AgentEvent::PromptSuggestionsUpdated(suggestions) => (
            DebugDirection::Incoming,
            "prompt_suggestions_update",
            format!("{} suggestion(s)", suggestions.len()),
        ),
        AgentEvent::CursorUpdated { session_id, cursor } => (
            DebugDirection::Incoming,
            "cursor_update",
            format!("{session_id} -> {}", cursor.as_deref().unwrap_or("none")),
        ),
        AgentEvent::UsageUpdated { used, size, .. } => (
            DebugDirection::Incoming,
            "usage_update",
            format!("{used} / {size} tokens"),
        ),
        AgentEvent::TurnTokenUsage(u) => (
            DebugDirection::Incoming,
            "turn_token_usage",
            format!(
                "total={} in={} out={}",
                u.total_tokens, u.input_tokens, u.output_tokens
            ),
        ),
        AgentEvent::PlanUpdated(p) => (DebugDirection::Incoming, "plan_update", p.plan_id.clone()),
        AgentEvent::PlanRemoved { plan_id } => {
            (DebugDirection::Incoming, "plan_removed", plan_id.clone())
        }
        AgentEvent::PermissionRequested(p) => (
            DebugDirection::Incoming,
            "request_permission",
            format!("#{} {}", p.request_id, p.title),
        ),
        AgentEvent::PermissionCancelled { request_id } => (
            DebugDirection::Incoming,
            "$/cancel_request",
            format!("permission #{request_id}"),
        ),
        AgentEvent::ElicitationRequested(e) => (
            DebugDirection::Incoming,
            "elicitation/create",
            format!("#{} {}", e.request_id, e.message),
        ),
        AgentEvent::ElicitationCancelled { request_id } => (
            DebugDirection::Incoming,
            "$/cancel_request",
            format!("elicitation #{request_id}"),
        ),
        AgentEvent::ElicitationCompleted { elicitation_id } => (
            DebugDirection::Incoming,
            "elicitation/complete",
            elicitation_id.clone(),
        ),
        AgentEvent::SubagentUpdated {
            parent_session_id,
            session_id,
            title,
            ..
        } => (
            DebugDirection::Incoming,
            "subagent_update",
            match title {
                FieldPatch::Set(t) => format!("{parent_session_id} -> {session_id} ({t})"),
                _ => format!("{parent_session_id} -> {session_id}"),
            },
        ),
        AgentEvent::SessionMessagePatch { message_id, .. } => (
            DebugDirection::Incoming,
            "session_message",
            message_id.clone(),
        ),
        AgentEvent::SessionMessageChunk { message_id, text } => (
            DebugDirection::Incoming,
            "session_message_chunk",
            format!("{message_id} (+{} chars)", text.len()),
        ),
        AgentEvent::SubagentEvent { session_id, event } => (
            DebugDirection::Incoming,
            "subagent/update",
            format!("{session_id}: {}", summarize_subagent_event(event)),
        ),
        AgentEvent::McpMessageHandled {
            server_id,
            method,
            is_error,
        } => (
            DebugDirection::Incoming,
            "mcp/message",
            format!(
                "{server_id}: {method}{}",
                if *is_error { " (error)" } else { "" }
            ),
        ),
        AgentEvent::Notice(msg) => (DebugDirection::Incoming, "notice", msg.clone()),
        AgentEvent::Error(err) => (DebugDirection::System, "error", err.clone()),
        AgentEvent::AgentStderr(line) => (DebugDirection::Stderr, "stderr", line.clone()),
    }
}

fn summarize_subagent_event(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentMessageChunk { .. } => "agent_message_chunk",
        AgentEvent::AgentMessagePatch { .. } => "agent_message",
        AgentEvent::AgentThoughtChunk { .. } => "agent_thought_chunk",
        AgentEvent::AgentThoughtPatch { .. } => "agent_thought",
        AgentEvent::ToolCallUpdate { .. } => "tool_call_update",
        AgentEvent::ToolCallContentChunk { .. } => "tool_call_content_chunk",
        AgentEvent::TerminalUpdated { .. } => "terminal_update",
        AgentEvent::TerminalOutputChunk { .. } => "terminal_output_chunk",
        AgentEvent::SessionState(_) => "state_update",
        AgentEvent::SubagentUpdated { .. } => "subagent_update",
        AgentEvent::SessionMessagePatch { .. } => "session_message",
        AgentEvent::SessionMessageChunk { .. } => "session_message_chunk",
        AgentEvent::UsageUpdated { .. } => "usage_update",
        AgentEvent::PlanUpdated(_) => "plan_update",
        AgentEvent::PlanRemoved { .. } => "plan_removed",
        AgentEvent::Notice(_) => "notice",
        _ => "update",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent::FieldPatch;

    fn chunk() -> AgentEvent {
        AgentEvent::AgentMessageChunk {
            message_id: "m1".into(),
            text: "hi".into(),
        }
    }

    #[test]
    fn content_only_batches_do_not_touch_the_workspace() {
        let mut summary = SessionBatchSummary::default();
        summary.record_change(&chunk(), ThreadChange::Updated(0));
        summary.record_change(
            &AgentEvent::SubagentEvent {
                session_id: "sub".into(),
                event: Box::new(chunk()),
            },
            ThreadChange::Updated(1),
        );
        assert!(!summary.touches_workspace());
    }

    #[test]
    fn state_and_subagent_lifecycle_touch_the_workspace_even_as_entry_updates() {
        // A subagent's state reaches the root as `Updated(ix)` of the tool call referencing
        // it, yet the sidebar's subagent tree shows it.
        let subagent_state = AgentEvent::SubagentEvent {
            session_id: "sub".into(),
            event: Box::new(AgentEvent::SessionState(SessionActivity::Running)),
        };
        let subagent_updated = AgentEvent::SubagentUpdated {
            parent_session_id: "root".into(),
            session_id: "sub".into(),
            title: FieldPatch::Set("Explore".into()),
            description: FieldPatch::Unchanged,
            state: FieldPatch::Unchanged,
            cwd: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        };
        for event in [subagent_state, subagent_updated] {
            let mut summary = SessionBatchSummary::default();
            summary.record_change(&event, ThreadChange::Updated(0));
            assert!(summary.touches_workspace(), "{event:?}");
        }

        let mut summary = SessionBatchSummary::default();
        summary.record_change(
            &AgentEvent::UsageUpdated {
                used: 10,
                size: 100,
                cost: FieldPatch::Unchanged,
            },
            ThreadChange::StateOnly,
        );
        assert!(summary.touches_workspace());
    }
}
