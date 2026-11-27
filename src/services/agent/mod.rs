//! ACP v2 (Agent Client Protocol) client service and UI message types.

mod client;
mod config;
mod messages;

pub use client::{run_acp_worker, spawn_terminal_auth};
pub use config::AcpLaunchConfig;
pub use messages::{
    AgentEvent, AgentRequest, AuthMethodKindUi, ConfigSelector, ConnectionStatus, FieldPatch,
    MessageRole, PendingPermission, PermissionDecision, UiMessage,
};
