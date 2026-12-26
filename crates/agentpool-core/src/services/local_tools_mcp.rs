//! Built-in opt-in `agentpool-local` MCP server (GPUI-free, `smol`-native).
//!
//! ACP v2 dropped the client file system (`fs/*`) and client terminals (`terminal/create`):
//! an agent's own tools act on the machine the agent runs on. For a remote agent that should
//! work on this machine, the client offers these tools instead, over in-process MCP-over-ACP
//! (`mcp/message`):
//!
//! - `read_file`, `list_directory`: run freely,
//! - `write_file`, `edit_file`, `run_command`: ask the user first ([`Approver`]); an
//!   "always" answer covers the rest of the connection for that kind of call.
//!
//! Every path must lie inside one of the server's roots, checked after resolving symlinks: the
//! connection's working directory, the additional directories, and the working directories of
//! sessions the user created on it. The directory of a session from the agent's own list, or of
//! one that another agent asked for, is not one of them.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};
use std::time::Duration;

use agent_client_protocol::v2::schema::{McpError, MessageMcpRequest, MessageMcpResponse};
use serde_json::{Map, Value, json};
use smol::io::AsyncReadExt as _;

use crate::shell::show_hidden_chars;

/// MCP server name the agent sees for the built-in local tools.
pub const LOCAL_TOOLS_MCP_SERVER_NAME: &str = "agentpool-local";

/// Protocol version advertised during MCP `initialize`.
const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
/// Largest file `read_file` / `edit_file` load (bytes).
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Most text `read_file` returns in one call (bytes); `offset` / `limit` page through more.
const MAX_READ_OUTPUT_BYTES: usize = 256 * 1024;
/// Most entries `list_directory` returns.
const MAX_DIR_ENTRIES: usize = 1000;
/// Most output kept per stream of `run_command` (bytes); the rest is counted and dropped.
const MAX_COMMAND_OUTPUT_BYTES: usize = 64 * 1024;
const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 120;
const MAX_COMMAND_TIMEOUT_SECS: u64 = 1800;
/// How long `run_command` still reads output once the shell has ended: a process it left in the
/// background keeps the pipes open.
const COMMAND_OUTPUT_GRACE: Duration = Duration::from_secs(1);
/// Characters of old/new text shown in an `edit_file` approval prompt.
const APPROVAL_PREVIEW_CHARS: usize = 400;
/// How often a call waiting for the user's approval reports progress to the agent.
const APPROVAL_PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

/// The kinds of calls that need the user's approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalKind {
    /// `write_file` and `edit_file`.
    Write,
    /// `run_command`.
    Command,
}

/// A call waiting for the user's approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub kind: ApprovalKind,
    pub title: String,
    pub description: String,
    /// For [`ApprovalKind::Command`]: the command line and the directory it runs in.
    pub command: Option<(String, PathBuf)>,
}

/// The user's answer to an [`ApprovalRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    Once,
    /// Allow this call and every later call of the same [`ApprovalKind`] on this server.
    Always,
    Denied,
}

/// Asks the user to approve a call. Dropping the future withdraws the question.
pub type Approver =
    Arc<dyn Fn(ApprovalRequest) -> Pin<Box<dyn Future<Output = Approval> + Send>> + Send + Sync>;

/// Sends an MCP notification (method, params) about the request being handled back to the
/// agent (`mcp/message` notification).
pub type McpNotifier = Arc<dyn Fn(&str, Map<String, Value>) + Send + Sync>;

/// Where to report progress for one `tools/call`: the agent's `progressToken`.
struct Progress {
    notifier: McpNotifier,
    token: Value,
}

/// The `agentpool-local` MCP server of one ACP connection.
#[derive(Clone)]
pub struct LocalToolsMcpServer {
    inner: Arc<Inner>,
}

struct Inner {
    roots: RwLock<Vec<PathBuf>>,
    /// `None`: the user left approvals to the agent (its own permission requests).
    approver: Option<Approver>,
    always_allowed: Mutex<HashSet<ApprovalKind>>,
}

impl std::fmt::Debug for LocalToolsMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalToolsMcpServer")
            .field("roots", &self.roots())
            .finish_non_exhaustive()
    }
}

type ToolResult = Result<Value, String>;

impl LocalToolsMcpServer {
    /// A server that asks the user (through `approver`) before writes and commands.
    #[must_use]
    pub fn new(approver: Approver) -> Self {
        Self::with_approver(Some(approver))
    }

    /// A server that runs writes and commands without asking: the user trusts the agent's
    /// own permission requests. The directory limits, timeouts and caps still apply.
    #[must_use]
    pub fn without_approval() -> Self {
        Self::with_approver(None)
    }

    fn with_approver(approver: Option<Approver>) -> Self {
        Self {
            inner: Arc::new(Inner {
                roots: RwLock::new(Vec::new()),
                approver,
                always_allowed: Mutex::new(HashSet::new()),
            }),
        }
    }

    /// Whether writes and commands ask the user first.
    #[must_use]
    pub fn asks(&self) -> bool {
        self.inner.approver.is_some()
    }

