//! Message and state types shared between the ACP v2 worker and the frontend.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::profiles::AgentLaunchTarget;

// ============================================================================
// UI -> ACP Worker Requests
// ============================================================================

/// Client-provided MCP server configuration passed on `session/new`, `session/resume`, and `session/fork`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpServerConfig {
    Stdio {
        name: String,
        command: PathBuf,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        name: String,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
    /// Client-hosted stdio MCP server tunneled over the ACP connection via `mcp/message`
    /// (`unstable_mcp_over_acp`).
    Acp {
        name: String,
        command: PathBuf,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
}

impl McpServerConfig {
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio { name, .. } | Self::Http { name, .. } | Self::Acp { name, .. } => {
                name.as_str()
            }
        }
    }
}

/// Runtime target for the built-in opt-in `agentpool-workspace` MCP server.
///
/// The ACP client prefers in-process MCP-over-ACP when the agent advertises
/// `capabilities.mcp_capabilities.acp`, and falls back to the ephemeral loopback
/// Streamable HTTP endpoint (`http_url` + `http_bearer_token`) otherwise.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceMcpTarget {
    pub http_url: Option<String>,
    pub http_bearer_token: Option<String>,
}

/// How a client-supplied system prompt is combined with the agent's built-in instructions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemPromptModeUi {
    /// Append to the agent's default instructions (always supported when `session.systemPrompt` is advertised).
    #[default]
    Append,
    /// Replace the agent's built-in instructions (only sent when `session.systemPrompt.mode.override` is advertised).
    Override,
}

impl SystemPromptModeUi {
    pub fn is_override(self) -> bool {
        matches!(self, Self::Override)
    }

    pub fn is_default(&self) -> bool {
        matches!(self, Self::Append)
    }
}

/// Optional session setup parameters passed to `session/new`, `session/resume`, and `session/fork`
/// when advertised by the ACP v2 agent's `capabilities.session`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetupOptions {
    #[serde(default)]
    pub additional_directories: Vec<PathBuf>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "SystemPromptModeUi::is_default")]
    pub system_prompt_mode: SystemPromptModeUi,
    /// Ordered initial ACP session option values; applied only when `session.options` is advertised.
    #[serde(default)]
    pub initial_config_options: Vec<(String, serde_json::Value)>,
    /// `_meta` of the request: settings that are the agent's own, sent as they are.
    #[serde(skip)]
    pub meta: Option<Box<serde_json::Map<String, serde_json::Value>>>,
    /// Picker connection: wait for a model choice before creating the first session.
    #[serde(skip)]
    pub defer_initial_session: bool,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// When `Some`, automatically attach the built-in `agentpool-workspace` MCP server.
    #[serde(skip)]
    pub workspace_mcp: Option<Box<WorkspaceMcpTarget>>,
    /// Offer the built-in `agentpool-local` MCP server (files and shell of this machine) to
    /// the agent; set from the connected profile's `local_tools`. Read from `Connect` only:
    /// it holds for every session of the connection.
    #[serde(skip)]
    pub local_tools: bool,
    /// With `local_tools`: writes and commands do not ask in agentpool-rs; the user trusts
    /// the agent's own permission requests (the profile's `local_tools_trust_agent`).
    #[serde(skip)]
    pub local_tools_trust_agent: bool,
    /// Keyring values to fill into `mcp_servers` (and into the `Connect` target) before the
    /// request leaves the client; the frontend's secrets worker resolves and clears them
    /// (see [`crate::secrets`]).
    #[serde(skip)]
    pub secret_refs: Vec<crate::secrets::SecretLocation>,
    /// The user's hooks on all messages of the connection. Read from `Connect` only.
    #[serde(skip)]
    pub hooks: Option<Box<HookSetup>>,
    /// Where other clients can join this connection. Read from `Connect` only.
    #[serde(skip)]
    pub hub: Option<super::Hub>,
    /// The agent is another client's, whose sessions are joined: never begin one unasked. Set for
    /// [`AgentLaunchTarget::Shared`].
    #[serde(skip)]
    pub joins_only: bool,
}

/// Called on the transport task for each JSON-RPC message. The flag is true for messages
/// from the agent. The observer must not block.
#[derive(Clone)]
pub struct WireTap(std::sync::Arc<dyn Fn(bool, serde_json::Value) + Send + Sync>);

impl WireTap {
    pub fn new(observe: impl Fn(bool, serde_json::Value) + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(observe))
    }

    pub(super) fn observe(&self, from_agent: bool, frame: &agent_client_protocol::TransportFrame) {
        if let agent_client_protocol::TransportFrame::Single(message) = frame
            && let Ok(json) = serde_json::to_value(message)
        {
            (self.0)(from_agent, json);
        }
    }
}

impl std::fmt::Debug for WireTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WireTap")
    }
}

impl PartialEq for WireTap {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for WireTap {}

/// Where the hooks of a connection are, and what they are told about its agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookSetup {
    /// `hooks.json`, which need not be there.
    pub file: PathBuf,
    /// That of the profile. An agent without one has no ID.
    pub agent_id: Option<String>,
    /// Without: the command.
    pub agent_name: Option<String>,
    /// Where the last messages are kept, to try filters on.
    pub recent: Option<crate::hooks::Recent>,
    /// Observe the agent transport, including hook edits and ACP v1 translation.
    pub wire: Option<WireTap>,
    /// `agents.json`, which says whether permission requests that no hook answers are allowed.
    pub agents: PathBuf,
    /// What is launched, without its values from the keyring. If the file has something else under its ID by
    /// then, it says nothing of this agent.
    pub target: Option<super::AgentLaunchTarget>,
    /// Says which prompts may have any allowed. Without, all: they are the user's own.
    pub permits: Option<super::Permits>,
}

