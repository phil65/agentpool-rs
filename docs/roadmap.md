# Roadmap & Next Steps (`agentpool-rs`)

Prioritized plan for evolving `agentpool-rs` from its current ACP v2 foundation into a full-featured desktop ACP client. For current protocol coverage, see [docs/acp-v2-status.md](file:///home/phil65/dev/oss/agentpool-rs/docs/acp-v2-status.md); for architecture details, see [docs/architecture.md](file:///home/phil65/dev/oss/agentpool-rs/docs/architecture.md).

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

## Milestone 4: Agent-Owned Live Terminals *(Done)*

**Goal:** Render live streaming command output and exit status for ACP v2 `TerminalUpdate` / `TerminalOutputChunk`, with per-terminal `terminal/cancel`.

- **Backend-Agnostic Terminal Buffer** ([src/thread/terminal.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/terminal.rs)): Pure-Rust `vt100 0.18` (MIT) isolated behind `TerminalBuffer` (`feed`, `replace`, `clear`, `resize`, `lines`, `plain_text`) with 1,000-line scrollback, ANSI 16/256/truecolor RGB, `\r` progress-bar overwrites, and bare-LF normalization. All `vt100` types remain private to this file so swapping to `libghostty-vt` later is a single-file change.
- **ACP v2 Protocol & Thread State** ([src/services/agent/messages.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/messages.rs), [src/services/agent/client.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/client.rs), [src/thread/mod.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/mod.rs)): Handles `SessionUpdate::TerminalUpdate` (command, cwd, size, authoritative output snapshot, `exitStatus`, `capabilities.cancel`), `SessionUpdate::TerminalOutputChunk` (base64 decoded), and `AgentRequest::CancelTerminal` (`terminal/cancel`), storing `TerminalState` keyed by `terminal_id` on `AcpThread` and triggering targeted `ThreadChange::Updated(ix)` remeasurements for referencing tool calls.
- **Live Terminal Card UI** ([src/ui/transcript.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/transcript.rs), [src/ui/entry_view_state.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/entry_view_state.rs)): Auto-expands tool calls containing `ToolCallBlock::Terminal` with a dark monospace ANSI viewport, command/cwd header, live Running spinner or exit code / signal badge, Copy button, and capability-gated Cancel button.

---

## Milestone 5: Subagent Routing & Multi-Session Concurrency *(Done)*

**Goal:** Support hierarchical ACP v2 subagent transcripts with recursive sidebar tree navigation, read-only subagent inspection, and concurrent top-level sessions.

- **Subagent Threads *(Done)*:**
  - Handles `SessionUpdate::SubagentUpdate`, `SessionUpdate::SessionMessage`, `SessionUpdate::SessionMessageChunk`, and recursive child/grandchild `session_id` routing in [src/services/agent/client/mod.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/client/mod.rs) and [src/thread/mod.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/mod.rs), plus per-subagent `session/cancel` (`AgentRequest::CancelSubagent`) when `capabilities.cancel` is granted.
  - Expandable Sessions Sidebar tree ([src/ui/sidebar.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/sidebar.rs)) with live status indicators, nested child indentation, and inline Cancel; auto-expanded `ToolCallBlock::SubagentSession` cards and `SessionMessage` delegation cards in [src/ui/transcript.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/transcript.rs); and read-only breadcrumb inspection view in [src/chat/mod.rs](file:///home/phil65/dev/oss/agentpool-rs/src/chat/mod.rs).
- **Multi-Session Concurrency & Module Decomposition *(Done)*:**
  - Split `src/services/agent/client.rs` into `client/{mod,convert,terminal_auth,tests}.rs` and `src/chat.rs` into `chat/{mod,connection,session_view,ui_tests}.rs`.
  - Worker keeps multiple open top-level `ActiveSession` handles (`sessions: HashMap<String, ManagedSession>`) with unified `SessionRouting`, session-addressed `AgentRequest`s, explicit `CloseSession`, and race-free `AgentEvent::SessionEvent { session_id, event }`.
  - Foreground `handler.rs` drains up to 64 ready events per GPUI wakeup; `ChatAI` maintains per-session `OpenSession` state (composer draft, queue, thread, scroller, unread badge) with instant in-memory switching and live `Running` / `Action` / `New` sidebar indicators + `Close open session` in the `...` menu.

---

## Milestone 6: Unstable ACP v2 Extensions & Desktop UX Polish *(Mostly Done)*

**Goal:** Opt in to high-value upcoming ACP v2 extensions as agents adopt them, polish desktop ergonomics, and track upstream GPUI releases.

- **Implemented:**
  - `session/fork` (`unstable_session_fork`) — fork session from sidebar or Command Palette (passing active `cursor_id` when available)
  - `session/archive` / `session/unarchive` (`unstable_session_archive`) + sidebar `Archived` filter
  - `session/set_title` (`unstable_session_set_title`) — inline session renaming in the sidebar
  - `PromptSuggestionsUpdate` (`unstable_prompt_suggestions`) — clickable follow-up suggestion chips above the composer
  - `CursorUpdate` (`unstable_session_cursors`) — tracked in `AcpThread` and passed on `session/fork`
  - **Client-side `mcp_servers` pass-through** (Stdio, HTTP, and **ACP tunnel**) in the **Context** sheet (`session_setup.rs`)
  - **ACP Agent Skills** (`unstable_agent_skills`) — advertises `commands.skill`, receives `AvailableCommand::Skill`, displays skills distinctly in `/slash` autocomplete, composer strip, and Command Palette (`BookOpen` icon + `Skill` badge), attaches selected skills as removable composer chips (or auto-promotes `/skill-name`), and invokes them via `ContentBlock::Skill(SkillReference)`
  - **MCP over ACP** (`unstable_mcp_over_acp`) — reads `capabilities.session.mcp.acp`, registers unique `McpServerAcpId`s on `session/new`, `session/resume`, and `session/fork`, and serves inbound `mcp/message` requests via a GPUI-free `smol`-based `McpAcpBridge` (`src/services/agent/mcp_bridge.rs`) with automatic child-process cleanup on disconnect
  - **Auth Status, Session Status/Options & LLM Providers** (`unstable_auth_status`, `unstable_session_status`, `session/options`, `unstable_llm_providers`) — live `auth/status` + `auth/status_update` badge in the status bar, `session/status` check & remote `Open` badge in the sidebar, `session/options` pre-open query support, and a dedicated **LLM Providers** sheet (`src/ui/providers.rs`) for `providers/list`, `providers/set`, and `providers/disable`
  - **Release Automation** (`.github/workflows/release.yml`) — tag-verified (`v*`) release workflow building Linux (`x86_64`), macOS (`aarch64`), and Windows (`x86_64`) archives with `SHA256SUMS.txt`, GitHub Release publishing, and crates.io OIDC Trusted Publishing
  - **Cmd+K / Ctrl+K Command Palette** (`src/ui/command_palette.rs`) for jumping across actions, slash commands, agent skills, profiles, and sessions
  - **Persistent Settings & Atomic Persistence** (`src/persistence.rs`, `src/settings.rs`, `src/ui/settings.rs`, `src/ui/session_setup.rs`) — atomic temp-file + `sync_all` + `rename` writes for `settings.json` & `agents.json`, toggleable persistent `McpServerPreset`s in `settings.json`, plus per-profile `default_config_options` auto-apply & save
  - **Typed GPUI Actions & Keymap** (`src/actions.rs`, `src/chat/mod.rs`, `src/ui/command_palette.rs`) — cross-platform workspace shortcuts (`Cmd/Ctrl+K/N/W/B/,/O/L`, `Cmd/Ctrl+Shift+N/F/A/M/D/T`, `Ctrl+Tab`, context-scoped `Escape`) wired via `actions!` + `FocusHandle` and surfaced live as `Kbd` badges inside the Command Palette
  - **Multi-Connection Workspaces** (`src/chat/connection.rs`, `src/chat/mod.rs`, `src/handler.rs`, `src/ui/sidebar.rs`, `src/ui/status_bar.rs`) — host multiple live ACP v2 agents side-by-side (`connections: Vec<AgentConnection>`), each with its own subprocess/worker, `cwd`, capabilities, session catalog, open sessions, and debug log; sidebar **Agents** switcher with live `Running` / `Action` / `New` background indicators, Command Palette switching, `Ctrl+Tab` cycling, and clean per-connection disconnect + task teardown
  - **Official MCP Registry Crate & Browser** (`crates/mcp-registry`, `src/ui/session_setup.rs`) — standalone GPUI-free workspace crate (`mcp-registry`) with typed `2025-12-11` schema models, runtime-agnostic `v0.1` REST client (`list_servers`, `list_versions`, `get_latest`), and command/URL/template-variable resolver (`npx`, `uvx`, `docker`, `dnx`, `streamable-http`/`sse`); wired into a 2-tab **Session Context & MCP Servers** sheet with live search, runtime `$PATH` checks, inline required-secret configuration, and one-click `McpServerPreset` addition (Stdio / HTTP / ACP tunnel)
  - **Registry Polish** (`src/services/agent/registry.rs`, `src/ui/agents.rs`) — locally cached agent icons, binary cache size indicator, one-click "Clear cache" / reinstall, and off-thread `PATH` binary/runtime availability indicators (`Ready`, `Not on PATH`, `Needs npx`/`Needs uvx`) in the Agents Manager
  - **Desktop UX Polish** — streamlined sessions sidebar (all-directory catalog with default collapsible **Group by directory** view + `Flat` toggle and collapsed folder state persisted in `settings.json`, per-folder `+` new-session button, ACP v2 `additional_directories` `+N` badges, agent-scoped **Pinned** grouping on top, live session search/filter, direct Archive/Restore button + `...` extended options popup menu for Fork, Rename, Archive/Restore, Export, Check Status, Delete), per-session `cwd` routing for `@file` autocomplete and transcript export, **auto-connect default agent on startup** (toggleable in Settings), one-click **Copy** buttons on user & assistant messages, **Image & Mermaid lightbox modal** (`src/ui/lightbox.rs`) with full-size preview, **Copy image**, and **Save...**, **Markdown & JSON transcript export** (`src/thread/export.rs`), **drag-and-drop file attachments + smart `Cmd/Ctrl+V` clipboard image/file paste**, inline **`@file` workspace mention autocomplete** (`src/thread/files.rs`), **prompt history (`↑`/`↓`)** (`src/thread/history.rs`), **one-click Reconnect** with automatic session resume, **in-transcript search (`Cmd/Ctrl+F`)** (`src/thread/search.rs`), **responsive narrow-window sidebar auto-collapse** below `840px`, **remembered window size & Compact/Default/Large text scale** in Settings, **toggleable desktop OS notifications** (`src/notifications.rs`), and tactile pointer-cursor / outline / hover feedback across all buttons and Catppuccin themes
  - **Hardening, Async Architecture & Packaging *(Done)*** — non-blocking spawned-RPC ACP worker, async multiplexed `smol::process` MCP-over-ACP bridge, coalesced 64-event batch processing, lazy `Arc<[TerminalLine]>` terminal buffer + 200-row DOM cap, zero-clone `CachedText` transcript + scoped IDs + single-decode image cache, off-thread Mermaid rendering + bounded LRU, off-thread registry/file/settings I/O + streaming SHA-256/bounded extraction, `O(1)` `AcpThread` indices, modular `chat/` split, `agentpool-rs` crates.io publish (`v0.1.0`), and GitHub Actions CI (`clippy -D warnings`, `cargo test`, macOS check).

---

## Milestone 7: Live Agent Verification, Split-Pane Workspace & Long-Term Ideas *(In Progress)*

- **Automated Live Real-Agent Smoke Testing:**
  - **Layer 1 (GPUI-free protocol smoke test)** and **Layer 2 (headless GPUI UI smoke test wired to the real ACP worker)** — `#[ignore]` tests in `src/services/agent/client/tests.rs` and `src/chat/ui_tests.rs` spawning real `agentpool serve-acp <tmp.yml> --agent smoke_agent --max-protocol 2 --no-skills` with `model: test` + `storage.providers: [{ type: memory }]` (zero API keys, zero spend, zero side effects on user configs), or any custom agent via `ACP_SMOKE_AGENT="..."`.
  - Run manually via `cargo test live_smoke -- --ignored --nocapture`.
  - Checklist: live ACP v2 handshake, `session/new` (including multi-directory spawns), `session/list` (`cwd` + `additional_directories`), `session/prompt` streaming & echo reconciliation, `session/set_title`, `session/fork`, `session/archive`/`unarchive`, `session/resume`, `session/delete`, `auth/status`, `session/status`, `providers/list`, subagent trees, live ANSI terminals, and MCP-over-ACP stdio tunneling against `agentpool serve-acp`, `claude-agent-acp`, and `codex-acp`.
- **Remote ACP Transport (`agent-client-protocol-http 5.6`) *(Done)*:**
  - WebSocket (`ws://`/`wss://`) and Streamable HTTP/SSE (`http://`/`https://`) transport via a Tokio-bridged `RemoteAcpTransport` ([src/services/agent/client/remote.rs](file:///home/phil65/dev/oss/agentpool-rs/src/services/agent/client/remote.rs)) keeping the rest of `agentpool-rs` on `smol`.
  - Persisted `AgentSource::Remote` profiles (`url`, optional `bearer_token` sent as `Authorization: Bearer ...`, custom HTTP headers) in `agents.json`, Local/Remote mode toggle + `Remote WS`/`Remote HTTP` & `Bearer` badges in **Manage ACP Agents**, plus automatic URL detection in the quick-connect bar and `--agent` / `ACP_AGENT` CLI flags.
  - Verified end-to-end over real loopback TCP sockets for both WebSocket and Streamable HTTP/SSE with Bearer token & custom header enforcement.
- **Skills Inspector & Local Skills Discovery *(Done)*:**
  - Headless local scanner ([src/thread/skills.rs](file:///home/phil65/dev/oss/agentpool-rs/src/thread/skills.rs)) discovering `.agents/skills/*/SKILL.md` and `.claude/skills/*/SKILL.md` (project & user scopes) with zero-dependency YAML frontmatter parsing, running off-thread whenever the active session's `cwd` changes.
  - Dedicated **Skills Inspector** sheet ([src/ui/skills.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/skills.rs), accessible from the composer button and `Cmd/Ctrl+K` Command Palette) plus clickable composer skill chips that open `SKILL.md` in the read-only syntax-highlighted Markdown `Editor` sheet ([src/ui/file_viewer.rs](file:///home/phil65/dev/oss/agentpool-rs/src/ui/file_viewer.rs)).
- **Desktop UX Power Features:**
  - **Dockable Multi-Pane Workspace (`gpui-kit` `dock::DockArea` + `DockSkin`) *(Phase 1 & 2 Done)*:**
    - `DockArea` + `DockSkin` hosting a resizable Left `SidebarPanel`, Center `SessionPanel` (zero-chrome single-pane default, side-by-side split panes for sessions, parallel live agents, or parent + subagent transcripts with independent scroll & per-pane quick-reply composers), Right `FileViewerPanel` (docked read-only syntax-highlighted `Editor` for clicked files & `SKILL.md`), and collapsible Bottom `DebugLogPanel` (live ACP JSON-RPC traffic log), with dock open/size state persisted in `settings.json`.
    - *Phase 3 (next):* drag-a-session from the sidebar directly into any split edge (`DockEvent::DragDrop`) and split/focus keyboard shortcuts (`Cmd+\`, `Cmd+1..9`).
- **Long-Term Configuration & Ecosystem Vision *(Exploratory)*:**
  - **Optional `agentpool` YAML Agent-Configuration Schema Adoption:** explore supporting `agentpool`'s unified YAML manifest schema (`agentpool.yml` — `agents`, `mcp_servers`, `storage`, `skills`, `system_prompts`, etc.) alongside or as an evolution of `agents.json` so users can share one declarative agent/pool configuration across `agentpool` CLI, `agentpool serve-acp`, and `agentpool-rs` (including editing/validating native + external ACP agents directly from the desktop UI).
  - **Syntax Highlighting & Upstream GPUI:**
    - Staying on `syntect` during rapid development (pure Rust, fast clean builds, 150+ languages, zero C/C++ build deps). Re-evaluate swapping the `Cargo.toml` feature to `gpui-kit`'s `tree-sitter` / `tree-sitter-languages` backend once feature velocity stabilizes (1-line feature change).
    - Track Zed's standalone `gpui` crate release and adopt it cleanly through `gpui-kit`.

---

## MCP Server Backlog *(Open, 2026-12-30)*

What is agreed or waits for something, for `agentpool-mcp`. Next first.

- [x] **Pictures and sound in an answer** *(2026-12-30)*. They come as MCP content after the text, up to 3.5 MB each and 8 MB in all, and
  each is a file for a week, which is all that `run_script` gets (`agentpool-service/src/media.rs`).
- [x] **Pictures that tools return** *(2026-12-30)*. The last 10 of a prompt are files too, but only named, never content. That is what comes from
  real agents: on that day none of Codex, Claude Code and Antigravity put a picture into its answer. Codex sends a generated one as content
  of the tool call. Those of kind `read` don't count (Claude Code sends each image it looks at). The core passes the data on as an event
  (`ToolCallMedia`); no thread keeps it, and the app shows `[image: image/png]` as before.
- [x] **What a running prompt has used** *(2026-12-30)*. `running_prompts`, `ask_agent` and scripts tell the context of the session, the
  tokens of the prompt and the cost of the session, as far as the agent does. `agent_info` keeps what belongs to the account: the quota.
  The tokens of a whole session are left out: only Claude Code tells them, and what the core counts begins anew when a session is opened again.
- [x] **Permissions answered by the server** *(2026-12-30)*. In a review, Gemini asked for every small command: the user allowed 16 of 16, and the 17th question never got to them.
  - `"permissions": "allow" | "ask"` for each agent in `agents.json`, `ask` without it. The core answers a permission request with the agent's own option to allow it once
    (`client/hooked/permissions.rs`), so it works for every agent, for the app too, and needs no flag of theirs. The file is read for each request.
  - **Hooks come first**: what a hook refuses stays refused, so "all but `rm -rf`" is a hook and no third value.
  - **Only what is known is allowed**, else the user is asked: a turn runs that a prompt has begun and nobody has cancelled, the session is its own or that of a subagent the agent has told of in it, the kind
    of the tool call is known and no change of mode (Claude Code and Codex have plans approved that way), there is one option to allow it once and one to refuse, all hooks had their say, and
    the file says it of the agent as it was started; and all that still when the answer is given. The price: Codex asks for more permissions for a turn with two options to allow it once, and that still goes to the user.
  - **For one prompt** only `ask`, in `ask_agent` and in `ask` of `run_script`. `allow` as an argument was dropped: any model could give another agent free rein with it.
  - **To see it afterwards**: `permissions_allowed` in answers, `running_prompts` and scripts; `past_sessions` has the commands.
  - Not done: the switch in the app's dialog, which keeps the field meanwhile. `auto_approve.rs` stays as it is: some of its flags also turn the agent's sandbox off.
  - An idea: a hook that says `{"decision": "ask"}`, for "all but this, for that ask me".
- [ ] **A question that didn't reach the user** *(seen once, 2026-12-30, 15:32; server 0.13.0, Claude Code 2.1.358)*. A background `ask_agent` was `input_required` with a permission, the 17th of its
  task. Claude Code showed that state but no dialog, and its log has no elicitation for it, after 16 that were asked and answered the same way. No fixed limit, it seems: another session had 18. Which side
  lost it is not known. When it happens again: `tasks/get` by hand, whether `inputRequests` has the question. `cancel_prompt` and asking on in the session helped.
- [ ] **Skills in a prompt** *(waits for an agent that takes them)*. ACP's `skill` block only names a skill the agent has, and is
  unstable. On 2026-12-30 neither Codex nor Claude Code nor Antigravity told `session.prompt.skill`. Then:
  - `skills: ["cross-review"]` in `ask_agent` and in `ask` of `run_script`; the core sends them for the app already (`prompt_content_blocks`);
  - `agent_info` lists the skills of an agent, with `search`. The list belongs to a session and its folder, so it takes a `cwd` and opens one;
  - an unknown skill is an error with similar names before anything runs; so is an agent without the capability. The skill is never pasted
    into the prompt quietly instead. More than one only with `skill.inline`.
  - Until then: "use the skill cross-review" in the prompt.
- [ ] **The app's own agents through the server** *(to be decided once the shared sessions are in use)*, so that they outlive the app. Missing for it:
  `session/new` and the agent's own `session/list` for viewers, logins through the server, and the app's MCP servers, hooks and local tools
  for each client. See [shared-sessions.md](shared-sessions.md).
- [ ] **Shared sessions, small things**: a mark where a long replay was cut; who has answered or prompted (ACP has no field for it); perhaps a
  time limit for a question that waits for the app while nobody looks.

---

## Review Follow-Ups *(Proposals, 2026-11-30)*

Outstanding ideas from the bugs/architecture/performance review whose fixes landed on
2026-11-30 (delegation correlation and depth guard, workspace-level notify policy, tool-call
Markdown caching, single-flight Mermaid rendering, `.gitignore`-aware `@file` scanning, themed
terminals). None of these is a known bug; each is a proposal, roughly by expected payoff.

### Architecture
- **Split `ChatAI` further into entities.** Per-connection state (`AgentConnection`, its open
  sessions and session catalog) could live in `Entity<AgentConnection>` so the sidebar and status
  bar observe only the connection they show. Today any workspace-level change on any connection
  redraws every panel.
- **Backpressure and worker-side coalescing.** The agent → UI channel is unbounded. A chatty agent
  plus a busy UI thread grows memory without limit. Proposal: merge consecutive
  `AgentMessageChunk` / `AgentThoughtChunk` / `TerminalOutputChunk` events for the same target
  in the worker before sending, then bound the channel.
- **Delegated connection lifecycle.** Connections spawned by `ask_agent` stay open until closed by
  hand. Proposals: mark them in the sidebar (badge) and close them after an idle period. Also
  track per session whether the workspace MCP server is attached, so `ask_agent` with an explicit
  `session_id` could target a user session that has no workspace MCP (today only sessions opened
  by `ask_agent` are accepted).
- **Delegation turn boundaries.** `DelegationPhase::Running` records `entries_before` as an entry
  index. A reset of the session mid-turn (resume/replay) makes it stale. Use the prompt's
  `message_id` (from `PromptAccepted`) to find the turn's first entry instead.

### Performance
- **Virtualize the sidebar session list and the debug log panel.** Both are now only rebuilt when
  their data changes, but they still lay out every row (hundreds of sessions with pagination; up to
  500 log entries, cloned per render).
- **Incremental terminal snapshots.** `TerminalBuffer::lines()` rebuilds every scrollback line
  (up to 1000) whenever the buffer is dirty, once per frame while a command streams. Only the
  changed tail needs rebuilding.
- **Mermaid while streaming.** The render queue keeps only the newest prefix, but a diagram still
  renders intermediate versions whenever a render finishes while it grows. Deferring until the
  code fence closes or the turn goes idle would render it once.
- **Git status and directory reads.** `load_git_status` / `load_git_changes` run `git` on GPUI's
  background executor and can occupy its threads for seconds in large repositories. Move them to
  `smol::unblock` (or a dedicated thread) and drop superseded refreshes.

### Robustness & Security
- **`open_file_in_viewer` path scope.** Agents may open any absolute path in the viewer. The content
  is shown only to the user, never returned to the agent, but limiting it to the workspace roots
  (or asking first) would be safer.
- **Bearer token generation.** `generate_bearer_token` mixes `/dev/urandom` and `RandomState`
  by hand; `getrandom` (already in the dependency tree) is the simpler, portable source.
- **`@file` index freshness.** The workspace file list is rescanned only when the session's `cwd`
  changes, so files created later are missing from autocomplete until then. Rescan on turn idle, or
  watch the directory. With the 5000-file cap the walk is depth-first by name, so a
  breadth-first walk would surface shallow files first in huge trees.

### Testing
- **Cached-view coverage.** `TestWindowExt::render_frame` refreshes the window, so no UI test can see
  a view that fails to invalidate. An upstream `gpui-kit` helper that draws without refreshing would
  let UI tests assert rendered output under the dock's view caching.

### From the `acp-agent` CLI comparison *(2026-11-30)*

Ideas taken from [`acp-agent`](https://github.com/OpenInsightDev/acp-agent), a CLI that installs,
runs and serves ACP Registry agents. Done: agent stderr in the debug log (`ERR`) and under
connection errors, and the per-profile **Auto-approve** switch for registry agents
(`src/services/agent/auto_approve.rs`, flags from its `yolo-modes.json` catalog). Still open:

- **Missing package runners.** *(Basic version done: registry agents whose `npx` / `uvx` runner is
  not on `PATH` show "Needs Node.js (npx)" / "Needs uv (uvx)" in the registry browser and on saved
  profiles, and connecting fails with an install hint instead of a spawn error.)* Still open:
  `acp-agent`'s fallback of running npm packages through `deno x` when npm is missing, and offering
  to install the toolchain.
- **Safe binary updates and cache cleanup.** Installs are kept per version, but old versions are
  never removed, and nothing guards a running agent's executable against a concurrent install.
  `acp-agent` installs and verifies the new version first, removes older ones afterwards, and
  takes file locks around publishing and removing.
- **Remote readiness.** Servers started with `acp-agent serve` expose `GET /readyz` (`503` plus the
  last launch failure). Remote profiles could show a health badge from it, but only those servers
  offer it.
- **Upstream: stderr lost on early exit.** In `agent-client-protocol` 5.6, if an agent exits
  before the first write, the write fails with a broken pipe and `AgentProcess::supervise` returns
  that error without draining stderr; its captured tail is only attached on the child-exit path.
  We replace the bare error with a hint naming the command to run by hand
  (`explain_agent_exit`). The proper fix is upstream: attach the stderr tail on that path too
  ([agentclientprotocol/rust-sdk#531](https://github.com/agentclientprotocol/rust-sdk/issues/531));
  remove the workaround once a release with the fix is out.
