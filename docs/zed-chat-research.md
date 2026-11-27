# Zed Chat & ACP Architecture Research

Research notes from inspecting `zed-industries/zed` (`main`) and comparing it against `agentpool-rs` (`chatai`).

## 1. Crate Layering & Data Flow

Zed splits its chat/agent stack across five main workspace crates, converging on **ACP v2 schema types** as the internal lingua franca:

| Crate | Role | Key Types / Files |
|---|---|---|
| `crates/agent_servers` | Spawns and communicates with external ACP agents over stdio/JSON-RPC; translates **ACP v1 -> v2** at the boundary so everything upstream speaks a single protocol model. | `acp/v1.rs`, `acp/v2.rs`, `acp/transport.rs`, `acp/session_updates.rs`, `acp/terminal_updates.rs`, `acp/auth_status.rs`, `acp/debug_log.rs` |
| `crates/agent` | Zed's native LLM agent. Implements the same `AgentConnection` trait as external ACP servers. | `NativeAgentServer`, `ThreadStore` |
| `crates/acp_thread` | Conversation state machine and session model. Owns entries, streaming chunks, tool calls, permissions, elicitations, subagents, plans, terminals, and token usage. | `AcpThread`, `AgentConnection` trait, `AgentThreadEntry`, `ToolCall`, `ElicitationStore`, `SessionSubmissions` |
| `crates/markdown` + `crates/mermaid_render` | GPUI markdown renderer with background parsing, tree-sitter syntax highlighting, cross-block selection, HTML fallback, and Mermaid diagram rendering. | `Markdown`, `MarkdownElement`, `MermaidState` |
| `crates/agent_ui` | Chat panel UI, virtualized message list, per-entry view state, composer, selectors, diff pane, subagent cards, and message queue. | `AgentPanel`, `ConversationView`, `ThreadView`, `EntryViewState`, `MessageEditor`, `MessageQueue` |

### End-to-End Flow

```
MessageEditor
  -> ThreadView
    -> Entity<AcpThread>
      -> Rc<dyn AgentConnection>
        -> agent_servers (ACP v1/v2 transport) OR native agent
      <- session updates mutate AcpThread entries & emit AcpThreadEvent
    <- EntryViewState syncs per-entry UI state & ListState splices/remeasures
```

## 2. How Decoupled Is Zed's Chat?

Logically well-layered, **not extractable as standalone crates**, and **all chat crates are `GPL-3.0-or-later`** (whereas `agentpool-rs` is `MIT`):

- **`acp_thread` is not headless:** It depends directly on `gpui`, `ui`, `markdown`, `project`, `language`, `multi_buffer`, `buffer_diff`, `terminal`, `action_log`, and `settings`. `AcpThread` is a GPUI `Entity`, and `ToolCall` stores `Entity<Markdown>` and `Entity<Terminal>` directly.
- **`agent_ui` is tightly coupled to Zed's editor/workspace:**
  - `MessageEditor` is a full `editor::Editor` with creases (`ui/mention_crease.rs`) for `@`-mentions and editor completion providers for slash commands.
  - Tool call diffs embed `MultiBuffer` + `BufferDiff`; terminal tool output embeds `TerminalView`.
- **`markdown` depends on `language` (`LanguageRegistry` / tree-sitter), `theme`, `ui`, and `settings`**, so it cannot be dropped in without pulling much of Zed.

**Conclusion:** Do not vendor/import Zed crates. Instead, adopt the **architectural boundaries**, **state machines**, and **permissive third-party crates** on top of our `gpui-kit` + `agent-client-protocol` stack.

## 3. Third-Party Libraries Zed Uses

Comparison against our current `Cargo.toml`:

| Area | Zed (`main`) | `agentpool-rs` | Notes |
|---|---|---|---|
| ACP SDK | `agent-client-protocol =5.5.1` (`schemars`, `unstable`, `unstable_protocol_v2`) | `agent-client-protocol 5.6.1` (`process`, `unstable_protocol_v2`) | We are already on a newer SDK with v2 enabled. |
| Mermaid | `merman` via `crates/mermaid_render` (`svg`, `layout-cytoscape`, selective `diagram-*`) | `merman 0.11.0` (`png`, `system-fonts`) via `MermaidPlugin` | Zed caches rendered diagrams by content (`MermaidState`) separately from per-block zoom/pan state (`mermaid_views`). |
| Markdown / HTML | `pulldown-cmark 0.13.0`, `html5ever 0.39`, `markup5ever_rcdom 0.39`, `linkify 0.10.0`, `stacksafe 1.0` | `gpui-kit` `TextView` + `markdown 1.0.0` | `stacksafe` prevents stack overflows on deeply nested LLM-generated markdown. |
| Diffs | `diffy 0.4.2` (+ internal `streaming_diff`, `buffer_diff`) | None yet | `diffy` is lightweight and permissive for rendering tool call diffs. |
| Streaming JSON | `serde_json_lenient 0.2` | `serde_json 1.0` | Useful for displaying partial/streaming tool arguments. |
| Fuzzy search | `fuzzy_nucleo` (Nucleo) | None yet | Useful for `@`-mentions, slash commands, model/session pickers. |
| Caching / Containers | `lru`, `heapless`, `smallvec`, `async-channel`, `postage` | `async-channel` | `lru` is handy for diagram/image/attachment caches. |

