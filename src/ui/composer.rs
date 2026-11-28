//! Prompt composer widget (attachments, inline `/slash` autocomplete, textarea, multi-config bar, send/cancel).

use gpui_kit::{
    Context, Div, ExternalPaths, InteractiveElement as _, KeyDownEvent, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
        attachment::{Attachment, AttachmentContent, AttachmentTitle},
        button::*,
        h_flex,
        input::Textarea,
        label::Label,
        select::Select,
        separator::Separator,
        speech::{SpeechButton, SpeechStatus, SpeechWaveform},
        switch::Switch,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    services::agent::{ConfigOptionKindUi, SlashCommandUi},
    settings::SpeechBackend,
    thread::{
        extract_at_file_query, match_workspace_files, merge_skills_for_inspector,
        resolve_skill_path,
    },
};

/// Return `(at_byte_pos, matching_rel_paths)` when the composer ends with an active `@file` query.
pub(crate) fn active_at_file_matches(
    chat: &ChatAI,
    cx: &Context<ChatAI>,
) -> Option<(usize, Vec<String>)> {
    let conn = chat.active_connection();
    let session = conn.active_session();
    if session.at_autocomplete_dismissed || !conn.is_connected() {
        return None;
    }
    let text = session.text_input.read(cx).text().to_string();
    let (at_pos, query) = extract_at_file_query(&text)?;
    let matches: Vec<String> = match_workspace_files(&conn.workspace_files, query, 8)
        .into_iter()
        .map(str::to_string)
        .collect();
    if matches.is_empty() {
        return None;
    }
    Some((at_pos, matches))
}

/// Return matching slash commands if the composer input is an active `/prefix` query
/// (starts with `/`, contains no whitespace, and autocomplete was not dismissed).
pub(crate) fn active_slash_matches(chat: &ChatAI, cx: &Context<ChatAI>) -> Vec<SlashCommandUi> {
    let session = chat.active_session();
    if session.slash_autocomplete_dismissed || !chat.active_connection().is_connected() {
        return Vec::new();
    }
    let text = session.text_input.read(cx).text().to_string();
    let Some(rest) = text.strip_prefix('/') else {
        return Vec::new();
    };
    if rest.chars().any(char::is_whitespace) {
        return Vec::new();
    }
    let needle = rest.to_ascii_lowercase();
    session
        .thread
        .read(cx)
        .available_commands()
        .iter()
        .filter(|cmd| {
            needle.is_empty()
                || cmd.name.to_ascii_lowercase().starts_with(&needle)
                || cmd.name.to_ascii_lowercase().contains(&needle)
        })
        .take(8)
        .cloned()
        .collect()
}

