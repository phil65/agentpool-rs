//! Synchronous `ureq`-based REST client for the Official MCP Registry `v0.1` API.
//!
//! Designed to be runtime-agnostic: call directly in blocking code or wrap in `smol::unblock` /
//! `tokio::task::spawn_blocking`.

use std::io::Read as _;
use std::time::Duration;

use crate::error::Error;
use crate::models::{OFFICIAL_REGISTRY_BASE_URL, ServerListResponse, ServerResponse};

/// Default HTTP request timeout (20 seconds).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum response body size read from the registry API (16 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Query parameters for `GET /v0.1/servers`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListServersParams {
    /// Case-insensitive substring search query across server names.
    pub search: Option<String>,
    /// Maximum number of server entries per page.
    pub limit: Option<u32>,
    /// Opaque pagination cursor from [`crate::ResponseMetadata::next_cursor`].
    pub cursor: Option<String>,
    /// Version filter (e.g., `Some("latest".into())` to return only the latest release per server).
    pub version: Option<String>,
    /// RFC 3339 timestamp filter for incremental sync (`updated_since`).
    pub updated_since: Option<String>,
}

impl ListServersParams {
    /// Convenience constructor querying only the latest version of each server.
    pub fn latest() -> Self {
        Self {
            version: Some("latest".to_string()),
            ..Self::default()
        }
    }

    pub fn with_search(mut self, search: impl Into<String>) -> Self {
        let s = search.into();
        let trimmed = s.trim();
        self.search = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self
    }

    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        let c = cursor.into();
        self.cursor = (!c.is_empty()).then_some(c);
        self
    }

    pub fn with_updated_since(mut self, rfc3339: impl Into<String>) -> Self {
        let ts = rfc3339.into();
        self.updated_since = (!ts.is_empty()).then_some(ts);
        self
    }
}

/// REST client for the Official MCP Registry (`v0.1`) or any spec-compatible sub-registry.
#[derive(Debug, Clone)]
pub struct McpRegistryClient {
    base_url: String,
    agent: ureq::Agent,
    max_response_bytes: usize,
}

impl Default for McpRegistryClient {
    fn default() -> Self {
        Self::new()
    }
}

impl McpRegistryClient {
    /// Create a client targeting the official MCP Registry (`https://registry.modelcontextprotocol.io`).
    pub fn new() -> Self {
        Self::with_base_url(OFFICIAL_REGISTRY_BASE_URL)
    }

    /// Create a client targeting a custom or private MCP Registry base URL.
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(DEFAULT_TIMEOUT))
            .http_status_as_error(false)
            .build();
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            agent: config.into(),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }

    /// Override the global HTTP timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build();
        self.agent = config.into();
        self
    }

    /// Override the maximum response body byte limit.
    pub fn with_max_response_bytes(mut self, max_bytes: usize) -> Self {
        self.max_response_bytes = max_bytes;
        self
    }

    /// Configured base URL (without trailing slash).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// List or search servers (`GET /v0.1/servers`).
    pub fn list_servers(&self, params: &ListServersParams) -> Result<ServerListResponse, Error> {
        let mut query_parts = Vec::new();
        if let Some(search) = params
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            query_parts.push(format!("search={}", percent_encode(search)));
        }
        if let Some(limit) = params.limit {
            query_parts.push(format!("limit={limit}"));
        }
        if let Some(cursor) = params.cursor.as_deref().filter(|s| !s.is_empty()) {
            query_parts.push(format!("cursor={}", percent_encode(cursor)));
        }
        if let Some(version) = params.version.as_deref().filter(|s| !s.is_empty()) {
            query_parts.push(format!("version={}", percent_encode(version)));
        }
        if let Some(updated_since) = params.updated_since.as_deref().filter(|s| !s.is_empty()) {
            query_parts.push(format!("updated_since={}", percent_encode(updated_since)));
        }

        let url = if query_parts.is_empty() {
            format!("{}/v0.1/servers", self.base_url)
        } else {
            format!("{}/v0.1/servers?{}", self.base_url, query_parts.join("&"))
        };

        self.get_json(&url, "servers")
    }

    /// List all published versions of a server (`GET /v0.1/servers/{serverName}/versions`).
    pub fn list_versions(&self, server_name: &str) -> Result<ServerListResponse, Error> {
        let encoded = percent_encode(server_name);
        let url = format!("{}/v0.1/servers/{encoded}/versions", self.base_url);
        self.get_json(&url, server_name)
    }

    /// Fetch a specific version of a server (`GET /v0.1/servers/{serverName}/versions/{version}`).
    ///
    /// Pass `"latest"` as `version` (or use [`Self::get_latest`]) to fetch the newest release.
    pub fn get_version(&self, server_name: &str, version: &str) -> Result<ServerResponse, Error> {
        let encoded_name = percent_encode(server_name);
        let encoded_ver = percent_encode(version);
        let url = format!(
            "{}/v0.1/servers/{encoded_name}/versions/{encoded_ver}",
            self.base_url
        );
        self.get_json(&url, &format!("{server_name}@{version}"))
    }

    /// Fetch the latest version of a server (`GET /v0.1/servers/{serverName}/versions/latest`).
    pub fn get_latest(&self, server_name: &str) -> Result<ServerResponse, Error> {
        self.get_version(server_name, "latest")
    }

    fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        target_label: &str,
    ) -> Result<T, Error> {
        let mut response = self
            .agent
            .get(url)
            .header("Accept", "application/json")
            .header(
                "User-Agent",
                concat!("mcp-registry-rs/", env!("CARGO_PKG_VERSION")),
            )
            .call()
            .map_err(|err| Error::Http(format!("GET {url} failed: {err}")))?;

        let status = response.status().as_u16();
        if status == 404 {
            return Err(Error::NotFound(target_label.to_string()));
        }
        if !(200..300).contains(&status) {
            return Err(Error::Http(format!("GET {url} returned HTTP {status}")));
        }

        let limit = self.max_response_bytes;
        let mut body = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take((limit + 1) as u64)
            .read_to_end(&mut body)?;

        if body.len() > limit {
            return Err(Error::ResponseTooLarge { max_bytes: limit });
        }

        Ok(serde_json::from_slice(&body)?)
    }
}

/// RFC 3986 unreserved-safe percent encoder for path segments and query parameter values.
pub(crate) fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}
