//! Client-hosted MCP-over-ACP bridge (`mcp/message` -> local stdio MCP servers).
//!
//! This module is 100% GPUI-free and `smol`-compatible. It allows an ACP v2 client
//! to declare local stdio MCP servers as [`McpServerAcp`] entries on `session/new`
//! and tunnel incoming `mcp/message` requests from the agent to lazily spawned
//! stdio child processes.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::v2::schema::{
    McpError, McpServerAcp, McpServerAcpId, MessageMcpRequest, MessageMcpResponse,
};
use serde::Serialize;
use serde_json::Value;
use smol::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use smol::process::{Child, ChildStdin, ChildStdout, Command};

use crate::services::local_tools_mcp::{
    LOCAL_TOOLS_MCP_SERVER_NAME, LocalToolsMcpServer, McpNotifier,
};
use crate::services::workspace_mcp::{WORKSPACE_MCP_SERVER_NAME, WorkspaceMcpServer};

/// Hard maximum byte length for a single newline-delimited JSON-RPC frame read
/// from a stdio MCP child process (16 MiB).
const MAX_JSONRPC_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Bounded capacity for outbound stdin write queues per stdio MCP child.
const STDIN_QUEUE_CAPACITY: usize = 256;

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
/// handle is dropped, all spawned stdio child processes are killed without
/// blocking on in-flight reads.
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
    workspace_server: Option<WorkspaceMcpServer>,
    workspace_server_id: Option<String>,
    /// The connection's `agentpool-local` server and its id, once the worker set it up.
    local_tools: Option<(LocalToolsMcpServer, String)>,
    /// Whether the "agent cannot be offered Local tools" notice was taken already.
    local_tools_notice_taken: bool,
}

/// An in-process server: handles one request; the notifier (when the caller has one)
/// sends MCP notifications about that request back to the agent.
type AsyncInProcessHandler = Arc<
    dyn Fn(
            MessageMcpRequest,
            Option<McpNotifier>,
        ) -> Pin<Box<dyn Future<Output = MessageMcpResponse> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
enum RegisteredServer {
    Stdio(Arc<StdioMcpServer>),
    InProcess(AsyncInProcessHandler),
}

type PendingResponse = Result<MessageMcpResponse, String>;
type PendingMap = Arc<Mutex<HashMap<u64, async_channel::Sender<PendingResponse>>>>;

#[derive(Clone)]
struct CachedInitialize {
    params: Option<serde_json::Map<String, Value>>,
}

struct StdioMcpServer {
    spec: AcpMcpServerSpec,
    max_line_bytes: usize,
    /// Active child process handle. Locked only briefly to clone/swap the `Arc`;
    /// never held across async `.await` points or I/O so `shutdown_all()` and
    /// `Drop` never block on in-flight requests.
    process: Mutex<Option<Arc<StdioMcpProcess>>>,
    /// Serializes cold-start / crash-recovery spawning and `initialize` replay.
    /// Never acquired by `shutdown_all()` or `Drop`.
    spawn_lock: smol::lock::Mutex<()>,
    cached_initialize: Mutex<Option<CachedInitialize>>,
    next_rpc_id: AtomicU64,
}

struct StdioMcpProcess {
    stdin_tx: async_channel::Sender<String>,
    pending: PendingMap,
    /// Killable child process handle kept strictly separate from reader/writer
    /// I/O handles so `shutdown_all()` and `Drop` can terminate immediately.
    child: Arc<Mutex<Option<Child>>>,
    alive: Arc<AtomicBool>,
    ready: AtomicBool,
    writer_task: Mutex<Option<smol::Task<()>>>,
    reader_task: Mutex<Option<smol::Task<()>>>,
}

/// RAII cancellation guard for an in-flight JSON-RPC request.
///
/// If the caller's future is dropped before a response arrives (for example,
/// when raced against ACP `$/cancel_request`), this guard removes the pending
/// `rpc_id` entry immediately and best-effort enqueues an MCP
/// `notifications/cancelled` notification on stdin without blocking.
struct PendingRequestGuard {
    rpc_id: u64,
    pending: PendingMap,
    stdin_tx: async_channel::Sender<String>,
    completed: bool,
}

impl PendingRequestGuard {
    fn disarm(&mut self) {
        self.completed = true;
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let removed = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.rpc_id)
            .is_some();
        if removed && let Ok(line) = build_jsonrpc_cancelled_notification_line(self.rpc_id) {
            let _ = self.stdin_tx.try_send(line);
        }
    }
}

#[derive(Serialize)]
struct JsonRpcRequestLine<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'a serde_json::Map<String, Value>>,
}

