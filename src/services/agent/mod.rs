//! ACP v2 (Agent Client Protocol) client service and UI message types.

mod client;
mod config;
mod messages;

pub use client::{run_acp_worker, spawn_terminal_auth};
pub use config::AcpLaunchConfig;
pub use messages::{
    AgentEvent, AgentRequest, AuthMethodKindUi, ConfigOptionKindUi, ConfigOptionUi,
    ConfigOptionValueUi, ConnectionStatus, CostInfo, ElicitationDecision, ElicitationField,
    ElicitationFieldKind, ElicitationModeUi, ElicitationValue, FieldPatch, PendingElicitation,
    PendingPermission, PermissionDecision, PlanContentUi, PlanItemStatus, PlanSnapshot,
    PromptCapabilitiesInfo, SessionActivity, SessionCapabilitiesInfo, SessionSummary,
    SlashCommandUi, ToolCallBlock, ToolCallLocationUi, UsageInfo,
};
#[cfg(test)]
pub use messages::PlanItemUi;
