//! Background and foreground event loops bridging GPUI and ACP v2 workers.

use async_channel::{Receiver, Sender};
use gpui_kit::{AsyncWindowContext, WeakEntity};

use crate::{
    chat::{ChatAI, ConnectionId},
    services::{
        agent::{AgentEvent, AgentRequest, run_acp_worker_with_workspace_mcp},
        workspace_mcp::WorkspaceMcpServer,
    },
};

/// Background task driving one ACP v2 agent connection and subprocess.
#[cfg(test)]
pub async fn handle_outgoing(request_rx: Receiver<AgentRequest>, event_tx: Sender<AgentEvent>) {
    handle_outgoing_with_workspace_mcp(request_rx, event_tx, None).await;
}

/// Background task driving one ACP v2 agent connection with optional built-in
/// in-process `agentpool-workspace` MCP server support.
pub async fn handle_outgoing_with_workspace_mcp(
    request_rx: Receiver<AgentRequest>,
    event_tx: Sender<AgentEvent>,
    workspace_mcp: Option<WorkspaceMcpServer>,
) {
    run_acp_worker_with_workspace_mcp(request_rx, event_tx, workspace_mcp).await;
}

/// Maximum number of queued ACP events coalesced into a single GPUI update pass.
const MAX_EVENT_BATCH: usize = 64;

/// Foreground task receiving ACP v2 events for one connection and updating `ChatAI`.
///
/// Drains up to [`MAX_EVENT_BATCH`] immediately ready events per wakeup so rapid
/// multi-connection / multi-session / subagent streaming coalesces into a single
/// GPUI frame notify.
pub async fn handle_incoming(
    this: WeakEntity<ChatAI>,
    connection_id: ConnectionId,
    event_rx: Receiver<AgentEvent>,
    cx: &mut AsyncWindowContext,
) {
    while let Ok(first) = event_rx.recv().await {
        let mut batch = Vec::with_capacity(8);
        batch.push(first);
        while batch.len() < MAX_EVENT_BATCH {
            match event_rx.try_recv() {
                Ok(ev) => batch.push(ev),
                Err(_) => break,
            }
        }
        let updated = this.update_in(cx, |chat, window, cx| {
            chat.handle_agent_events_for(connection_id, batch, window, cx);
        });
        if updated.is_err() {
            break;
        }
    }
}