#[derive(Serialize)]
struct JsonRpcNotificationLine<'a> {
    jsonrpc: &'static str,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'a serde_json::Map<String, Value>>,
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedJsonRpcLine {
    /// Blank line, server-initiated notification, server-initiated request,
    /// or message with a non-numeric ID.
    Ignore,
    /// Demultiplexed JSON-RPC response keyed by numeric request ID.
    Response {
        id: u64,
        response: Box<MessageMcpResponse>,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Line(String),
    Eof,
    TooLong { limit: usize },
}

impl McpAcpBridge {
    /// Creates an empty MCP-over-ACP bridge for a single ACP connection.
    #[must_use]
    pub fn new() -> Self {
        Self::with_workspace_mcp(None)
    }

    /// Creates an MCP-over-ACP bridge optionally wired to the built-in in-process
    /// `agentpool-workspace` MCP server.
    #[must_use]
    pub fn with_workspace_mcp(workspace_server: Option<WorkspaceMcpServer>) -> Self {
        Self {
            inner: Arc::new(McpAcpBridgeInner {
                next_server_id: AtomicU64::new(1),
                registry: Mutex::new(BridgeRegistry {
                    workspace_server,
                    ..BridgeRegistry::default()
                }),
            }),
        }
    }

    /// Lazily registers and returns the built-in in-process `agentpool-workspace`
    /// ACP MCP server declaration if one was attached to this bridge.
    pub fn register_workspace_mcp(&self) -> Option<McpServerAcp> {
        let mut registry = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing_id) = registry.workspace_server_id.clone() {
            return Some(McpServerAcp::new(
                WORKSPACE_MCP_SERVER_NAME,
                McpServerAcpId::new(existing_id),
            ));
        }
        let srv = registry.workspace_server.clone()?;
        let server_id = self.inner.allocate_server_id();
        registry.workspace_server_id = Some(server_id.clone());
        registry.servers.insert(
            server_id.clone(),
            RegisteredServer::InProcess(Arc::new(move |req, _notifier| {
                let srv = srv.clone();
                Box::pin(async move { srv.handle_acp_mcp_request(&req).await })
            })),
        );
        Some(McpServerAcp::new(
            WORKSPACE_MCP_SERVER_NAME,
            McpServerAcpId::new(server_id),
        ))
    }

    /// Registers the connection's built-in `agentpool-local` server (once; later calls keep
    /// the first server).
    pub fn set_local_tools(&self, server: LocalToolsMcpServer) {
        let mut registry = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if registry.local_tools.is_some() {
            return;
        }
        let server_id = self.inner.allocate_server_id();
        let srv = server.clone();
        registry.servers.insert(
            server_id.clone(),
            RegisteredServer::InProcess(Arc::new(move |req, notifier| {
                let srv = srv.clone();
                Box::pin(async move { srv.handle_acp_mcp_request(&req, notifier).await })
            })),
        );
        registry.local_tools = Some((server, server_id));
    }

    /// `true` exactly once when the connection has an `agentpool-local` server: lets the
    /// worker tell the user once that an agent without MCP-over-ACP cannot reach it.
    pub fn take_local_tools_notice(&self) -> bool {
        let mut registry = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if registry.local_tools.is_none() || registry.local_tools_notice_taken {
            return false;
        }
        registry.local_tools_notice_taken = true;
        true
    }

    /// Opens `dirs` to the `agentpool-local` server and returns its ACP declaration, or
    /// `None` when the connection has none.
    pub fn attach_local_tools<'a>(
        &self,
        dirs: impl IntoIterator<Item = &'a std::path::Path>,
    ) -> Option<McpServerAcp> {
        let registry = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (server, id) = registry.local_tools.as_ref()?;
        server.add_roots(dirs);
        Some(McpServerAcp::new(
            LOCAL_TOOLS_MCP_SERVER_NAME,
            McpServerAcpId::new(id.clone()),
        ))
    }

    /// Registers a client-hosted stdio MCP server and returns its ACP transport
    /// declaration.
    ///
    /// Reuses the existing `server_id` if an identical `(name, command, args, env)`
    /// spec is already registered on this connection; distinct specs always
    /// receive a fresh monotonic `acp-mcp-{n}` identifier.
    pub fn register_stdio_server(&self, spec: AcpMcpServerSpec) -> McpServerAcp {
        self.register_stdio_server_with_limit(spec, MAX_JSONRPC_LINE_BYTES)
    }

    fn register_stdio_server_with_limit(
        &self,
        spec: AcpMcpServerSpec,
        max_line_bytes: usize,
    ) -> McpServerAcp {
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
        let stdio = Arc::new(StdioMcpServer::new(spec.clone(), max_line_bytes));
        registry.spec_to_id.insert(spec, server_id.clone());
        registry
            .servers
            .insert(server_id.clone(), RegisteredServer::Stdio(stdio));

        McpServerAcp::new(name, McpServerAcpId::new(server_id))
    }

    /// Registers an in-process MCP handler without spawning external binaries.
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
        let handler = Arc::new(handler);
        registry.servers.insert(
            server_id.clone(),
            RegisteredServer::InProcess(Arc::new(move |req, _notifier| {
                let resp = handler(&req);
                Box::pin(std::future::ready(resp))
            })),
        );
        McpServerAcp::new(name, McpServerAcpId::new(server_id))
    }

    /// Kills all spawned stdio child processes managed by this bridge without
    /// blocking on in-flight reads or pending requests.
    pub fn shutdown_all(&self) {
        self.inner.shutdown_all();
    }

    /// Dispatches an incoming ACP `mcp/message` request to its registered server.
    ///
    /// Returns outer ACP `invalid_params` (`-32602`) for unknown `server_id`s,
    /// outer ACP `internal_error` (`-32603`) for child spawn/transport failures,
    /// and `Ok(MessageMcpResponse)` for both inner MCP results and inner MCP
    /// JSON-RPC errors.
    #[cfg(test)]
    pub async fn handle_request(
        &self,
        req: MessageMcpRequest,
    ) -> Result<MessageMcpResponse, agent_client_protocol::Error> {
        self.handle_request_with_notifier(req, None).await
    }

    /// [`Self::handle_request`], with a notifier that in-process servers may use to send
    /// MCP notifications (e.g. `notifications/progress`) about the request to the agent.
    pub async fn handle_request_with_notifier(
        &self,
        req: MessageMcpRequest,
        notifier: Option<McpNotifier>,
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
            RegisteredServer::Stdio(stdio) => stdio.send_request(&req).await,
            RegisteredServer::InProcess(handler) => Ok(handler(req, notifier).await),
        }
    }

    #[cfg(test)]
    fn pending_count(&self, server_id: &str) -> usize {
        let server = {
            let registry = self
                .inner
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            registry.servers.get(server_id).cloned()
        };
        let Some(RegisteredServer::Stdio(stdio)) = server else {
            return 0;
        };
        let proc = stdio
            .process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        proc.map_or(0, |p| p.pending_len())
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
                    RegisteredServer::InProcess(_) => None,
                })
                .collect()
        };

        for server in stdio_servers {
            server.shutdown();
        }
    }
}

impl Drop for McpAcpBridgeInner {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

impl StdioMcpServer {
    fn new(spec: AcpMcpServerSpec, max_line_bytes: usize) -> Self {
        Self {
            spec,
            max_line_bytes,
            process: Mutex::new(None),
            spawn_lock: smol::lock::Mutex::new(()),
            cached_initialize: Mutex::new(None),
            next_rpc_id: AtomicU64::new(1),
        }
    }

    fn shutdown(&self) {
        let proc = self
            .process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(proc) = proc {
            proc.terminate("MCP bridge shut down");
        }
    }

