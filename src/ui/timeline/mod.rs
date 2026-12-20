//! The chat transcript, drawn quietly: messages and tool activity as text rows, boxes only for
//! code, terminal output and diffs.
//!
//! Visual grammar follows opencode's session timeline (anomalyco/opencode-rune, MIT):
//! - the user's prompt is a soft filled bubble inset from the left, folding past 8 lines;
//! - the agent's text is plain Markdown;
//! - a tool call is one muted line ("Read src/main.rs"), a run of them folds into one activity
//!   row ("Read 3 files, 2 searches") from [`agentpool_core::thread::project_rows`];
//! - a shell command shows its shlens summary, and on hover the parsed flow;
//! - thoughts are a muted "Thought" disclosure.

mod shell;
mod terminal;
mod tools;

use std::path::PathBuf;
use std::sync::Arc;

use agentpool_core::{
    services::agent::{CursorPositionUi, ToolCallBlock},
    thread::{
        AcpThread, AssistantChunk, AssistantMessage, EntryCursorActions, ThreadEntry, ToolCategory,
        ToolState, TranscriptRow, UserMessage, entry_key, outline::turns_in_view, parse_wav_info,
    },
};
use rune::{
    Cursor, El, FileDialogOptions, GrowthSpec, ScrollSpec, SurfaceFit, Tx, col, el, icon, row,
    spacer, text,
};
use rune_kit::{
    AnsiLog, AnsiLogView, Badge, BadgeVariant, Button, ButtonVariant, Callout, Case, ControlSize,
    IconButton, IconButtonVariant, Kit, Markdown, Skeleton, Spinner, diff::DiffState, markdown,
    math,
};
use rune_theme_opencode::icons;

use self::shell::shell_hover_surface;
use self::tools::{activity_row, session_message_row, tool_row};
use crate::state::{AppState, OpenSessionState, PaneTarget};

/// Width of the reading column.
const COLUMN_MAX_W: f32 = 860.0;
/// User prompts longer than this fold behind "Read more".
const PROMPT_FOLD_LINES: usize = 8;
/// Most terminal lines rendered inline in a tool call; older output is elided.
pub(crate) const TERMINAL_TAIL_LINES: usize = 400;

/// What every row renderer needs.
pub(super) struct Ctx<'a> {
    pub(super) s: &'a AppState,
    pub(super) target: &'a PaneTarget,
    pub(super) k: &'a Kit,
    pub(super) session: &'a OpenSessionState,
    pub(super) thread: &'a AcpThread,
    pub(super) entries: &'a [ThreadEntry],
    pub(super) scope: String,
    pub(super) scroll_key: String,
    pub(super) is_running: bool,
    pub(super) hit_ix: Option<usize>,
    pub(super) cwd: PathBuf,
    pub(super) text_width: f32,
}

impl<'a> Ctx<'a> {
    fn new(s: &'a AppState, target: &'a PaneTarget, k: &'a Kit) -> Self {
        let session = target.session(s);
        let sub_id = target.effective_subagent_id(s);
        let thread = session.thread_for(sub_id);
        Ctx {
            s,
            target,
            k,
            session,
            thread,
            entries: thread.entries(),
            scope: sub_id.unwrap_or("").to_string(),
            scroll_key: target.scroll_key(s),
            is_running: thread.is_running(),
            hit_ix: session.current_search_entry(),
            cwd: target.cwd(s),
            text_width: target.text_width(s),
        }
    }

    fn visible_cursor_actions(&self, ix: usize) -> EntryCursorActions {
        if !self.scope.is_empty()
            || self.is_running
            || self.thread.is_replaying()
            || !self.target.is_connected(self.s)
        {
            return EntryCursorActions::default();
        }
        let mut actions = self.thread.entry_cursor_actions(ix);
        if !self.target.connection(self.s).capabilities.can_fork_session {
            actions.fork_cursor_id = None;
            actions.fork_position = None;
        }
        actions
    }
}

/// Uniform fallback height for single-line folded tool/activity rows; multi-line prompts and
/// Markdown replies receive conservative lower-bound estimates from [`super::row_height`].
const ROW_ESTIMATE: f32 = 24.0;

