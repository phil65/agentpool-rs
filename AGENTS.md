# Agent Guide (`agentpool-rs`)

Native desktop AI chat client built in Rust with **Rune (`rune`, `rune-kit`, `rune-theme-opencode`)**, **ACP v2 (`agent-client-protocol 5.10`)**, and **shlens (`shlens 0.3`)**.

## Workspace & Module Architecture

The workspace enforces a **compile-time boundary** between the UI-framework-agnostic core and the Rune desktop shell (`#![forbid(unsafe_code)]`), so alternative frontends (TUI, web, etc.) can plug directly into `agentpool-core`:

- **`crates/agentpool-core/`** *(zero UI-toolkit dependency, compile-time enforced)* —
  - `services/`:
    - `agent/`: ACP v2 runtime worker (`client/{mod,convert,remote,terminal_auth,tests}.rs`, generic over `ConnectTo<Client>` for stdio subprocesses, remote WebSocket/Streamable HTTP+SSE via `agent-client-protocol-http`, and in-process `Channel::duplex()` tests, concurrent multi-session `ActiveSession` map + `SessionRouting`), `smol`-based MCP-over-ACP bridge (`mcp_bridge.rs`, supporting both stdio child servers and async in-process handlers), CLI/env config & media encoding (`config.rs`), persistent agent profiles (`profiles.rs`, `Custom`/`Registry`/`Remote` + quick-connect URL auto-routing), official ACP Registry client/cache/installer (`registry.rs`), and typed events/commands (`messages.rs`).
    - `local_tools_mcp.rs`: Built-in `agentpool-local` MCP server (per-profile `local_tools` switch, MCP-over-ACP only) giving remote agents `read_file`, `list_directory`, `write_file`, `edit_file`, `run_command` on this machine, confined to the directories chosen on this machine; writes and commands go through the client permission overlay (`local_tools_approver` in `agent/client/mod.rs`) unless `local_tools_trust_agent` is set.
    - `workspace_mcp.rs`: Built-in opt-in `agentpool-workspace` MCP server (`WorkspaceMcpServer` + ephemeral loopback Streamable HTTP `WorkspaceMcpHttpServer` with Bearer auth) exposing workspace inspection/UI tools and opt-in cross-agent delegation (`ask_agent`, `cancel_agent_task`) with RAII cancel guard.
  - `thread/`: Headless state machines — `AcpThread` with O(1) per-entry & tail revision tracking (`mod.rs`, `entries.rs`), incremental `RowProjectionCache` with `prefix_version` (`rows.rs`), incremental `OutlineCache` (`outline.rs`), isolated `vt100` `TerminalBuffer` (`terminal.rs`), `SessionListState` with revision tracking (`sessions.rs`), `MessageQueue` (`queue.rs`), `PromptHistory` (`history.rs`), `@file` workspace scanner/matcher (`files.rs`), local `.agents/skills` & `.claude/skills` `SKILL.md` scanner (`skills.rs`), Markdown/JSON transcript exporter (`export.rs`), in-transcript search (`search.rs`), `DebugLog` with revision tracking (`debug_log.rs`), and `git_workspace.rs`.
  - `workspace.rs` (headless `HeadlessConnection` multi-session controller & workspace helpers), `activity.rs`, `shell.rs`, `entry_view_state.rs`, `file_preview.rs`, `events.rs`, `delegation.rs`, `usage.rs`, `completion.rs`, `settings.rs`, `persistence.rs`, `notifications.rs`, `speech.rs` (`speech` feature). Optional Cargo features (all enabled by default): `remote`, `keyring`, `registry`, `speech`.
