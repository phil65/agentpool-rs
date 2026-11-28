//! Typed Rust models, `v0.1` REST client, and launch-configuration resolver for the
//! **Official Model Context Protocol (MCP) Registry** (`https://registry.modelcontextprotocol.io`).
//!
//! # Features
//! - `client` *(enabled by default)*: enables [`McpRegistryClient`] powered by synchronous `ureq`
//!   (runtime-agnostic; works directly in blocking code or inside `smol::unblock` / `tokio::task::spawn_blocking`).
//!   Disable default features (`default-features = false`) for a pure `serde` models + resolver crate.
//!
//! # Example
//! ```no_run
//! use mcp_registry::{ListServersParams, McpRegistryClient, ResolveValues, resolve_server};
//!
//! let client = McpRegistryClient::new();
//! let page = client.list_servers(&ListServersParams::latest().with_search("filesystem").with_limit(10))?;
//! for entry in &page.servers {
//!     println!("{} ({})", entry.server.display_title(), entry.server.name);
//!     if let Ok(resolved) = resolve_server(&entry.server, &ResolveValues::new()) {
//!         println!("  -> {resolved:?}");
//!     }
//! }
//! # Ok::<(), mcp_registry::Error>(())
//! ```

#[cfg(feature = "client")]
pub mod client;
pub mod error;
pub mod models;
pub mod resolve;

#[cfg(feature = "client")]
pub use client::{
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_TIMEOUT, ListServersParams, McpRegistryClient,
};
pub use error::Error;
pub use models::{
    Argument, Icon, IconTheme, Input, InputFormat, InputWithVariables, KeyValueInput,
    LocalTransport, NamedArgument, OFFICIAL_META_KEY, OFFICIAL_REGISTRY_BASE_URL,
    OfficialRegistryMeta, Package, PositionalArgument, RemoteTransport, RemoteTransportKind,
    Repository, ResponseMetadata, ServerDetail, ServerListResponse, ServerResponse, ServerStatus,
};
pub use resolve::{
    ConfigField, ConfigFieldKind, ResolveValues, ResolvedServer, ServerOption,
    collect_option_fields, collect_package_fields, collect_remote_fields, package_runtime_binary,
    preferred_option, resolve_option, resolve_package, resolve_remote, resolve_server,
};