pub fn render_transcript(s: &AppState, target: &PaneTarget, k: &Kit, layer: &mut Vec<El>) -> El {
    let session = target.session(s);
    let sub_id = target.effective_subagent_id(s);
    let thread = session.thread_for(sub_id);
    let entries = thread.entries();
    let is_replaying = thread.is_replaying() && target.connection(s).is_connected();

    if entries.is_empty() {
        if is_replaying {
            return loading_state(target, thread.title(), k);
        }
        return empty_state(s, target, k);
    }

    let cx = Ctx::new(s, target, k);
    shell_hover_surface(&cx, layer);
    session
        .committed_visible_entries
        .set((session.visible_entries.start, session.visible_entries.end));

    // Rows build lazily, only the ones in the mounted window, and settled rows inside the
    // mounted window reuse their cached `El` subtrees via `rune::memo`.
    let (row_count, version, prefix_version) = session.with_row_projection_for(sub_id, |proj| {
        (proj.rows().len(), proj.version(), proj.prefix_version())
    });
    let estimates_ver = super::row_height::estimates_version(s, target, prefix_version);
    let kit = k.clone();
    let t_key = target.clone();
    let t_build = target.clone();
    let t_est = target.clone();
    let t_vis = target.clone();
    let list = col()
        .key(target.key("transcript-entries"))
        .w_full()
        .max_w(COLUMN_MAX_W)
        .gap(14.0)
        .px(20.0)
        .pt(16.0)
        .whole_rows()
        .hold_landing_width()
        .selection_group(true)
        .tab_index(-1)
        .no_focus_ring()
        .growth(GrowthSpec::default())
        .virtual_rows(
            row_count,
            ROW_ESTIMATE,
            move |s: &AppState, i| {
                let sub = t_key.effective_subagent_id(s);
                t_key
                    .session(s)
                    .with_row_projection_for(sub, |proj| t_key.key(proj.rows()[i].key()).into())
            },
            move |s: &AppState, i| {
                let sub = t_build.effective_subagent_id(s);
                let (row, stamp) = t_build.session(s).with_row_projection_for(sub, |proj| {
                    (proj.rows()[i].clone(), proj.row_stamp(i))
                });
                let cx = Ctx::new(s, &t_build, &kit);
                build_virtual_row(&cx, &row, stamp)
            },
        )
        .virtual_rows_append_only()
        .virtual_rows_version(version)
        .virtual_rows_prefix_version(prefix_version)
        .virtual_row_estimates(move |s: &AppState, i| {
            super::row_height::estimate_row_for(s, &t_est, i)
        })
        .virtual_row_estimates_version(estimates_ver)
        .virtual_overscan(0.5, 0.25)
        // Session navigators show which turns are on screen; skip view commits while scrolling
        // within the same visible turns and < 1 pt of rail-band movement.
        .on_visible_rows(move |app: &mut AppState, range: std::ops::Range<usize>| {
            let sub_owned = t_vis.effective_subagent_id(app).map(str::to_string);
            let entries =
                t_vis
                    .session(app)
                    .with_row_projection_for(sub_owned.as_deref(), |proj| {
                        let rows = proj.rows();
                        match (rows.get(range.start), range.end.checked_sub(1)) {
                            (Some(first), Some(last_ix)) => match rows.get(last_ix) {
                                Some(last) => {
                                    *first.entry_range().start()..*last.entry_range().end() + 1
                                }
                                None => 0..0,
                            },
                            _ => 0..0,
                        }
                    });
            let should_commit =
                should_commit_visible_entries(t_vis.session(app), sub_owned.as_deref(), &entries);
            let session = t_vis.session_mut(app);
            session.visible_entries = entries.clone();
            if should_commit {
                session
                    .committed_visible_entries
                    .set((entries.start, entries.end));
            }
            should_commit
        });

    let pane_id = target.pane_id;
    let mut column = col()
        .key(target.key("transcript-column"))
        .w_full()
        .items_center()
        .on_layout_tx(move |app: &mut AppState, [_, _, w, _], tx| {
            // The rows' text column: the list's width (capped) less its padding.
            let text_w = (w.min(COLUMN_MAX_W) - 40.0).max(0.0);
            let prev = app
                .workspace
                .pane(pane_id)
                .map_or(app.transcript_text_width, |g| g.transcript_text_width);
            if (prev - text_w).abs() > 0.5 {
                if let Some(group) = app.workspace.pane_mut(pane_id) {
                    group.transcript_text_width = text_w;
                }
                if pane_id == app.workspace.focused_pane {
                    app.transcript_text_width = text_w;
                }
            } else {
                tx.live_only();
            }
        })
        .pb(16.0)
        .child(list);
    if is_replaying {
        column = column.child(
            row()
                .key(target.key("transcript-replaying"))
                .w_full()
                .max_w(COLUMN_MAX_W)
                .px(20.0)
                .pt(14.0)
                .center_y()
                .gap(8.0)
                .child(Spinner::new().size(12.0).color(k.c.text_accent).build(k))
                .child(
                    text(format!("Loading conversation… ({} items)", entries.len()))
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                ),
        );
    } else if cx.is_running {
        column = column.child(
            row()
                .key(target.key("streaming-indicator"))
                .w_full()
                .max_w(COLUMN_MAX_W)
                .px(20.0)
                .pt(14.0)
                .center_y()
                .gap(8.0)
                .child(Spinner::new().size(12.0).build(k))
                .child(text("Working…").font(k.ty.small).color(k.c.text_muted)),
        );
    }

    let scroll_key = cx.scroll_key.clone();
    let t_far = target.clone();
    let scroller = col()
        .key(scroll_key.clone())
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::stick_bottom())
        .on_far_from_bottom_if(400.0, None, move |app: &mut AppState, far| {
            let session = t_far.session_mut(app);
            let changed = session.transcript_far_from_bottom != far;
            session.transcript_far_from_bottom = far;
            changed
        })
        .child(column);

    let mut frame = el()
        .key(target.key("transcript-frame"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(scroller);
    if session.transcript_far_from_bottom {
        let t_jump = target.clone();
        frame = frame.child(
            el().key(target.key("jump-to-latest"))
                .pin(None, None, Some(20.0), Some(12.0))
                .child(
                    Button::new("Jump to latest")
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Regular)
                        .icon(&icons::ARROW_DOWN_TO_LINE)
                        .on_press(move |app: &mut AppState, tx: &mut Tx| {
                            t_jump.session_mut(app).transcript_far_from_bottom = false;
                            tx.scroll_to_bottom(scroll_key.clone());
                        })
                        .build(k),
                ),
        );
    }
    frame
}

