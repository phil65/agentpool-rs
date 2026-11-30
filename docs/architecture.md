# Project Specification, Architecture & Current State

> **Package:** `agentpool-rs` · **License:** MIT
> **Stack:** Rust (Edition 2024, MSRV 1.88) · `gpui-kit 0.11` · `agent-client-protocol 5.6` (ACP v2) · `merman 0.11`

---

## 1. High-Level Specification & Goals

`agentpool-rs` is a native desktop client built directly around the **Agent Client Protocol v2 (ACP v2)**. Rather than hardcoding provider-specific REST APIs or introducing a bespoke daemon protocol, ACP v2 is the application's native protocol boundary: any compliant ACP v2 agent (such as `agentpool`, `claude-agent-acp`, or custom local agents) plugs in over stdio JSON-RPC.

### Design Principles
1. **Strict Headless Core / UI Separation:** Protocol networking, conversation state, session catalogs, message queueing, and protocol logging live in **100% GPUI-free** modules so they remain deterministic, reusable, and fast to unit-test.
2. **ACP v2 Native Semantics:** State transitions mirror ACP v2 directly — asynchronous `session/prompt` acceptance + `session/update` streaming, `MaybeUndefined` three-way patches, `ReplayFrom::Start` session resume, dynamic session config options, structured elicitations, execution plans, and context compaction.
3. **Single GPUI Facade:** All UI imports go through `gpui_kit::*` (never mixing sibling GPUI crate families) so we can cleanly adopt Zed's upcoming official standalone `gpui` crate when upstream switches.
4. **MIT Cleanliness:** Architectural ideas draw inspiration from modern GPUI/ACP clients (like Zed and Waku), while all code and dependencies remain permissively licensed.

---

## 2. System Architecture

```mermaid
flowchart LR
    subgraph UI["GPUI Presentation Layer (src/ui/, src/chat/)"]
        Sidebar["sidebar.rs\nMulti-Session & Subagent Tree"]
        Transcript["transcript.rs\nMessages / Tools / Compaction"]
        Composer["composer.rs\nInput / Slash Cmds / Configs"]
        Overlays["overlays.rs + elicitation.rs\nAuth / Perms / Plans / Queue / Debug"]
        Viewer["file_viewer.rs\nRead-only Editor Sheet"]
        Status["status_bar.rs\nState / Caps / Usage"]
    end

    subgraph Coord["Workspace Coordinator (src/chat/, src/handler.rs)"]
        ChatAI["ChatAI View\nAgentConnection · OpenSession map"]
    end

    subgraph Core["Headless Core — 100% GPUI-Free (src/thread/)"]
        Thread["AcpThread (per OpenSession)\nTranscript + ThreadChange diffs"]
        Sessions["SessionListState\nCatalog & pagination"]
        Queue["MessageQueue\nSteer vs. Queue"]
        Log["DebugLog\nRing buffer"]
    end

    subgraph Runtime["ACP v2 Runtime — 100% GPUI-Free (src/services/agent/)"]
        Worker["client/mod.rs\nMulti-session ActiveSession map"]
        Config["config.rs\nCLI/Env & Attachments"]
    end

    Agent["External ACP v2 Agent\n(stdio subprocess or in-process Channel)"]

    UI <--> ChatAI
    ChatAI --> Core
    ChatAI -- "AgentRequest (async_channel)" --> Worker
    Worker -- "AgentEvent (batched async_channel)" --> ChatAI
    Worker <--> |"ACP v2 JSON-RPC"| Agent
```

### Module Layout

