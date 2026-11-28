//! Built-in opt-in `agentpool-workspace` MCP server (GPUI-free, `smol`-native).
//!
//! Exposes live desktop workspace metadata and safe UI actions to connected ACP v2
//! agents over either:
//! - **In-process MCP-over-ACP** (`McpAcpBridge::register_or_get_in_process`) when
//!   the agent advertises `capabilities.mcp_capabilities.acp` (zero sockets/ports), or
//! - **Ephemeral loopback Streamable HTTP** (`127.0.0.1:<port>/mcp` with a per-launch
//!   random `Authorization: Bearer <token>`) for any ACP agent supporting HTTP MCP.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher as _, Hasher as _};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_client_protocol::v2::schema::{McpError, MessageMcpRequest, MessageMcpResponse};
use async_channel::{Receiver, Sender, unbounded};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use smol::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Canonical MCP server name registered for the built-in desktop workspace server.
pub const WORKSPACE_MCP_SERVER_NAME: &str = "agentpool-workspace";

/// Protocol version advertised during MCP `initialize`.
const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Hard upper bound on a single HTTP MCP request body (2 MiB).
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Hard upper bound on HTTP request header block (32 KiB).
const MAX_HTTP_HEADER_BYTES: usize = 32 * 1024;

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

/// UI action dispatched by an MCP tool call to the foreground GPUI workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

// ============================================================================
// Built-In MCP Router (`WorkspaceMcpServer`)
// ============================================================================

/// Cheaply cloneable, thread-safe built-in `agentpool-workspace` MCP server.
#[derive(Clone)]
pub struct WorkspaceMcpServer {
    snapshot: Arc<RwLock<WorkspaceSnapshot>>,
    action_tx: Sender<WorkspaceMcpAction>,
}

impl std::fmt::Debug for WorkspaceMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceMcpServer").finish_non_exhaustive()
    }
}

impl WorkspaceMcpServer {
    /// Create a new workspace MCP server paired with its UI action receiver channel.
    pub fn new() -> (Self, Receiver<WorkspaceMcpAction>) {
        let (action_tx, action_rx) = unbounded();
        let server = Self {
            snapshot: Arc::new(RwLock::new(WorkspaceSnapshot::default())),
            action_tx,
        };
        (server, action_rx)
    }

    /// Replace the live workspace snapshot served by read-only MCP tools.
    pub fn update_snapshot(&self, snapshot: WorkspaceSnapshot) {
        if let Ok(mut guard) = self.snapshot.write() {
            *guard = snapshot;
        }
    }

    /// Read a clone of the latest workspace snapshot.
    pub fn snapshot(&self) -> WorkspaceSnapshot {
        self.snapshot
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Handle an incoming ACP `mcp/message` request in-process.
    pub fn handle_acp_mcp_request(&self, req: &MessageMcpRequest) -> MessageMcpResponse {
        match self.dispatch_method(&req.method, req.params.as_ref()) {
            Ok(result) => MessageMcpResponse::success(result),
            Err((code, message)) => MessageMcpResponse::error(McpError::new(code, message)),
        }
    }

    /// Handle one JSON-RPC 2.0 request/notification payload (used by Streamable HTTP).
    ///
    /// Returns `None` for JSON-RPC notifications (messages without an `"id"` field).
    pub fn handle_jsonrpc_value(&self, msg: &Value) -> Option<Value> {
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
        match self.dispatch_method(method, params) {
            Ok(result) => Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": result,
            })),
            Err((code, message)) => Some(jsonrpc_error(req_id, code, message)),
        }
    }

    fn dispatch_method(
        &self,
        method: &str,
        params: Option<&Map<String, Value>>,
    ) -> Result<Value, (i32, String)> {
        match method {
            "initialize" => Ok(self.handle_initialize(params)),
            "notifications/initialized" | "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": workspace_tool_definitions() })),
            "tools/call" => self.handle_tool_call(params),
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

    fn handle_tool_call(&self, params: Option<&Map<String, Value>>) -> Result<Value, (i32, String)> {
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
                    return Ok(tool_error_result("Missing required string argument `path`."));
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
                let _ = self
                    .action_tx
                    .try_send(WorkspaceMcpAction::OpenFile { path: resolved, line });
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
            unknown => Err((-32602, format!("Unknown tool: {unknown}"))),
        }
    }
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