    /// Allow access below `dirs` (canonicalized; missing directories are skipped).
    ///
    /// The first root added is the base for relative paths.
    pub fn add_roots<'a>(&self, dirs: impl IntoIterator<Item = &'a Path>) {
        let mut roots = self.inner.roots.write().unwrap_or_else(|e| e.into_inner());
        for dir in dirs {
            let Ok(canonical) = std::fs::canonicalize(dir) else {
                continue;
            };
            if canonical.is_dir() && !roots.contains(&canonical) {
                roots.push(canonical);
            }
        }
    }

    #[must_use]
    pub fn roots(&self) -> Vec<PathBuf> {
        self.inner
            .roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Handle one in-process MCP-over-ACP `mcp/message` request. With a `notifier`, a call
    /// that waits for the user's approval reports `notifications/progress` to the agent
    /// (when it passed a `progressToken`), so it neither times out nor looks stuck.
    pub async fn handle_acp_mcp_request(
        &self,
        req: &MessageMcpRequest,
        notifier: Option<McpNotifier>,
    ) -> MessageMcpResponse {
        match self
            .dispatch(&req.method, req.params.as_ref(), notifier)
            .await
        {
            Ok(result) => MessageMcpResponse::success(result),
            Err((code, message)) => MessageMcpResponse::error(McpError::new(code, message)),
        }
    }

    async fn dispatch(
        &self,
        method: &str,
        params: Option<&Map<String, Value>>,
        notifier: Option<McpNotifier>,
    ) -> Result<Value, (i32, String)> {
        match method {
            "initialize" => Ok(self.handle_initialize(params)),
            "notifications/initialized" | "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": local_tool_definitions(self.asks()) })),
            "tools/call" => {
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
                let token = params
                    .get("_meta")
                    .and_then(|m| m.get("progressToken"))
                    .filter(|t| t.is_string() || t.is_number())
                    .cloned();
                let progress = notifier
                    .zip(token)
                    .map(|(notifier, token)| Progress { notifier, token });
                let progress = progress.as_ref();
                let result = match name {
                    "read_file" => self.read_file(&args).await,
                    "list_directory" => self.list_directory(&args).await,
                    "write_file" => self.write_file(&args, progress).await,
                    "edit_file" => self.edit_file(&args, progress).await,
                    "run_command" => self.run_command(&args, progress).await,
                    other => return Err((-32602, format!("Unknown tool: {other}"))),
                };
                Ok(match result {
                    Ok(payload) => tool_json_result(&payload),
                    Err(message) => tool_error_result(&message),
                })
            }
            other => Err((-32601, format!("Method not found: {other}"))),
        }
    }

    fn handle_initialize(&self, params: Option<&Map<String, Value>>) -> Value {
        let version = params
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .unwrap_or(MCP_PROTOCOL_VERSION);
        let roots: Vec<String> = self
            .roots()
            .iter()
            .map(|r| r.display().to_string())
            .collect();
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": {
                "name": LOCAL_TOOLS_MCP_SERVER_NAME,
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": format!(
                "Files and shell of the user's machine (the ACP client), not of the machine the \
                 agent runs on. Paths are absolute or relative to {}; only these directories are \
                 accessible: {}.{}",
                roots.first().map_or("the working directory", String::as_str),
                roots.join(", "),
                if self.asks() {
                    " Writing files and running commands ask the user first."
                } else {
                    " Writing files and running commands do not ask the user: ask for permission \
                     yourself before you change files or run commands."
                },
            ),
        })
    }

    /// Resolve `raw` to a path inside one of the roots.
    ///
    /// Relative paths start at the first root. The path is normalized lexically, then its
    /// longest existing ancestor is canonicalized (resolving symlinks) and the remaining
    /// components are appended, so a new file can be addressed but no symlink leads out. A
    /// symlink to something that does not exist is refused.
    fn resolve(&self, raw: &str) -> Result<PathBuf, String> {
        let roots = self.roots();
        let Some(base) = roots.first() else {
            return Err("No accessible directories are configured for this connection.".into());
        };
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("Missing required string argument `path`.".into());
        }
        let joined = {
            let p = Path::new(raw);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                base.join(p)
            }
        };
        let normalized = normalize_lexically(&joined)
            .ok_or_else(|| format!("Path `{raw}` leaves the file system root."))?;
        self.resolve_absolute(&normalized)
    }

    /// [`Self::resolve`] for an absolute path without `.` and `..`.
    fn resolve_absolute(&self, path: &Path) -> Result<PathBuf, String> {
        let raw = path.display();
        let roots = self.roots();
        let mut existing = path;
        let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
        let canonical_base = loop {
            match std::fs::canonicalize(existing) {
                Ok(c) => break c,
                Err(_) if existing.is_symlink() => {
                    return Err(format!(
                        "`{}` is a symlink that cannot be followed.",
                        existing.display()
                    ));
                }
                Err(_) => {
                    let Some(name) = existing.file_name() else {
                        return Err(format!("Path `{raw}` cannot be resolved."));
                    };
                    rest.push(name);
                    existing = existing
                        .parent()
                        .ok_or_else(|| format!("Path `{raw}` cannot be resolved."))?;
                }
            }
        };
        let mut resolved = canonical_base;
        for part in rest.iter().rev() {
            resolved.push(part);
        }
        if roots.iter().any(|root| resolved.starts_with(root)) {
            Ok(resolved)
        } else {
            Err(format!(
                "Path `{raw}` is outside the accessible directories: {}.",
                roots
                    .iter()
                    .map(|r| r.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
    }

    /// Check again, once the user has approved, that `path` (from [`Self::resolve`]) is still
    /// the same place: a symlink may have been put there while the question was open.
    fn check_unmoved(&self, path: &Path) -> Result<(), String> {
        let now = self.resolve_absolute(path)?;
        if now == path {
            Ok(())
        } else {
            Err(format!("`{}` was replaced meanwhile.", path.display()))
        }
    }

    async fn approve(
        &self,
        kind: ApprovalKind,
        title: String,
        description: String,
        command: Option<(String, PathBuf)>,
        progress: Option<&Progress>,
    ) -> bool {
        let Some(approver) = self.inner.approver.as_ref() else {
            return true;
        };
        if self
            .inner
            .always_allowed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&kind)
        {
            return true;
        }
        let message = format!("Waiting for the user's approval: {title}");
        let request = ApprovalRequest {
            kind,
            title: show_hidden_chars(&title),
            description: show_hidden_chars(&description),
            command,
        };
        let asked = approver(request);
        let answer = match progress {
            None => asked.await,
            Some(progress) => {
                // Report progress until the user answers (the loop ends when `asked` wins).
                let report = async {
                    let mut step = 0u64;
                    loop {
                        step += 1;
                        let params = json!({
                            "progressToken": progress.token,
                            "progress": step,
                            "message": message,
                        });
                        if let Value::Object(params) = params {
                            (progress.notifier)("notifications/progress", params);
                        }
                        smol::Timer::after(APPROVAL_PROGRESS_INTERVAL).await;
                    }
                };
                smol::future::or(asked, report).await
            }
        };
        match answer {
            Approval::Once => true,
            Approval::Always => {
                self.inner
                    .always_allowed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(kind);
                true
            }
            Approval::Denied => false,
        }
    }

    async fn read_file(&self, args: &Map<String, Value>) -> ToolResult {
        let path = self.resolve(str_arg(args, "path").unwrap_or_default())?;
        let offset = u64_arg(args, "offset")?.unwrap_or(1).max(1);
        let limit = u64_arg(args, "limit")?;
        let text = read_text(&path).await?;

        let start = usize::try_from(offset - 1).unwrap_or(usize::MAX);
        let mut out = String::new();
        let mut returned = 0u64;
        let mut truncated = false;
        let mut total_lines = 0usize;
        for (index, line) in text.split_inclusive('\n').enumerate() {
            total_lines = index + 1;
            if index < start || limit.is_some_and(|l| returned >= l) || truncated {
                continue;
            }
            if out.len() + line.len() > MAX_READ_OUTPUT_BYTES {
                truncated = true;
                continue;
            }
            out.push_str(line);
            returned += 1;
        }
        Ok(json!({
            "path": path.display().to_string(),
            "content": out,
            "start_line": offset,
            "lines_returned": returned,
            "total_lines": total_lines,
            "truncated": truncated,
        }))
    }

    async fn list_directory(&self, args: &Map<String, Value>) -> ToolResult {
        let raw = str_arg(args, "path").unwrap_or(".");
        let path = self.resolve(if raw.trim().is_empty() { "." } else { raw })?;
        let dir = path.clone();
        let (mut entries, total) = smol::unblock(move || -> Result<_, String> {
            let read = std::fs::read_dir(&dir)
                .map_err(|e| format!("Cannot list `{}`: {e}", dir.display()))?;
            let mut entries = Vec::new();
            let mut total = 0usize;
            for entry in read.flatten() {
                total += 1;
                if entries.len() >= MAX_DIR_ENTRIES {
                    continue;
                }
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let kind = if file_type.is_symlink() {
                    "symlink"
                } else if file_type.is_dir() {
                    "directory"
                } else {
                    "file"
                };
                let size = if file_type.is_file() {
                    entry.metadata().ok().map(|m| m.len())
                } else {
                    None
                };
                entries.push((entry.file_name().to_string_lossy().into_owned(), kind, size));
            }
            Ok((entries, total))
        })
        .await?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let entries: Vec<Value> = entries
            .into_iter()
            .map(|(name, kind, size)| json!({ "name": name, "type": kind, "size": size }))
            .collect();
        Ok(json!({
            "path": path.display().to_string(),
            "entries": entries,
            "total_entries": total,
            "truncated": total > MAX_DIR_ENTRIES,
        }))
    }

    async fn write_file(
        &self,
        args: &Map<String, Value>,
        progress: Option<&Progress>,
    ) -> ToolResult {
        let path = self.resolve(str_arg(args, "path").unwrap_or_default())?;
        let Some(content) = str_arg(args, "content") else {
            return Err("Missing required string argument `content`.".into());
        };
        let exists = path.exists();
        if path.is_dir() {
            return Err(format!("`{}` is a directory.", path.display()));
        }
        let what = if exists { "Overwrite" } else { "Create" };
        let approved = self
            .approve(
                ApprovalKind::Write,
                format!("{what} {}", path.display()),
                format!(
                    "The agent wants to {} `{}` ({} bytes).",
                    what.to_lowercase(),
                    path.display(),
                    content.len()
                ),
                None,
                progress,
            )
            .await;
        if !approved {
            return Err(format!("The user denied writing `{}`.", path.display()));
        }
        self.check_unmoved(&path)?;
        write_text(&path, content.to_string()).await?;
        Ok(json!({
            "path": path.display().to_string(),
            "bytes_written": content.len(),
            "created": !exists,
        }))
    }

    async fn edit_file(
        &self,
        args: &Map<String, Value>,
        progress: Option<&Progress>,
    ) -> ToolResult {
        let path = self.resolve(str_arg(args, "path").unwrap_or_default())?;
        let Some(old_text) = str_arg(args, "old_text").filter(|s| !s.is_empty()) else {
            return Err("Missing required non-empty string argument `old_text`.".into());
        };
        let Some(new_text) = str_arg(args, "new_text") else {
            return Err("Missing required string argument `new_text`.".into());
        };
        let replace_all = args
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = read_text(&path).await?;
        let count = text.matches(old_text).count();
        if count == 0 {
            return Err(format!("`old_text` was not found in `{}`.", path.display()));
        }
        if count > 1 && !replace_all {
            return Err(format!(
                "`old_text` occurs {count} times in `{}`: add context to make it unique, or set \
                 `replace_all`.",
                path.display()
            ));
        }
        let approved = self
            .approve(
                ApprovalKind::Write,
                format!("Edit {}", path.display()),
                format!(
                    "Replace{} in `{}`:\n{}\nwith:\n{}",
                    if count > 1 {
                        format!(" {count} occurrences")
                    } else {
                        String::new()
                    },
                    path.display(),
                    preview(old_text),
                    preview(new_text)
                ),
                None,
                progress,
            )
            .await;
        if !approved {
            return Err(format!("The user denied editing `{}`.", path.display()));
        }
        self.check_unmoved(&path)?;
        replace_text(&path, old_text, new_text, count).await?;
        Ok(json!({
            "path": path.display().to_string(),
            "replacements": count,
        }))
    }

    async fn run_command(
        &self,
        args: &Map<String, Value>,
        progress: Option<&Progress>,
    ) -> ToolResult {
        let Some(command) = str_arg(args, "command")
            .map(str::trim)
            .filter(|c| !c.is_empty())
        else {
            return Err("Missing required string argument `command`.".into());
        };
        let cwd = self.resolve(str_arg(args, "cwd").unwrap_or("."))?;
        if !cwd.is_dir() {
            return Err(format!("`{}` is not a directory.", cwd.display()));
        }
        let timeout_secs = u64_arg(args, "timeout_secs")?
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS)
            .clamp(1, MAX_COMMAND_TIMEOUT_SECS);
        let approved = self
            .approve(
                ApprovalKind::Command,
                "Run a command".to_string(),
                format!("Command: `{command}` (in `{}`)", cwd.display()),
                Some((command.to_string(), cwd.clone())),
                progress,
            )
            .await;
        if !approved {
            return Err(format!("The user denied running `{command}`."));
        }
        self.check_unmoved(&cwd)?;
        run_shell(command, &cwd, Duration::from_secs(timeout_secs)).await
    }
}

/// JSON Schema definitions of the `agentpool-local` tools; `asks`: whether writes and
/// commands ask the user first.
#[must_use]
pub fn local_tool_definitions(asks: bool) -> Vec<Value> {
    let ask = if asks { " Asks the user first." } else { "" };
    vec![
        json!({
            "name": "read_file",
            "description": "Read a UTF-8 text file on the user's machine. Returns its lines from `offset` (1-based), at most `limit` lines and 256 KiB per call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path, or relative to the working directory." },
                    "offset": { "type": "integer", "minimum": 1, "description": "First line to return (1-based)." },
                    "limit": { "type": "integer", "minimum": 0, "description": "Most lines to return." }
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "list_directory",
            "description": "List a directory on the user's machine: names, types (file, directory, symlink) and file sizes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory; defaults to the working directory." }
                },
                "additionalProperties": false
            },
            "annotations": { "readOnlyHint": true }
        }),
        json!({
            "name": "write_file",
            "description": format!("Create or overwrite a text file on the user's machine (parent directories are created).{ask}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string", "description": "The complete new file content." }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            },
            "annotations": { "destructiveHint": true }
        }),
        json!({
            "name": "edit_file",
            "description": format!("Replace exact text in a file on the user's machine. `old_text` must occur exactly once unless `replace_all` is set.{ask}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_text": { "type": "string", "description": "Exact text to replace, including whitespace." },
                    "new_text": { "type": "string" },
                    "replace_all": { "type": "boolean", "default": false }
                },
                "required": ["path", "old_text", "new_text"],
                "additionalProperties": false
            },
            "annotations": { "destructiveHint": true }
        }),
        json!({
            "name": "run_command",
            "description": format!("Run a shell command on the user's machine (`sh -c`, `cmd /C` on Windows) and return its exit code and output (64 KiB per stream).{ask}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string", "description": "Working directory; defaults to the session's." },
                    "timeout_secs": { "type": "integer", "minimum": 1, "maximum": MAX_COMMAND_TIMEOUT_SECS, "default": DEFAULT_COMMAND_TIMEOUT_SECS }
                },
                "required": ["command"],
                "additionalProperties": false
            },
            "annotations": { "destructiveHint": true, "openWorldHint": true }
        }),
    ]
}

