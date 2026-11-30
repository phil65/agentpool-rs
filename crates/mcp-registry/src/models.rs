//! Typed data models for the Official MCP Registry (`v0.1` API and `2025-12-11` server schema).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Default base URL of the Official Model Context Protocol Registry.
pub const OFFICIAL_REGISTRY_BASE_URL: &str = "https://registry.modelcontextprotocol.io";

/// Standard `_meta` namespace key populated by the Official MCP Registry.
pub const OFFICIAL_META_KEY: &str = "io.modelcontextprotocol.registry/official";

/// Paginated response returned by `GET /v0.1/servers` and `GET /v0.1/servers/{name}/versions`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerListResponse {
    #[serde(default)]
    pub servers: Vec<ServerResponse>,
    #[serde(default)]
    pub metadata: ResponseMetadata,
}

/// Pagination metadata returned alongside server lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseMetadata {
    #[serde(
        rename = "nextCursor",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
}

/// Envelope returned for each server entry by the `v0.1` MCP Registry API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerResponse {
    pub server: ServerDetail,
    #[serde(rename = "_meta", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, serde_json::Value>,
}

impl ServerResponse {
    /// Parse the official registry metadata block (`_meta["io.modelcontextprotocol.registry/official"]`), if present.
    pub fn official_meta(&self) -> Option<OfficialRegistryMeta> {
        let val = self.meta.get(OFFICIAL_META_KEY)?;
        serde_json::from_value(val.clone()).ok()
    }

    /// Returns `true` when official metadata reports `status == "active"` (or when status is omitted).
    pub fn is_active(&self) -> bool {
        match self.official_meta().and_then(|m| m.status) {
            Some(ServerStatus::Active) | None => true,
            Some(_) => false,
        }
    }

    /// Returns `true` when official metadata marks this release as the latest version.
    pub fn is_latest(&self) -> bool {
        self.official_meta().is_some_and(|m| m.is_latest)
    }
}

/// Lifecycle status reported under `_meta["io.modelcontextprotocol.registry/official"]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerStatus {
    Active,
    Deprecated,
    Deleted,
    #[serde(untagged)]
    Other(String),
}

/// Official registry metadata attached to a [`ServerResponse`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficialRegistryMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ServerStatus>,
    #[serde(
        rename = "statusChangedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub status_changed_at: Option<String>,
    #[serde(
        rename = "publishedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub published_at: Option<String>,
    #[serde(rename = "updatedAt", default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(rename = "isLatest", default)]
    pub is_latest: bool,
}

/// Full MCP server specification conforming to `server.schema.json` (`2025-12-11`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerDetail {
    #[serde(rename = "$schema", default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Unique reverse-DNS identifier (e.g., `io.github.user/weather`).
    pub name: String,
    /// Optional human-readable display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Short human-readable summary of the server.
    #[serde(default)]
    pub description: String,
    /// Semantic version string of this release.
    #[serde(default)]
    pub version: String,
    #[serde(
        rename = "websiteUrl",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub website_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<Repository>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icons: Vec<Icon>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<Package>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remotes: Vec<RemoteTransport>,
    #[serde(rename = "_meta", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, serde_json::Value>,
}

impl ServerDetail {
    /// Best human-readable display name (`title` when non-empty, otherwise the short suffix of `name`).
    pub fn display_title(&self) -> &str {
        if let Some(title) = self.title.as_deref().map(str::trim)
            && !title.is_empty()
        {
            return title;
        }
        self.name
            .rsplit_once('/')
            .map(|(_, short)| short)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.name)
    }

    /// Best external URL for documentation or source code (`websiteUrl`, falling back to `repository.url`).
    pub fn primary_url(&self) -> Option<&str> {
        self.website_url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .or_else(|| {
                self.repository
                    .as_ref()
                    .and_then(|r| r.url.as_deref())
                    .filter(|u| !u.trim().is_empty())
            })
    }

    /// Pick the best icon matching the requested theme (`dark` vs `light`), falling back to theme-agnostic icons.
    pub fn preferred_icon(&self, dark_theme: bool) -> Option<&Icon> {
        let wanted = if dark_theme {
            IconTheme::Dark
        } else {
            IconTheme::Light
        };
        self.icons
            .iter()
            .find(|i| i.theme.as_ref() == Some(&wanted))
            .or_else(|| self.icons.iter().find(|i| i.theme.is_none()))
            .or_else(|| self.icons.first())
    }

    /// Compact transport / package registry badges for UI listings (deduplicated, preserving order).
    pub fn transport_badges(&self) -> Vec<String> {
        let mut out = Vec::new();
        for pkg in &self.packages {
            let label = pkg.registry_type.trim();
            if !label.is_empty() && !out.iter().any(|x| x == label) {
                out.push(label.to_string());
            }
        }
        for remote in &self.remotes {
            let label = remote.transport_type.as_str();
            if !out.iter().any(|x| x == label) {
                out.push(label.to_string());
            }
        }
        out
    }

    /// Case-insensitive local substring filter across name, title, description, and repository URL.
    pub fn matches_query(&self, query: &str) -> bool {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return true;
        }
        self.name.to_ascii_lowercase().contains(&needle)
            || self
                .title
                .as_deref()
                .is_some_and(|t| t.to_ascii_lowercase().contains(&needle))
            || self.description.to_ascii_lowercase().contains(&needle)
            || self
                .repository
                .as_ref()
                .and_then(|r| r.url.as_deref())
                .is_some_and(|u| u.to_ascii_lowercase().contains(&needle))
    }
}

