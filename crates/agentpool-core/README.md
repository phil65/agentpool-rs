# `agentpool-core`

UI-framework-agnostic headless engine for **ACP v2 (Agent Client Protocol)** clients, extracted from [agentpool-rs](https://github.com/phil65/agentpool-rs) with **zero GUI dependencies**.

Any frontend (desktop GUI, TUI, CLI, web, or automation harness) can build on `agentpool-core` to talk to local stdio ACP v2 agents, official ACP Registry agents, or remote WebSocket / Streamable HTTP+SSE agents.

## What's Included

- **ACP v2 Worker (`services::agent`):** non-blocking `smol`-native runtime (`run_acp_worker`, `run_acp_worker_with_workspace_mcp`), concurrent multi-session `ActiveSession` map, `McpAcpBridge` (`mcp/message` tunneling), terminal auth launcher, persistent agent profiles (`agents.json`), and official ACP Registry client/installer.
- **Headless Multi-Session Controller (`workspace::HeadlessConnection`):** drop-in state machine owning connection status, capabilities, session catalog, concurrent `AcpThread`s, debug log, and stderr tail.
- **Thread & Session State Machines (`thread`):** `AcpThread` with O(1) revision tracking, incremental `RowProjectionCache` and `OutlineCache`, isolated `vt100` `TerminalBuffer`, `SessionListState`, `MessageQueue`, `PromptHistory`, `@file` scanner, local `SKILL.md` scanner, transcript search/export, `DebugLog`, and git workspace snapshots.
- **Built-In MCP Servers (`services::{workspace_mcp, local_tools_mcp}`):** opt-in workspace inspection & depth-1 cross-agent delegation (`ask_agent`), plus directory-confined local file/shell tools for remote agents.
- **Platform Keyring & Persistence (`secrets`, `settings`, `persistence`):** non-blocking `SecretsWorker` backed by OS credential stores, atomic JSON persistence, desktop notifications, and `shlens` shell command flow explanations.

## Cargo Features

All optional features are enabled by default for batteries-included usage. Disable defaults (`default-features = false`) for a minimal pure-`smol` stdio ACP v2 client with zero `tokio`, `reqwest`, `ureq`, `keyring`/`zbus`, or archive crates:

| Feature | Default | Enables |
| --- | :---: | --- |
| `remote` | Yes | Remote WebSocket & Streamable HTTP+SSE ACP v2 transport (`agent-client-protocol-http`, `reqwest`, `tokio`) |
| `keyring` | Yes | System credential store integration (`keyring` — macOS Keychain, Windows Credential Manager, Linux Secret Service) |
| `registry` | Yes | Official ACP Agent Registry client, icon cache, and SHA-256 verified binary installer (`ureq`, `flate2`, `tar`, `zip`, `sha2`) |
| `speech` | Yes | WAV encoding and OpenAI-compatible speech-to-text transcription (`ureq`) |

## Example

Run the bundled minimal CLI with `--no-default-features`:

```bash
cargo run -p agentpool-core --no-default-features --example headless_cli -- \
  "agentpool serve-acp" "Summarize the files in this directory"
```

## License

MIT
