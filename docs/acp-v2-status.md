# ACP v2 Client Support Matrix (`agentpool-rs`)

Status of `agentpool-rs` against **ACP v2** (`agent-client-protocol 5.10.0`).

---

## Implemented (Stable ACP v2)

| Capability / Method | Status | Notes |
| --- | --- | --- |
| `initialize` (v2 handshake & capability negotiation) | Done | Advertises `auth.terminal`, `elicitation.{form, url}`, `session.{promptSuggestions, commands.skill, rewind}`; reads `capabilities.session.*` (including `systemPrompt.mode.override`) |
| `auth/login`, `auth/logout`, `ErrorCode::AuthRequired` | Done | Supports both `AuthMethod::Agent` (`auth/login`) and `AuthMethod::Terminal` (terminal launcher + copy command) |
| `session/new`, `session/close` | Done | Captures initial `config_options` and `available_commands`; keeps multiple top-level `ActiveSession` handles open concurrently with explicit `CloseSession` |
| `session/list` | Done | Working-directory filter toggle (`This dir` / `All dirs`) + cursor pagination (`Load more`) |
| `session/resume` (`ReplayFrom::Start`) | Done | Instant in-memory switch when already open; otherwise resets target `OpenSession` before request so replayed history updates + `ReplayComplete` are captured without closing sibling sessions |
| `session/delete` | Done | Capability-gated on `capabilities.session.delete`; opens a fresh session if deleting the active one |
| `session/prompt`, `session/cancel` | Done | Sends a fresh ACP v2 `IdempotencyKey` per submission with safe **Retry prompt** reuse on transient rejection; captures `PromptResponse.message_id`, reconciles optimistic local prompts with live `user_message` echoes, and includes follow-up `MessageQueue` (steer-vs-queue) |
| `session/set_config_option` + `config_option_update` | Done | Supports **all** advertised options simultaneously: `SessionConfigKind::Select` (`Select`) and `SessionConfigKind::Boolean` (`Switch`) |
| `session/request_permission` + `$/cancel_request` | Done | Handles `ToolCall` and `Command` permission subjects; races `responder.cancellation()` to auto-dismiss cancelled requests |
| `elicitation/create` + `elicitation/complete` + `$/cancel_request` | Done | Interactive `Form` mode (all property types; schema constraints `minLength`/`maxLength`/`format`, `minimum`/`maximum`, `minItems`/`maxItems` validated before submit) + `Url` mode with automatic dismissal on `elicitation/complete` and `$/cancel_request` |
| `session/update` — Messages, Reasoning & Inline Media | Done | `UserMessage`/`Chunk`, `AgentMessage`/`Chunk` (including inline `ContentBlock::Image` lightbox/tab/save cards and inline `ContentBlock::Audio` cards with `cpal` PCM WAV playback + save), `AgentThought`/`Chunk`, Markdown + syntax highlighting + LaTeX math + native `rune-mermaid` diagrams + inline Excalidraw sketches |
| Prompt Attachments & Session Setup | Done | Encodes `ContentBlock::Image` / `Audio` / `EmbeddedResource` / `ResourceLink` per `capabilities.session.prompt`; passes `additional_directories` & `system_prompt` (`Append` or capability-gated `Override` mode) when advertised |
| `session/update` — Tool Calls & `tool_call/cancel` | Done | `ToolCallUpdate` (`title`/`name`, `kind` tag, `status`, `content` text/diff/terminal-ref/subagent-ref, clickable `locations` opening the read-only `CodeView`, `raw_input`/`raw_output` JSON, `shlens` shell flow hover cards) + `ToolCallContentChunk` + per-tool `tool_call/cancel` when `capabilities.cancel` is set |
| `session/update` — Agent-Owned Live Terminals & `terminal/cancel` | Done | `TerminalUpdate` + `TerminalOutputChunk` (base64 VT/ANSI parsed via isolated `vt100`-backed `TerminalBuffer` in `crates/agentpool-core/src/thread/terminal.rs`), rendered as live ANSI terminal cards with exit status badge and capability-gated `terminal/cancel` |
| `session/update` — Subagents (`SubagentUpdate`, `SessionMessage`, child routing) | Done | Recursive subagent routing (parent → child → grandchild) into `AcpThread::subagents`, expandable sessions sidebar tree with live status & capability-gated `session/cancel`, inline clickable `SubagentSession` cards, `SessionMessage` delegation cards, Activity branching timeline graph, and read-only breadcrumb inspection view |
| `session/update` — Context Compaction | Done | `CompactionUpdate` + `CompactionSummaryChunk` rendered as a collapsible transcript milestone |
| `session/update` — Activity, Background Work, Metadata, Usage, Plans, Commands | Done | `StateUpdate` (`Idle` / `Running` / `RequiresAction` + `background` snapshot strip with terminal/tool-call/subagent controls & sidebar/overview/activity badges), `SessionInfoUpdate`, `UsageUpdate` (tokens + cost), `PlanUpdate` (itemized & Markdown) / `PlanRemoved`, `AvailableCommandsUpdate`, `Notice`, `ReplayComplete` |
| Client-Provided `mcp_servers` (Stdio & HTTP) | Done | Configured in **Context** (`src/ui/modals/setup.rs`) and passed on `session/new`, `session/resume`, and `session/fork` when advertised via `capabilities.session.mcp.{stdio, http}` |
| Multi-Session Concurrency | Done | Worker maintains concurrent `ActiveSession` handles (`sessions: HashMap<String, ManagedSession>`) with `SessionRouting`, session-addressed `AgentRequest`s, and race-free `AgentEvent::SessionEvent { session_id, event }`; UI keeps per-session `OpenSessionState` (thread, draft composer, queue, scroll, unread) and live `Running` / `Action` / `Unread` sidebar indicators |

