//! ACP v2 (Agent Client Protocol) client service and UI message types.

mod auto_approve;
mod client;
mod config;
pub mod elicitation_validation;
mod mcp_bridge;
mod messages;
mod profiles;
#[cfg(feature = "registry")]
mod registry;

/// For the transport of a [`Hub`]'s clients.
pub use agent_client_protocol::{Channel, TransportFrame};
pub use auto_approve::auto_approve_args;
pub use client::{
    Demand, Hub, Lobby, Permit, Permits, Start, Wanted, Withdrawn, run_acp_worker,
    run_acp_worker_with_workspace_mcp, spawn_terminal_auth,
};
pub use config::AcpLaunchConfig;
pub use messages::{
    AgentEvent, AgentRequest, AuthMethodKindUi, AuthStateUi, AuthStatusInfo, BackgroundWorkUi,
    ConfigCategoryUi, ConfigOptionKindUi, ConfigOptionUi, ConfigOptionValueUi, ConfigSelectOption,
    ConnectionStatus, CostInfo, CursorAnchorUi, CursorCapabilitiesUi, CursorPositionUi,
    ElicitationChoice, ElicitationDecision, ElicitationField, ElicitationFieldKind,
    ElicitationModeUi, ElicitationValue, FieldPatch, HookSetup, LlmProtocolUi, McpServerConfig,
    PendingElicitation, PendingPermission, PermissionCommand, PermissionDecision,
    PermissionOptionUi, PlanContentUi, PlanItemStatus, PlanItemUi, PlanSnapshot,
    PromptCapabilitiesInfo, PromptSuggestionUi, ProviderInfoUi, SessionActivity,
    SessionCapabilitiesInfo, SessionCursorUi, SessionSetupOptions, SessionStatusUi, SessionSummary,
    SlashCommandUi, Steered, Steering, SystemPromptModeUi, TerminalExitInfo, TextFormat,
    TokenUsageBreakdown, ToolCallBlock, ToolCallLocationUi, UsageInfo, WireTap, WorkspaceMcpTarget,
    format_exact_tokens, format_tokens, generate_idempotency_key,
};
pub use messages::{AuthAccountUi, ProviderCurrentConfigUi};
pub use messages::{QuotaMeterStatusUi, QuotaMeterUi, QuotaPoolStateUi, QuotaPoolUi};
pub use profiles::{
    AgentLaunchTarget, AgentProfile, AgentProfileStore, AgentSource, Permissions, format_args_line,
    format_env_lines, format_header_lines, is_command_available, is_remote_acp_url,
    parse_args_line, parse_env_lines, parse_header_lines,
};
#[cfg(feature = "registry")]
pub use registry::{
    PackageDistribution, PackageRunner, RegistryAgent, RegistryDistribution, RegistryIndex,
    cached_binary_size_bytes, clear_cached_binaries, current_platform_key, default_cache_dir,
    ensure_cached_icons, fetch_registry, format_bytes, is_binary_cached,
};