fn str_arg<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn u64_arg(args: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a non-negative integer.")),
    }
}

/// Resolve `.` and `..` without touching the file system; `None` if `..` climbs above the root.
fn normalize_lexically(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() || out.as_os_str().is_empty() {
                    return None;
                }
            }
            other => out.push(other),
        }
    }
    Some(out)
}

/// Run blocking `work` on the file `path` off-thread, one call per file at a time across all
/// connections: an edit must not overlap another write between its read and its write.
async fn with_file_lock<T: Send + 'static>(
    path: &Path,
    work: impl FnOnce(&Path) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    /// Locks of the files in use; an entry is dead once its last user has finished.
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
        LazyLock::new(Mutex::default);

    let path = path.to_path_buf();
    smol::unblock(move || {
        let lock = {
            let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, lock| lock.strong_count() > 0);
            let known = locks.get(&path).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(path.clone(), Arc::downgrade(&lock));
                lock
            })
        };
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        work(&path)
    })
    .await
}

async fn read_text(path: &Path) -> Result<String, String> {
    with_file_lock(path, load_text).await
}

async fn write_text(path: &Path, content: String) -> Result<(), String> {
    with_file_lock(path, move |path| store_text(path, &content)).await
}

/// Replace every `old_text` in the file as it is now, not as it was when the edit was checked:
/// the user or another call may have changed it since. Fails if `old_text` no longer occurs
/// `expected` times.
async fn replace_text(
    path: &Path,
    old_text: &str,
    new_text: &str,
    expected: usize,
) -> Result<(), String> {
    let (old_text, new_text) = (old_text.to_string(), new_text.to_string());
    with_file_lock(path, move |path| {
        let text = load_text(path)?;
        let count = text.matches(&old_text).count();
        if count != expected {
            return Err(format!(
                "`{}` was changed in the meantime: `old_text` now occurs {count} times instead \
                 of {expected}. Nothing was written; read the file again.",
                path.display()
            ));
        }
        store_text(path, &text.replace(&old_text, &new_text))
    })
    .await
}

