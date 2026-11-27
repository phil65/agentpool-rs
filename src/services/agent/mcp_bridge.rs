//! Client-hosted MCP-over-ACP bridge (`mcp/message` -> local stdio MCP servers).
//!
//! This module is 100% GPUI-free and `smol`-compatible. It allows an ACP v2 client
//! to declare local stdio MCP servers as [`McpServerAcp`] entries on `session/new`
//! and tunnel incoming `mcp/message` requests from the agent to lazily spawned
//! stdio child processes.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::v2::schema::{
    McpError, McpServerAcp, McpServerAcpId, MessageMcpRequest, MessageMcpResponse,
};
use serde::Serialize;
use serde_json::Value;

/// Specification of a client-hosted stdio MCP server tunneled over ACP.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AcpMcpServerSpec {
    pub name: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// Connection-scoped bridge that maps ACP `server_id`s to local stdio MCP
/// servers (or in-process test handlers) and dispatches incoming `mcp/message`
/// requests.
///
/// Cheaply cloneable (`Arc`-backed) so the connection's `on_receive_request`
/// handler and session-setup loop can share the same registry. When the last
/// handle is dropped, all spawned stdio child processes are killed and reaped.
#[derive(Clone)]
pub struct McpAcpBridge {
    inner: Arc<McpAcpBridgeInner>,
}

impl fmt::Debug for McpAcpBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let server_count = self
            .inner
            .registry
            .lock()
            .map(|r| r.servers.len())
            .unwrap_or_default();
        f.debug_struct("McpAcpBridge")
            .field("server_count", &server_count)
            .finish()
    }
}

impl Default for McpAcpBridge {
    fn default() -> Self {
        Self::new()
    }
}

struct McpAcpBridgeInner {
    next_server_id: AtomicU64,
    registry: Mutex<BridgeRegistry>,
}

#[derive(Default)]
struct BridgeRegistry {
    servers: HashMap<String, RegisteredServer>,
    spec_to_id: HashMap<AcpMcpServerSpec, String>,
}

#[cfg(test)]
type InProcessHandler = Arc<dyn Fn(&MessageMcpRequest) -> MessageMcpResponse + Send + Sync>;

#[derive(Clone)]
enum RegisteredServer {
    Stdio(Arc<StdioMcpServer>),
    #[cfg(test)]
    InProcess(InProcessHandler),
}

struct StdioMcpServer {
    spec: AcpMcpServerSpec,
    process: Mutex<Option<StdioMcpProcess>>,
    next_rpc_id: AtomicU64,
}

struct StdioMcpProcess {
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    child: Child,
    reaped: bool,
}

#[derive(Serialize)]
struct JsonRpcRequestLine<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'a serde_json::Map<String, Value>>,
}

#[derive(Debug, PartialEq, Eq)]
enum JsonRpcLineOutcome {
    /// Blank line, server-initiated notification/request, or message for another ID.
    Ignore,
    /// Matched JSON-RPC response for the expected request ID.
    Response(MessageMcpResponse),
}

