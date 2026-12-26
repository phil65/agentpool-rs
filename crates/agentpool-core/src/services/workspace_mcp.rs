//! Built-in opt-in `agentpool-workspace` MCP server (GPUI-free, `smol`-native).
//!
//! Exposes live desktop workspace metadata and safe UI actions to connected ACP v2
//! agents over either:
//! - **In-process MCP-over-ACP** (`McpAcpBridge::register_or_get_in_process`) when
//!   the agent advertises `capabilities.mcp_capabilities.acp` (zero sockets/ports), or
//! - **Ephemeral loopback Streamable HTTP** (`127.0.0.1:<port>/mcp` with a per-launch
//!   random `Authorization: Bearer <token>`) for any ACP agent supporting HTTP MCP.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use agent_client_protocol::v2::schema::{McpError, MessageMcpRequest, MessageMcpResponse};
use async_channel::{Receiver, Sender, WeakSender, unbounded};
use serde::Serialize;
use serde_json::{Map, Value, json};
use smol::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Canonical MCP server name registered for the built-in desktop workspace server.
pub const WORKSPACE_MCP_SERVER_NAME: &str = "agentpool-workspace";

/// Protocol version advertised during MCP `initialize`.
const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Hard upper bound on a single HTTP MCP request body (2 MiB).
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Hard upper bound on HTTP request header block (32 KiB).
const MAX_HTTP_HEADER_BYTES: usize = 32 * 1024;
/// Longest line between the chunks of a chunked HTTP body.
const MAX_CHUNK_LINE_BYTES: usize = 4096;
/// Time a client gets to send one complete request (headers and body). Without it a local
/// client that stops sending mid-request holds its connection task open forever. Handling
/// the request (e.g. a long `ask_agent`) is not covered by it.
const HTTP_REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Default timeout for a delegated `ask_agent` turn (5 minutes).
const DEFAULT_DELEGATION_TIMEOUT_SECS: u64 = 300;
/// Minimum allowed `ask_agent` timeout (seconds).
const MIN_DELEGATION_TIMEOUT_SECS: u64 = 5;
/// Maximum allowed `ask_agent` timeout (30 minutes).
const MAX_DELEGATION_TIMEOUT_SECS: u64 = 1800;
/// Default number of recent messages returned by `read_session`.
const DEFAULT_READ_SESSION_MAX_MESSAGES: usize = 30;
/// Maximum number of recent messages returned by `read_session`.
const MAX_READ_SESSION_MESSAGES: usize = 100;
/// Timeout for fast local workspace RPCs (`read_session`, `cancel_agent_task`).
const LOCAL_WORKSPACE_RPC_TIMEOUT: Duration = Duration::from_secs(10);

// ============================================================================
// Workspace State Snapshot & UI Actions
// ============================================================================

/// Read-only summary of one open ACP connection hosted in the desktop workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceConnectionInfo {
    pub id: u64,
    pub label: String,
    pub agent_name: Option<String>,
    pub status: String,
    pub cwd: String,
    pub is_active: bool,
    pub active_session_id: Option<String>,
    pub open_session_ids: Vec<String>,
}

/// Read-only summary of one session visible in the workspace sidebar/connections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceSessionInfo {
    pub connection_id: u64,
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub archived: bool,
    pub pinned: bool,
    pub is_open: bool,
}

/// Read-only summary of one configured ACP agent profile in `agents.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceAgentProfileInfo {
    pub id: String,
    pub name: String,
    pub source_kind: String,
    pub target: String,
    pub is_default: bool,
}

/// Point-in-time snapshot of live desktop workspace state exposed to read-only MCP tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WorkspaceSnapshot {
    pub active_connection_id: u64,
    pub connections: Vec<WorkspaceConnectionInfo>,
    pub sessions: Vec<WorkspaceSessionInfo>,
    pub agent_profiles: Vec<WorkspaceAgentProfileInfo>,
}

/// One compact message summary returned by `read_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceTranscriptMessage {
    pub role: String,
    pub text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<String>,
}

/// Transcript snapshot returned by `read_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceSessionTranscript {
    pub connection_id: u64,
    pub session_id: String,
    pub title: String,
    pub is_running: bool,
    pub total_entries: usize,
    pub messages: Vec<WorkspaceTranscriptMessage>,
}

/// Completed outcome returned by `ask_agent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DelegationOutcome {
    pub connection_id: u64,
    pub session_id: String,
    pub agent_name: String,
    pub status: String,
    pub response_text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<String>,
}

/// UI / workspace action dispatched by an MCP tool call to the foreground GPUI workspace.
#[derive(Debug)]
pub enum WorkspaceMcpAction {
    /// Open a local file (and optional 1-based line number) in the docked File Viewer panel.
    OpenFile { path: PathBuf, line: Option<u32> },
    /// Pin an existing session side-by-side in a split pane inside the workspace dock.
    OpenSplitSession {
        connection_id: Option<u64>,
        session_id: String,
    },
    /// Send a desktop notification to the user.
    NotifyUser { title: String, message: String },
    /// Read recent transcript messages from an open workspace session.
    ReadSession {
        connection_id: Option<u64>,
        session_id: String,
        max_messages: usize,
        reply_tx: Sender<Result<WorkspaceSessionTranscript, String>>,
    },
    /// Delegate a prompt turn to another live connection or saved ACP agent profile
    /// (always with depth=1 guard: `workspace_mcp = None` on the child session).
    AskAgent {
        delegation_id: u64,
        target: String,
        prompt: String,
        cwd: Option<PathBuf>,
        session_id: Option<String>,
        open_in_split: bool,
        reply_tx: Sender<Result<DelegationOutcome, String>>,
    },
    /// Automatically sent when an `ask_agent` future is cancelled or times out.
    CancelDelegation { delegation_id: u64 },
    /// Explicitly cancel a running turn on a target connection/session.
    CancelAgentTask {
        connection_id: u64,
        session_id: Option<String>,
        reply_tx: Sender<Result<String, String>>,
    },
}

/// RAII guard that notifies the workspace to cancel an in-flight delegation if the
/// MCP caller cancels its request or hits the timeout before a reply arrives.
struct DelegationCancelGuard {
    delegation_id: u64,
    action_tx: Sender<WorkspaceMcpAction>,
    completed: bool,
}