fn load_text(path: &Path) -> Result<String, String> {
    let meta =
        std::fs::metadata(path).map_err(|e| format!("Cannot read `{}`: {e}", path.display()))?;
    if meta.is_dir() {
        return Err(format!("`{}` is a directory.", path.display()));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "`{}` is {} bytes; files over {MAX_FILE_BYTES} bytes are not read.",
            path.display(),
            meta.len()
        ));
    }
    let bytes =
        std::fs::read(path).map_err(|e| format!("Cannot read `{}`: {e}", path.display()))?;
    String::from_utf8(bytes).map_err(|_| format!("`{}` is not a UTF-8 text file.", path.display()))
}

fn store_text(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create `{}`: {e}", parent.display()))?;
    }
    std::fs::write(path, content).map_err(|e| format!("Cannot write `{}`: {e}", path.display()))
}

fn preview(text: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(APPROVAL_PREVIEW_CHARS).collect();
    let body = if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    };
    // The permission overlay shows plain text: indent the excerpt instead of fencing it.
    body.lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Output of one stream of a command: its first [`MAX_COMMAND_OUTPUT_BYTES`] and total length.
#[derive(Default)]
struct Captured {
    kept: Vec<u8>,
    total: usize,
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.kept).into_owned()
    }

    fn truncated(&self) -> bool {
        self.total > self.kept.len()
    }
}

/// Read a stream to its end into `captured`, which holds what has arrived so far.
async fn capture(reader: Option<impl smol::io::AsyncRead + Unpin>, captured: Arc<Mutex<Captured>>) {
    let Some(mut reader) = reader else {
        return;
    };
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut captured = captured.lock().unwrap_or_else(|e| e.into_inner());
                captured.total += n;
                let room = MAX_COMMAND_OUTPUT_BYTES.saturating_sub(captured.kept.len());
                captured.kept.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
}