impl McpAcpBridge {
    /// Creates an empty MCP-over-ACP bridge for a single ACP connection.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(McpAcpBridgeInner {
                next_server_id: AtomicU64::new(1),
                registry: Mutex::new(BridgeRegistry::default()),
            }),
        }
    }

    /// Registers a client-hosted stdio MCP server and returns its ACP transport
    /// declaration.
    ///
    /// Reuses the existing `server_id` if an identical `(name, command, args, env)`
    /// spec is already registered on this connection; distinct specs always
    /// receive a fresh monotonic `acp-mcp-{n}` identifier.
    pub fn register_stdio_server(&self, spec: AcpMcpServerSpec) -> McpServerAcp {
        let mut registry = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        if let Some(existing_id) = registry.spec_to_id.get(&spec) {
            return McpServerAcp::new(spec.name, McpServerAcpId::new(existing_id.clone()));
        }

        let server_id = self.inner.allocate_server_id();
        let name = spec.name.clone();
        let stdio = Arc::new(StdioMcpServer::new(spec.clone()));
        registry.spec_to_id.insert(spec, server_id.clone());
        registry
            .servers
            .insert(server_id.clone(), RegisteredServer::Stdio(stdio));

        McpServerAcp::new(name, McpServerAcpId::new(server_id))
    }

    /// Registers an in-process MCP handler for deterministic tests without
    /// spawning external binaries.
    #[cfg(test)]
    pub fn register_in_process<F>(&self, name: impl Into<String>, handler: F) -> McpServerAcp
    where
        F: Fn(&MessageMcpRequest) -> MessageMcpResponse + Send + Sync + 'static,
    {
        let server_id = self.inner.allocate_server_id();
        let mut registry = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        registry.servers.insert(
            server_id.clone(),
            RegisteredServer::InProcess(Arc::new(handler)),
        );
        McpServerAcp::new(name, McpServerAcpId::new(server_id))
    }

    /// Kills and reaps all spawned stdio child processes managed by this bridge.
    pub fn shutdown_all(&self) {
        self.inner.shutdown_all();
    }

    /// Dispatches an incoming ACP `mcp/message` request to its registered server.
    ///
    /// Returns outer ACP `invalid_params` (`-32602`) for unknown `server_id`s,
    /// outer ACP `internal_error` (`-32603`) for child spawn/transport failures,
    /// and `Ok(MessageMcpResponse)` for both inner MCP results and inner MCP
    /// JSON-RPC errors.
    pub async fn handle_request(
        &self,
        req: MessageMcpRequest,
    ) -> Result<MessageMcpResponse, agent_client_protocol::Error> {
        let server = {
            let registry = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            registry.servers.get(req.server_id.0.as_ref()).cloned()
        };

        let Some(server) = server else {
            tracing::warn!(
                server_id = %req.server_id,
                method = %req.method,
                "mcp/message received for unknown ACP MCP server"
            );
            return Err(agent_client_protocol::Error::invalid_params());
        };

        match server {
            RegisteredServer::Stdio(stdio) => {
                smol::unblock(move || stdio.send_request(&req)).await
            }
            #[cfg(test)]
            RegisteredServer::InProcess(handler) => Ok(handler(&req)),
        }
    }
}

impl McpAcpBridgeInner {
    fn allocate_server_id(&self) -> String {
        let n = self.next_server_id.fetch_add(1, Ordering::Relaxed);
        format!("acp-mcp-{n}")
    }

    fn shutdown_all(&self) {
        let stdio_servers: Vec<Arc<StdioMcpServer>> = {
            let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            registry
                .servers
                .values()
                .filter_map(|entry| match entry {
                    RegisteredServer::Stdio(stdio) => Some(Arc::clone(stdio)),
                    #[cfg(test)]
                    RegisteredServer::InProcess(_) => None,
                })
                .collect()
        };

        for server in stdio_servers {
            let mut proc_guard = server.process.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut proc) = proc_guard.take() {
                proc.shutdown();
            }
        }
    }
}

impl Drop for McpAcpBridgeInner {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

impl StdioMcpServer {
    fn new(spec: AcpMcpServerSpec) -> Self {
        Self {
            spec,
            process: Mutex::new(None),
            next_rpc_id: AtomicU64::new(1),
        }
    }

    fn send_request(
        &self,
        req: &MessageMcpRequest,
    ) -> Result<MessageMcpResponse, agent_client_protocol::Error> {
        let mut guard = self.process.lock().unwrap_or_else(|e| e.into_inner());

        // Check whether an existing child exited; if so, clear it to respawn.
        if let Some(proc) = guard.as_mut() {
            match proc.child.try_wait() {
                Ok(None) => {}
                Ok(Some(status)) => {
                    tracing::warn!(
                        server = %self.spec.name,
                        %status,
                        "stdio MCP server exited; respawning on next request"
                    );
                    proc.reaped = true;
                    *guard = None;
                }
                Err(err) => {
                    tracing::warn!(
                        server = %self.spec.name,
                        error = %err,
                        "failed to poll stdio MCP server status; respawning"
                    );
                    *guard = None;
                }
            }
        }

        if guard.is_none() {
            let spawned = StdioMcpProcess::spawn(&self.spec).map_err(|err| {
                tracing::error!(
                    server = %self.spec.name,
                    command = %self.spec.command.display(),
                    error = %err,
                    "failed to spawn stdio MCP server"
                );
                agent_client_protocol::Error::internal_error()
            })?;
            *guard = Some(spawned);
        }

        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let exchange_result = {
            let proc = guard.as_mut().expect("stdio MCP process spawned above");
            proc.exchange(rpc_id, &req.method, req.params.as_ref())
        };

        match exchange_result {
            Ok(response) => Ok(response),
            Err(err) => {
                tracing::error!(
                    server = %self.spec.name,
                    method = %req.method,
                    error = %err,
                    "stdio MCP exchange failed; dropping child process"
                );
                *guard = None;
                Err(agent_client_protocol::Error::internal_error())
            }
        }
    }
}

impl StdioMcpProcess {
    fn spawn(spec: &AcpMcpServerSpec) -> io::Result<Self> {
        let mut child = Command::new(&spec.command)
            .args(&spec.args)
            .envs(&spec.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;

        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("stdio MCP child missing piped stdin"));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("stdio MCP child missing piped stdout"));
        };