---

## Implemented (Unstable ACP v2 Extensions)

Enabled in `crates/agentpool-core/Cargo.toml` on `agent-client-protocol 5.10.0`:

| Capability / Extension | Status | Notes |
| --- | --- | --- |
| `session/fork` (`unstable_session_fork`) | Done | Fork from sidebar `...` menu or Command Palette once the session has a completed turn; forwards active `cursor_id` when available |
| `session/archive`, `session/unarchive` (`unstable_session_archive`) | Done | Archive/Restore action on each sidebar session row + `Archived` sidebar filter (`SessionArchiveFilter::Include`) |
| `session/set_title` (`unstable_session_set_title`) | Done | Rename session inline from the sidebar or double-click |
| `PromptSuggestionsUpdate` (`unstable_prompt_suggestions`) | Done | Clickable follow-up suggestion chips above the composer preserving verbatim `text` + `resource_link` `ContentBlock`s (including annotations and `_meta`) on submit |
| `CursorUpdate` (`unstable_session_cursors`) | Done | Tracks all announced cursors with `anchor` (`Before`/`After`) and patchable `capabilities.{fork, rewind}` in `AcpThread`; renders per-entry **Fork from here** and **Rewind to here** buttons on anchored messages |
| `session/rewind` & `SessionRewound` (`unstable_session_rewind`) | Done | Advertises `session.rewind`; sends `session/rewind` for rewindable cursors and truncates local transcript/chunk history & caches cleanly on `SessionRewound` (client- or agent-initiated) |
| `AvailableCommand::Skill` & `ContentBlock::Skill` (`unstable_agent_skills`) | Done | Advertises `commands.skill`; skills rendered distinctly in `/slash` autocomplete, composer strip, Skills Inspector, and Command Palette; attaches removable Skill chips (or promotes `/skill-name`) and sends `ContentBlock::Skill(SkillReference)` |
| `mcp/message` (`unstable_mcp_over_acp`) | Done | Reads `capabilities.session.mcp.acp`; **ACP tunnel** mode in **Context** registers unique `McpServerAcpId`s and routes inbound `MessageMcpRequest` calls via `smol`-based `McpAcpBridge` (`crates/agentpool-core/src/services/agent/mcp_bridge.rs`) |
| `auth/status` & `auth/status_update` (`unstable_auth_status`) | Done | Queries `auth/status` on connect when advertised, subscribes to live `auth/status_update` notifications, and surfaces the active account/auth state badge in the status bar |
| `quota/status` & `quota/status_update` (`unstable_quota`) | Done | Queries `quota/status` and listens to live `quota/status_update` across saved agents, rendering compact quota rings and tooltips in the status bar |
| `token_usage` (`unstable_token_usage`) | Done | Adds up the `token_usage` of each model call per turn and session; the agent's own `cumulativeUsage` (with subagents) wins for the session total |
| `session/status` (`unstable_session_status`) | Done | Capability-gated `Check session status` action in the sidebar `...` menu; badges remotely open sessions as `Open` (treating unknown values as `Saved` per spec) |
| `session/options` (stable since 5.10) | Done | Pre-open config options and advisory commands queried in the composer agent/model picker before starting a session |
| `providers/list`, `providers/set`, `providers/disable` (`unstable_llm_providers`) | Done | Auto-lists providers on connect when advertised; **LLM Providers** dialog (`src/ui/modals/providers.rs`) to configure protocol, base URL, and live headers or disable optional providers |

---

## Remaining Unstable ACP v2 Extensions

All 11 `unstable_*` ACP v2 extensions shipped in `agent-client-protocol 5.10.0` are implemented. Optional/niche extensions intentionally deferred: multimodal sub-capabilities (`image`/`audio`/`embedded_context`) on `PromptSuggestionsCapabilities` and raw `_`-prefixed vendor `ExtMethodRequest`/`ExtNotification` passthrough.
