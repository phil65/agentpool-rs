# Agent Guide (`agentpool-rs`)

Native desktop AI chat client built in Rust with **GPUI Kit (`gpui-kit 0.11`)**, **ACP v2 (`agent-client-protocol 5.6`)**, and **Merman (`merman 0.11`)** for headless Mermaid rendering.

## Module Architecture

The client separates **GPUI-free protocol/state** from **GPUI presentation**:

- **`src/services/`** *(GPUI-free)* —
  - `agent/`: ACP v2 runtime worker (`client/{mod,convert,remote,terminal_auth,tests}.rs`, generic over `ConnectTo<Client>` for stdio subprocesses, remote WebSocket/Streamable HTTP+SSE via `agent-client-protocol-http`, and in-process `Channel::duplex()` tests, concurrent multi-session `ActiveSession` map + `SessionRouting`), `smol`-based MCP-over-ACP bridge (`mcp_bridge.rs`, supporting both stdio child servers and async in-process handlers), CLI/env config & media encoding (`config.rs`), persistent agent profiles (`profiles.rs`, `Custom`/`Registry`/`Remote` + quick-connect URL auto-routing), official ACP Registry client/cache/installer (`registry.rs`), and typed events/commands (`messages.rs`). Covers `initialize`, `auth/login` + `auth/logout` + terminal auth, `session/new`, `session/close`, `session/list` (with `cwd` & archive filters + cursor pagination), `session/resume` (`ReplayFrom::Start`), `session/fork`, `session/archive`/`unarchive`, `session/set_title`, `session/delete`, `session/prompt` / `session/cancel`, `tool_call/cancel`, `terminal/cancel`, `$/cancel_request`, `session/set_config_option`, `session/request_permission`, `elicitation/create` + `elicitation/complete`, `mcp/message`, and live `session/update` notifications (`UserMessage`, `AgentMessage`, `AgentThought`, `ToolCallUpdate`, `TerminalUpdate`/`TerminalOutputChunk`, `SubagentUpdate`/`SessionMessage`, `StateUpdate`, `SessionInfoUpdate`, `UsageUpdate`, `PlanUpdate`/`PlanRemoved`, `CompactionUpdate`/`CompactionSummaryChunk`, `AvailableCommandsUpdate`, `PromptSuggestionsUpdate`, `CursorUpdate`, `ReplayComplete`).
  - `local_tools_mcp.rs`: Built-in `agentpool-local` MCP server (per-profile `local_tools` switch, MCP-over-ACP only) giving remote agents `read_file`, `list_directory`, `write_file`, `edit_file`, `run_command` on this machine, confined to the session's directories; writes and commands go through the regular permission overlay (`local_tools_approver` in `agent/client/mod.rs`) unless the profile's `local_tools_trust_agent` leaves approvals to the agent; while a question is open the call sends `notifications/progress` back through the bridge's per-request `McpNotifier` (`mcp/message` notification). Approval stays in the client on purpose: the agent's own permission prompt is text the agent writes, so it cannot vouch for the concrete path or command.
  - `workspace_mcp.rs`: Built-in opt-in `agentpool-workspace` MCP server (`WorkspaceMcpServer` + ephemeral loopback Streamable HTTP `WorkspaceMcpHttpServer` with Bearer auth) exposing workspace inspection/UI tools (`list_connections`, `list_sessions`, `read_session`, `list_agent_profiles`, `open_file_in_viewer`, `open_session_in_split`, `notify_user`) and opt-in cross-agent delegation (`ask_agent`, `cancel_agent_task`) with RAII cancel guard.
