//! Error types for MCP Registry API calls and server configuration resolution.

use std::fmt;

/// Errors returned by [`crate::McpRegistryClient`] and configuration resolution helpers.
#[derive(Debug)]
pub enum Error {
    /// Server or version was not found in the registry (HTTP 404).
    NotFound(String),
    /// HTTP transport or non-success status error.
    Http(String),
    /// Response body exceeded the configured safety byte limit.
    ResponseTooLarge { max_bytes: usize },
    /// Failed to serialize or deserialize JSON.
    Json(serde_json::Error),
    /// Filesystem I/O error (e.g., when reading/writing local cache).
    Io(std::io::Error),
    /// A server entry has no supported package or remote transport.
    UnsupportedTransport(String),
    /// One or more required environment variables, headers, arguments, or URL variables are missing.
    MissingRequiredInputs(Vec<String>),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(target) => write!(f, "MCP registry entry not found: {target}"),
            Self::Http(msg) => write!(f, "MCP registry HTTP error: {msg}"),
            Self::ResponseTooLarge { max_bytes } => {
                write!(f, "MCP registry response exceeded {max_bytes} byte limit")
            }
            Self::Json(err) => write!(f, "MCP registry JSON error: {err}"),
            Self::Io(err) => write!(f, "MCP registry I/O error: {err}"),
            Self::UnsupportedTransport(msg) => write!(f, "Unsupported MCP transport: {msg}"),
            Self::MissingRequiredInputs(keys) => {
                write!(f, "Missing required MCP inputs: {}", keys.join(", "))
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}
