//! Persistent application settings sheet UI.

use std::rc::Rc;

use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Styled as _, TestSupportExt as _, Window,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
        WindowExt as _,
        button::*,
        clipboard::Clipboard,
        h_flex,
        input::{Input, InputState, Textarea, TextareaState},
        label::Label,
        separator::Separator,
        switch::Switch,
        v_flex,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use agentpool_core::settings::{
    AppSettings, DEFAULT_STT_ENDPOINT, DEFAULT_STT_MODEL, FontScale, GROQ_STT_ENDPOINT,
    GROQ_STT_MODEL, LOCAL_WHISPER_ENDPOINT, SpeechBackend, ThemePreference,
};

/// Input context for opening the Settings sheet without coupling to `ChatAI` internals.
pub(crate) struct SettingsSheetContext {
    pub settings: AppSettings,
    pub settings_path: String,
    pub connected_agent_name: Option<String>,
    pub can_save_agent_defaults: bool,
}

type SaveSettingsCallback = Rc<dyn Fn(AppSettings, &mut Window, &mut App)>;
type SaveAgentDefaultsCallback = Rc<dyn Fn(&mut Window, &mut App)>;

struct SettingsView {
    draft: AppSettings,
    connected_agent_name: Option<String>,
    can_save_agent_defaults: bool,
    agent_defaults_saved: bool,
    default_system_prompt_input: Entity<TextareaState>,
    speech_endpoint_input: Entity<InputState>,
    speech_model_input: Entity<InputState>,
    speech_api_key_input: Entity<InputState>,
    speech_language_input: Entity<InputState>,
    on_save_agent_defaults: Option<SaveAgentDefaultsCallback>,
}

