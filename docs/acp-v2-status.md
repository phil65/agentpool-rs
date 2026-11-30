# ACP v2 Client Support Matrix (`agentpool-rs`)

Status of `agentpool-rs` against **ACP v2** (`agent-client-protocol 5.6.1` / `agent-client-protocol-schema 1.22.0`).

---

## Implemented (Stable ACP v2)

| Capability / Method | Status | Notes |
| --- | --- | --- |
| `initialize` (v2 handshake & capability negotiation) | Done | Advertises `auth.terminal`, `elicitation.{form, url}`; reads `capabilities.session.{delete, prompt}` |
| `auth/login`, `auth/logout`, `ErrorCode::AuthRequired` | Done | Supports both `AuthMethod::Agent` (`auth/login`) and `AuthMethod::Terminal` (terminal launcher + copy command) |
| `session/new`, `session/close` | Done | Captures initial `config_options` and `available_commands`; keeps multiple top-level `ActiveSession` handles open concurrently with explicit `CloseSession` |
| `session/list` | Done | Working-directory filter toggle (`This dir` / `All dirs`) + cursor pagination (`Load more`) |
| `session/resume` (`ReplayFrom::Start`) | Done | Instant in-memory switch when already open; otherwise resets target `OpenSession` before request so replayed history updates + `ReplayComplete` are captured without closing sibling sessions |
| `session/delete` | Done | Capability-gated on `capabilities.session.delete`; opens a fresh session if deleting the active one |
| `session/prompt`, `session/cancel` | Done | Captures `PromptResponse.message_id` and reconciles optimistic local prompts with live `user_message` echoes; includes follow-up `MessageQueue` (steer-vs-queue) |
| `session/set_config_option` + `config_option_update` | Done | Supports **all** advertised options simultaneously: `SessionConfigKind::Select` (`Select`) and `SessionConfigKind::Boolean` (`Switch`) |
| `session/request_permission` + `$/cancel_request` | Done | Handles `ToolCall` and `Command` permission subjects; races `responder.cancellation()` to auto-dismiss cancelled requests |
| `elicitation/create` + `elicitation/complete` + `$/cancel_request` | Done | Interactive `Form` mode via `gpui-kit` `Questionnaire` (all property types; schema constraints `minLength`/`maxLength`/`format`, `minimum`/`maximum`, `minItems`/`maxItems` are shown as hints and validated before submit; `NumberInput` for numbers, `DatePicker` for `date`/`date-time`) + `Url` mode with automatic dismissal on `elicitation/complete` and `$/cancel_request` |
| `session/update` — Messages, Reasoning & Inline Images | Done | `UserMessage`/`Chunk`, `AgentMessage`/`Chunk` (including inline `ContentBlock::Image` rendering), `AgentThought`/`Chunk`, Markdown + `syntect` + `merman` Mermaid |
| Prompt Attachments & Session Setup | Done | Encodes `ContentBlock::Image` / `Audio` / `EmbeddedResource` / `ResourceLink` per `capabilities.session.prompt`; passes `additional_directories` & `system_prompt` when advertised |
| `session/update` — Tool Calls & `tool_call/cancel` | Done | `ToolCallUpdate` (`title`/`name`, `kind` tag, `status`, `content` text/diff/terminal-ref/subagent-ref, clickable `locations` opening read-only `Editor` sheet at line, `raw_input`/`raw_output` JSON) + `ToolCallContentChunk` + per-tool `tool_call/cancel` when `capabilities.cancel` is set |
| `session/update` — Agent-Owned Live Terminals & `terminal/cancel` | Done | `TerminalUpdate` + `TerminalOutputChunk` (base64 VT/ANSI parsed via isolated `vt100`-backed `TerminalBuffer` in `src/thread/terminal.rs`), rendered as live dark ANSI terminal cards with exit status badge, Copy, and capability-gated `terminal/cancel` |
| `session/update` — Subagents (`SubagentUpdate`, `SessionMessage`, child routing) | Done | Recursive subagent routing (parent → child → grandchild) into `AcpThread::subagents`, expandable sessions sidebar tree with live status & capability-gated `session/cancel`, inline clickable `SubagentSession` cards, `SessionMessage` delegation cards, and read-only breadcrumb inspection view |
| `session/update` — Context Compaction | Done | `CompactionUpdate` + `CompactionSummaryChunk` rendered as a collapsible transcript milestone |
| `session/update` — Activity, Metadata, Usage, Plans, Commands | Done | `StateUpdate` (`Idle` / `Running` / `RequiresAction`), `SessionInfoUpdate`, `UsageUpdate` (tokens + cost), `PlanUpdate` (itemized & Markdown) / `PlanRemoved`, `AvailableCommandsUpdate`, `Notice`, `ReplayComplete` |
| Client-Provided `mcp_servers` (Stdio & HTTP) | Done | Configured in **Context** (`session_setup.rs`) and passed on `session/new`, `session/resume`, and `session/fork` when advertised via `capabilities.session.mcp.{stdio, http}` |
| Multi-Session Concurrency | Done | Worker maintains concurrent `ActiveSession` handles (`sessions: HashMap<String, ManagedSession>`) with `SessionRouting`, session-addressed `AgentRequest`s, and race-free `AgentEvent::SessionEvent { session_id, event }`; UI keeps per-session `OpenSession` state (thread, draft composer, queue, scroll, unread) and live `Running` / `Action` / `New` sidebar indicators |