impl DelegationCancelGuard {
    fn disarm(&mut self) {
        self.completed = true;
    }
}

impl Drop for DelegationCancelGuard {
    fn drop(&mut self) {
        if !self.completed {
            let _ = self
                .action_tx
                .try_send(WorkspaceMcpAction::CancelDelegation {
                    delegation_id: self.delegation_id,
                });
        }
    }
}

// ============================================================================
// Built-In MCP Router (`WorkspaceMcpServer`)
// ============================================================================

/// Cheaply cloneable, thread-safe built-in `agentpool-workspace` MCP server.
#[derive(Clone)]
pub struct WorkspaceMcpServer {
    snapshot: Arc<RwLock<WorkspaceSnapshot>>,
    allow_delegation: Arc<AtomicBool>,
    next_delegation_id: Arc<AtomicU64>,
    action_tx: Sender<WorkspaceMcpAction>,
}

impl std::fmt::Debug for WorkspaceMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceMcpServer")
            .field("allow_delegation", &self.allow_delegation())
            .finish_non_exhaustive()
    }
}

/// A [`WorkspaceMcpServer`] handle that does not keep the UI action channel open.
///
/// Held by the loopback HTTP accept loop, which runs (and is dropped) on smol's executor
/// threads: a strong handle there could be the last sender, closing the channel (and waking
/// the UI's receiver task) from a foreign thread after the workspace itself is gone.
#[derive(Clone)]
struct WeakWorkspaceMcpServer {
    snapshot: Arc<RwLock<WorkspaceSnapshot>>,
    allow_delegation: Arc<AtomicBool>,
    next_delegation_id: Arc<AtomicU64>,
    action_tx: WeakSender<WorkspaceMcpAction>,
}

impl WeakWorkspaceMcpServer {
    /// A strong handle while the workspace UI is alive.
    fn upgrade(&self) -> Option<WorkspaceMcpServer> {
        Some(WorkspaceMcpServer {
            snapshot: self.snapshot.clone(),
            allow_delegation: self.allow_delegation.clone(),
            next_delegation_id: self.next_delegation_id.clone(),
            action_tx: self.action_tx.upgrade()?,
        })
    }
}

impl WorkspaceMcpServer {
    fn downgrade(&self) -> WeakWorkspaceMcpServer {
        WeakWorkspaceMcpServer {
            snapshot: self.snapshot.clone(),
            allow_delegation: self.allow_delegation.clone(),
            next_delegation_id: self.next_delegation_id.clone(),
            action_tx: self.action_tx.downgrade(),
        }
    }

    /// Create a new workspace MCP server paired with its UI action receiver channel.
    pub fn new() -> (Self, Receiver<WorkspaceMcpAction>) {
        let (action_tx, action_rx) = unbounded();
        let server = Self {
            snapshot: Arc::new(RwLock::new(WorkspaceSnapshot::default())),
            allow_delegation: Arc::new(AtomicBool::new(false)),
            next_delegation_id: Arc::new(AtomicU64::new(1)),
            action_tx,
        };
        (server, action_rx)
    }

    /// Enable or disable cross-agent delegation tools (`ask_agent`, `cancel_agent_task`).
    pub fn set_allow_delegation(&self, allowed: bool) {
        self.allow_delegation.store(allowed, Ordering::SeqCst);
    }

    /// Whether cross-agent delegation tools are currently enabled.
    pub fn allow_delegation(&self) -> bool {
        self.allow_delegation.load(Ordering::SeqCst)
    }

    /// Replace the live workspace snapshot served by read-only MCP tools.
    pub fn update_snapshot(&self, snapshot: WorkspaceSnapshot) {
        if let Ok(mut guard) = self.snapshot.write() {
            *guard = snapshot;
        }
    }