/// JSON Schema definitions for all Phase 1 built-in `agentpool-workspace` MCP tools.
pub fn workspace_tool_definitions() -> Vec<Value> {
    vec![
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
    ]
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
        let bearer_token = generate_bearer_token();
        let url = format!("http://{addr}/mcp");

        let token_for_loop = bearer_token.clone();
        let accept_task = smol::spawn(async move {
            loop {
                let Ok((stream, _peer)) = listener.accept().await else {
                    break;
                };
                let srv = server.clone();
                let expected_token = token_for_loop.clone();
                smol::spawn(async move {
                    let _ = handle_http_connection(stream, srv, expected_token).await;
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

fn generate_bearer_token() -> String {
    let mut hasher = Sha256::new();
    // Mix OS CSPRNG bytes on Unix when available.
    #[cfg(unix)]
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read as _;
        let mut buf = [0u8; 32];
        if f.read_exact(&mut buf).is_ok() {
            hasher.update(buf);
        }
    }
    // Always mix multiple randomized SipHash seeds + timestamp + PID for cross-platform entropy.
    for i in 0u64..8 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        hasher.update(h.finish().to_le_bytes());
    }
    hasher.update(std::process::id().to_le_bytes());
    if let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) {
        hasher.update(dur.as_nanos().to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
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

async fn handle_http_connection(
    mut stream: smol::net::TcpStream,
    server: WorkspaceMcpServer,
    expected_token: String,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    // 1. Read until end of HTTP headers (\r\n\r\n).
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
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
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        write_http_response(&mut stream, 400, "Bad Request", r#"{"error":"bad request"}"#).await?;
        return Ok(());
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut content_length: usize = 0;
    let mut auth_header: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().unwrap_or(0);
            } else if key.eq_ignore_ascii_case("authorization") {
                auth_header = Some(val.to_string());
            }
        }
    }

    // 2. Verify Bearer token.
    let authorized = auth_header
        .as_deref()
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .is_some_and(|tok| constant_time_eq(tok.trim().as_bytes(), expected_token.as_bytes()));
    if !authorized {
        write_http_response(&mut stream, 401, "Unauthorized", r#"{"error":"unauthorized"}"#)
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

    if content_length > MAX_HTTP_BODY_BYTES {
        write_http_response(
            &mut stream,
            413,
            "Payload Too Large",
            r#"{"error":"payload too large"}"#,
        )
        .await?;
        return Ok(());
    }

    // 3. Read remaining body bytes up to Content-Length.
    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        let to_read = (content_length - body.len()).min(chunk.len());
        let n = stream.read(&mut chunk[..to_read]).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);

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
        let replies: Vec<Value> = items
            .iter()
            .filter_map(|item| server.handle_jsonrpc_value(item))
            .collect();
        if replies.is_empty() {
            None
        } else {
            Some(Value::Array(replies))
        }
    } else {
        server.handle_jsonrpc_value(&parsed)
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
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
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
        let dir = std::env::temp_dir().join(format!("agentpool-wmcp-acp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hello.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let (server, action_rx) = WorkspaceMcpServer::new();
        server.update_snapshot(sample_snapshot(&file));

        // initialize
        let init_resp = server.handle_acp_mcp_request(&acp_mcp_req("initialize"));
        match init_resp {
            MessageMcpResponse::Result { result, .. } => {
                assert_eq!(result["serverInfo"]["name"], WORKSPACE_MCP_SERVER_NAME);
            }
            other => panic!("unexpected init response: {other:?}"),
        }

        // tools/list
        let list_resp = server.handle_acp_mcp_request(&acp_mcp_req("tools/list"));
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
            }
            other => panic!("unexpected tools/list response: {other:?}"),
        }

        // list_sessions excludes archived by default
        let mut call_params = Map::new();
        call_params.insert("name".into(), json!("list_sessions"));
        call_params.insert("arguments".into(), json!({}));
        let sessions_resp =
            server.handle_acp_mcp_request(&acp_mcp_req("tools/call").params(call_params));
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
        let open_resp =
            server.handle_acp_mcp_request(&acp_mcp_req("tools/call").params(open_params));
        match open_resp {
            MessageMcpResponse::Result { result, .. } => {
                assert_eq!(result["isError"], false);
                assert_eq!(result["structuredContent"]["opened"], true);
            }
            other => panic!("unexpected open_file response: {other:?}"),
        }
        assert_eq!(
            action_rx.try_recv().unwrap(),
            WorkspaceMcpAction::OpenFile {
                path: file.clone(),
                line: Some(1)
            }
        );

        // open_session_in_split emits OpenSplitSession
        let mut split_params = Map::new();
        split_params.insert("name".into(), json!("open_session_in_split"));
        split_params.insert("arguments".into(), json!({ "session_id": "sess-1" }));
        let _ = server.handle_acp_mcp_request(&acp_mcp_req("tools/call").params(split_params));
        assert_eq!(
            action_rx.try_recv().unwrap(),
            WorkspaceMcpAction::OpenSplitSession {
                connection_id: Some(1),
                session_id: "sess-1".into(),
            }
        );

        // notify_user emits NotifyUser
        let mut notify_params = Map::new();
        notify_params.insert("name".into(), json!("notify_user"));
        notify_params.insert(
            "arguments".into(),
            json!({ "title": "Build Done", "message": "All checks passed." }),
        );
        let _ = server.handle_acp_mcp_request(&acp_mcp_req("tools/call").params(notify_params));
        assert_eq!(
            action_rx.try_recv().unwrap(),
            WorkspaceMcpAction::NotifyUser {
                title: "Build Done".into(),
                message: "All checks passed.".into(),
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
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
        let http = WorkspaceMcpHttpServer::start(server).expect("start loopback http server");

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