| Layer | Path | GPUI-Free? | Responsibility |
| --- | --- | :---: | --- |
| **ACP Runtime** | [src/services/agent/client/](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/client/mod.rs) (`mod.rs`, `convert.rs`, `remote.rs`, `terminal_auth.rs`, `tests.rs`), [mcp_bridge.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/mcp_bridge.rs) | Yes | Non-blocking background worker (`run_acp_worker`) spawning all RPCs onto `connection.spawn(...)`, transport-generic `run_connection_with_transport<T: ConnectTo<Client>>` driving `Client.v2()` over stdio subprocesses (`AcpAgent`), remote WebSocket/Streamable HTTP+SSE (`RemoteAcpTransport` via `agent-client-protocol-http` with Bearer token & custom headers), or in-process `Channel`s, concurrent `ManagedSession` map + unified `SessionRouting`, zero-allocation closure-emitting schema converters, terminal auth launcher, and fully async multiplexed `smol::process` `McpAcpBridge` handling inbound `mcp/message` JSON-RPC tunneling with bounded line framing and crash/init replay |
| **ACP Types** | [src/services/agent/messages.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/messages.rs) | Yes | Session-addressed `AgentRequest`, race-free `AgentEvent::SessionEvent { session_id, event }`, `FieldPatch<T>`, `SessionSummary`, `ConfigOptionUi`, `UsageInfo`, `PlanSnapshot`, `PendingPermission`, `PendingElicitation`, `ToolCallBlock`, `ToolCallLocationUi` |
| **Launch Config** | [src/services/agent/config.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/config.rs) | Yes | `--agent`, `--cwd`, `--`, `ACP_AGENT` parsing and metadata-prechecked, bounded async file-to-`ContentBlock` conversion (`file_to_content_block_async`) |
| **MCP Registry Crate** | [crates/mcp-registry/](file:///home/phil65/dev/oss/agentpool-rs/crates/mcp-registry/src/lib.rs) (`models.rs`, `client.rs`, `resolve.rs`, `error.rs`) | Yes | Reusable standalone workspace crate (`mcp-registry`) implementing the Official MCP Registry `2025-12-11` server schema, runtime-agnostic `ureq` `v0.1` REST client (`list_servers`, `list_versions`, `get_version`/`get_latest`, RFC 3986 encoding, 16 MiB body cap), and launch/template-variable resolver (`npx`, `uvx`, `docker`, `dnx`, `streamable-http`/`sse`, `{variable}` expansion) |
| **Agent Profiles, Registry & Settings** | [src/services/agent/profiles.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/profiles.rs), [registry.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/registry.rs), [src/settings.rs](file:///home/phil65/dev/oss/agentpool-rs/src/settings.rs), [src/persistence.rs](file:///home/phil65/dev/oss/agentpool-rs/src/persistence.rs) | Yes | Atomic write-temp-sync-rename JSON persistence (`persistence.rs`), persistent `agents.json` (`Custom`/`Registry`/`Remote` with Bearer token & custom HTTP headers, quick-connect URL auto-detection, per-profile `default_config_options`, off-thread `$PATH` binary availability lookup), `settings.json` (`AppSettingsStore`, `FontScale`, remembered window size, toggleable `McpServerPreset`s, agent-scoped `pinned_sessions`), official ACP Registry client/icon cache/binary cache manager with streaming SHA-256 downloads & bounded archive extraction |
| **Thread & Terminal State** | [src/thread/mod.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/mod.rs), [entries.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/entries.rs), [terminal.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/terminal.rs), [export.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/export.rs), [search.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/search.rs), [files.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/files.rs), [skills.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/skills.rs), [history.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/history.rs) | Yes | `AcpThread` state machine with O(1) entry indices, `CachedText` pointer-stable `Arc<str>` snapshots, single-decode inline images, out-of-order grandchild subagent reparenting, exact `ThreadChange` diffs, lazy-rebuild `Arc<[TerminalLine]>` `vt100` `TerminalBuffer`, Markdown/JSON exporter (`export.rs`), case-insensitive transcript search (`search.rs`), workspace `@file` scanner/matcher (`files.rs`), local `.agents/skills` & `.claude/skills` `SKILL.md` scanner (`skills.rs`), and draft-preserving `PromptHistory` (`history.rs`) |
| **Session Catalog** | [src/thread/sessions.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/sessions.rs) | Yes | `SessionListState` (deduped pagination, `cwd`, `show_archived` & live search filters, live `session_info_update` patching, relative timestamps) |
| **Queue, Log & Notifications** | [src/thread/queue.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/queue.rs), [debug_log.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/debug_log.rs), [src/notifications.rs](file:///home/phil65/dev/oss/agentpool-rs/src/notifications.rs) | Yes | Follow-up `MessageQueue` (auto-dispatch, pause/resume, cancel-then-steer), ring-buffered `DebugLog`, and async `smol::process` desktop OS notifications (`notify-send` / `osascript`) |
| **Coordinator & Actions** | [src/chat/](file:///home/phil65/dev/oss/agentpool-rs/src/chat/mod.rs) (`mod.rs`, `connection.rs`, `events.rs`, `profiles.rs`, `session_view.rs`, `sessions.rs`, `ui_tests.rs`), [src/actions.rs](file:///home/phil65/dev/oss/agentpool-rs/src/actions.rs), [handler.rs](file:///home/phil65/dev/oss/agentpool-rs/src/handler.rs) | No | Typed GPUI `actions!` & cross-platform keymap (`actions.rs`), batched `async_channel` bridge (`MAX_EVENT_BATCH = 64` per wakeup) coalesced per session in `chat/events.rs`, off-thread serialized settings persistence, and multi-connection `Vec<AgentConnection>` with per-session `OpenSession` maps |
| **UI Views** | [src/ui/](file:///home/phil65/dev/oss/agentpool-rs/src/ui/mod.rs) | No | Modular views & dockable `DockArea` panels: `panels.rs` (`SidebarPanel`, `SessionPanel` primary & pinned side-by-side split panes with independent scroll/quick-reply, live `DebugLogPanel` bottom dock, `FileViewerPanel` right dock), `agents.rs` (Local/Remote profiles, `$PATH` & Remote WS/HTTP badges, ACP Registry browser), `providers.rs`, `command_palette.rs`, `settings.rs`, `session_setup.rs`, `skills.rs`, `sidebar.rs`, `transcript.rs` (pane-scoped AccessKit IDs, zero-clone borrowed entries, clickable lightbox images, live ANSI terminals), `lightbox.rs`, `composer.rs`, `overlays.rs`, `status_bar.rs`, `file_viewer.rs`, `elicitation.rs`, `entry_view_state.rs` |
| **Rendering / App** | [src/mermaid.rs](file:///home/phil65/dev/oss/agentpool-rs/src/mermaid.rs), [theme.rs](file:///home/phil65/dev/oss/agentpool-rs/src/theme.rs), [window.rs](file:///home/phil65/dev/oss/agentpool-rs/src/window.rs), [assets.rs](file:///home/phil65/dev/oss/agentpool-rs/src/assets.rs) | No | Off-thread async `merman` Mermaid plugin (2× HiDPI PNG, clickable lightbox, memoized parser, bounded LRU cache), theme & font-scale loader, remembered-size client-decorated window (`1080×740` default), bundled icons |

---

## 3. Core Runtime Flows

### Connection & Authentication
1. Client sends `InitializeRequest(ProtocolVersion::V2)` advertising `auth.terminal` and `elicitation.{form, url}`.
2. Reads `capabilities.session` (`delete`, `prompt.{image, audio, embedded_context}`).
3. Attempts `session/new`. If the agent returns `ErrorCode::AuthRequired (-32000)`, emits `AgentEvent::AuthRequired` with advertised methods:
   - `AuthMethod::Agent` → triggers `auth/login` in-app.
   - `AuthMethod::Terminal` → opens an interactive terminal window running the command (with copy-command fallback) and a `"Retry"` action.
4. Once a session is open, automatically requests `session/list` to populate the sidebar.

### Prompting, Echo Reconciliation & Queueing
- Submitting while idle optimistically pushes a `ThreadEntry::User` (with `message_id: None`) and sends `session/prompt`.
- When `PromptResponse { message_id }` and/or live `user_message` / `user_message_chunk` echoes arrive (in either order), `AcpThread` reconciles them so the prompt is never duplicated.
- Submitting while busy enqueues the prompt in `MessageQueue`:
  - **Queue:** auto-dispatches on the next `StateUpdate::Idle` (paused automatically if the user clicks Cancel).
  - **Send now (Steer):** stages the front prompt, issues `session/cancel`, and dispatches it once the cancelled turn settles to `Idle`.

### Multi-Session Resume, History Replay & Concurrent Streaming
1. Clicking an already-open session in the sidebar performs an instant in-memory switch in `ChatAI` (`active_session_id = Some(id)`), preserving per-session composer drafts, queues, scroll position, and subagent views while clearing its `has_unread` badge.
2. Clicking a closed session keeps sibling open sessions alive in `sessions: HashMap<String, ManagedSession>`, emits `AgentEvent::SessionResuming` for the target session **before** sending `session/resume` (`ReplayFrom::Start`), and routes all inbound `session/update` notifications through `SessionRouting` wrapped in `AgentEvent::SessionEvent { session_id, event }`.
3. Background sessions continue streaming concurrently, auto-dispatching queued follow-ups on `Idle`, flagging `has_unread`, and surfacing live `Running` / `Action` / `New` indicators in the sidebar. Users can explicitly close an open session via the sidebar `...` menu (`AgentRequest::CloseSession` → `session/close`).

### Multi-Project Workspace, Per-Session `cwd` & Directory Grouping
As a desktop client managing multiple ACP agents across repositories (rather than a single-directory terminal CLI), `agentpool-rs` cleanly separates **per-session working directories** from the **default spawn working directory**:

- **All-directory session catalog:** The sidebar always requests `session/list` without a `cwd` filter (`cwd: None`, while keeping `cwd: Option<PathBuf>` intact in `AgentRequest::ListSessions` for full ACP v2 compliance).
- **Default Directory Grouping (`SessionGrouping::ByDirectory`, persisted in `settings.json`):**
  - **Pinned** sessions stay flat at the top so high-priority conversations are never buried inside collapsed folders.
  - Remaining sessions are grouped strictly by their primary ACP v2 `SessionInfo::cwd` (matching ACP v2's `ListSessionsRequest::cwd` semantics), with automatic basename collision disambiguation (`oss/app` vs. `work/app`), collapsible folder headers (collapsed state persisted in `settings.json`), and a per-folder `+` button to spawn a new session directly in that directory.
  - ACP v2 **`additional_directories`** are preserved on `SessionSummary`, surfaced as a compact `+N` folder badge on the metadata row (full root list in hover tooltip), and matched by the sidebar `Filter sessions...` input without duplicating session rows across groups.
  - Users can toggle back to a flat recency list (`SessionGrouping::Flat`) at any time from the Sessions header.
- **Per-session `cwd` vs. default spawn `cwd` & Startup Auto-Connect:**
  - The active session's own `cwd` drives `@file` workspace autocomplete, transcript export's starting folder, and `session/resume`.
  - The remembered workspace directory (`conn.cwd`, persisted as `last_cwd` and changeable via `Cmd/Ctrl+O` / Command Palette) serves as the default directory for spawning a new top-level session or connecting a fresh agent (kept out of the TitleBar to avoid ambiguity with active-session directories shown in the sidebar).
  - When `settings.auto_connect_default_agent` is enabled (default `true`), launching the app automatically connects to the saved default agent profile (unless `--agent` / `ACP_AGENT` overrides it).

### UI Invalidation: Who Redraws on What
The dock's `TabPanel` wraps every panel in a cached view, which GPUI only re-renders when that
panel's own entity is notified (a notify on a model entity such as `AcpThread` does not dirty the
views that merely read it). The client keeps those caches effective while agents stream:

- **`ChatAI` notifies only for workspace-level changes.** `handle_agent_events_for` notifies it for
  lifecycle events and for batches whose `SessionBatchSummary::touches_workspace()` is true (thread
  state, usage, plans, errors, attention requests, config options, subagent lifecycle, a newly
  opened session, an unread flag flipping, a queued prompt dispatched). Every panel observes
  `ChatAI`, so such a notify redraws the whole workspace.
- **Pure transcript content only notifies the thread entity.** Events listed in
  `is_transcript_content_event` (message/thought chunks and patches, tool calls, terminals,
  compactions, session messages, notices) leave `ChatAI` alone; anything not on that list counts as
  workspace-level, so a missed case costs a redraw, never a stale view.
- **Panes follow the entity they display.** `SessionPanel` observes the thread it shows (primary:
  the active session's thread; pinned: its session's thread) and `DebugLogPanel` the active
  connection's `DebugLog`, re-pointed on every `ChatAI` notify through `FollowedEntity`.
- **Testing note:** the headless harness's `render_frame` refreshes the window, which bypasses
  cached views, so UI tests assert the notifications themselves (see
  `renders_live_agent_terminal_and_dispatches_cancel`) rather than rendered output.

### Syntax Highlighting Backend (`syntect` vs. `tree-sitter`)
- `agentpool-rs` intentionally enables `gpui-kit`'s `syntect` feature (pure Rust + `two-face` TextMate grammars) during rapid development:
  - Fast clean builds and pure-Rust `cargo install agentpool-rs` with no C/C++ compiler requirement.
  - 150+ languages supported out of the box across Markdown code blocks, diffs, and the read-only file viewer.
- Because `gpui-component` treats `syntect` and `tree-sitter` as mutually exclusive backends behind the same `TextView` / `Editor` / `Diff` widgets, switching to AST-based `tree-sitter` highlighting later (e.g. `tree-sitter-languages` or a curated `tree-sitter-*` subset) requires only a one-line `Cargo.toml` feature change with no UI code changes.

---

## 4. Testing Strategy

We verify the codebase across three decoupled tiers (currently **174 tests passing, 3 live-agent tests ignored by default, 0 warnings**):

1. **Headless State Unit Tests** (`src/thread/`, `src/services/agent/{config,profiles,registry,mcp_bridge}.rs`, `src/persistence.rs`, `src/settings.rs`, `src/actions.rs`, `src/ui/{command_palette,entry_view_state}.rs`, `src/mermaid.rs`, `src/theme.rs`):
   - Transcript chunk grouping, user-echo reconciliation, replay, compaction, usage/cost patches, plans, ANSI `TerminalBuffer`, session catalog pagination & archiving, steer-vs-queue, auto-expanding thoughts, atomic JSON persistence, persistent agent profiles, settings & toggleable MCP presets, default keymap parsing, ACP Registry parsing/caching/SHA-256 binary extraction, MCP-over-ACP JSON-RPC bridge, Command Palette grouping, and Mermaid PNG rendering.
2. **In-Process ACP v2 Protocol Integration Tests** (`src/services/agent/client/tests.rs`):
   - Drives the real `run_connection_with_transport` / `run_connection_with_transport_and_bridge` against in-process mock `Agent.v2()` peers over `agent_client_protocol::Channel::duplex()`, verifying `initialize` → `session/new` (including `additional_directories`, `system_prompt`, and Stdio/HTTP/ACP `mcp_servers`) → `session/list` → `session/set_config_option` → `tool_call/cancel` → `$/cancel_request` → `session/prompt` (including `ContentBlock::Skill` references, echo, streaming, usage, plan, compaction, `elicitation/complete`, `PromptSuggestionsUpdate`, `CursorUpdate`, live title) → `TerminalUpdate`/`TerminalOutputChunk`/`terminal/cancel` → inbound `mcp/message` tunneling → concurrent multi-session streaming & `session/close` → `session/fork` → `session/set_title` → `session/archive`/`unarchive` → `session/resume` → `session/delete`.
3. **Headless GPUI UI Integration Tests** (`src/chat/ui_tests.rs`):
   - Uses `[dev-dependencies]` `gpui-kit` `test-support` (`#[gpui_kit::test]`) to mount `ChatAI` in a headless window, render real frames (verifying layout and AccessKit unique ID invariants), simulate pointer/keyboard interactions (agent profile management, ACP Registry browsing/adding/connecting, inline `/slash` autocomplete, Agent Skill chips & submission, Session Setup Context sheet with persistent toggleable MCP server presets & ACP tunnel mode, typed keymap shortcuts + Command Palette `Kbd` badges, persistent Settings sheet, live ANSI terminal card & cancel, boolean switch, per-tool cancel, multi-session draft preservation / background unread indicators / explicit close, multi-connection parallel agent workspaces with isolated channels / per-connection `cwd` / background unread badges / `Ctrl+Tab` cycling / safe disconnect, streamlined sidebar archive & `...` popup menu, read-only `Editor` file viewer sheet, Escape dismissal, sidebar toggle), and assert outgoing `AgentRequest`s.

---

## 5. Where We Stand Today

### Working End-to-End
- Full ACP v2 handshake, `auth/login` + `auth/logout` + terminal auth
- Collapsible **Sessions Sidebar**: `session/list` (`This dir` / `All dirs` filter, cursor pagination), `session/resume` (full history replay), `session/new`, capability-gated `session/delete`, live `session_info_update` titles
- Streaming Markdown transcript with **`syntect` syntax highlighting**, **Mermaid diagram rendering**, auto-expanding collapsible thinking blocks, interleaved assistant chunks, and context compaction milestones
- Rich tool calls: `kind` badges, unified **`Diff` viewer**, `raw_input`/`raw_output` JSON details, per-tool **`tool_call/cancel`**, and clickable file `locations` opening a read-only syntax-highlighted **`Editor` sheet** at the target line
- Interactive **`session/request_permission`** cards and **`elicitation/create`** (multi-step `Questionnaire` forms + URL mode with `elicitation/complete` auto-dismiss)
- Full dynamic session configuration bar (all `Select` dropdowns + `Boolean` `Switch` toggles), clickable `/slash` command strip, live collapsible execution `Plan` bar, steer-vs-queue follow-up `MessageQueue`, live token/cost usage + `RequiresAction` indicator in `StatusBar`, and `ACP Debug Log` sheet.

### Detailed Protocol Coverage & Roadmap
- See [docs/acp-v2-status.md](file:///home/phil65/dev/oss/agentpool-rs/docs/acp-v2-status.md) for the exact ACP v2 method-by-method coverage table.
- See [docs/roadmap.md](file:///home/phil65/dev/oss/agentpool-rs/docs/roadmap.md) for prioritized next steps.
