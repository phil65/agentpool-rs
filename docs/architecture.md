# Project Specification & Architecture

> **Workspace:** `agentpool-rs` (Rune desktop shell) · `agentpool-core` · `excalidraw-core` · `mcp-registry` · `model-scores` · `models-dev` · **License:** MIT
> **Stack:** Rust (Edition 2024) · Rune (`rune`, `rune-kit`, `rune-theme-opencode`) · `agent-client-protocol 5.10` (ACP v2) · `shlens 0.3`

---

## 1. High-Level Specification & Goals

`agentpool-rs` is a native desktop client built directly around the **Agent Client Protocol v2 (ACP v2)**. Rather than hardcoding provider-specific REST APIs or introducing a bespoke daemon protocol, ACP v2 is the application's native protocol boundary: any compliant ACP v2 agent (local stdio subprocesses such as `agentpool serve-acp`, `claude-agent-acp`, `codex-acp`, official ACP Registry agents, or remote WebSocket / Streamable HTTP+SSE servers) plugs in cleanly.

### Design Principles
1. **Compile-Time Headless Core / UI Separation:** All ACP v2 networking, MCP bridges, conversation/session state machines, keyring secrets, settings, persistence, and workspace helpers live in `crates/agentpool-core/` with **zero GUI toolkit dependencies** (`#![forbid(unsafe_code)]` in the desktop shell). Alternative frontends (CLI, TUI, web) build directly on `agentpool-core`.
2. **Feature-Gated Core SDK:** `agentpool-core` ships batteries-included by default (`remote`, `keyring`, `registry`, `speech`), while `--no-default-features` drops `tokio`, `reqwest`, `ureq`, `keyring`/`zbus`, and archive crates for lean stdio consumers (demonstrated by `crates/agentpool-core/examples/headless_cli.rs`).
3. **ACP v2 Native Semantics:** State transitions mirror ACP v2 directly — asynchronous `session/prompt` acceptance + `session/update` streaming, `MaybeUndefined` three-way patches, `ReplayFrom::Start` session resume, dynamic session config options, structured elicitations, execution plans, quotas, and context compaction.
4. **Standalone Reusable Workspace Crates:** `mcp-registry`, `model-scores`, `models-dev` and `excalidraw-core` live as self-contained crates with zero dependency on Rune or `agentpool-core`.

---

## 2. System Architecture

```mermaid
flowchart LR
    subgraph UI["Rune Desktop Shell (src/)"]
        Shell["ui/mod.rs\nSplitView · Sidebar · Toolbar · Inspector"]
        Timeline["ui/timeline/\nVirtualized Markdown · Math · Mermaid · Diff · ANSI"]
        Composer["ui/composer.rs + modals/\nPicker · Palette · Agents · Setup · Settings"]
        State["state/\nAppState · ConnectionState · OpenSessionState"]
        WorkerBridge["worker.rs\nsmol executor · coalescing · bounded UI inbox"]
    end

    subgraph Core["Headless Core (crates/agentpool-core/)"]
        Workspace["workspace.rs\nHeadlessConnection & helpers"]
        Thread["thread/\nAcpThread · RowProjectionCache · Outline · Terminal"]
        AcpRuntime["services/agent/\nACP v2 worker · MCP-over-ACP · Registry · Profiles"]
        McpServers["services/{workspace_mcp,local_tools_mcp}.rs\nIn-process & loopback HTTP MCP"]
    end

    subgraph Crates["Standalone Crates"]
        Excalidraw["crates/excalidraw-core/\nScene model & rough renderer"]
        McpReg["crates/mcp-registry/\nOfficial MCP Registry v0.1 SDK"]
    end

    Agent["External ACP v2 Agent\n(stdio subprocess or remote WS/HTTP)"]

    Shell --> State
    Timeline --> State
    Composer --> State
    State --> Core
    State <--> WorkerBridge
    WorkerBridge <--> AcpRuntime
    AcpRuntime <--> |"ACP v2 JSON-RPC"| Agent
    Shell --> Excalidraw
    State --> McpReg
```

### Workspace Crates & Module Layout

