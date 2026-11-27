//! Message and state types shared between the ACP v2 worker and the GPUI interface.

use std::path::PathBuf;

use chrono::{DateTime, Utc};

// ============================================================================
// UI -> ACP Worker Requests
// ============================================================================

/// Commands sent from the GPUI frontend to the background ACP v2 worker.
#[derive(Debug, Clone)]
pub enum AgentRequest {
    /// Launch and connect to an ACP v2 agent subprocess.
    Connect { command: String, cwd: PathBuf },
    /// Close the active session and disconnect from the current ACP agent.
    Disconnect,
    /// Authenticate via an agent-managed auth method (`auth/login`), then start a session if needed.
    Authenticate { method_id: String, method_name: String },
    /// Retry opening/using a session after completing an external terminal login.
    RetrySession,
    /// Sign out (`auth/logout`) on the active ACP connection.
    Logout,
    /// Send a prompt turn (with optional attached file paths).
    Prompt {
        content: String,
        files: Vec<PathBuf>,
    },
    /// Cancel the currently running foreground work (`session/cancel`).
    Cancel,
    /// Close the current session and start a fresh ACP v2 session (`session/new`).
    NewSession,
    /// Update a session configuration option (e.g. model, mode, thought level).
    SetConfigOption { config_id: String, value_id: String },
    /// Respond to a pending `session/request_permission` request from the agent.
    RespondPermission {
        request_id: u64,
        decision: PermissionDecision,
    },
}

/// User's response to an ACP v2 permission request.
#[derive(Debug, Clone)]
pub enum PermissionDecision {
    Selected(String),
    Cancelled,
}

// ============================================================================
// ACP Worker -> UI Events
// ============================================================================

/// Three-way patch value matching ACP v2 `MaybeUndefined` semantics.
#[derive(Debug, Clone)]
pub enum FieldPatch<T> {
    Unchanged,
    Clear,
    Set(T),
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
    /// Successfully initialized ACP v2 and created a session.
    Connected {
        agent_name: String,
        agent_version: Option<String>,
        session_id: String,
        config_options: Vec<ConfigSelector>,
        auth_methods: Vec<AuthMethodUi>,
    },
    /// Connection closed or disconnected.
    Disconnected { reason: Option<String> },
    /// A new session was created on the active connection.
    SessionCreated {
        session_id: String,
        config_options: Vec<ConfigSelector>,
    },
    /// Streamed assistant text chunk (`agent_message_chunk`).
    AgentMessageChunk { message_id: String, text: String },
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
        status: FieldPatch<String>,
        content: FieldPatch<String>,
    },
    /// Streamed tool call content chunk (`tool_call_content_chunk`).
    ToolCallContentChunk { id: String, content: String },
    /// Session foreground activity state update (`state_update`).
    SessionState {
        is_busy: bool,
        stop_reason: Option<String>,
    },
    /// Session configuration options replaced (`config_option_update`).
    ConfigOptionsUpdated(Vec<ConfigSelector>),
    /// Agent requested user approval (`session/request_permission`).
    PermissionRequested(PendingPermission),
    /// An informational notice from the agent (`notice`).
    Notice(String),
    /// An error occurred during connection, session setup, or prompt execution.
    Error(String),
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
        session_id: String,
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

/// A selectable session configuration option (such as model, mode, or thought level).
#[derive(Debug, Clone)]
pub struct ConfigSelector {
    pub id: String,
    pub name: String,
    pub is_model: bool,
    pub current_value: String,
    pub options: Vec<ConfigSelectOption>,
}

#[derive(Debug, Clone)]
pub struct ConfigSelectOption {
    pub value: String,
    pub name: String,
}

/// A permission request waiting for user action.
#[derive(Debug, Clone)]
pub struct PendingPermission {
    pub request_id: u64,
    pub title: String,
    pub description: Option<String>,
    pub options: Vec<PermissionOptionUi>,
}

#[derive(Debug, Clone)]
pub struct PermissionOptionUi {
    pub option_id: String,
    pub name: String,
    pub is_allow: bool,
}

// ============================================================================
// UI Message Transcript Types
// ============================================================================

/// Role of a message rendered in the chat transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRole {
    User,
    Assistant,
    Thought,
    ToolCall,
    System,
}

/// A single entry in the chat transcript.
#[derive(Debug, Clone)]
pub struct UiMessage {
    pub role: MessageRole,
    /// Protocol-assigned `messageId` for ACP v2 messages (when available).
    pub message_id: Option<String>,
    pub content: String,
    #[allow(dead_code)]
    pub timestamp: DateTime<Utc>,
    pub tool_call: Option<ToolCallInfo>,
}

/// Display metadata for a tool call entry in the transcript.
#[derive(Debug, Clone)]
pub struct ToolCallInfo {
    pub id: String,
    pub title: String,
    pub status: String,
}

impl UiMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            message_id: None,
            content: content.into(),
            timestamp: Utc::now(),
            tool_call: None,
        }
    }

    pub fn assistant(message_id: Option<String>, content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Assistant,
            message_id,
            content: content.into(),
            timestamp: Utc::now(),
            tool_call: None,
        }
    }

    pub fn thought(message_id: Option<String>, content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Thought,
            message_id,
            content: content.into(),
            timestamp: Utc::now(),
            tool_call: None,
        }
    }

    pub fn tool_call(
        id: String,
        title: String,
        status: String,
        content: Option<String>,
    ) -> Self {
        Self {
            role: MessageRole::ToolCall,
            message_id: None,
            content: content.unwrap_or_default(),
            timestamp: Utc::now(),
            tool_call: Some(ToolCallInfo { id, title, status }),
        }
    }

    pub fn notice(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::System,
            message_id: None,
            content: content.into(),
            timestamp: Utc::now(),
            tool_call: None,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::System,
            message_id: None,
            content: format!("Error: {}", content.into()),
            timestamp: Utc::now(),
            tool_call: None,
        }
    }
}
