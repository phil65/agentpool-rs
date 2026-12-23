//! UI-framework-agnostic event batching, classification, and debug-log summarization.

use std::ops::Range;

use crate::{
    services::agent::{AgentEvent, ConfigOptionUi, FieldPatch, SessionActivity},
    thread::{DebugDirection, ThreadChange},
};

/// Accumulated per-session UI work across a coalesced batch of events.
#[derive(Default)]
pub struct SessionBatchSummary {
    pub reset: bool,
    pub appended: Option<Range<usize>>,
    pub updated_indices: Vec<usize>,
    pub diff_indices: Vec<usize>,
    pub elicitation_dirty: bool,
    pub latest_config_options: Option<Vec<ConfigOptionUi>>,
    pub became_idle: bool,
    pub finished_running_turn: bool,
    pub had_attention_request: bool,
    pub had_error: bool,
    pub had_entry_change: bool,
    /// Thread state outside its entries changed (status, usage, plan, title, ...).
    pub state_changed: bool,
    /// The session was opened in the workspace by this batch.
    pub opened: bool,
}

/// Events that only change a thread's transcript entries (text, tool calls, terminals,
/// compactions), which only the panes displaying the thread show. Everything else (state,
/// usage, plans, subagent lifecycle, permissions, ...) may show elsewhere in the workspace,
/// so the classification errs towards a full redraw for anything not listed here.
pub fn is_transcript_content_event(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::PromptAccepted { .. }
        | AgentEvent::UserMessageChunk { .. }
        | AgentEvent::UserMessagePatch { .. }
        | AgentEvent::AgentMessageChunk { .. }
        | AgentEvent::AgentImageChunk { .. }
        | AgentEvent::AgentAudioChunk { .. }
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

pub fn event_requests_attention(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::PermissionRequested(_) | AgentEvent::ElicitationRequested(_) => true,
        AgentEvent::SubagentEvent { event, .. } | AgentEvent::SessionEvent { event, .. } => {
            event_requests_attention(event)
        }
        _ => false,
    }
}

/// Whether `event` may add or update tool-call diff blocks.
pub fn event_touches_diffs(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::ToolCallUpdate { .. } | AgentEvent::ToolCallContentChunk { .. } => true,
        AgentEvent::SubagentEvent { event, .. } | AgentEvent::SessionEvent { event, .. } => {
            event_touches_diffs(event)
        }
        _ => false,
    }
}

/// Whether `event` adds, cancels, or completes a form/URL elicitation.
pub fn event_touches_elicitations(event: &AgentEvent) -> bool {
    match event {
        AgentEvent::ElicitationRequested(_)
        | AgentEvent::ElicitationCancelled { .. }
        | AgentEvent::ElicitationCompleted { .. } => true,
        AgentEvent::SubagentEvent { event, .. } | AgentEvent::SessionEvent { event, .. } => {
            event_touches_elicitations(event)
        }
        _ => false,
    }
}