impl SettingsView {
    fn new(
        ctx: SettingsSheetContext,
        on_save_agent_defaults: Option<SaveAgentDefaultsCallback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_prompt = ctx
            .settings
            .default_system_prompt
            .clone()
            .unwrap_or_default();
        let default_system_prompt_input = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx)
                .auto_grow(1, 3)
                .soft_wrap(true)
                .placeholder(
                    "Optional instructions appended to new sessions by default (when supported by the agent)",
                );
            if !initial_prompt.is_empty() {
                state.set_value(&initial_prompt, window, cx);
            }
            state
        });

        let initial_endpoint = ctx.settings.speech.endpoint_url.clone();
        let speech_endpoint_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .placeholder("https://api.openai.com/v1/audio/transcriptions");
            if !initial_endpoint.is_empty() {
                state.set_value(&initial_endpoint, window, cx);
            }
            state
        });

        let initial_model = ctx.settings.speech.model.clone();
        let speech_model_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("whisper-1");
            if !initial_model.is_empty() {
                state.set_value(&initial_model, window, cx);
            }
            state
        });

        let initial_api_key = ctx.settings.speech.api_key.clone().unwrap_or_default();
        let speech_api_key_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx)
                .masked(true)
                .placeholder("Optional for local; uses OPENAI_API_KEY / GROQ_API_KEY");
            if !initial_api_key.is_empty() {
                state.set_value(&initial_api_key, window, cx);
            }
            state
        });

        let initial_lang = ctx.settings.speech.language.clone().unwrap_or_default();
        let speech_language_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder("Auto (e.g. en, de)");
            if !initial_lang.is_empty() {
                state.set_value(&initial_lang, window, cx);
            }
            state
        });

        Self {
            draft: ctx.settings,
            connected_agent_name: ctx.connected_agent_name,
            can_save_agent_defaults: ctx.can_save_agent_defaults,
            agent_defaults_saved: false,
            default_system_prompt_input,
            speech_endpoint_input,
            speech_model_input,
            speech_api_key_input,
            speech_language_input,
            on_save_agent_defaults,
        }
    }

    fn build_settings(&self, cx: &App) -> AppSettings {
        let mut updated = self.draft.clone();
        let raw_prompt = self.default_system_prompt_input.read(cx).text().to_string();
        updated.default_system_prompt = (!raw_prompt.trim().is_empty()).then_some(raw_prompt);

        let endpoint = self
            .speech_endpoint_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        updated.speech.endpoint_url = if endpoint.is_empty() {
            DEFAULT_STT_ENDPOINT.to_string()
        } else {
            endpoint
        };

        let model = self.speech_model_input.read(cx).value().trim().to_string();
        updated.speech.model = if model.is_empty() {
            DEFAULT_STT_MODEL.to_string()
        } else {
            model
        };

        let api_key = self
            .speech_api_key_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        updated.speech.api_key = (!api_key.is_empty()).then_some(api_key);

        let lang = self
            .speech_language_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        updated.speech.language = (!lang.is_empty()).then_some(lang);

        updated
    }

    fn render_speech_backend_button(
        &self,
        id: &'static str,
        backend: SpeechBackend,
        icon: IconName,
        cx: &mut Context<Self>,
    ) -> Button {
        let selected = self.draft.speech.backend == backend;
        let btn = Button::new(id)
            .xsmall()
            .cursor_pointer()
            .icon(Icon::new(icon))
            .label(backend.label())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.draft.speech.backend = backend;
                cx.notify();
            }));
        if selected {
            btn.primary()
        } else {
            btn.outline()
        }
    }

    fn apply_speech_preset(
        &mut self,
        endpoint: &'static str,
        model: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.draft.speech.backend = SpeechBackend::OpenAiCompatible;
        self.speech_endpoint_input
            .update(cx, |input, cx| input.set_value(endpoint, window, cx));
        self.speech_model_input
            .update(cx, |input, cx| input.set_value(model, window, cx));
        cx.notify();
    }

    fn render_theme_button(
        &self,
        id: &'static str,
        pref: ThemePreference,
        icon: IconName,
        cx: &mut Context<Self>,
    ) -> Button {
        let selected = self.draft.theme == pref;
        let btn = Button::new(id)
            .small()
            .cursor_pointer()
            .icon(Icon::new(icon))
            .label(pref.label())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.draft.theme = pref;
                cx.notify();
            }));
        if selected {
            btn.primary()
        } else {
            btn.outline()
        }
    }

    fn render_font_scale_button(
        &self,
        id: &'static str,
        scale: FontScale,
        cx: &mut Context<Self>,
    ) -> Button {
        let selected = self.draft.font_scale == scale;
        let btn = Button::new(id)
            .xsmall()
            .cursor_pointer()
            .label(scale.label())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.draft.font_scale = scale;
                cx.notify();
            }));
        if selected {
            btn.primary()
        } else {
            btn.outline()
        }
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cwd_display = self
            .draft
            .last_cwd
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "None (uses launch directory)".to_string());
        let has_cwd = self.draft.last_cwd.is_some();

        let additional_dirs_note = if self.draft.default_additional_directories.is_empty() {
            "Additional directories can be edited in the Context sheet.".to_string()
        } else {
            let count = self.draft.default_additional_directories.len();
            let noun = if count == 1 {
                "directory"
            } else {
                "directories"
            };
            format!(
                "{count} default additional {noun} configured. Additional directories can be edited in the Context sheet."
            )
        };

        let agent_defaults_desc = match &self.connected_agent_name {
            Some(name) => format!(
                "Save the active model, mode, and config options for {name} as profile defaults in agents.json."
            ),
            None => "Save the active model, mode, and config options as defaults for this saved agent profile."
                .to_string(),
        };

        let appearance_section = v_flex()
            .gap_1()
            .child(
                Label::new("Appearance")
                    .id("settings-appearance-heading")
                    .text_sm()
                    .font_semibold(),
            )
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(self.render_theme_button(
                                "settings-theme-system",
                                ThemePreference::System,
                                IconName::Palette,
                                cx,
                            ))
                            .child(self.render_theme_button(
                                "settings-theme-light",
                                ThemePreference::Light,
                                IconName::Sun,
                                cx,
                            ))
                            .child(self.render_theme_button(
                                "settings-theme-dark",
                                ThemePreference::Dark,
                                IconName::Moon,
                                cx,
                            )),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Label::new("Text")
                                    .id("settings-font-scale-label")
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(self.render_font_scale_button(
                                "settings-font-compact",
                                FontScale::Compact,
                                cx,
                            ))
                            .child(self.render_font_scale_button(
                                "settings-font-default",
                                FontScale::Default,
                                cx,
                            ))
                            .child(self.render_font_scale_button(
                                "settings-font-large",
                                FontScale::Large,
                                cx,
                            )),
                    ),
            );

        let workspace_section = v_flex()
            .gap_1()
            .child(
                Label::new("Workspace & Sessions")
                    .id("settings-workspace-heading")
                    .text_sm()
                    .font_semibold(),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_4()
                    .gap_y_1()
                    .child(
                        Switch::new("settings-sidebar-open")
                            .small()
                            .checked(self.draft.sidebar_open)
                            .label("Open sidebar on startup")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.draft.sidebar_open = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        Switch::new("settings-auto-connect")
                            .small()
                            .checked(self.draft.auto_connect_default_agent)
                            .label("Auto-connect default agent")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.draft.auto_connect_default_agent = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        Switch::new("settings-show-archived")
                            .small()
                            .checked(self.draft.show_archived_sessions)
                            .label("Show archived sessions")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.draft.show_archived_sessions = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        Switch::new("settings-desktop-notifications")
                            .small()
                            .checked(self.draft.desktop_notifications)
                            .label("Desktop notifications")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.draft.desktop_notifications = *checked;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .pt_1()
                    .child(
                        Label::new("Remembered workspace folder")
                            .id("settings-last-cwd-heading")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1p5()
                            .rounded_sm()
                            .bg(cx.theme().secondary)
                            .child(
                                div().flex_grow(1.0).min_w_0().overflow_hidden().child(
                                    Label::new(cwd_display)
                                        .id("settings-last-cwd-value")
                                        .text_xs()
                                        .text_color(if has_cwd {
                                            cx.theme().foreground
                                        } else {
                                            cx.theme().muted_foreground
                                        }),
                                ),
                            )
                            .child(
                                Button::new("settings-clear-cwd")
                                    .xsmall()
                                    .outline()
                                    .cursor_pointer()
                                    .label("Clear")
                                    .disabled(!has_cwd)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.draft.last_cwd = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );

        let voice_desc = match self.draft.speech.backend {
            SpeechBackend::System if SpeechBackend::system_supported() => {
                "Uses built-in OS speech recognition (macOS on-device / Windows Speech) to dictate directly into the composer."
            }
            SpeechBackend::System => {
                "OS dictation is only built into macOS and Windows. Choose Whisper API or Audio Clip on Linux."
            }
            SpeechBackend::OpenAiCompatible => {
                "Records 16 kHz mono WAV and transcribes via any OpenAI-compatible /v1/audio/transcriptions endpoint (OpenAI, Groq, or local whisper-server)."
            }
            SpeechBackend::AudioClip => {
                "Records a 16 kHz mono WAV voice clip and attaches it directly to the prompt (sent as native ACP audio when supported)."
            }
        };

        let voice_section =
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Label::new("Voice Input")
                                .id("settings-voice-heading")
                                .text_sm()
                                .font_semibold(),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .flex_wrap()
                                .child(self.render_speech_backend_button(
                                    "settings-speech-system",
                                    SpeechBackend::System,
                                    IconName::Mic,
                                    cx,
                                ))
                                .child(self.render_speech_backend_button(
                                    "settings-speech-openai",
                                    SpeechBackend::OpenAiCompatible,
                                    IconName::Globe,
                                    cx,
                                ))
                                .child(self.render_speech_backend_button(
                                    "settings-speech-audio-clip",
                                    SpeechBackend::AudioClip,
                                    IconName::FileText,
                                    cx,
                                )),
                        ),
                )
                .child(
                    Label::new(voice_desc)
                        .id("settings-voice-desc")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .when(
                    self.draft.speech.backend == SpeechBackend::OpenAiCompatible,
                    |d| {
                        d.child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .flex_wrap()
                                .pt_0p5()
                                .child(
                                    Label::new("Presets:")
                                        .id("settings-speech-presets-label")
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(
                                    Button::new("settings-speech-preset-local")
                                        .xsmall()
                                        .outline()
                                        .cursor_pointer()
                                        .label("Local Whisper")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.apply_speech_preset(
                                                LOCAL_WHISPER_ENDPOINT,
                                                DEFAULT_STT_MODEL,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("settings-speech-preset-groq")
                                        .xsmall()
                                        .outline()
                                        .cursor_pointer()
                                        .label("Groq")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.apply_speech_preset(
                                                GROQ_STT_ENDPOINT,
                                                GROQ_STT_MODEL,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("settings-speech-preset-openai")
                                        .xsmall()
                                        .outline()
                                        .cursor_pointer()
                                        .label("OpenAI")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.apply_speech_preset(
                                                DEFAULT_STT_ENDPOINT,
                                                DEFAULT_STT_MODEL,
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    Label::new("Endpoint URL")
                                        .id("settings-speech-endpoint-label")
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(
                                    div()
                                        .id("settings-speech-endpoint")
                                        .test_support()
                                        .child(Input::new(&self.speech_endpoint_input).small()),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .w_full()
                                .child(
                                    v_flex()
                                        .flex_grow(1.0)
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            Label::new("Model")
                                                .id("settings-speech-model-label")
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground),
                                        )
                                        .child(
                                            div().id("settings-speech-model").test_support().child(
                                                Input::new(&self.speech_model_input).small(),
                                            ),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .w(px(120.))
                                        .flex_shrink_0()
                                        .gap_1()
                                        .child(
                                            Label::new("Language")
                                                .id("settings-speech-lang-label")
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground),
                                        )
                                        .child(
                                            div().id("settings-speech-lang").test_support().child(
                                                Input::new(&self.speech_language_input).small(),
                                            ),
                                        ),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    Label::new("API Key")
                                        .id("settings-speech-apikey-label")
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(div().id("settings-speech-apikey").test_support().child(
                                    Input::new(&self.speech_api_key_input).small().mask_toggle(),
                                )),
                        )
                    },
                )
                .when(
                    self.draft.speech.backend == SpeechBackend::System
                        && SpeechBackend::system_supported(),
                    |d| {
                        d.child(
                            v_flex()
                                .gap_1()
                                .child(
                                    Label::new("Language / Locale (optional)")
                                        .id("settings-speech-system-lang-label")
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(
                                    div()
                                        .id("settings-speech-system-lang")
                                        .test_support()
                                        .child(Input::new(&self.speech_language_input).small()),
                                ),
                        )
                    },
                );

        let context_section = v_flex()
            .gap_1p5()
            .child(
                Label::new("Default Session Context")
                    .id("settings-context-heading")
                    .text_sm()
                    .font_semibold(),
            )
            .child(
                Label::new("Default appended system prompt")
                    .id("settings-sysprompt-label")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                div().id("settings-default-sysprompt").test_support().child(
                    Textarea::new(&self.default_system_prompt_input)
                        .accessibility_id("settings-default-sysprompt")
                        .aria_label("Default appended system prompt"),
                ),
            )
            .child(
                Label::new(additional_dirs_note)
                    .id("settings-additional-dirs-note")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );

        let agent_defaults_section = self.can_save_agent_defaults.then(|| {
            let can_click = self.on_save_agent_defaults.is_some();
            v_flex()
                .gap_1p5()
                .child(Separator::horizontal())
                .child(
                    Label::new("Active Agent Defaults")
                        .id("settings-agent-defaults-heading")
                        .text_sm()
                        .font_semibold(),
                )
                .child(
                    Label::new(agent_defaults_desc)
                        .id("settings-agent-defaults-desc")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    h_flex().child(
                        Button::new("settings-save-agent-defaults")
                            .small()
                            .outline()
                            .cursor_pointer()
                            .icon(Icon::new(if self.agent_defaults_saved {
                                IconName::Check
                            } else {
                                IconName::Bot
                            }))
                            .label(if self.agent_defaults_saved {
                                "Saved profile defaults"
                            } else {
                                "Save current model/mode as profile defaults"
                            })
                            .disabled(!can_click)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(callback) = this.on_save_agent_defaults.clone() {
                                    callback(window, cx);
                                    this.agent_defaults_saved = true;
                                    cx.notify();
                                }
                            })),
                    ),
                )
        });

        v_flex()
            .gap_1p5()
            .pb_1()
            .w_full()
            .child(appearance_section)
            .child(Separator::horizontal())
            .child(workspace_section)
            .child(Separator::horizontal())
            .child(voice_section)
            .child(Separator::horizontal())
            .child(context_section)
            .when_some(agent_defaults_section, |d, section| d.child(section))
    }
}

/// Open the persistent application settings sheet.
pub(crate) fn open_settings_sheet(
    ctx: SettingsSheetContext,
    on_save: SaveSettingsCallback,
    on_save_agent_defaults: Option<SaveAgentDefaultsCallback>,
    window: &mut Window,
    cx: &mut App,
) {
    let settings_path = ctx.settings_path.clone();
    let view = cx.new(|cx| SettingsView::new(ctx, on_save_agent_defaults, window, cx));
    window.open_sheet(cx, move |sheet, _window, cx| {
        let view_for_save = view.clone();
        let on_save_btn = on_save.clone();
        let path_for_footer = settings_path.clone();

        sheet
            .title("Settings")
            .size(px(480.))
            .child(view.clone())
            .footer(
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_grow(1.0).min_w_0().overflow_hidden().child(
                                    Label::new(path_for_footer.clone())
                                        .id("settings-file-path")
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                            )
                            .child(
                                Clipboard::new("settings-copy-path")
                                    .xsmall()
                                    .label("Copy path")
                                    .value(path_for_footer),
                            ),
                    )
                    .child(
                        h_flex().w_full().justify_end().gap_2().child(
                            Button::new("settings-save-btn")
                                .small()
                                .primary()
                                .cursor_pointer()
                                .label("Save Settings")
                                .on_click(move |_, window, cx| {
                                    let updated = view_for_save.read(cx).build_settings(cx);
                                    on_save_btn(updated, window, cx);
                                    window.close_sheet(cx);
                                }),
                        ),
                    ),
            )
    });
}