pub(crate) fn render_composer(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Div {
    let session = chat.active_session();
    let is_connected = chat.active_connection().is_connected();
    let is_running = session.thread.read(cx).is_running();
    let commands = session.thread.read(cx).available_commands().to_vec();
    let config_options = session.thread.read(cx).config_options().to_vec();
    let prompt_suggestions = session.thread.read(cx).prompt_suggestions().to_vec();
    let slash_matches = active_slash_matches(chat, cx);
    let at_file_matches = if slash_matches.is_empty() {
        active_at_file_matches(chat, cx)
    } else {
        None
    };

    let suggestions_bar = (!prompt_suggestions.is_empty()
        && is_connected
        && !is_running
        && slash_matches.is_empty()
        && at_file_matches.is_none())
    .then(|| {
                let mut row = h_flex().mb_1p5().gap_1p5().flex_wrap().items_center();
                for (ix, suggestion) in prompt_suggestions.into_iter().take(6).enumerate() {
                    let prompt_text = suggestion.clone();
                    let label = if suggestion.len() > 64 {
                        format!("{}...", suggestion.chars().take(61).collect::<String>())
                    } else {
                        suggestion
                    };
                    row = row.child(
                        Button::new(SharedString::from(format!("prompt-suggestion-{ix}")))
                            .xsmall()
                            .outline()
                            .cursor_pointer()
                            .label(label)
                            .tooltip(prompt_text.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.submit_prompt_suggestion(prompt_text.clone(), cx);
                            })),
                    );
                }
                row
            });

    let slash_popup = (!slash_matches.is_empty()).then(|| {
        let mut popup = div()
            .mb_1p5()
            .p_1p5()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .shadow_md()
            .flex()
            .flex_col()
            .gap_0p5();

        for (ix, cmd) in slash_matches.into_iter().enumerate() {
            let cmd_for_click = cmd.clone();
            let title = if cmd.is_skill {
                cmd.name.clone()
            } else {
                match &cmd.input_hint {
                    Some(hint) => format!("/{} {}", cmd.name, hint),
                    None => format!("/{}", cmd.name),
                }
            };
            let title_row = h_flex()
                .items_center()
                .gap_1p5()
                .when(cmd.is_skill, |d| {
                    d.child(Icon::new(IconName::BookOpen).xsmall())
                })
                .child(Label::new(title).id(("slash-ac-name", ix)).text_xs())
                .when(cmd.is_skill, |d| {
                    d.child(Tag::info().outline().xsmall().child("Skill"))
                });
            popup = popup.child(
                div()
                    .id(("slash-ac-row", ix))
                    .test_support()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if ix == 0 {
                        cx.theme().list_active
                    } else {
                        cx.theme().transparent
                    })
                    .hover(|s| s.bg(cx.theme().list_hover))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_available_command(&cmd_for_click, window, cx);
                    }))
                    .child(title_row)
                    .child(
                        Label::new(cmd.description)
                            .id(("slash-ac-desc", ix))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    ),
            );
        }
        popup
    });

    let at_file_popup = at_file_matches.map(|(at_pos, files)| {
        let mut popup = div()
            .id("at-file-ac-popup")
            .test_support()
            .mb_1p5()
            .p_1p5()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .shadow_md()
            .flex()
            .flex_col()
            .gap_0p5();

        for (ix, rel_path) in files.into_iter().enumerate() {
            let rel_for_click = rel_path.clone();
            popup = popup.child(
                div()
                    .id(("at-file-ac-row", ix))
                    .test_support()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .bg(if ix == 0 {
                        cx.theme().list_active
                    } else {
                        cx.theme().transparent
                    })
                    .hover(|s| s.bg(cx.theme().list_hover))
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_at_file_mention(at_pos, rel_for_click.clone(), window, cx);
                    }))
                    .child(
                        Icon::new(IconName::FileText)
                            .xsmall()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(Label::new(rel_path).id(("at-file-ac-name", ix)).text_xs()),
            );
        }
        popup
    });

    let local_skills = &chat.active_connection().local_skills;
    let total_inspectable_skills = merge_skills_for_inspector(&commands, local_skills).len();

    let mut skills_btn = Button::new("open-skills-inspector")
        .icon(Icon::new(IconName::BookOpen))
        .ghost()
        .cursor_pointer()
        .mr_1()
        .tooltip("Inspect agent & local skills (SKILL.md)")
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_skills_inspector_sheet(window, cx);
        }));
    if total_inspectable_skills > 0 {
        skills_btn = skills_btn.label(format!("{total_inspectable_skills}"));
    }

    let mut form_header = div()
        .flex()
        .flex_wrap()
        .gap_1()
        .p_2()
        .justify_start()
        .items_center()
        .child(
            Button::new("add-file")
                .icon(Icon::empty().path("icons/paperclip.svg"))
                .ghost()
                .cursor_pointer()
                .tooltip("Attach files")
                .disabled(!is_connected)
                .on_click(cx.listener(ChatAI::on_attach_file)),
        )
        .child(
            Button::new("paste-clipboard-attachment")
                .icon(Icon::new(gpui_kit::assets::IconName::ClipboardPaste))
                .ghost()
                .cursor_pointer()
                .tooltip("Paste image or file from clipboard")
                .disabled(!is_connected)
                .on_click(cx.listener(ChatAI::on_paste_clipboard_attachment)),
        )
        .child(skills_btn)
        .child(Separator::vertical());

    if session.attached_files.is_empty() && session.selected_skills.is_empty() {
        form_header = form_header.child(
            Label::new(chat.attachment_label())
                .id("composer-att-label")
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .pl_2(),
        );
    } else {
        for (skill_ix, skill) in session.selected_skills.iter().enumerate() {
            let skill_id: SharedString = format!("composer-skill-{skill_ix}").into();
            let remove_id = (gpui_kit::ElementId::from(skill_id.clone()), "remove");
            let resolved_path = resolve_skill_path(skill, &commands, local_skills);
            let skill_name_for_inspect = skill.clone();

            let label_block = div()
                .id(("composer-skill-inspect", skill_ix))
                .test_support()
                .flex()
                .items_center()
                .gap_1()
                .when_some(resolved_path, |d, path| {
                    d.cursor_pointer()
                        .hover(|s| s.text_color(cx.theme().accent_foreground))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.inspect_skill_file(
                                &skill_name_for_inspect,
                                path.clone(),
                                window,
                                cx,
                            );
                        }))
                })
                .child(
                    Icon::new(IconName::BookOpen)
                        .xsmall()
                        .text_color(cx.theme().info),
                )
                .child(
                    Label::new(skill.clone())
                        .id(("composer-skill-label", skill_ix))
                        .text_xs(),
                );

            form_header = form_header.child(
                div()
                    .id(skill_id)
                    .test_support()
                    .pl_2()
                    .pr_1()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary)
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(label_block)
                    .child(
                        Button::new(remove_id)
                            .xsmall()
                            .ghost()
                            .cursor_pointer()
                            .icon(Icon::new(IconName::Close))
                            .tooltip("Remove skill")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_selected_skill(skill_ix, cx);
                            })),
                    ),
            );
        }
        for (att_ix, path) in session.attached_files.iter().enumerate() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let att_id: SharedString = format!("composer-att-{att_ix}").into();
            form_header = form_header.child(
                Attachment::new()
                    .id(att_id)
                    .small()
                    .content(AttachmentContent::new().title(AttachmentTitle::new(name)))
                    .on_remove(cx.listener(move |this, _, _, cx| {
                        this.remove_attached_file(att_ix, cx);
                    })),
            );
        }
    }

    let commands_strip = (!commands.is_empty() && is_connected && slash_popup.is_none()).then(|| {
        let mut strip = h_flex().px_2().pb_1().gap_1().flex_wrap().items_center();
        for (cmd_ix, cmd) in commands.iter().take(8).enumerate() {
            let cmd_for_click = cmd.clone();
            let tooltip = if cmd.is_skill {
                match &cmd.path {
                    Some(path) => format!(
                        "Skill: {} — {} ({})",
                        cmd.name,
                        cmd.description,
                        path.display()
                    ),
                    None => format!("Skill: {} — {}", cmd.name, cmd.description),
                }
            } else {
                match &cmd.input_hint {
                    Some(hint) => format!("/{} {} — {}", cmd.name, hint, cmd.description),
                    None => format!("/{} — {}", cmd.name, cmd.description),
                }
            };
            let mut btn = Button::new(SharedString::from(format!("slash-cmd-{cmd_ix}")))
                .xsmall()
                .outline()
                .cursor_pointer()
                .tooltip(tooltip)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_available_command(&cmd_for_click, window, cx);
                }));
            if cmd.is_skill {
                btn = btn
                    .icon(Icon::new(IconName::BookOpen))
                    .label(cmd.name.clone());
            } else {
                btn = btn.label(format!("/{}", cmd.name));
            }
            strip = strip.child(btn);
        }
        strip
    });

    let config_slot = if !config_options.is_empty() && is_connected {
        let mut row = h_flex().flex_wrap().gap_3().pl_2().items_center();
        for (opt_ix, opt) in config_options.into_iter().enumerate() {
            match opt.kind {
                ConfigOptionKindUi::Select { .. } => {
                    if let Some((select_state, _)) = session.config_selects.get(&opt.id) {
                        row = row.child(
                            div()
                                .id(("cfg-select-wrap", opt_ix))
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Label::new(opt.name)
                                        .id(("cfg-select-label", opt_ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(Select::new(select_state).appearance(false)),
                        );
                    }
                }
                ConfigOptionKindUi::Boolean { current_value } => {
                    let opt_id = opt.id.clone();
                    let switch_id: SharedString = format!("cfg-bool-{opt_ix}").into();
                    let mut sw = Switch::new(switch_id)
                        .small()
                        .checked(current_value)
                        .label(opt.name)
                        .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                            this.set_boolean_config_option(opt_id.clone(), *checked, cx);
                        }));
                    if let Some(desc) = opt.description {
                        sw = sw.tooltip(desc);
                    }
                    row = row.child(sw);
                }
            }
        }
        row
    } else {
        h_flex().gap_1().pl_2().items_center().child(
            Label::new(if is_connected {
                "Enter to send · Shift+Enter newline"
            } else {
                "Offline"
            })
            .id("composer-mode-label")
            .text_xs()
            .text_color(cx.theme().muted_foreground),
        )
    };

    let speech_status = chat.speech_state.read(cx).status();
    let speech_has_recognizer = chat.speech_state.read(cx).has_recognizer();
    let speech_backend = chat.settings_store.settings().speech.backend;

    let speech_active_bar = speech_status.is_active().then(|| {
        let status_label = match (speech_status, speech_backend) {
            (SpeechStatus::Connecting, _) => "Starting microphone...",
            (SpeechStatus::Recording, SpeechBackend::AudioClip) => {
                "Recording audio clip — click Stop to attach"
            }
            (SpeechStatus::Recording, _) => "Listening — click Stop when done",
            (SpeechStatus::Stopping, SpeechBackend::AudioClip) => "Saving audio clip...",
            (SpeechStatus::Stopping, _) => "Transcribing...",
            (SpeechStatus::Idle, _) => "",
        };

        h_flex()
            .id("composer-voice-active-bar")
            .test_support()
            .mx_2()
            .mb_1()
            .px_2p5()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().primary.opacity(0.4))
            .bg(cx.theme().secondary)
            .justify_between()
            .items_center()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(SpeechWaveform::new(&chat.speech_state).small().w(px(72.)))
                    .child(
                        Label::new(status_label)
                            .id("composer-voice-status-label")
                            .text_xs()
                            .text_color(cx.theme().foreground),
                    ),
            )
            .child(
                Button::new("cancel-voice-input")
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .label("Cancel")
                    .tooltip("Discard voice recording (Esc)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_voice_input(cx);
                    })),
            )
    });

    let speech_error_bar = chat.speech_error.as_ref().map(|err| {
        h_flex()
            .id("composer-voice-error-bar")
            .test_support()
            .mx_2()
            .mb_1()
            .px_2p5()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().danger.opacity(0.4))
            .bg(cx.theme().danger.opacity(0.08))
            .justify_between()
            .items_center()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .flex_grow(1.0)
                    .min_w_0()
                    .child(
                        Icon::new(IconName::Mic)
                            .xsmall()
                            .text_color(cx.theme().danger),
                    )
                    .child(
                        div().flex_grow(1.0).min_w_0().overflow_hidden().child(
                            Label::new(err.clone())
                                .id("composer-voice-error-text")
                                .text_xs()
                                .text_color(cx.theme().danger),
                        ),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .child(
                        Button::new("composer-voice-error-settings")
                            .xsmall()
                            .outline()
                            .cursor_pointer()
                            .label("Settings")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.speech_error = None;
                                this.open_settings_sheet(window, cx);
                            })),
                    )
                    .child(
                        Button::new("composer-voice-error-dismiss")
                            .xsmall()
                            .ghost()
                            .cursor_pointer()
                            .icon(Icon::new(IconName::Close))
                            .tooltip("Dismiss")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.speech_error = None;
                                cx.notify();
                            })),
                    ),
            )
    });

    let voice_control = if speech_has_recognizer {
        div()
            .id("composer-speech-control")
            .test_support()
            .child(
                SpeechButton::new(&chat.speech_state)
                    .small()
                    .rounded_full()
                    .disabled(!is_connected && !speech_status.is_active()),
            )
    } else {
        div().id("composer-speech-control").test_support().child(
            Button::new("composer-speech-setup")
                .rounded_full()
                .small()
                .ghost()
                .cursor_pointer()
                .icon(Icon::new(IconName::Mic))
                .tooltip("Voice input — configure Whisper API or Audio Clip in Settings")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_settings_sheet(window, cx);
                })),
        )
    };

    let context_usage_ring = crate::ui::usage::render_composer_usage_ring(chat, cx);

    let submit_controls = h_flex()
        .gap_1()
        .items_center()
        .flex_shrink_0()
        .when_some(context_usage_ring, |d, ring| d.child(ring))
        .child(voice_control)
        .when(is_running, |d| {
            d.child(
                Button::new("cancel-turn")
                    .rounded_full()
                    .small()
                    .danger()
                    .cursor_pointer()
                    .icon(Icon::empty().path("icons/x.svg"))
                    .tooltip("Cancel active work (Esc)")
                    .on_click(cx.listener(ChatAI::on_cancel_turn)),
            )
        })
        .child(
            Button::new("send")
                .rounded_full()
                .bg(cx.theme().accent)
                .cursor_pointer()
                .disabled(!is_connected)
                .icon(Icon::empty().path("icons/move-up.svg"))
                .tooltip(if is_running {
                    "Queue follow-up prompt (Enter)"
                } else {
                    "Send prompt (Enter)"
                })
                .on_click(cx.listener(ChatAI::on_submit_prompt)),
        );

    let form_footer = div()
        .flex()
        .gap_2()
        .p_2()
        .justify_between()
        .items_center()
        .child(config_slot)
        .child(submit_controls);

    let card = div()
        .id("composer-dropzone")
        .test_support()
        .flex()
        .flex_col()
        .justify_between()
        .rounded_2xl()
        .border_1()
        .border_color(cx.theme().border.opacity(0.8))
        .bg(cx.theme().popover)
        .min_h(px(150.))
        .shadow_lg()
        .w_full()
        .drag_over::<ExternalPaths>(|style, _, _, cx| style.border_color(cx.theme().accent))
        .on_drop(
            cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                if this.active_connection().is_connected() {
                    this.attach_files(paths.paths().to_vec(), cx);
                }
            }),
        )
        .capture_key_down(
            cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !this.active_connection().is_connected() {
                    return;
                }
                let ks = &event.keystroke;
                // Smart Cmd/Ctrl+V: attach clipboard image or file paths if present,
                // otherwise fall through to normal Textarea text paste.
                #[cfg(target_os = "macos")]
                let is_primary_paste = ks.key.eq_ignore_ascii_case("v")
                    && ks.modifiers.platform
                    && !ks.modifiers.control
                    && !ks.modifiers.alt
                    && !ks.modifiers.shift;
                #[cfg(not(target_os = "macos"))]
                let is_primary_paste = ks.key.eq_ignore_ascii_case("v")
                    && ks.modifiers.control
                    && !ks.modifiers.platform
                    && !ks.modifiers.alt
                    && !ks.modifiers.shift;

                if is_primary_paste {
                    if this.paste_clipboard_attachment(cx) {
                        cx.stop_propagation();
                    }
                    return;
                }

                // Up / Down prompt history navigation when composer is empty or browsing history.
                if !ks.modifiers.modified()
                    && ((ks.key == "up" && this.composer_history_prev(window, cx))
                        || (ks.key == "down" && this.composer_history_next(window, cx)))
                {
                    cx.stop_propagation();
                }
            }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(form_header)
                .when_some(commands_strip, |d, strip| d.child(strip))
                .child(
                    Textarea::new(&session.text_input)
                        .appearance(false)
                        .disabled(!is_connected),
                ),
        )
        .when_some(speech_active_bar, |d, bar| d.child(bar))
        .when_some(speech_error_bar, |d, bar| d.child(bar))
        .child(form_footer);

    div()
        .w_full()
        .flex()
        .flex_col()
        .when_some(suggestions_bar, |d, bar| d.child(bar))
        .when_some(slash_popup, |d, popup| d.child(popup))
        .when_some(at_file_popup, |d, popup| d.child(popup))
        .child(card)
}