        Ok(Self {
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            child,
            reaped: false,
        })
    }

    fn exchange(
        &mut self,
        rpc_id: u64,
        method: &str,
        params: Option<&serde_json::Map<String, Value>>,
    ) -> Result<MessageMcpResponse, String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "stdio MCP stdin already closed".to_owned())?;
        exchange_jsonrpc(stdin, &mut self.stdout, rpc_id, method, params)
    }

    fn shutdown(&mut self) {
        if self.reaped {
            return;
        }
        // Close stdin first so well-behaved MCP servers observe EOF.
        self.stdin.take();
        match self.child.try_wait() {
            Ok(Some(_)) => {
                self.reaped = true;
                return;
            }
            Ok(None) | Err(_) => {}
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.reaped = true;
    }
}

impl Drop for StdioMcpProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn build_jsonrpc_request_line(
    id: u64,
    method: &str,
    params: Option<&serde_json::Map<String, Value>>,
) -> Result<String, serde_json::Error> {
    let payload = JsonRpcRequestLine {
        jsonrpc: "2.0",
        id,
        method,
        params,
    };
    let mut line = serde_json::to_string(&payload)?;
    line.push('\n');
    Ok(line)
}

fn parse_jsonrpc_response_line(
    line: &str,
    expected_id: u64,
) -> Result<JsonRpcLineOutcome, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(JsonRpcLineOutcome::Ignore);
    }

    let value: Value = serde_json::from_str(trimmed)
        .map_err(|err| format!("invalid JSON from stdio MCP server: {err}"))?;
    let Some(obj) = value.as_object() else {
        return Err("stdio MCP server returned non-object JSON".to_owned());
    };

    let Some(id_val) = obj.get("id") else {
        // Server-initiated JSON-RPC notification without an ID.
        return Ok(JsonRpcLineOutcome::Ignore);
    };
    if id_val.as_u64() != Some(expected_id) {
        return Ok(JsonRpcLineOutcome::Ignore);
    }

    // Ignore server-initiated JSON-RPC requests whose ID happens to match ours.
    if obj.contains_key("method") && !obj.contains_key("result") && !obj.contains_key("error") {
        return Ok(JsonRpcLineOutcome::Ignore);
    }

    if let Some(err_val) = obj.get("error").filter(|v| !v.is_null()) {
        let err_obj = err_val
            .as_object()
            .ok_or_else(|| "stdio MCP error field is not a JSON object".to_owned())?;
        let code_i64 = err_obj
            .get("code")
            .and_then(Value::as_i64)
            .ok_or_else(|| "stdio MCP error missing integer code".to_owned())?;
        let code = i32::try_from(code_i64)
            .map_err(|_| format!("stdio MCP error code out of i32 range: {code_i64}"))?;
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .ok_or_else(|| "stdio MCP error missing string message".to_owned())?;

        let mut mcp_err = McpError::new(code, message);
        if let Some(data) = err_obj.get("data") {
            mcp_err = mcp_err.data(data.clone());
        }
        for (k, v) in err_obj {
            if k != "code" && k != "message" && k != "data" {
                mcp_err.extra.insert(k.clone(), v.clone());
            }
        }
        return Ok(JsonRpcLineOutcome::Response(MessageMcpResponse::error(
            mcp_err,
        )));
    }

    let result = obj.get("result").cloned().unwrap_or(Value::Null);
    Ok(JsonRpcLineOutcome::Response(MessageMcpResponse::success(
        result,
    )))
}