- **`crates/excalidraw-core/`** *(standalone crate)* — Excalidraw scene parser, layout, and headless renderer (used for inline ```` ```excalidraw ```` fences and `.excalidraw` file previews).
- **`crates/mcp-registry/`** *(standalone crate)* — Typed Rust models, v0.1 REST client, and launch-config resolver for the Official MCP Registry.
- **`src/`** *(Rune desktop shell, `#![forbid(unsafe_code)]`)* —
  - `main.rs`, `state/{mod,session_state,connections,sessions,events,delegation,modals}.rs`, `worker.rs`, `secrets.rs`, `speech.rs`, `demo.rs`: App bootstrap (`mimalloc` on Linux, `set_pretty_wrap(true)`, `prewarm_system_fonts()`, `trim_c_heap_at_rest(true)`), multi-connection state & background worker bridge, keyring secrets, `cpal` voice capture & inline WAV audio playback, and seeded demo scenes (`--scene acp-v2`, `full`, `overview`, etc.).
  - `ui/`: Modular Rune views — `mod.rs` (`SplitView` with `SidebarPeek`, `Toolbar`, overlays/modals), `timeline/{mod,tools,shell,terminal}.rs` (virtualized transcript, `Markdown` with LaTeX math + search highlights, ANSI `TerminalBuffer` / `AnsiLogView`, `DiffView`), `row_height.rs` (bounded O(1) conservative lower-bound height estimator for `virtual_row_estimates`), `transcript.rs` (connect bar, subagent chrome, `FindBar`, headless tests & benchmarks), `turn_strip.rs` (session turn navigator), `composer.rs`, `sidebar.rs`, `inspector.rs` (`SegmentedControl` tabs, `Activity`, `DebugLog`, filterable `FileTree`, `GitChanges`, syntax-highlighted `CodeView`), `activity.rs`, `sketch.rs`, `overlays.rs`, `modals/{mod,picker,palette,agents,setup,settings,providers,skills}.rs`, `mcp_registry.rs`, `status_bar.rs`.

## Quick Reference Links

| Resource | Link |
| --- | --- |
| Rune Framework (`rune`, `rune-kit`, `rune-theme-opencode`) | https://github.com/anomalyco/rune |
| OpenCode Desktop on Rune (official Rune reference app) | https://github.com/anomalyco/opencode-rune |
| ACP Rust SDK (`agent-client-protocol`) | https://github.com/agentclientprotocol/rust-sdk |
| ACP Agent Registry (`registry.json`) | https://github.com/agentclientprotocol/registry |
| ACP TCK (v1/v2 conformance reference) | https://github.com/agentclientprotocol/acp-tck |
| shlens (shell command flow explainer) | https://crates.io/crates/shlens |

**Local Cargo source lookup (fastest for exact signatures):**
```bash
ls ~/.cargo/git/checkouts/rune-*/*/crates/
ls ~/.cargo/git/checkouts/rune-*/*/crates/rune-kit-core/src/
ls ~/.cargo/registry/src/index.crates.io-*/agent-client-protocol-schema-*/src/v2/
```

---

## Key Rune & Performance Rules

- **Flex wrapping vs text wrapping**: `.wrap()` is for text elements (`text(..)`, `rich(..)`, `text_input(..)`); flex containers (`row()`, `col()`) MUST use `.flex_wrap()`.
- **Stable keys for dynamic siblings**: Always attach `.key(...)` to conditionally mounted or reordered siblings to avoid `unkeyed sibling shift` identity reassignment.
- **No-op handlers**: Call `tx.live_only()` in layout, hover, pointer-move, and drag callbacks whenever state did not change so Rune skips unnecessary `view()` commits.
- **Memoization (`rune::memo`)**:
  - Match the `rune::memo` ID to the root element's `.key(...)` (avoid overwriting the inner root key).
  - Apply row modifiers like `.focus_return(...)` *inside* the `rune::memo` closure so the cached placeholder stays unmodified for Rune's `same_root_el` flattened-node reuse.
  - `SplitView` keeps collapsed side panes mounted at width 0 / opacity 0; memoize or freeze hidden panes (see `inspector.rs`) so collapsed panels do zero work on streaming tokens or keystrokes.
- **Virtualized lists (`El::virtual_rows`)**:
  - Pair `.virtual_rows(...)` with `.virtual_rows_append_only()`, `.virtual_rows_version(...)`, and `.virtual_rows_prefix_version(...)` so tail appends reconcile in O(1) rather than rescanning all keys.
  - Supply conservative **lower-bound** `.virtual_row_estimates(...)` + `.virtual_row_estimates_version(...)` (see `src/ui/row_height.rs`) so cold opens and upward scrolls don't mount dozens of large Markdown replies in one frame.
  - Use `.whole_rows()`, `.hold_landing_width()`, and `.selection_group(true).tab_index(-1).no_focus_ring()` on the transcript stack.
  - Return `false` from `.on_visible_rows(...)` unless the visible range actually changes rendered UI state.
- **`rune-kit` features**: Keep `default-features = false` in `Cargo.toml` and enable only the features we use (`syntax`, `markdown`, `mermaid`, `math`, `ansi-log`, `code-editor`, `extra-widgets`, `shell-layout`) to avoid compiling unused studio widgets.

---

## Running, Testing, Snapshots & Benchmarks

```bash
# Interactive run (dev profile optimizes core crates & frame-hot Rune crates)
cargo run

# Fast release build for local dogfooding (no debug PaintKeep self-checks)
cargo run --profile release-quick

# Headless PNG snapshots & Rune devtools (built in by default — no feature flag needed)
cargo run -- --list-scenes
cargo run -- --snap target/rune-snapshots/full.png --scene full --theme dark
cargo run -- --tree --scene full

# Full workspace checks & headless UI integration tests (`rune::Runtime`)
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p excalidraw-core --all-features --all-targets -- -D warnings
cargo test --workspace
cargo test -p excalidraw-core --all-features

# Long-chat streaming, composer typing, and cold turn-jump benchmarks
cargo test -p agentpool-rs bench_ -- --ignored --nocapture
```
