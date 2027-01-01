//! The agents dialog's tab about the user's hooks: what is in `hooks.json`, and what came of it.

use std::time::SystemTime;

use agentpool_core::hooks::Run;
use rune::{El, Tx, col, row, spacer, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit, Link, Switch};
use serde_json::Value;

use super::{agent_name, ago, card, error, note};
use crate::state::{AppState, HookAction, HookView, HooksView};

const DOCS: &str = "https://phil65.github.io/agentpool-rs/hooks/";

pub(super) fn render(s: &AppState, k: &Kit) -> El {
    let state = &s.agents_modal.hooks;
    let mut body = col().key("hooks").w_full().gap(8.0);
    if let Some(problem) = &state.error {
        body = body.child(error(problem, k));
    }
    match &state.view {
        HooksView::Loading => body.child(note("Reading the hooks…", k)),
        HooksView::Failed(problem) => body
            .child(file(s, k))
            .child(
                text(problem.clone())
                    .key("hooks-problem")
                    .font(k.ty.small)
                    .color(k.c.danger.fg)
                    .w_full()
                    .px(8.0)
                    .wrap(),
            )
            .child(note(
                "Until this is put right, agents go on with the hooks they had.",
                k,
            )),
        HooksView::Hooks(hooks) if hooks.is_empty() => {
            let path = s.hooks_file();
            body.child(note(
                "A hook looks at each message between the app and its agents with a jq filter. If it \
                 fits, a command runs, or the message is changed, answered or refused.",
                k,
            ))
            .child(
                text(format!(
                    "There are none yet. They are kept in {}: write them there, or have an agent do \
                     it with the tool set_hook of agentpool-mcp.",
                    path.display()
                ))
                .key("hooks-where")
                .font(k.ty.small)
                .color(k.c.text_muted)
                .w_full()
                .px(8.0)
                .wrap(),
            )
            .child(row().px(8.0).child(docs("How to write one", k)))
        }
        HooksView::Hooks(hooks) => {
            let cards = hooks.iter().map(|hook| about(s, hook, k));
            body.child(file(s, k)).children(cards)
        }
    }
}

fn docs(label: &str, k: &Kit) -> El {
    Link::new(label).font(k.ty.small).href(DOCS).build(k)
}

/// Where the file is, and ways to get there.
fn file(s: &AppState, k: &Kit) -> El {
    let path = s.hooks_file();
    let button = |label: &str| {
        Button::new(label)
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Regular)
    };
    let (open, show) = (path.clone(), path.clone());
    row()
        .key("hooks-file")
        .w_full()
        .min_w(0.0)
        .px(8.0)
        .center_y()
        .gap(8.0)
        .child(
            text(path.display().to_string())
                .font(k.ty.mono)
                .color(k.c.text_muted)
                .shrink()
                .min_w(0.0)
                .truncate()
                .elide_head()
                .help(path.display().to_string()),
        )
        .child(spacer())
        .child(docs("Docs", k))
        .child(
            button("Open")
                .help("Open the file in the program for it")
                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                    if let Err(error) = tx.open_path(&open) {
                        app.toast = Some(error.to_string());
                    }
                })
                .build(k),
        )
        .child(
            button("Show in folder")
                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                    if let Err(error) = tx.reveal_path(&show) {
                        app.toast = Some(error.to_string());
                    }
                })
                .build(k),
        )
}

fn about(s: &AppState, hook: &HookView, k: &Kit) -> El {
    let HookView {
        place,
        written,
        problem,
        runs,
    } = hook;
    let key = format!("hook-{}-{}", place.id, place.nth);
    let is_off = written["disabled"] == true;
    let title = match place.id.as_str() {
        "" => "without an id",
        id => id,
    };
    let mut head = row().w_full().min_w(0.0).center_y().gap(6.0).child(
        text(title.to_owned())
            .font(k.ty.small_medium)
            .color(if is_off {
                k.c.text_muted
            } else {
                k.c.text_base
            })
            .shrink()
            .min_w(0.0)
            .truncate(),
    );
    if let Some(waits) = how_long(written) {
        let badge = Badge::new(waits).variant(BadgeVariant::Subtle).build(k);
        head = head.child(badge);
    }
    if problem.is_some() {
        head = head.child(
            Badge::new("Not used")
                .variant(BadgeVariant::Danger)
                .build(k),
        );
    }
    let mut about = col().grow(1.0).min_w(0.0).gap(2.0).child(head);
    if let Some(problem) = problem {
        about = about.child(
            text(problem.clone())
                .key(format!("{key}-problem"))
                .font(k.ty.small)
                .color(k.c.danger.fg)
                .w_full()
                .min_w(0.0)
                .max_lines(4),
        );
    }
    for field in ["when", "set", "run", "program"] {
        if let Some(value) = written.get(field) {
            about = about.child(code(field, value, k));
        }
    }
    if runs.is_empty() && !is_off && problem.is_none() {
        about = about.child(
            text("Has not fired since the app was started")
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    }
    for run in runs {
        about = about.child(about_run(s, run, k));
    }
    let (toggle, delete) = (place.clone(), place.clone());
    let mut card = card(k).key(key.clone());
    // Something else than an object can't be turned off.
    if written.is_object() {
        card = card.child(
            Switch::new(!is_off)
                .key(format!("{key}-switch"))
                .label(format!("Use {title}"))
                .hide_label()
                .on_toggle(move |app: &mut AppState| {
                    let place = toggle.clone();
                    app.act_on_hook(match is_off {
                        true => HookAction::TurnOn(place),
                        false => HookAction::TurnOff(place),
                    });
                })
                .build(k)
                .help(if is_off {
                    "Turn this hook on"
                } else {
                    "Turn this hook off, here and in agentpool-mcp"
                }),
        );
    }
    card.child(about).child(
        Button::new("Delete")
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Regular)
            .help("Take it out of the file")
            .on_press(move |app: &mut AppState| app.act_on_hook(HookAction::Delete(delete.clone())))
            .build(k)
            .key(format!("{key}-delete")),
    )
}

/// What `wait` and `timeout` say.
fn how_long(written: &Value) -> Option<String> {
    let limit = written["timeout"].as_f64();
    match (written["wait"] == true, limit) {
        (true, None) => Some("Message waits".into()),
        (true, Some(limit)) => Some(format!("Message waits up to {limit} s")),
        (false, Some(limit)) => Some(format!("Up to {limit} s")),
        (false, None) => None,
    }
}

fn code(field: &str, value: &Value, k: &Kit) -> El {
    let value = value.as_str().map_or_else(|| value.to_string(), Into::into);
    // Without the line breaks and indents of a longer one.
    let words: Vec<&str> = value.split_whitespace().collect();
    row()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .child(
            text(field.to_owned())
                .font(k.ty.mono)
                .color(k.c.text_faint)
                .w(32.0),
        )
        .child(
            text(words.join(" "))
                .font(k.ty.mono)
                .color(k.c.text_muted)
                .grow(1.0)
                .min_w(0.0)
                .max_lines(2),
        )
}

fn about_run(s: &AppState, run: &Run, k: &Kit) -> El {
    let since = SystemTime::now().duration_since(run.at).unwrap_or_default();
    let agent = run.agent.as_deref().map_or_else(String::new, |agent| {
        format!(" with {}", agent_name(s, agent))
    });
    let ago = ago(since.as_secs());
    text(format!("{ago}{agent}: {}", run.outcome))
        .font(k.ty.small)
        .color(if run.went_wrong {
            k.c.danger.fg
        } else {
            k.c.text_muted
        })
        .w_full()
        .min_w(0.0)
        .truncate()
}