impl HookSetup {
    /// For an agent of the profile file `agents`, or one without a profile.
    pub fn new(agents: &std::path::Path, profile: Option<&super::AgentProfile>) -> Self {
        Self {
            file: agents.with_file_name(crate::hooks::FILE_NAME),
            agent_id: profile.map(|profile| profile.id.clone()),
            agent_name: profile.map(|profile| profile.name.clone()),
            recent: None,
            wire: None,
            agents: agents.to_owned(),
            target: None,
            permits: None,
        }
    }

    pub(super) fn or_name(mut self, command: &str) -> Self {
        self.agent_name.get_or_insert_with(|| command.to_owned());
        self
    }
}

/// Commands sent from the GPUI frontend to the background ACP v2 worker.
#[derive(Debug, Clone)]
pub enum AgentRequest {
    /// Launch and connect to an ACP v2 agent subprocess (profile or ad-hoc command).
    Connect {
        target: AgentLaunchTarget,
        cwd: PathBuf,
        setup: SessionSetupOptions,
    },
    /// Close the active session and disconnect from the current ACP agent.
    Disconnect,
    /// Authenticate via an agent-managed auth method (`auth/login`), then start a session if needed.
    Authenticate {
        method_id: String,
        method_name: String,
    },
    /// Retry opening/using a session after completing an external terminal login.
    RetrySession,
    /// Sign out (`auth/logout`) on the active ACP connection.
    Logout,
    /// Query current authentication & account status (`auth/status`, `unstable_auth_status`).
    QueryAuthStatus,
    /// Ask again for the quota (`quota/status`), which is asked for once after connecting. Comes
    /// as `QuotaUpdated`, and to `reply` as the answer to this very request. The channel closes
    /// without one if the agent can't tell its quota or ends before.
    QueryQuota {
        reply: async_channel::Sender<Result<Vec<QuotaPoolUi>, String>>,
    },
    /// Query whether a session is currently open in memory or saved (`session/status`).
    QuerySessionStatus { session_id: String },
    /// Query pre-open config options and advisory commands (`session/options`).
    QuerySessionOptions {
        cwd: PathBuf,
        additional_directories: Vec<PathBuf>,
        session_id: Option<String>,
    },
    /// List configurable LLM providers (`providers/list`, `unstable_llm_providers`).
    ListProviders,
    /// Configure an LLM provider (`providers/set`, `unstable_llm_providers`).
    SetProvider {
        provider_id: String,
        api_type: LlmProtocolUi,
        base_url: String,
        headers: BTreeMap<String, String>,
    },
    /// Disable an optional LLM provider (`providers/disable`, `unstable_llm_providers`).
    DisableProvider { provider_id: String },
    /// Send a prompt turn (with optional target session, attached file paths, and ACP Agent Skills).
    Prompt {
        /// Target open session ID (`None` uses the worker's most recently active session).
        session_id: Option<String>,
        content: String,
        files: Vec<PathBuf>,
        skills: Vec<String>,
    },
    /// Send a pre-built ACP v2 `session/prompt` content block array verbatim
    /// (used for ACP v2 prompt suggestions and idempotent prompt retries so
    /// `resource_link` blocks, annotations, and `_meta` round-trip unchanged).
    PromptBlocks {
        /// Target open session ID (`None` uses the worker's most recently active session).
        session_id: Option<String>,
        /// Fallback plain text used when `raw_blocks` is empty or fails to decode.
        fallback_content: String,
        /// Verbatim JSON-serialized ACP v2 `ContentBlock` array.
        raw_blocks: Vec<serde_json::Value>,
        /// Optional ACP v2 `idempotencyKey` to reuse when retrying a failed submission.
        /// When `None`, the worker generates a fresh key automatically.
        idempotency_key: Option<String>,
    },
    /// Bring a prompt into the turn that runs in a session, as [`SessionCapabilitiesInfo::steering`]
    /// tells how. Answered with [`AgentEvent::SteerAnswered`].
    Steer {
        session_id: String,
        /// Of the caller's choice, to know the answer by.
        id: u64,
        content: String,
        files: Vec<PathBuf>,
        /// Instead of these, if there are any.
        raw_blocks: Vec<serde_json::Value>,
    },
    /// Cancel the currently running foreground work (`session/cancel`).
    Cancel { session_id: Option<String> },
    /// Cancel a specific cancellable child subagent session (`session/cancel`).
    CancelSubagent { session_id: String },
    /// Cancel an individual cancellable tool call (`tool_call/cancel`).
    CancelToolCall {
        session_id: Option<String>,
        tool_call_id: String,
    },
    /// Cancel an individual cancellable agent-owned terminal (`terminal/cancel`).
    CancelTerminal {
        session_id: Option<String>,
        terminal_id: String,
    },
    /// Start a fresh ACP v2 session (`session/new`) without closing other open sessions.
    NewSession {
        /// Optional working directory override for the new session; falls back to the connection default.
        cwd: Option<PathBuf>,
        setup: SessionSetupOptions,
        /// Set for sessions opened on behalf of a cross-agent `ask_agent` delegation: echoed
        /// back on `SessionCreated` / `DelegatedSessionFailed`, and the worker does not adopt
        /// `setup` as the connection's default for later sessions.
        delegation_id: Option<u64>,
    },
    /// Close an open session handle (`session/close`) without deleting it from the agent.
    CloseSession { session_id: String },
    /// List sessions from the agent (`session/list`).
    ListSessions {
        /// When true, filters sessions to the current working directory.
        filter_cwd: bool,
        /// Pagination cursor from a previous `SessionsListed` response.
        cursor: Option<String>,
        /// When true (and supported by the agent), includes archived sessions in results.
        show_archived: bool,
    },
    /// Close the current session and resume an existing session with history replay (`session/resume`).
    ResumeSession {
        session_id: String,
        cwd: PathBuf,
        title: Option<String>,
        /// Optional session cursor token to resume from when supported.
        cursor: Option<String>,
        setup: SessionSetupOptions,
    },
    /// Fork an existing session into a new independent session (`session/fork`).
    ForkSession {
        session_id: String,
        /// Optional working directory for the forked session (defaults to the connection's cwd).
        cwd: Option<PathBuf>,
        /// Optional session cursor ID at which to fork (`unstable_session_cursors`).
        cursor_id: Option<String>,
        setup: SessionSetupOptions,
    },
    /// Like ForkSession, with the same completion events as a delegated NewSession.
    DelegatedFork {
        session_id: String,
        cwd: PathBuf,
        cursor_id: Option<String>,
        setup: SessionSetupOptions,
        delegation_id: u64,
    },
    /// Rewind a session to a previously announced rewindable cursor (`session/rewind`,
    /// `unstable_session_rewind`). Does not restore files.
    RewindSession {
        session_id: String,
        cursor_id: String,
    },
    /// Rename / set the plain-text title of a session (`session/set_title`).
    SetSessionTitle { session_id: String, title: String },
    /// Archive a session (`session/archive`).
    ArchiveSession { session_id: String },
    /// Unarchive a previously archived session (`session/unarchive`).
    UnarchiveSession { session_id: String },
    /// Delete a session from the agent's session list (`session/delete`).
    DeleteSession { session_id: String },
    /// Update a session configuration option (select ID or boolean toggle).
    SetConfigOption {
        session_id: Option<String>,
        config_id: String,
        value: ConfigOptionValueUi,
    },
    /// Respond to a pending `session/request_permission` request from the agent.
    RespondPermission {
        request_id: u64,
        decision: PermissionDecision,
    },
    /// Respond to a pending `elicitation/create` request from the agent.
    RespondElicitation {
        request_id: u64,
        decision: ElicitationDecision,
    },
    /// Nobody here can answer a pending permission or elicitation request: that is an error, not a no.
    CannotAnswer { request_id: u64 },
}