    fn invalidate_process(&self, proc: &Arc<StdioMcpProcess>, reason: &str) {
        {
            let mut guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, proc)) {
                *guard = None;
            }
        }
        proc.terminate(reason);
    }

    async fn ensure_process(
        &self,
        is_initialize: bool,
    ) -> Result<Arc<StdioMcpProcess>, agent_client_protocol::Error> {
        // Fast path: reuse an already-running, initialized process with no
        // async lock contention so parallel requests multiplex freely.
        if let Some(proc) = self
            .process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            && proc.is_ready()
        {
            return Ok(proc);
        }

        // Slow path: serialize cold-start / crash-recovery spawning and
        // optional `initialize` handshake replay.
        let _spawn_guard = self.spawn_lock.lock().await;

        let stale = {
            let mut guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(proc) = guard.as_ref()
                && proc.is_ready()
            {
                return Ok(Arc::clone(proc));
            }
            guard.take()
        };
        if let Some(stale) = stale {
            stale.terminate("replacing dead or uninitialized stdio MCP server");
        }

        let cached_init = if is_initialize {
            None
        } else {
            self.cached_initialize
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        };

        let proc = Arc::new(
            StdioMcpProcess::spawn(&self.spec, self.max_line_bytes, cached_init.is_none())
                .map_err(|err| {
                    tracing::error!(
                        server = %self.spec.name,
                        command = %self.spec.command.display(),
                        error = %err,
                        "failed to spawn stdio MCP server"
                    );
                    agent_client_protocol::Error::internal_error()
                })?,
        );

        // Publish the child handle immediately (with `ready = false` when a
        // handshake replay is pending) so `shutdown_all()` / `Drop` can kill
        // the child immediately even if it hangs during replay.
        *self.process.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&proc));

        if let Some(cached) = cached_init {
            let replay_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);
            match proc
                .send_request(replay_id, "initialize", cached.params.as_ref())
                .await
            {
                Ok(MessageMcpResponse::Result { .. }) => {
                    if let Err(err) = proc
                        .send_notification("notifications/initialized", None)
                        .await
                    {
                        tracing::error!(
                            server = %self.spec.name,
                            error = %err,
                            "failed to send notifications/initialized during crash recovery"
                        );
                        self.invalidate_process(&proc, &err);
                        return Err(agent_client_protocol::Error::internal_error());
                    }
                    if !proc.is_alive() {
                        self.invalidate_process(
                            &proc,
                            "stdio MCP server terminated during initialize replay",
                        );
                        return Err(agent_client_protocol::Error::internal_error());
                    }
                    proc.mark_ready();
                }
                Ok(MessageMcpResponse::Error { error, .. }) => {
                    let reason = format!(
                        "stdio MCP server rejected replayed initialize: {} ({})",
                        error.message, error.code
                    );
                    tracing::error!(server = %self.spec.name, error = %reason);
                    self.invalidate_process(&proc, &reason);
                    return Err(agent_client_protocol::Error::internal_error());
                }
                Ok(_) => {
                    let reason = "stdio MCP server returned unknown response variant for replayed initialize";
                    tracing::error!(server = %self.spec.name, error = reason);
                    self.invalidate_process(&proc, reason);
                    return Err(agent_client_protocol::Error::internal_error());
                }
                Err(err) => {
                    tracing::error!(
                        server = %self.spec.name,
                        error = %err,
                        "stdio MCP initialize replay failed during crash recovery"
                    );
                    self.invalidate_process(&proc, &err);
                    return Err(agent_client_protocol::Error::internal_error());
                }
            }
        }

        Ok(proc)
    }

    async fn send_request(
        &self,
        req: &MessageMcpRequest,
    ) -> Result<MessageMcpResponse, agent_client_protocol::Error> {
        let is_initialize = req.method == "initialize";
        let proc = self.ensure_process(is_initialize).await?;
        let rpc_id = self.next_rpc_id.fetch_add(1, Ordering::Relaxed);

        match proc
            .send_request(rpc_id, &req.method, req.params.as_ref())
            .await
        {
            Ok(response) => {
                if is_initialize && matches!(response, MessageMcpResponse::Result { .. }) {
                    *self
                        .cached_initialize
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(CachedInitialize {
                        params: req.params.clone(),
                    });
                    // Best-effort follow-up per MCP handshake so strict stdio
                    // servers transition to initialized state immediately.
                    let _ = proc
                        .send_notification("notifications/initialized", None)
                        .await;
                }
                Ok(response)
            }
            Err(err) => {
                tracing::error!(
                    server = %self.spec.name,
                    method = %req.method,
                    error = %err,
                    "stdio MCP exchange failed; terminating child process"
                );
                self.invalidate_process(&proc, &err);
                Err(agent_client_protocol::Error::internal_error())
            }
        }
    }
}

