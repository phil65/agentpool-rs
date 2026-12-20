//! Prompt composer: quiet prompt-suggestion chips, inline `/slash` & `@file` autocomplete,
//! attachments & skill chips, auto-growing `TextArea`, config option selectors,
//! context usage ring (`ProgressCircle`), and Send / Queue / Stop controls.

use agentpool_core::{
    services::agent::{
        ConfigCategoryUi, ConfigOptionKindUi, ConfigOptionUi, ConfigOptionValueUi,
        PromptSuggestionUi,
    },
    usage::UsageSnapshot,
};
use rune::{Cursor, El, FileDialogOptions, KeyEvent, Tx, col, el, icon, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit,
    ProgressCircle, Select, Switch, TextArea,
};
use rune_theme_opencode::icons;

use crate::state::{AppState, ConnectionState, OpenSessionState, PaneTarget};

fn agent_model_label_parts(
    conn: &ConnectionState,
    has_session: bool,
    session: &OpenSessionState,
) -> (String, String) {
    let options = if has_session {
        session.thread.config_options()
    } else {
        &conn.pre_session_options
    };
    let model = options.iter().find_map(|opt| {
        if opt.category != ConfigCategoryUi::Model {
            return None;
        }
        let ConfigOptionKindUi::Select {
            current_value,
            options,
        } = &opt.kind
        else {
            return None;
        };
        let selected = if !has_session {
            conn.model_defaults
                .get(&opt.id)
                .and_then(serde_json::Value::as_str)
                .unwrap_or(current_value)
        } else {
            current_value
        };
        options
            .iter()
            .find(|choice| choice.value == selected)
            .map(|choice| choice.name.as_str())
    });
    let full = match model {
        Some(model) => format!("{} · {model}", conn.display_name()),
        None => conn.display_name(),
    };
    let short = if full.chars().count() > 32 {
        format!("{}…", full.chars().take(31).collect::<String>())
    } else {
        full.clone()
    };
    (short, full)
}

#[cfg(test)]
fn agent_model_label(conn: &ConnectionState) -> (String, String) {
    agent_model_label_parts(
        conn,
        conn.active_session_id.is_some(),
        conn.active_session(),
    )
}