- **`src/thread/`** *(GPUI-free)* — Headless state machines: `AcpThread` (`mod.rs`, `entries.rs`), isolated `vt100` `TerminalBuffer` (`terminal.rs`), `SessionListState` & session filtering (`sessions.rs`), `MessageQueue` (`queue.rs`, steer-vs-queue), `PromptHistory` (`history.rs`), `@file` workspace scanner/matcher (`files.rs`), local `.agents/skills` & `.claude/skills` `SKILL.md` scanner (`skills.rs`), Markdown/JSON transcript exporter (`export.rs`), in-transcript search (`search.rs`), and `DebugLog` (`debug_log.rs`, direction & text filtering).
- **`src/speech.rs`** — Voice input backed by `gpui-kit/speech` (`cpal` 16 kHz mono PCM): pure-Rust WAV encoder (`encode_wav_pcm16`), `OpenAiSpeechRecognizer` (`/v1/audio/transcriptions` for OpenAI, Groq, or local `whisper-server`), `AudioClipRecognizer` (attaches WAV directly for native ACP `ContentBlock::Audio`), and `SystemRecognizer` (macOS/Windows).
- **`src/ui/`** *(GPUI presentation)* — Modular views & `DockArea` panels: `panels.rs` (`SidebarPanel` left dock, `SessionPanel` center primary & pinned side-by-side split panes, dense filterable `DebugLogPanel` bottom dock, `FileViewerPanel` right dock), `agents.rs` (connect bar, reconnect banner, Local/Remote saved profiles with `$PATH` binary availability & Remote WS/HTTP badges, ACP Registry browser tab), `providers.rs` (LLM Providers sheet), `command_palette.rs` (Cmd+K palette), `settings.rs` (persistent settings sheet with theme, font scale, voice input backend/presets, desktop notifications), `session_setup.rs` (additional directories, system prompt, built-in `agentpool-workspace` MCP + delegation toggles, and MCP servers/Registry sheet), `skills.rs` (Skills Inspector sheet for agent-advertised & local `SKILL.md` skills), `sidebar.rs` (resizable multi-session, live filter, pinned/recent & subagent tree sidebar with "Open in split"), `transcript.rs` (pane-scoped messages, clickable inline images, collapsible thoughts/tools, `Diff`, live ANSI terminal cards, `MermaidPlugin`), `lightbox.rs` (full-size image/Mermaid preview modal with Copy/Save), `file_viewer.rs` (language detection & bounded file preview loader), `composer.rs` (textarea, drag-and-drop & smart clipboard paste, attachments, inspectable skill chips, voice input `SpeechButton` + `SpeechWaveform`, inline `/slash` & `@file` autocomplete, `↑`/`↓` prompt history, config controls), `overlays.rs` (auth, permissions, elicitation `Questionnaire`, plan bar, message queue), `status_bar.rs` (connection, auth status badge, open session count, capabilities, live token/cost usage), `entry_view_state.rs`, and `elicitation.rs`.
- **`src/chat/`, `src/actions.rs`, `src/persistence.rs` & `src/handler.rs`** — Multi-connection workspace coordinator (`chat/{mod,connection,delegation,events,profiles,session_view,sessions,ui_tests}.rs` hosting `Vec<AgentConnection>` with per-connection `OpenSession` maps, depth=1 cross-agent delegation state machine, coalesced batched event processing, and off-thread settings persistence), typed GPUI `actions!` & keymap (`actions.rs`), atomic JSON persistence (`persistence.rs`), and batched `ConnectionId`-routed GPUI/worker channel bridge (`handler.rs`).

## Quick Reference Links