impl StdioMcpProcess {
    fn spawn(
        spec: &AcpMcpServerSpec,
        max_line_bytes: usize,
        initially_ready: bool,
    ) -> io::Result<Self> {
        let mut cmd = Command::new(&spec.command);
        cmd.args(&spec.args)
            .envs(&spec.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;

        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            return Err(io::Error::other("stdio MCP child missing piped stdin"));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return Err(io::Error::other("stdio MCP child missing piped stdout"));
        };

        let (stdin_tx, stdin_rx) = async_channel::bounded::<String>(STDIN_QUEUE_CAPACITY);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let child_handle = Arc::new(Mutex::new(Some(child)));
        let alive = Arc::new(AtomicBool::new(true));

        let writer_task = smol::spawn(run_stdin_writer(
            spec.name.clone(),
            stdin,
            stdin_rx,
            Arc::clone(&alive),
            Arc::clone(&child_handle),
            Arc::clone(&pending),
        ));
        let reader_task = smol::spawn(run_stdout_reader(
            spec.name.clone(),
            stdout,
            max_line_bytes,
            stdin_tx.clone(),
            Arc::clone(&alive),
            Arc::clone(&child_handle),
            Arc::clone(&pending),
        ));

        Ok(Self {
            stdin_tx,
            pending,
            child: child_handle,
            alive,
            ready: AtomicBool::new(initially_ready),
            writer_task: Mutex::new(Some(writer_task)),
            reader_task: Mutex::new(Some(reader_task)),
        })
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn is_ready(&self) -> bool {
        self.alive.load(Ordering::Acquire) && self.ready.load(Ordering::Acquire)
    }

    fn mark_ready(&self) {
        self.ready.store(true, Ordering::Release);
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    async fn send_request(
        &self,
        rpc_id: u64,
        method: &str,
        params: Option<&serde_json::Map<String, Value>>,
    ) -> Result<MessageMcpResponse, String> {
        let request_line = build_jsonrpc_request_line(rpc_id, method, params)
            .map_err(|err| format!("failed to serialize stdio MCP request: {err}"))?;

        let (resp_tx, resp_rx) = async_channel::bounded::<PendingResponse>(1);
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(rpc_id, resp_tx);
        }

        let mut guard = PendingRequestGuard {
            rpc_id,
            pending: Arc::clone(&self.pending),
            stdin_tx: self.stdin_tx.clone(),
            completed: false,
        };

        if !self.is_alive() {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&rpc_id);
            guard.disarm();
            return Err("stdio MCP process is no longer alive".to_owned());
        }

        if self.stdin_tx.send(request_line).await.is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&rpc_id);
            guard.disarm();
            return Err("stdio MCP stdin channel closed".to_owned());
        }

        let outcome = resp_rx.recv().await;
        guard.disarm();

        match outcome {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(reason)) => Err(reason),
            Err(_) => Err("stdio MCP response channel closed before responding".to_owned()),
        }
    }

    async fn send_notification(
        &self,
        method: &str,
        params: Option<&serde_json::Map<String, Value>>,
    ) -> Result<(), String> {
        let line = build_jsonrpc_notification_line(method, params)
            .map_err(|err| format!("failed to serialize stdio MCP notification: {err}"))?;
        self.stdin_tx
            .send(line)
            .await
            .map_err(|_| "stdio MCP stdin channel closed".to_owned())
    }

    fn terminate(&self, reason: &str) {
        self.ready.store(false, Ordering::Release);
        self.stdin_tx.close();
        terminate_shared(&self.alive, &self.child, &self.pending, reason);

        let writer = self
            .writer_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let reader = self
            .reader_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(writer);
        drop(reader);
    }
}

impl Drop for StdioMcpProcess {
    fn drop(&mut self) {
        self.terminate("stdio MCP process dropped");
    }
}

fn kill_child(child_slot: &Mutex<Option<Child>>) {
    let child = child_slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut child) = child {
        match child.try_status() {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                let _ = child.kill();
            }
        }
        // Dropping `async_process::Child` registers it with the global async
        // zombie reaper without blocking the current thread.
    }
}

fn fail_all_pending(pending: &PendingMap, reason: &str) {
    let waiters: HashMap<u64, async_channel::Sender<PendingResponse>> = {
        let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };
    for (_, tx) in waiters {
        let _ = tx.try_send(Err(reason.to_owned()));
    }
}

fn terminate_shared(
    alive: &AtomicBool,
    child: &Mutex<Option<Child>>,
    pending: &PendingMap,
    reason: &str,
) {
    alive.store(false, Ordering::Release);
    kill_child(child);
    fail_all_pending(pending, reason);
}

async fn run_stdin_writer(
    server_name: String,
    mut stdin: ChildStdin,
    stdin_rx: async_channel::Receiver<String>,
    alive: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    pending: PendingMap,
) {
    while let Ok(line) = stdin_rx.recv().await {
        if let Err(err) = stdin.write_all(line.as_bytes()).await {
            let reason = format!("failed to write to stdio MCP stdin: {err}");
            if alive.load(Ordering::Acquire) {
                tracing::error!(
                    server = %server_name,
                    error = %err,
                    "stdio MCP stdin write failed; terminating child"
                );
            }
            stdin_rx.close();
            terminate_shared(&alive, &child, &pending, &reason);
            return;
        }
        if let Err(err) = stdin.flush().await {
            let reason = format!("failed to flush stdio MCP stdin: {err}");
            if alive.load(Ordering::Acquire) {
                tracing::error!(
                    server = %server_name,
                    error = %err,
                    "stdio MCP stdin flush failed; terminating child"
                );
            }
            stdin_rx.close();
            terminate_shared(&alive, &child, &pending, &reason);
            return;
        }
    }
    let _ = stdin.close().await;
}

async fn run_stdout_reader(
    server_name: String,
    stdout: ChildStdout,
    max_line_bytes: usize,
    stdin_tx: async_channel::Sender<String>,
    alive: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    pending: PendingMap,
) {
    let mut reader = BufReader::new(stdout);
    loop {
        match read_line_bounded(&mut reader, max_line_bytes).await {
            Ok(BoundedLine::Eof) => {
                if alive.load(Ordering::Acquire) {
                    tracing::warn!(
                        server = %server_name,
                        "stdio MCP server closed stdout"
                    );
                }
                stdin_tx.close();
                terminate_shared(
                    &alive,
                    &child,
                    &pending,
                    "stdio MCP server closed stdout before responding",
                );
                return;
            }
            Ok(BoundedLine::TooLong { limit }) => {
                let reason =
                    format!("stdio MCP stdout line exceeded maximum size of {limit} bytes");
                tracing::error!(
                    server = %server_name,
                    max_line_bytes = limit,
                    "stdio MCP stdout line exceeded byte cap; terminating child"
                );
                stdin_tx.close();
                terminate_shared(&alive, &child, &pending, &reason);
                return;
            }
            Err(err) => {
                let reason = format!("failed to read from stdio MCP stdout: {err}");
                if alive.load(Ordering::Acquire) {
                    tracing::error!(
                        server = %server_name,
                        error = %err,
                        "stdio MCP stdout read failed; terminating child"
                    );
                }
                stdin_tx.close();
                terminate_shared(&alive, &child, &pending, &reason);
                return;
            }
            Ok(BoundedLine::Line(line)) => match parse_jsonrpc_message_line(&line) {
                Ok(ParsedJsonRpcLine::Ignore) => continue,
                Ok(ParsedJsonRpcLine::Response { id, response }) => {
                    let waiter = pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    if let Some(tx) = waiter {
                        let _ = tx.try_send(Ok(*response));
                    }
                }
                Err(err) => {
                    tracing::error!(
                        server = %server_name,
                        error = %err,
                        "stdio MCP protocol error on stdout; terminating child"
                    );
                    stdin_tx.close();
                    terminate_shared(&alive, &child, &pending, &err);
                    return;
                }
            },
        }
    }
}