| Layer | Path | UI-Free? | Responsibility |
| --- | --- | :---: | --- |
| **ACP Runtime** | `crates/agentpool-core/src/services/agent/` (`client/{mod,convert,remote,terminal_auth,tests,fixture_tests}.rs`, `mcp_bridge.rs`, `config.rs`, `profiles.rs`, `registry.rs`, `messages.rs`, `auto_approve.rs`, `elicitation_validation.rs`) | Yes | Non-blocking background worker (`run_acp_worker` / `run_acp_worker_with_workspace_mcp`), transport-generic `ConnectTo<Client>` (stdio subprocesses, optional `remote` WebSocket / Streamable HTTP+SSE via `agent-client-protocol-http`, and in-process `Channel::duplex()` tests), concurrent `ActiveSession` map + `SessionRouting`, async multiplexed `smol` `McpAcpBridge`, official ACP Registry client/cache/file-locked installer, persistent agent profiles, and typed events/requests |
| **Built-In MCP Servers** | `crates/agentpool-core/src/services/{workspace_mcp,local_tools_mcp}.rs` | Yes | Opt-in `agentpool-workspace` MCP server (MCP-over-ACP or ephemeral loopback Streamable HTTP with `getrandom` Bearer auth) for workspace inspection and depth-1 `ask_agent` delegation; per-profile `agentpool-local` MCP-over-ACP server giving remote agents directory-confined file & shell tools with permission approval |
| **Headless Thread & Workspace** | `crates/agentpool-core/src/thread/`, `workspace.rs`, `events.rs`, `delegation.rs`, `activity.rs`, `shell.rs`, `secrets.rs`, `settings.rs`, `persistence.rs`, `notifications.rs`, `speech.rs` | Yes | `HeadlessConnection`, `AcpThread` with O(1) entry & tail revision tracking, incremental `RowProjectionCache` & `OutlineCache`, `vt100`-backed `TerminalBuffer`, `SessionListState`, `MessageQueue`, `PromptHistory`, `@file` scanner, local `SKILL.md` scanner, transcript search/export, `DebugLog`, `shlens` shell flow analysis, `SecretsWorker` + platform keyring, and event coalescing |
| **Excalidraw Core** | `crates/excalidraw-core/` | Yes | Excalidraw scene model, `.excalidraw` JSON format, Mermaid flowchart converter, roughjs-style path renderer, and optional `export` (SVG/PNG via `resvg`) |
| **MCP Registry SDK** | `crates/mcp-registry/` | Yes | Typed `2025-12-11` Official MCP Registry models, runtime-agnostic `v0.1` `ureq` client (optional `client` feature), and launch/template-variable resolver |
| **Model Scores** | `crates/model-scores/` | Yes | Indexes of Artificial Analysis, Elo of Design Arena and relative speed from OpenRouter's model list, lookup by ID or name, and a runtime-agnostic `ureq` client with a copy on disk (optional `client` feature). |
| **models.dev Catalog** | `crates/models-dev/` | Yes | Typed models.dev catalog (modalities, limits, prices), lookup by ID or name, and a runtime-agnostic `ureq` client with a copy on disk (optional `client` feature). |
| **Schema Form** | `crates/schema-form/` | Without the feature `rune` | A form from a JSON Schema: typed fields, defaults, state, checks and the value, and with `rune` the elements for a card or a dialog. |
| **Rune Application State & Bridge** | `src/state/{mod,session_state,connections,sessions,events,delegation,modals}.rs`, `src/worker.rs`, `src/secrets.rs`, `src/speech.rs` | No | Plain-Rust `AppState` mutated synchronously on Rune frames, `smol` background executor bridging ACP workers with chunk coalescing and a bounded UI inbox, off-thread `SecretsWorker` wiring, synchronous settings flush on exit, and `cpal` voice capture |
| **Rune UI Views** | `src/ui/` (`mod.rs`, `timeline/{mod,tools,shell,terminal}.rs`, `row_height.rs`, `transcript.rs`, `session_rail.rs`, `turn_strip.rs`, `composer.rs`, `sidebar.rs`, `inspector.rs`, `activity.rs`, `sketch.rs`, `overlays.rs`, `modals/{mod,picker,palette,agents,setup,settings,providers,skills}.rs`, `mcp_registry.rs`, `status_bar.rs`) | No | `SplitView` shell, virtualized transcript & debug log (`El::virtual_rows` with conservative lower-bound estimates), `rune-kit` Markdown + LaTeX math + native `rune-mermaid`, inline Excalidraw canvas, `shlens` hover cards, per-row memoized sidebar, Activity graph, FileTree, GitChanges, CodeView, and built-in headless `--snap` demo scenes (`src/demo.rs`) |

---

## 3. Core Runtime Flows

