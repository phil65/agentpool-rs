//! Launch configuration and attachment helpers for ACP v2 agents.

use std::path::{Path, PathBuf};

use agent_client_protocol::v2::schema::{
    ContentBlock, EmbeddedResource, EmbeddedResourceResource, ResourceLink, TextResourceContents,
};

/// Maximum file size (256 KiB) to embed inline as UTF-8 text when the agent
/// supports `embedded_context`. Larger or binary files are sent as `ResourceLink`.
const MAX_EMBEDDED_TEXT_BYTES: usize = 256 * 1024;

/// Initial launch configuration resolved from CLI arguments and environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpLaunchConfig {
    /// Optional agent command string (e.g. `"agentpool serve-acp"` or `"claude-code-acp"`).
    /// When `Some`, the UI connects automatically on startup.
    pub agent_command: Option<String>,
    /// Working directory passed to ACP v2 `session/new`.
    pub cwd: PathBuf,
}

impl AcpLaunchConfig {
    /// Resolve launch configuration from process CLI args and `ACP_AGENT` env var.
    ///
    /// Supported forms:
    /// - `--agent "<cmd>"` or `-a "<cmd>"`
    /// - `--cwd <dir>`
    /// - `-- <cmd> [args...]`
    /// - `ACP_AGENT="<cmd>"` environment variable (fallback)
    pub fn from_env() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let env_agent = std::env::var("ACP_AGENT").ok();
        let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::parse(&args, env_agent.as_deref(), default_cwd)
    }

    pub fn parse(args: &[String], env_agent: Option<&str>, default_cwd: PathBuf) -> Self {
        let mut agent_command: Option<String> = None;
        let mut cwd = default_cwd;
        let mut i = 0;

        while i < args.len() {
            match args[i].as_str() {
                "--agent" | "-a" => {
                    if let Some(val) = args.get(i + 1) {
                        agent_command = Some(val.clone());
                        i += 2;
                        continue;
                    }
                }
                "--cwd" => {
                    if let Some(val) = args.get(i + 1) {
                        cwd = PathBuf::from(val);
                        i += 2;
                        continue;
                    }
                }
                "--" => {
                    let rest = &args[i + 1..];
                    if !rest.is_empty() {
                        agent_command = Some(shell_join(rest));
                    }
                    break;
                }
                _ => {}
            }
            i += 1;
        }

        if agent_command.is_none() {
            agent_command = env_agent
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }

        Self { agent_command, cwd }
    }
}

fn shell_join(parts: &[String]) -> String {
    parts
        .iter()
        .map(|part| {
            if part.is_empty() || part.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("\"{}\"", part.replace('"', "\\\""))
            } else {
                part.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Guess a MIME type from a file extension.
pub fn guess_mime_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("rs") => "text/x-rust",
        Some("py") => "text/x-python",
        Some("js") | Some("mjs") => "text/javascript",
        Some("ts") | Some("tsx") => "text/typescript",
        Some("md") => "text/markdown",
        Some("txt") => "text/plain",
        Some("toml") => "application/toml",
        Some("yaml") | Some("yml") => "application/yaml",
        Some("json") => "application/json",
        Some("csv") => "text/csv",
        Some("html") | Some("htm") => "text/html",
        Some("css") => "text/css",
        Some("pdf") => "application/pdf",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    }
}

/// Convert a local file path into an ACP v2 [`ContentBlock`].
///
/// When `embedded_context` is supported by the agent and the file is small UTF-8
/// text, embeds its contents directly; otherwise sends a `ResourceLink` (which
/// all ACP agents are required to support).
pub fn file_to_content_block(path: &Path, embedded_context: bool) -> ContentBlock {
    let abs_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let uri = format!("file://{}", abs_path.display());
    let mime_type = guess_mime_type(&abs_path);
    let name = abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();

    if embedded_context
        && let Ok(bytes) = std::fs::read(&abs_path)
        && bytes.len() <= MAX_EMBEDDED_TEXT_BYTES
        && let Ok(text) = String::from_utf8(bytes)
    {
        return ContentBlock::Resource(EmbeddedResource::new(
            EmbeddedResourceResource::TextResourceContents(
                TextResourceContents::new(text, uri).mime_type(mime_type.to_string()),
            ),
        ));
    }

    ContentBlock::ResourceLink(ResourceLink::new(name, uri).mime_type(mime_type.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_agent_flag_and_cwd() {
        let args: Vec<String> = ["--agent", "agentpool serve-acp", "--cwd", "/tmp/proj"]
            .into_iter()
            .map(String::from)
            .collect();
        let cfg = AcpLaunchConfig::parse(&args, Some("fallback"), PathBuf::from("/default"));
        assert_eq!(cfg.agent_command.as_deref(), Some("agentpool serve-acp"));
        assert_eq!(cfg.cwd, PathBuf::from("/tmp/proj"));
    }

    #[test]
    fn test_parse_double_dash_args() {
        let args: Vec<String> = ["--", "uvx", "agentpool", "serve-acp"]
            .into_iter()
            .map(String::from)
            .collect();
        let cfg = AcpLaunchConfig::parse(&args, None, PathBuf::from("/default"));
        assert_eq!(cfg.agent_command.as_deref(), Some("uvx agentpool serve-acp"));
    }

    #[test]
    fn test_parse_env_fallback() {
        let cfg = AcpLaunchConfig::parse(&[], Some("claude-code-acp"), PathBuf::from("/default"));
        assert_eq!(cfg.agent_command.as_deref(), Some("claude-code-acp"));
        assert_eq!(cfg.cwd, PathBuf::from("/default"));
    }
}