fn loading_state(target: &PaneTarget, title: Option<&str>, k: &Kit) -> El {
    let mut header = col()
        .key(target.key("transcript-loading-header"))
        .w_full()
        .gap(4.0)
        .child(
            row()
                .center_y()
                .gap(10.0)
                .child(Spinner::new().size(14.0).color(k.c.text_accent).build(k))
                .child(
                    text("Loading conversation…")
                        .font(k.ty.body_medium)
                        .color(k.c.text_base),
                ),
        );
    if let Some(title) = title.map(str::trim).filter(|t| !t.is_empty()) {
        header = header.child(
            text(title)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .truncate(),
        );
    }

    let skeleton_turn_1 = col()
        .key(target.key("transcript-loading-turn-1"))
        .w_full()
        .gap(14.0)
        .child(
            el().key("user-bubble-1").w_full().pl(48.0).child(
                el().w_full()
                    .padding(14.0)
                    .radius(k.radius.md)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_muted)
                    .child(Skeleton::new().height(12.0).lines(2).build(k)),
            ),
        )
        .child(
            el().key("assistant-reply-1")
                .w_full()
                .pr(32.0)
                .child(Skeleton::new().height(12.0).lines(3).build(k)),
        );

    let skeleton_turn_2 = col()
        .key(target.key("transcript-loading-turn-2"))
        .w_full()
        .gap(14.0)
        .child(
            el().key("user-bubble-2").w_full().pl(72.0).child(
                el().w_full()
                    .padding(14.0)
                    .radius(k.radius.md)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_muted)
                    .child(Skeleton::new().height(12.0).width(220.0).build(k)),
            ),
        )
        .child(
            el().key("assistant-reply-2")
                .w_full()
                .pr(48.0)
                .child(Skeleton::new().height(12.0).lines(2).build(k)),
        );

    col()
        .key(target.key("transcript-loading"))
        .w_full()
        .grow(1.0)
        .items_center()
        .child(
            col()
                .w_full()
                .max_w(COLUMN_MAX_W)
                .px(20.0)
                .py(28.0)
                .gap(22.0)
                .child(header)
                .child(skeleton_turn_1)
                .child(skeleton_turn_2),
        )
}

fn empty_state(s: &AppState, target: &PaneTarget, k: &Kit) -> El {
    let connected = target.connection(s).is_connected();
    col()
        .key(target.key("transcript-empty"))
        .w_full()
        .grow(1.0)
        .center()
        .gap(8.0)
        .padding(24.0)
        .child(
            text(if connected {
                "Ready for your prompt"
            } else {
                "AgentPool · ACP v2 on Rune"
            })
            .font(k.ty.body_medium)
            .color(k.c.text_base),
        )
        .child(
            text(if connected {
                "Type a message below, use / for agent commands, or @ to attach workspace files."
            } else {
                "Connect a saved ACP agent profile above or open Agents (Cmd/Ctrl+K) to browse the ACP Registry."
            })
            .font(k.ty.small)
            .color(k.c.text_muted),
        )
}

fn should_commit_visible_entries(
    session: &OpenSessionState,
    subagent_id: Option<&str>,
    next: &std::ops::Range<usize>,
) -> bool {
    let (ps, pe) = session.committed_visible_entries.get();
    let prev = ps..pe;
    if prev == *next {
        return false;
    }
    let entry_count = session.thread_for(subagent_id).entries().len();
    let prev_all = prev.start == 0 && prev.end >= entry_count;
    let next_all = next.start == 0 && next.end >= entry_count;
    if prev_all != next_all {
        return true;
    }
    let turns = session.turn_outline_for(subagent_id);
    turns_in_view(&turns, prev) != turns_in_view(&turns, next.clone())
}

