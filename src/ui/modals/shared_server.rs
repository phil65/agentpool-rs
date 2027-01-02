//! The agents dialog's tab about the shared `agentpool-mcp serve`: what runs there, and for whom.

use std::cmp::Reverse;
use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use agentpool_core::shared_server::{Overview, RunningAgent, RunningPrompt, Script, ScriptState};
use chrono::{DateTime, Local};
use rune::{El, col, row, spacer, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit};

use super::{agent_name, ago, card, duration, note};
use crate::state::{AppState, SharedServerAction, SharedServerView};

/// Of the scripts that have ended. A server keeps 200.
const SHOWN_ENDED: usize = 20;

pub(super) fn render(s: &AppState, k: &Kit) -> El {
    let shared = &s.agents_modal.shared_server;
    let mut body = col().key("shared-server").w_full().gap(8.0);
    if let Some(error) = &shared.error {
        body = body.child(super::error(error, k));
    }
    let action = |label: &str, action: SharedServerAction| {
        Button::new(label)
            .control_size(ControlSize::Regular)
            .disabled(shared.busy)
            .on_press(move |app: &mut AppState| app.act_on_shared_server(action.clone()))
    };
    let stop = || {
        action("Stop server", SharedServerAction::Stop)
            .variant(ButtonVariant::GhostMuted)
            .help("End the server and its agents, for all clients")
            .build(k)
    };
    match &shared.view {
        SharedServerView::Loading => body.child(note("Looking for the shared server…", k)),
        SharedServerView::Failed(error) => body
            .child(head(&format!("The shared server does not answer: {error}"), k).child(stop())),
        SharedServerView::OtherVersion(version) => body
            .child(head(&format!("A shared server of version {version} runs."), k).child(stop()))
            .child(note(
                "Programs that use this version of agentpool-mcp work without it.",
                k,
            )),
        SharedServerView::None(program) => {
            let start = match program {
                Some(program) => action("Start", SharedServerAction::Start(program.clone()))
                    .variant(ButtonVariant::Contrast)
                    .help("It goes on when the app is closed")
                    .build(k),
                None => text("agentpool-mcp serve")
                    .font(k.ty.mono)
                    .color(k.c.text_base),
            };
            body.child(head("No shared server runs.", k).child(start))
                .child(note(
                    "With one, all programs that use agentpool-mcp share the same agent processes, \
                     and you see here what they do. Without it, each starts its own.",
                    k,
                ))
        }
        SharedServerView::Running(Overview {
            prompts,
            agents,
            scripts,
            queue_error,
        }) => {
            if let Some(error) = queue_error {
                body = body.child(super::error(error, k));
            }
            let is_running = |script: &&Script| script.state == ScriptState::Running;
            let (running, mut ended): (Vec<_>, Vec<_>) = scripts.iter().partition(is_running);
            ended.sort_by_key(|script| Reverse(script.ended));
            let count = |count: usize, what: &str| match count {
                0 => None,
                1 => Some(format!("1 running {what}")),
                many => Some(format!("{many} running {what}s")),
            };
            let counts = [
                count(prompts.len(), "prompt"),
                count(running.len(), "script"),
            ];
            let counts: Vec<_> = counts.into_iter().flatten().collect();
            let title = match counts.is_empty() {
                true => "Nothing runs right now.".to_owned(),
                false => counts.join(", "),
            };
            body = body.child(head(&title, k).child(stop()));
            for (ix, prompt) in prompts.iter().enumerate() {
                let mut card = card(k)
                    .key(format!("shared-prompt-{ix}"))
                    .child(about_prompt(s, prompt, k));
                let cancel = prompt.id.map(SharedServerAction::CancelPrompt).or_else(|| {
                    prompt
                        .session
                        .as_ref()
                        .map(|session| SharedServerAction::Cancel {
                            agent: prompt.agent.clone(),
                            session: session.clone(),
                        })
                });
                if let Some(cancel) = cancel {
                    let help = if prompt.queued {
                        "Cancel this queued prompt."
                    } else {
                        "Cancel this prompt. Its session stays."
                    };
                    card = card.child(
                        action("Cancel", cancel)
                            .variant(ButtonVariant::GhostMuted)
                            .help(help)
                            .build(k),
                    );
                }
                body = body.child(card);
            }
            if !scripts.is_empty() {
                body = body.child(label("Scripts", k));
            }
            for script in running {
                let cancel = SharedServerAction::CancelScript(script.id.clone());
                let cancel = action("Cancel", cancel)
                    .variant(ButtonVariant::GhostMuted)
                    .help("Cancel this script and its prompts");
                body = body.child(about_script(script, k).child(cancel.build(k)));
            }
            for script in ended.iter().take(SHOWN_ENDED) {
                body = body.child(about_script(script, k));
            }
            if ended.len() > SHOWN_ENDED {
                let more = ended.len() - SHOWN_ENDED;
                body = body.child(note(&format!("{more} more have ended before."), k));
            }
            if !agents.is_empty() {
                body = body.child(label("Agent processes", k));
            }
            for agent in agents {
                body = body.child(about_agent(s, agent, k));
            }
            body
        }
    }
}