fn exchange_jsonrpc<W: Write, R: BufRead>(
    writer: &mut W,
    reader: &mut R,
    rpc_id: u64,
    method: &str,
    params: Option<&serde_json::Map<String, Value>>,
) -> Result<MessageMcpResponse, String> {
    let request_line = build_jsonrpc_request_line(rpc_id, method, params)
        .map_err(|err| format!("failed to serialize stdio MCP request: {err}"))?;
    writer
        .write_all(request_line.as_bytes())
        .map_err(|err| format!("failed to write to stdio MCP stdin: {err}"))?;
    writer
        .flush()
        .map_err(|err| format!("failed to flush stdio MCP stdin: {err}"))?;

    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = reader
            .read_line(&mut line)
            .map_err(|err| format!("failed to read from stdio MCP stdout: {err}"))?;
        if bytes_read == 0 {
            return Err("stdio MCP server closed stdout before responding".to_owned());
        }
        match parse_jsonrpc_response_line(&line, rpc_id)? {
            JsonRpcLineOutcome::Ignore => continue,
            JsonRpcLineOutcome::Response(response) => return Ok(response),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::path::PathBuf;

    use agent_client_protocol::ErrorCode;
    use agent_client_protocol::schema::MaybeUndefined;
    use agent_client_protocol::v2::schema::{McpError, MessageMcpRequest, MessageMcpResponse};
    use serde_json::{Map, Value, json};

    use super::{
        AcpMcpServerSpec, JsonRpcLineOutcome, McpAcpBridge, build_jsonrpc_request_line,
        exchange_jsonrpc, parse_jsonrpc_response_line,
    };

    fn sample_spec(name: &str, cmd: &str, args: &[&str], env: &[(&str, &str)]) -> AcpMcpServerSpec {
        AcpMcpServerSpec {
            name: name.to_owned(),
            command: PathBuf::from(cmd),
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    #[test]
    fn register_stdio_server_deduplicates_identical_specs_and_allocates_unique_ids() {
        let bridge = McpAcpBridge::new();
        let cloned = bridge.clone();

        let spec_a = sample_spec("fs", "/usr/bin/mcp-fs", &["--rw"], &[("MODE", "dev")]);
        let first = bridge.register_stdio_server(spec_a.clone());
        assert_eq!(first.name, "fs");
        assert_eq!(first.server_id.0.as_ref(), "acp-mcp-1");

        // Identical spec reuses the exact same server_id across clones.
        let duplicate = cloned.register_stdio_server(spec_a);
        assert_eq!(duplicate.server_id, first.server_id);

        // Distinct args, env, command, or name must never reuse a server_id.
        let diff_args =
            bridge.register_stdio_server(sample_spec("fs", "/usr/bin/mcp-fs", &["--ro"], &[("MODE", "dev")]));
        let diff_env =
            bridge.register_stdio_server(sample_spec("fs", "/usr/bin/mcp-fs", &["--rw"], &[("MODE", "prod")]));
        let diff_cmd =
            bridge.register_stdio_server(sample_spec("fs", "/usr/local/bin/mcp-fs", &["--rw"], &[("MODE", "dev")]));
        let diff_name =
            bridge.register_stdio_server(sample_spec("fs-alt", "/usr/bin/mcp-fs", &["--rw"], &[("MODE", "dev")]));

        assert_eq!(diff_args.server_id.0.as_ref(), "acp-mcp-2");
        assert_eq!(diff_env.server_id.0.as_ref(), "acp-mcp-3");
        assert_eq!(diff_cmd.server_id.0.as_ref(), "acp-mcp-4");
        assert_eq!(diff_name.server_id.0.as_ref(), "acp-mcp-5");
    }

    #[test]
    fn unknown_server_id_returns_outer_invalid_params_error() {
        let bridge = McpAcpBridge::new();
        let req = MessageMcpRequest::new("acp-mcp-999", "req-1", "tools/list");

        let err = smol::block_on(bridge.handle_request(req))
            .expect_err("unknown server_id must fail with outer ACP error");
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn in_process_handler_routes_results_null_and_errors() {
        let bridge = McpAcpBridge::new();
        let server = bridge.register_in_process("demo", |req| match req.method.as_str() {
            "tools/list" => {
                MessageMcpResponse::success(json!({ "tools": [{ "name": "echo" }] }))
            }
            "tools/call" => {
                let arg = req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("text"))
                    .cloned()
                    .unwrap_or(Value::Null);
                MessageMcpResponse::success(json!({ "echoed": arg }))
            }
            "ping" => MessageMcpResponse::success(Value::Null),
            "fail/plain" => MessageMcpResponse::error(McpError::new(-32601, "Method not found")),
            "fail/data" => MessageMcpResponse::error(
                McpError::new(-32001, "Tool failed").data(json!({ "retryable": false })),
            ),
            other => MessageMcpResponse::error(McpError::new(-32601, format!("unknown: {other}"))),
        });

        let list_resp = smol::block_on(bridge.handle_request(MessageMcpRequest::new(
            server.server_id.clone(),
            "req-1",
            "tools/list",
        )))
        .expect("tools/list should succeed");
        match list_resp {
            MessageMcpResponse::Result { result, .. } => {
                assert_eq!(result, json!({ "tools": [{ "name": "echo" }] }));
            }
            _ => panic!("expected MessageMcpResponse::Result"),
        }

        let mut call_params = Map::new();
        call_params.insert("text".to_owned(), json!("hello"));
        let call_resp = smol::block_on(
            bridge.handle_request(
                MessageMcpRequest::new(server.server_id.clone(), "req-2", "tools/call")
                    .params(call_params),
            ),
        )
        .expect("tools/call should succeed");
        match call_resp {
            MessageMcpResponse::Result { result, .. } => {
                assert_eq!(result, json!({ "echoed": "hello" }));
            }
            _ => panic!("expected MessageMcpResponse::Result"),
        }

        let null_resp = smol::block_on(bridge.handle_request(MessageMcpRequest::new(
            server.server_id.clone(),
            "req-3",
            "ping",
        )))
        .expect("ping should succeed with null result");
        match null_resp {
            MessageMcpResponse::Result { result, .. } => assert_eq!(result, Value::Null),
            _ => panic!("expected MessageMcpResponse::Result with null"),
        }

        let plain_err_resp = smol::block_on(bridge.handle_request(MessageMcpRequest::new(
            server.server_id.clone(),
            "req-4",
            "fail/plain",
        )))
        .expect("inner MCP error must wrap in Ok(MessageMcpResponse::Error)");
        match plain_err_resp {
            MessageMcpResponse::Error { error, .. } => {
                assert_eq!(error.code, -32601);
                assert_eq!(error.message, "Method not found");
                assert_eq!(error.data, MaybeUndefined::Undefined);
            }
            _ => panic!("expected MessageMcpResponse::Error"),
        }

        let data_err_resp = smol::block_on(bridge.handle_request(MessageMcpRequest::new(
            server.server_id,
            "req-5",
            "fail/data",
        )))
        .expect("inner MCP error with data must wrap in Ok(MessageMcpResponse::Error)");
        match data_err_resp {
            MessageMcpResponse::Error { error, .. } => {
                assert_eq!(error.code, -32001);
                assert_eq!(error.message, "Tool failed");
                assert_eq!(
                    error.data,
                    MaybeUndefined::Value(json!({ "retryable": false }))
                );
            }
            _ => panic!("expected MessageMcpResponse::Error"),
        }
    }

    #[test]
    fn build_jsonrpc_request_line_formats_with_and_without_params() {
        let without_params =
            build_jsonrpc_request_line(1, "tools/list", None).expect("serialize without params");
        assert!(without_params.ends_with('\n'));
        let parsed_no_params: Value =
            serde_json::from_str(without_params.trim_end()).expect("valid JSON");
        assert_eq!(
            parsed_no_params,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })
        );
        assert!(parsed_no_params.get("params").is_none());

        let mut params = Map::new();
        params.insert("name".to_owned(), json!("search"));
        let with_params = build_jsonrpc_request_line(2, "tools/call", Some(&params))
            .expect("serialize with params");
        assert!(with_params.ends_with('\n'));
        let parsed_with_params: Value =
            serde_json::from_str(with_params.trim_end()).expect("valid JSON");
        assert_eq!(
            parsed_with_params,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "search" }
            })
        );
    }

    #[test]
    fn parse_jsonrpc_response_line_handles_notifications_results_errors_and_invalid_json() {
        // Blank lines, notifications, mismatched IDs, and server-initiated requests are ignored.
        assert_eq!(
            parse_jsonrpc_response_line("   \n", 5).expect("blank line"),
            JsonRpcLineOutcome::Ignore
        );
        assert_eq!(
            parse_jsonrpc_response_line(
                r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progress":1}}"#,
                5
            )
            .expect("notification"),
            JsonRpcLineOutcome::Ignore
        );
        assert_eq!(
            parse_jsonrpc_response_line(r#"{"jsonrpc":"2.0","id":4,"result":{}}"#, 5)
                .expect("other id"),
            JsonRpcLineOutcome::Ignore
        );
        assert_eq!(
            parse_jsonrpc_response_line(
                r#"{"jsonrpc":"2.0","id":5,"method":"roots/list","params":{}}"#,
                5
            )
            .expect("server request with same id"),
            JsonRpcLineOutcome::Ignore
        );

        // Matched result (object and explicit null).
        let ok_obj = parse_jsonrpc_response_line(
            r#"{"jsonrpc":"2.0","id":5,"result":{"tools":[]}}"#,
            5,
        )
        .expect("result object");
        assert_eq!(
            ok_obj,
            JsonRpcLineOutcome::Response(MessageMcpResponse::success(json!({ "tools": [] })))
        );

        let ok_null =
            parse_jsonrpc_response_line(r#"{"jsonrpc":"2.0","id":5,"result":null}"#, 5)
                .expect("result null");
        assert_eq!(
            ok_null,
            JsonRpcLineOutcome::Response(MessageMcpResponse::success(Value::Null))
        );

        // Matched error without data, with explicit null data, and with object data.
        let err_no_data = parse_jsonrpc_response_line(
            r#"{"jsonrpc":"2.0","id":5,"error":{"code":-32601,"message":"Not found"}}"#,
            5,
        )
        .expect("error without data");
        assert_eq!(
            err_no_data,
            JsonRpcLineOutcome::Response(MessageMcpResponse::error(McpError::new(
                -32601,
                "Not found"
            )))
        );

        let err_null_data = parse_jsonrpc_response_line(
            r#"{"jsonrpc":"2.0","id":5,"error":{"code":-32602,"message":"Bad args","data":null}}"#,
            5,
        )
        .expect("error with null data");
        assert_eq!(
            err_null_data,
            JsonRpcLineOutcome::Response(MessageMcpResponse::error(
                McpError::new(-32602, "Bad args").data(Value::Null)
            ))
        );

        let err_with_data = parse_jsonrpc_response_line(
            r#"{"jsonrpc":"2.0","id":5,"error":{"code":-32000,"message":"Failed","data":{"field":"path"}}}"#,
            5,
        )
        .expect("error with object data");
        assert_eq!(
            err_with_data,
            JsonRpcLineOutcome::Response(MessageMcpResponse::error(
                McpError::new(-32000, "Failed").data(json!({ "field": "path" }))
            ))
        );

        // Invalid JSON and malformed error payloads return Err.
        assert!(parse_jsonrpc_response_line("not-json", 5).is_err());
        assert!(parse_jsonrpc_response_line("[1, 2, 3]", 5).is_err());
        assert!(
            parse_jsonrpc_response_line(
                r#"{"jsonrpc":"2.0","id":5,"error":{"message":"missing code"}}"#,
                5
            )
            .is_err()
        );
    }

    #[test]
    fn exchange_jsonrpc_skips_noise_and_detects_eof() {
        let mut written = Vec::new();
        let fake_stdout = concat!(
            "\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"level\":\"info\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":\"stale\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n",
        );
        let mut reader = Cursor::new(fake_stdout.as_bytes());

        let resp = exchange_jsonrpc(&mut written, &mut reader, 1, "initialize", None)
            .expect("exchange should return matching response");
        assert_eq!(resp, MessageMcpResponse::success(json!({ "ok": true })));

        let sent = String::from_utf8(written).expect("utf8 request");
        assert_eq!(
            serde_json::from_str::<Value>(sent.trim_end()).expect("valid json"),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" })
        );

        // EOF before a matching response is reported as a transport failure.
        let mut written_eof = Vec::new();
        let mut empty_reader = Cursor::new(&b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/ping\"}\n"[..]);
        assert!(exchange_jsonrpc(&mut written_eof, &mut empty_reader, 2, "ping", None).is_err());
    }
}
