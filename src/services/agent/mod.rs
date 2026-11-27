//! ACP v2 (Agent Client Protocol) client service and UI message types.

mod client;
mod config;
mod messages;
mod profiles;
mod registry;

pub use client::{run_acp_worker, spawn_terminal_auth};
pub use config::AcpLaunchConfig;
pub use messages::{
    AgentEvent, AgentRequest, AuthMethodKindUi, ConfigOptionKindUi, ConfigOptionUi,
    ConfigOptionValueUi, ConnectionStatus, CostInfo, ElicitationDecision, ElicitationField,
    ElicitationFieldKind, ElicitationModeUi, ElicitationValue, FieldPatch, PendingElicitation,
    PendingPermission, PermissionDecision, PlanContentUi, PlanItemStatus, PlanSnapshot,
    PromptCapabilitiesInfo, SessionActivity, SessionCapabilitiesInfo, SessionSetupOptions,
    SessionSummary, SlashCommandUi, ToolCallBlock, ToolCallLocationUi, UsageInfo,
};
#[cfg(test)]
pub use messages::PlanItemUi;
pub use profiles::{
    AgentLaunchTarget, AgentProfile, AgentProfileStore, AgentSource, format_args_line,
    format_env_lines, parse_args_line, parse_env_lines,
};
pub use registry::{
    RegistryAgent, RegistryIndex, current_platform_key, default_cache_dir, fetch_registry,
};
#[cfg(test)]
pub use registry::{PackageDistribution, RegistryDistribution};