/// Source code repository metadata for an MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repository {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subfolder: Option<String>,
}

/// Theme hint on an [`Icon`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IconTheme {
    Light,
    Dark,
    #[serde(untagged)]
    Other(String),
}

/// Optional server icon descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Icon {
    pub src: String,
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sizes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<IconTheme>,
}

/// Value format hint on an [`Input`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputFormat {
    #[default]
    String,
    Number,
    Boolean,
    Filepath,
    #[serde(untagged)]
    Other(String),
}

/// Schema for a user-configurable input value (env var, header, argument, or URL variable).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Input {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "isRequired", default)]
    pub is_required: bool,
    #[serde(default)]
    pub format: InputFormat,
    /// Fixed or templated value (may reference `{variable}` keys).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(rename = "isSecret", default)]
    pub is_secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

/// An [`Input`] that can reference nested `{variable}` placeholders in its `value`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputWithVariables {
    #[serde(flatten)]
    pub input: Input,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, Input>,
}

/// Named key/value input used for package environment variables and HTTP headers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyValueInput {
    pub name: String,
    #[serde(flatten)]
    pub spec: InputWithVariables,
}

/// Command-line argument definition for package runtimes or server entrypoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Argument {
    Positional(PositionalArgument),
    Named(NamedArgument),
}

/// A positional command-line argument inserted verbatim.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionalArgument {
    #[serde(rename = "valueHint", default, skip_serializing_if = "Option::is_none")]
    pub value_hint: Option<String>,
    #[serde(rename = "isRepeated", default)]
    pub is_repeated: bool,
    #[serde(flatten)]
    pub spec: InputWithVariables,
}

/// A named `--flag` command-line argument.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedArgument {
    pub name: String,
    #[serde(rename = "isRepeated", default)]
    pub is_repeated: bool,
    #[serde(flatten)]
    pub spec: InputWithVariables,
}

/// Transport protocol declared on a locally installed [`Package`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum LocalTransport {
    #[serde(rename = "stdio")]
    Stdio,
    #[serde(rename = "streamable-http")]
    StreamableHttp {
        #[serde(default)]
        url: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        headers: Vec<KeyValueInput>,
    },
    #[serde(rename = "sse")]
    Sse {
        #[serde(default)]
        url: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        headers: Vec<KeyValueInput>,
    },
    #[serde(other)]
    Unknown,
}

/// Transport type discriminator for [`RemoteTransport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteTransportKind {
    #[serde(rename = "streamable-http")]
    StreamableHttp,
    #[serde(rename = "sse")]
    Sse,
    #[serde(untagged)]
    Other(String),
}

impl RemoteTransportKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::StreamableHttp => "streamable-http",
            Self::Sse => "sse",
            Self::Other(s) => s.as_str(),
        }
    }
}

/// Remote MCP endpoint advertised directly by a server entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTransport {
    #[serde(rename = "type")]
    pub transport_type: RemoteTransportKind,
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<KeyValueInput>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, Input>,
}

/// Installable package distribution (npm, pypi, oci, nuget, mcpb, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    #[serde(rename = "registryType")]
    pub registry_type: String,
    #[serde(
        rename = "registryBaseUrl",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub registry_base_url: Option<String>,
    pub identifier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(
        rename = "fileSha256",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub file_sha256: Option<String>,
    #[serde(
        rename = "runtimeHint",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub runtime_hint: Option<String>,
    pub transport: LocalTransport,
    #[serde(
        rename = "runtimeArguments",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub runtime_arguments: Vec<Argument>,
    #[serde(
        rename = "packageArguments",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub package_arguments: Vec<Argument>,
    #[serde(
        rename = "environmentVariables",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub environment_variables: Vec<KeyValueInput>,
}