/// Reads a single UTF-8 line (up to and including `\n` or EOF) from `reader`
/// without ever allocating or buffering more than `max_bytes` bytes.
async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<BoundedLine> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            let line = String::from_utf8(buf)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            return Ok(BoundedLine::Line(line));
        }

        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let take = newline_pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                reader.consume(take);
                return Ok(BoundedLine::TooLong { limit: max_bytes });
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            let line = String::from_utf8(buf)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            return Ok(BoundedLine::Line(line));
        }

        let avail_len = available.len();
        if buf.len().saturating_add(avail_len) > max_bytes {
            reader.consume(avail_len);
            return Ok(BoundedLine::TooLong { limit: max_bytes });
        }
        buf.extend_from_slice(available);
        reader.consume(avail_len);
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

fn build_jsonrpc_notification_line(
    method: &str,
    params: Option<&serde_json::Map<String, Value>>,
) -> Result<String, serde_json::Error> {
    let payload = JsonRpcNotificationLine {
        jsonrpc: "2.0",
        method,
        params,
    };
    let mut line = serde_json::to_string(&payload)?;
    line.push('\n');
    Ok(line)
}

fn build_jsonrpc_cancelled_notification_line(request_id: u64) -> Result<String, serde_json::Error> {
    let mut params = serde_json::Map::new();
    params.insert("requestId".to_owned(), Value::from(request_id));
    params.insert(
        "reason".to_owned(),
        Value::String("Request cancelled by client".to_owned()),
    );
    build_jsonrpc_notification_line("notifications/cancelled", Some(&params))
}

