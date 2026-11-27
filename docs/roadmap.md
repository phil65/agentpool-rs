# Roadmap & Next Steps (`chatai`)

Prioritized plan for evolving `chatai` from its current ACP v2 foundation into a full-featured desktop ACP client. For current protocol coverage, see [docs/acp-v2-status.md](file:///home/phil65/dev/oss/agentpool-rs/docs/acp-v2-status.md); for architecture details, see [docs/architecture.md](file:///home/phil65/dev/oss/agentpool-rs/docs/architecture.md).

---

## Milestone 1: Agent Configuration Management & Workspace Picker *(Next)*

**Goal:** Eliminate re-typing agent CLI commands by persisting named ACP agent profiles and letting users switch agents and project folders in-app.

- **Headless Profile Store (`src/services/agent/profiles.rs`, GPUI-free):**
  - Persist profiles as JSON in the platform config directory (`~/.config/chatai/agents.json` on Linux, `~/Library/Application Support/chatai/agents.json` on macOS, `%APPDATA%\chatai\agents.json` on Windows), with an injectable path for tests.
  - Use a tagged `AgentSource` enum modeled after Zed's `agent_servers` and `agent_client_protocol::AcpAgentConfig`:
    - `Custom { command: PathBuf, args: Vec<String>, env: BTreeMap<String, String> }` (now)
    - Ready for a future `Registry { registry_id: String, env: BTreeMap<String, String> }` variant without breaking existing config files.
  - Store an optional `default_agent` ID and optional `default_config_options` per profile.
- **Worker Launch Upgrade (`client.rs`):**
  - Pass `AcpAgentConfig` directly to `AcpAgent::new(config)` in `AgentRequest::Connect` (keeping `--agent` / `ACP_AGENT` CLI ad-hoc overrides working via `AcpAgent::from_str`).
- **UI (`src/ui/agents.rs`):**
  - Profile selector dropdown in the connect bar / header to pick and connect to any saved agent (plus quick ad-hoc command entry).
  - **"Manage Agents" Sheet** to Add, Edit, Delete, and Set Default profiles (`name`, `command`, `args`, `KEY=VALUE` env pairs) and copy/open the config file path.
  - **Working-directory (`cwd`) folder picker** so users can switch project roots without restarting the app.
- **Tests:** JSON roundtrip + env-parsing unit tests, plus a headless `#[gpui_kit::test]` test exercising profile creation and connection dispatch.

---

## Milestone 2: Official ACP Registry Integration

**Goal:** One-click discovery and setup of community/official ACP agents using the ACP Agent Registry.

- Deserialize the official registry index (`https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`, schema at `https://github.com/agentclientprotocol/registry`).
- Support registry `distribution` kinds (`npx`, `uvx`, `binary` archive download/verification) mapped into `AgentSource::Registry` profiles with user `env` overrides.
- Add an **"Install from ACP Registry"** tab/view inside the Agents Manager sheet with search, icons, descriptions, and version indicators.

---

## Milestone 3: Composer Ergonomics & Remaining Core v2 Polish

**Goal:** Make daily chatting smooth and close the remaining small stable ACP v2 protocol gaps.

- **Composer Keyboard UX:**
  - `Enter` / `Cmd+Enter` submit (configurable newline vs. send), `Escape` to cancel active turn or dismiss overlays.
  - Inline `/slash` command autocomplete popup triggered when typing `/` in the composer (backed by `available_commands`).
- **Request Cancellation (`$/cancel_request`):**
  - Handle inbound JSON-RPC cancellation for in-flight `session/request_permission` and `elicitation/create` requests so timed-out/aborted cards dismiss automatically and clean up responder channels.
- **Rich Media Attachments & Transcript Display:**
  - Encode image/audio files as `ContentBlock::Image` / `ContentBlock::Audio` when `capabilities.session.prompt.{image, audio}` is advertised.
  - Render incoming `ContentBlock::Image` thumbnails cleanly in the transcript instead of `[image: ...]` placeholders.
- **Session Setup Extras:**
  - Expose UI controls for `additional_directories` (when `session.additionalDirectories` is advertised), `system_prompt` (when `session.systemPrompt` is advertised), and client-provided `mcp_servers`.

---

## Milestone 4: Agent-Owned Live Terminals *(Library Decision Required)*

**Goal:** Render live streaming command output and exit status for ACP v2 `TerminalUpdate` / `TerminalOutputChunk`, with per-terminal `terminal/cancel`.

- **Decision Needed Before Implementing:** Choose the VT/ANSI parsing strategy for base64-encoded terminal output bytes:
  - **`vt100` (MIT, lightweight — recommended for display-only ACP v2 terminals):** Parses raw VT/ANSI sequences into a virtual cell grid (ANSI colors, `\r` progress bars, cursor overwrite) rendered as styled monospace runs in GPUI.
  - **`alacritty_terminal` (Apache-2.0, heavier):** Full terminal emulation backend — worthwhile only if interactive user-owned shells are also planned.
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

## Milestone 6: Unstable ACP v2 Extensions & Ecosystem Upgrades

**Goal:** Opt in to high-value upcoming ACP v2 extensions as agents adopt them, and track upstream GPUI releases.

- **ACP v2 Unstable Extensions** (behind Cargo feature flags on `agent-client-protocol`):
  - `session/fork` (`unstable_session_fork`) — fork conversation from sidebar/header
  - `session/archive` / `session/unarchive` (`unstable_session_archive`) + archived filter
  - `session/set_title` — inline session renaming in the sidebar
  - `PromptSuggestionsUpdate` (`unstable_prompt_suggestions`) — clickable suggested follow-ups
  - `CursorUpdate` (`unstable_session_cursors`) — incremental resume replay cursors
  - `AvailableCommand::Skill` (`unstable_agent_skills`) — agent skills invocation
  - `auth/status` + `auth/status_update` & `providers/*` (`unstable_llm_providers`)
  - `mcp/message` (`unstable_mcp_over_acp`) — client-hosted MCP servers over ACP
- **Upstream GPUI:** Track Zed's standalone `gpui` crate release and adopt it cleanly through `gpui-kit`.
