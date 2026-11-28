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

/// Maximum number of queued ACP events coalesced into a single GPUI update pass.
const MAX_EVENT_BATCH: usize = 64;

/// Foreground task receiving ACP v2 events and updating the `ChatAI` view.
///
/// Drains up to [`MAX_EVENT_BATCH`] immediately ready events per wakeup so rapid
/// multi-session / subagent streaming coalesces into a single GPUI frame notify.
pub async fn handle_incoming(
    this: WeakEntity<ChatAI>,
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
            chat.handle_agent_events(batch, window, cx);
        });
        if updated.is_err() {
            break;
        }
    }
}
