# ACP v2 Client Support Matrix (`chatai`)

Status of `chatai` against **ACP v2** (`agent-client-protocol 5.6.1` / `agent-client-protocol-schema 1.22.0`).

---

## Implemented (Stable ACP v2)

| Capability / Method | Status | Notes |
| --- | --- | --- |
| `initialize` (v2 handshake & capability negotiation) | Done | Advertises `auth.terminal`, `elicitation.{form, url}`; reads `capabilities.session.{delete, prompt}` |
| `auth/login`, `auth/logout`, `ErrorCode::AuthRequired` | Done | Supports both `AuthMethod::Agent` (`auth/login`) and `AuthMethod::Terminal` (terminal launcher + copy command) |
| `session/new`, `session/close` | Done | Captures initial `config_options` and `available_commands` |
| `session/list` | Done | Working-directory filter toggle (`This dir` / `All dirs`) + cursor pagination (`Load more`) |
| `session/resume` (`ReplayFrom::Start`) | Done | Resets active thread before request so replayed history updates + `ReplayComplete` are captured |
| `session/delete` | Done | Capability-gated on `capabilities.session.delete`; opens a fresh session if deleting the active one |
| `session/prompt`, `session/cancel` | Done | Captures `PromptResponse.message_id` and reconciles optimistic local prompts with live `user_message` echoes; includes follow-up `MessageQueue` (steer-vs-queue) |
| `session/set_config_option` + `config_option_update` | Done | Supports **all** advertised options simultaneously: `SessionConfigKind::Select` (`Select`) and `SessionConfigKind::Boolean` (`Switch`) |
| `session/request_permission` + `$/cancel_request` | Done | Handles `ToolCall` and `Command` permission subjects; races `responder.cancellation()` to auto-dismiss cancelled requests |
| `elicitation/create` + `elicitation/complete` + `$/cancel_request` | Done | Interactive `Form` mode via `gpui-kit` `Questionnaire` + `Url` mode with automatic dismissal on `elicitation/complete` and `$/cancel_request` |
| `session/update` — Messages, Reasoning & Inline Images | Done | `UserMessage`/`Chunk`, `AgentMessage`/`Chunk` (including inline `ContentBlock::Image` rendering), `AgentThought`/`Chunk`, Markdown + `syntect` + `merman` Mermaid |
| Prompt Attachments & Session Setup | Done | Encodes `ContentBlock::Image` / `Audio` / `EmbeddedResource` / `ResourceLink` per `capabilities.session.prompt`; passes `additional_directories` & `system_prompt` when advertised |
| `session/update` — Tool Calls & `tool_call/cancel` | Done | `ToolCallUpdate` (`title`/`name`, `kind` tag, `status`, `content` text/diff/terminal-ref/subagent-ref, clickable `locations` opening read-only `Editor` sheet at line, `raw_input`/`raw_output` JSON) + `ToolCallContentChunk` + per-tool `tool_call/cancel` when `capabilities.cancel` is set |
| `session/update` — Context Compaction | Done | `CompactionUpdate` + `CompactionSummaryChunk` rendered as a collapsible transcript milestone |
| `session/update` — Activity, Metadata, Usage, Plans, Commands | Done | `StateUpdate` (`Idle` / `Running` / `RequiresAction`), `SessionInfoUpdate`, `UsageUpdate` (tokens + cost), `PlanUpdate` (itemized & Markdown) / `PlanRemoved`, `AvailableCommandsUpdate`, `Notice`, `ReplayComplete` |

---

## Remaining Stable ACP v2 Gaps (Deferred / Planned)

### 1. Agent-Owned Live Terminals *(Library Decision Pending)*
- **Missing protocol pieces:** `SessionUpdate::TerminalUpdate`, `SessionUpdate::TerminalOutputChunk`, and `terminal/cancel`.
- **Current state:** `ToolCallBlock::Terminal { terminal_id }` renders a static marker without live output streaming or exit status.
- **Architectural note:** In ACP v2, terminals are **agent-owned and display-only** — the client does *not* spawn PTYs. The agent streams base64-encoded VT/ANSI output bytes plus `TerminalExitStatus` (`exit_code` / `signal`).
- **Candidate rendering crates to evaluate:**
  - `vt100` (MIT, lightweight): parses raw ANSI/VT bytes into an in-memory screen grid (colors, `\r` progress bars, cursor moves) rendered directly as styled monospace runs in GPUI.
  - `alacritty_terminal` (Apache-2.0, heavier): full terminal emulation backend, mainly worthwhile if interactive user shells are also planned.

### 2. Subagent Routing & Multi-Session Concurrency *(Deferred)*
- **Missing protocol pieces:**
  - `SessionUpdate::SubagentUpdate`
  - `SessionUpdate::SessionMessage` & `SessionUpdate::SessionMessageChunk`
  - Routing `UpdateSessionNotification`s for child `session_id`s into `AcpThread::subagents` (the `HashMap<String, AcpThread>` field already exists on `AcpThread`, but notifications for non-active sessions other than `SessionInfoUpdate` are currently ignored in `client.rs`).
- **Multi-session behavior:** Switching sessions currently calls `session/close` on the previous session before calling `session/resume`. Keeping multiple open `ActiveSession` handles with per-session background state would allow concurrent turns and unread/requires-action badges in the sidebar.
- **UI needed:** Expandable nested subagent transcript view inside `ToolCallBlock::SubagentSession` (or side-sheet / tab drill-down).

### 3. Client-Provided MCP Servers (`mcp_servers`)
- `session/new` and `session/resume` do not yet expose UI controls for passing client-configured stdio / HTTP / SSE `mcp_servers` definitions to the agent.

---

## Unstable / Draft ACP v2 Extensions (Not Yet Enabled)

Available in `agent-client-protocol-schema 1.22.0` behind `unstable_*` Cargo features:

- `session/fork` (`unstable_session_fork`) — branch a session into a new thread
- `session/archive` & `session/unarchive` (`unstable_session_archive`) + `ListSessionsRequest.archived` filter
- `session/set_title` — user-initiated session renaming in the sidebar
- `session/status` & `session/options` — query session state / pre-open options
- `PromptSuggestionsUpdate` (`unstable_prompt_suggestions`) — clickable follow-up chips
- `CursorUpdate` (`unstable_session_cursors`) — incremental replay cursors
- `AvailableCommand::Skill` (`unstable_agent_skills`) — skill invocation blocks
- `auth/status` & `auth/status_update` — live account/auth status notifications
- `providers/list`, `providers/set`, `providers/disable` (`unstable_llm_providers`) — in-app provider/API-key configuration
- `mcp/message` (`unstable_mcp_over_acp`) — client-hosted MCP servers tunneled over ACP