    /// Read a clone of the latest workspace snapshot.
    pub fn snapshot(&self) -> WorkspaceSnapshot {
        self.snapshot.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Handle an incoming ACP `mcp/message` request asynchronously in-process.
    pub async fn handle_acp_mcp_request(&self, req: &MessageMcpRequest) -> MessageMcpResponse {
        match self.dispatch_method(&req.method, req.params.as_ref()).await {
            Ok(result) => MessageMcpResponse::success(result),
            Err((code, message)) => MessageMcpResponse::error(McpError::new(code, message)),
        }
    }

    /// Handle one JSON-RPC 2.0 request/notification payload asynchronously (Streamable HTTP).
    ///
    /// Returns `None` for JSON-RPC notifications (messages without an `"id"` field).
    pub async fn handle_jsonrpc_value(&self, msg: &Value) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            return Some(jsonrpc_error(Value::Null, -32600, "Invalid Request"));
        };
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return id.map(|req_id| jsonrpc_error(req_id, -32600, "Missing method"));
        };

        // Notifications carry no `id` and expect no JSON-RPC response body.
        let req_id = id?;

        let params = obj.get("params").and_then(Value::as_object);
        match self.dispatch_method(method, params).await {
            Ok(result) => Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": result,
            })),
            Err((code, message)) => Some(jsonrpc_error(req_id, code, message)),
        }
    }

    async fn dispatch_method(
        &self,
        method: &str,
        params: Option<&Map<String, Value>>,
    ) -> Result<Value, (i32, String)> {
        match method {
            "initialize" => Ok(self.handle_initialize(params)),
            "notifications/initialized" | "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({
                "tools": workspace_tool_definitions(self.allow_delegation())
            })),
            "tools/call" => self.handle_tool_call(params).await,
            other => Err((-32601, format!("Method not found: {other}"))),
        }
    }

    fn handle_initialize(&self, params: Option<&Map<String, Value>>) -> Value {
        let client_version = params
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .unwrap_or(MCP_PROTOCOL_VERSION);
        json!({
            "protocolVersion": client_version,
            "capabilities": {
                "tools": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": WORKSPACE_MCP_SERVER_NAME,
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": "Inspect the live agentpool-rs desktop workspace (open connections, sessions, configured agent profiles) and perform safe UI actions such as opening files in the docked viewer, splitting sessions side-by-side, or notifying the user."
        })
    }

    async fn handle_tool_call(
        &self,
        params: Option<&Map<String, Value>>,
    ) -> Result<Value, (i32, String)> {
        let Some(params) = params else {
            return Err((-32602, "Missing params for tools/call".into()));
        };
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err((-32602, "Missing tool name".into()));
        };
        let args = params
            .get("arguments")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        match name {
            "list_connections" => {
                let snap = self.snapshot();
                Ok(tool_json_result(&json!({
                    "active_connection_id": snap.active_connection_id,
                    "connections": snap.connections,
                })))
            }
            "list_sessions" => {
                let snap = self.snapshot();
                let filter_conn_id = args.get("connection_id").and_then(Value::as_u64);
                let include_archived = args
                    .get("include_archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let sessions: Vec<&WorkspaceSessionInfo> = snap
                    .sessions
                    .iter()
                    .filter(|s| {
                        filter_conn_id.is_none_or(|cid| s.connection_id == cid)
                            && (include_archived || !s.archived)
                    })
                    .collect();
                Ok(tool_json_result(&json!({ "sessions": sessions })))
            }
            "list_agent_profiles" => {
                let snap = self.snapshot();
                Ok(tool_json_result(&json!({
                    "profiles": snap.agent_profiles,
                })))
            }
            "open_file_in_viewer" => {
                let Some(raw_path) = args
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                else {
                    return Ok(tool_error_result(
                        "Missing required string argument `path`.",
                    ));
                };
                let path = PathBuf::from(raw_path);
                let resolved = if path.is_absolute() {
                    path
                } else {
                    let snap = self.snapshot();
                    let active_cwd = snap
                        .connections
                        .iter()
                        .find(|c| c.is_active)
                        .or_else(|| snap.connections.first())
                        .map(|c| PathBuf::from(&c.cwd));
                    match active_cwd {
                        Some(cwd) => cwd.join(&path),
                        None => path,
                    }
                };
                if !resolved.is_file() {
                    return Ok(tool_error_result(&format!(
                        "File does not exist or is not a regular file: {}",
                        resolved.display()
                    )));
                }
                let line = args
                    .get("line")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0);
                let display = resolved.display().to_string();
                let _ = self.action_tx.try_send(WorkspaceMcpAction::OpenFile {
                    path: resolved,
                    line,
                });
                Ok(tool_json_result(&json!({
                    "opened": true,
                    "path": display,
                    "line": line,
                })))
            }
            "open_session_in_split" => {
                let Some(session_id) = args
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    return Ok(tool_error_result(
                        "Missing required string argument `session_id`.",
                    ));
                };
                let connection_id = args.get("connection_id").and_then(Value::as_u64);
                let snap = self.snapshot();
                let target_conn = connection_id.or_else(|| {
                    snap.sessions
                        .iter()
                        .find(|s| s.session_id == session_id)
                        .map(|s| s.connection_id)
                });
                let exists = snap.sessions.iter().any(|s| {
                    s.session_id == session_id
                        && target_conn.is_none_or(|cid| s.connection_id == cid)
                }) || snap.connections.iter().any(|c| {
                    target_conn.is_none_or(|cid| c.id == cid)
                        && (c.active_session_id.as_deref() == Some(session_id.as_str())
                            || c.open_session_ids.iter().any(|id| id == &session_id))
                });
                if !exists {
                    return Ok(tool_error_result(&format!(
                        "Session `{session_id}` was not found in the workspace."
                    )));
                }
                let _ = self
                    .action_tx
                    .try_send(WorkspaceMcpAction::OpenSplitSession {
                        connection_id: target_conn,
                        session_id: session_id.clone(),
                    });
                Ok(tool_json_result(&json!({
                    "opened_split": true,
                    "connection_id": target_conn.unwrap_or(snap.active_connection_id),
                    "session_id": session_id,
                })))
            }
            "notify_user" => {
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("agentpool-rs")
                    .to_string();
                let Some(message) = args
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    return Ok(tool_error_result(
                        "Missing required string argument `message`.",
                    ));
                };
                let _ = self.action_tx.try_send(WorkspaceMcpAction::NotifyUser {
                    title: title.clone(),
                    message: message.clone(),
                });
                Ok(tool_json_result(&json!({
                    "notified": true,
                    "title": title,
                })))
            }
            "read_session" => {
                let Some(session_id) = args
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    return Ok(tool_error_result(
                        "Missing required string argument `session_id`.",
                    ));
                };
                let connection_id = args.get("connection_id").and_then(Value::as_u64);
                let max_messages = args
                    .get("max_messages")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .map(|n| n.clamp(1, MAX_READ_SESSION_MESSAGES))
                    .unwrap_or(DEFAULT_READ_SESSION_MAX_MESSAGES);

                let (reply_tx, reply_rx) = unbounded();
                if self
                    .action_tx
                    .try_send(WorkspaceMcpAction::ReadSession {
                        connection_id,
                        session_id,
                        max_messages,
                        reply_tx,
                    })
                    .is_err()
                {
                    return Ok(tool_error_result("Workspace UI is unavailable."));
                }

                match recv_with_timeout(&reply_rx, LOCAL_WORKSPACE_RPC_TIMEOUT).await {
                    Some(Ok(transcript)) => Ok(tool_json_result(&json!(transcript))),
                    Some(Err(err)) => Ok(tool_error_result(&err)),
                    None => Ok(tool_error_result("Timed out reading session transcript.")),
                }
            }
            "ask_agent" => {
                if !self.allow_delegation() {
                    return Ok(tool_error_result(
                        "Cross-agent delegation is disabled. Enable 'Allow cross-agent delegation' in Session Context & MCP Servers.",
                    ));
                }
                let Some(target) = args
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    return Ok(tool_error_result(
                        "Missing required string argument `target` (connection ID, agent name, or saved profile ID/name).",
                    ));
                };
                let Some(prompt) = args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    return Ok(tool_error_result(
                        "Missing required string argument `prompt`.",
                    ));
                };
                let cwd = args
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                let session_id = args
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let open_in_split = args
                    .get("open_in_split")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let timeout_secs = args
                    .get("timeout_secs")
                    .and_then(Value::as_u64)
                    .map(|s| s.clamp(MIN_DELEGATION_TIMEOUT_SECS, MAX_DELEGATION_TIMEOUT_SECS))
                    .unwrap_or(DEFAULT_DELEGATION_TIMEOUT_SECS);

                let delegation_id = self.next_delegation_id.fetch_add(1, Ordering::Relaxed);
                let (reply_tx, reply_rx) = unbounded();
                if self
                    .action_tx
                    .try_send(WorkspaceMcpAction::AskAgent {
                        delegation_id,
                        target,
                        prompt,
                        cwd,
                        session_id,
                        open_in_split,
                        reply_tx,
                    })
                    .is_err()
                {
                    return Ok(tool_error_result("Workspace UI is unavailable."));
                }

                let mut cancel_guard = DelegationCancelGuard {
                    delegation_id,
                    action_tx: self.action_tx.clone(),
                    completed: false,
                };

                match recv_with_timeout(&reply_rx, Duration::from_secs(timeout_secs)).await {
                    Some(Ok(outcome)) => {
                        cancel_guard.disarm();
                        Ok(tool_json_result(&json!(outcome)))
                    }
                    Some(Err(err)) => {
                        cancel_guard.disarm();
                        Ok(tool_error_result(&err))
                    }
                    None => {
                        // Drop `cancel_guard` armed so the workspace cancels the timed-out turn.
                        Ok(tool_error_result(&format!(
                            "Delegated agent task timed out after {timeout_secs}s and was cancelled."
                        )))
                    }
                }
            }
            "cancel_agent_task" => {
                if !self.allow_delegation() {
                    return Ok(tool_error_result(
                        "Cross-agent delegation is disabled. Enable 'Allow cross-agent delegation' in Session Context & MCP Servers.",
                    ));
                }
                let Some(connection_id) = args.get("connection_id").and_then(Value::as_u64) else {
                    return Ok(tool_error_result(
                        "Missing required integer argument `connection_id`.",
                    ));
                };
                let session_id = args
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let (reply_tx, reply_rx) = unbounded();
                if self
                    .action_tx
                    .try_send(WorkspaceMcpAction::CancelAgentTask {
                        connection_id,
                        session_id,
                        reply_tx,
                    })
                    .is_err()
                {
                    return Ok(tool_error_result("Workspace UI is unavailable."));
                }

                match recv_with_timeout(&reply_rx, LOCAL_WORKSPACE_RPC_TIMEOUT).await {
                    Some(Ok(summary)) => Ok(tool_json_result(&json!({
                        "cancelled": true,
                        "detail": summary,
                    }))),
                    Some(Err(err)) => Ok(tool_error_result(&err)),
                    None => Ok(tool_error_result("Timed out cancelling agent task.")),
                }
            }
            unknown => Err((-32602, format!("Unknown tool: {unknown}"))),
        }
    }
}