## 4. Core Data Model & Patterns Worth Adopting

### A. Typed `AcpThread` State Machine + `AgentConnection` Boundary

In Zed, `AcpThread` owns the protocol/conversation state independently of how it is rendered:

```rust
pub enum AgentThreadEntry {
    UserMessage(UserMessage),
    AssistantMessage(AssistantMessage), // chunks: Vec<AssistantMessageChunk::Message | Thought>
    SessionMessage(SessionMessage),
    ToolCall(ToolCall),
    Elicitation(ElicitationEntryId),
    ContextCompaction(ContextCompaction),
}
```

And `AgentConnection` abstracts over any backend (ACP v2, ACP v1 adapter, or future in-process/native agent) so the thread and UI only ever deal with one contract.

For `agentpool-rs`, replacing the flat `Vec<UiMessage>` in `src/chat.rs` with a dedicated `Thread` / `AcpThread` model (and moving event application out of `ChatAI::handle_agent_event`) separates protocol semantics from GPUI layout.

### B. `EntryViewState` + `ListState` Coordination

Both Zed and `agentpool-rs` use GPUI's `ListState` (`ListAlignment::Bottom`, tail-following, `splice`). Zed keeps a parallel `EntryViewState` that owns **UI-only state** per entry:

- Expanded/collapsed sets for tool calls, thinking blocks, compactions, and subagent cards.
- **Auto-expanding streaming thoughts:** Automatically expands the currently streaming thought block and collapses it once output moves to text/tool calls (unless the user manually toggled it).
- **Lazy materialization (`Live` / `Restore` / `Materialize`):** Skips building heavy child views (large diffs, terminals, raw JSON) for collapsed entries during thread restore until the user expands them.
- **Targeted remeasurement:** Calls `list_state.remeasure_items(ix..ix + 1)` when a single entry expands/collapses or updates, rather than resetting the whole list.

### C. Non-Blocking Markdown Reparsing

Zed's `Markdown::append()` avoids UI flicker and frame drops during fast streaming by:
- Keeping the previous `parsed_markdown` rendered while a background task parses the updated string.
- Coalescing bursts with `pending_parse: Option<Task<()>>` + `should_reparse: bool` so rapid token chunks don't spawn N overlapping parses.

### D. Message Queue with Steer vs Queue (`message_queue.rs`)

Lets the user submit follow-up messages while the agent is busy:
- `VecDeque<QueueEntry>` with per-entry `steer: bool` (interrupt at next turn boundary vs wait for completion).
- `ProcessingState::{AutoProcess, Paused, AbsorbingCancel}` so cancelling a turn to steer absorbs the resulting idle/cancelled transition instead of double-sending the next queued message.

### E. ACP v2 Capabilities to Wire Up

1. **Subagent nesting:** `subagents: IndexMap<SessionId, Entity<AcpThread>>` rendered as collapsible `SubagentCard`s in the parent thread.
2. **Elicitations (`CreateElicitationRequest`):** Inline form/URL prompt cards in the thread.
3. **Prompt capability validation:** Check `PromptCapabilities` (`image`, `audio`, `embedded_context`) before sending attachments.
4. **Slash commands (`AvailableCommand`):** Advertised by the agent and surfaced in a completion popup.
5. **ACP Debug Log (`debug_log.rs`):** Ring-buffered/inspectable raw JSON-RPC traffic per session—high value when developing and testing ACP agents.
6. **Multi-session / Thread management:** `list_sessions`, `load_session`, `resume_session`, `close_session` gated by agent capability flags on `AgentConnection`.

### F. UX & Security Polish

- **Unicode confusables detection (`unicode_confusables.rs`):** Flag hidden/bidi/homoglyph characters in tool/command permission prompts before enabling "Allow".
- **Optimistic user messages + `UNSETTLED_SUBMISSION_REVEAL_DELAY` (1s):** Avoid flashing a "sending..." spinner for fast local agents.
- **Debounced draft persistence (250ms)** and JSON recovery export for unsent/in-flight prompts.