pub fn render_composer(s: &AppState, target: &PaneTarget, k: &Kit, layer: &mut Vec<El>) -> El {
    let conn = target.connection(s);
    let has_session = target.effective_session_id(s).is_some();
    let is_connected = target.is_connected(s);
    let session = target.session(s);
    let thread = &session.thread;
    let is_running = thread.is_running();

    let slash_matches = s.slash_matches_for(target);
    let at_matches = if slash_matches.is_empty() {
        s.at_file_matches_for(target)
    } else {
        None
    };

    let mut wrapper = col().key(target.key("composer-wrap")).w_full().gap(6.0);

    // Prompt suggestions as quiet text chips (when idle & no autocomplete open)
    let suggestions = thread.prompt_suggestions();
    if !suggestions.is_empty()
        && is_connected
        && !is_running
        && slash_matches.is_empty()
        && at_matches.is_none()
    {
        let mut chips = row()
            .key(target.key("prompt-suggestions"))
            .w_full()
            .gap(2.0)
            .flex_wrap()
            .child(
                el().h(24.0)
                    .center_y()
                    .pl(4.0)
                    .pr(2.0)
                    .child(icon(&icons::PROMPT, 12.0).color(k.c.icon_faint)),
            );
        for (ix, sug) in suggestions.iter().take(6).enumerate() {
            chips = chips.child(suggestion_chip(target, k, ix, sug));
        }
        wrapper = wrapper.child(chips);
    }

    // Inline `/slash` autocomplete popup
    if !slash_matches.is_empty() {
        let selected_ix = session.completion_index.min(slash_matches.len() - 1);
        let mut popup = col()
            .key(target.key("slash-popup"))
            .w_full()
            .padding(6.0)
            .gap(2.0)
            .radius(k.radius.md)
            .fill(k.c.layer_02)
            .border(1.0, k.c.border_base);

        for (ix, cmd) in slash_matches.iter().enumerate() {
            let cmd_clone = cmd.clone();
            let t_cmd = target.clone();
            let title = if cmd.is_skill {
                cmd.name.clone()
            } else {
                format!("/{}", cmd.name)
            };
            popup = popup.child(
                row()
                    .key(target.key(&format!("slash-item-{ix}")))
                    .w_full()
                    .center_y()
                    .gap(8.0)
                    .child(
                        Button::new(title)
                            .variant(if ix == selected_ix {
                                ButtonVariant::Neutral
                            } else {
                                ButtonVariant::Ghost
                            })
                            .control_size(ControlSize::Regular)
                            .on_press(move |app: &mut AppState| {
                                app.select_slash_command_for(&t_cmd, &cmd_clone);
                            })
                            .build(k),
                    )
                    .child(
                        text(cmd.description.clone())
                            .font(k.ty.small)
                            .color(k.c.text_muted),
                    ),
            );
        }
        wrapper = wrapper.child(popup);
    }

    // Inline `@file` autocomplete popup
    if let Some((at_pos, files)) = at_matches {
        let selected_ix = if files.is_empty() {
            0
        } else {
            session.completion_index.min(files.len() - 1)
        };
        let mut popup = col()
            .key(target.key("at-file-popup"))
            .w_full()
            .padding(6.0)
            .gap(2.0)
            .radius(k.radius.md)
            .fill(k.c.layer_02)
            .border(1.0, k.c.border_base);

        for (ix, rel) in files.into_iter().enumerate() {
            let rel_clone = rel.clone();
            let t_at = target.clone();
            popup = popup.child(
                el().key(target.key(&format!("at-item-{ix}"))).child(
                    Button::new(rel)
                        .variant(if ix == selected_ix {
                            ButtonVariant::Neutral
                        } else {
                            ButtonVariant::Ghost
                        })
                        .control_size(ControlSize::Regular)
                        .icon(&icons::FILE_DOCUMENT)
                        .on_press(move |app: &mut AppState| {
                            app.select_at_file_for(&t_at, at_pos, rel_clone.clone());
                        })
                        .build(k),
                ),
            );
        }
        wrapper = wrapper.child(popup);
    }

    // Attached files & selected skill chips
    if !session.attached_files.is_empty() || !session.selected_skills.is_empty() {
        let mut chips = row()
            .key(target.key("composer-chips"))
            .w_full()
            .gap(6.0)
            .flex_wrap();
        for (ix, path) in session.attached_files.iter().enumerate() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let p_remove = path.clone();
            let t_rm = target.clone();
            chips = chips.child(
                row()
                    .key(target.key(&format!("att-chip-{ix}")))
                    .center_y()
                    .gap(2.0)
                    .child(
                        Badge::new(name)
                            .variant(BadgeVariant::Subtle)
                            .icon(&icons::FILE_DOCUMENT)
                            .build(k),
                    )
                    .child(
                        IconButton::new(&icons::CLOSE_SMALL)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Remove attachment")
                            .on_press(move |app: &mut AppState| {
                                t_rm.session_mut(app)
                                    .attached_files
                                    .retain(|p| p != &p_remove);
                            })
                            .build(k),
                    ),
            );
        }
        for (ix, skill) in session.selected_skills.iter().enumerate() {
            let sk = skill.clone();
            let t_sk = target.clone();
            chips = chips.child(
                row()
                    .key(target.key(&format!("skill-chip-{ix}")))
                    .center_y()
                    .gap(2.0)
                    .child(
                        Badge::new(skill.clone())
                            .variant(BadgeVariant::Accent)
                            .icon(&icons::POST_SKILL)
                            .build(k),
                    )
                    .child(
                        IconButton::new(&icons::CLOSE_SMALL)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Remove skill")
                            .on_press(move |app: &mut AppState| {
                                t_sk.session_mut(app).selected_skills.retain(|s| s != &sk);
                            })
                            .build(k),
                    ),
            );
        }
        wrapper = wrapper.child(chips);
    }

    // Main bordered composer box
    let t_edit = target.clone();
    let t_key = target.clone();
    let t_submit = target.clone();
    let textarea = TextArea::new(&session.composer)
        .plain()
        .width(None)
        .placeholder(if is_connected {
            "Ask the ACP agent anything… (/ for commands, @ for files)"
        } else {
            "Connect an ACP agent above to start chatting…"
        })
        .auto_grow(2, 6)
        .on_edit(move |app: &mut AppState| {
            let sess = t_edit.session_mut(app);
            sess.slash_dismissed = false;
            sess.at_dismissed = false;
            sess.completion_index = 0;
            sess.prompt_history.reset_cursor();
            &mut sess.composer
        })
        .on_key(move |app: &mut AppState, ev: &KeyEvent, _| app.handle_composer_key_for(&t_key, ev))
        .on_submit(move |app: &mut AppState, tx: &mut Tx| submit_and_follow_for(app, &t_submit, tx))
        .build(k)
        .key(target.key("composer-textarea"));

    // Composer controls: agent/model picker, other session options, usage, and send actions.
    let attach_cwd = target.cwd(s);
    let t_attach = target.clone();
    let mut controls = row()
        .key(target.key("composer-controls"))
        .w_full()
        .center_y()
        .gap(8.0)
        .flex_wrap()
        .child(
            IconButton::new(&icons::FILE_DOCUMENT)
                .variant(IconButtonVariant::GhostMuted)
                .help("Attach files")
                .on_press(move |_: &mut AppState, tx: &mut Tx| {
                    let t_cb = t_attach.clone();
                    let opts = FileDialogOptions {
                        title: "Attach files to prompt".into(),
                        directory: Some(attach_cwd.clone()),
                        ..Default::default()
                    };
                    tx.open_files(opts, move |app: &mut AppState, res, _| {
                        if let Ok(Some(paths)) = res {
                            app.attach_files_for(&t_cb, paths);
                        }
                    });
                })
                .build(k)
                .key(target.key("composer-attach")),
        );

    let (picker_label, picker_label_full) = agent_model_label_parts(conn, has_session, session);
    let pane_id_picker = target.pane_id;
    controls = controls.child(
        Button::new(picker_label)
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Regular)
            .icon(&icons::MODELS)
            .help(format!("Choose agent and model · {picker_label_full}"))
            .on_press(move |app: &mut AppState| {
                app.focus_pane(pane_id_picker);
                app.open_agent_picker();
            })
            .build(k)
            .key(target.key("composer-agent-model")),
    );

    for (ix, opt) in thread.config_options().iter().enumerate() {
        if opt.category == ConfigCategoryUi::Model {
            continue;
        }
        let opt_id = opt.id.clone();
        match &opt.kind {
            ConfigOptionKindUi::Select {
                current_value,
                options,
            } => {
                let select_key = target.key(&format!("cfg-select-{opt_id}"));
                let is_open = s.open_select.as_deref() == Some(select_key.as_str());
                let labels: Vec<String> = options.iter().map(|o| o.name.clone()).collect();
                let current_name = options
                    .iter()
                    .find(|o| &o.value == current_value)
                    .map(|o| o.name.as_str());
                let sk_toggle = select_key.clone();
                let sk_close = select_key.clone();
                let value_map: Vec<(String, String)> = options
                    .iter()
                    .map(|o| (o.name.clone(), o.value.clone()))
                    .collect();
                let cid = opt_id.clone();
                let t_cfg = target.clone();

                let sel = Select::new(select_key.clone(), &labels)
                    .current(current_name)
                    .placeholder(opt.name.clone())
                    .label(opt.name.clone())
                    .icon(config_option_icon(opt.category))
                    .help(config_option_help(opt))
                    .open(is_open)
                    .on_toggle(move |app: &mut AppState| {
                        if app.open_select.as_deref() == Some(sk_toggle.as_str()) {
                            app.open_select = None;
                        } else {
                            app.open_select = Some(sk_toggle.clone());
                        }
                    })
                    .on_close(move |app: &mut AppState| {
                        if app.open_select.as_deref() == Some(sk_close.as_str()) {
                            app.open_select = None;
                        }
                    })
                    .on_choose(move |app: &mut AppState, chosen_label, _| {
                        app.open_select = None;
                        if let Some((_, val)) =
                            value_map.iter().find(|(name, _)| name == chosen_label)
                        {
                            app.set_config_option_for(
                                &t_cfg,
                                cid.clone(),
                                ConfigOptionValueUi::Id(val.clone()),
                            );
                        }
                    })
                    .build(k, layer);
                controls =
                    controls.child(el().key(target.key(&format!("cfg-wrap-{ix}"))).child(sel));
            }
            ConfigOptionKindUi::Boolean { current_value } => {
                let cid = opt_id.clone();
                let next_val = !*current_value;
                let t_bool = target.clone();
                controls = controls.child(
                    el().key(target.key(&format!("cfg-bool-{ix}"))).child(
                        Switch::new(*current_value)
                            .label(opt.name.clone())
                            .on_toggle(move |app: &mut AppState| {
                                app.set_config_option_for(
                                    &t_bool,
                                    cid.clone(),
                                    ConfigOptionValueUi::Boolean(next_val),
                                );
                            })
                            .build(k)
                            .help(config_option_help(opt)),
                    ),
                );
            }
        }
    }

    controls = controls.child(spacer().key(target.key("composer-spacer")));

    // Context window fill ring
    if let Some(snap) = UsageSnapshot::from_thread(thread, is_connected) {
        let pct = snap.percent_f32().unwrap_or(0.0) / 100.0;
        let ring = row()
            .key(target.key("composer-usage-ring"))
            .center_y()
            .gap(4.0)
            .child(ProgressCircle::new(pct).size(16.0).build(k))
            .child(
                text(snap.compact_ring_label())
                    .font(k.ty.small)
                    .color(k.c.text_muted),
            );
        controls = controls.child(ring);
    }

    if is_running {
        let t_stop = target.clone();
        controls = controls.child(
            Button::new("Stop")
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Regular)
                .icon(&icons::STOP)
                .on_press(move |app: &mut AppState| app.cancel_turn_for(&t_stop))
                .build(k)
                .key(target.key("composer-stop")),
        );
    }

    // Voice dictation button (cpal -> agentpool-core::speech)
    let pane_id_voice = target.pane_id;
    let voice_btn = if s.voice_state.is_recording() {
        Button::new("Stop mic")
            .variant(ButtonVariant::Danger)
            .control_size(ControlSize::Regular)
            .icon(&icons::STOP)
            .on_press(move |app: &mut AppState| {
                app.focus_pane(pane_id_voice);
                app.toggle_voice_recording();
            })
            .build(k)
    } else if s.voice_state.is_transcribing() {
        Button::new("Transcribing…")
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Regular)
            .icon(&icons::WAVEFORM)
            .disabled(true)
            .build(k)
    } else {
        IconButton::new(&icons::WAVEFORM)
            .variant(IconButtonVariant::GhostMuted)
            .help("Voice dictation")
            .on_press(move |app: &mut AppState| {
                app.focus_pane(pane_id_voice);
                app.toggle_voice_recording();
            })
            .build(k)
    };
    controls = controls.child(voice_btn.key(target.key("composer-voice")));

    let t_send = target.clone();
    controls = controls.child(
        Button::new(if is_running { "Queue" } else { "Send" })
            .variant(ButtonVariant::Submit)
            .control_size(ControlSize::Regular)
            .icon(&icons::ARROW_UP)
            .disabled(!is_connected)
            .on_press(move |app: &mut AppState, tx: &mut Tx| {
                submit_and_follow_for(app, &t_send, tx)
            })
            .build(k)
            .key(target.key("composer-submit")),
    );

    let box_el = col()
        .key(target.key("composer-box"))
        .w_full()
        .padding(10.0)
        .gap(8.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(textarea)
        .child(controls);

    wrapper.child(box_el)
}