async fn recv_with_timeout<T>(rx: &Receiver<T>, timeout: Duration) -> Option<T> {
    smol::future::or(async { rx.recv().await.ok() }, async {
        smol::Timer::after(timeout).await;
        None
    })
    .await
}

fn jsonrpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn tool_json_result(payload: &Value) -> Value {
    let text = serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload,
        "isError": false,
    })
}

fn tool_error_result(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true,
    })
}

/// JSON Schema definitions for built-in `agentpool-workspace` MCP tools.
///
/// Cross-agent delegation tools (`ask_agent`, `cancel_agent_task`) are only advertised
/// when `allow_delegation` is explicitly enabled.
pub fn workspace_tool_definitions(allow_delegation: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "list_connections",
            "description": "List all open ACP agent connections hosted in the agentpool-rs desktop workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_sessions",
            "description": "List sessions across open workspace connections, optionally filtered by connection_id or archived state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection_id": {
                        "type": "integer",
                        "description": "Optional connection ID to filter sessions."
                    },
                    "include_archived": {
                        "type": "boolean",
                        "description": "Include archived sessions (default false)."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_agent_profiles",
            "description": "List saved ACP agent profiles (local, registry, and remote) configured in agentpool-rs.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "open_file_in_viewer",
            "description": "Open a local file in the docked right-hand File Viewer panel in agentpool-rs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path or path relative to the active connection's working directory."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based line number to highlight."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "open_session_in_split",
            "description": "Open an existing session side-by-side in a pinned split pane inside the workspace dock.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Session identifier to pin in a split pane."
                    },
                    "connection_id": {
                        "type": "integer",
                        "description": "Optional owning connection ID (inferred if omitted)."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "notify_user",
            "description": "Send a desktop notification to alert the user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Optional notification title (defaults to agentpool-rs)."
                    },
                    "message": {
                        "type": "string",
                        "description": "Notification body text."
                    }
                },
                "required": ["message"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "read_session",
            "description": "Read recent transcript messages and tool call summaries from an open session in the desktop workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Open session ID to inspect."
                    },
                    "connection_id": {
                        "type": "integer",
                        "description": "Optional owning connection ID (inferred if omitted)."
                    },
                    "max_messages": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum number of most recent messages to return (default 30)."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
    ];

    if allow_delegation {
        tools.push(json!({
            "name": "ask_agent",
            "description": "Delegate a prompt to another live workspace connection or saved ACP agent profile, streaming visibly in the desktop UI (depth=1 guard prevents nested delegation) and returning the assistant's response once complete.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Target connection ID (e.g. '2'), open agent name, or saved agent profile ID/name from list_agent_profiles."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Task or question to send to the target agent."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional working directory for the delegated session."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional session ID from an earlier `ask_agent` result on the target connection, to continue that delegated conversation instead of opening a fresh session. Sessions not opened by `ask_agent` are refused."
                    },
                    "open_in_split": {
                        "type": "boolean",
                        "description": "Auto-pin the delegated session into a side-by-side split pane so the user can watch live (default true)."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 5,
                        "maximum": 1800,
                        "description": "Maximum seconds to wait for the delegated turn to complete (default 300)."
                    }
                },
                "required": ["target", "prompt"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "cancel_agent_task",
            "description": "Cancel an in-flight turn on a target workspace connection/session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection_id": {
                        "type": "integer",
                        "description": "Target connection ID."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional target session ID (defaults to the connection's active session)."
                    }
                },
                "required": ["connection_id"],
                "additionalProperties": false
            }
        }));
    }

    tools
}

// ============================================================================
// Ephemeral Loopback Streamable HTTP Server (`127.0.0.1:<port>/mcp`)
// ============================================================================

/// Ephemeral loopback Streamable HTTP server exposing [`WorkspaceMcpServer`] with
/// per-launch Bearer token authentication. Shuts down cleanly when dropped.
pub struct WorkspaceMcpHttpServer {
    url: String,
    bearer_token: String,
    _accept_task: smol::Task<()>,
}