impl SessionBatchSummary {
    /// Whether this batch changed anything beyond the session's transcript entries, which
    /// views other than the session's own panes (sidebar, status bar, tabs, composer) show.
    /// Pure content streaming returns `false`: only the panes displaying the thread redraw.
    pub fn touches_workspace(&self) -> bool {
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

    pub fn record_change(&mut self, event: &AgentEvent, change: ThreadChange) {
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

fn short_sid(sid: &str) -> &str {
    sid.get(..8).unwrap_or(sid)
}

/// Format an incoming [`AgentEvent`] into a compact `(direction, kind, summary)` debug-log tuple.
pub fn describe_incoming_event(event: &AgentEvent) -> (DebugDirection, &'static str, String) {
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
        AgentEvent::QuotaUpdated(pools) => (
            DebugDirection::Incoming,
            "quota/status",
            format!("{} pool(s)", pools.len()),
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
        AgentEvent::Initialized { agent_name, .. } => {
            (DebugDirection::Incoming, "initialized", agent_name.clone())
        }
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
        AgentEvent::PromptRejected { error, .. } => {
            (DebugDirection::Incoming, "prompt_rejected", error.clone())
        }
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
        AgentEvent::AgentAudioChunk {
            message_id,
            mime_type,
            ..
        } => (
            DebugDirection::Incoming,
            "agent_audio",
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
        AgentEvent::BackgroundWorkUpdated(items) => (
            DebugDirection::Incoming,
            "background_work",
            format!("{} active", items.len()),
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
        AgentEvent::CursorUpdated {
            session_id, cursor, ..
        } => (
            DebugDirection::Incoming,
            "cursor_update",
            format!("{session_id} -> {}", cursor.as_deref().unwrap_or("none")),
        ),
        AgentEvent::SessionRewound {
            session_id,
            cursor_id,
        } => (
            DebugDirection::Incoming,
            "session_rewound",
            format!("{session_id} -> {cursor_id}"),
        ),
        AgentEvent::UsageUpdated { used, size, .. } => {
            let fmt_patch = |p: &FieldPatch<u64>| match p {
                FieldPatch::Set(v) => v.to_string(),
                FieldPatch::Clear => "clear".to_string(),
                FieldPatch::Unchanged => "-".to_string(),
            };
            (
                DebugDirection::Incoming,
                "usage_update",
                format!("{} / {} tokens", fmt_patch(used), fmt_patch(size)),
            )
        }
        AgentEvent::TokenUsage(u) => {
            let count = |n: Option<u64>| n.map_or_else(|| "-".to_string(), |n| n.to_string());
            (
                DebugDirection::Incoming,
                "token_usage",
                format!(
                    "total={} in={} out={}",
                    u.total_tokens,
                    count(u.input_tokens),
                    count(u.output_tokens)
                ),
            )
        }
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

pub fn summarize_subagent_event(event: &AgentEvent) -> &'static str {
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
        AgentEvent::BackgroundWorkUpdated(_) => "background_work",
        AgentEvent::SubagentUpdated { .. } => "subagent_update",
        AgentEvent::SessionMessagePatch { .. } => "session_message",
        AgentEvent::SessionMessageChunk { .. } => "session_message_chunk",
        AgentEvent::UsageUpdated { .. } => "usage_update",
        AgentEvent::PlanUpdated(_) => "plan_update",
        AgentEvent::PlanRemoved { .. } => "plan_removed",
        AgentEvent::SessionRewound { .. } => "session_rewound",
        AgentEvent::Notice(_) => "notice",
        _ => "update",
    }
}

/// Merge consecutive streaming chunks targeting the same message or terminal in-place.
///
/// Reduces per-frame UI churn and memory pressure when a fast agent emits many small
/// deltas (e.g. token-by-token text/thought chunks or byte-by-byte terminal output)
/// between UI wakeups.
pub fn coalesce_agent_events(events: &mut Vec<AgentEvent>) {
    if events.len() <= 1 {
        return;
    }
    let drained = std::mem::take(events);
    let mut out = Vec::with_capacity(drained.len());
    for ev in drained {
        if let Some(last) = out.last_mut()
            && try_coalesce_event(last, &ev)
        {
            continue;
        }
        out.push(ev);
    }
    *events = out;
}

fn try_coalesce_event(prev: &mut AgentEvent, next: &AgentEvent) -> bool {
    match (prev, next) {
        (
            AgentEvent::AgentMessageChunk {
                message_id: a_id,
                text: a_text,
            },
            AgentEvent::AgentMessageChunk {
                message_id: b_id,
                text: b_text,
            },
        ) if a_id == b_id => {
            a_text.push_str(b_text);
            true
        }
        (
            AgentEvent::AgentThoughtChunk {
                message_id: a_id,
                text: a_text,
            },
            AgentEvent::AgentThoughtChunk {
                message_id: b_id,
                text: b_text,
            },
        ) if a_id == b_id => {
            a_text.push_str(b_text);
            true
        }
        (
            AgentEvent::UserMessageChunk {
                message_id: a_id,
                text: a_text,
            },
            AgentEvent::UserMessageChunk {
                message_id: b_id,
                text: b_text,
            },
        ) if a_id == b_id => {
            a_text.push_str(b_text);
            true
        }
        (
            AgentEvent::CompactionSummaryChunk {
                id: a_id,
                text: a_text,
            },
            AgentEvent::CompactionSummaryChunk {
                id: b_id,
                text: b_text,
            },
        ) if a_id == b_id => {
            a_text.push_str(b_text);
            true
        }
        (
            AgentEvent::SessionMessageChunk {
                message_id: a_id,
                text: a_text,
            },
            AgentEvent::SessionMessageChunk {
                message_id: b_id,
                text: b_text,
            },
        ) if a_id == b_id => {
            a_text.push_str(b_text);
            true
        }
        (
            AgentEvent::TerminalOutputChunk {
                terminal_id: a_id,
                bytes: a_bytes,
            },
            AgentEvent::TerminalOutputChunk {
                terminal_id: b_id,
                bytes: b_bytes,
            },
        ) if a_id == b_id => {
            a_bytes.extend_from_slice(b_bytes);
            true
        }
        (
            AgentEvent::SessionEvent {
                session_id: a_sid,
                event: a_ev,
            },
            AgentEvent::SessionEvent {
                session_id: b_sid,
                event: b_ev,
            },
        ) if a_sid == b_sid => try_coalesce_event(a_ev, b_ev),
        (
            AgentEvent::SubagentEvent {
                session_id: a_sid,
                event: a_ev,
            },
            AgentEvent::SubagentEvent {
                session_id: b_sid,
                event: b_ev,
            },
        ) if a_sid == b_sid => try_coalesce_event(a_ev, b_ev),
        _ => false,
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
                used: FieldPatch::Set(10),
                size: FieldPatch::Set(100),
                cost: FieldPatch::Unchanged,
                cumulative: FieldPatch::Unchanged,
            },
            ThreadChange::StateOnly,
        );
        assert!(summary.touches_workspace());
    }

    #[test]
    fn coalesce_merges_consecutive_matching_chunks_and_preserves_boundaries() {
        let mut events = vec![
            AgentEvent::SessionEvent {
                session_id: "s1".into(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "m1".into(),
                    text: "Hel".into(),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: "s1".into(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "m1".into(),
                    text: "lo!".into(),
                }),
            },
            // Different session: must not merge.
            AgentEvent::SessionEvent {
                session_id: "s2".into(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "m1".into(),
                    text: "other".into(),
                }),
            },
            // Nested subagent terminal chunks: must merge.
            AgentEvent::SessionEvent {
                session_id: "s1".into(),
                event: Box::new(AgentEvent::SubagentEvent {
                    session_id: "sub1".into(),
                    event: Box::new(AgentEvent::TerminalOutputChunk {
                        terminal_id: "t1".into(),
                        bytes: b"abc".to_vec(),
                    }),
                }),
            },
            AgentEvent::SessionEvent {
                session_id: "s1".into(),
                event: Box::new(AgentEvent::SubagentEvent {
                    session_id: "sub1".into(),
                    event: Box::new(AgentEvent::TerminalOutputChunk {
                        terminal_id: "t1".into(),
                        bytes: b"def".to_vec(),
                    }),
                }),
            },
        ];

        coalesce_agent_events(&mut events);
        assert_eq!(events.len(), 3);

        match &events[0] {
            AgentEvent::SessionEvent { session_id, event } => {
                assert_eq!(session_id, "s1");
                assert!(matches!(
                    event.as_ref(),
                    AgentEvent::AgentMessageChunk { message_id, text }
                        if message_id == "m1" && text == "Hello!"
                ));
            }
            other => panic!("unexpected event[0]: {other:?}"),
        }
        match &events[2] {
            AgentEvent::SessionEvent { event, .. } => match event.as_ref() {
                AgentEvent::SubagentEvent { event, .. } => assert!(matches!(
                    event.as_ref(),
                    AgentEvent::TerminalOutputChunk { terminal_id, bytes }
                        if terminal_id == "t1" && bytes == b"abcdef"
                )),
                other => panic!("unexpected subagent event: {other:?}"),
            },
            other => panic!("unexpected event[2]: {other:?}"),
        }
    }
}