### Connection, Keyring Secrets & Authentication
1. Saved secrets (remote bearer tokens, secret agent/MCP env vars and headers, speech API key) live in the platform keyring via `SecretsWorker` (falling back to plain text only when no system keyring is available). UI mutations plan `SecretWrites` without blocking; the worker fills secret references into outgoing `AgentRequest`s in FIFO order.
2. On connect, the client sends `InitializeRequest(ProtocolVersion::V2)` advertising terminal auth, form/URL elicitation, skills, and MCP-over-ACP, then queries `session/options`, `auth/status`, `quota/status`, and `providers/list` when advertised.
3. If the agent requires sign-in (`ErrorCode::AuthRequired`), the UI offers `AuthMethod::Agent` (`auth/login`) or `AuthMethod::Terminal` (spawning a terminal launcher with copy-command fallback).

### One agent, several clients
`agentpool-mcp serve` puts a `Hub` around the transport of each agent (outside of the hooks and the v1 translation), so that
the app can watch and take part in its sessions over the socket of the shared server, as another ACP client. Design and choices:
[shared-sessions.md](shared-sessions.md).

### Prompting, Streaming Coalescing & Backpressure
- Submitting while idle optimistically pushes a `ThreadEntry::User` and sends `session/prompt`; `PromptAccepted { message_id }` and live `user_message` echoes reconcile without duplication.
- Submitting while busy enqueues in `MessageQueue` (auto-dispatch on `Idle`, or cancel-then-steer immediately).
- In `src/worker.rs`, each connection forwarder drains up to 64 ready `AgentEvent`s per wake, runs `coalesce_agent_events` to merge consecutive text/thought/terminal chunks for the same `(session_id, id)`, and sends them across a bounded UI inbox (`UI_INBOX_CAPACITY = 256`) before waking Rune.

### Rendering & Invalidation Performance
- **Virtualized lists (`El::virtual_rows`):** The main transcript (`src/ui/timeline/`), Activity graph (`src/ui/activity.rs`), and ACP Debug Log (`src/ui/inspector.rs`) mount only rows in the visible viewport. The transcript pairs `.virtual_rows_append_only()` with `RowProjectionCache::prefix_version` and O(1) lower-bound height estimates (`src/ui/row_height.rs`) so tail appends reconcile in O(1) and cold jumps stay fast.
- **Scoped memoization (`rune::memo`):** Settled transcript rows, the sidebar (outer + per-row), status bar, session rail, turn strip, and collapsed inspector pane are memoized so streaming tokens and keystrokes avoid rebuilding untouched subtrees.

---

## 4. Testing Strategy

1. **Headless Core & Protocol Tests (`crates/agentpool-core/`):**
   - Unit tests for `AcpThread`, `RowProjectionCache`, `OutlineCache`, `TerminalBuffer`, `HeadlessConnection`, `coalesce_agent_events`, delegation turn extraction, `SecretsWorker`, `McpAcpBridge`, `LocalToolsMcpServer`, `WorkspaceMcpServer`, and ACP Registry binary install/pruning.
   - In-process ACP v2 integration tests (`client/tests.rs`) and recorded real-agent fixture replays (`client/fixture_tests.rs`) over `Channel::duplex()`, plus loopback WebSocket & Streamable HTTP tests under the `remote` feature.
   - Verified both with default features and `--no-default-features` (including `examples/headless_cli.rs`).
2. **Standalone Crate Tests (`crates/excalidraw-core/`, `crates/mcp-registry/`):**
   - Geometry, bindings, operations, Mermaid conversion, rough rendering, and SVG/PNG export (`--all-features`) for `excalidraw-core`.
   - Schema parsing, template resolution, and loopback HTTP client tests for `mcp-registry` (plus `--no-default-features` models-only build).
3. **Headless Rune UI Tests & Benchmarks (`src/`):**
   - Drives `AppState` through `rune::Runtime` across interactive flows (scroll containers, modals, sidebar filters, delegation, composer completion, turn navigators, Excalidraw fences) and renders all 34 built-in `demo::SCENES` at desktop (`1320x860`) and narrow (`820x620`) viewports.
   - Long-chat streaming, typing, and turn-jump benchmarks (`cargo test -p agentpool-rs bench_ -- --ignored --nocapture`).

---

## 5. Further Documentation

- [ACP v2 Protocol Coverage Matrix](acp-v2-status.md)
- [The server's sessions in the app](shared-sessions.md)
- [Roadmap & Planned Features](roadmap.md)
- User documentation site (`docs/site/`): <https://phil65.github.io/agentpool-rs/>