fn parse_jsonrpc_message_line(line: &str) -> Result<ParsedJsonRpcLine, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(ParsedJsonRpcLine::Ignore);
    }

    let value: Value = serde_json::from_str(trimmed)
        .map_err(|err| format!("invalid JSON from stdio MCP server: {err}"))?;
    let Some(obj) = value.as_object() else {
        return Err("stdio MCP server returned non-object JSON".to_owned());
    };

    let Some(id_val) = obj.get("id") else {
        // Server-initiated JSON-RPC notification without an ID.
        return Ok(ParsedJsonRpcLine::Ignore);
    };
    let Some(id) = id_val.as_u64() else {
        return Ok(ParsedJsonRpcLine::Ignore);
    };

    // Ignore server-initiated JSON-RPC requests whose ID happens to be numeric.
    if obj.contains_key("method") && !obj.contains_key("result") && !obj.contains_key("error") {
        return Ok(ParsedJsonRpcLine::Ignore);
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
        return Ok(ParsedJsonRpcLine::Response {
            id,
            response: Box::new(MessageMcpResponse::error(mcp_err)),
        });
    }

    let result = obj.get("result").cloned().unwrap_or(Value::Null);
    Ok(ParsedJsonRpcLine::Response {
        id,
        response: Box::new(MessageMcpResponse::success(result)),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use agent_client_protocol::ErrorCode;
    use agent_client_protocol::schema::MaybeUndefined;
    use agent_client_protocol::v2::schema::{McpError, MessageMcpRequest, MessageMcpResponse};
    use serde_json::{Map, Value, json};
    use smol::io::{AsyncWriteExt, BufReader, Cursor};

    use super::{
        AcpMcpServerSpec, BoundedLine, McpAcpBridge, ParsedJsonRpcLine,
        build_jsonrpc_cancelled_notification_line, build_jsonrpc_notification_line,
        build_jsonrpc_request_line, parse_jsonrpc_message_line, read_line_bounded,
    };

    #[derive(Debug, PartialEq, Eq)]
    enum JsonRpcLineOutcome {
        Ignore,
        Response(Box<MessageMcpResponse>),
    }

    fn parse_jsonrpc_response_line(
        line: &str,
        expected_id: u64,
    ) -> Result<JsonRpcLineOutcome, String> {
        match parse_jsonrpc_message_line(line)? {
            ParsedJsonRpcLine::Ignore => Ok(JsonRpcLineOutcome::Ignore),
            ParsedJsonRpcLine::Response { id, response } if id == expected_id => {
                Ok(JsonRpcLineOutcome::Response(response))
            }
            ParsedJsonRpcLine::Response { .. } => Ok(JsonRpcLineOutcome::Ignore),
        }
    }

    async fn exchange_jsonrpc_async<W, R>(
        writer: &mut W,
        reader: &mut R,
        rpc_id: u64,
        method: &str,
        params: Option<&serde_json::Map<String, Value>>,
        max_line_bytes: usize,
    ) -> Result<MessageMcpResponse, String>
    where
        W: smol::io::AsyncWrite + Unpin,
        R: smol::io::AsyncBufRead + Unpin,
    {
        let request_line = build_jsonrpc_request_line(rpc_id, method, params)
            .map_err(|err| format!("failed to serialize stdio MCP request: {err}"))?;
        writer
            .write_all(request_line.as_bytes())
            .await
            .map_err(|err| format!("failed to write to stdio MCP stdin: {err}"))?;
        writer
            .flush()
            .await
            .map_err(|err| format!("failed to flush stdio MCP stdin: {err}"))?;

        loop {
            match read_line_bounded(reader, max_line_bytes)
                .await
                .map_err(|err| format!("failed to read from stdio MCP stdout: {err}"))?
            {
                BoundedLine::Eof => {
                    return Err("stdio MCP server closed stdout before responding".to_owned());
                }
                BoundedLine::TooLong { limit } => {
                    return Err(format!("stdout line exceeded {limit} bytes"));
                }
                BoundedLine::Line(line) => match parse_jsonrpc_response_line(&line, rpc_id)? {
                    JsonRpcLineOutcome::Ignore => continue,
                    JsonRpcLineOutcome::Response(response) => return Ok(*response),
                },
            }
        }
    }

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

    #[cfg(unix)]
    fn python_mcp_spec(name: &str, script: &str) -> AcpMcpServerSpec {
        sample_spec(name, "python3", &["-u", "-c", script], &[])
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
        let diff_args = bridge.register_stdio_server(sample_spec(
            "fs",
            "/usr/bin/mcp-fs",
            &["--ro"],
            &[("MODE", "dev")],
        ));
        let diff_env = bridge.register_stdio_server(sample_spec(
            "fs",
            "/usr/bin/mcp-fs",
            &["--rw"],
            &[("MODE", "prod")],
        ));
        let diff_cmd = bridge.register_stdio_server(sample_spec(
            "fs",
            "/usr/local/bin/mcp-fs",
            &["--rw"],
            &[("MODE", "dev")],
        ));
        let diff_name = bridge.register_stdio_server(sample_spec(
            "fs-alt",
            "/usr/bin/mcp-fs",
            &["--rw"],
            &[("MODE", "dev")],
        ));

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
            "tools/list" => MessageMcpResponse::success(json!({ "tools": [{ "name": "echo" }] })),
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

        let notif = build_jsonrpc_notification_line("notifications/initialized", None)
            .expect("serialize notification");
        assert!(notif.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(notif.trim_end()).expect("valid notification JSON"),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
        );

        let cancelled =
            build_jsonrpc_cancelled_notification_line(42).expect("serialize cancelled notif");
        assert!(cancelled.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(cancelled.trim_end()).expect("valid cancelled JSON"),
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {
                    "requestId": 42,
                    "reason": "Request cancelled by client"
                }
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
        let ok_obj =
            parse_jsonrpc_response_line(r#"{"jsonrpc":"2.0","id":5,"result":{"tools":[]}}"#, 5)
                .expect("result object");
        assert_eq!(
            ok_obj,
            JsonRpcLineOutcome::Response(Box::new(MessageMcpResponse::success(
                json!({ "tools": [] })
            )))
        );

        let ok_null = parse_jsonrpc_response_line(r#"{"jsonrpc":"2.0","id":5,"result":null}"#, 5)
            .expect("result null");
        assert_eq!(
            ok_null,
            JsonRpcLineOutcome::Response(Box::new(MessageMcpResponse::success(Value::Null)))
        );

        // Matched error without data, with explicit null data, and with object data.
        let err_no_data = parse_jsonrpc_response_line(
            r#"{"jsonrpc":"2.0","id":5,"error":{"code":-32601,"message":"Not found"}}"#,
            5,
        )
        .expect("error without data");
        assert_eq!(
            err_no_data,
            JsonRpcLineOutcome::Response(Box::new(MessageMcpResponse::error(McpError::new(
                -32601,
                "Not found"
            ))))
        );

        let err_null_data = parse_jsonrpc_response_line(
            r#"{"jsonrpc":"2.0","id":5,"error":{"code":-32602,"message":"Bad args","data":null}}"#,
            5,
        )
        .expect("error with null data");
        assert_eq!(
            err_null_data,
            JsonRpcLineOutcome::Response(Box::new(MessageMcpResponse::error(
                McpError::new(-32602, "Bad args").data(Value::Null)
            )))
        );

        let err_with_data = parse_jsonrpc_response_line(
            r#"{"jsonrpc":"2.0","id":5,"error":{"code":-32000,"message":"Failed","data":{"field":"path"}}}"#,
            5,
        )
        .expect("error with object data");
        assert_eq!(
            err_with_data,
            JsonRpcLineOutcome::Response(Box::new(MessageMcpResponse::error(
                McpError::new(-32000, "Failed").data(json!({ "field": "path" }))
            )))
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
        smol::block_on(async {
            let mut written = Vec::new();
            let fake_stdout = concat!(
                "\n",
                "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"level\":\"info\"}}\n",
                "{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":\"stale\"}\n",
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n",
            );
            let mut reader = BufReader::new(Cursor::new(fake_stdout.as_bytes()));

            let resp =
                exchange_jsonrpc_async(&mut written, &mut reader, 1, "initialize", None, 4096)
                    .await
                    .expect("exchange should return matching response");
            assert_eq!(resp, MessageMcpResponse::success(json!({ "ok": true })));

            let sent = String::from_utf8(written).expect("utf8 request");
            assert_eq!(
                serde_json::from_str::<Value>(sent.trim_end()).expect("valid json"),
                json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" })
            );

            // EOF before a matching response is reported as a transport failure.
            let mut written_eof = Vec::new();
            let mut empty_reader = BufReader::new(Cursor::new(
                &b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/ping\"}\n"[..],
            ));
            assert!(
                exchange_jsonrpc_async(&mut written_eof, &mut empty_reader, 2, "ping", None, 4096)
                    .await
                    .is_err()
            );
        });
    }

    #[test]
    fn read_line_bounded_enforces_byte_cap_without_buffering_unbounded() {
        smol::block_on(async {
            // Exact cap succeeds (5 bytes including '\n').
            let mut exact = BufReader::new(Cursor::new(&b"abcd\nnext\n"[..]));
            assert_eq!(
                read_line_bounded(&mut exact, 5).await.expect("exact cap"),
                BoundedLine::Line("abcd\n".to_owned())
            );
            assert_eq!(
                read_line_bounded(&mut exact, 5).await.expect("second line"),
                BoundedLine::Line("next\n".to_owned())
            );
            assert_eq!(
                read_line_bounded(&mut exact, 5).await.expect("eof"),
                BoundedLine::Eof
            );

            // One byte over cap is rejected.
            let mut over_one = BufReader::new(Cursor::new(&b"abcde\n"[..]));
            assert_eq!(
                read_line_bounded(&mut over_one, 5)
                    .await
                    .expect("over by one"),
                BoundedLine::TooLong { limit: 5 }
            );

            // Huge non-terminated line is rejected immediately without buffering it all.
            let huge = vec![b'x'; 64 * 1024];
            let mut huge_reader = BufReader::with_capacity(64, Cursor::new(huge));
            assert_eq!(
                read_line_bounded(&mut huge_reader, 128)
                    .await
                    .expect("huge line"),
                BoundedLine::TooLong { limit: 128 }
            );

            // Trailing line without newline at EOF is returned when within cap.
            let mut no_nl = BufReader::new(Cursor::new(&b"tail"[..]));
            assert_eq!(
                read_line_bounded(&mut no_nl, 8).await.expect("no newline"),
                BoundedLine::Line("tail".to_owned())
            );
            assert_eq!(
                read_line_bounded(&mut no_nl, 8)
                    .await
                    .expect("eof after tail"),
                BoundedLine::Eof
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn stdio_oversized_stdout_line_terminates_child_and_recovers() {
        let script = r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "oversized":
        payload = {"jsonrpc": "2.0", "id": req["id"], "result": {"blob": "A" * 2048}}
        sys.stdout.write(json.dumps(payload) + "\n")
    else:
        payload = {"jsonrpc": "2.0", "id": req["id"], "result": {"ok": True}}
        sys.stdout.write(json.dumps(payload) + "\n")
    sys.stdout.flush()
"#;
        let bridge = McpAcpBridge::new();
        let server = bridge.register_stdio_server_with_limit(python_mcp_spec("cap", script), 256);

        smol::block_on(async {
            let err = bridge
                .handle_request(MessageMcpRequest::new(
                    server.server_id.clone(),
                    "req-1",
                    "oversized",
                ))
                .await
                .expect_err("oversized stdout line must fail with outer ACP error");
            assert_eq!(err.code, ErrorCode::INTERNAL_ERROR);

            // Next request cleanly respawns a fresh child and succeeds.
            let ok = bridge
                .handle_request(MessageMcpRequest::new(
                    server.server_id.clone(),
                    "req-2",
                    "ping",
                ))
                .await
                .expect("subsequent request after oversized failure should respawn and succeed");
            assert_eq!(ok, MessageMcpResponse::success(json!({ "ok": true })));
        });

        bridge.shutdown_all();
    }

    #[cfg(unix)]
    #[test]
    fn stdio_parallel_multiplexed_responses_out_of_order() {
        // Deliberately holds "slow" until "fast" arrives, then replies to
        // "fast" FIRST and "slow" SECOND. Any serialized implementation would
        // deadlock here.
        let script = r#"
import json, sys
held = None
for line in sys.stdin:
    req = json.loads(line)
    if "id" not in req:
        continue
    if req["method"] == "slow":
        held = req
    elif req["method"] == "fast":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"which": "fast"}}) + "\n")
        if held is not None:
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": held["id"], "result": {"which": "slow"}}) + "\n")
            held = None
        sys.stdout.flush()
"#;
        let bridge = McpAcpBridge::new();
        let server = bridge.register_stdio_server(python_mcp_spec("mux", script));

        smol::block_on(async {
            let slow_fut = bridge.handle_request(MessageMcpRequest::new(
                server.server_id.clone(),
                "req-slow",
                "slow",
            ));
            let fast_fut = async {
                // Let `slow` enter stdin first so the server definitely buffers it before `fast`.
                smol::Timer::after(Duration::from_millis(50)).await;
                bridge
                    .handle_request(MessageMcpRequest::new(
                        server.server_id.clone(),
                        "req-fast",
                        "fast",
                    ))
                    .await
            };

            let (slow_res, fast_res) = smol::future::race(
                async { Some(smol::future::zip(slow_fut, fast_fut).await) },
                async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    None
                },
            )
            .await
            .expect("parallel multiplexed requests must not deadlock");

            assert_eq!(
                slow_res.expect("slow request should succeed"),
                MessageMcpResponse::success(json!({ "which": "slow" }))
            );
            assert_eq!(
                fast_res.expect("fast request should succeed"),
                MessageMcpResponse::success(json!({ "which": "fast" }))
            );
        });

        bridge.shutdown_all();
    }

    #[cfg(unix)]
    #[test]
    fn stdio_cancellation_cleans_up_pending_waiter_without_wedging() {
        let script = r#"
import json, sys
cancelled = []
for line in sys.stdin:
    req = json.loads(line)
    method = req.get("method")
    if "id" not in req:
        if method == "notifications/cancelled":
            rid = req.get("params", {}).get("requestId")
            cancelled.append(rid)
            # Also emit a stale response for the cancelled request to verify the
            # reader discards it without corrupting subsequent callers.
            if rid is not None:
                sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"stale": True}}) + "\n")
                sys.stdout.flush()
        continue
    if method == "hang":
        continue
    elif method == "ping":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": {"pong": True, "cancelled": cancelled}}) + "\n")
        sys.stdout.flush()
"#;
        let bridge = McpAcpBridge::new();
        let server = bridge.register_stdio_server(python_mcp_spec("cancel", script));

        smol::block_on(async {
            // Prime the process so the child is already running when we cancel.
            let prime = bridge
                .handle_request(MessageMcpRequest::new(
                    server.server_id.clone(),
                    "req-0",
                    "ping",
                ))
                .await
                .expect("initial ping");
            assert_eq!(
                prime,
                MessageMcpResponse::success(json!({ "pong": true, "cancelled": [] }))
            );

            // Race a hanging request against a short timer to drop its future.
            let outcome = smol::future::race(
                async {
                    Some(
                        bridge
                            .handle_request(MessageMcpRequest::new(
                                server.server_id.clone(),
                                "req-hang",
                                "hang",
                            ))
                            .await,
                    )
                },
                async {
                    smol::Timer::after(Duration::from_millis(60)).await;
                    None
                },
            )
            .await;
            assert!(outcome.is_none(), "hanging request should be cancelled");

            // Cancellation guard must have removed the pending waiter immediately.
            assert_eq!(bridge.pending_count(server.server_id.0.as_ref()), 0);

            // Subsequent request must succeed without wedging, and observe the
            // best-effort notifications/cancelled notification.
            let after = bridge
                .handle_request(MessageMcpRequest::new(
                    server.server_id.clone(),
                    "req-after",
                    "ping",
                ))
                .await
                .expect("ping after cancellation should succeed");
            match after {
                MessageMcpResponse::Result { result, .. } => {
                    assert_eq!(result["pong"], json!(true));
                    assert_eq!(
                        result["cancelled"].as_array().map(Vec::len),
                        Some(1),
                        "server should observe best-effort notifications/cancelled"
                    );
                }
                other => panic!("unexpected response: {other:?}"),
            }
            assert_eq!(bridge.pending_count(server.server_id.0.as_ref()), 0);
        });

        bridge.shutdown_all();
    }

    #[cfg(unix)]
    #[test]
    fn stdio_shutdown_all_does_not_block_on_hanging_child() {
        let script = r#"
import sys, time
for _ in sys.stdin:
    time.sleep(60)
"#;
        let bridge = McpAcpBridge::new();
        let server = bridge.register_stdio_server(python_mcp_spec("hang", script));

        smol::block_on(async {
            let req_bridge = bridge.clone();
            let req_server_id = server.server_id.clone();
            let inflight = smol::spawn(async move {
                req_bridge
                    .handle_request(MessageMcpRequest::new(req_server_id, "req-1", "hang"))
                    .await
            });

            // Wait briefly for the child to spawn and register its pending waiter.
            let deadline = Instant::now() + Duration::from_secs(2);
            while bridge.pending_count(server.server_id.0.as_ref()) == 0
                && Instant::now() < deadline
            {
                smol::Timer::after(Duration::from_millis(10)).await;
            }
            assert_eq!(bridge.pending_count(server.server_id.0.as_ref()), 1);

            let start = Instant::now();
            bridge.shutdown_all();
            let shutdown_elapsed = start.elapsed();
            assert!(
                shutdown_elapsed < Duration::from_millis(500),
                "shutdown_all() blocked for {shutdown_elapsed:?}"
            );

            let inflight_err = smol::future::race(async { Some(inflight.await) }, async {
                smol::Timer::after(Duration::from_secs(2)).await;
                None
            })
            .await
            .expect("in-flight request must resolve promptly after shutdown_all()")
            .expect_err("in-flight request must fail when bridge shuts down");
            assert_eq!(inflight_err.code, ErrorCode::INTERNAL_ERROR);
        });
    }

    #[cfg(unix)]
    #[test]
    fn stdio_crash_recovery_replays_cached_initialize_handshake() {
        let script = r#"
import json, os, sys
init_count = 0
last_init_params = None
saw_initialized_notif = False
for line in sys.stdin:
    req = json.loads(line)
    method = req.get("method")
    if "id" not in req:
        if method == "notifications/initialized":
            saw_initialized_notif = True
        continue
    if method == "initialize":
        init_count += 1
        last_init_params = req.get("params")
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req["id"],
            "result": {"pid": os.getpid(), "initCount": init_count}
        }) + "\n")
        sys.stdout.flush()
    elif method == "crash":
        sys.exit(1)
    elif method == "status":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "id": req["id"],
            "result": {
                "pid": os.getpid(),
                "initCount": init_count,
                "sawInitializedNotif": saw_initialized_notif,
                "lastInitParams": last_init_params,
            }
        }) + "\n")
        sys.stdout.flush()
