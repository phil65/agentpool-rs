//! Minimal headless CLI demonstrating `agentpool-core` with zero UI dependencies
//! (and compiling even with `--no-default-features`).
//!
//! Usage:
//! ```sh
//! cargo run -p agentpool-core --no-default-features --example headless_cli -- \
//!     "agentpool serve-acp" "Summarize the files in this directory"
//! ```

use std::io::{self, Write};
use std::path::PathBuf;

use agentpool_core::{
    services::agent::{
        AgentEvent, AgentLaunchTarget, PermissionDecision, SessionSetupOptions, run_acp_worker,
    },
    workspace::{ConnectionEventEffect, HeadlessConnection},
};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(agent_cmd) = args.next() else {
        eprintln!("Usage: headless_cli <agent-command> <prompt>");
        std::process::exit(2);
    };
    let prompt = args.collect::<Vec<_>>().join(" ");
    if prompt.trim().is_empty() {
        eprintln!("Usage: headless_cli <agent-command> <prompt>");
        std::process::exit(2);
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    smol::block_on(async move {
        let (req_tx, req_rx) = async_channel::unbounded();
        let (ev_tx, ev_rx) = async_channel::unbounded();

        let worker = smol::spawn(run_acp_worker(req_rx, ev_tx));
        let mut conn = HeadlessConnection::new(1, "CLI", cwd, req_tx);
        conn.connect(
            AgentLaunchTarget::CommandLine(agent_cmd),
            SessionSetupOptions::default(),
        );

        let mut prompt_sent = false;
        while let Ok(event) = ev_rx.recv().await {
            // Stream assistant text directly to stdout as chunks arrive.
            print_streaming_chunk(&event);

            match conn.apply_event(event) {
                ConnectionEventEffect::Connected { session_id } if !prompt_sent => {
                    eprintln!(
                        "[connected: {} (session {session_id})]",
                        conn.display_name()
                    );
                    conn.prompt(None, prompt.clone(), Vec::new(), Vec::new());
                    prompt_sent = true;
                }
                ConnectionEventEffect::PermissionRequested { request_id, .. } => {
                    // Auto-cancel in this non-interactive sample so the agent never hangs.
                    eprintln!("\n[permission #{request_id} cancelled in non-interactive example]");
                    conn.respond_permission(request_id, PermissionDecision::Cancelled);
                }
                ConnectionEventEffect::TurnFinished { .. } => {
                    println!();
                    break;
                }
                ConnectionEventEffect::Disconnected { reason } => {
                    if let Some(r) = reason {
                        eprintln!("\n[disconnected: {r}]");
                    }
                    break;
                }
                _ => {}
            }
        }

        drop(conn);
        worker.cancel().await;
        Ok(())
    })
}

fn print_streaming_chunk(event: &AgentEvent) {
    match event {
        AgentEvent::AgentMessageChunk { text, .. } => {
            print!("{text}");
            let _ = io::stdout().flush();
        }
        AgentEvent::SessionEvent { event, .. } => print_streaming_chunk(event),
        _ => {}
    }
}