fn build_virtual_row(cx: &Ctx, row: &TranscriptRow, stamp: u64) -> El {
    // Floating surfaces are mounted from `render_transcript` (`shell_hover_surface`).
    // Apply `.focus_return(scroll_key)` inside each `rune::memo` closure so memo placeholders
    // stay unmodified for Rune's `same_root_el` flattened-node reuse (`opencode-rune`).
    let scroll_key = cx.scroll_key.clone();
    match row {
        TranscriptRow::Activity(group) => {
            let expanded = cx
                .session
                .entry_view_state
                .is_tool_call_expanded(&cx.scope, &group.key, false);
            if expanded {
                let mut discard = Vec::new();
                return activity_row(cx, group, &mut discard).focus_return(scroll_key);
            }
            let hit = cx
                .hit_ix
                .is_some_and(|ix| (group.first_ix..=group.last_ix).contains(&ix));
            let memo_id = cx.target.key(&group.key);
            rune::memo(memo_id, (&scroll_key, stamp, hit, cx.k.dark), || {
                let mut discard = Vec::new();
                activity_row(cx, group, &mut discard).focus_return(scroll_key.clone())
            })
        }
        TranscriptRow::Entry { key, entry_ix } => {
            let ix = *entry_ix;
            let row_key = cx.target.key(key);
            let live = cx.is_running && ix + 1 == cx.entries.len();
            if live {
                let mut discard = Vec::new();
                return math::collect(&row_key, || {
                    entry_row(cx, &row_key, key, ix, &mut discard).focus_return(scroll_key)
                });
            }
            let hit = cx.hit_ix == Some(ix);
            let search_q = entry_search_query(cx, ix);
            let memo_id = row_key.clone();
            match &cx.entries[ix] {
                ThreadEntry::User(_) => {
                    let expanded = cx.session.expanded_prompts.contains(key.as_str());
                    let cursor_actions = cx.visible_cursor_actions(ix);
                    rune::memo(
                        memo_id,
                        (&scroll_key, stamp, hit, expanded, cursor_actions, cx.k.dark),
                        || {
                            let mut discard = Vec::new();
                            entry_row(cx, &row_key, key, ix, &mut discard)
                                .focus_return(scroll_key.clone())
                        },
                    )
                }
                ThreadEntry::Assistant(msg) => {
                    let has_math = msg.chunks.iter().any(|c| {
                        matches!(c, AssistantChunk::Text { content, .. } if math::may_have_math(content))
                    });
                    if has_math {
                        cx.s.math_client.hold();
                    }
                    let has_image = msg
                        .chunks
                        .iter()
                        .any(|c| matches!(c, AssistantChunk::Image { .. }));
                    if has_image {
                        let mut discard = Vec::new();
                        return if has_math {
                            math::collect(&row_key, || {
                                entry_row(cx, &row_key, key, ix, &mut discard)
                                    .focus_return(scroll_key)
                            })
                        } else {
                            entry_row(cx, &row_key, key, ix, &mut discard).focus_return(scroll_key)
                        };
                    }
                    let mut thought_mask = 0u64;
                    for (cix, chunk) in msg.chunks.iter().enumerate() {
                        if matches!(chunk, AssistantChunk::Thought { .. })
                            && cx
                                .session
                                .entry_view_state
                                .is_thinking_expanded(&cx.scope, ix, cix)
                        {
                            thought_mask |= 1u64 << (cix & 63);
                        }
                    }
                    // The pane's geometry still lays out Markdown at each drag position.
                    // Keep the expensive Markdown subtree stable until the grip is released.
                    let text_w =
                        if cx.s.sidebar_pane.is_resizing() || cx.s.inspector_pane.is_resizing() {
                            0
                        } else {
                            cx.text_width as u32
                        };
                    let math_ver = if has_math { math::version(&row_key) } else { 0 };
                    let cursor_actions = cx.visible_cursor_actions(ix);
                    let playing_audio = msg.chunks.iter().find_map(|c| match c {
                        AssistantChunk::Audio { audio_key, .. }
                            if cx.s.is_audio_playing(*audio_key) =>
                        {
                            Some(*audio_key)
                        }
                        _ => None,
                    });
                    rune::memo(
                        memo_id,
                        (
                            &scroll_key,
                            stamp,
                            hit,
                            search_q,
                            thought_mask,
                            text_w,
                            math_ver,
                            cursor_actions,
                            playing_audio,
                            cx.k.dark,
                        ),
                        || {
                            let mut discard = Vec::new();
                            if has_math {
                                math::collect(&row_key, || {
                                    entry_row(cx, &row_key, key, ix, &mut discard)
                                        .focus_return(scroll_key.clone())
                                })
                            } else {
                                entry_row(cx, &row_key, key, ix, &mut discard)
                                    .focus_return(scroll_key.clone())
                            }
                        },
                    )
                }
                ThreadEntry::ToolCall(tc) => {
                    let category = ToolCategory::of(tc);
                    let state = ToolState::of(tc);
                    let default_open =
                        state == ToolState::Running && category == ToolCategory::Execute;
                    let expanded = cx.session.entry_view_state.is_tool_call_expanded(
                        &cx.scope,
                        &tc.id,
                        default_open,
                    );
                    let has_diff = tc
                        .blocks
                        .iter()
                        .any(|b| matches!(b, ToolCallBlock::Diff { .. }));
                    if expanded && has_diff {
                        let mut discard = Vec::new();
                        return entry_row(cx, &row_key, key, ix, &mut discard)
                            .focus_return(scroll_key);
                    }
                    let shell_hovered = cx.session.shell_hover.as_deref() == Some(tc.id.as_str());
                    let uses_subagent = category == ToolCategory::Subagent
                        || tc
                            .blocks
                            .iter()
                            .any(|b| matches!(b, ToolCallBlock::SubagentSession { .. }));
                    let sub_rev = if uses_subagent {
                        cx.session.thread.subagents_revision()
                    } else {
                        0
                    };
                    rune::memo(
                        memo_id,
                        (
                            &scroll_key,
                            stamp,
                            hit,
                            expanded,
                            shell_hovered,
                            sub_rev,
                            &cx.cwd,
                            cx.k.dark,
                        ),
                        || {
                            let mut discard = Vec::new();
                            entry_row(cx, &row_key, key, ix, &mut discard)
                                .focus_return(scroll_key.clone())
                        },
                    )
                }
                ThreadEntry::Compaction(comp) => {
                    let expanded = cx
                        .session
                        .entry_view_state
                        .is_compaction_expanded(&cx.scope, &comp.id);
                    rune::memo(
                        memo_id,
                        (&scroll_key, stamp, hit, expanded, cx.k.dark),
                        || {
                            let mut discard = Vec::new();
                            entry_row(cx, &row_key, key, ix, &mut discard)
                                .focus_return(scroll_key.clone())
                        },
                    )
                }
                ThreadEntry::SessionMessage(sm) => {
                    let has_math = math::may_have_math(&sm.content);
                    if has_math {
                        cx.s.math_client.hold();
                    }
                    let math_ver = if has_math { math::version(&row_key) } else { 0 };
                    let sub_rev = cx.session.thread.subagents_revision();
                    let root_sid = cx.session.thread.session_id();
                    rune::memo(
                        memo_id,
                        (
                            &scroll_key,
                            stamp,
                            hit,
                            search_q,
                            sub_rev,
                            root_sid,
                            math_ver,
                            cx.k.dark,
                        ),
                        || {
                            let mut discard = Vec::new();
                            if has_math {
                                math::collect(&row_key, || {
                                    entry_row(cx, &row_key, key, ix, &mut discard)
                                        .focus_return(scroll_key.clone())
                                })
                            } else {
                                entry_row(cx, &row_key, key, ix, &mut discard)
                                    .focus_return(scroll_key.clone())
                            }
                        },
                    )
                }
                ThreadEntry::Error(_) | ThreadEntry::Notice(_) => {
                    rune::memo(memo_id, (&scroll_key, stamp, hit, cx.k.dark), || {
                        let mut discard = Vec::new();
                        entry_row(cx, &row_key, key, ix, &mut discard)
                            .focus_return(scroll_key.clone())
                    })
                }
            }
        }
    }
}

