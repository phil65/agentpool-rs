# Roadmap & Next Steps (`chatai`)

Prioritized plan for evolving `chatai` from its current ACP v2 foundation into a full-featured desktop ACP client. For current protocol coverage, see [docs/acp-v2-status.md](file:///home/phil65/dev/oss/agentpool-rs/docs/acp-v2-status.md); for architecture details, see [docs/architecture.md](file:///home/phil65/dev/oss/agentpool-rs/docs/architecture.md).

---

## Milestone 1: Agent Configuration Management & Workspace Picker *(Done)*

**Goal:** Eliminate re-typing agent CLI commands by persisting named ACP agent profiles and letting users switch agents and project folders in-app.

- **Headless Profile Store** ([src/services/agent/profiles.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/profiles.rs)): Persists `agents.json` (`default_agent`, `AgentProfile`, tagged `AgentSource::{Custom, Registry}`), maps directly to `agent_client_protocol::AcpAgentConfig`.
- **Worker Launch Upgrade** ([src/services/agent/client.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/client.rs)): `AgentRequest::Connect` takes `AgentLaunchTarget::{CommandLine, Profile}` with explicit `command`, `args`, and `env` (also propagated to terminal auth).
- **UI** ([src/ui/agents.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/agents.rs), [src/chat.rs](file:///home/phil65/dev/oss/agentpool-rs/src/chat.rs)): Saved profile selector in the connect bar, interactive **"Manage ACP Agents"** sheet (Add/Edit/Delete/Set Default/Connect + Copy config path), and TitleBar working-directory (`cwd`) folder picker.

---

## Milestone 2: Official ACP Registry Integration *(Done)*

**Goal:** One-click discovery and setup of community/official ACP agents using the ACP Agent Registry.

- **Headless Registry Client & Installer** ([src/services/agent/registry.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/registry.rs)): Fetches and caches `https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json` (3-hour TTL + offline stale-cache fallback) via `ureq` inside `smol::unblock` (zero `tokio`), resolves platform `distribution` entries (`binary` archive download + SHA-256 verification + safe `.tar.gz`/`.zip` extraction, `npx`, `uvx`), and merges user `env` overrides.
- **Runtime Launch Integration** ([src/services/agent/profiles.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/profiles.rs), [src/services/agent/client.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/client.rs)): `AgentSource::Registry` resolves cleanly to `AgentLaunchTarget::Registry` and installs/launches on connect.
- **ACP Registry Browser Tab** ([src/ui/agents.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/agents.rs), [src/chat.rs](file:///home/phil65/dev/oss/agentpool-rs/src/chat.rs)): 2-tab **Manage ACP Agents** sheet (**Saved Agents** + **ACP Registry**) with live search, Refresh, platform/distribution/license badges, Docs links, one-click **Add** / **Add & Connect** / **Connect**, and registry-aware profile editing.

---

## Milestone 3: Composer Ergonomics & Remaining Core v2 Polish *(Done)*

**Goal:** Make daily chatting smooth and close the remaining small stable ACP v2 protocol gaps.

- **Composer Keyboard UX** ([src/ui/composer.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/composer.rs), [src/chat.rs](file:///home/phil65/dev/oss/agentpool-rs/src/chat.rs)): `Enter` / `Cmd+Enter` submit (`Shift+Enter` for newline), `Escape` dismisses autocomplete or cancels active work, and inline `/slash` autocomplete popup filters `available_commands`.
- **Request Cancellation (`$/cancel_request`)** ([src/services/agent/client.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/client.rs), [src/thread/mod.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/mod.rs)): Races `responder.cancellation().cancelled()` against user input for both `session/request_permission` and `elicitation/create`, auto-dismissing stale cards and returning `Error::request_cancelled()`.
- **Rich Media Attachments & Inline Images** ([src/services/agent/config.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/config.rs), [src/ui/transcript.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/transcript.rs)): Base64-encodes attached images/audio into `ContentBlock::Image` / `ContentBlock::Audio` when advertised, and renders incoming `ContentBlock::Image` blocks inline in the transcript.
- **Session Setup Extras** ([src/ui/session_setup.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/session_setup.rs), [src/services/agent/client.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/client.rs)): TitleBar **Context** sheet for `additional_directories` and append-mode `system_prompt`, passed on `session/new` and `session/resume` when advertised by the agent (`mcp_servers` client-side pass-through remains open for a future iteration).

---

## Milestone 4: Agent-Owned Live Terminals *(Library Decision Required)*

**Goal:** Render live streaming command output and exit status for ACP v2 `TerminalUpdate` / `TerminalOutputChunk`, with per-terminal `terminal/cancel`.

- **Decision Needed Before Implementing:** Choose the VT/ANSI parsing strategy for base64-encoded terminal output bytes:
  - **`vt100` (MIT, pure Rust — simplest for display-only ACP v2 terminals):** Zero native/toolchain dependencies, `Send`/`Sync`-friendly, parses ANSI/VT sequences into a clean virtual cell grid (colors, `\r` progress bars, cursor overwrite) rendered as styled monospace runs in GPUI.
  - **`libghostty-vt` (MIT, C ABI from Ghostty via `libghostty-vt` / `libghostty-vt-sys`):** Production-grade VT parser + reflow + scrollback (`Terminal`, `RenderState`, `RowIterator`, `CellIterator`, plus `KeyEncoder`/`MouseEncoder` if we later add interactive shells). **Caveats:** requires Zig (0.17) on Linux/Windows MSVC unless using prebuilt static libs (official prebuilts cover macOS & Windows GNU), and C handles are `!Send`/`!Sync` (must stay on one thread).
  - **`alacritty_terminal` (Apache-2.0, pure Rust, heavier):** Full terminal emulator backend — pure Cargo build without Zig, worthwhile if interactive user-owned shells are planned.
- **Scope once decided:**
  - Handle `SessionUpdate::TerminalUpdate`, `SessionUpdate::TerminalOutputChunk`, and `AgentRequest::CancelTerminal` (`terminal/cancel`).
  - Store terminal state (`TerminalState` keyed by `terminal_id`) inside `AcpThread` and render live output + exit badge + Cancel button inside `ToolCallBlock::Terminal`.

---

## Milestone 5: Subagent Routing & Multi-Session Concurrency *(Deferred)*

**Goal:** Support hierarchical subagent transcripts and concurrent active sessions without losing background updates.

- **Subagent Threads:**
  - Handle `SessionUpdate::SubagentUpdate`, `SessionUpdate::SessionMessage`, and `SessionUpdate::SessionMessageChunk`.
  - Route child `session_id` notifications into `AcpThread::subagents` instead of dropping non-active session notifications.
  - Render expandable nested subagent views (or side-sheet drill-down) from `ToolCallBlock::SubagentSession`.
- **Multi-Session Concurrency:**
  - Keep multiple open `ActiveSession` handles in `client.rs` instead of closing the previous session on sidebar switch.
  - Maintain per-session `AcpThread` instances in a workspace map so background turns continue streaming and display unread / `Running` / `RequiresAction` badges in the sidebar.

---

## Milestone 6: Unstable ACP v2 Extensions & Desktop UX Polish *(Mostly Done)*

**Goal:** Opt in to high-value upcoming ACP v2 extensions as agents adopt them, polish desktop ergonomics, and track upstream GPUI releases.

- **Implemented:**
  - `session/fork` (`unstable_session_fork`) — fork session from sidebar or Command Palette (passing active `cursor_id` when available)
  - `session/archive` / `session/unarchive` (`unstable_session_archive`) + sidebar `Archived` filter
  - `session/set_title` (`unstable_session_set_title`) — inline session renaming in the sidebar
  - `PromptSuggestionsUpdate` (`unstable_prompt_suggestions`) — clickable follow-up suggestion chips above the composer
  - `CursorUpdate` (`unstable_session_cursors`) — tracked in `AcpThread` and passed on `session/fork`
  - **Client-side `mcp_servers` pass-through** (Stdio & HTTP) in the **Context** sheet (`session_setup.rs`)
  - **Cmd+K / Ctrl+K Command Palette** (`src/ui/command_palette.rs`) for jumping across actions, slash commands, profiles, and sessions
  - **Persistent Settings** (`src/settings.rs` / `src/ui/settings.rs`, `settings.json`) + per-profile `default_config_options` auto-apply & save
  - **Registry Polish** (`src/services/agent/registry.rs`, `src/ui/agents.rs`) — locally cached agent icons, binary cache size indicator, and one-click "Clear cache" / reinstall
- **Remaining:**
  - `AvailableCommand::Skill` (`unstable_agent_skills`) — agent skills invocation
  - `auth/status` + `auth/status_update` & `providers/*` (`unstable_llm_providers`)
  - `mcp/message` (`unstable_mcp_over_acp`) — client-hosted MCP servers over ACP
  - **Upstream GPUI:** Track Zed's standalone `gpui` crate release and adopt it cleanly through `gpui-kit`.