| Resource | Link |
| --- | --- |
| GPUI Kit Docs & Gallery | https://gpui-kit.com |
| GPUI Kit GitHub Repo | https://github.com/longbridge/gpui-kit |
| `gpui-component` Source (`src/`) | https://github.com/longbridge/gpui-kit/tree/main/crates/component/src |
| `gpui-base` Source (`src/`) | https://github.com/longbridge/gpui-kit/tree/main/crates/base/src |
| `gpui-kit-assets` (Lucide icons) | https://github.com/longbridge/gpui-kit/tree/main/crates/assets/src |
| `gpui-kit` docs.rs | https://docs.rs/gpui-kit/0.11.0/gpui_kit/ |
| `gpui-component` docs.rs | https://docs.rs/gpui-component/0.11.0/gpui_component/ |
| `gpui-base` docs.rs | https://docs.rs/gpui-base/0.11.0/gpui_base/ |
| ACP Rust SDK (`agent-client-protocol`) | https://github.com/agentclientprotocol/rust-sdk |
| ACP Rust SDK docs.rs | https://docs.rs/agent-client-protocol/5.6.1/agent_client_protocol/ |
| ACP Schema (`agent-client-protocol-schema`) docs.rs | https://docs.rs/agent-client-protocol-schema/1.22.0/agent_client_protocol_schema/v2/ |
| ACP Agent Registry (spec & `registry.json`) | https://github.com/agentclientprotocol/registry (`https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`) |
| ACP TCK (`acp-tck` — v1/v2 conformance suite & spec edge-case reference) | https://github.com/agentclientprotocol/acp-tck (tests ACP agents as a mock client; v2 rules in `src/tck/v2/conformance/`) |
| Merman (Mermaid renderer) | https://github.com/Latias94/merman |
| Merman docs.rs | https://docs.rs/merman/0.11.0/merman/ |
| Awesome GPUI (ecosystem index) | https://github.com/edo-zhou/awesome-gpui — curated list of GPUI devtools (`gpui-storybook`, `gpui-devtools`), tutorials, and reference apps (e.g. `Waku` for coding agents, `Glim` for Markdown/files) |

**Local Cargo source lookup (fastest for exact signatures):**
```bash
ls ~/.cargo/registry/src/index.crates.io-*/gpui-component-0.11.0/src/
ls ~/.cargo/registry/src/index.crates.io-*/gpui-base-0.11.0/src/
ls ~/.cargo/registry/src/index.crates.io-*/agent-client-protocol-schema-1.22.0/src/v2/
```

---

## Key `gpui-kit 0.11` Rules & Gotchas

- **Single dependency & upcoming official `gpui` crate**: Always import GPUI via `gpui_kit::*`, styled widgets via `gpui_kit::component::*`, unstyled primitives via `gpui_kit::base::*`, and bundled Lucide icons via `gpui_kit::assets::*`. Never mix different GPUI crate families (`gpui`, `gpui-pre`, `gpui-fast`, `bezel-gpui`, etc.) in `Cargo.toml`. Note: Zed is in the process of releasing its own official standalone `gpui` crate (expected soon) — keeping all imports behind the `gpui_kit` facade lets us adopt that upstream switch cleanly without rewriting imports.
- **App bootstrap**: Use `gpui_kit::application()`, `gpui_kit::init(cx)`, and `gpui_kit::open_window(...)` (which mounts `base::Root` automatically).
- **AccessKit / a11y IDs in lists & loops**: `Label::new(...)` defaults its element ID to `Location::caller()`. Always scope repeated list rows with `.id(("row-name", ix))` (with `InteractiveElement as _`) and give explicit `.id(...)` to sibling `Label`s rendered in loops, or debug builds will panic with `Duplicate a11y node id`.
- **Input widgets**:
  - Single-line text field: `input::{Input, InputState}`
  - Multi-line auto-growing text field: `input::{Textarea, TextareaState}`
  - Code editor: `input::{Editor, EditorState}`
- **Required extension traits**:
  - `gpui_kit::component::Disableable as _` for `.disabled(...)` on `Button`, etc.
  - `gpui_kit::StyledImage as _` for `.object_fit(...)` on `img(...)`.
  - `gpui_kit::InteractiveElement as _` for `.id(...)` on `div()`.
  - `gpui_kit::component::Sizable as _`, `StyledExt as _`, `ActiveTheme as _`.
- **Layout & events**:
  - `.flex_grow(1.0)` requires an `f32` argument.
  - `cx.on_window_closed(|cx, _window_id| ...)` takes 2 arguments.
  - `Theme::update(cx, |theme| ...)` syncs `gpui-base` tokens and refreshes windows automatically.