/// One prompt suggestion: muted text on a soft fill only while hovered; pressing it sends the
/// suggestion (preserving its raw ACP `ContentBlock`s) and re-attaches the transcript to its bottom.
fn suggestion_chip(target: &PaneTarget, k: &Kit, ix: usize, suggestion: &PromptSuggestionUi) -> El {
    let full_label = suggestion.display_summary();
    let suggestion_owned = suggestion.clone();
    let t_sug = target.clone();
    let mut chip = row()
        .key(target.key(&format!("sug-{ix}")))
        .role("button")
        .label(full_label)
        .h(24.0)
        .px(8.0)
        .gap(5.0)
        .center_y()
        .radius(k.radius.sm)
        .hover_fill(k.c.hover)
        .press(k.c.pressed)
        .cursor(Cursor::Pointer);

    if !suggestion.label.is_empty() {
        let label = if suggestion.label.chars().count() > 56 {
            format!("{}…", suggestion.label.chars().take(55).collect::<String>())
        } else {
            suggestion.label.clone()
        };
        chip = chip.child(
            text(label)
                .key(target.key(&format!("sug-{ix}-text")))
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }

    if let Some(first_res) = suggestion.resource_labels.first() {
        let truncated = if first_res.chars().count() > 24 {
            format!("{}…", first_res.chars().take(23).collect::<String>())
        } else {
            first_res.clone()
        };
        let extra = suggestion.resource_labels.len().saturating_sub(1);
        let res_text = if extra > 0 {
            format!("{truncated} +{extra}")
        } else {
            truncated
        };
        let res_color = if suggestion.label.is_empty() {
            k.c.text_muted
        } else {
            k.c.text_faint
        };
        chip = chip
            .child(
                icon(&icons::FILE_DOCUMENT, 11.0)
                    .key(target.key(&format!("sug-{ix}-res-icon")))
                    .color(k.c.icon_faint),
            )
            .child(
                text(res_text)
                    .key(target.key(&format!("sug-{ix}-res-label")))
                    .font(k.ty.small)
                    .color(res_color),
            );
    }

    chip.on_press(move |app: &mut AppState, tx: &mut Tx| {
        app.submit_prompt_suggestion_for(&t_sug, suggestion_owned.clone());
        follow_transcript_for(app, &t_sug, tx);
    })
}

/// Submit the composer and, when that sent (or queued) a prompt, re-attach the transcript to
/// its bottom: a send while scrolled up should show the new turn, not stay detached.
fn submit_and_follow_for(app: &mut AppState, target: &PaneTarget, tx: &mut Tx) {
    let before = {
        let session = target.session(app);
        (session.thread.entries().len(), session.message_queue.len())
    };
    app.submit_prompt_for(target);
    let session = target.session(app);
    if (session.thread.entries().len(), session.message_queue.len()) != before {
        follow_transcript_for(app, target, tx);
    }
}

fn follow_transcript_for(app: &mut AppState, target: &PaneTarget, tx: &mut Tx) {
    let scroll_key = target.scroll_key(app);
    target.session_mut(app).transcript_far_from_bottom = false;
    tx.scroll_to_bottom(scroll_key);
}

/// The icon before a config option's current value, so a bare "On" says what it is about.
fn config_option_icon(category: ConfigCategoryUi) -> &'static rune::Icon {
    match category {
        ConfigCategoryUi::Model => &icons::MODELS,
        ConfigCategoryUi::Mode => &icons::SHIELD,
        ConfigCategoryUi::ThoughtLevel => &icons::OUTLINE_BRAIN,
        ConfigCategoryUi::ModelConfig | ConfigCategoryUi::Speed | ConfigCategoryUi::Other => {
            &icons::OUTLINE_SLIDERS
        }
    }
}

