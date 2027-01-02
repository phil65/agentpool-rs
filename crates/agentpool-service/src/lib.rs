//! Agents, sessions, prompts and tools shared by the clients of `agentpool-mcp`.
//! The host binary provides the `answer` and `past` subcommands invoked through `std::env::current_exe()`.

#![forbid(unsafe_code)]

mod acp;
mod activity;
mod agent;
mod agents;
pub mod answers;
mod antigravity;
mod content_store;
mod decisions;
mod events;
mod hooks;
pub mod machine;
pub mod mask;
mod mcp_client;
mod mcp_servers;
mod media;
mod models;
pub mod past;
mod pick;
mod prompts;
mod questions;
mod record;
pub mod saved;
pub mod scripts;
pub mod waits;
mod worktree;

pub use agent::{Asker, User};
pub use agents::{ASK_AGENT, Agents, Ask, Asking, answer_result, arguments, tools};
pub use prompts::Caller;
pub use questions::Question;
