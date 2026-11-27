# Project Specification, Architecture & Current State

> **Package:** `chatai` (`agentpool-rs`) · **License:** MIT
> **Stack:** Rust (Edition 2024) · `gpui-kit 0.11` · `agent-client-protocol 5.6` (ACP v2) · `merman 0.11`

---

## 1. High-Level Specification & Goals

`chatai` is a native desktop client built directly around the **Agent Client Protocol v2 (ACP v2)**. Rather than hardcoding provider-specific REST APIs or introducing a bespoke daemon protocol, ACP v2 is the application's native protocol boundary: any compliant ACP v2 agent (such as `agentpool`, `claude-agent-acp`, or custom local agents) plugs in over stdio JSON-RPC.

### Design Principles
1. **Strict Headless Core / UI Separation:** Protocol networking, conversation state, session catalogs, message queueing, and protocol logging live in **100% GPUI-free** modules so they remain deterministic, reusable, and fast to unit-test.
2. **ACP v2 Native Semantics:** State transitions mirror ACP v2 directly — asynchronous `session/prompt` acceptance + `session/update` streaming, `MaybeUndefined` three-way patches, `ReplayFrom::Start` session resume, dynamic session config options, structured elicitations, execution plans, and context compaction.
3. **Single GPUI Facade:** All UI imports go through `gpui_kit::*` (never mixing sibling GPUI crate families) so we can cleanly adopt Zed's upcoming official standalone `gpui` crate when upstream switches.
4. **MIT Cleanliness:** Architectural ideas draw inspiration from modern GPUI/ACP clients (like Zed and Waku), while all code and dependencies remain permissively licensed.

---

## 2. System Architecture

```mermaid
flowchart LR
    subgraph UI["GPUI Presentation Layer (src/ui/, src/chat.rs)"]
        Sidebar["sidebar.rs\nSessions List"]
        Transcript["transcript.rs\nMessages / Tools / Compaction"]
        Composer["composer.rs\nInput / Slash Cmds / Configs"]
        Overlays["overlays.rs + elicitation.rs\nAuth / Perms / Plans / Queue / Debug"]
        Viewer["file_viewer.rs\nRead-only Editor Sheet"]
        Status["status_bar.rs\nState / Caps / Usage"]
    end

    subgraph Coord["Workspace Coordinator (src/chat.rs, src/handler.rs)"]
        ChatAI["ChatAI View\nEntryViewState · DiffState · SelectState"]
    end

    subgraph Core["Headless Core — 100% GPUI-Free (src/thread/)"]
        Thread["AcpThread\nTranscript + ThreadChange diffs"]
        Sessions["SessionListState\nCatalog & pagination"]
        Queue["MessageQueue\nSteer vs. Queue"]
        Log["DebugLog\nRing buffer"]
    end

    subgraph Runtime["ACP v2 Runtime — 100% GPUI-Free (src/services/agent/)"]
        Worker["client.rs\nrun_connection_with_transport<T>"]
        Config["config.rs\nCLI/Env & Attachments"]
    end

    Agent["External ACP v2 Agent\n(stdio subprocess or in-process Channel)"]

    UI <--> ChatAI
    ChatAI --> Core
    ChatAI -- "AgentRequest (async_channel)" --> Worker
    Worker -- "AgentEvent (async_channel)" --> ChatAI
    Worker <--> |"ACP v2 JSON-RPC"| Agent
```

### Module Layout

