//! Tool calls, grouped activity rows, diffs, subagents, and session messages.

use agentpool_core::{
    services::agent::ToolCallBlock,
    thread::{
        AcpThread, ActivityGroup, MessageRole, SessionMessageEntry, ThreadEntry, ThreadStatus,
        ToolCallEntry, ToolCategory, ToolState, entry_key, tool_verb,
    },
};
use rune::{Cursor, El, Tx, col, el, icon, row, spacer, text};
use rune_kit::{
    Button, ButtonVariant, Case, ControlSize, Markdown, Spinner,
    diff::{DiffMode, DiffView},
    markdown,
};
use rune_theme_opencode::icons;

use super::shell::{shell_command, shell_command_of};
use super::terminal::terminal_block;
use super::{
    Ctx, TERMINAL_TAIL_LINES, accent_bar, chevron, code_block, diff_view_height, disclosure_line,
    entry_search_query, tail_lines,
};
use crate::state::AppState;
use crate::ui::sketch;

// ---------------------------------------------------------------------------------------------
// Tool calls

/// A run of tool calls as one row: "Read 3 files, 2 searches ›", unfolding to one line each.
pub(super) fn activity_row(cx: &Ctx, group: &ActivityGroup, layer: &mut Vec<El>) -> El {
    let k = cx.k;
    let expanded = cx
        .session
        .entry_view_state
        .is_tool_call_expanded(&cx.scope, &group.key, false);
    let group_key = cx.target.key(&group.key);
    let head_key = format!("{group_key}-head");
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
    let t = cx.target.clone();
    head = head.on_press(move |app: &mut AppState, tx: &mut Tx| {
        tx.keep_on_screen(hk.clone());
        t.session_mut(app)
            .entry_view_state
            .toggle_tool_call(&sc, &gid, false);
    });
    let hit = cx
        .hit_ix
        .is_some_and(|ix| (group.first_ix..=group.last_ix).contains(&ix));
    if hit {
        head = head.fill(k.c.hover);
    }

    let mut out = col().key(group_key.clone()).w_full().gap(4.0).child(head);
    if expanded {
        let mut body = col()
            .key(format!("{group_key}-body"))
            .w_full()
            .pl(14.0)
            .gap(2.0);
        for ix in group.first_ix..=group.last_ix {
            if let ThreadEntry::ToolCall(tc) = &cx.entries[ix] {
                let key = cx.target.key(&entry_key(&cx.entries[ix], ix));
                body = body.child(tool_row(cx, &key, ix, tc, layer, cx.hit_ix == Some(ix)));
            }
        }
        out = out.child(body);
    }
    out
}

/// One tool call: a muted line ("Read src/main.rs", "Ran `cargo test` · run the tests"),
/// unfolding to its output.
pub(super) fn tool_row(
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
        let t = cx.target.clone();
        head = head.on_press(move |app: &mut AppState, tx: &mut Tx| {
            tx.keep_on_screen(hk.clone());
            t.session_mut(app)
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
    subagent_line(cx, key, &label, state, session_id)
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
    cx: &Ctx,
    key: &str,
    label: &str,
    state: SubagentState,
    session_id: Option<String>,
) -> El {
    let k = cx.k;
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
        let t = cx.target.clone();
        line = line
            .cursor(Cursor::Pointer)
            .child(spacer())
            .child(icon(&icons::CHEVRON_RIGHT, 12.0).color(k.c.icon_faint))
            .on_press(move |app: &mut AppState| app.inspect_subagent_for(&t, Some(sid.clone())));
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
pub(super) fn session_message_row(cx: &Ctx, key: &str, ix: usize, sm: &SessionMessageEntry) -> El {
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
                    cx,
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
                .code_frame(sketch::code_frame(k, cx.text_width))
                .code_frame_key((k.dark, cx.text_width as u32))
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
        .key(cx.target.key(&format!("tc-details-{}", tc.id)))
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
                    .key(cx.target.key(&format!("tc-loc-{ix}-{lix}")))
                    .gap(4.0)
                    .center_y()
                    .cursor(Cursor::Pointer)
                    .help("Open file in split")
                    .child(icon(&icons::OPEN_FILE, 12.0).color(k.c.icon_muted))
                    .child(text(label).font(k.ty.small).color(k.c.text_muted))
                    .on_press(move |app: &mut AppState| {
                        app.open_file_in_tab(open_path.clone(), true);
                    }),
            );
        }
        details = details.child(locs);
    }

    for (bix, block) in tc.blocks.iter().enumerate() {
        match block {
            ToolCallBlock::Text(t) => {
                details = details.child(code_block(
                    k,
                    &cx.target.key(&format!("tc-txt-{ix}-{bix}")),
                    tail_lines(t.trim_end(), TERMINAL_TAIL_LINES),
                ));
            }
            ToolCallBlock::Diff {
                patch,
                changed_files,
            } => {
                details = details.child(diff_block(
                    cx,
                    ix,
                    bix,
                    tc,
                    patch.as_deref(),
                    *changed_files,
                ));
            }
            ToolCallBlock::Terminal { terminal_id } => {
                let term_key = cx.target.key(&format!("tc-term-{ix}-{bix}"));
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
                let t = cx.target.clone();
                let label = cx
                    .thread
                    .find_thread(session_id)
                    .and_then(|sub| sub.title())
                    .unwrap_or(session_id.as_str())
                    .to_string();
                details = details.child(
                    row()
                        .key(cx.target.key(&format!("tc-sub-{ix}-{bix}")))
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
                            app.inspect_subagent_for(&t, Some(sub_id.clone()))
                        }),
                );
            }
        }
    }
    details
}