/// Typed value payload for `session/set_config_option`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigOptionValueUi {
    Id(String),
    Boolean(bool),
}

/// User's response to an ACP v2 permission request.
#[derive(Debug, Clone)]
pub enum PermissionDecision {
    Selected(String),
    Cancelled,
}

/// A typed value returned for a form elicitation field.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationValue {
    String(String),
    Integer(i64),
    Number(f64),
    Boolean(bool),
    StringArray(Vec<String>),
}

/// User's response to an ACP v2 elicitation request.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationDecision {
    Accept(Vec<(String, ElicitationValue)>),
    Decline,
    Cancel,
}

// ============================================================================
// ACP Worker -> UI Events
// ============================================================================

/// Three-way patch value matching ACP v2 `MaybeUndefined` semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldPatch<T> {
    Unchanged,
    Clear,
    Set(T),
}

/// Foreground activity state reported by `state_update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionActivity {
    Idle { stop_reason: Option<String> },
    Running,
    RequiresAction,
}

/// One active background work item reported in `state_update.background`.
///
/// Background work runs independently of foreground turns and continues across
/// `session/cancel`. Unknown variants are preserved so the client still knows
/// background work is running.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BackgroundWorkUi {
    Terminal { terminal_id: String },
    ToolCall { tool_call_id: String },
    Subagent { session_id: String },
    Other { kind: String },
}