/// Hover text of a config option: its name, then the agent's description of it.
fn config_option_help(opt: &ConfigOptionUi) -> String {
    match opt.description.as_deref().map(str::trim) {
        Some(desc) if !desc.is_empty() => format!("{}: {desc}", opt.name),
        _ => opt.name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::AgentEvent;
    use agentpool_core::thread::ThreadEntry;
    use rune::{Env, Runtime};

    use crate::{demo, state::AppState, ui};

    fn settle(rt: &mut Runtime<AppState>) {
        for _ in 0..40 {
            rt.frame(1.0 / 30.0);
        }
    }

    #[test]
    fn config_options_say_what_they_are_on_hover() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
        settle(&mut rt);
        let helps: Vec<String> = rt.elements().into_iter().filter_map(|e| e.help).collect();
        // A bare "Off" names its option and the agent's description of it.
        for expected in [
            "Mode: How the agent asks before editing files",
            "Scripts: Let the agent run TypeScript that calls its tools",
        ] {
            assert!(
                helps.iter().any(|h| h == expected),
                "no tooltip {expected:?} in {helps:?}"
            );
        }
    }

    #[test]
    fn composer_picker_replaces_toolbar_and_model_select() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
        settle(&mut rt);
        assert!(rt.presented("composer-agent-model").is_some());
        assert!(rt.presented("tb-agents").is_none());
        assert!(rt.presented("cfg-select-model").is_none());

        let ([x, y, w, h], _) = rt.presented("composer-agent-model").expect("picker drawn");
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        settle(&mut rt);
        assert_eq!(
            rt.state.active_modal,
            Some(crate::state::ActiveModal::AgentPicker)
        );
    }

    #[test]
    fn composer_picker_shows_selected_model_before_session_starts() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let options = s.active_session().thread.config_options().to_vec();
        let conn = s.active_connection_mut();
        conn.active_session_id = None;
        conn.pre_session_options = options;
        conn.model_defaults.insert(
            "model".into(),
            serde_json::Value::String("claude-opus-4-6".into()),
        );
        let (label, full) = super::agent_model_label(conn);
        assert!(label.starts_with("Claude Code"));
        assert!(full.contains("Opus"), "{full}");
    }

    #[test]
    fn pressing_a_suggestion_sends_it_and_follows_the_transcript() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
        rt.frame(0.0);
        // A transcript taller than its viewport, scrolled to the top.
        let sid = rt
            .state
            .active_session()
            .thread
            .session_id()
            .unwrap()
            .to_string();
        let filler: Vec<AgentEvent> = (0..30)
            .map(|i| AgentEvent::SessionEvent {
                session_id: sid.clone(),
                event: Box::new(AgentEvent::AgentMessageChunk {
                    message_id: "msg-filler".into(),
                    text: format!("Filler paragraph {i}.\n\n"),
                }),
            })
            .collect();
        rt.update(|s, _| s.handle_agent_events_for(1, filler));
        settle(&mut rt);
        let key = rt.state.active_session().transcript_scroll_key();
        rt.update(move |_, tx| tx.scroll_to_y(key, 0.0));
        settle(&mut rt);
        assert!(rt.state.active_session().transcript_far_from_bottom);

        for ix in 0..3 {
            assert!(
                rt.presented(&format!("sug-{ix}")).is_some(),
                "chip {ix} drawn"
            );
        }
        let ([x, y, w, h], _) = rt.presented("sug-1").expect("chip drawn");
        let (px, py) = (x + w / 2.0, y + h / 2.0);
        rt.pointer_move(px, py);
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        settle(&mut rt);

        let session = rt.state.active_session();
        match session.thread.entries().last() {
            Some(ThreadEntry::User(m)) => {
                assert_eq!(m.content, "Wire voice input via cpal");
            }
            other => panic!("expected the suggestion as a user message, got {other:?}"),
        }
        assert!(
            !session.transcript_far_from_bottom,
            "re-attached to the bottom"
        );
    }

    #[test]
    fn suggestion_chips_wrap_inside_the_composer_column() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        // Narrow enough that the three suggestions cannot share one line.
        let mut rt = Runtime::new(s, ui::view, (760.0, 860.0), env);
        rt.frame(0.0);
        settle(&mut rt);
        let ([cx, _, cw, _], _) = rt.presented("prompt-suggestions").expect("chips drawn");
        let ([picker_x, _, picker_w, _], _) = rt
            .presented("composer-agent-model")
            .expect("agent/model picker drawn");
        assert!(
            picker_x + picker_w <= cx + cw + 0.5,
            "agent/model picker overflows composer"
        );
        let mut rows = Vec::new();
        for ix in 0..3 {
            let ([x, y, w, _], _) = rt.presented(&format!("sug-{ix}")).expect("chip drawn");
            assert!(
                x + w <= cx + cw + 0.5,
                "chip {ix} [{x}, {w}] overflows [{cx}, {cw}]"
            );
            rows.push(y);
        }
        assert!(
            rows.iter().any(|y| (y - rows[0]).abs() > 1.0),
            "chips wrap: {rows:?}"
        );
    }

    #[test]
    fn pressing_resource_linked_suggestion_forwards_raw_blocks_and_attachment() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let (req_tx, req_rx) = async_channel::unbounded();
        s.connection_mut(1).unwrap().request_tx = req_tx;
        let sid = s.active_session().thread.session_id().unwrap().to_string();
        let raw_blocks = vec![
            serde_json::json!({ "type": "text", "text": "Inspect " }),
            serde_json::json!({
                "type": "resource_link",
                "name": "composer.rs",
                "uri": "file:///repo/src/ui/composer.rs",
                "title": "src/ui/composer.rs",
                "mimeType": "text/x-rust"
            }),
        ];
        s.handle_agent_events_for(
            1,
            vec![AgentEvent::SessionEvent {
                session_id: sid,
                event: Box::new(AgentEvent::PromptSuggestionsUpdated(vec![
                    super::PromptSuggestionUi {
                        label: "Inspect".into(),
                        resource_labels: vec!["src/ui/composer.rs".into()],
                        resource_files: vec![std::path::PathBuf::from("/repo/src/ui/composer.rs")],
                        raw_blocks: raw_blocks.clone(),
                    },
                ])),
            }],
        );

        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
        rt.frame(0.0);
        settle(&mut rt);

        assert!(
            rt.presented("sug-0-res-label").is_some(),
            "resource badge rendered on suggestion chip"
        );
        let ([x, y, w, h], _) = rt.presented("sug-0").expect("chip drawn");
        let (px, py) = (x + w / 2.0, y + h / 2.0);
        rt.pointer_move(px, py);
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        settle(&mut rt);

        match rt.state.active_session().thread.entries().last() {
            Some(ThreadEntry::User(m)) => {
                assert_eq!(m.content, "Inspect");
                assert_eq!(
                    m.attachments,
                    vec![std::path::PathBuf::from("/repo/src/ui/composer.rs")]
                );
            }
            other => panic!("expected optimistic user message, got {other:?}"),
        }

        let req = req_rx
            .try_recv()
            .expect("expected PromptBlocks request to be sent");
        match req {
            agentpool_core::services::agent::AgentRequest::PromptBlocks {
                fallback_content,
                raw_blocks: sent_blocks,
                ..
            } => {
                assert_eq!(fallback_content, "Inspect (src/ui/composer.rs)");
                assert_eq!(sent_blocks, raw_blocks);
            }
            other => panic!("expected AgentRequest::PromptBlocks, got {other:?}"),
        }
    }
}