impl WorkspaceMcpHttpServer {
    /// Bind `127.0.0.1:0` and start serving Streamable HTTP MCP requests on `/mcp`.
    pub fn start(server: WorkspaceMcpServer) -> std::io::Result<Self> {
        let std_listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let addr = std_listener.local_addr()?;
        let listener = smol::net::TcpListener::try_from(std_listener)?;
        let bearer_token = generate_bearer_token()?;
        let url = format!("http://{addr}/mcp");

        let token_for_loop = bearer_token.clone();
        let server = server.downgrade();
        let accept_task = smol::spawn(async move {
            loop {
                let Ok((stream, _peer)) = listener.accept().await else {
                    break;
                };
                // The workspace UI is gone: refuse by closing the connection.
                let Some(srv) = server.upgrade() else {
                    continue;
                };
                let expected_token = token_for_loop.clone();
                smol::spawn(async move {
                    let _ = handle_http_connection(
                        stream,
                        srv,
                        expected_token,
                        HTTP_REQUEST_READ_TIMEOUT,
                    )
                    .await;
                })
                .detach();
            }
        });

        Ok(Self {
            url,
            bearer_token,
            _accept_task: accept_task,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn bearer_token(&self) -> &str {
        &self.bearer_token
    }
}

fn generate_bearer_token() -> std::io::Result<String> {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf)
        .map_err(|err| std::io::Error::other(format!("OS CSPRNG failed: {err}")))?;
    let mut hex = String::with_capacity(buf.len() * 2);
    for byte in buf {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Read from `stream`, failing with `TimedOut` once `deadline` has passed.
async fn read_before(
    stream: &mut smol::net::TcpStream,
    buf: &mut [u8],
    deadline: Instant,
) -> std::io::Result<usize> {
    smol::future::or(stream.read(buf), async {
        smol::Timer::at(deadline).await;
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "HTTP request read timed out",
        ))
    })
    .await
}

/// The first line of `buf` without its CRLF, reading on until there is one; `None` if it is
/// longer than a line of a chunked body gets, or the client has stopped sending.
async fn take_line(
    stream: &mut smol::net::TcpStream,
    buf: &mut Vec<u8>,
    deadline: Instant,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = buf.windows(2).position(|w| w == b"\r\n") {
            let mut line: Vec<u8> = buf.drain(..end + 2).collect();
            line.truncate(end);
            return Ok(Some(line));
        }
        if buf.len() >= MAX_CHUNK_LINE_BYTES {
            return Ok(None);
        }
        let n = read_before(stream, &mut chunk, deadline).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Read a body sent with `Transfer-Encoding: chunked`, of which `buf` has already arrived. The
/// inner error is the HTTP status to answer with.
async fn read_chunked_body(
    stream: &mut smol::net::TcpStream,
    mut buf: Vec<u8>,
    deadline: Instant,
) -> std::io::Result<Result<Vec<u8>, u16>> {
    let mut chunk = [0u8; 4096];
    let mut body = Vec::new();
    loop {
        let Some(line) = take_line(stream, &mut buf, deadline).await? else {
            return Ok(Err(400));
        };
        // Extensions may follow the size.
        let digits = line.split(|&b| b == b';').next().unwrap_or_default();
        let digits = digits.trim_ascii();
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_hexdigit) {
            return Ok(Err(400));
        }
        let size = std::str::from_utf8(digits)
            .ok()
            .and_then(|hex| usize::from_str_radix(hex, 16).ok())
            .filter(|&size| size <= MAX_HTTP_BODY_BYTES - body.len());
        let Some(size) = size else {
            return Ok(Err(413));
        };
        if size == 0 {
            break;
        }
        while buf.len() < size + 2 {
            let n = read_before(stream, &mut chunk, deadline).await?;
            if n == 0 {
                return Ok(Err(400));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        if &buf[size..size + 2] != b"\r\n" {
            return Ok(Err(400));
        }
        body.extend_from_slice(&buf[..size]);
        buf.drain(..size + 2);
    }
    // Trailers, up to an empty line.
    let mut trailers = 0usize;
    while trailers < MAX_HTTP_HEADER_BYTES {
        match take_line(stream, &mut buf, deadline).await? {
            Some(line) if line.is_empty() => return Ok(Ok(body)),
            Some(line) => trailers += line.len(),
            None => break,
        }
    }
    Ok(Err(400))
}

async fn handle_http_connection(
    mut stream: smol::net::TcpStream,
    server: WorkspaceMcpServer,
    expected_token: String,
    read_timeout: Duration,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let read_deadline = Instant::now() + read_timeout;
    let mut scanned = 0usize;

    // 1. Read until end of HTTP headers (\r\n\r\n), scanning only the new bytes each time.
    let header_end = loop {
        if let Some(pos) = buf[scanned..].windows(4).position(|w| w == b"\r\n\r\n") {
            break scanned + pos;
        }
        scanned = buf.len().saturating_sub(3);
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            write_http_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                r#"{"error":"headers too large"}"#,
            )
            .await?;
            return Ok(());
        }
        let n = read_before(&mut stream, &mut chunk, read_deadline).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        write_http_response(
            &mut stream,
            400,
            "Bad Request",
            r#"{"error":"bad request"}"#,
        )
        .await?;
        return Ok(());
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut content_length = Some(0usize);
    let mut chunked = false;
    let mut auth_header: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding") {
                chunked = val.eq_ignore_ascii_case("chunked");
            } else if key.eq_ignore_ascii_case("authorization") {
                auth_header = Some(val.to_string());
            }
        }
    }

    // 2. Verify Bearer token.
    let authorized = auth_header
        .as_deref()
        .and_then(|h| {
            h.strip_prefix("Bearer ")
                .or_else(|| h.strip_prefix("bearer "))
        })
        .is_some_and(|tok| constant_time_eq(tok.trim().as_bytes(), expected_token.as_bytes()));
    if !authorized {
        write_http_response(
            &mut stream,
            401,
            "Unauthorized",
            r#"{"error":"unauthorized"}"#,
        )
        .await?;
        return Ok(());
    }