/// Events emitted from the background ACP v2 worker to the GPUI frontend.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// Spawning / handshaking with an ACP v2 agent.
    Connecting { command: String },
    /// Agent initialized, but requires authentication (`ErrorCode::AuthRequired`).
    AuthRequired {
        agent_name: String,
        agent_version: Option<String>,
        methods: Vec<AuthMethodUi>,
        message: Option<String>,
    },
    /// `auth/login` is currently running on the agent.
    AuthInProgress { method_name: String },
    /// Live authentication and account status (`auth/status` or `auth/status_update`).
    AuthStatusUpdated(AuthStatusInfo),
    /// Full account quota snapshot (`quota/status` or `quota/status_update`).
    QuotaUpdated(Vec<QuotaPoolUi>),
    /// Remote session lifecycle status (`session/status`).
    SessionStatusReported {
        session_id: String,
        status: SessionStatusUi,
    },
    /// Pre-open config options & advisory commands (`session/options`).
    SessionOptionsLoaded {
        session_id: Option<String>,
        config_options: Vec<ConfigOptionUi>,
        available_commands: Vec<SlashCommandUi>,
    },
    /// Configurable LLM providers returned by `providers/list`.
    ProvidersListed(Vec<ProviderInfoUi>),
    /// The agent's whole answer to `initialize`, with the `_meta` that nothing else here has.
    /// An ACP v1 agent's is in the form of v2.
    Described(serde_json::Value),
    /// ACP handshake finished; the picker can query options before creating a session.
    Initialized {
        agent_name: String,
        agent_version: Option<String>,
        auth_methods: Vec<AuthMethodUi>,
        capabilities: SessionCapabilitiesInfo,
    },
    /// Successfully initialized ACP v2 and created an initial session.
    Connected {
        agent_name: String,
        agent_version: Option<String>,
        session_id: String,
        config_options: Vec<ConfigOptionUi>,
        available_commands: Vec<SlashCommandUi>,
        auth_methods: Vec<AuthMethodUi>,
        capabilities: SessionCapabilitiesInfo,
    },
    /// Connection closed or disconnected.
    Disconnected { reason: Option<String> },
    /// A new session was created on the active connection (`session/new`).
    SessionCreated {
        session_id: String,
        cwd: Option<PathBuf>,
        config_options: Vec<ConfigOptionUi>,
        available_commands: Vec<SlashCommandUi>,
        /// The `delegation_id` of the new session or fork request that opened it, if any.
        delegation_id: Option<u64>,
    },
    /// A tagged request to open or fork a session failed.
    DelegatedSessionFailed { delegation_id: u64, error: String },
    /// Beginning a `session/resume` call; the thread should reset before replay updates arrive.
    SessionResuming {
        session_id: String,
        title: Option<String>,
    },
    /// `session/resume` completed with updated config options and commands.
    SessionResumed {
        session_id: String,
        title: Option<String>,
        config_options: Vec<ConfigOptionUi>,
        available_commands: Vec<SlashCommandUi>,
    },
    /// `session/list` response received.
    SessionsListed {
        sessions: Vec<SessionSummary>,
        next_cursor: Option<String>,
        /// True when loaded via pagination cursor and should append to existing list.
        append: bool,
    },
    /// A session handle was explicitly closed (`session/close`) while remaining in session history.
    SessionClosed { session_id: String },
    /// A session-scoped ACP event addressed to a specific open top-level session.
    SessionEvent {
        session_id: String,
        event: Box<AgentEvent>,
    },
    /// A session was deleted via `session/delete`.
    SessionDeleted { session_id: String },
    /// A session's archive state changed via `session/archive` or `session/unarchive`.
    SessionArchived { session_id: String, archived: bool },
    /// Session metadata (title / updated_at) changed (`session_info_update`).
    SessionInfoUpdated {
        session_id: String,
        title: FieldPatch<String>,
        updated_at: FieldPatch<String>,
    },
    /// `session/prompt` was accepted and assigned a canonical ACP `message_id`.
    PromptAccepted { message_id: String },
    /// `session/prompt` failed with a retryable error; carries the exact ACP v2
    /// `idempotencyKey` and serialized blocks so the client can safely retry
    /// without creating duplicate user messages.
    PromptRejected {
        error: String,
        idempotency_key: String,
        fallback_content: String,
        raw_blocks: Vec<serde_json::Value>,
    },
    /// What came of an [`AgentRequest::Steer`]. Not wrapped in the session's events: that may be closed.
    SteerAnswered {
        id: u64,
        result: Result<Steered, String>,
    },
    /// Streamed user message chunk (`user_message_chunk`, e.g. echo or replay).
    UserMessageChunk { message_id: String, text: String },
    /// Upsert / snapshot patch for a user message (`user_message`, e.g. echo or replay).
    UserMessagePatch {
        message_id: String,
        content: FieldPatch<String>,
    },
    /// Streamed assistant text chunk (`agent_message_chunk`).
    AgentMessageChunk { message_id: String, text: String },
    /// Streamed or replayed assistant image block (`ContentBlock::Image`).
    AgentImageChunk {
        message_id: String,
        mime_type: String,
        data_base64: String,
    },
    /// Streamed or replayed assistant audio block (`ContentBlock::Audio`).
    AgentAudioChunk {
        message_id: String,
        mime_type: String,
        data_base64: String,
    },
    /// Upsert / snapshot patch for an assistant message (`agent_message`).
    AgentMessagePatch {
        message_id: String,
        content: FieldPatch<String>,
    },
    /// Streamed assistant reasoning chunk (`agent_thought_chunk`).
    AgentThoughtChunk { message_id: String, text: String },
    /// Upsert / snapshot patch for an assistant thought (`agent_thought`).
    AgentThoughtPatch {
        message_id: String,
        content: FieldPatch<String>,
    },
    /// Tool call upsert (`tool_call_update`).
    ToolCallUpdate {
        id: String,
        title: FieldPatch<String>,
        /// The tool's name (ACP v2 `name`): only a fallback title, for a call that has no
        /// title of its own yet; it never replaces one.
        name: Option<String>,
        kind: FieldPatch<String>,
        status: FieldPatch<String>,
        blocks: FieldPatch<Vec<ToolCallBlock>>,
        locations: FieldPatch<Vec<ToolCallLocationUi>>,
        raw_input: FieldPatch<String>,
        raw_output: FieldPatch<String>,
        cancellable: FieldPatch<bool>,
    },
    /// Streamed tool call content chunk (`tool_call_content_chunk`).
    ToolCallContentChunk { id: String, block: ToolCallBlock },
    /// The images and audio (base64) in the content that the tool call has just got. Its blocks only
    /// name their type, and no thread keeps the data: it is for those who want it now.
    ToolCallMedia { id: String, data: Vec<String> },
    /// Agent-owned terminal state upsert (`terminal_update`).
    TerminalUpdated {
        terminal_id: String,
        command: FieldPatch<String>,
        cwd: FieldPatch<PathBuf>,
        output: FieldPatch<Vec<u8>>,
        exit_status: FieldPatch<TerminalExitInfo>,
        size: FieldPatch<(u16, u16)>,
        cancellable: FieldPatch<bool>,
    },
    /// Streamed bytes appended to an agent-owned terminal (`terminal_output_chunk`).
    TerminalOutputChunk { terminal_id: String, bytes: Vec<u8> },
    /// Context compaction upsert (`compaction_update`).
    CompactionUpdate {
        id: String,
        status: FieldPatch<String>,
        summary: FieldPatch<String>,
        error: FieldPatch<String>,
    },
    /// Streamed compaction summary chunk (`compaction_summary_chunk`).
    CompactionSummaryChunk { id: String, text: String },
    /// Session foreground activity state update (`state_update`).
    SessionState(SessionActivity),
    /// Snapshot of independent background work reported on `state_update.background`.
    BackgroundWorkUpdated(Vec<BackgroundWorkUi>),
    /// Replay of resumed session history has finished (`replay_complete`).
    ReplayComplete,
    /// Session configuration options replaced (`config_option_update`).
    ConfigOptionsUpdated(Vec<ConfigOptionUi>),
    /// Available slash commands replaced (`available_commands_update`).
    AvailableCommandsUpdated(Vec<SlashCommandUi>),
    /// Suggested follow-up prompts replaced (`prompt_suggestions_update`).
    PromptSuggestionsUpdated(Vec<PromptSuggestionUi>),
    /// Session cursor announced or updated (`cursor_update`).
    CursorUpdated {
        session_id: String,
        cursor: Option<String>,
        /// Optional anchor placing this cursor before or after a specific transcript entity.
        anchor: Option<CursorAnchorUi>,
        /// Patch to the cursor's supported methods (`fork`, `rewind`).
        capabilities: FieldPatch<CursorCapabilitiesUi>,
    },
    /// Session history was rewound to a previously announced cursor (`session_rewound`).
    SessionRewound {
        session_id: String,
        cursor_id: String,
    },
    /// Context window and cost update (`usage_update`).
    UsageUpdated {
        used: FieldPatch<u64>,
        size: FieldPatch<u64>,
        cost: FieldPatch<CostInfo>,
        /// The agent's own running total for the session and its subagents (`cumulativeUsage`).
        cumulative: FieldPatch<TokenUsageBreakdown>,
    },
    /// New tokens used by one or more model calls (`token_usage`, `unstable_token_usage`). Never
    /// repeats tokens that were reported before.
    TokenUsage(TokenUsageBreakdown),
    /// Execution plan replaced (`plan_update`).
    PlanUpdated(PlanSnapshot),
    /// Execution plan removed (`plan_removed`).
    PlanRemoved { plan_id: String },
    /// Agent requested user approval (`session/request_permission`).
    PermissionRequested(PendingPermission),
    /// Agent cancelled an in-flight permission request (`$/cancel_request`).
    PermissionCancelled { request_id: u64 },
    /// Agent requested structured user input (`elicitation/create`).
    ElicitationRequested(PendingElicitation),
    /// Agent cancelled an in-flight elicitation request (`$/cancel_request`).
    ElicitationCancelled { request_id: u64 },
    /// Agent notified that a URL elicitation completed (`elicitation/complete`).
    ElicitationCompleted { elicitation_id: String },
    /// Subagent association announced or updated (`subagent_update`).
    SubagentUpdated {
        parent_session_id: String,
        session_id: String,
        title: FieldPatch<String>,
        description: FieldPatch<String>,
        state: FieldPatch<SessionActivity>,
        cwd: FieldPatch<PathBuf>,
        cancellable: FieldPatch<bool>,
    },
    /// Inter-session delegation message upsert (`session_message`).
    SessionMessagePatch {
        message_id: String,
        sender_session_id: FieldPatch<String>,
        recipient_session_id: FieldPatch<String>,
        content: FieldPatch<String>,
    },
    /// Streamed inter-session message chunk (`session_message_chunk`).
    SessionMessageChunk { message_id: String, text: String },
    /// An ACP event addressed to a known child/descendant subagent session.
    SubagentEvent {
        session_id: String,
        event: Box<AgentEvent>,
    },
    /// An MCP-over-ACP (`mcp/message`) request from the agent was handled by the client bridge.
    McpMessageHandled {
        server_id: String,
        method: String,
        is_error: bool,
    },
    /// An informational notice from the agent (`notice`).
    Notice(String),
    /// An error occurred during connection, session setup, or prompt execution.
    Error(String),
    /// One line the local agent process wrote to stderr (diagnostics, startup failures).
    AgentStderr(String),
}