/// A running shell. Dropping it before the shell has ended (timeout, cancelled call) kills the
/// shell and, on Unix, everything it started: it leads its own process group there.
struct Shell {
    child: smol::process::Child,
    ended: bool,
}

impl Shell {
    fn spawn(command: &str, cwd: &Path) -> std::io::Result<Self> {
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.arg("/C").arg(command);
            c
        } else {
            let mut c = std::process::Command::new("sh");
            c.arg("-c").arg(command);
            c
        };
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd.current_dir(cwd);
        let child = smol::process::Command::from(cmd)
            .stdin(smol::process::Stdio::null())
            .stdout(smol::process::Stdio::piped())
            .stderr(smol::process::Stdio::piped())
            .spawn()?;
        Ok(Self {
            child,
            ended: false,
        })
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.status().await;
        self.ended = true;
        status
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        // Once the shell has been waited for, its process id may belong to something else.
        if self.ended {
            return;
        }
        #[cfg(unix)]
        if let Some(group) = rustix::process::Pid::from_raw(self.child.id().cast_signed()) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.child.kill();
    }
}

async fn run_shell(command: &str, cwd: &Path, timeout: Duration) -> ToolResult {
    let mut shell =
        Shell::spawn(command, cwd).map_err(|e| format!("Cannot start the shell: {e}"))?;
    let stdout = Arc::new(Mutex::new(Captured::default()));
    let stderr = Arc::new(Mutex::new(Captured::default()));
    let mut reading = smol::spawn(futures_util::future::join(
        capture(shell.child.stdout.take(), stdout.clone()),
        capture(shell.child.stderr.take(), stderr.clone()),
    ));

    let status = smol::future::or(async { Some(shell.wait().await) }, async {
        smol::Timer::after(timeout).await;
        None
    })
    .await;
    // After a timeout this kills the command.
    drop(shell);
    let read_all = smol::future::or(
        async {
            (&mut reading).await;
            true
        },
        async {
            smol::Timer::after(COMMAND_OUTPUT_GRACE).await;
            false
        },
    )
    .await;
    if status.is_some() && !read_all {
        // Keep emptying the pipes: closing them would break the background process.
        reading.detach();
    }

    let stdout = stdout.lock().unwrap_or_else(|e| e.into_inner());
    let stderr = stderr.lock().unwrap_or_else(|e| e.into_inner());
    let mut stderr_text = stderr.text();
    let exit_code = match &status {
        Some(Ok(status)) => status.code(),
        Some(Err(e)) => return Err(format!("Waiting for the command failed: {e}")),
        None => {
            if !stderr_text.is_empty() && !stderr_text.ends_with('\n') {
                stderr_text.push('\n');
            }
            stderr_text.push_str(&format!(
                "The command was killed after {} s.",
                timeout.as_secs()
            ));
            None
        }
    };
    Ok(json!({
        "exit_code": exit_code,
        "timed_out": status.is_none(),
        "stdout": stdout.text(),
        "stderr": stderr_text,
        "stdout_truncated": stdout.truncated(),
        "stderr_truncated": stderr.truncated(),
    }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "agentpool-local-tools-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(std::fs::canonicalize(dir).unwrap())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A server whose approver answers with `answer` and records the requests.
    fn server(
        root: &Path,
        answer: Approval,
    ) -> (LocalToolsMcpServer, Arc<Mutex<Vec<ApprovalRequest>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let approver: Approver = Arc::new(move |req| {
            log.lock().unwrap().push(req);
            Box::pin(std::future::ready(answer))
        });
        let srv = LocalToolsMcpServer::new(approver);
        srv.add_roots([root]);
        (srv, asked)
    }

    fn call(srv: &LocalToolsMcpServer, tool: &str, args: Value) -> Value {
        let params = json!({ "name": tool, "arguments": args });
        smol::block_on(srv.dispatch("tools/call", params.as_object(), None)).unwrap()
    }

    fn payload(result: &Value) -> &Value {
        assert_eq!(result["isError"], false, "tool failed: {result}");
        &result["structuredContent"]
    }

    fn error_text(result: &Value) -> String {
        assert_eq!(result["isError"], true, "tool succeeded: {result}");
        result["content"][0]["text"].as_str().unwrap().to_string()
    }

    #[test]
    fn lists_its_tools() {
        let names: Vec<String> = local_tool_definitions(true)
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "read_file",
                "list_directory",
                "write_file",
                "edit_file",
                "run_command"
            ]
        );
    }

    #[test]
    fn reads_and_lists_without_asking() {
        let dir = TempDir::new();
        std::fs::write(dir.0.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::create_dir(dir.0.join("sub")).unwrap();
        let (srv, asked) = server(&dir.0, Approval::Denied);

        let read = call(
            &srv,
            "read_file",
            json!({ "path": "a.txt", "offset": 2, "limit": 1 }),
        );
        assert_eq!(payload(&read)["content"], "two\n");
        assert_eq!(payload(&read)["total_lines"], 3);

        let listed = call(&srv, "list_directory", json!({}));
        let names: Vec<&str> = payload(&listed)["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["a.txt", "sub"]);
        assert!(asked.lock().unwrap().is_empty());
    }

    #[test]
    fn paths_outside_the_roots_are_refused() {
        let dir = TempDir::new();
        let root = dir.0.join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(dir.0.join("secret.txt"), "no").unwrap();
        let (srv, _) = server(&root, Approval::Once);

        for path in [
            "../secret.txt",
            dir.0.join("secret.txt").to_str().unwrap(),
            "/",
        ] {
            let text = error_text(&call(&srv, "read_file", json!({ "path": path })));
            assert!(
                text.contains("outside the accessible directories"),
                "{path}: {text}"
            );
        }
        let text = error_text(&call(
            &srv,
            "write_file",
            json!({ "path": "../new.txt", "content": "x" }),
        ));
        assert!(text.contains("outside"), "{text}");
        assert!(!dir.0.join("new.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_does_not_lead_out_of_the_roots() {
        let dir = TempDir::new();
        let root = dir.0.join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(dir.0.join("outside")).unwrap();
        std::fs::write(dir.0.join("outside/secret.txt"), "no").unwrap();
        std::os::unix::fs::symlink(dir.0.join("outside"), root.join("link")).unwrap();
        let (srv, _) = server(&root, Approval::Once);

        let text = error_text(&call(
            &srv,
            "read_file",
            json!({ "path": "link/secret.txt" }),
        ));
        assert!(text.contains("outside"), "{text}");
        let text = error_text(&call(
            &srv,
            "write_file",
            json!({ "path": "link/new.txt", "content": "x" }),
        ));
        assert!(text.contains("outside"), "{text}");
        assert!(!dir.0.join("outside/new.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_missing_file_does_not_lead_out_of_the_roots() {
        let dir = TempDir::new();
        let root = dir.0.join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(dir.0.join("outside")).unwrap();
        let link = |target: &Path, name: &str| {
            std::os::unix::fs::symlink(target, root.join(name)).unwrap();
        };
        link(&dir.0.join("outside/new.txt"), "absolute.txt");
        link(Path::new("../outside/new.txt"), "relative.txt");
        link(&dir.0.join("outside/missing"), "folder");
        let (srv, asked) = server(&root, Approval::Once);

        for path in ["absolute.txt", "relative.txt", "folder/new.txt"] {
            let text = error_text(&call(
                &srv,
                "write_file",
                json!({ "path": path, "content": "x" }),
            ));
            assert!(text.contains("symlink"), "{path}: {text}");
        }
        assert!(asked.lock().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(dir.0.join("outside")).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_created_while_the_question_is_open_is_not_followed() {
        for (tool, args) in [
            ("write_file", json!({ "path": "a.txt", "content": "x" })),
            (
                "edit_file",
                json!({ "path": "a.txt", "old_text": "old", "new_text": "x" }),
            ),
        ] {
            let dir = TempDir::new();
            let root = dir.0.join("root");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("a.txt"), "old").unwrap();
            let outside = dir.0.join("outside.txt");
            std::fs::write(&outside, "old").unwrap();
            let (file, target) = (root.join("a.txt"), outside.clone());
            let approver: Approver = Arc::new(move |_| {
                std::fs::remove_file(&file).unwrap();
                std::os::unix::fs::symlink(&target, &file).unwrap();
                Box::pin(std::future::ready(Approval::Once))
            });
            let srv = LocalToolsMcpServer::new(approver);
            srv.add_roots([root.as_path()]);

            let text = error_text(&call(&srv, tool, args));
            assert!(text.contains("outside"), "{tool}: {text}");
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "old");
        }
    }

    #[test]
    fn writes_ask_first_and_a_denial_changes_nothing() {
        let dir = TempDir::new();
        let (srv, asked) = server(&dir.0, Approval::Denied);
        let text = error_text(&call(
            &srv,
            "write_file",
            json!({ "path": "new.txt", "content": "hello" }),
        ));
        assert!(text.contains("denied"), "{text}");
        assert!(!dir.0.join("new.txt").exists());
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].kind, ApprovalKind::Write);
        assert!(asked[0].title.starts_with("Create "), "{}", asked[0].title);
    }

    #[test]
    fn a_question_shows_the_hidden_characters_of_a_path() {
        let dir = TempDir::new();
        let (srv, asked) = server(&dir.0, Approval::Denied);
        let args = json!({ "path": "a\u{202e}txt.sh", "content": "x" });
        call(&srv, "write_file", args);
        let asked = asked.lock().unwrap();
        let shown = r"a\u{202e}txt.sh";
        assert!(asked[0].title.ends_with(shown), "{}", asked[0].title);
        assert!(asked[0].description.contains(shown));
    }

    #[test]
    fn approved_writes_and_edits_change_the_file() {
        let dir = TempDir::new();
        let (srv, asked) = server(&dir.0, Approval::Once);
        let written = call(
            &srv,
            "write_file",
            json!({ "path": "deep/new.txt", "content": "a b a\n" }),
        );
        assert_eq!(payload(&written)["created"], true);

        let ambiguous = error_text(&call(
            &srv,
            "edit_file",
            json!({ "path": "deep/new.txt", "old_text": "a", "new_text": "c" }),
        ));
        assert!(ambiguous.contains("occurs 2 times"), "{ambiguous}");

        let edited = call(
            &srv,
            "edit_file",
            json!({ "path": "deep/new.txt", "old_text": "a", "new_text": "c", "replace_all": true }),
        );
        assert_eq!(payload(&edited)["replacements"], 2);
        assert_eq!(
            std::fs::read_to_string(dir.0.join("deep/new.txt")).unwrap(),
            "c b c\n"
        );
        // The ambiguous edit was refused before asking.
        assert_eq!(asked.lock().unwrap().len(), 2);
    }

    /// A server on `root` whose approver saves `saved` as `path` before it approves: the user
    /// edits the file while the question is open.
    fn server_saving_while_asked(
        root: &Path,
        path: PathBuf,
        saved: &'static str,
    ) -> LocalToolsMcpServer {
        let approver: Approver = Arc::new(move |_| {
            std::fs::write(&path, saved).unwrap();
            Box::pin(std::future::ready(Approval::Once))
        });
        let srv = LocalToolsMcpServer::new(approver);
        srv.add_roots([root]);
        srv
    }

    #[test]
    fn an_edit_keeps_changes_saved_while_the_question_was_open() {
        let dir = TempDir::new();
        let file = dir.0.join("a.txt");
        std::fs::write(&file, "alpha\nbeta\n").unwrap();
        let srv = server_saving_while_asked(&dir.0, file.clone(), "alpha\nbeta\nUSER LINE\n");
        let edited = call(
            &srv,
            "edit_file",
            json!({ "path": "a.txt", "old_text": "alpha", "new_text": "ALPHA" }),
        );
        assert_eq!(payload(&edited)["replacements"], 1);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "ALPHA\nbeta\nUSER LINE\n"
        );
    }

    #[test]
    fn an_edit_that_no_longer_matches_as_approved_changes_nothing() {
        for (saved, replace_all) in [
            ("gone\n", false),
            ("alpha\nalpha\n", false),
            ("alpha\nalpha\n", true),
        ] {
            let dir = TempDir::new();
            let file = dir.0.join("a.txt");
            std::fs::write(&file, "alpha\n").unwrap();
            let srv = server_saving_while_asked(&dir.0, file.clone(), saved);
            let text = error_text(&call(
                &srv,
                "edit_file",
                json!({
                    "path": "a.txt",
                    "old_text": "alpha",
                    "new_text": "ALPHA",
                    "replace_all": replace_all,
                }),
            ));
            assert!(text.contains("changed in the meantime"), "{text}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
        }
    }

    #[test]
    fn parallel_edits_of_one_file_are_all_kept() {
        const EDITS: usize = 16;
        let dir = TempDir::new();
        let file = dir.0.join("a.txt");
        let lines = |word: &str| -> String {
            (0..EDITS)
                .map(|i| format!("{word}-{i:02}\n"))
                .collect::<String>()
        };
        // Every edit has checked the file before the first one is approved.
        let barrier = Arc::new(smol::lock::Barrier::new(EDITS));
        let approver: Approver = Arc::new(move |_| {
            let barrier = barrier.clone();
            Box::pin(async move {
                barrier.wait().await;
                Approval::Once
            })
        });
        for srv in [
            LocalToolsMcpServer::new(approver),
            LocalToolsMcpServer::without_approval(),
        ] {
            srv.add_roots([dir.0.as_path()]);
            std::fs::write(&file, lines("old")).unwrap();
            let edits = (0..EDITS).map(|i| {
                let srv = srv.clone();
                async move {
                    let params = json!({
                        "name": "edit_file",
                        "arguments": {
                            "path": "a.txt",
                            "old_text": format!("old-{i:02}"),
                            "new_text": format!("new-{i:02}"),
                        }
                    });
                    srv.dispatch("tools/call", params.as_object(), None)
                        .await
                        .unwrap()
                }
            });
            for result in smol::block_on(futures_util::future::join_all(edits)) {
                assert_eq!(payload(&result)["replacements"], 1);
            }
            assert_eq!(std::fs::read_to_string(&file).unwrap(), lines("new"));
        }
    }

    #[test]
    fn always_covers_later_calls_of_the_same_kind_only() {
        let dir = TempDir::new();
        let (srv, asked) = server(&dir.0, Approval::Always);
        call(
            &srv,
            "write_file",
            json!({ "path": "a.txt", "content": "1" }),
        );
        call(
            &srv,
            "write_file",
            json!({ "path": "b.txt", "content": "2" }),
        );
        assert_eq!(asked.lock().unwrap().len(), 1);
        call(&srv, "run_command", json!({ "command": "echo hi" }));
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        assert_eq!(asked[1].kind, ApprovalKind::Command);
        let (command, cwd) = asked[1]
            .command
            .clone()
            .expect("the command travels with the request");
        assert_eq!(command, "echo hi");
        assert!(cwd.is_dir());
        assert!(asked[0].command.is_none(), "writes carry no command");
    }

    #[cfg(unix)]
    #[test]
    fn runs_commands_in_the_root_with_output_and_exit_code() {
        let dir = TempDir::new();
        std::fs::create_dir(dir.0.join("sub")).unwrap();
        let (srv, asked) = server(&dir.0, Approval::Once);
        let ran = call(
            &srv,
            "run_command",
            json!({ "command": "pwd; echo oops >&2; exit 3", "cwd": "sub" }),
        );
        let out = payload(&ran);
        assert_eq!(out["exit_code"], 3);
        assert_eq!(
            out["stdout"].as_str().unwrap().trim(),
            dir.0.join("sub").to_str().unwrap()
        );
        assert_eq!(out["stderr"], "oops\n");
        assert!(asked.lock().unwrap()[0].description.contains("exit 3"));
    }

    #[cfg(unix)]
    #[test]
    fn a_command_past_its_timeout_is_killed() {
        let dir = TempDir::new();
        let (srv, _) = server(&dir.0, Approval::Once);
        let started = std::time::Instant::now();
        let ran = call(
            &srv,
            "run_command",
            json!({ "command": "sleep 30", "timeout_secs": 1 }),
        );
        assert_eq!(payload(&ran)["timed_out"], true);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn a_command_past_its_timeout_returns_the_output_so_far() {
        let dir = TempDir::new();
        let (srv, _) = server(&dir.0, Approval::Once);
        let ran = call(
            &srv,
            "run_command",
            json!({ "command": "echo out; echo err >&2; sleep 30", "timeout_secs": 1 }),
        );
        let out = payload(&ran);
        assert_eq!(out["timed_out"], true);
        assert_eq!(out["exit_code"], Value::Null);
        assert_eq!(out["stdout"], "out\n");
        assert_eq!(out["stderr"], "err\nThe command was killed after 1 s.");
    }

    /// Creates the FIFO `alive` in `dir`. A command that opens it with `exec 3>alive` holds it
    /// until its last process has ended: the first receiver reports the start, the second
    /// the end.
    #[cfg(unix)]
    fn watch_processes(dir: &Path) -> (async_channel::Receiver<()>, async_channel::Receiver<()>) {
        let fifo = dir.join("alive");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        let (started_tx, started) = async_channel::bounded(1);
        let (ended_tx, ended) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let mut fifo = std::fs::File::open(fifo).unwrap();
            let _ = started_tx.send_blocking(());
            let _ = std::io::copy(&mut fifo, &mut std::io::sink());
            let _ = ended_tx.send_blocking(());
        });
        (started, ended)
    }

    /// Waits for `ended`; `false` if processes are still running after 10 s.
    #[cfg(unix)]
    fn all_ended(ended: &async_channel::Receiver<()>) -> bool {
        smol::block_on(smol::future::or(
            async { ended.recv().await.is_ok() },
            async {
                smol::Timer::after(Duration::from_secs(10)).await;
                false
            },
        ))
    }

    #[cfg(unix)]
    #[test]
    fn a_timeout_ends_every_process_of_the_command() {
        let dir = TempDir::new();
        let (srv, _) = server(&dir.0, Approval::Once);
        let (_, ended) = watch_processes(&dir.0);
        let ran = call(
            &srv,
            "run_command",
            json!({ "command": "exec 3>alive; sleep 30 & sleep 30 | cat", "timeout_secs": 1 }),
        );
        assert_eq!(payload(&ran)["timed_out"], true);
        assert!(all_ended(&ended), "the command is still running");
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_call_ends_every_process_of_the_command() {
        let dir = TempDir::new();
        let (srv, _) = server(&dir.0, Approval::Once);
        let (started, ended) = watch_processes(&dir.0);
        let params = json!({
            "name": "run_command",
            "arguments": { "command": "exec 3>alive; sleep 30 | cat" }
        });
        // The call is dropped as soon as the command runs.
        let result = smol::block_on(smol::future::or(
            async { Some(srv.dispatch("tools/call", params.as_object(), None).await) },
            async {
                started.recv().await.unwrap();
                None
            },
        ));
        assert_eq!(result, None);
        assert!(all_ended(&ended), "the command is still running");
    }

    #[cfg(unix)]
    #[test]
    fn a_background_process_does_not_hold_up_the_result() {
        let dir = TempDir::new();
        let (srv, _) = server(&dir.0, Approval::Once);
        let (_, ended) = watch_processes(&dir.0);
        // The background process runs until the test creates `stop` (or has failed and removed
        // the directory), then writes to its stdout.
        let ran = call(
            &srv,
            "run_command",
            json!({
                "command": "exec 3>alive; \
                    (while [ -e alive ] && ! [ -e stop ]; do sleep 0.1; done; \
                     echo late && echo ok > written) & \
                    echo shell-done",
                "timeout_secs": 20
            }),
        );
        let out = payload(&ran);
        assert_eq!(out["timed_out"], false);
        assert_eq!(out["exit_code"], 0);
        assert_eq!(out["stdout"], "shell-done\n");

        // It is still running, and its output still has a reader.
        std::fs::write(dir.0.join("stop"), "").unwrap();
        assert!(all_ended(&ended));
        assert!(dir.0.join("written").exists());
    }

    #[cfg(unix)]
    #[test]
    fn command_output_is_capped() {
        let dir = TempDir::new();
        let (srv, _) = server(&dir.0, Approval::Once);
        let ran = call(
            &srv,
            "run_command",
            json!({ "command": "head -c 200000 /dev/zero | tr '\\0' x" }),
        );
        let out = payload(&ran);
        assert_eq!(
            out["stdout"].as_str().unwrap().len(),
            MAX_COMMAND_OUTPUT_BYTES
        );
        assert_eq!(out["stdout_truncated"], true);
    }

    #[test]
    fn denied_commands_do_not_run() {
        let dir = TempDir::new();
        let (srv, _) = server(&dir.0, Approval::Denied);
        let text = error_text(&call(
            &srv,
            "run_command",
            json!({ "command": "echo x > made.txt" }),
        ));
        assert!(text.contains("denied"), "{text}");
        assert!(!dir.0.join("made.txt").exists());
    }

    #[test]
    fn without_roots_nothing_is_accessible() {
        let approver: Approver = Arc::new(|_| Box::pin(std::future::ready(Approval::Once)));
        let srv = LocalToolsMcpServer::new(approver);
        let text = error_text(&call(&srv, "list_directory", json!({})));
        assert!(text.contains("No accessible directories"), "{text}");
    }

    #[test]
    fn a_call_waiting_for_approval_reports_progress_to_the_agent() {
        let dir = TempDir::new();
        let approver: Approver = Arc::new(|_| {
            Box::pin(async {
                smol::Timer::after(Duration::from_millis(50)).await;
                Approval::Once
            })
        });
        let srv = LocalToolsMcpServer::new(approver);
        srv.add_roots([dir.0.as_path()]);
        let sent = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let log = sent.clone();
        let notifier: McpNotifier = Arc::new(move |method, params| {
            log.lock()
                .unwrap()
                .push((method.to_string(), Value::Object(params)));
        });

        let params = json!({
            "name": "write_file",
            "arguments": { "path": "a.txt", "content": "x" },
            "_meta": { "progressToken": "tok-1" }
        });
        let result =
            smol::block_on(srv.dispatch("tools/call", params.as_object(), Some(notifier.clone())))
                .unwrap();
        assert_eq!(result["isError"], false, "{result}");
        let sent_now = sent.lock().unwrap().clone();
        assert!(!sent_now.is_empty());
        let (method, params) = &sent_now[0];
        assert_eq!(method, "notifications/progress");
        assert_eq!(params["progressToken"], "tok-1");
        assert!(
            params["message"]
                .as_str()
                .unwrap()
                .starts_with("Waiting for the user's approval: Create ")
        );

        // Without a progress token, or for a call that needs no approval: nothing is sent.
        sent.lock().unwrap().clear();
        let no_token =
            json!({ "name": "write_file", "arguments": { "path": "b.txt", "content": "x" } });
        smol::block_on(srv.dispatch("tools/call", no_token.as_object(), Some(notifier.clone())))
            .unwrap();
        let read = json!({
            "name": "read_file",
            "arguments": { "path": "a.txt" },
            "_meta": { "progressToken": 7 }
        });
        smol::block_on(srv.dispatch("tools/call", read.as_object(), Some(notifier))).unwrap();
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn without_approval_writes_and_commands_run_and_say_so() {
        let dir = TempDir::new();
        let srv = LocalToolsMcpServer::without_approval();
        srv.add_roots([dir.0.as_path()]);
        assert!(!srv.asks());
        let written = call(
            &srv,
            "write_file",
            json!({ "path": "a.txt", "content": "x" }),
        );
        assert_eq!(payload(&written)["created"], true);
        assert!(dir.0.join("a.txt").exists());
        // Still confined to the roots.
        let text = error_text(&call(
            &srv,
            "write_file",
            json!({ "path": "../out.txt", "content": "x" }),
        ));
        assert!(text.contains("outside"), "{text}");

        let tools = local_tool_definitions(false);
        assert!(
            tools
                .iter()
                .all(|t| !t["description"].as_str().unwrap().contains("Asks the user"))
        );
        let init = srv.handle_initialize(None);
        assert!(
            init["instructions"]
                .as_str()
                .unwrap()
                .contains("ask for permission yourself")
        );
    }
}
