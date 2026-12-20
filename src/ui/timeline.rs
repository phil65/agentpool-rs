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

use std::path::PathBuf;
use std::sync::Arc;

use agentpool_core::{
    services::agent::ToolCallBlock,
    shell,
    thread::{
        AcpThread, ActivityGroup, AssistantChunk, AssistantMessage, MessageRole,
        SessionMessageEntry, TerminalColor, TerminalState, ThreadEntry, ThreadStatus,
        ToolCallEntry, ToolCategory, ToolState, TranscriptRow, UserMessage, entry_key,
        outline::turns_in_view, tool_verb,
    },
};
use rune::{
    Cursor, El, FileDialogOptions, GrowthSpec, ScrollSpec, Span, SurfaceFit, Tx, col, el, icon,
    rich, row, spacer, text,
};
use rune_kit::{
    AnsiColor, AnsiLog, AnsiLogView, AnsiPalette, Badge, BadgeVariant, Button, ButtonVariant,
    Callout, Case, ControlSize, HoverCard, Kit, Markdown, Placement, Spinner,
    diff::{DiffMode, DiffState, DiffView},
    markdown, math,
};
use rune_theme_opencode::icons;

use crate::state::{AppState, OpenSessionState};

/// Width of the reading column.
const COLUMN_MAX_W: f32 = 860.0;
/// User prompts longer than this fold behind "Read more".
const PROMPT_FOLD_LINES: usize = 8;
/// Most terminal lines rendered inline in a tool call; older output is elided.
pub(crate) const TERMINAL_TAIL_LINES: usize = 400;

/// What every row renderer needs.
struct Ctx<'a> {
    s: &'a AppState,
    k: &'a Kit,
    session: &'a OpenSessionState,
    thread: &'a AcpThread,
    entries: &'a [ThreadEntry],
    scope: String,
    is_running: bool,
    hit_ix: Option<usize>,
    cwd: PathBuf,
}

impl<'a> Ctx<'a> {
    fn new(s: &'a AppState, k: &'a Kit) -> Self {
        let session = s.active_session();
        let thread = session.viewed_thread();
        Ctx {
            s,
            k,
            session,
            thread,
            entries: thread.entries(),
            scope: session.view_scope().to_string(),
            is_running: thread.is_running(),
            hit_ix: session.current_search_entry(),
            cwd: s.active_connection().active_session_cwd(),
        }
    }
}

/// Uniform fallback height for single-line folded tool/activity rows; multi-line prompts and
/// Markdown replies receive conservative lower-bound estimates from [`super::row_height`].
const ROW_ESTIMATE: f32 = 24.0;

pub fn render_transcript(s: &AppState, k: &Kit, layer: &mut Vec<El>) -> El {
    let session = s.active_session();
    let thread = session.viewed_thread();
    let entries = thread.entries();

    if entries.is_empty() {
        return empty_state(s, k);
    }

    let cx = Ctx::new(s, k);
    shell_hover_surface(&cx, layer);
    session
        .committed_visible_entries
        .set((session.visible_entries.start, session.visible_entries.end));

    // Rows build lazily, only the ones in the mounted window, and settled rows inside the
    // mounted window reuse their cached `El` subtrees via `rune::memo`.
    let (row_count, version, prefix_version) = session
        .with_row_projection(|proj| (proj.rows().len(), proj.version(), proj.prefix_version()));
    let estimates_ver = super::row_height::estimates_version(s, prefix_version);
    let kit = k.clone();
    let list = col()
        .key("transcript-entries")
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
                s.active_session()
                    .with_row_projection(|proj| proj.rows()[i].key().to_string().into())
            },
            move |s: &AppState, i| {
                let (row, stamp) = s
                    .active_session()
                    .with_row_projection(|proj| (proj.rows()[i].clone(), proj.row_stamp(i)));
                let cx = Ctx::new(s, &kit);
                build_virtual_row(&cx, &row, stamp)
            },
        )
        .virtual_rows_append_only()
        .virtual_rows_version(version)
        .virtual_rows_prefix_version(prefix_version)
        .virtual_row_estimates(super::row_height::estimate_active_row)
        .virtual_row_estimates_version(estimates_ver)
        .virtual_overscan(0.5, 0.25)
        // Session navigators show which turns are on screen; skip view commits while scrolling
        // within the same visible turns and < 1 pt of rail-band movement.
        .on_visible_rows(move |app: &mut AppState, range: std::ops::Range<usize>| {
            let entries = app.active_session().with_row_projection(|proj| {
                let rows = proj.rows();
                match (rows.get(range.start), range.end.checked_sub(1)) {
                    (Some(first), Some(last_ix)) => match rows.get(last_ix) {
                        Some(last) => *first.entry_range().start()..*last.entry_range().end() + 1,
                        None => 0..0,
                    },
                    _ => 0..0,
                }
            });
            let should_commit = should_commit_visible_entries(app.active_session(), &entries);
            let session = app.active_session_mut();
            session.visible_entries = entries.clone();
            if should_commit {
                session
                    .committed_visible_entries
                    .set((entries.start, entries.end));
            }
            should_commit
        });

    let mut column = col()
        .key("transcript-column")
        .w_full()
        .items_center()
        .on_layout_tx(|app: &mut AppState, [_, _, w, _], tx| {
            // The rows' text column: the list's width (capped) less its padding.
            let text_w = (w.min(COLUMN_MAX_W) - 40.0).max(0.0);
            if (app.transcript_text_width - text_w).abs() > 0.5 {
                app.transcript_text_width = text_w;
            } else {
                tx.live_only();
            }
        })
        .pb(16.0)
        .child(list);
    if cx.is_running {
        column = column.child(
            row()
                .key("streaming-indicator")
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

    let scroll_key = session.transcript_scroll_key();
    let scroller = col()
        .key(scroll_key.clone())
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::stick_bottom())
        .on_far_from_bottom_if(400.0, None, |app: &mut AppState, far| {
            let session = app.active_session_mut();
            let changed = session.transcript_far_from_bottom != far;
            session.transcript_far_from_bottom = far;
            changed
        })
        .child(column);

    let mut frame = el()
        .key("transcript-frame")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(scroller);
    // The turn rail on the right edge is the transcript's scroll bar and overview.
    let rail = super::session_rail::render_rail(s, k, layer);
    let jump_right = if rail.is_some() {
        20.0 + super::session_rail::RAIL_W
    } else {
        20.0
    };
    frame = frame.children(rail);
    if session.transcript_far_from_bottom {
        frame = frame.child(
            el().key("jump-to-latest")
                .pin(None, None, Some(jump_right), Some(12.0))
                .child(
                    Button::new("Jump to latest")
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Regular)
                        .icon(&icons::ARROW_DOWN_TO_LINE)
                        .on_press(move |app: &mut AppState, tx: &mut Tx| {
                            app.active_session_mut().transcript_far_from_bottom = false;
                            tx.scroll_to_bottom(scroll_key.clone());
                        })
                        .build(k),
                ),
        );
    }
    frame
}

