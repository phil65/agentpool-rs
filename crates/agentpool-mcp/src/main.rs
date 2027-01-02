//! `agentpool-mcp`: an MCP server over stdio that lets one coding agent ask others over ACP.

#![forbid(unsafe_code)]

mod acp;
mod activity;
mod agent;
mod answers;
mod antigravity;
mod content_store;
mod decisions;
mod events;
mod hooks;
mod mask;
mod mcp_client;
mod mcp_servers;
mod media;
mod models;
mod past;
mod pick;
mod prompts;
mod questions;
mod record;
mod saved;
mod scripts;
mod server;
mod shared;
mod waits;
mod worktree;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agentpool_core::services::agent::AgentProfileStore;
use anyhow::{Result, bail};
use rmcp::{ServiceExt as _, transport::stdio};

const USAGE: &str = "\
agentpool-mcp: ask other coding agents over ACP, as an MCP server on stdio

Usage: agentpool-mcp [--agents FILE] [--idle SECONDS] [--alone]
       agentpool-mcp serve [--agents FILE] [--idle SECONDS]

Without `serve`, everything goes to the shared server if one runs for the same agents, or else
agents are started here.

  serve           run a shared server, whose agents all clients use, until Ctrl-C
  --agents FILE   agent profiles to offer (default: the agentpool-rs app's agents.json)
  --idle SECONDS  end an agent that was not used for so long (default: 600, 0: never)
  --alone         don't use a shared server
  --version       print the version";

/// Without `--idle`.
const IDLE: Duration = Duration::from_secs(10 * 60);

#[tokio::main]
async fn main() -> Result<()> {
    // Integration tests launch the actual server as a child process.
    if std::env::var("AGENTPOOL_MCP_TEST_MEMORY_STORE").as_deref() == Ok("1") {
        agentpool_core::secrets::install_memory_store();
    }
    let mut profiles = AgentProfileStore::load_default().path().to_path_buf();
    let mut idle = IDLE;
    let (mut serve, mut alone) = (false, false);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "serve" => serve = true,
            "--alone" => alone = true,
            "--agents" => match args.next() {
                Some(file) => profiles = PathBuf::from(file),
                None => bail!("--agents needs a file\n\n{USAGE}"),
            },
            "--idle" => {
                let seconds = args.next().and_then(|seconds| seconds.parse().ok());
                match seconds.map(Duration::try_from_secs_f64) {
                    Some(Ok(time)) => idle = time,
                    _ => bail!("--idle needs a number of seconds\n\n{USAGE}"),
                }
            }
            // Started by agents, see `answers`.
            "answer" => return shared::pass_on(&answers::connect()?),
            // Started by `past::query`.
            "past" => return past::work(),
            "--version" => {
                println!("agentpool-mcp {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unknown argument `{other}`\n\n{USAGE}"),
        }
    }
    if serve {
        return shared::serve(profiles, idle).await;
    }
    if !alone && let Some(server) = shared::find(&profiles) {
        return shared::pass_on(&server);
    }
    let agents = server::Agents::start(profiles, idle);
    let server = server::Server::new(Arc::clone(&agents), std::env::current_dir().ok());
    let ended = server.clone().serve(stdio()).await?.waiting().await;
    server.leave();
    agents.shut_down().await;
    ended?;
    Ok(())
}
