use agentpool_core::settings::{
    DEFAULT_STT_ENDPOINT, DEFAULT_STT_MODEL, FontScale, GROQ_STT_ENDPOINT, GROQ_STT_MODEL,
    LOCAL_WHISPER_ENDPOINT, SessionGrouping, SpeechBackend, ThemePreference,
};
use rune::{El, col, row, spacer, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Kit, Switch, TextArea, TextField};

use crate::state::AppState;

pub(super) fn render_settings_modal(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let settings = s.settings_store.settings();

    let theme_row = row()
        .key("settings-theme-row")
        .gap(6.0)
        .child(
            Button::new("System")
                .variant(if settings.theme == ThemePreference::System {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().theme = ThemePreference::System;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Button::new("Dark")
                .variant(if settings.theme == ThemePreference::Dark {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().theme = ThemePreference::Dark;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Button::new("Light")
                .variant(if settings.theme == ThemePreference::Light {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().theme = ThemePreference::Light;
                    app.persist_settings();
                })
                .build(k),
        );

    let scale_row = row()
        .key("settings-scale-row")
        .gap(6.0)
        .child(
            Button::new("Compact")
                .variant(if settings.font_scale == FontScale::Compact {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().font_scale = FontScale::Compact;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Button::new("Default")
                .variant(if settings.font_scale == FontScale::Default {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().font_scale = FontScale::Default;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Button::new("Large")
                .variant(if settings.font_scale == FontScale::Large {
                    ButtonVariant::Contrast
                } else {
                    ButtonVariant::Outline
                })
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().font_scale = FontScale::Large;
                    app.persist_settings();
                })
                .build(k),
        );

    let speech_presets = row()
        .key("speech-presets")
        .gap(6.0)
        .child(
            Button::new("OpenAI Whisper")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().speech.backend =
                        SpeechBackend::OpenAiCompatible;
                    app.settings_form.speech_endpoint = rune::TextEdit::new(DEFAULT_STT_ENDPOINT);
                    app.settings_form.speech_model = rune::TextEdit::new(DEFAULT_STT_MODEL);
                })
                .build(k),
        )
        .child(
            Button::new("Groq Whisper")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().speech.backend =
                        SpeechBackend::OpenAiCompatible;
                    app.settings_form.speech_endpoint = rune::TextEdit::new(GROQ_STT_ENDPOINT);
                    app.settings_form.speech_model = rune::TextEdit::new(GROQ_STT_MODEL);
                })
                .build(k),
        )
        .child(
            Button::new("Local Whisper")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| {
                    app.settings_store.settings_mut().speech.backend =
                        SpeechBackend::OpenAiCompatible;
                    app.settings_form.speech_endpoint = rune::TextEdit::new(LOCAL_WHISPER_ENDPOINT);
                    app.settings_form.speech_model = rune::TextEdit::new("whisper-1");
                })
                .build(k),
        );

    let content = col()
        .key("settings-body")
        .w_full()
        .gap(12.0)
        .child(
            col()
                .gap(4.0)
                .child(
                    text("Appearance")
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(theme_row),
        )
        .child(
            col()
                .gap(4.0)
                .child(
                    text("Font scale")
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(scale_row),
        )
        .child(
            Switch::new(settings.auto_connect_default_agent)
                .label("Auto-connect default agent on startup")
                .on_toggle(|app: &mut AppState| {
                    let st = app.settings_store.settings_mut();
                    st.auto_connect_default_agent = !st.auto_connect_default_agent;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Switch::new(settings.desktop_notifications)
                .label("Desktop notifications while you are looking elsewhere")
                .on_toggle(|app: &mut AppState| {
                    let st = app.settings_store.settings_mut();
                    st.desktop_notifications = !st.desktop_notifications;
                    app.persist_settings();
                })
                .build(k),
        )
        .child(
            Switch::new(settings.session_grouping == SessionGrouping::ByDirectory)
                .label("Group sidebar sessions by workspace folder")
                .on_toggle(|app: &mut AppState| app.toggle_session_grouping())
                .build(k),
        )
        .child(
            Switch::new(settings.filter_sessions_by_cwd)
                .label("Only show sessions for current folder")
                .on_toggle(|app: &mut AppState| app.toggle_filter_cwd())
                .build(k),
        )
        .child(
            col()
                .gap(4.0)
                .child(
                    text("Default system prompt")
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(
                    TextArea::new(&s.settings_form.default_system_prompt)
                        .width(None)
                        .placeholder("Optional default instructions…")
                        .auto_grow(2, 4)
                        .on_edit(|app: &mut AppState| &mut app.settings_form.default_system_prompt)
                        .build(k),
                )
                .child(
                    Switch::new(s.settings_form.default_system_prompt_override)
                        .label("Use override mode when supported by agent")
                        .on_toggle(|app: &mut AppState| {
                            app.settings_form.default_system_prompt_override =
                                !app.settings_form.default_system_prompt_override;
                        })
                        .build(k),
                ),
        )
        .child(
            col()
                .gap(6.0)
                .child(
                    text("Speech-to-Text (agentpool-core::speech)")
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(speech_presets)
                .child(
                    TextField::new("Endpoint URL", &s.settings_form.speech_endpoint)
                        .on_edit(|app: &mut AppState| &mut app.settings_form.speech_endpoint)
                        .build(k),
                )
                .child(
                    TextField::new("Model", &s.settings_form.speech_model)
                        .on_edit(|app: &mut AppState| &mut app.settings_form.speech_model)
                        .build(k),
                ),
        );

    let footer = row()
        .key("settings-footer")
        .w_full()
        .gap(8.0)
        .child(
            text(s.settings_store.path().display().to_string())
                .font(k.ty.mono)
                .color(k.c.text_faint),
        )
        .child(spacer())
        .child(
            Button::new("Save")
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| app.save_settings_form())
                .build(k),
        );

    Dialog::new("dialog-settings", "Application Settings")
        .open(true)
        .width(600.0)
        .height(560.0)
        .body_scrollable(true)
        .click_outside(true)
        .on_close(|app: &mut AppState| app.active_modal = None)
        .footer(footer)
        .child(content)
        .build(k, layer);
}