fn empty_state(s: &AppState, k: &Kit) -> El {
    let connected = s.active_connection().is_connected();
    col()
        .key("transcript-empty")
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
    next: &std::ops::Range<usize>,
) -> bool {
    let (ps, pe) = session.committed_visible_entries.get();
    let prev = ps..pe;
    if prev == *next {
        return false;
    }
    let entry_count = session.viewed_thread().entries().len();
    let prev_all = prev.start == 0 && prev.end >= entry_count;
    let next_all = next.start == 0 && next.end >= entry_count;
    if prev_all != next_all {
        return true;
    }
    let turns = session.turn_outline();
    if turns_in_view(&turns, prev.clone()) != turns_in_view(&turns, next.clone()) {
        return true;
    }
    super::session_rail::band_moved_noticeably(session, &turns, entry_count, &prev, next)
}

fn build_virtual_row(cx: &Ctx, row: &TranscriptRow, stamp: u64) -> El {
    // Floating surfaces are mounted from `render_transcript` (`shell_hover_surface`).
    // Apply `.focus_return(scroll_key)` inside each `rune::memo` closure so memo placeholders
    // stay unmodified for Rune's `same_root_el` flattened-node reuse (`opencode-rune`).
    let scroll_key = cx.session.transcript_scroll_key();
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
            rune::memo(
                group.key.clone(),
                (&scroll_key, stamp, hit, cx.k.dark),
                || {
                    let mut discard = Vec::new();
                    activity_row(cx, group, &mut discard).focus_return(scroll_key.clone())
                },
            )
        }
        TranscriptRow::Entry { key, entry_ix } => {
            let ix = *entry_ix;
            let live = cx.is_running && ix + 1 == cx.entries.len();
            if live {
                let mut discard = Vec::new();
                return math::collect(key, || {
                    entry_row(cx, key, ix, &mut discard).focus_return(scroll_key)
                });
            }
            let hit = cx.hit_ix == Some(ix);
            let search_q = entry_search_query(cx, ix);
            let memo_id = key.to_string();
            match &cx.entries[ix] {
                ThreadEntry::User(_) => {
                    let expanded = cx.session.expanded_prompts.contains(key.as_str());
                    rune::memo(
                        memo_id,
                        (&scroll_key, stamp, hit, expanded, cx.k.dark),
                        || {
                            let mut discard = Vec::new();
                            entry_row(cx, key, ix, &mut discard).focus_return(scroll_key.clone())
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
                            math::collect(key, || {
                                entry_row(cx, key, ix, &mut discard).focus_return(scroll_key)
                            })
                        } else {
                            entry_row(cx, key, ix, &mut discard).focus_return(scroll_key)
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
                            cx.s.transcript_text_width as u32
                        };
                    let math_ver = if has_math { math::version(key) } else { 0 };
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
                            cx.k.dark,
                        ),
                        || {
                            let mut discard = Vec::new();
                            if has_math {
                                math::collect(key, || {
                                    entry_row(cx, key, ix, &mut discard)
                                        .focus_return(scroll_key.clone())
                                })
                            } else {
                                entry_row(cx, key, ix, &mut discard)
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
                        return entry_row(cx, key, ix, &mut discard).focus_return(scroll_key);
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
                            entry_row(cx, key, ix, &mut discard).focus_return(scroll_key.clone())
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
                            entry_row(cx, key, ix, &mut discard).focus_return(scroll_key.clone())
                        },
                    )
                }
                ThreadEntry::SessionMessage(sm) => {
                    let has_math = math::may_have_math(&sm.content);
                    if has_math {
                        cx.s.math_client.hold();
                    }
                    let math_ver = if has_math { math::version(key) } else { 0 };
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
                                math::collect(key, || {
                                    entry_row(cx, key, ix, &mut discard)
                                        .focus_return(scroll_key.clone())
                                })
                            } else {
                                entry_row(cx, key, ix, &mut discard)
                                    .focus_return(scroll_key.clone())
                            }
                        },
                    )
                }
                ThreadEntry::Error(_) | ThreadEntry::Notice(_) => {
                    rune::memo(memo_id, (&scroll_key, stamp, hit, cx.k.dark), || {
                        let mut discard = Vec::new();
                        entry_row(cx, key, ix, &mut discard).focus_return(scroll_key.clone())
                    })
                }
            }
        }
    }
}