fn entry_row(cx: &Ctx, key: &str, raw_key: &str, ix: usize, layer: &mut Vec<El>) -> El {
    let k = cx.k;
    let hit = cx.hit_ix == Some(ix);
    match &cx.entries[ix] {
        ThreadEntry::User(user) => user_row(cx, key, raw_key, ix, user, hit),
        ThreadEntry::Assistant(msg) => assistant_row(cx, key, ix, msg, hit),
        ThreadEntry::ToolCall(tc) => tool_row(cx, key, ix, tc, layer, hit),
        ThreadEntry::Compaction(comp) => {
            let expanded = cx
                .session
                .entry_view_state
                .is_compaction_expanded(&cx.scope, &comp.id);
            let cid = comp.id.clone();
            let sc = cx.scope.clone();
            let t = cx.target.clone();
            let head_key = format!("{key}-head");
            let raw = comp.summary.as_arc_str();
            let mut out = col().key(key.to_string()).w_full().gap(6.0).child(
                disclosure_line(k, &head_key, "Context compacted", "", expanded, true).on_press(
                    move |app: &mut AppState, tx: &mut Tx| {
                        tx.keep_on_screen(head_key.clone());
                        t.session_mut(app)
                            .entry_view_state
                            .toggle_compaction(&sc, &cid);
                    },
                ),
            );
            if expanded {
                out = out.child(
                    el().pl(16.0).child(
                        text(if raw.trim().is_empty() {
                            "Earlier turns compacted.".to_string()
                        } else {
                            raw.to_string()
                        })
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .selectable(true),
                    ),
                );
            }
            out
        }
        ThreadEntry::SessionMessage(sm) => session_message_row(cx, key, ix, sm),
        ThreadEntry::Error(err) => el().key(key.to_string()).w_full().child(
            Callout::danger()
                .title("Error")
                .description(err.content.as_arc_str().to_string())
                .build(k),
        ),
        ThreadEntry::Notice(notice) => el().key(key.to_string()).w_full().child(
            text(notice.content.as_arc_str().to_string())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .selectable(true),
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// Messages

fn cursor_action_buttons(cx: &Ctx, key: &str, actions: &EntryCursorActions) -> Option<El> {
    if actions.is_empty() {
        return None;
    }
    let mut bar = row()
        .key(format!("{key}-cursor-actions"))
        .gap(2.0)
        .center_y();
    if let Some(cursor_id) = actions.fork_cursor_id.clone() {
        let help = match actions.fork_position {
            Some(CursorPositionUi::Before) => "Fork session from before this message",
            _ => "Fork session from after this message",
        };
        let t = cx.target.clone();
        bar = bar.child(
            IconButton::new(&icons::FORK)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .label("Fork session from here")
                .help(help)
                .on_press(move |app: &mut AppState| {
                    app.fork_session_at_cursor(&t, cursor_id.clone());
                })
                .build(cx.k)
                .key(format!("{key}-cursor-fork")),
        );
    }
    if let Some(cursor_id) = actions.rewind_cursor_id.clone() {
        let help = match actions.rewind_position {
            Some(CursorPositionUi::Before) => {
                "Rewind to before this message (does not revert files)"
            }
            _ => "Rewind to after this message (does not revert files)",
        };
        let t = cx.target.clone();
        bar = bar.child(
            IconButton::new(&icons::OUTLINE_UNDO)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .label("Rewind session to here")
                .help(help)
                .on_press(move |app: &mut AppState| {
                    app.rewind_session_to_cursor(&t, cursor_id.clone());
                })
                .build(cx.k)
                .key(format!("{key}-cursor-rewind")),
        );
    }
    Some(bar)
}

fn user_row(cx: &Ctx, key: &str, raw_key: &str, ix: usize, user: &UserMessage, hit: bool) -> El {
    let k = cx.k;
    let content = user.content.as_arc_str().to_string();
    let long = content.lines().count() > PROMPT_FOLD_LINES || content.len() > 900;
    let expanded = cx.session.expanded_prompts.contains(raw_key);

    let mut body = text(content)
        .font(k.ty.body)
        .color(k.c.text_base)
        .wrap()
        .selectable(true);
    if long && !expanded {
        body = body.max_lines(PROMPT_FOLD_LINES);
    }
    let mut bubble = col()
        .key(format!("{key}-bubble"))
        .min_w(0.0)
        .max_w(620.0)
        .shrink()
        .px(14.0)
        .py(10.0)
        .gap(6.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_02)
        .child(body);
    if hit {
        bubble = bubble.border(1.0, k.c.border_focus);
    }
    if long {
        let toggle_key = raw_key.to_string();
        let t = cx.target.clone();
        bubble = bubble.child(
            disclosure_line(
                k,
                &format!("{key}-more"),
                if expanded { "Show less" } else { "Read more" },
                "",
                expanded,
                true,
            )
            .on_press(move |app: &mut AppState| {
                let set = &mut t.session_mut(app).expanded_prompts;
                if !set.remove(&toggle_key) {
                    set.insert(toggle_key.clone());
                }
            }),
        );
    }
    if !user.attachments.is_empty() {
        let mut chips = row().gap(10.0).flex_wrap();
        for (aix, path) in user.attachments.iter().enumerate() {
            let label = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| path.display().to_string());
            chips = chips.child(
                row()
                    .key(format!("{key}-att-{aix}"))
                    .gap(4.0)
                    .center_y()
                    .child(icon(&icons::FILE_DOCUMENT, 12.0).color(k.c.icon_muted))
                    .child(text(label).font(k.ty.small).color(k.c.text_muted)),
            );
        }
        bubble = bubble.child(chips);
    }
    let actions = cx.visible_cursor_actions(ix);
    let mut out = row()
        .key(key.to_string())
        .w_full()
        .gap(6.0)
        .center_y()
        .child(spacer());
    if let Some(bar) = cursor_action_buttons(cx, key, &actions) {
        out = out.child(bar);
    }
    out.child(bubble)
}

fn assistant_row(cx: &Ctx, key: &str, ix: usize, msg: &AssistantMessage, hit: bool) -> El {
    let k = cx.k;
    let mut container = col().key(key.to_string()).w_full().gap(10.0);
    if hit {
        container = container
            .radius(k.radius.md)
            .border(1.0, k.c.border_focus)
            .padding(6.0);
    }
    let last_chunk = msg.chunks.len().saturating_sub(1);
    let live = cx.is_running && ix + 1 == cx.entries.len();

    for (cix, chunk) in msg.chunks.iter().enumerate() {
        let streaming = live && cix == last_chunk;
        match chunk {
            AssistantChunk::Thought { content, .. } => {
                container = container.child(thought(cx, ix, cix, content.as_arc_str(), streaming));
            }
            AssistantChunk::Text { content, .. } => {
                let src = content.as_arc_str();
                let mut md = Markdown::new(src.as_ref())
                    .code_frame(super::sketch::code_frame(k, cx.text_width))
                    .code_frame_key((k.dark, cx.text_width as u32))
                    .streaming(streaming)
                    .selectable(true)
                    .copy_source(true);
                if let Some(q) = entry_search_query(cx, ix) {
                    md = md.highlights(markdown::find(src.as_ref(), q, Case::Insensitive));
                }
                container = container.child(
                    el().key(cx.target.key(&format!("chunk-md-{ix}-{cix}")))
                        .w_full()
                        .child(md.build(k)),
                );
            }
            AssistantChunk::Image {
                image_key,
                mime_type,
                decoded_bytes,
                ..
            } => {
                container = container.child(image_card(
                    cx,
                    &cx.target.key(&format!("chunk-img-{ix}-{cix}")),
                    image_key,
                    mime_type,
                    decoded_bytes.as_ref(),
                ));
            }
            AssistantChunk::Audio {
                audio_key,
                mime_type,
                decoded_bytes,
                ..
            } => {
                container = container.child(audio_card(
                    cx,
                    &cx.target.key(&format!("chunk-aud-{ix}-{cix}")),
                    *audio_key,
                    mime_type,
                    decoded_bytes.as_ref(),
                ));
            }
        }
    }
    let actions = cx.visible_cursor_actions(ix);
    if let Some(bar) = cursor_action_buttons(cx, key, &actions) {
        container = container.child(bar);
    }
    container
}

fn thought(cx: &Ctx, ix: usize, cix: usize, content: Arc<str>, streaming: bool) -> El {
    let k = cx.k;
    let expanded = cx
        .session
        .entry_view_state
        .is_thinking_expanded(&cx.scope, ix, cix);
    let head_key = cx.target.key(&format!("thought-{ix}-{cix}"));
    let sc = cx.scope.clone();
    let tk = head_key.clone();
    let t = cx.target.clone();
    let mut out = col()
        .key(cx.target.key(&format!("chunk-thought-{ix}-{cix}")))
        .w_full()
        .gap(6.0);
    let mut head = disclosure_line(
        k,
        &head_key,
        if streaming { "Thinking" } else { "Thought" },
        "",
        expanded,
        true,
    )
    .on_press(move |app: &mut AppState, tx: &mut Tx| {
        tx.keep_on_screen(tk.clone());
        t.session_mut(app)
            .entry_view_state
            .toggle_thinking_block(&sc, ix, cix);
    });
    if streaming {
        head = head.child(Spinner::new().size(10.0).build(k));
    }
    out = out.child(head);
    if expanded {
        out = out.child(
            el().key(cx.target.key(&format!("thought-body-{ix}-{cix}")))
                .w_full()
                .pl(14.0)
                .child(
                    text(content.to_string())
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .selectable(true),
                ),
        );
    }
    out
}

fn image_card(
    cx: &Ctx,
    key: &str,
    image_key: &u64,
    mime_type: &str,
    bytes: Option<&Arc<[u8]>>,
) -> El {
    let k = cx.k;
    let Some(bytes) = bytes else {
        return el().key(key.to_string()).child(
            Badge::new(format!("Invalid image ({mime_type})"))
                .variant(BadgeVariant::Warning)
                .icon(&icons::PHOTO)
                .build(k),
        );
    };
    let img = cx.s.image_cache.load(Arc::clone(bytes));
    let dims_label = img
        .intrinsic_size()
        .map(|[w, h]| format!("{}×{} · {mime_type}", w as u32, h as u32))
        .unwrap_or_else(|| mime_type.to_string());
    let img_open = img.clone();
    let img_btn = img.clone();
    let img_tab = img.clone();
    let bytes_tab = Arc::clone(bytes);
    let bytes_save = Arc::clone(bytes);
    let ext = match mime_type {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        _ => "png",
    };
    let default_name = format!("agent-image-{image_key}.{ext}");
    let tab_title = default_name.clone();
    let thumb = el()
        .key(cx.target.key(&format!("img-thumb-{image_key}")))
        .w(360.0)
        .h(220.0)
        .radius(k.radius.md)
        .fill(k.c.bg_deep)
        .pixels_fit(img.pixels(), SurfaceFit::Fit)
        .cursor(Cursor::Pointer)
        .on_press(move |app: &mut AppState| app.open_lightbox(img_open.clone()));
    let footer = row()
        .w(360.0)
        .center_y()
        .flex_wrap()
        .gap(4.0)
        .child(
            el().min_w(0.0).shrink().child(
                text(dims_label)
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .truncate(),
            ),
        )
        .child(spacer())
        .child(
            Button::new("Open in tab")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .icon(&icons::OPEN_FILE)
                .on_press(move |app: &mut AppState| {
                    app.open_media_in_tab(
                        tab_title.clone(),
                        img_tab.clone(),
                        Some(Arc::clone(&bytes_tab)),
                        true,
                    );
                })
                .build(k)
                .key(cx.target.key(&format!("img-open-tab-{image_key}"))),
        )
        .child(
            Button::new("Expand")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .icon(&icons::EXPAND)
                .on_press(move |app: &mut AppState| app.open_lightbox(img_btn.clone()))
                .build(k),
        )
        .child(
            Button::new("Save")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .icon(&icons::DOWNLOAD)
                .on_press(move |_: &mut AppState, tx: &mut Tx| {
                    let bytes = Arc::clone(&bytes_save);
                    let opts = FileDialogOptions {
                        title: "Save image".into(),
                        file_name: Some(default_name.clone()),
                        ..Default::default()
                    };
                    tx.save_file(opts, move |app: &mut AppState, res, _| {
                        if let Ok(Some(path)) = res {
                            app.save_image_to_path(path, Arc::clone(&bytes));
                        }
                    });
                })
                .build(k),
        );
    col()
        .key(key.to_string())
        .gap(4.0)
        .child(thumb)
        .child(footer)
}

fn format_audio_size(byte_len: usize) -> String {
    if byte_len >= 1024 * 1024 {
        format!("{:.1} MB", byte_len as f64 / (1024.0 * 1024.0))
    } else if byte_len >= 1024 {
        format!("{:.1} KB", byte_len as f64 / 1024.0)
    } else {
        format!("{byte_len} B")
    }
}

fn format_audio_duration(secs: f32) -> String {
    let rounded = secs.max(0.0).round() as u32;
    let mins = rounded / 60;
    let rem = rounded % 60;
    if mins > 0 {
        format!("{mins}:{rem:02}")
    } else if secs < 10.0 {
        format!("{secs:.1}s")
    } else {
        format!("{rounded}s")
    }
}

fn audio_card(
    cx: &Ctx,
    key: &str,
    audio_key: u64,
    mime_type: &str,
    bytes: Option<&Arc<[u8]>>,
) -> El {
    let k = cx.k;
    let Some(bytes) = bytes else {
        return el().key(key.to_string()).child(
            Badge::new(format!("Invalid audio ({mime_type})"))
                .variant(BadgeVariant::Warning)
                .icon(&icons::WAVEFORM)
                .build(k),
        );
    };

    let wav_info = parse_wav_info(bytes);
    let playing = cx.s.is_audio_playing(audio_key);
    let size_label = format_audio_size(bytes.len());
    let meta_label = match wav_info {
        Some(info) => format!(
            "{} · {} · {mime_type}",
            format_audio_duration(info.duration_secs),
            size_label
        ),
        None => format!("{size_label} · {mime_type}"),
    };

    let ext = match mime_type {
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/ogg" => "ogg",
        "audio/opus" => "opus",
        "audio/flac" => "flac",
        "audio/webm" => "webm",
        "audio/mp4" | "audio/m4a" | "audio/aac" => "m4a",
        _ => "wav",
    };
    let default_name = format!("agent-audio-{audio_key}.{ext}");
    let bytes_save = Arc::clone(bytes);

    let mut card = row()
        .key(key.to_string())
        .w_full()
        .max_w(420.0)
        .px(10.0)
        .py(8.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(icon(&icons::WAVEFORM, 14.0).color(if playing {
            k.c.icon_accent
        } else {
            k.c.icon_muted
        }))
        .child(
            col()
                .min_w(0.0)
                .grow(1.0)
                .shrink()
                .gap(1.0)
                .child(
                    text(if playing {
                        "Playing audio clip"
                    } else {
                        "Audio clip"
                    })
                    .font(k.ty.small_medium)
                    .color(k.c.text_base)
                    .truncate(),
                )
                .child(
                    text(meta_label)
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .truncate(),
                ),
        );

    if wav_info.is_some() {
        let bytes_play = Arc::clone(bytes);
        card = card.child(
            Button::new(if playing { "Stop" } else { "Play" })
                .variant(if playing {
                    ButtonVariant::Outline
                } else {
                    ButtonVariant::GhostMuted
                })
                .control_size(ControlSize::Small)
                .icon(if playing {
                    &icons::STOP
                } else {
                    &icons::WAVEFORM
                })
                .on_press(move |app: &mut AppState| {
                    app.toggle_audio_playback(audio_key, &bytes_play);
                })
                .build(k)
                .key(cx.target.key(&format!("aud-play-{audio_key}"))),
        );
    }

    card.child(
        Button::new("Save")
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .icon(&icons::DOWNLOAD)
            .on_press(move |_: &mut AppState, tx: &mut Tx| {
                let bytes = Arc::clone(&bytes_save);
                let opts = FileDialogOptions {
                    title: "Save audio".into(),
                    file_name: Some(default_name.clone()),
                    ..Default::default()
                };
                tx.save_file(opts, move |app: &mut AppState, res, _| {
                    if let Ok(Some(path)) = res {
                        app.save_image_to_path(path, Arc::clone(&bytes));
                    }
                });
            })
            .build(k)
            .key(cx.target.key(&format!("aud-save-{audio_key}"))),
    )
}

// ---------------------------------------------------------------------------------------------
// Small pieces

/// A muted, pressable line: `verb` (muted) + `detail` + chevron.
pub(super) fn disclosure_line(
    k: &Kit,
    key: &str,
    verb: &str,
    detail: &str,
    expanded: bool,
    chevron_on: bool,
) -> El {
    let mut line = row()
        .key(key.to_string())
        .min_w(0.0)
        .gap(6.0)
        .center_y()
        .py(2.0)
        .cursor(Cursor::Pointer)
        .child(
            text(verb.to_string())
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        );
    if !detail.is_empty() {
        line = line.child(
            el().min_w(0.0).shrink().child(
                text(detail.to_string())
                    .font(k.ty.small)
                    .color(k.c.text_base)
                    .truncate(),
            ),
        );
    }
    if chevron_on {
        line = line.child(chevron(k, expanded));
    }
    line
}

pub(super) fn chevron(k: &Kit, expanded: bool) -> El {
    icon(
        if expanded {
            &icons::CHEVRON_DOWN
        } else {
            &icons::CHEVRON_RIGHT
        },
        12.0,
    )
    .color(k.c.icon_faint)
}

pub(super) fn accent_bar(k: &Kit) -> El {
    el().w(3.0).h(14.0).radius(1.5).fill(k.c.icon_accent)
}

/// Active transcript search query when entry `ix` has at least one match, so non-matching rows
/// stay memo-cached while typing in `FindBar`.
pub(super) fn entry_search_query<'a>(cx: &'a Ctx<'a>, ix: usize) -> Option<&'a str> {
    if !cx.session.search_open {
        return None;
    }
    let q = cx.session.search_input.text.trim();
    if q.is_empty() {
        return None;
    }
    cx.session
        .search_matches
        .iter()
        .any(|m| m.entry_ix == ix)
        .then_some(q)
}

/// Mono text on the deep background: the only boxes in the transcript, for output and code.
/// Raw ANSI SGR output renders through [`AnsiLogView`] with escape-free copy.
pub(super) fn code_block(k: &Kit, key: &str, content: String) -> El {
    let inner = if content.contains('\x1b') {
        let mut log = AnsiLog::new();
        log.push(&content);
        log.finish();
        AnsiLogView::new(&log)
            .plain()
            .pad_x(0.0)
            .pad_y(0.0)
            .wrap(true)
            .selectable(true)
            .build(k)
    } else {
        text(content)
            .font(k.ty.mono)
            .color(k.c.text_base)
            .selectable(true)
    };
    el().key(key.to_string())
        .w_full()
        .px(10.0)
        .py(8.0)
        .radius(k.radius.md)
        .fill(k.c.bg_deep)
        .child(inner)
}

/// The mono face at the size of the small UI text, for commands inside muted lines.
pub(super) fn mono_small(k: &Kit) -> rune::TextStyle {
    rune::TextStyle {
        size: k.ty.small.size,
        line_height: k.ty.small.line_height,
        ..k.ty.mono
    }
}

/// Keep the last `max` lines of `text`, prefixed with a note about how many were elided.
pub(crate) fn tail_lines(text: &str, max: usize) -> String {
    let total = text.lines().count();
    if total <= max {
        return text.to_string();
    }
    let skipped = total - max;
    let tail: Vec<&str> = text.lines().skip(skipped).collect();
    format!("… {skipped} earlier lines not shown\n{}", tail.join("\n"))
}

/// Height for an inline `DiffView` that fits its rows (it is a virtual list, so it needs a
/// definite height), capped so a huge patch scrolls inside its own box.
pub(crate) fn diff_view_height(state: &DiffState) -> f32 {
    const FILE_HEADER: f32 = 44.0;
    const LINE: f32 = 20.0;
    const GAP: f32 = 32.0;
    const MIN: f32 = 64.0;
    const MAX: f32 = 420.0;
    let mut h = 0.0;
    for (fix, file) in state.files().iter().enumerate() {
        h += FILE_HEADER;
        if state.collapsed(fix) {
            continue;
        }
        let lines: usize = file.hunks.iter().map(|hunk| hunk.lines.len()).sum();
        h += lines as f32 * LINE + file.hunks.len().saturating_sub(1) as f32 * GAP;
    }
    (h + 8.0).clamp(MIN, MAX)
}

/// Key of the transcript row that shows entry `ix` (its activity group when it is folded in).
pub(crate) fn row_key_for_entry(entries: &[ThreadEntry], ix: usize) -> Option<String> {
    let entry = entries.get(ix)?;
    let is_groupable =
        |e: &ThreadEntry| matches!(e, ThreadEntry::ToolCall(tc) if ToolCategory::of(tc).groups());
    if !is_groupable(entry) {
        return Some(entry_key(entry, ix));
    }
    let mut start = ix;
    while start > 0 && is_groupable(&entries[start - 1]) {
        start -= 1;
    }
    let grouped = start < ix || entries.get(ix + 1).is_some_and(is_groupable);
    if grouped && let ThreadEntry::ToolCall(first_tc) = &entries[start] {
        Some(format!("activity-{}", first_tc.id))
    } else {
        Some(entry_key(entry, ix))
    }
}
