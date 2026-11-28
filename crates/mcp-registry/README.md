# `mcp-registry`

Typed Rust models, `v0.1` REST client, and launch-configuration resolver for the **Official Model Context Protocol (MCP) Registry** (`https://registry.modelcontextprotocol.io`).

## Features

- **Authoritative `2025-12-11` Schema Models** (`ServerDetail`, `Package`, `RemoteTransport`, `LocalTransport`, `Argument`, `KeyValueInput`, `Input`, `Icon`, `Repository`, `OfficialRegistryMeta`) with forward-compatible handling of unknown enums/transports.
- **Runtime-Agnostic `v0.1` REST Client** (`client` feature, enabled by default) backed by `ureq` with RFC 3986 path/query percent-encoding (`io.github.user/server` → `io.github.user%2Fserver`), cursor pagination, and bounded 16 MiB response reads. Disable default features (`default-features = false`) for models + resolver only.
- **Launch Config & Template Resolver** (`resolve_server`, `collect_option_fields`): derives runnable `Stdio` commands (`npx`, `uvx`, `docker`, `dnx`, or `runtimeHint`) and `Http`/`Sse` endpoints, expands `{curly_braces}` template variables across URLs, headers, env vars, and arguments, and reports missing required inputs.

## Quick Start

```rust
use mcp_registry::{ListServersParams, McpRegistryClient, ResolveValues, resolve_server};

fn main() -> Result<(), mcp_registry::Error> {
    let client = McpRegistryClient::new();
    let page = client.list_servers(
        &ListServersParams::latest()
            .with_search("filesystem")
            .with_limit(10),
    )?;

    for entry in &page.servers {
        println!("{} v{}", entry.server.display_title(), entry.server.version);
        if let Ok(resolved) = resolve_server(&entry.server, &ResolveValues::new()) {
            println!("  {resolved:?}");
        }
    }
    Ok(())
}
```

## License

MIT
