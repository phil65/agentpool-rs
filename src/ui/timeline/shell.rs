//! Shell command formatting and `shlens` hover-card explanations.

use agentpool_core::{
    services::agent::ToolCallBlock,
    shell,
    thread::{ThreadEntry, ToolCallEntry, entry_key},
};
use rune::{El, ScrollSpec, col, el, row, text};
use rune_kit::{HoverCard, Kit, Markdown, Placement};

use super::{Ctx, mono_small};
use crate::state::AppState;

/// The command of a shell tool call, with its shlens summary beside it and the parsed flow in
/// a hover card.
pub(super) fn shell_command(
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
pub(super) fn shell_command_of(cx: &Ctx, tc: &ToolCallEntry) -> Option<String> {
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
pub(super) fn shell_card(
    cx: &Ctx,
    key: &str,
    tc_id: &str,
    explanation: &shell::ShellExplanation,
    trigger: El,
    with_body: bool,
) -> HoverCard {
    let id_in = tc_id.to_string();
    let id_out = tc_id.to_string();
    let t_in = cx.target.clone();
    let t_out = cx.target.clone();
    let trigger = trigger.on_hover_change(move |app: &mut AppState, inside, _| {
        let session = t_in.session_mut(app);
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
            let session = t_out.session_mut(app);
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
pub(super) fn shell_hover_surface(cx: &Ctx, layer: &mut Vec<El>) {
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
    let key = cx.target.key(&entry_key(&cx.entries[ix], ix));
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
