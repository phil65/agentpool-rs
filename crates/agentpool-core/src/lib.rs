//! UI-framework-agnostic core for AgentPool.
//!
//! Contains all protocol, transport, MCP bridge, thread/session state machine,
//! settings, persistence, notification, speech, usage, event-batching,
//! delegation, completion, and headless Mermaid rendering logic with **zero**
//! GUI framework dependencies. Any frontend (GPUI, Rune, TUI, etc.) builds on
//! top of this crate.

pub mod activity;
pub mod completion;
pub mod delegation;
pub mod entry_view_state;
pub mod events;
pub mod file_preview;
pub mod mermaid;
pub mod notifications;
pub mod persistence;
pub mod secrets;
pub mod services;
pub mod settings;
pub mod shell;
pub mod speech;
pub mod thread;
pub mod usage;