// ============================================================================
// Session Metadata, Usage, Plans & Commands
// ============================================================================

/// Summary of a persisted ACP v2 session returned by `session/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub session_id: String,
    pub cwd: PathBuf,
    pub additional_directories: Vec<PathBuf>,
    pub title: Option<String>,
    pub updated_at: Option<String>,
    pub archived: bool,
}

impl SessionSummary {
    pub fn display_title(&self) -> String {
        match self.title.as_deref().map(str::trim) {
            Some(t) if !t.is_empty() => t.to_string(),
            _ => {
                let short: String = self.session_id.chars().take(12).collect();
                format!("Session {short}")
            }
        }
    }
}

/// Cumulative session cost reported by `usage_update`.
#[derive(Debug, Clone, PartialEq)]
pub struct CostInfo {
    pub amount: f64,
    pub currency: String,
}

/// Token counts of ACP `Usage` (`unstable_token_usage`). Only the total is always there. Cached tokens
/// are a part of the input, thoughts a part of the output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenUsageBreakdown {
    pub total_tokens: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub thought_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
}

impl TokenUsageBreakdown {
    /// Add newly used tokens to this running total. Input and output are only known as long as
    /// every part reported them.
    pub fn accumulate(&mut self, other: &Self) {
        if *self == Self::default() {
            *self = other.clone();
            return;
        }
        let both = |a: Option<u64>, b: Option<u64>| Some(a?.saturating_add(b?));
        let add = |sum: &mut Option<u64>, new: Option<u64>| {
            if let Some(new) = new {
                *sum = Some(sum.unwrap_or(0).saturating_add(new));
            }
        };
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.input_tokens = both(self.input_tokens, other.input_tokens);
        self.output_tokens = both(self.output_tokens, other.output_tokens);
        add(&mut self.thought_tokens, other.thought_tokens);
        add(&mut self.cached_read_tokens, other.cached_read_tokens);
        add(&mut self.cached_write_tokens, other.cached_write_tokens);
    }
}

/// Current context window usage and optional cumulative cost for a session.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageInfo {
    pub used: u64,
    pub size: u64,
    pub cost: Option<CostInfo>,
}

impl UsageInfo {
    pub fn percent(&self) -> Option<u64> {
        (self.size > 0).then(|| ((self.used as f64 / self.size as f64) * 100.0).round() as u64)
    }

    pub fn percent_f32(&self) -> Option<f32> {
        (self.size > 0)
            .then(|| ((self.used as f64 / self.size as f64) * 100.0).clamp(0.0, 100.0) as f32)
    }

    pub fn remaining(&self) -> Option<u64> {
        (self.size > 0).then(|| self.size.saturating_sub(self.used))
    }

    pub fn is_near_limit(&self) -> bool {
        self.percent().is_some_and(|p| p >= 75)
    }

    pub fn is_critical(&self) -> bool {
        self.percent().is_some_and(|p| p >= 90)
    }

