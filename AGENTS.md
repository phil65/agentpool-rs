# Agent Guide (`agentpool-rs`)

Native desktop AI chat client built in Rust with **Rune (`rune`, `rune-kit`, `rune-theme-opencode`)**, **ACP v2 (`agent-client-protocol 5.10`)**, and **shlens (`shlens 0.3`)**.

## Workspace & Module Architecture

The workspace enforces a **compile-time boundary** between the UI-framework-agnostic core and the Rune desktop shell (`#![forbid(unsafe_code)]`), so alternative frontends (TUI, web, etc.) can plug directly into `agentpool-core`:

- **`crates/agentpool-core/`** *(zero UI-toolkit dependency, compile-time enforced)* —
  - `services/`:
    - `agent/`: ACP v2 runtime worker (`client/{mod,convert,remote,terminal_auth,tests}.rs`, with ACP v1 agents translated to v2 on the transport in `client/v1_compat/` and the user's hooks around that in `client/hooked/`, whose `permissions.rs` then allows what `"permissions": "allow"` in `agents.json` says, and around both `client/hub/`, where other ACP clients join one connection (`docs/shared-sessions.md`), generic over `ConnectTo<Client>` for stdio subprocesses, remote WebSocket/Streamable HTTP+SSE via `agent-client-protocol-http`, and in-process `Channel::duplex()` tests, concurrent multi-session `ActiveSession` map + `SessionRouting`), `smol`-based MCP-over-ACP bridge (`mcp_bridge.rs`, supporting both stdio child servers and async in-process handlers), CLI/env config & media encoding (`config.rs`), persistent agent profiles (`profiles.rs`, `Custom`/`Registry`/`Remote` + quick-connect URL auto-routing), official ACP Registry client/cache/installer (`registry.rs`), and typed events/commands (`messages.rs`).
    - `local_tools_mcp.rs`: Built-in `agentpool-local` MCP server (per-profile `local_tools` switch, MCP-over-ACP only) giving remote agents `read_file`, `list_directory`, `write_file`, `edit_file`, `run_command` on this machine, confined to the directories chosen on this machine; writes and commands go through the client permission overlay (`local_tools_approver` in `agent/client/mod.rs`) unless `local_tools_trust_agent` is set.
    - `workspace_mcp.rs`: Built-in opt-in `agentpool-workspace` MCP server (`WorkspaceMcpServer` + ephemeral loopback Streamable HTTP `WorkspaceMcpHttpServer` with Bearer auth) exposing workspace inspection/UI tools and opt-in cross-agent delegation (`ask_agent`, `cancel_agent_task`) with RAII cancel guard.
  - `thread/`: Headless state machines — `AcpThread` with O(1) per-entry & tail revision tracking (`mod.rs`, `entries.rs`), incremental `RowProjectionCache` with `prefix_version` (`rows.rs`), incremental `OutlineCache` (`outline.rs`), isolated `vt100` `TerminalBuffer` (`terminal.rs`), `SessionListState` with revision tracking (`sessions.rs`), `MessageQueue` (`queue.rs`), `PromptHistory` (`history.rs`), `@file` workspace scanner/matcher (`files.rs`), local `.agents/skills` & `.claude/skills` `SKILL.md` scanner (`skills.rs`), Markdown/JSON transcript exporter (`export.rs`), in-transcript search (`search.rs`), `DebugLog` with revision tracking (`debug_log.rs`), and `git_workspace.rs`.
  - `hooks/`: the engine of the user's hooks (`hooks.json`: jq filter, command or saved program, answer), which knows nothing of ACP. `HookSetup` carries the optional `ProgramRunner` from the host, so core has no script engine dependency. `jq.rs` runs filters with a limit on time and stack, `recent.rs` keeps the last messages to try filters on. The docs' examples (`docs/site/hooks.md`) are tested in `mod.rs`. `process.rs`: shell commands that end with all they have started, for hooks and local tools.
  - `workspace.rs` (headless `HeadlessConnection` multi-session controller & workspace helpers), `activity.rs`, `shell.rs`, `entry_view_state.rs`, `file_preview.rs`, `events.rs`, `delegation.rs`, `usage.rs`, `completion.rs`, `settings.rs`, `persistence.rs`, `shared_server.rs` (file and greeting of `agentpool-mcp serve` and what its clients ask it, for `agentpool-mcp` and the app), `notifications.rs`, `speech.rs` (`speech` feature). Optional Cargo features (all enabled by default): `remote`, `keyring`, `registry`, `speech`.
- **`crates/agentpool-service/`** *(library, unpublished)* — `agents.rs` holds `Agents`, which starts agents, ends idle ones and handles tool calls. The service has no dependency on the binary.
  - `agent.rs` runs one agent on `HeadlessConnection` and reopens its sessions. `prompts.rs`, `questions.rs`, `activity.rs` and `acp.rs` track turns, questions, activity and ACP messages. `models.rs`, `pick.rs` and `antigravity.rs` handle model details, ranking and quota. `past.rs` reads conversations through `tracestore` in a separate process. `answers.rs` serves the tool for answers that follow a JSON Schema. `media.rs`, `record.rs` and `worktree.rs` handle attachments, turn records and session worktrees.
  - `scripts.rs`, `scripts.js` and `run_script.md` provide the host functions, helpers and tool description for `script-engine`. `saved.rs` finds programs and their triggers. `Agents::ask` runs prompt programs in name order before validation, except on their own asks and those of their children. `scripts/folder.rs` and `content_store.rs` manage run folders and incremental restore. `scripts/trace.rs` records calls, visits, origins and `show` updates for `script_trace`. `events.rs` keeps a queue per script. `waits/` owns waits for CI, local processes, files, HTTP and packages.
  - `hooks.rs` and `decisions.rs` handle hook and decision tools. `mcp_servers.rs`, `mcp_client.rs` and `mask.rs` manage named MCP servers, calls to them and secret masking.
- **`crates/agentpool-mcp/`** *(binary)* — `main.rs` handles arguments and the `answer` and `past` subcommands. `server.rs` serves one MCP client with `rmcp` tasks and elicitations. `shared.rs` handles the `serve` socket, forwarding and ACP viewers. Tests drive the binary against the agents and MCP server in `examples/`. The Claude Code plugin in `plugin/` registers the server through `.claude-plugin/marketplace.json`. Bump `Cargo.toml`, `crates/agentpool-core`, `crates/agentpool-service`, `crates/agentpool-mcp`, `plugin.json` and `server.json` together.
- **`crates/script-engine/`** *(standalone crate)* — JavaScript and TypeScript programs on psychoscript, each on its own thread, with the functions and helpers its host gives it. The engine captures async call sites and, with `Bindings::traced`, reports synchronous and async calls through `Event` with the program location. `prepare_with_visits` opts into the oxc rewrite in `visits.rs` with private probes in `probes.js` for direct and inline callback visits, lazy argument capture, structural steps and control events (see `docs/site/scripts.md`). `saved.rs` reads saved programs (`meta` including `on` as a list of trigger names, `input`, `options`, `gives`) without running them and checks and fills their arguments.
- **`crates/excalidraw-core/`** *(standalone crate)* — Excalidraw scene parser, layout, and headless renderer (used for inline ```` ```excalidraw ```` fences and `.excalidraw` file previews).
- **`crates/mcp-registry/`** *(standalone crate)* — Typed Rust models, v0.1 REST client, and launch-config resolver for the Official MCP Registry.
- **`crates/model-scores/`** *(standalone crate)* — What AI models can do (indexes of Artificial Analysis, Elo of Design Arena) and how fast they are, from OpenRouter's model list: lookup by ID or name (no hit rather than a guess), and a blocking client with a copy on disk (once a day). `agentpool-mcp` shows them with the agents' models.
- **`crates/models-dev/`** *(standalone crate)* — The models.dev catalog: typed models (modalities, limits, prices), lookup by ID or name, and a blocking client with a copy on disk (ETag). `agentpool-mcp` uses it to describe the agents' models.
- **`crates/schema-form/`** *(not published)* — A form from a JSON Schema: fields, state, value and checks without Rune, and with the feature `rune` the elements (`form_view`), which the app uses for elicitations (`src/ui/overlays.rs`) and in a dialog (`src/ui/modals/form.rs`). Its README has the API.
- **`src/`** *(Rune desktop shell, `#![forbid(unsafe_code)]`)* —
  - `main.rs`, `state/{mod,session_state,connections,sessions,elicitation,events,delegation,modals,shared_server,shared_sessions,hooks}.rs`, `worker.rs`, `secrets.rs`, `speech.rs`, `demo.rs`: App bootstrap (`mimalloc` on Linux, `set_pretty_wrap(true)`, `prewarm_system_fonts()`, `trim_c_heap_at_rest(true)`), multi-connection state & background worker bridge, keyring secrets, `cpal` voice capture & inline WAV audio playback, and seeded demo scenes (`--scene acp-v2`, `full`, `overview`, etc.).
  - `ui/`: Modular Rune views — `mod.rs` (`SplitView` with `SidebarPeek`, `Toolbar`, overlays/modals), `timeline/{mod,tools,shell,terminal}.rs` (virtualized transcript, `Markdown` with LaTeX math + search highlights, ANSI `TerminalBuffer` / `AnsiLogView`, `DiffView`), `row_height.rs` (bounded O(1) conservative lower-bound height estimator for `virtual_row_estimates`), `transcript.rs` (connect bar, subagent chrome, `FindBar`, headless tests & benchmarks), `turn_strip.rs` (session turn navigator), `composer.rs`, `sidebar.rs`, `shared_sessions.rs` (its section with the server's sessions), `inspector.rs` (`SegmentedControl` tabs, `Activity`, `DebugLog`, filterable `FileTree`, `GitChanges`, syntax-highlighted `CodeView`), `activity.rs`, `sketch.rs`, `overlays.rs`, `modals/{mod,picker,palette,agents,shared_server,hooks,setup,settings,providers,skills,form}.rs`, `mcp_registry.rs`, `status_bar.rs`.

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
# (the app's tests with a real agent process use agentpool-mcp's fake agent: `src/state/hooks.rs`)
cargo test -p excalidraw-core --all-features

# Long-chat streaming, composer typing, and cold turn-jump benchmarks
cargo test -p agentpool-rs bench_ -- --ignored --nocapture
```
