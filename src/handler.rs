//! Background and foreground event loops bridging GPUI and the ACP v2 worker.

use async_channel::{Receiver, Sender};
use gpui_kit::{AsyncWindowContext, WeakEntity};

use crate::{
    chat::ChatAI,
    services::agent::{AgentEvent, AgentRequest, run_acp_worker},
};

/// Background task driving the ACP v2 agent connection and subprocess.
pub async fn handle_outgoing(request_rx: Receiver<AgentRequest>, event_tx: Sender<AgentEvent>) {
    run_acp_worker(request_rx, event_tx).await;
}

/// Foreground task receiving ACP v2 events and updating the `ChatAI` view.
pub async fn handle_incoming(
    this: WeakEntity<ChatAI>,
    event_rx: Receiver<AgentEvent>,
    cx: &mut AsyncWindowContext,
) {
    while let Ok(event) = event_rx.recv().await {
        let updated = this.update_in(cx, |chat, window, cx| {
            chat.handle_agent_event(event, window, cx);
        });
        if updated.is_err() {
            break;
        }
    }
}