    pub fn format_cost(&self) -> Option<String> {
        self.cost.as_ref().map(|cost| {
            if cost.currency.eq_ignore_ascii_case("USD") {
                format!("${:.4}", cost.amount)
            } else {
                format!("{:.4} {}", cost.amount, cost.currency)
            }
        })
    }

    pub fn format_compact(&self) -> String {
        let mut parts = Vec::new();
        if let Some(pct) = self.percent() {
            parts.push(format!(
                "{} / {} ({pct}%)",
                format_tokens(self.used),
                format_tokens(self.size)
            ));
        } else {
            parts.push(format!("{} tok", format_tokens(self.used)));
        }
        if let Some(cost) = self.format_cost() {
            parts.push(cost);
        }
        parts.join(" · ")
    }
}

pub fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Generate a fresh 128-bit hex ACP v2 `idempotencyKey` for a `session/prompt` submission.
pub fn generate_idempotency_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);

    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_ok() {
        let mut out = String::with_capacity(32);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    } else {
        let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        format!("acp-{pid:08x}-{seq:016x}")
    }
}

/// Format an integer token count with thousands separators (e.g. `42,600`).
pub fn format_exact_tokens(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (ix, ch) in digits.chars().rev().enumerate() {
        if ix > 0 && ix % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Status of an itemized execution plan entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanItemStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
    Other(String),
}

impl PlanItemStatus {
    pub fn badge(&self) -> &str {
        match self {
            Self::Pending => "○",
            Self::InProgress => "◐",
            Self::Completed => "●",
            Self::Cancelled => "×",
            Self::Other(s) => s.as_str(),
        }
    }
}

/// A single task item inside a structured ACP v2 plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItemUi {
    pub content: String,
    pub priority: String,
    pub status: PlanItemStatus,
}

/// Content of an ACP v2 execution plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanContentUi {
    Items(Vec<PlanItemUi>),
    Markdown {
        content: String,
        path: Option<PathBuf>,
    },
}

/// A live execution plan keyed by `plan_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanSnapshot {
    pub plan_id: String,
    pub content: PlanContentUi,
}

/// A slash command or Agent Skill advertised by the ACP v2 agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandUi {
    pub name: String,
    pub description: String,
    pub input_hint: Option<String>,
    /// True when advertised as `AvailableCommand::Skill` (`unstable_agent_skills`),
    /// which is invoked via a `ContentBlock::Skill` block rather than `/name` text.
    pub is_skill: bool,
    /// Optional path to the skill definition file (e.g. `SKILL.md`) on the agent host.
    pub path: Option<PathBuf>,
}

/// One ACP v2 prompt suggestion (`prompt_suggestions_update`).
///
/// Stores a human-readable display summary for suggestion chips alongside the
/// verbatim serialized ACP v2 `ContentBlock` array (`raw_blocks`) so selecting
/// a suggestion sends the agent's original `prompt` blocks back to
/// `session/prompt` unchanged (preserving `resource_link` blocks, annotations,
/// and `_meta`) while keeping `messages.rs` decoupled from raw ACP schema types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSuggestionUi {
    /// Human-readable prompt text shown on the suggestion chip and in the
    /// optimistic local user message bubble. May be empty if the suggestion
    /// consists solely of linked resources.
    pub label: String,
    /// Display labels of any linked resources (`resource_link` blocks) carried
    /// by this suggestion, shown as subtle attachment context on the chip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_labels: Vec<String>,
    /// File paths (or resource names) extracted from linked resources, attached
    /// to the optimistic local user message bubble when submitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_files: Vec<PathBuf>,
    /// Verbatim JSON-serialized ACP v2 `ContentBlock`s from `PromptSuggestion.prompt`.
    /// When empty (e.g. constructed via [`Self::text`]), the worker sends
    /// `label` as a single `ContentBlock::Text`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_blocks: Vec<serde_json::Value>,
}

impl PromptSuggestionUi {
    /// Build a plain-text prompt suggestion.
    pub fn text(prompt: impl Into<String>) -> Self {
        Self {
            label: prompt.into(),
            resource_labels: Vec::new(),
            resource_files: Vec::new(),
            raw_blocks: Vec::new(),
        }
    }

    /// True if this suggestion carries one or more linked resources.
    pub fn has_resources(&self) -> bool {
        !self.resource_labels.is_empty()
    }

    /// Concise single-line human-readable summary combining text and resource
    /// labels (for accessibility labels, logs, and fallback prompt text).
    pub fn display_summary(&self) -> String {
        match (self.label.is_empty(), self.resource_labels.is_empty()) {
            (false, true) => self.label.clone(),
            (false, false) => format!("{} ({})", self.label, self.resource_labels.join(", ")),
            (true, false) => self.resource_labels.join(", "),
            (true, true) => String::new(),
        }
    }
}

impl From<String> for PromptSuggestionUi {
    fn from(prompt: String) -> Self {
        Self::text(prompt)
    }
}

impl From<&str> for PromptSuggestionUi {
    fn from(prompt: &str) -> Self {
        Self::text(prompt)
    }
}

/// On which side of an anchored transcript entity an ACP v2 session cursor sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CursorPositionUi {
    Before,
    After,
}

/// Transcript entity to which an ACP v2 session cursor is anchored.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CursorAnchorUi {
    UserMessage {
        message_id: String,
        position: CursorPositionUi,
    },
    AgentMessage {
        message_id: String,
        position: CursorPositionUi,
    },
    AgentThought {
        message_id: String,
        position: CursorPositionUi,
    },
    SessionMessage {
        message_id: String,
        position: CursorPositionUi,
    },
    ToolCall {
        tool_call_id: String,
        position: CursorPositionUi,
    },
    Compaction {
        compaction_id: String,
        position: CursorPositionUi,
    },
}

/// Capabilities currently advertised for an ACP v2 session cursor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CursorCapabilitiesUi {
    pub can_fork: bool,
    pub can_rewind: bool,
}

/// Announced ACP v2 session cursor stored on a thread.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionCursorUi {
    pub cursor_id: String,
    pub anchor: Option<CursorAnchorUi>,
    pub capabilities: CursorCapabilitiesUi,
}