/// The first line, with room for a button at its end.
fn head(title: &str, k: &Kit) -> El {
    row()
        .key("shared-server-head")
        .w_full()
        .px(8.0)
        .min_w(0.0)
        .center_y()
        .gap(8.0)
        .child(
            text(title.to_owned())
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(spacer())
}

fn label(label: &str, k: &Kit) -> El {
    text(label.to_owned())
        .key(format!("shared-label-{label}"))
        .font(k.ty.small_medium)
        .color(k.c.text_muted)
        .px(8.0)
        .pt(8.0)
}

fn small(content: String, k: &Kit) -> El {
    text(content)
        .font(k.ty.small)
        .color(k.c.text_muted)
        .min_w(0.0)
        .truncate()
}

fn waits_for_an_answer(k: &Kit) -> El {
    Badge::new("Waits for an answer")
        .variant(BadgeVariant::Warning)
        .build(k)
}

fn about_prompt(s: &AppState, prompt: &RunningPrompt, k: &Kit) -> El {
    let client = prompt.client.as_deref().unwrap_or("unknown client");
    let mut about = format!("for {client}, {}", duration(prompt.seconds));
    if let Some(script) = &prompt.script {
        about += &format!(", from {script}");
    }
    let mut title = row()
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(6.0)
        .child(name(s, &prompt.agent, k))
        .child(small(about, k).shrink());
    if prompt.waits_for_answer {
        title = title.child(waits_for_an_answer(k));
    }
    if prompt.queued {
        let label = match prompt.place {
            Some(place) => format!("Queued #{place}"),
            None => "Queued".to_owned(),
        };
        title = title.child(Badge::new(label).variant(BadgeVariant::Neutral).build(k));
    }
    let fallback = if prompt.queued {
        "queued…"
    } else {
        "starting…"
    };
    let session = prompt.session.as_deref().unwrap_or(fallback);
    col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(title)
        .child(small(prompt.prompt.clone(), k).w_full())
        .child(faint(format!("{} · {session}", folder(&prompt.cwd)), k))
}

fn faint(content: String, k: &Kit) -> El {
    text(content)
        .font(k.ty.mono)
        .color(k.c.text_faint)
        .w_full()
        .min_w(0.0)
        .truncate()
}

/// Without its button.
fn about_script(script: &Script, k: &Kit) -> El {
    let seconds = |from: DateTime<Local>, to: DateTime<Local>| {
        (to - from).num_seconds().max(0).unsigned_abs()
    };
    let now = Local::now();
    let how = match script.state {
        ScriptState::Running => None,
        ScriptState::Finished => Some("finished"),
        ScriptState::Failed => Some("failed"),
        ScriptState::Cancelled => Some("cancelled"),
    };
    let time = match (how, script.ended) {
        (Some(how), Some(ended)) => {
            let ran = duration(seconds(script.since, ended));
            format!("{how} {} after {ran}", ago(seconds(ended, now)))
        }
        _ => duration(seconds(script.since, now)),
    };
    let client = script.client.as_deref().unwrap_or("unknown client");
    let mut title = row().w_full().min_w(0.0).center_y().gap(6.0);
    title = title
        .child(
            text(script.id.clone())
                .font(k.ty.small_medium)
                .color(k.c.text_base),
        )
        .child(small(format!("for {client}, {time}"), k).shrink());
    if !script.open_questions.is_empty() {
        title = title.child(waits_for_an_answer(k));
    }
    let mut about = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(title)
        .child(faint(script.code.clone(), k).color(k.c.text_muted));
    for question in &script.open_questions {
        about = about.child(
            text(question.clone())
                .font(k.ty.small)
                .color(k.c.text_base)
                .w_full()
                .min_w(0.0)
                .max_lines(3),
        );
    }
    if !script.waits_for.is_empty() {
        let waits_for = format!("Waits for: {}", script.waits_for.join(", "));
        about = about.child(small(waits_for, k).w_full());
    }
    if let Some(line) = &script.last_log {
        about = about.child(small(format!("Log: {line}"), k).w_full());
    }
    if let Some(error) = &script.error {
        about = about.child(
            text(error.clone())
                .font(k.ty.small)
                .color(k.c.danger.fg)
                .w_full()
                .min_w(0.0)
                .max_lines(3),
        );
    }
    if let Some(cwd) = &script.cwd {
        about = about.child(faint(folder(cwd), k));
    }
    card(k).key(format!("shared-{}", script.id)).child(about)
}

fn about_agent(s: &AppState, agent: &RunningAgent, k: &Kit) -> El {
    let state = match agent.idle_seconds {
        Some(seconds) => format!("unused for {}", duration(seconds)),
        None => "working".to_owned(),
    };
    card(k)
        .key(format!("shared-agent-{}", agent.id))
        .child(name(s, &agent.id, k))
        .child(spacer())
        .child(text(state).font(k.ty.small).color(k.c.text_muted))
}

fn name(s: &AppState, id: &str, k: &Kit) -> El {
    text(agent_name(s, id))
        .font(k.ty.small_medium)
        .color(k.c.text_base)
        .shrink()
        .min_w(0.0)
        .truncate()
}

/// Its end says most, and there is little room.
fn folder(cwd: &Path) -> String {
    let parts: Vec<_> = cwd.iter().collect();
    if parts.len() <= 3 {
        return cwd.display().to_string();
    }
    let end: PathBuf = parts[parts.len() - 2..].iter().collect();
    format!("…{MAIN_SEPARATOR}{}", end.display())
}