fn diff_block(
    cx: &Ctx,
    ix: usize,
    bix: usize,
    tc: &ToolCallEntry,
    patch: Option<&str>,
    changed_files: usize,
) -> El {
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
            .key(cx.target.key(&format!("tc-diff-none-{ix}-{bix}")))
            .child(text(diff_label).font(k.ty.small).color(k.c.text_muted));
    };
    let diff_h = diff_view_height(diff_state);
    let dk_get = diff_key.clone();
    let dk_mut = diff_key;
    let t_mode = cx.target.clone();
    let t_get = cx.target.clone();
    let t_mut = cx.target.clone();
    let split = session.diff_mode == DiffMode::Split;
    let mut header = row()
        .key(cx.target.key(&format!("diff-hdr-{ix}-{bix}")))
        .w_full()
        .center_y()
        .gap(6.0)
        .child(text(diff_label).font(k.ty.small).color(k.c.text_muted))
        .child(spacer());
    if let Some(raw_patch) = patch {
        let patch_owned = raw_patch.to_string();
        let tab_title = if diff_state.files().len() == 1 {
            format!("Diff · {}", diff_state.files()[0].path())
        } else {
            let trimmed = strip_backticks(tc.title.trim());
            if trimmed.is_empty() {
                "Diff".to_string()
            } else {
                format!("Diff · {trimmed}")
            }
        };
        header = header.child(
            Button::new("Open in split")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .icon(&icons::LAYOUT_RIGHT)
                .on_press(move |app: &mut AppState| {
                    app.open_diff_in_tab(tab_title.clone(), patch_owned.clone(), true);
                })
                .build(k)
                .key(cx.target.key(&format!("diff-open-tab-{ix}-{bix}"))),
        );
    }
    header = header.child(
        Button::new(if split { "Unified" } else { "Split" })
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Regular)
            .icon(if split {
                &icons::UNIFIED
            } else {
                &icons::SPLIT
            })
            .on_press(move |app: &mut AppState| {
                let sess = t_mode.session_mut(app);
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
            &t_get
                .session(app)
                .diff_states
                .get(&dk_get)
                .expect("diff state synced")
                .1
        },
        move |app: &mut AppState| {
            &mut t_mut
                .session_mut(app)
                .diff_states
                .get_mut(&dk_mut)
                .expect("diff state synced")
                .1
        },
    )
    .key(cx.target.key(&format!("diff-view-{ix}-{bix}")))
    .build(cx.s, k);
    col()
        .key(cx.target.key(&format!("tc-diff-wrap-{ix}-{bix}")))
        .w_full()
        .gap(4.0)
        .child(header)
        .child(
            el().key(cx.target.key(&format!("tc-diff-box-{ix}-{bix}")))
                .w_full()
                .h(diff_h)
                .radius(k.radius.md)
                .border(1.0, k.c.border_muted)
                .child(view),
        )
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