/// Capabilities advertised by the ACP v2 agent's `capabilities.session` and top-level extensions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionCapabilitiesInfo {
    pub can_delete_session: bool,
    pub can_fork_session: bool,
    /// ACP v2 agents open earlier sessions; not every v1 agent does.
    pub can_resume_session: bool,
    pub can_set_title: bool,
    pub can_archive_session: bool,
    pub can_session_status: bool,
    pub can_session_options: bool,
    pub can_auth_status: bool,
    pub can_quota: bool,
    pub can_llm_providers: bool,
    pub can_additional_directories: bool,
    pub can_system_prompt: bool,
    pub can_system_prompt_override: bool,
    pub can_mcp_stdio: bool,
    pub can_mcp_http: bool,
    pub can_mcp_acp: bool,
    /// How a prompt gets into a running turn, if the agent can do that.
    pub steering: Option<Steering>,
    pub prompt: PromptCapabilitiesInfo,
}

/// How an agent takes a prompt into the turn that runs. In ACP v2 a prompt can come during a turn, but
/// what it means then is up to the agent, which can't tell yet
/// (<https://github.com/agentclientprotocol/agent-client-protocol/pull/1261>).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steering {
    /// The extension `_session/steering`, told in `_meta.steering`. It starts no turn by mistake.
    Extension,
    /// Any `session/prompt` during a turn. One that comes too late has a turn of its own.
    Prompt,
}

/// What an agent did with a prompt for its running turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steered {
    Injected,
    /// None runs, or one that takes no prompts. The agent has dropped the prompt.
    NoTurn,
}

/// A provider allowance. Each update replaces the previous snapshot for a connection.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaPoolUi {
    pub id: String,
    pub label: Option<String>,
    pub description: Option<String>,
    pub state: Option<QuotaPoolStateUi>,
    pub meters: Vec<QuotaMeterUi>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaPoolStateUi {
    Available,
    Exhausted,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaMeterUi {
    pub id: String,
    pub label: Option<String>,
    pub used_percent: Option<f64>,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub remaining: Option<f64>,
    pub unit: Option<String>,
    pub window: Option<String>,
    pub resets_at: Option<String>,
    pub status: Option<QuotaMeterStatusUi>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaMeterStatusUi {
    Ok,
    Warning,
    Exceeded,
}

/// Authentication readiness state reported by `auth/status` or `auth/status_update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthStateUi {
    Authenticated,
    Unauthenticated,
    NotRequired,
    Unknown,
}

impl AuthStateUi {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Authenticated => "Signed in",
            Self::Unauthenticated => "Sign in required",
            Self::NotRequired => "No auth required",
            Self::Unknown => "Auth unknown",
        }
    }
}

/// Configured account summary returned by `auth/status` or `auth/status_update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthAccountUi {
    pub label: String,
    pub description: Option<String>,
    pub active: Option<bool>,
    pub name: Option<String>,
    pub email: Option<String>,
    pub organization: Option<String>,
}

/// Snapshot of the connected agent's authentication state and accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthStatusInfo {
    pub state: AuthStateUi,
    pub accounts: Vec<AuthAccountUi>,
}

impl AuthStatusInfo {
    /// Short human-readable label for the status bar (active account label/email or auth state).
    pub fn compact_label(&self) -> Option<String> {
        if let Some(acct) = self
            .accounts
            .iter()
            .find(|a| a.active == Some(true))
            .or_else(|| self.accounts.first())
        {
            if let Some(email) = acct.email.as_deref().filter(|e| !e.trim().is_empty()) {
                return Some(format!("{} ({email})", acct.label));
            }
            return Some(acct.label.clone());
        }
        match self.state {
            AuthStateUi::Authenticated => Some("Signed in".to_string()),
            AuthStateUi::Unauthenticated => Some("Signed out".to_string()),
            AuthStateUi::NotRequired | AuthStateUi::Unknown => None,
        }
    }
}

/// Session persistence/activity status reported by `session/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatusUi {
    /// Open in memory on the agent (possibly attached to another client).
    Open,
    /// Saved on disk and resumable via `session/resume`.
    Saved,
}

impl SessionStatusUi {
    pub fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Saved => "Saved",
        }
    }
}

/// LLM API wire protocol supported by an ACP agent provider (`unstable_llm_providers`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmProtocolUi {
    Anthropic,
    OpenAi,
    Azure,
    Vertex,
    Bedrock,
    Other(String),
}

impl LlmProtocolUi {
    pub fn label(&self) -> &str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::OpenAi => "OpenAI",
            Self::Azure => "Azure",
            Self::Vertex => "Vertex AI",
            Self::Bedrock => "Bedrock",
            Self::Other(s) => s.as_str(),
        }
    }

    pub fn wire_id(&self) -> &str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Azure => "azure",
            Self::Vertex => "vertex",
            Self::Bedrock => "bedrock",
            Self::Other(s) => s.as_str(),
        }
    }
}

/// Effective non-secret routing config reported for a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCurrentConfigUi {
    pub api_type: LlmProtocolUi,
    pub base_url: String,
}

/// Configurable LLM provider reported by `providers/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfoUi {
    pub provider_id: String,
    pub supported: Vec<LlmProtocolUi>,
    pub required: bool,
    pub current: Option<ProviderCurrentConfigUi>,
}

// ============================================================================
// Authentication & Connection Metadata
// ============================================================================

/// Authentication method advertised by the ACP v2 agent during `initialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthMethodUi {
    pub method_id: String,
    pub name: String,
    pub description: Option<String>,
    pub kind: AuthMethodKindUi,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthMethodKindUi {
    /// Handled by the agent via `auth/login`.
    Agent,
    /// Client runs the configured agent invocation in an interactive terminal.
    Terminal {
        base_command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        display_command: String,
    },
}