"#;
        let bridge = McpAcpBridge::new();
        let server = bridge.register_stdio_server(python_mcp_spec("recover", script));

        smol::block_on(async {
            let mut init_params = Map::new();
            init_params.insert("protocolVersion".to_owned(), json!("2024-11-05"));
            init_params.insert("clientInfo".to_owned(), json!({ "name": "chatai" }));

            let init_resp = bridge
                .handle_request(
                    MessageMcpRequest::new(server.server_id.clone(), "req-init", "initialize")
                        .params(init_params.clone()),
                )
                .await
                .expect("initial initialize should succeed");
            let pid1 = match init_resp {
                MessageMcpResponse::Result { result, .. } => {
                    assert_eq!(result["initCount"], json!(1));
                    result["pid"].as_i64().expect("pid1")
                }
                other => panic!("unexpected init response: {other:?}"),
            };

            let status1 = bridge
                .handle_request(MessageMcpRequest::new(
                    server.server_id.clone(),
                    "req-status-1",
                    "status",
                ))
                .await
                .expect("status before crash");
            match status1 {
                MessageMcpResponse::Result { result, .. } => {
                    assert_eq!(result["pid"], json!(pid1));
                    assert_eq!(result["initCount"], json!(1));
                    assert_eq!(result["sawInitializedNotif"], json!(true));
                }
                other => panic!("unexpected status1: {other:?}"),
            }

            // Crash the child: in-flight caller must fail immediately.
            let crash_err = bridge
                .handle_request(MessageMcpRequest::new(
                    server.server_id.clone(),
                    "req-crash-1",
                    "crash",
                ))
                .await
                .expect_err("crashing child must fail in-flight caller");
            assert_eq!(crash_err.code, ErrorCode::INTERNAL_ERROR);

            // Next non-initialize request must respawn and replay cached
            // initialize + notifications/initialized before dispatching status.
            let status2 = bridge
                .handle_request(MessageMcpRequest::new(
                    server.server_id.clone(),
                    "req-status-2",
                    "status",
                ))
                .await
                .expect("status after crash should recover with initialize replay");
            let pid2 = match status2 {
                MessageMcpResponse::Result { result, .. } => {
                    let pid2 = result["pid"].as_i64().expect("pid2");
                    assert_ne!(pid2, pid1, "child must have respawned with a new PID");
                    assert_eq!(result["initCount"], json!(1));
                    assert_eq!(result["sawInitializedNotif"], json!(true));
                    assert_eq!(result["lastInitParams"], Value::Object(init_params.clone()));
                    pid2
                }
                other => panic!("unexpected status2: {other:?}"),
            };

            // Crash again, then send an explicit `initialize` directly: must NOT
            // replay a duplicate `initialize` beforehand.
            let crash_err2 = bridge
                .handle_request(MessageMcpRequest::new(
                    server.server_id.clone(),
                    "req-crash-2",
                    "crash",
                ))
                .await
                .expect_err("second crash must fail in-flight caller");
            assert_eq!(crash_err2.code, ErrorCode::INTERNAL_ERROR);

            let direct_init = bridge
                .handle_request(
                    MessageMcpRequest::new(server.server_id.clone(), "req-init-2", "initialize")
                        .params(init_params),
                )
                .await
                .expect("direct initialize after crash should succeed");
            match direct_init {
                MessageMcpResponse::Result { result, .. } => {
                    let pid3 = result["pid"].as_i64().expect("pid3");
                    assert_ne!(pid3, pid2);
                    assert_eq!(
                        result["initCount"],
                        json!(1),
                        "direct initialize after crash must not replay initialize twice"
                    );
                }
                other => panic!("unexpected direct_init: {other:?}"),
            }
        });

        bridge.shutdown_all();
    }
}
