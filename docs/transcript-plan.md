# Transcript plan: learnings from opencode-rune, plus shlens

Status 2026-12-09. Plan for rebuilding the Rune chat transcript (`src/ui/transcript.rs`) on
top of ideas from [anomalyco/opencode-rune](https://github.com/anomalyco/opencode-rune)
(MIT; local clone: `~/dev/oss/opencode-rune`) and the owner's
[shlens](https://github.com/phil65/shlens) (`~/dev/oss/shlens`).

## What opencode-rune is, and what we take from it

opencode's desktop app on Rune. Nearly all of the transcript lives in
`crates/session-view/src/` (~57k lines). It renders `opencode_kit::model` types
(`Transcript`, `Message`, `Part`, `ToolPart`), and its tool renderers look up opencode tool
names and input fields (`oldString`, `metadata.output`, `todowrite`, …).

- **No dependency on its crates.** They are `publish = false` and pull in opencode's HTTP/SSE
  client. They also pin their own Rune rev, Rust toolchain and `[patch]` set, and change
  daily (~50 commits a day).
- **Copy and adapt small, self-contained modules**, with attribution (MIT).
- **Feed them from our own UI model**, built from ACP in `agentpool-core`, so the GPUI shell
  can use the same projection.

All the Rune APIs they use exist at our pin (`69fda78`): `virtual_rows*`, `memo`,
`keep_on_screen`, `on_far_from_bottom_if`, `selection_group`, `fold_glide`, `clip_soft`,
`release_stick_bottom`.

Paths below are relative to `opencode-rune/crates/session-view/src/`.

## Done (2026-12-09, `exp/rune`, uncommitted)

- [x] Diffs in subagent threads get a `DiffState`. `sync_diff_states` used to walk only the
      root thread.
- [x] A diff's signature is a hash of the whole patch. It was length + first byte, so an
      edited patch of the same length kept the old diff.
- [x] Diff box sizes to its rows (cap 420 pt). It was a fixed 180 pt. A diff without a
      patch shows a "N files changed" badge instead of nothing.
- [x] Find: Prev/Next buttons, Enter steps to the next hit, the view scrolls to the hit
      (`scroll_center_unless_visible_in` + `release_stick_bottom`), assistant hits are
      highlighted.
- [x] Scroll viewport key per session + subagent scope. Switching sessions used to inherit
      the old scroll offset.
- [x] "Jump to latest" (`on_far_from_bottom_if`). A send re-attaches to the bottom.
- [x] Only the last chunk of the live message streams. Terminal cards show the last 400
      lines. Tool call and compaction rows are keyed by their ids.

## Done: quiet timeline (2026-12-09, `exp/rune`, uncommitted)

The transcript is now `src/ui/timeline.rs`, drawn in opencode's quiet style:
- no borders around messages or tool calls;
- the user prompt is a soft bubble inset from the left, folding past 8 lines ("Read more");
- tool calls are muted one-line rows (`Read src/main.rs`, `Ran cargo test`);
- thoughts are a muted "Thought ›" disclosure;
- subagent launches are an accent bar plus "Started · title";
- boxes are only for terminal output, code and diffs;
- the text sits in an 860 pt reading column.

- [x] `agentpool-core::thread::rows`: `project_rows` folds runs of two or more tool calls
      into an `ActivityGroup` ("Read 2 files, 1 search, 1 command"). The verb is muted, the
      counts follow, failures are counted, and the running step shows beside a spinner. The
      group key is `activity-{first tool call id}`. `ToolCategory` / `ToolState` come from
      ACP `ToolKind` / status.
- [x] `agentpool-core::shell` (shlens 0.1 from crates.io): finds the command
      (terminal command, then `raw_input.command` as a string or argv, then a backticked
      title) and returns a cached `ShellExplanation`.
  - The `execute` row shows the command in mono and the shlens summary in faint text.
  - Hovering opens a `HoverCard` with the parsed flow and the files read / written /
    deleted. Single unknown commands (`cargo test`) get no card.
- [x] Pressing a disclosure keeps its header in place (`tx.keep_on_screen`).
- [x] Demo scene `shell-hover`. UI tests for folding, unfolding and the hover card.

## Phase 1: UI model in `agentpool-core` (the ACP adapter)

The base for everything else. A UI-agnostic projection of `AcpThread` into rows, similar to
their `RowSpec` (`timeline/mod.rs:55-138`), but built from ACP types.

- [ ] `thread/rows.rs`: `TranscriptRow { key, kind, streaming, stamp }`, built from
      `ThreadEntry`.
  - Keys come from ids (message id, tool call id, first step of a group), never from
    positions.
  - `stamp` changes whenever a row's content changes, so settled rows can be memoized (the
    role of opencode's `Parts` generation counter, `opencode-kit/src/model/mod.rs:596`).
- [ ] Gap rows for spacing (`timeline/rhythm.rs`). Loading older history above then shifts
      nothing on screen.
- [x] (basic: `ToolCategory::of`, see "Done") Tool classification from the ACP `ToolKind`,
      with a title / `raw_input` fallback.
      Port of `activity/rules.rs` (148 lines): category, mode, layout, alone, hidden.
  - `read` / `search` / `fetch` → explore
  - `edit` / `delete` / `move` → file
  - `execute` → shell
  - `think`, `switch_mode`, `other`
  - subagent sessions → event
- [x] (tool calls only; thoughts and notices don't fold yet) Group consecutive thoughts /
      tool calls / notices into one activity row with a summary
      label: "Read 3 files, searched 2, ran `cargo test`". Port of `turns/mod.rs` (767
      lines) and `activity/label.rs` (472 lines), with reads on one line and edits on one
      file card (`Calls::{One,Reads,Files}`).
  - The group key comes from the first step's id, so the group doesn't remount as steps
    are added (`turns/view.rs:341`).
- [ ] Settled-turn cache: long finished turns freeze in chunks (`timeline/turn_cache.rs`,
      `timeline/projection.rs`). Measure first; it may not be needed below a few thousand
      entries.
- [ ] Tests in core: projection snapshots for the demo transcripts and for ACP fixtures
      (claude-agent-acp, codex-acp, agentpool).

## Phase 2: virtualized, memoized transcript in Rune

- [x] Render rows with `virtual_rows(n, est, key_fn, build_fn)` + `virtual_rows_version`
      (`timeline/mod.rs:419-520`). Done 2026-12-10 (`0cac77c`): rows projected once per view
      into an `Rc`, `Ctx` rebuilt per built row, the open shell hover card mounted from the
      view (rows have no layer), working indicator below the list. Overscan and measured
      heights not tuned yet.
  - `virtual_overscan(0.5, 0.25)`: Rune's default mounts ≥ 32 rows, a lot with long
    Markdown rows (rune#4183).
  - `virtual_row_heights` from heights measured earlier, so returning to a session doesn't
    jump. Low estimates (`timeline/row_height.rs`) for cold opens.
- [ ] Wrap settled rows in `rune::memo(key, stamp, …)` with a bounded stamp cache
      (`timeline/stamp_cache.rs`: 12 sessions × 256 rows). Only the live row rebuilds per
      token.
  - `RetainedRegion` rejects subtrees containing scroll / `virtual_rows` / growth / sticky.
    Keep `DiffView` and other nested scrollers out of memo, or replace them (Phase 5).
- [ ] Markdown link handlers: use `.on_link_key` so link closures don't invalidate settled
      blocks on every token (their commit d83f63c).
- [ ] When a focused control leaves the virtual window, give focus back to the scroller
      (`focus_return`, `timeline/mod.rs:432-435`).
- [x] Perf check: `bench_streaming_token_cost_by_session_length` (ignored test, release),
      per streamed token: 9 entries 30 -> 2.5 ms, 509 entries 125 -> 6.6 ms, 5009 entries
      777 -> 7.9 ms. What still grows with length is the O(n) projection and key hash per
      view; memo (below) is the next step only if live rows get expensive.

## Phase 3: scroll and disclosure behaviour

- [ ] Port the follow machine `follow.rs` (86 lines, pure): `Following` / `Detached{far}` /
      `Anchored{key,far}`, driven by `on_at_bottom_if` + `on_far_from_bottom_if`. Replaces
      today's single `transcript_far_from_bottom` bool.
- [x] Expanding or collapsing a tool call or group while scrolled up keeps the clicked row in
      place (`tx.keep_on_screen`, `disclosure.rs:632-652`).
- [ ] One disclosure state machine for thoughts, tools, groups and compaction (`disclosure.rs`,
      792 lines). Animate with `fold_glide` + `clip_soft(0.0)` (`timeline/wrap.rs:240-300`;
      without `clip_soft` a closing fold flashes over the rows below). Folds taller than
      1000 pt snap instead of animating.
- [ ] Replace `EntryViewState`'s `(entry_ix, chunk_ix)` thinking keys with row keys.

## Phase 4: streaming

- [ ] Smooth text arrival ("Adaptive Drip", `line_reveal.rs`, 674 lines): deltas are evened
      out into a steady per-frame flow. The reveal never stops inside an unclosed `*`,
      backtick or `[link](`, so half-written Markdown never flashes.
- [ ] Incremental scanning: a streaming hash / settled-prefix cache instead of re-reading the
      whole reply per token (`timeline/row_height/text_scan.rs`, `table_fmt/stream_cache.rs`).
- [ ] "Working" shimmer: a renderer-run sweep (no layout per frame). Its phase is tied to the
      run start so a remount doesn't restart it, and the label changes only once activity is
      steady (`working.rs`, 790 lines).

## Phase 5: per-tool renderers

- [ ] **Shell** (`tools/console.rs`): open while running, 240 pt cap, then collapsed with the
      shlens summary (Phase 6). Use rune-kit `AnsiLog` / `ansi_log::virtual_view` for colored
      output instead of plain text.
- [ ] **Edit / write** (`tools/files.rs`, `tools/diff.rs`, 252 lines): a single-column inline
      diff from `rune_kit::diff::FileDiff` with syntax highlighting, switching to virtual rows
      above 64 lines. Replaces the nested `DiffView` scroller in the transcript. Keep
      `DiffView` for the file viewer / review panel.
  - Check whether the ACP `Diff` gives `oldText` / `newText` (needed for
    `FileDiff::from_texts_with_context`) or only the patch we keep today
    (`convert.rs:1028`).
- [ ] **Read / search / list** (`tools/lists.rs`): one line per call, grouped reads, clickable
      locations.
- [ ] **Errors and details** (`tools/error.rs`, `tools/details.rs`): `raw_input` /
      `raw_output` behind a details disclosure.

## Phase 6: shlens for shell tool calls

Done: the row summary and the hover card (see "Done" above). Open: the permission prompt,
`files()` → locations, and steps in the expanded card.

shlens (`~/dev/oss/shlens`, MIT, tree-sitter-bash) parses a shell command into a `Flow`:

- `summary()`: one line, for collapsed headers
- `steps()`: one row per command, with category, phrase and condition ("then", "if ①
  fails", pipe)
- `files()`: read / written / deleted, resolved against the cwd
- `graph()`: data flow between steps

`parse()` never fails: input that is still streaming becomes `opaque` nodes and
`flow.complete == false`.

- [x] Dependency: `shlens = "0.1.0"` from crates.io, in `agentpool-core` (no UI deps) so
      both shells get it.
- [x] Find the command: `TerminalState.command`, then `raw_input.command` (string, or argv
      for codex-acp), then a backticked title. Parse with the session cwd
      (`parse_with(cmd, Some(cwd))`).
- [ ] Collapsed header for `execute` tool calls: `flow.summary()` next to the agent's own
      title. The title is the agent's claim; the parsed flow is what actually runs.
- [ ] Expanded: `steps()` as rows (numbered groups, conditions, op category icon), above the
      terminal output.
- [ ] `files()` feeds `locations` when the agent sends none, and the group label ("edited 2
      files") in Phase 1.
- [ ] Permission prompts for `execute` (`session/request_permission`, and our own
      `agentpool-local` `run_command` approvals in `local_tools_approver`): show the flow
      (`render()` / steps) before the user approves. The most useful place for shlens.
- [ ] Re-parse only when the command text changes (cache by its hash), so streaming `raw_input`
      costs nothing.
- [ ] shlens milestone 5 (ACP `_meta`, see `shlens/PLAN.md`): if agents start sending a parsed
      flow in `_meta`, prefer it and fall back to local parsing.

## Phase 7: smaller borrowings

- [ ] `selection_group(true)` on the transcript stack: one selection across all messages.
- [ ] Copy buttons with a "copied" tick (`copied.rs`).
- [ ] Find highlights inside Markdown via `markdown::HighlightItem` / `search::Fold`, instead
      of a border around the whole entry.
- [ ] Permission queue as a dock that takes the composer's place (`dock/permission.rs`). Plan
      as a pill above the composer (`features/timeline-extras/src/todos.rs`). The plan card
      and the prompt-suggestion buttons are still boxed: next for the quiet style.
- [ ] rune-kit `ScrollBar` (`scroll_bar_styled`) on the transcript.
- [x] User messages and thoughts are selectable text (plain, not Markdown: a prompt is shown
      as typed).

## Order

Phase 1 → 2 → 3 makes the transcript fast and stable on long sessions. That is the
structural rewrite, and the later phases hang off its row model. Phase 6 (shlens) is mostly
independent: the header summary and permission prompt can land before Phase 1, then move
into the activity labels once grouping exists. Phases 4, 5 and 7 can follow in any order.