- **Markdown & Plugins**:
  - `TextView::markdown(id, content)` takes `(id, text)` (no `window, cx`) and accepts `.plugin(impl MarkdownPlugin)` (see `src/mermaid.rs` for `MermaidPlugin`).
- **Cargo features on `gpui-kit`**:
  - Enabled in `[dependencies]`: `syntect` (syntax highlighting in `TextView` & `Editor`), `speech` (microphone capture & speech widgets via `component::speech`).
  - Enabled in `[dev-dependencies]`: `test-support` (headless UI integration testing).
  - Optional: `inspector` (runtime UI inspector via `--features inspector`), `tree-sitter` / `tree-sitter-languages`, `gpui-fast`.

---

## Headless UI Testing (`gpui-kit::test`)

`gpui-kit` ships a headless UI integration test harness that renders real views, drives pointer/keyboard/scroll events, and asserts state, focus, layout, and accessibility without launching a visible window ([docs.rs `gpui_kit::test`](https://docs.rs/gpui-kit/0.11.0/gpui_kit/test/index.html), local source: `~/.cargo/registry/src/index.crates.io-*/gpui-kit-0.11.0/src/test.rs`):

- **Enable in `Cargo.toml`** under `[dev-dependencies]` (zero runtime overhead in normal builds):
  ```toml
  [dev-dependencies]
  gpui-kit = { version = "0.11.0", features = ["test-support"] }
  ```
- **Test macro**: Use `#[gpui_kit::test]` (receives `&mut gpui_kit::TestAppContext`). Import `gpui_kit` types explicitly inside test modules rather than `use gpui_kit::*;` so `gpui_kit::test` doesn't shadow Rust's `#[test]`.
- **Key helpers (`gpui_kit::test::*`)**:
  - `TestWindowExt`: `find(id)`, `try_find(id)`, `find_all(id)`, `within(scope_id)`, `render_frame(cx)`, `click` / `right_click` / `double_click` / `hover` / `scroll` / `drag_to`, `press("cmd-a", cx)`, `input("text", cx)`.
  - `TestAppContextExt`: `cx.wait_for(window_handle, timeout, |window, cx| ...)` to poll async UI state against GPUI's virtual test clock.
  - `TestSupportExt` (re-exported at `gpui_kit::TestSupportExt`): call `.test_support()` on custom elements to expose bounds/focus/text for tests (inert unless `test-support` is enabled).
  - `TestQueryExt`, `TestEventExt`, `TestInput`, `ElementSnapshot`: rich assertions and snapshot inspection on observed elements.

---

## Visual UI Inspection (`--demo` & Offscreen Screenshots)

To inspect real rendered pixels (spacing, contrast, clipping, truncation, button states) without disrupting the active desktop or touching `~/.config/agentpool-rs/`:

- **Seeded demo scenes** (`src/demo.rs`, isolated temp stores):
  ```bash
  cargo run -- --demo=full --theme=dark
  # Scenes: full | overlays | subagent | palette | agents | setup | settings | disconnected
  ```
- **Offscreen PNG capture** (`scripts/ui-snapshot.sh` via `xvfb-run` + Mesa Lavapipe + `/usr/bin/import`, saves to `target/ui-snapshots/`):
  ```bash
  scripts/ui-snapshot.sh --scene full --theme dark
  scripts/ui-snapshot.sh --all --theme light
  ```
  Then inspect the generated PNGs directly with `read_file`.
- **Optional live runtime inspector**: `cargo run --features inspector` enables `gpui-kit`'s built-in element inspector (`Cmd+Alt+I` on macOS, `Ctrl+Shift+I` on Linux/Windows).

---

## `gpui-kit 0.11` Widget Catalog

All modules below live under `gpui_kit::component::<module>`. Source links point to `https://github.com/longbridge/gpui-kit/tree/main/crates/component/src`.

### AI Chat & Agent-Oriented Widgets

| Module | Key Types | Purpose | Source |
| --- | --- | --- | --- |
| `message` | `Message`, `MessageGroup`, `MessageAvatar`, `MessageHeader`, `MessageContent`, `MessageAlignment` | Structured chat message layout | [message.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/message.rs) |
| `message_scroller` | `MessageScroller`, `MessageScrollerState` | Tail-following virtual scroller with bottom fade & jump-to-latest button | [message_scroller.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/message_scroller.rs) |
| `bubble` | `Bubble`, `BubbleGroup`, `BubbleContent`, `BubbleReactions`, `BubbleVariant` | Styled chat bubbles with variants & reactions | [bubble.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/bubble.rs) |
| `attachment` | `Attachment`, `AttachmentMedia`, `AttachmentContent`, `AttachmentTitle`, `AttachmentStatus` | File/media attachment chips & cards | [attachment.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/attachment.rs) |
| `marker` | `Marker`, `MarkerIcon`, `MarkerContent`, `MarkerVariant`, `MarkerLoadingStyle` | Status/step markers (great for tool calls & agent steps) | [marker.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/marker.rs) |
| `questionnaire` | `Questionnaire`, `QuestionnaireItem`, `QuestionnaireChoices`, `QuestionnaireChoice`, `QuestionnaireProgress` | Multi-step / multi-choice interactive prompt cards (great for elicitation) | [questionnaire](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/questionnaire) |
| `shimmer` | `ShimmerText`, `ShimmerStyle`, `ShimmerSpread` | Animated shimmer text for streaming / thinking states | [shimmer.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/shimmer.rs) |
| `collapsible` | `Collapsible` | Expand/collapse sections (ideal for reasoning/thought & tool call output) | [collapsible.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/collapsible.rs) |
| `diff` | `DiffView`, `DiffConflict`, `DiffDecoration`, `DiffGutterMarker`, `DiffSide` | Rich code diff viewer (ideal for ACP `ToolCallContent::Diff`) | [diff](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/diff) |
| `clipboard` | `Clipboard` | One-click copy-to-clipboard button with copied state | [clipboard.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/clipboard.rs) |
| `speech` | `SpeechButton`, `SpeechIndicator`, `Microphone` | Voice input (`speech` feature) | [speech](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/speech) |

### Rich Text, Code & Media

| Module | Key Types | Purpose | Source |
| --- | --- | --- | --- |
| `text` | `TextView`, `TextViewState`, `TextViewStyle`, `Text`, `MarkdownPlugin`, `FrontmatterPlugin` | Selectable Markdown & HTML rendering with custom block/inline plugins | [text](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/text) |
| `highlighter` | `SyntaxHighlighter`, `Language`, `LanguageConfig`, `SyntaxColors` | Tree-sitter / Syntect code highlighting | [highlighter](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/highlighter) |
| `label` | `Label`, `HighlightsMatch` | Accessible text label with optional secondary text & search match highlights | [label.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/label.rs) |
| `link` | `Link` | Clickable hyperlink | [link.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/link.rs) |
| `kbd` | `Kbd` | Keyboard shortcut keycap display | [kbd.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/kbd.rs) |
| `avatar` | `Avatar`, `AvatarGroup` | User/agent avatars & stacks | [avatar](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/avatar) |
| `carousel` | `Carousel`, `CarouselItem`, `CarouselPrevious`, `CarouselNext`, `CarouselPagination` | Horizontal slide carousel | [carousel](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/carousel) |

### Inputs, Forms & Controls

| Module | Key Types | Purpose | Source |
| --- | --- | --- | --- |
| `button` | `Button`, `ButtonGroup`, `ButtonIcon`, `ButtonVariant`, `ButtonRounded` | Primary, secondary, ghost, danger, outline, icon, loading buttons | [button](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/button) |
| `input` | `Input`, `InputState`, `Textarea`, `TextareaState`, `Editor`, `EditorState`, `InputGroup`, `NumberInput`, `OtpInput`, `InputToken` | Text fields, auto-growing textareas, code editor, inline tokens, number/OTP inputs | [input](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/input) |
| `select` | `Select`, `SelectState` | Dropdown selector | [select.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/select.rs) |
| `combobox` | `Combobox`, `ComboboxState` | Searchable combobox dropdown | [combobox.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/combobox.rs) |
| `checkbox` | `Checkbox` | Checkbox input | [checkbox.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/checkbox.rs) |
| `radio` | `Radio`, `RadioGroup` | Radio button group | [radio.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/radio.rs) |
| `switch` | `Switch` | Boolean toggle switch | [switch.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/switch.rs) |
| `slider` | `Slider` | Numeric range slider | [slider.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/slider.rs) |
| `rating` | `Rating` | Star rating control | [rating.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/rating.rs) |
| `color_picker` | `ColorPicker`, `ColorSelect` | Color picker popover | [color_picker.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/color_picker.rs) |
| `calendar` / `date_picker` / `time_field` | `Calendar`, `DatePicker`, `DatePickerState`, `TimeField` | Date & time pickers (re-exported at component root) | [time](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/time) |
| `form` | `Form`, `Field`, `FieldBuilder` | Structured form layout with labels & validation | [form](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/form) |
| `setting` | `Settings`, `SettingPage`, `SettingGroup`, `SettingItem` | Full settings screen framework | [setting](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/setting) |

### Layout, Chrome & Navigation

| Module | Key Types | Purpose | Source |
| --- | --- | --- | --- |
| `title_bar` | `TitleBar` | Custom client-side window titlebar (re-exported at component root) | [title_bar.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/title_bar.rs) |
| `window_border` | `WindowBorder` | Client-side window border & shadow (re-exported at component root) | [window_border.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/window_border.rs) |
| `dock` | `DockArea`, `Panel`, `DockSkin`, `PanelControl` | IDE-style dockable panels, split panes, draggable tabs | [dock](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/dock) |
| `resizable` | `ResizablePanelGroup`, `ResizablePanel`, `ResizableState`, `h_resizable`, `v_resizable` | Split views with drag handles | [resizable.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/resizable.rs) |
| `sidebar` | `Sidebar`, `SidebarHeader`, `SidebarGroup`, `SidebarMenu`, `SidebarMenuItem`, `SidebarFooter`, `SidebarCollapsible` | Collapsible app sidebar (ideal for sessions / agent list) | [sidebar](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/sidebar) |
| `status_bar` | `StatusBar` | Bottom status bar (connection, session, usage/cost) | [status_bar.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/status_bar.rs) |
| `toolbar` | `Toolbar`, `ToolbarGroup` | Action toolbar | [toolbar.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/toolbar.rs) |
| `tab` | `TabBar`, `Tab`, `TabVariant` | Tab navigation bar | [tab](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/tab) |
| `breadcrumb` | `Breadcrumb`, `BreadcrumbItem` | Breadcrumb trail | [breadcrumb.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/breadcrumb.rs) |
| `accordion` | `Accordion`, `AccordionItem` | Multi-item accordion | [accordion.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/accordion.rs) |
| `group_box` | `GroupBox`, `GroupBoxVariant` | Bordered card/group container | [group_box.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/group_box.rs) |
| `separator` | `Separator`, `SeparatorStyle` | Horizontal/vertical solid or dashed divider | [separator.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/separator.rs) |
| `scroll` | `Scrollable`, `ScrollableElement`, `Scrollbar` | Custom scrollbars & scrollable containers | [scroll](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/scroll) |
| `grid_layout` | Grid layout helpers | Responsive CSS-grid-like layout | [grid_layout.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/grid_layout.rs) |
| `stepper` | `Stepper`, `StepperItem` | Multi-step progress indicator | [stepper](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/stepper) |
| `pagination` | `Pagination` | Page navigation controls | [pagination.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/pagination.rs) |

### Overlays, Menus & Feedback

| Module | Key Types | Purpose | Source |
| --- | --- | --- | --- |
| `command` | `Command`, `CommandState`, `CommandGroup`, `CommandItem` | Cmd+K command palette (great for slash commands & agent switching) | [command](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/command) |
| `dialog` | `Dialog`, `AlertDialog`, `DialogContent`, `DialogFooter` | Modal dialogs & confirmation prompts | [dialog](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/dialog) |
| `sheet` | `Sheet`, `SheetSettings` | Slide-over side/bottom drawers | [sheet.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/sheet.rs) |
| `popover` | `Popover` | Anchored floating popover | [popover.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/popover.rs) |
| `hover_card` | `HoverCard` | Hover-triggered preview card | [hover_card.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/hover_card.rs) |
| `tooltip` | `Tooltip` | Hover tooltip | [tooltip.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/tooltip.rs) |
| `menu` | `AppMenuBar`, `ContextMenu`, `PopupMenu`, `PopupMenuItem`, `DropdownMenuPopover` | Context menus, dropdown menus, app menu bar | [menu](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/menu) |
| `native_menu` | `NativeMenu` | OS-native context menus | [native_menu](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/native_menu) |
| `notification` | `Notification`, `NotificationList`, `NotificationType` | Toast notifications | [notification.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/notification.rs) |
| `alert` | `Alert`, `AlertVariant` | Inline info/success/warning/error banners | [alert.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/alert.rs) |
| `badge` | `Badge` | Count / dot / status badge | [badge.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/badge.rs) |
| `tag` | `Tag`, `TagVariant` | Compact colored pills/tags | [tag.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/tag.rs) |
| `empty` | `Empty`, `EmptyHeader`, `EmptyMedia`, `EmptyTitle`, `EmptyDescription` | Empty-state placeholder | [empty.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/empty.rs) |
| `progress` | `Progress`, `ProgressCircle` | Linear & circular progress bars | [progress](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/progress) |
| `spinner` | `Spinner` | Loading spinner | [spinner.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/spinner.rs) |
| `skeleton` | `Skeleton` | Placeholder loading skeleton | [skeleton.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/skeleton.rs) |

### Data Display & Visualization

| Module | Key Types | Purpose | Source |
| --- | --- | --- | --- |
| `list` | `List`, `ListState`, `ListItem`, `ListSeparatorItem` | Virtualized selectable/searchable list | [list](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/list) |
| `searchable_list` | `SearchableListState`, `SearchableVec`, `SearchableGroup` | Filterable list backing store | [searchable_list.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/searchable_list.rs) |
| `virtual_list` | `VirtualList`, `VirtualListScrollHandle`, `h_virtual_list`, `v_virtual_list` | Variable-size virtualized list (re-exported at component root) | [virtual_list.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/virtual_list.rs) |
| `table` | `DataTable`, `Column`, `ColumnGroup`, `ColumnSort`, `TableSelection` | Virtualized data grid with sorting & fixed columns | [table](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/table) |
| `tree` | `Tree` | Expandable tree view (ideal for workspace files / subagent hierarchy) | [tree.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/tree.rs) |
| `description_list` | `DescriptionList`, `DescriptionItem` | Key-value metadata list | [description_list.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/description_list.rs) |
| `chart` | `AreaChart`, `BarChart`, `LineChart`, `PieChart`, `CandlestickChart` | Built-in data charts | [chart](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/chart) |
| `plot` | `Plot`, `Dot`, `CrossLine`, `Tooltip` | Low-level plotting primitives | [plot](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/plot) |

### Theming & Utilities

| Module | Key Types | Purpose | Source |
| --- | --- | --- | --- |
| `theme` | `Theme`, `ThemeMode`, `ThemeConfig`, `ThemeSet`, `ThemeRegistry`, `ActiveTheme`, `ColorName`, `MotionTokens` | Theme management & semantic color/radius/motion tokens | [theme](https://github.com/longbridge/gpui-kit/tree/main/crates/component/src/theme) |
| `history` | Undo/redo history utilities | State history tracking | [history.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/history.rs) |
| `global_state` | `GlobalState` | Shared component-layer global state | [global_state.rs](https://github.com/longbridge/gpui-kit/blob/main/crates/component/src/global_state.rs) |