/// Current connection status displayed in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting(String),
    AuthRequired {
        agent_name: String,
        agent_version: Option<String>,
        methods: Vec<AuthMethodUi>,
        message: Option<String>,
        in_progress: Option<String>,
    },
    Connected {
        agent_name: String,
        agent_version: Option<String>,
        auth_methods: Vec<AuthMethodUi>,
    },
}

impl ConnectionStatus {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    pub fn is_connecting(&self) -> bool {
        matches!(self, Self::Connecting(_))
    }

    pub fn is_auth_required(&self) -> bool {
        matches!(self, Self::AuthRequired { .. })
    }

    pub fn can_logout(&self) -> bool {
        matches!(
            self,
            Self::Connected { auth_methods, .. } if !auth_methods.is_empty()
        )
    }
}

/// A session configuration option advertised by the ACP v2 agent (`select` or `boolean`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigOptionUi {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// What the option is about, when the agent says so (picks the control's icon).
    pub category: ConfigCategoryUi,
    pub kind: ConfigOptionKindUi,
}

/// The ACP config option categories the UI tells apart; custom and future ones are `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfigCategoryUi {
    Mode,
    Model,
    ModelConfig,
    Speed,
    ThoughtLevel,
    #[default]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigOptionKindUi {
    Select {
        current_value: String,
        options: Vec<ConfigSelectOption>,
    },
    Boolean {
        current_value: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSelectOption {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

/// Exit information reported when an ACP v2 agent-owned terminal finishes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalExitInfo {
    pub exit_code: Option<i64>,
    pub signal: Option<String>,
}

impl TerminalExitInfo {
    pub fn is_success(&self) -> bool {
        self.exit_code == Some(0) && self.signal.is_none()
    }

    pub fn display_label(&self) -> String {
        match (self.exit_code, self.signal.as_deref()) {
            (_, Some(sig)) => format!("signal {sig}"),
            (Some(code), None) => format!("exit {code}"),
            (None, None) => "exited".to_string(),
        }
    }
}

/// A file location accessed or modified by a tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallLocationUi {
    pub path: PathBuf,
    pub line: Option<u32>,
}

impl ToolCallLocationUi {
    pub fn display_label(&self) -> String {
        let name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| self.path.display().to_string());
        match self.line {
            Some(line) => format!("{name}:{line}"),
            None => name,
        }
    }
}

/// A permission request waiting for user action.
#[derive(Debug, Clone)]
pub struct PendingPermission {
    pub request_id: u64,
    pub title: String,
    pub description: Option<String>,
    pub options: Vec<PermissionOptionUi>,
    /// The tool call the permission is about (ACP `ToolCallPermissionSubject`): the UI can show
    /// what it does (its command, diff, locations) next to the question.
    pub tool_call_id: Option<String>,
    /// A shell command waiting to run (ACP `CommandPermissionSubject`, or a local
    /// `run_command`), so the UI can explain it before the user approves.
    pub command: Option<PermissionCommand>,
}

/// A shell command a permission request is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionCommand {
    pub command: String,
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct PermissionOptionUi {
    pub option_id: String,
    pub name: String,
    pub is_allow: bool,
    /// Says yes to this one request (`allow_once`), and nothing more.
    pub allows_once: bool,
    /// Says no to this one request (`reject_once`). An option that is neither this nor
    /// `is_allow` can be anything: a lasting refusal, or a kind this client does not know.
    pub refuses_once: bool,
}

/// A selectable option inside a single-select or multi-select elicitation field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElicitationChoice {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

/// `format` of a text elicitation field (ACP v2 `StringFormat`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextFormat {
    Email,
    Uri,
    /// `YYYY-MM-DD`.
    Date,
    /// RFC 3339, e.g. `2026-11-30T14:00:00+01:00`.
    DateTime,
    /// An unknown format: an annotation only, never enforced.
    Other(String),
}

/// Supported input kinds for an ACP v2 form elicitation field, with the schema's constraints.
/// Validation of answers against these lives in `services::agent::elicitation_validation`.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationFieldKind {
    Text {
        default: Option<String>,
        min_length: Option<u32>,
        max_length: Option<u32>,
        format: Option<TextFormat>,
    },
    SingleSelect {
        options: Vec<ElicitationChoice>,
        default: Option<String>,
    },
    MultiSelect {
        options: Vec<ElicitationChoice>,
        defaults: Vec<String>,
        min_items: Option<u64>,
        max_items: Option<u64>,
    },
    Boolean {
        default: Option<bool>,
    },
    Integer {
        default: Option<i64>,
        minimum: Option<i64>,
        maximum: Option<i64>,
    },
    Number {
        default: Option<f64>,
        minimum: Option<f64>,
        maximum: Option<f64>,
    },
}

/// A single property in an ACP v2 form elicitation schema.
#[derive(Debug, Clone, PartialEq)]
pub struct ElicitationField {
    pub name: String,
    pub label: String,
    pub description: Option<String>,
    pub required: bool,
    pub kind: ElicitationFieldKind,
}

/// Mode of an ACP v2 elicitation request.
#[derive(Debug, Clone, PartialEq)]
pub enum ElicitationModeUi {
    Form {
        title: Option<String>,
        description: Option<String>,
        fields: Vec<ElicitationField>,
    },
    Url {
        url: String,
        elicitation_id: String,
    },
}

/// An elicitation request waiting for user action.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingElicitation {
    pub request_id: u64,
    pub message: String,
    pub mode: ElicitationModeUi,
}

/// Structured content block carried by an ACP v2 tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallBlock {
    Text(String),
    Diff {
        patch: Option<String>,
        changed_files: usize,
    },
    Terminal {
        terminal_id: String,
    },
    SubagentSession {
        session_id: String,
    },
}

/// Prompt attachment capabilities advertised by the ACP v2 agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptCapabilitiesInfo {
    pub image: bool,
    pub audio: bool,
    pub embedded_context: bool,
    pub skill: bool,
}