fn entry_row(cx: &Ctx, key: &str, ix: usize, layer: &mut Vec<El>) -> El {
    let k = cx.k;
    let hit = cx.hit_ix == Some(ix);
    match &cx.entries[ix] {
        ThreadEntry::User(user) => user_row(cx, key, user, hit),
        ThreadEntry::Assistant(msg) => assistant_row(cx, key, ix, msg, hit),
        ThreadEntry::ToolCall(tc) => tool_row(cx, key, ix, tc, layer, hit),
        ThreadEntry::Compaction(comp) => {
            let expanded = cx
                .session
                .entry_view_state
                .is_compaction_expanded(&cx.scope, &comp.id);
            let cid = comp.id.clone();
            let sc = cx.scope.clone();
            let head_key = format!("{key}-head");
            let raw = comp.summary.as_arc_str();
            let mut out = col().key(key.to_string()).w_full().gap(6.0).child(
                disclosure_line(k, &head_key, "Context compacted", "", expanded, true).on_press(
                    move |app: &mut AppState, tx: &mut Tx| {
                        tx.keep_on_screen(head_key.clone());
                        app.active_session_mut()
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

fn user_row(cx: &Ctx, key: &str, user: &UserMessage, hit: bool) -> El {
    let k = cx.k;
    let content = user.content.as_arc_str().to_string();
    let long = content.lines().count() > PROMPT_FOLD_LINES || content.len() > 900;
    let expanded = cx.session.expanded_prompts.contains(key);

    let mut body = text(content)
        .font(k.ty.body)
        .color(k.c.text_base)
        .selectable(true);
    if long && !expanded {
        body = body.max_lines(PROMPT_FOLD_LINES);
    }
    let mut bubble = col()
        .key(format!("{key}-bubble"))
        .min_w(0.0)
        .max_w(620.0)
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
        let toggle_key = key.to_string();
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
                let set = &mut app.active_session_mut().expanded_prompts;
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
    row()
        .key(key.to_string())
        .w_full()
        .child(spacer())
        .child(bubble)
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
                    .code_frame(super::sketch::code_frame(k, cx.s.transcript_text_width))
                    .code_frame_key((k.dark, cx.s.transcript_text_width as u32))
                    .streaming(streaming)
                    .selectable(true)
                    .copy_source(true);
                if let Some(q) = entry_search_query(cx, ix) {
                    md = md.highlights(markdown::find(src.as_ref(), q, Case::Insensitive));
                }
                container = container.child(
                    el().key(format!("chunk-md-{ix}-{cix}"))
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
                    &format!("chunk-img-{ix}-{cix}"),
                    image_key,
                    mime_type,
                    decoded_bytes.as_ref(),
                ));
            }
        }
    }
    container
}

fn thought(cx: &Ctx, ix: usize, cix: usize, content: Arc<str>, streaming: bool) -> El {
    let k = cx.k;
    let expanded = cx
        .session
        .entry_view_state
        .is_thinking_expanded(&cx.scope, ix, cix);
    let head_key = format!("thought-{ix}-{cix}");
    let sc = cx.scope.clone();
    let tk = head_key.clone();
    let mut out = col()
        .key(format!("chunk-thought-{ix}-{cix}"))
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
        app.active_session_mut()
            .entry_view_state
            .toggle_thinking_block(&sc, ix, cix);
    });
    if streaming {
        head = head.child(Spinner::new().size(10.0).build(k));
    }
    out = out.child(head);
    if expanded {
        out = out.child(
            el().key(format!("thought-body-{ix}-{cix}"))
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
    let bytes_save = Arc::clone(bytes);
    let ext = match mime_type {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        _ => "png",
    };
    let default_name = format!("agent-image-{image_key}.{ext}");
    let thumb = el()
        .key(format!("img-thumb-{image_key}"))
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
        .gap(6.0)
        .child(text(dims_label).font(k.ty.small).color(k.c.text_muted))
        .child(spacer())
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

// ---------------------------------------------------------------------------------------------
// Tool calls

/// A run of tool calls as one row: "Read 3 files, 2 searches ›", unfolding to one line each.
fn activity_row(cx: &Ctx, group: &ActivityGroup, layer: &mut Vec<El>) -> El {
    let k = cx.k;
    let expanded = cx
        .session
        .entry_view_state
        .is_tool_call_expanded(&cx.scope, &group.key, false);
    let head_key = format!("{}-head", group.key);
    let verb = if group.running > 0 {
        progressive(group.verb)
    } else {
        group.verb
    };
    let mut head = disclosure_line(k, &head_key, verb, &group.detail, expanded, true);
    if group.failed > 0 {
        head = head.child(
            text(format!("· {} failed", group.failed))
                .font(k.ty.small)
                .color(k.c.danger.fg),
        );
    }
    if group.running > 0 {
        head = head.child(Spinner::new().size(10.0).build(k));
        if let Some(current) = &group.current {
            head = head.child(
                el().min_w(0.0).shrink().child(
                    text(strip_backticks(current).to_string())
                        .font(k.ty.small)
                        .color(k.c.text_faint)
                        .truncate(),
                ),
            );
        }
    }
    let gid = group.key.clone();
    let sc = cx.scope.clone();
    let hk = head_key.clone();
    head = head.on_press(move |app: &mut AppState, tx: &mut Tx| {
        tx.keep_on_screen(hk.clone());
        app.active_session_mut()
            .entry_view_state
            .toggle_tool_call(&sc, &gid, false);
    });
    let hit = cx
        .hit_ix
        .is_some_and(|ix| (group.first_ix..=group.last_ix).contains(&ix));
    if hit {
        head = head.fill(k.c.hover);
    }

    let mut out = col().key(group.key.clone()).w_full().gap(4.0).child(head);
    if expanded {
        let mut body = col()
            .key(format!("{}-body", group.key))
            .w_full()
            .pl(14.0)
            .gap(2.0);
        for ix in group.first_ix..=group.last_ix {
            if let ThreadEntry::ToolCall(tc) = &cx.entries[ix] {
                let key = entry_key(&cx.entries[ix], ix);
                body = body.child(tool_row(cx, &key, ix, tc, layer, cx.hit_ix == Some(ix)));
            }
        }
        out = out.child(body);
    }
    out
}

/// One tool call: a muted line ("Read src/main.rs", "Ran `cargo test` · run the tests"),
/// unfolding to its output.
fn tool_row(
    cx: &Ctx,
    key: &str,
    ix: usize,
    tc: &ToolCallEntry,
    layer: &mut Vec<El>,
    hit: bool,
) -> El {
    let k = cx.k;
    let category = ToolCategory::of(tc);
    let state = ToolState::of(tc);
    if category == ToolCategory::Subagent {
        return subagent_row(cx, key, tc);
    }
    let default_open = state == ToolState::Running && category == ToolCategory::Execute;
    let expanded =
        cx.session
            .entry_view_state
            .is_tool_call_expanded(&cx.scope, &tc.id, default_open);
    let has_details = !tc.blocks.is_empty() || !tc.locations.is_empty();
    let head_key = format!("{key}-head");

    let mut head = row()
        .key(head_key.clone())
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .center_y()
        .py(2.0)
        .radius(k.radius.sm)
        .cursor(if has_details {
            Cursor::Pointer
        } else {
            Cursor::Default
        });
    if hit {
        head = head.fill(k.c.hover);
    }

    let command = (category == ToolCategory::Execute)
        .then(|| shell_command_of(cx, tc))
        .flatten();

    if let Some(command) = command.as_deref() {
        let verb = if state == ToolState::Running {
            "Running"
        } else {
            "Ran"
        };
        head = head.child(text(verb).font(k.ty.small_medium).color(k.c.text_muted));
        if !expanded {
            head = head.child(shell_command(cx, key, &tc.id, command, false, layer));
        }
    } else {
        // A shell call whose command hasn't arrived yet (claude-agent-acp titles it "Terminal").
        let placeholder = matches!(tc.title.trim(), "" | "Terminal" | "terminal");
        let (verb, rest) = if category == ToolCategory::Execute && placeholder {
            ("Ran", "a command…")
        } else {
            split_title(category, &tc.title)
        };
        let verb = if state == ToolState::Running {
            progressive(verb)
        } else {
            verb
        };
        if !verb.is_empty() {
            head = head.child(text(verb).font(k.ty.small_medium).color(k.c.text_muted));
        }
        head = head.child(
            el().min_w(0.0).shrink().child(
                text(rest.to_string())
                    .font(k.ty.small)
                    .color(if verb.is_empty() {
                        k.c.text_muted
                    } else {
                        k.c.text_base
                    })
                    .truncate(),
            ),
        );
    }
    if has_details {
        head = head.child(chevron(k, expanded));
    }
    head = match state {
        ToolState::Running => head.child(Spinner::new().size(10.0).build(k)),
        ToolState::Failed => head.child(text("Failed").font(k.ty.small).color(k.c.danger.fg)),
        ToolState::Cancelled => {
            head.child(text("Cancelled").font(k.ty.small).color(k.c.text_faint))
        }
        ToolState::Completed => head,
    };
    if has_details {
        let tc_id = tc.id.clone();
        let sc = cx.scope.clone();
        let hk = head_key.clone();
        head = head.on_press(move |app: &mut AppState, tx: &mut Tx| {
            tx.keep_on_screen(hk.clone());
            app.active_session_mut()
                .entry_view_state
                .toggle_tool_call(&sc, &tc_id, default_open);
        });
    }

    let mut out = col().key(key.to_string()).w_full().gap(6.0).child(head);
    if expanded && let Some(command) = command.as_deref() {
        out = out.child(shell_command(cx, key, &tc.id, command, true, layer));
    }
    if expanded && has_details {
        out = out.child(tool_details(cx, ix, tc));
    }
    out
}

/// The command of a shell tool call, with its shlens summary beside it and the parsed flow in
/// a hover card.
fn shell_command(
    cx: &Ctx,
    key: &str,
    tc_id: &str,
    command: &str,
    expanded: bool,
    layer: &mut Vec<El>,
) -> El {
    let k = cx.k;
    let first_line = command.lines().next().unwrap_or(command).to_string();
    // Without a cwd shlens keeps paths relative to where the command starts: shorter to read.
    let explanation = shell::explain(command, None);
    let informative = explanation.is_informative();

    // Everything on the way down to the text must be allowed to shrink, or a long command
    // pushes past the column instead of ending in an ellipsis. The command gives way before
    // the (shorter, more useful) shlens summary does.
    let mut trigger = row()
        .key(format!("{key}-cmd"))
        .min_w(0.0)
        .gap(8.0)
        .center_y();
    if expanded {
        trigger = trigger.w_full().child(
            el().w_full().min_w(0.0).scroll_x().child(
                text(command.to_string())
                    .font(mono_small(k))
                    .color(k.c.text_base)
                    .selectable(true),
            ),
        );
    } else {
        trigger = trigger.shrink().child(
            el().min_w(0.0).shrink_by(3.0).child(
                text(first_line)
                    .font(mono_small(k))
                    .color(k.c.text_base)
                    .truncate(),
            ),
        );
    }
    if informative && !expanded {
        trigger = trigger.child(
            el().min_w(0.0).shrink().child(
                text(explanation.summary.clone())
                    .font(k.ty.small)
                    .color(k.c.text_faint)
                    .truncate(),
            ),
        );
    }
    if !informative && !command.contains('\n') {
        return if expanded {
            el().grow(1.0).min_w(0.0).child(trigger)
        } else {
            el().min_w(0.0).shrink().child(trigger)
        };
    }

    let card = shell_card(cx, key, tc_id, &explanation, trigger, false);
    // `HoverCard` wraps the trigger in an anchor row that is `w_full` but not shrinkable.
    if expanded {
        el().grow(1.0)
            .min_w(0.0)
            .child(card.build(k, layer).w_full().min_w(0.0))
    } else {
        el().min_w(0.0)
            .shrink()
            .child(card.build(k, layer).min_w(0.0).shrink())
    }
}

/// The command a shell tool call runs, from its terminal or its input.
fn shell_command_of(cx: &Ctx, tc: &ToolCallEntry) -> Option<String> {
    let terminal_command = tc.blocks.iter().find_map(|b| match b {
        ToolCallBlock::Terminal { terminal_id } => cx
            .thread
            .terminal(terminal_id)
            .and_then(|t| t.command.clone()),
        _ => None,
    });
    shell::command_of(tc, terminal_command.as_deref())
}

/// The hover card explaining a shell command. Its row builds it for the anchor around the
/// command (`with_body` false); the view builds it again with the body for the open card's
/// surface (`shell_hover_surface`), since rows build lazily, outside the view's layer.
fn shell_card(
    cx: &Ctx,
    key: &str,
    tc_id: &str,
    explanation: &shell::ShellExplanation,
    trigger: El,
    with_body: bool,
) -> HoverCard {
    let id_in = tc_id.to_string();
    let id_out = tc_id.to_string();
    let trigger = trigger.on_hover_change(move |app: &mut AppState, inside, _| {
        let session = app.active_session_mut();
        if inside {
            session.shell_hover = Some(id_in.clone());
        } else if session.shell_hover.as_deref() == Some(id_in.as_str()) {
            session.shell_hover = None;
        }
    });
    let open = cx.session.shell_hover.as_deref() == Some(tc_id);
    let mut card = HoverCard::new(format!("{key}-shell"))
        .trigger(trigger)
        .open(open)
        .placement(Placement::BottomStart)
        .gutter(6.0)
        .width(600.0)
        .label("What this command does")
        .on_hover(move |app: &mut AppState, over| {
            let session = app.active_session_mut();
            if over {
                session.shell_hover = Some(id_out.clone());
            } else if session.shell_hover.as_deref() == Some(id_out.as_str()) {
                session.shell_hover = None;
            }
        });
    if open && with_body {
        card = card.child(shell_card_body(cx.k, key, explanation));
    }
    card
}

/// Mounts the open shell hover card's surface into the view's layer, anchored to the command
/// in its (built) row.
fn shell_hover_surface(cx: &Ctx, layer: &mut Vec<El>) {
    let Some(id) = cx.session.shell_hover.as_deref() else {
        return;
    };
    let Some((ix, tc)) = cx.entries.iter().enumerate().find_map(|(ix, e)| match e {
        ThreadEntry::ToolCall(tc) if tc.id == id => Some((ix, tc)),
        _ => None,
    }) else {
        return;
    };
    let Some(command) = shell_command_of(cx, tc) else {
        return;
    };
    let explanation = shell::explain(&command, None);
    if !explanation.is_informative() && !command.contains('\n') {
        return;
    }
    let key = entry_key(&cx.entries[ix], ix);
    let _anchor = shell_card(cx, &key, id, &explanation, el(), true).build(cx.k, layer);
}

fn shell_card_body(k: &Kit, key: &str, ex: &shell::ShellExplanation) -> El {
    let mut body = col()
        .key(format!("{key}-shell-body"))
        .w_full()
        .gap(8.0)
        .padding(8.0)
        .child(
            text(ex.command.clone())
                .font(mono_small(k))
                .color(k.c.text_muted)
                .wrap()
                .max_lines(6),
        );
    if ex.is_informative() {
        // Strip shlens's Mermaid `#96;` backtick entity so labels don't render it literally.
        let diagram = format!("````mermaid\n{}\n````", ex.mermaid.replace("#96;", ""));
        body = body.child(
            el().key(format!("{key}-shell-graph"))
                .w_full()
                .max_h(320.0)
                .scroll(ScrollSpec::default())
                .child(Markdown::new(&diagram).build(k)),
        );
    }
    let deletes: Vec<String> = ex
        .files_deleted
        .iter()
        .chain(&ex.files_deleted_matching)
        .cloned()
        .collect();
    let files = [
        ("writes", &ex.files_written),
        ("deletes", &deletes),
        ("reads", &ex.files_read),
    ];
    for (verb, list) in files {
        if list.is_empty() {
            continue;
        }
        body = body.child(
            row()
                .gap(6.0)
                .flex_wrap()
                .child(text(verb).font(k.ty.small_medium).color(k.c.text_muted))
                .child(
                    el().min_w(0.0).shrink().child(
                        text(list.join(", "))
                            .font(k.ty.small)
                            .color(k.c.text_base)
                            .wrap(),
                    ),
                ),
        );
    }
    if !ex.complete {
        body = body.child(
            text("Still arriving, or partly unparsed")
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    }
    body
}

fn subagent_row(cx: &Ctx, key: &str, tc: &ToolCallEntry) -> El {
    let session_id = tc.blocks.iter().find_map(|b| match b {
        ToolCallBlock::SubagentSession { session_id } => Some(session_id.clone()),
        _ => None,
    });
    let sub = session_id
        .as_deref()
        .and_then(|sid| cx.thread.find_thread(sid));
    let label = sub
        .and_then(|sub| sub.title())
        .map(str::to_string)
        .unwrap_or_else(|| strip_backticks(&tc.title).to_string());
    let state = match sub {
        Some(sub) => SubagentState::of(sub),
        None => match ToolState::of(tc) {
            ToolState::Running => SubagentState::Running,
            ToolState::Failed => SubagentState::Failed,
            _ => SubagentState::Done,
        },
    };
    subagent_line(cx.k, key, &label, state, session_id)
}

/// Where a subagent is, for its launch row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SubagentState {
    Running,
    Waiting,
    Failed,
    Done,
}

impl SubagentState {
    fn of(sub: &AcpThread) -> Self {
        match sub.status() {
            ThreadStatus::Running => Self::Running,
            ThreadStatus::RequiresAction => Self::Waiting,
            ThreadStatus::Idle { stop_reason } => match stop_reason.as_deref() {
                Some("error" | "failed" | "refusal") => Self::Failed,
                _ => Self::Done,
            },
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Waiting => "Waiting",
            Self::Failed => "Failed",
            Self::Done => "Delegated",
        }
    }
}

/// One quiet line for a subagent launch: state, title, and a chevron that opens it.
fn subagent_line(
    k: &Kit,
    key: &str,
    label: &str,
    state: SubagentState,
    session_id: Option<String>,
) -> El {
    let verb_color = if state == SubagentState::Failed {
        k.c.danger.fg
    } else {
        k.c.text_muted
    };
    let mut line = row()
        .key(key.to_string())
        .w_full()
        .gap(6.0)
        .center_y()
        .py(2.0)
        .child(accent_bar(k))
        .child(text(state.verb()).font(k.ty.small_medium).color(verb_color))
        .child(
            el().min_w(0.0).shrink().child(
                text(label.to_string())
                    .font(k.ty.small)
                    .color(k.c.text_base)
                    .truncate(),
            ),
        );
    if matches!(state, SubagentState::Running | SubagentState::Waiting) {
        line = line.child(Spinner::new().size(10.0).build(k));
    }
    if let Some(sid) = session_id {
        line = line
            .cursor(Cursor::Pointer)
            .child(spacer())
            .child(icon(&icons::CHEVRON_RIGHT, 12.0).color(k.c.icon_faint))
            .on_press(move |app: &mut AppState| app.inspect_subagent(Some(sid.clone())));
    }
    line
}

/// A name for a session in this transcript: the main agent, a subagent's title, or its id.
fn session_name(cx: &Ctx, sid: Option<&str>) -> String {
    let Some(sid) = sid else {
        return "another agent".to_string();
    };
    let root = &cx.session.thread;
    if root.session_id() == Some(sid) {
        return "the main agent".to_string();
    }
    root.find_thread(sid)
        .map(AcpThread::subagent_display_title)
        .unwrap_or_else(|| sid.to_string())
}

/// Messages between sessions. A task handed to a subagent that no tool call shows becomes
/// that subagent's launch row (claude-agent-acp runs subagents as sessions of their own);
/// the others read as who wrote to whom.
fn session_message_row(cx: &Ctx, key: &str, ix: usize, sm: &SessionMessageEntry) -> El {
    let k = cx.k;
    let content = sm.content.as_arc_str();
    let (verb, who) = match MessageRole::of(cx.thread, sm) {
        MessageRole::Delegated { subagent } => {
            let sub = cx.thread.find_thread(&subagent);
            let label = sub.map_or_else(
                || session_name(cx, Some(&subagent)),
                AcpThread::subagent_display_title,
            );
            let state = sub.map_or(SubagentState::Done, SubagentState::of);
            let mut out = col()
                .key(key.to_string())
                .w_full()
                .gap(2.0)
                .child(subagent_line(
                    k,
                    &format!("{key}-head"),
                    &label,
                    state,
                    Some(subagent),
                ));
            let task = content.trim();
            if !task.is_empty() {
                out = out.child(
                    el().pl(9.0).w_full().child(
                        text(task.to_string())
                            .font(k.ty.small)
                            .color(k.c.text_muted)
                            .max_lines(2),
                    ),
                );
            }
            return out;
        }
        MessageRole::Reply { subagent } => ("Reply from", session_name(cx, Some(&subagent))),
        MessageRole::Task { from } => ("Task from", session_name(cx, from.as_deref())),
        MessageRole::Sent { to } => ("Message to", session_name(cx, to.as_deref())),
        MessageRole::Other => (
            "Message from",
            session_name(cx, sm.sender_session_id.as_deref()),
        ),
    };
    col()
        .key(key.to_string())
        .w_full()
        .gap(4.0)
        .child(
            row()
                .gap(6.0)
                .center_y()
                .child(accent_bar(k))
                .child(text(verb).font(k.ty.small).color(k.c.text_muted))
                .child(
                    el().min_w(0.0).shrink().child(
                        text(who)
                            .font(k.ty.small_medium)
                            .color(k.c.text_base)
                            .truncate(),
                    ),
                ),
        )
        .child({
            let mut md = Markdown::new(content.as_ref())
                .code_frame(super::sketch::code_frame(k, cx.s.transcript_text_width))
                .code_frame_key((k.dark, cx.s.transcript_text_width as u32))
                .selectable(true);
            if let Some(q) = entry_search_query(cx, ix) {
                md = md.highlights(markdown::find(content.as_ref(), q, Case::Insensitive));
            }
            el().pl(9.0).w_full().child(md.build(k))
        })
}

fn tool_details(cx: &Ctx, ix: usize, tc: &ToolCallEntry) -> El {
    let k = cx.k;
    let mut details = col()
        .key(format!("tc-details-{}", tc.id))
        .w_full()
        .pl(14.0)
        .gap(8.0);

    if !tc.locations.is_empty() {
        let mut locs = row().gap(12.0).flex_wrap();
        for (lix, loc) in tc.locations.iter().enumerate() {
            let label = match loc.line {
                Some(ln) => format!("{}:{ln}", loc.path.display()),
                None => loc.path.display().to_string(),
            };
            let open_path = cx.cwd.join(&loc.path);
            locs = locs.child(
                row()
                    .key(format!("tc-loc-{ix}-{lix}"))
                    .gap(4.0)
                    .center_y()
                    .cursor(Cursor::Pointer)
                    .child(icon(&icons::OPEN_FILE, 12.0).color(k.c.icon_muted))
                    .child(text(label).font(k.ty.small).color(k.c.text_muted))
                    .on_press(move |app: &mut AppState| app.open_file_in_viewer(open_path.clone())),
            );
        }
        details = details.child(locs);
    }

    for (bix, block) in tc.blocks.iter().enumerate() {
        match block {
            ToolCallBlock::Text(t) => {
                details = details.child(code_block(
                    k,
                    &format!("tc-txt-{ix}-{bix}"),
                    tail_lines(t.trim_end(), TERMINAL_TAIL_LINES),
                ));
            }
            ToolCallBlock::Diff { changed_files, .. } => {
                details = details.child(diff_block(cx, ix, bix, tc, *changed_files));
            }
            ToolCallBlock::Terminal { terminal_id } => {
                let term_key = format!("tc-term-{ix}-{bix}");
                if let Some(term) = cx.thread.terminal(terminal_id) {
                    if let Some(el) = terminal_block(k, &term_key, term) {
                        details = details.child(el);
                    }
                } else {
                    details = details.child(code_block(
                        k,
                        &term_key,
                        format!("Terminal `{terminal_id}`"),
                    ));
                }
            }
            ToolCallBlock::SubagentSession { session_id } => {
                let sub_id = session_id.clone();
                let label = cx
                    .thread
                    .find_thread(session_id)
                    .and_then(|sub| sub.title())
                    .unwrap_or(session_id.as_str())
                    .to_string();
                details = details.child(
                    row()
                        .key(format!("tc-sub-{ix}-{bix}"))
                        .gap(6.0)
                        .center_y()
                        .cursor(Cursor::Pointer)
                        .child(icon(&icons::BRANCH, 12.0).color(k.c.icon_muted))
                        .child(
                            text(format!("Open subagent · {label}"))
                                .font(k.ty.small)
                                .color(k.c.text_muted),
                        )
                        .on_press(move |app: &mut AppState| {
                            app.inspect_subagent(Some(sub_id.clone()))
                        }),
                );
            }
        }
    }
    details
}

fn diff_block(cx: &Ctx, ix: usize, bix: usize, tc: &ToolCallEntry, changed_files: usize) -> El {
    let k = cx.k;
    let session = cx.session;
    let diff_key = crate::state::diff_state_key(&tc.id, bix);
    let diff_label = if changed_files == 1 {
        "1 file changed".to_string()
    } else {
        format!("{changed_files} files changed")
    };
    let Some((_, diff_state)) = session.diff_states.get(&diff_key) else {
        // No parsable patch (e.g. the agent sent no unified diff text): still say what changed.
        return el()
            .key(format!("tc-diff-none-{ix}-{bix}"))
            .child(text(diff_label).font(k.ty.small).color(k.c.text_muted));
    };
    let diff_h = diff_view_height(diff_state);
    let dk_get = diff_key.clone();
    let dk_mut = diff_key;
    let split = session.diff_mode == DiffMode::Split;
    let header = row()
        .key(format!("diff-hdr-{ix}-{bix}"))
        .w_full()
        .center_y()
        .gap(6.0)
        .child(text(diff_label).font(k.ty.small).color(k.c.text_muted))
        .child(spacer())
        .child(
            Button::new(if split { "Unified" } else { "Split" })
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .icon(if split {
                    &icons::UNIFIED
                } else {
                    &icons::SPLIT
                })
                .on_press(|app: &mut AppState| {
                    let sess = app.active_session_mut();
                    sess.diff_mode = match sess.diff_mode {
                        DiffMode::Unified => DiffMode::Split,
                        DiffMode::Split => DiffMode::Unified,
                    };
                    let m = sess.diff_mode;
                    for (_, st) in sess.diff_states.values_mut() {
                        st.set_mode(m);
                    }
                })
                .build(k),
        );
    let view = DiffView::new(
        move |app: &AppState| {
            &app.active_session()
                .diff_states
                .get(&dk_get)
                .expect("diff state synced")
                .1
        },
        move |app: &mut AppState| {
            &mut app
                .active_session_mut()
                .diff_states
                .get_mut(&dk_mut)
                .expect("diff state synced")
                .1
        },
    )
    .key(format!("diff-view-{ix}-{bix}"))
    .build(cx.s, k);
    col()
        .key(format!("tc-diff-wrap-{ix}-{bix}"))
        .w_full()
        .gap(4.0)
        .child(header)
        .child(
            el().key(format!("tc-diff-box-{ix}-{bix}"))
                .w_full()
                .h(diff_h)
                .radius(k.radius.md)
                .border(1.0, k.c.border_muted)
                .child(view),
        )
}

// ---------------------------------------------------------------------------------------------
// Small pieces

/// A muted, pressable line: `verb` (muted) + `detail` + chevron.
fn disclosure_line(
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

fn chevron(k: &Kit, expanded: bool) -> El {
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

fn accent_bar(k: &Kit) -> El {
    el().w(3.0).h(14.0).radius(1.5).fill(k.c.icon_accent)
}

/// Active transcript search query when entry `ix` has at least one match, so non-matching rows
/// stay memo-cached while typing in `FindBar`.
fn entry_search_query<'a>(cx: &'a Ctx<'a>, ix: usize) -> Option<&'a str> {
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
fn code_block(k: &Kit, key: &str, content: String) -> El {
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

/// Styled VT100 terminal output resolved through [`AnsiPalette::from_kit`] so 16/256/truecolor
/// ANSI output, bold, dim, italic, underline, and inverse video follow dark/light themes cleanly.
fn terminal_block(k: &Kit, key: &str, term: &TerminalState) -> Option<El> {
    let lines = term.buffer.lines();
    let exit_note = term
        .exit_status
        .as_ref()
        .and_then(|e| e.exit_code)
        .filter(|&c| c != 0)
        .map(|c| format!("[exit {c}]"));
    if lines.is_empty() && exit_note.is_none() {
        return None;
    }

    let palette = AnsiPalette::from_kit(k);
    let total = lines.len();
    let skip = total.saturating_sub(TERMINAL_TAIL_LINES);
    let mut buf = String::new();
    let mut spans: Vec<Span> = Vec::new();

    if skip > 0 {
        let note = format!("… {skip} earlier lines not shown\n");
        spans.push(Span::new(0, note.len() - 1).color(k.c.text_faint));
        buf.push_str(&note);
    }

    let resolve_color = |c: TerminalColor| match c {
        TerminalColor::Default => None,
        TerminalColor::Idx(idx) => Some(palette.resolve_index(idx)),
        TerminalColor::Rgb(r, g, b) => Some(palette.resolve(AnsiColor::Rgb(r, g, b))),
    };

    for (lix, line) in lines[skip..].iter().enumerate() {
        if lix > 0 {
            buf.push('\n');
        }
        for seg in &line.spans {
            if seg.text.is_empty() {
                continue;
            }
            let start = buf.len();
            buf.push_str(&seg.text);
            let end = buf.len();
            let st = seg.style;

            let raw_fg = resolve_color(st.fg);
            let raw_bg = resolve_color(st.bg);
            let (mut eff_fg, eff_bg) = if st.inverse {
                (
                    Some(raw_bg.unwrap_or(k.c.bg_deep)),
                    Some(raw_fg.unwrap_or(k.c.text_base)),
                )
            } else {
                (raw_fg, raw_bg)
            };
            if st.dim {
                let base = eff_fg.unwrap_or(k.c.text_base);
                eff_fg = Some(base.alpha(base.a * 0.62));
            }

            let mut span = Span::new(start, end);
            let mut styled = false;
            if let Some(fg) = eff_fg {
                span = span.color(fg);
                styled = true;
            }
            if let Some(bg) = eff_bg {
                span = span.bg(bg, 0.0);
                styled = true;
            }
            if st.bold {
                span = span.weight(600.0);
                styled = true;
            }
            if st.italic {
                span = span.italic();
                styled = true;
            }
            if st.underline {
                span = span.underline(eff_fg.unwrap_or(k.c.text_base));
                styled = true;
            }
            if styled {
                spans.push(span);
            }
        }
    }

    if let Some(note) = exit_note {
        if !buf.is_empty() {
            buf.push('\n');
        }
        let start = buf.len();
        buf.push_str(&note);
        spans.push(Span::new(start, buf.len()).color(k.c.danger.fg));
    }

    if buf.trim().is_empty() {
        return None;
    }

    let text_el = if spans.is_empty() {
        text(buf)
            .font(k.ty.mono)
            .color(k.c.text_base)
            .by_line()
            .wrap()
            .selectable(true)
    } else {
        rich(buf, spans)
            .font(k.ty.mono)
            .color(k.c.text_base)
            .by_line()
            .wrap()
            .selectable(true)
    };

    Some(
        el().key(key.to_string())
            .w_full()
            .px(10.0)
            .py(8.0)
            .radius(k.radius.md)
            .fill(k.c.bg_deep)
            .child(text_el),
    )
}

/// The mono face at the size of the small UI text, for commands inside muted lines.
fn mono_small(k: &Kit) -> rune::TextStyle {
    rune::TextStyle {
        size: k.ty.small.size,
        line_height: k.ty.small.line_height,
        ..k.ty.mono
    }
}

/// "Read" → "Reading" for a step that is still running.
fn progressive(verb: &'static str) -> &'static str {
    match verb {
        "Read" => "Reading",
        "Listed" => "Listing",
        "Edited" | "Edit" => "Editing",
        "Deleted" | "Delete" => "Deleting",
        "Moved" | "Move" => "Moving",
        "Searched" | "Search" => "Searching",
        "Ran" | "Run" => "Running",
        "Fetched" | "Fetch" => "Fetching",
        "Thought" => "Thinking",
        "Started" => "Starting",
        "Used" => "Using",
        "Wrote" | "Write" => "Writing",
        other => other,
    }
}

/// Split an ACP tool title into a muted verb and the rest: "Read src/main.rs" → ("Read",
/// "src/main.rs"); a title without a known leading verb gets the category's verb, and tools of
/// no particular kind show their title alone.
fn split_title(category: ToolCategory, title: &str) -> (&'static str, &str) {
    // Leading words agents use, in any tense, and the past-tense verb they become: titles come
    // as "Read src/x", "Reading file: src/x", "Listed: /src", "Editing files", "Found 1 matches"
    // (claude-agent-acp, codex-acp, agentpool; see core's ACP fixture tests).
    const VERBS: &[(&[&str], &str)] = &[
        (&["read", "reading", "view", "viewing"], "Read"),
        (&["list", "listed", "listing", "ls"], "Listed"),
        (
            &["edit", "edited", "editing", "patch", "patching"],
            "Edited",
        ),
        (
            &["write", "wrote", "writing", "create", "created", "creating"],
            "Wrote",
        ),
        (
            &[
                "delete", "deleted", "deleting", "remove", "removed", "removing",
            ],
            "Deleted",
        ),
        (
            &["move", "moved", "moving", "rename", "renamed", "renaming"],
            "Moved",
        ),
        (
            &[
                "search",
                "searched",
                "searching",
                "grep",
                "glob",
                "find",
                "found",
            ],
            "Searched",
        ),
        (&["fetch", "fetched", "fetching"], "Fetched"),
        (&["run", "ran", "running"], "Ran"),
    ];
    let title = strip_backticks(title.trim());
    let (first, rest) = title.split_once(char::is_whitespace).unwrap_or((title, ""));
    let word = first.trim_end_matches(':').to_ascii_lowercase();
    if let Some((_, verb)) = VERBS
        .iter()
        .find(|(words, _)| words.contains(&word.as_str()))
    {
        let rest = rest.trim();
        if !rest.is_empty() {
            return (verb, clean_subject(rest));
        }
    }
    match category {
        ToolCategory::Other | ToolCategory::Think | ToolCategory::SwitchMode => ("", title),
        cat => (tool_verb(cat), title),
    }
}

/// The subject after a title's verb, without a "file:" / "file " noun before a path and
/// without quotes around it: "file: src/x" and "file '/src/x'" → "src/x".
fn clean_subject(rest: &str) -> &str {
    let mut rest = rest.trim();
    for noun in ["file", "files", "directory", "folder"] {
        if let Some(after) = rest.strip_prefix(noun) {
            let after_trim = after.trim_start_matches(':').trim_start();
            let names_a_path =
                after.starts_with(':') || after_trim.starts_with(['\'', '"', '/', '`', '.', '~']);
            if names_a_path && !after_trim.is_empty() {
                rest = after_trim;
                break;
            }
        }
    }
    for q in ['\'', '"', '`'] {
        if let Some(inner) = rest.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner;
        }
    }
    rest
}

fn strip_backticks(s: &str) -> &str {
    s.strip_prefix('`')
        .and_then(|r| r.strip_suffix('`'))
        .unwrap_or(s)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_split_into_verb_and_rest() {
        assert_eq!(
            split_title(ToolCategory::Read, "Read src/main.rs"),
            ("Read", "src/main.rs")
        );
        assert_eq!(
            split_title(ToolCategory::Edit, "Edit `Cargo.toml`"),
            ("Edited", "Cargo.toml")
        );
        assert_eq!(
            split_title(ToolCategory::Search, "grep \"foo\" src"),
            ("Searched", "\"foo\" src")
        );
        assert_eq!(
            split_title(ToolCategory::Read, "src/lib.rs"),
            ("Read", "src/lib.rs")
        );
        assert_eq!(
            split_title(ToolCategory::Other, "Inspect exports"),
            ("", "Inspect exports")
        );
        assert_eq!(progressive("Read"), "Reading");
        // Titles as claude-agent-acp, codex-acp and agentpool send them (core fixture tests).
        assert_eq!(
            split_title(ToolCategory::Read, "Reading file: /src/lib.rs"),
            ("Read", "/src/lib.rs")
        );
        assert_eq!(
            split_title(ToolCategory::Read, "Read: /src/lib.rs"),
            ("Read", "/src/lib.rs")
        );
        assert_eq!(
            split_title(ToolCategory::Read, "Read file '/workspace/src/a.ts'"),
            ("Read", "/workspace/src/a.ts")
        );
        assert_eq!(
            split_title(ToolCategory::List, "Listed: /workspace/src"),
            ("Listed", "/workspace/src")
        );
        assert_eq!(
            split_title(ToolCategory::List, "List files in 'src'"),
            ("Listed", "files in 'src'")
        );
        assert_eq!(
            split_title(ToolCategory::Edit, "Editing: /src/lib.rs"),
            ("Edited", "/src/lib.rs")
        );
        assert_eq!(
            split_title(ToolCategory::Edit, "Editing files"),
            ("Edited", "files")
        );
        assert_eq!(
            split_title(ToolCategory::Search, "Found 1 matches"),
            ("Searched", "1 matches")
        );
        assert_eq!(
            split_title(ToolCategory::Search, "Searching: fn answer"),
            ("Searched", "fn answer")
        );
        assert_eq!(split_title(ToolCategory::Edit, "Edit"), ("Edited", "Edit"));
    }
}
