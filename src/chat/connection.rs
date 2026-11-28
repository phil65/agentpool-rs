//! Connection-scoped ACP state (`AgentConnection`), cleanly separated from per-session
//! conversation state so future multi-connection workspaces can host multiple agents side-by-side.

use async_channel::Sender;
use gpui_kit::{Context, Entity};

use crate::{
    services::agent::{AgentRequest, ConnectionStatus},
    thread::{DebugDirection, DebugLog, SessionListState},
};

/// Connection-level runtime state for one ACP v2 agent subprocess/transport.
pub(crate) struct AgentConnection {
    pub(crate) request_tx: Sender<AgentRequest>,
    pub(crate) status: ConnectionStatus,
    pub(crate) active_profile_id: Option<String>,
    pub(crate) session_list: SessionListState,
    pub(crate) debug_log: Entity<DebugLog>,
    pub(crate) last_error: Option<String>,
}

impl AgentConnection {
    pub(crate) fn new(
        request_tx: Sender<AgentRequest>,
        session_list: SessionListState,
        debug_log: Entity<DebugLog>,
    ) -> Self {
        Self {
            request_tx,
            status: ConnectionStatus::Disconnected,
            active_profile_id: None,
            session_list,
            debug_log,
            last_error: None,
        }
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
        self.status.active_session_id()
    }

    pub(crate) fn set_active_session_id(&mut self, sid: String) {
        if let ConnectionStatus::Connected {
            session_id: current,
            ..
        } = &mut self.status
        {
            *current = sid;
        }
    }

    pub(crate) fn send(&self, request: AgentRequest) -> Result<(), async_channel::TrySendError<AgentRequest>> {
        self.request_tx.try_send(request)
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
}