    if path != "/mcp" {
        write_http_response(&mut stream, 404, "Not Found", r#"{"error":"not found"}"#).await?;
        return Ok(());
    }

    match method {
        "GET" => {
            write_http_response(
                &mut stream,
                405,
                "Method Not Allowed",
                r#"{"error":"SSE GET stream not enabled; use POST /mcp"}"#,
            )
            .await?;
            return Ok(());
        }
        "DELETE" => {
            write_http_response(&mut stream, 204, "No Content", "").await?;
            return Ok(());
        }
        "POST" => {}
        _ => {
            write_http_response(
                &mut stream,
                405,
                "Method Not Allowed",
                r#"{"error":"method not allowed"}"#,
            )
            .await?;
            return Ok(());
        }
    }

    // 3. Read the body, of which the first bytes may have come with the headers.
    let mut body = buf.split_off(header_end + 4);
    let body = if chunked {
        read_chunked_body(&mut stream, body, read_deadline).await?
    } else {
        match content_length {
            Some(length) if length <= MAX_HTTP_BODY_BYTES => {
                while body.len() < length {
                    let to_read = (length - body.len()).min(chunk.len());
                    let n = read_before(&mut stream, &mut chunk[..to_read], read_deadline).await?;
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..n]);
                }
                body.truncate(length);
                Ok(body)
            }
            Some(_) => Err(413),
            None => Err(400),
        }
    };
    let body = match body {
        Ok(body) => body,
        Err(status) => {
            let (reason, error) = match status {
                413 => ("Payload Too Large", r#"{"error":"payload too large"}"#),
                _ => ("Bad Request", r#"{"error":"bad request"}"#),
            };
            write_http_response(&mut stream, status, reason, error).await?;
            return Ok(());
        }
    };

    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            let err_json = jsonrpc_error(Value::Null, -32700, format!("Parse error: {err}"));
            write_http_response(&mut stream, 400, "Bad Request", &err_json.to_string()).await?;
            return Ok(());
        }
    };

    // Support both single JSON-RPC objects and JSON-RPC batch arrays.
    let response_opt = if let Some(items) = parsed.as_array() {
        let mut replies = Vec::new();
        for item in items {
            if let Some(reply) = server.handle_jsonrpc_value(item).await {
                replies.push(reply);
            }
        }
        if replies.is_empty() {
            None
        } else {
            Some(Value::Array(replies))
        }
    } else {
        server.handle_jsonrpc_value(&parsed).await
    };

    match response_opt {
        Some(reply) => {
            write_http_response(&mut stream, 200, "OK", &reply.to_string()).await?;
        }
        None => {
            write_http_response(&mut stream, 202, "Accepted", "").await?;
        }
    }
    Ok(())
}