| Layer | Path | GPUI-Free? | Responsibility |
| --- | --- | :---: | --- |
| **ACP Runtime** | [src/services/agent/client.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/client.rs), [mcp_bridge.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/mcp_bridge.rs) | Yes | Background worker (`run_acp_worker`), transport-generic `run_connection_with_transport<T: ConnectTo<Client>>` driving `Client.v2()`, and `smol`-based `McpAcpBridge` handling inbound `mcp/message` JSON-RPC tunneling |
| **ACP Types** | [src/services/agent/messages.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/messages.rs) | Yes | `AgentRequest`, `AgentEvent`, `FieldPatch<T>`, `SessionSummary`, `ConfigOptionUi`, `UsageInfo`, `PlanSnapshot`, `PendingPermission`, `PendingElicitation`, `ToolCallBlock`, `ToolCallLocationUi` |
| **Launch Config** | [src/services/agent/config.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/config.rs) | Yes | `--agent`, `--cwd`, `--`, `ACP_AGENT` parsing and file-to-`ContentBlock` conversion (including base64 image/audio) |
| **Agent Profiles, Registry & Settings** | [src/services/agent/profiles.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/profiles.rs), [registry.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/registry.rs), [src/settings.rs](file:///home/phil65/dev/oss/agentpool-rs/src/settings.rs) | Yes | Persistent `agents.json` (`Custom`/`Registry` + per-profile `default_config_options`), `settings.json` (`AppSettingsStore`), official ACP Registry client/icon cache/binary cache manager, and SHA-256 verified binary / `npx` / `uvx` resolver |
| **Thread & Terminal State** | [src/thread/mod.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/mod.rs), [entries.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/entries.rs), [terminal.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/terminal.rs) | Yes | `AcpThread` state machine returning exact `ThreadChange` diffs (`None`, `StateOnly`, `Appended`, `Updated`, `Reset`) plus isolated `vt100`-backed `TerminalBuffer` for agent-owned terminals |
| **Session Catalog** | [src/thread/sessions.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/sessions.rs) | Yes | `SessionListState` (deduped pagination, `cwd` & `show_archived` filter state, live `session_info_update` patching, relative timestamps) |
| **Queue & Log** | [src/thread/queue.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/queue.rs), [debug_log.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/debug_log.rs) | Yes | Follow-up `MessageQueue` (auto-dispatch, pause/resume, cancel-then-steer) and ring-buffered `DebugLog` |
| **Coordinator** | [src/chat.rs](file:///home/phil65/dev/oss/agentpool-rs/src/chat.rs), [handler.rs](file:///home/phil65/dev/oss/agentpool-rs/src/handler.rs) | No | Bridges `async_channel` to GPUI `AsyncWindowContext`; owns GPUI entity caches (`MessageScrollerState`, `DiffState`, `SelectState`, `QuestionnaireState`) |
| **UI Views** | [src/ui/](file:///home/phil65/dev/oss/agentpool-rs/src/ui/mod.rs) | No | Modular views: `agents.rs`, `command_palette.rs`, `settings.rs`, `session_setup.rs`, `sidebar.rs`, `transcript.rs`, `composer.rs`, `overlays.rs`, `status_bar.rs`, `file_viewer.rs`, `elicitation.rs`, `entry_view_state.rs` |
| **Rendering / App** | [src/mermaid.rs](file:///home/phil65/dev/oss/agentpool-rs/src/mermaid.rs), [theme.rs](file:///home/phil65/dev/oss/agentpool-rs/src/theme.rs), [window.rs](file:///home/phil65/dev/oss/agentpool-rs/src/window.rs), [assets.rs](file:///home/phil65/dev/oss/agentpool-rs/src/assets.rs) | No | Headless `merman` Mermaid plugin (2× HiDPI PNG with light/dark themes & cache), theme loader, `1080×740` client-decorated window, bundled icons |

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

### Session Resume & History Replay
1. Clicking a session in the sidebar closes the currently active session, sets `active_session_id`, and emits `AgentEvent::SessionResuming` (resetting `AcpThread` with `is_replaying = true`) **before** sending `session/resume`.
2. Sends `ResumeSessionRequest` with `replay_from: Some(ReplayFrom::Start)`.
3. Inbound replayed `session/update` notifications populate the freshly reset thread until `ReplayComplete` and `ResumeSessionResponse` arrive.

---

## 4. Testing Strategy

We verify the codebase across three decoupled tiers (currently **67 tests passing, 0 warnings**):

1. **Headless State Unit Tests** (`src/thread/`, `src/services/agent/{config,profiles,registry,mcp_bridge}.rs`, `src/settings.rs`, `src/ui/{command_palette,entry_view_state}.rs`, `src/mermaid.rs`, `src/theme.rs`):
   - Transcript chunk grouping, user-echo reconciliation, replay, compaction, usage/cost patches, plans, ANSI `TerminalBuffer`, session catalog pagination & archiving, steer-vs-queue, auto-expanding thoughts, persistent agent profiles & settings, ACP Registry parsing/caching/SHA-256 binary extraction, MCP-over-ACP JSON-RPC bridge, Command Palette grouping, and Mermaid PNG rendering.
2. **In-Process ACP v2 Protocol Integration Tests** (`src/services/agent/client.rs`):
   - Drives the real `run_connection_with_transport` / `run_connection_with_transport_and_bridge` against in-process mock `Agent.v2()` peers over `agent_client_protocol::Channel::duplex()`, verifying `initialize` → `session/new` (including `additional_directories`, `system_prompt`, and Stdio/HTTP/ACP `mcp_servers`) → `session/list` → `session/set_config_option` → `tool_call/cancel` → `$/cancel_request` → `session/prompt` (including `ContentBlock::Skill` references, echo, streaming, usage, plan, compaction, `elicitation/complete`, `PromptSuggestionsUpdate`, `CursorUpdate`, live title) → `TerminalUpdate`/`TerminalOutputChunk`/`terminal/cancel` → inbound `mcp/message` tunneling → `session/fork` → `session/set_title` → `session/archive`/`unarchive` → `session/resume` → `session/delete`.
3. **Headless GPUI UI Integration Tests** (`src/chat.rs::ui_tests`):
   - Uses `[dev-dependencies]` `gpui-kit` `test-support` (`#[gpui_kit::test]`) to mount `ChatAI` in a headless window, render real frames (verifying layout and AccessKit unique ID invariants), simulate pointer/keyboard interactions (agent profile management, ACP Registry browsing/adding/connecting, inline `/slash` autocomplete, Agent Skill chips & submission, Session Setup Context sheet with ACP tunnel MCP mode, Command Palette, persistent Settings sheet, live ANSI terminal card & cancel, boolean switch, per-tool cancel, streamlined sidebar archive & `...` popup menu, read-only `Editor` file viewer sheet, Escape dismissal, sidebar toggle), and assert outgoing `AgentRequest`s.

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