---

## Implemented (Unstable ACP v2 Extensions)

Enabled in `Cargo.toml` on `agent-client-protocol 5.6.1`:

| Capability / Extension | Status | Notes |
| --- | --- | --- |
| `session/fork` (`unstable_session_fork`) | Done | Fork from sidebar `...` menu or Command Palette; forwards active `cursor_id` when available |
| `session/archive`, `session/unarchive` (`unstable_session_archive`) | Done | Direct Archive/Restore icon on each sidebar session row + `Archived` sidebar filter (`SessionArchiveFilter::Include`) |
| `session/set_title` (`unstable_session_set_title`) | Done | Rename session from sidebar `...` menu with inline input |
| `PromptSuggestionsUpdate` (`unstable_prompt_suggestions`) | Done | Clickable follow-up suggestion chips above the composer |
| `CursorUpdate` (`unstable_session_cursors`) | Done | Tracked in `AcpThread` and passed as `cursor_id` on `session/fork` |
| `AvailableCommand::Skill` & `ContentBlock::Skill` (`unstable_agent_skills`) | Done | Advertises `commands.skill`; skills rendered with `BookOpen` icon + `Skill` badge in `/slash` autocomplete, composer strip, and Command Palette; attaches removable Skill chips (or promotes `/skill-name`) and sends `ContentBlock::Skill(SkillReference)` |
| `mcp/message` (`unstable_mcp_over_acp`) | Done | Reads `capabilities.session.mcp.acp`; **ACP tunnel** mode in **Context** sheet registers unique `McpServerAcpId`s and routes inbound `MessageMcpRequest` calls via `smol`-based `McpAcpBridge` (`src/services/agent/mcp_bridge.rs`) |
| `auth/status` & `auth/status_update` (`unstable_auth_status`) | Done | Queries `auth/status` on connect when advertised, subscribes to live `auth/status_update` notifications, and surfaces the active account/auth state badge in the status bar |
| `session/status` (`unstable_session_status`) | Done | Capability-gated `Check session status` action in the sidebar `...` menu; badges remotely open sessions as `Open` (treating unknown values as `Saved` per spec) |
| `session/options` (`unstable_session_options`) | Done | Worker + `ChatAI::query_session_options` support for querying pre-open config options and advisory commands without creating or mutating a session |
| `providers/list`, `providers/set`, `providers/disable` (`unstable_llm_providers`) | Done | Auto-lists providers on connect when advertised; dedicated **LLM Providers** sheet (`src/ui/providers.rs`, TitleBar button + Command Palette) to configure protocol, base URL, and live headers or disable optional providers |

---

## Remaining Unstable ACP v2 Extensions

All core & major interactive ACP v2 unstable extensions shipped in `agent-client-protocol 5.6.1` are now implemented. Optional minor schema extensions (`unstable_end_turn_token_usage`, `unstable_speed_config_category`) can be enabled as agents standardize on them.