async fn write_http_response(
    stream: &mut smol::net::TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> std::io::Result<()> {
    let body_bytes = body.as_bytes();
    let header = if body_bytes.is_empty() {
        format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    } else {
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body_bytes.len()
        )
    };
    stream.write_all(header.as_bytes()).await?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).await?;
    }
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v2::schema::{McpRequestId, McpServerAcpId};

    fn acp_mcp_req(method: &str) -> MessageMcpRequest {
        MessageMcpRequest::new(
            McpServerAcpId::new("acp-mcp-1"),
            McpRequestId::new("req-1"),
            method,
        )
    }

    fn sample_snapshot(sample_file: &std::path::Path) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            active_connection_id: 1,
            connections: vec![WorkspaceConnectionInfo {
                id: 1,
                label: "Claude Code".into(),
                agent_name: Some("Claude Code".into()),
                status: "connected".into(),
                cwd: sample_file.parent().unwrap().display().to_string(),
                is_active: true,
                active_session_id: Some("sess-1".into()),
                open_session_ids: vec!["sess-1".into(), "sess-2".into()],
            }],
            sessions: vec![
                WorkspaceSessionInfo {
                    connection_id: 1,
                    session_id: "sess-1".into(),
                    title: "Refactor runtime".into(),
                    cwd: sample_file.parent().unwrap().display().to_string(),
                    archived: false,
                    pinned: true,
                    is_open: true,
                },
                WorkspaceSessionInfo {
                    connection_id: 1,
                    session_id: "sess-archived".into(),
                    title: "Old task".into(),
                    cwd: sample_file.parent().unwrap().display().to_string(),
                    archived: true,
                    pinned: false,
                    is_open: false,
                },
            ],
            agent_profiles: vec![WorkspaceAgentProfileInfo {
                id: "p-claude".into(),
                name: "Claude Code".into(),
                source_kind: "local".into(),
                target: "claude --acp".into(),
                is_default: true,
            }],
        }
    }

    #[test]
    fn acp_in_process_handler_lists_and_executes_workspace_tools() {
        smol::block_on(async {
            let dir =
                std::env::temp_dir().join(format!("agentpool-wmcp-acp-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("hello.rs");
            std::fs::write(&file, "fn main() {}\n").unwrap();

            let (server, action_rx) = WorkspaceMcpServer::new();
            server.update_snapshot(sample_snapshot(&file));

            // initialize
            let init_resp = server
                .handle_acp_mcp_request(&acp_mcp_req("initialize"))
                .await;
            match init_resp {
                MessageMcpResponse::Result { result, .. } => {
                    assert_eq!(result["serverInfo"]["name"], WORKSPACE_MCP_SERVER_NAME);
                }
                other => panic!("unexpected init response: {other:?}"),
            }

            // tools/list hides ask_agent/cancel_agent_task while allow_delegation is false
            let list_resp = server
                .handle_acp_mcp_request(&acp_mcp_req("tools/list"))
                .await;
            match list_resp {
                MessageMcpResponse::Result { result, .. } => {
                    let names: Vec<&str> = result["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|t| t["name"].as_str().unwrap())
                        .collect();
                    assert!(names.contains(&"list_connections"));
                    assert!(names.contains(&"list_sessions"));
                    assert!(names.contains(&"list_agent_profiles"));
                    assert!(names.contains(&"open_file_in_viewer"));
                    assert!(names.contains(&"open_session_in_split"));
                    assert!(names.contains(&"notify_user"));
                    assert!(names.contains(&"read_session"));
                    assert!(!names.contains(&"ask_agent"));
                    assert!(!names.contains(&"cancel_agent_task"));
                }
                other => panic!("unexpected tools/list response: {other:?}"),
            }

            // Calling ask_agent while disabled returns an explicit error
            let mut blocked_params = Map::new();
            blocked_params.insert("name".into(), json!("ask_agent"));
            blocked_params.insert("arguments".into(), json!({ "target": "1", "prompt": "hi" }));
            let blocked_resp = server
                .handle_acp_mcp_request(&acp_mcp_req("tools/call").params(blocked_params))
                .await;
            match blocked_resp {
                MessageMcpResponse::Result { result, .. } => {
                    assert_eq!(result["isError"], true);
                }
                other => panic!("unexpected blocked ask_agent response: {other:?}"),
            }

            // Enabling delegation exposes ask_agent and cancel_agent_task
            server.set_allow_delegation(true);
            let list_deleg_resp = server
                .handle_acp_mcp_request(&acp_mcp_req("tools/list"))
                .await;
            match list_deleg_resp {
                MessageMcpResponse::Result { result, .. } => {
                    let names: Vec<&str> = result["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|t| t["name"].as_str().unwrap())
                        .collect();
                    assert!(names.contains(&"ask_agent"));
                    assert!(names.contains(&"cancel_agent_task"));
                }
                other => panic!("unexpected tools/list response: {other:?}"),
            }

            // list_sessions excludes archived by default
            let mut call_params = Map::new();
            call_params.insert("name".into(), json!("list_sessions"));
            call_params.insert("arguments".into(), json!({}));
            let sessions_resp = server
                .handle_acp_mcp_request(&acp_mcp_req("tools/call").params(call_params))
                .await;
            match sessions_resp {
                MessageMcpResponse::Result { result, .. } => {
                    let arr = result["structuredContent"]["sessions"].as_array().unwrap();
                    assert_eq!(arr.len(), 1);
                    assert_eq!(arr[0]["session_id"], "sess-1");
                }
                other => panic!("unexpected list_sessions response: {other:?}"),
            }

            // open_file_in_viewer resolves relative path against active connection cwd & emits action
            let mut open_params = Map::new();
            open_params.insert("name".into(), json!("open_file_in_viewer"));
            open_params.insert("arguments".into(), json!({ "path": "hello.rs", "line": 1 }));
            let open_resp = server
                .handle_acp_mcp_request(&acp_mcp_req("tools/call").params(open_params))
                .await;
            match open_resp {
                MessageMcpResponse::Result { result, .. } => {
                    assert_eq!(result["isError"], false);
                    assert_eq!(result["structuredContent"]["opened"], true);
                }
                other => panic!("unexpected open_file response: {other:?}"),
            }
            assert!(matches!(
                action_rx.try_recv().unwrap(),
                WorkspaceMcpAction::OpenFile { path, line: Some(1) } if path == file
            ));

            // open_session_in_split emits OpenSplitSession
            let mut split_params = Map::new();
            split_params.insert("name".into(), json!("open_session_in_split"));
            split_params.insert("arguments".into(), json!({ "session_id": "sess-1" }));
            let _ = server
                .handle_acp_mcp_request(&acp_mcp_req("tools/call").params(split_params))
                .await;
            assert!(matches!(
                action_rx.try_recv().unwrap(),
                WorkspaceMcpAction::OpenSplitSession {
                    connection_id: Some(1),
                    session_id,
                } if session_id == "sess-1"
            ));

            // notify_user emits NotifyUser
            let mut notify_params = Map::new();
            notify_params.insert("name".into(), json!("notify_user"));
            notify_params.insert(
                "arguments".into(),
                json!({ "title": "Build Done", "message": "All checks passed." }),
            );
            let _ = server
                .handle_acp_mcp_request(&acp_mcp_req("tools/call").params(notify_params))
                .await;
            assert!(matches!(
                action_rx.try_recv().unwrap(),
                WorkspaceMcpAction::NotifyUser { title, message }
                    if title == "Build Done" && message == "All checks passed."
            ));

            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[test]
    fn ask_agent_awaits_reply_and_emits_cancel_guard_when_dropped() {
        smol::block_on(async {
            let (server, action_rx) = WorkspaceMcpServer::new();
            server.set_allow_delegation(true);

            // 1. Successful roundtrip
            let srv_clone = server.clone();
            let ask_task = smol::spawn(async move {
                let mut params = Map::new();
                params.insert("name".into(), json!("ask_agent"));
                params.insert(
                    "arguments".into(),
                    json!({ "target": "Codex", "prompt": "Audit Cargo.toml" }),
                );
                srv_clone
                    .handle_acp_mcp_request(&acp_mcp_req("tools/call").params(params))
                    .await
            });

            let action = action_rx.recv().await.expect("received AskAgent");
            match action {
                WorkspaceMcpAction::AskAgent {
                    target,
                    prompt,
                    open_in_split,
                    reply_tx,
                    ..
                } => {
                    assert_eq!(target, "Codex");
                    assert_eq!(prompt, "Audit Cargo.toml");
                    assert!(open_in_split);
                    let _ = reply_tx.try_send(Ok(DelegationOutcome {
                        connection_id: 2,
                        session_id: "s-codex".into(),
                        agent_name: "Codex".into(),
                        status: "completed".into(),
                        response_text: "Looks solid!".into(),
                        tool_calls: vec!["read_file".into()],
                    }));
                }
                other => panic!("expected AskAgent, got {other:?}"),
            }

            match ask_task.await {
                MessageMcpResponse::Result { result, .. } => {
                    assert_eq!(result["isError"], false);
                    assert_eq!(result["structuredContent"]["response_text"], "Looks solid!");
                }
                other => panic!("unexpected ask_agent result: {other:?}"),
            }
            assert!(
                action_rx.try_recv().is_err(),
                "disarmed guard must not emit CancelDelegation on normal completion"
            );

            // 2. Dropping an in-flight ask_agent task triggers CancelDelegation automatically
            let srv_cancel = server.clone();
            let cancel_task = smol::spawn(async move {
                let mut params = Map::new();
                params.insert("name".into(), json!("ask_agent"));
                params.insert(
                    "arguments".into(),
                    json!({ "target": "Codex", "prompt": "Long task" }),
                );
                srv_cancel
                    .handle_acp_mcp_request(&acp_mcp_req("tools/call").params(params))
                    .await
            });

            let delegated_id = match action_rx.recv().await.expect("received AskAgent #2") {
                WorkspaceMcpAction::AskAgent { delegation_id, .. } => delegation_id,
                other => panic!("expected AskAgent, got {other:?}"),
            };
            drop(cancel_task);

            let cancel_action = recv_with_timeout(&action_rx, Duration::from_secs(2))
                .await
                .expect("expected CancelDelegation after drop");
            assert!(matches!(
                cancel_action,
                WorkspaceMcpAction::CancelDelegation { delegation_id } if delegation_id == delegated_id
            ));
        });
    }

    #[test]
    fn loopback_http_connection_times_out_a_stalled_request() {
        smol::block_on(async {
            let (server, _rx) = WorkspaceMcpServer::new();
            let listener = smol::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            let mut client = smol::net::TcpStream::connect(addr).await.expect("connect");
            let (stream, _) = listener.accept().await.expect("accept");

            // Headers that never finish: the handler must give up instead of waiting forever.
            client
                .write_all(b"POST /mcp HTTP/1.1\r\nAuthorization: Bearer x\r\n")
                .await
                .expect("write partial headers");
            let started = Instant::now();
            let result =
                handle_http_connection(stream, server, "x".into(), Duration::from_millis(100))
                    .await;
            let err = result.expect_err("a stalled request must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
            assert!(started.elapsed() < Duration::from_secs(5));
        });
    }

    /// The answer to one request with these headers and body, sent in `parts`.
    fn http_answer(headers: &str, parts: &[&[u8]]) -> String {
        smol::block_on(async {
            let (server, _rx) = WorkspaceMcpServer::new();
            let listener = smol::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            let mut client = smol::net::TcpStream::connect(addr).await.expect("connect");
            let (stream, _) = listener.accept().await.expect("accept");
            let send = async {
                let head =
                    format!("POST /mcp HTTP/1.1\r\nAuthorization: Bearer x\r\n{headers}\r\n\r\n");
                client.write_all(head.as_bytes()).await.expect("headers");
                for part in parts {
                    client.write_all(part).await.expect("body");
                    smol::future::yield_now().await;
                }
                let mut answer = Vec::new();
                client.read_to_end(&mut answer).await.expect("answer");
                String::from_utf8(answer).expect("UTF-8")
            };
            let handle =
                handle_http_connection(stream, server, "x".into(), Duration::from_secs(20));
            smol::future::zip(handle, send).await.1
        })
    }

    #[test]
    fn a_chunked_request_is_answered_like_any_other() {
        let ping = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let chunks = |sizes: &[usize]| {
            let (mut rest, mut out) = (&ping[..], Vec::new());
            for &size in sizes {
                let (data, after) = rest.split_at(size.min(rest.len()));
                out.extend_from_slice(format!("{:X};name=value\r\n", data.len()).as_bytes());
                out.extend_from_slice(data);
                out.extend_from_slice(b"\r\n");
                rest = after;
            }
            out
        };
        let mut single = chunks(&[ping.len()]);
        single.extend_from_slice(b"0\r\n\r\n");
        let mut several = chunks(&[1, 20, 19]);
        several.extend_from_slice(b"000\r\nTrailer: value\r\n\r\n");
        let bytewise: Vec<&[u8]> = several.chunks(1).collect();
        for parts in [vec![&single[..]], vec![&several[..]], bytewise] {
            let answer = http_answer("Transfer-Encoding: Chunked", &parts);
            assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
            assert!(answer.ends_with(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#));
        }
    }

    #[test]
    fn a_body_that_cannot_be_read_is_refused() {
        let chunked = "Transfer-Encoding: chunked";
        for (headers, body, status) in [
            (chunked, "x\r\n{}\r\n0\r\n\r\n", 400),
            (chunked, "+2\r\n{}\r\n0\r\n\r\n", 400),
            (chunked, "\r\n\r\n", 400),
            (chunked, "1\r\n{}\r\n0\r\n\r\n", 400),
            (chunked, "200001\r\n", 413),
            (chunked, "ffffffffffffffffffff\r\n", 413),
            ("Content-Length: 2000000000", "", 413),
            ("Content-Length: two", "{}", 400),
        ] {
            let answer = http_answer(headers, &[body.as_bytes()]);
            let expected = format!("HTTP/1.1 {status} ");
            assert!(
                answer.starts_with(&expected),
                "{headers} {body:?}: {answer}"
            );
        }
    }

    #[test]
    fn loopback_http_server_enforces_bearer_auth_and_serves_mcp_jsonrpc() {
        let dir = std::env::temp_dir().join(format!("agentpool-wmcp-http-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("doc.md");
        std::fs::write(&file, "# hi\n").unwrap();

        let (server, _action_rx) = WorkspaceMcpServer::new();
        server.update_snapshot(sample_snapshot(&file));
        // The HTTP server only holds a weak handle: the workspace (here: `server`) keeps it alive.
        let http =
            WorkspaceMcpHttpServer::start(server.clone()).expect("start loopback http server");

        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent();

        // Missing auth -> 401
        let unauth = agent
            .post(http.url())
            .header("Content-Type", "application/json")
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .expect("unauth request completes");
        assert_eq!(unauth.status().as_u16(), 401);

        // Wrong token -> 401
        let bad_auth = agent
            .post(http.url())
            .header("Content-Type", "application/json")
            .header("Authorization", "Bearer wrong-token")
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .expect("bad auth completes");
        assert_eq!(bad_auth.status().as_u16(), 401);

        // Notification -> 202 Accepted
        let notif = agent
            .post(http.url())
            .header("Content-Type", "application/json")
            .header("Authorization", &format!("Bearer {}", http.bearer_token()))
            .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .expect("notification completes");
        assert_eq!(notif.status().as_u16(), 202);

        // Authorized tools/call -> 200 OK with live profiles
        let mut resp = agent
            .post(http.url())
            .header("Content-Type", "application/json")
            .header("Authorization", &format!("Bearer {}", http.bearer_token()))
            .send(
                r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"list_agent_profiles","arguments":{}}}"#,
            )
            .expect("authorized request completes");
        assert_eq!(resp.status().as_u16(), 200);
        let body = resp.body_mut().read_to_string().unwrap();
        let json: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["id"], 42);
        assert_eq!(
            json["result"]["structuredContent"]["profiles"][0]["name"],
            "Claude Code"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
