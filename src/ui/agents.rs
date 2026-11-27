//! Agent profile selector bar and interactive "Manage Agents" configuration sheet.

use std::path::PathBuf;

use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Div, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Window,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
        alert::Alert,
        button::*,
        h_flex,
        input::{Input, InputState, Textarea, TextareaState},
        label::Label,
        scroll::ScrollableElement as _,
        select::Select,
        separator::Separator,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    services::agent::{
        AgentProfile, AgentSource, format_args_line, format_env_lines, parse_args_line,
        parse_env_lines,
    },
};

/// Render the connect bar shown when disconnected: saved profile picker + ad-hoc command fallback.
pub(crate) fn render_connect_bar(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Div {
    let is_connecting = chat.connection_status.is_connecting();
    let has_profiles = !chat.agent_profiles.profiles().is_empty();

    let mut bar = div().p_2().flex().flex_col().gap_2();

    if has_profiles {
        bar = bar.child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    Label::new("Agent")
                        .id("connect-profile-label")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .child(div().flex_grow(1.0).child(Select::new(&chat.profile_select)))
                .child(
                    Button::new("connect-profile")
                        .primary()
                        .small()
                        .loading(is_connecting)
                        .disabled(chat.selected_profile_id.is_none())
                        .label(if is_connecting {
                            "Connecting"
                        } else {
                            "Connect"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.connect_selected_profile(cx);
                        })),
                )
                .child(
                    Button::new("connect-manage-agents")
                        .ghost()
                        .small()
                        .icon(Icon::new(IconName::Settings2))
                        .label("Manage")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_agents_manager_sheet(window, cx);
                        })),
                ),
        );
    }

    let quick_btn = Button::new("connect-agent")
        .small()
        .map(|b| if has_profiles { b.ghost() } else { b.primary() })
        .loading(is_connecting && !has_profiles)
        .label(if has_profiles {
            "Run cmd"
        } else if is_connecting {
            "Connecting"
        } else {
            "Connect"
        })
        .on_click(cx.listener(ChatAI::on_connect_click));

    let quick_row = h_flex()
        .items_center()
        .gap_2()
        .child(div().flex_grow(1.0).child(Input::new(&chat.command_input)))
        .child(quick_btn)
        .when(!has_profiles, |d| {
            d.child(
                Button::new("connect-manage-agents")
                    .ghost()
                    .small()
                    .icon(Icon::new(IconName::Settings2))
                    .label("Manage")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_agents_manager_sheet(window, cx);
                    })),
            )
        });

    bar.child(quick_row)
}

/// Interactive view mounted inside the "Manage Agents" slide-over sheet.
pub(crate) struct AgentsManagerView {
    chat: Entity<ChatAI>,
    editing_id: Option<String>,
    name_input: Entity<InputState>,
    command_input: Entity<InputState>,
    args_input: Entity<InputState>,
    env_input: Entity<TextareaState>,
    form_error: Option<String>,
}

impl AgentsManagerView {
    fn new(chat: Entity<ChatAI>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Claude Code (ACP)"));
        let command_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. claude-agent-acp or uvx"));
        let args_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Optional args, e.g. agentpool serve-acp")
        });
        let env_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 5)
                .soft_wrap(false)
                .placeholder("Optional KEY=VALUE (one per line)")
        });

        Self {
            chat,
            editing_id: None,
            name_input,
            command_input,
            args_input,
            env_input,
            form_error: None,
        }
    }

    fn load_for_edit(&mut self, profile: &AgentProfile, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_id = Some(profile.id.clone());
        self.form_error = None;
        self.name_input.update(cx, |s, cx| {
            s.set_value(&profile.name, window, cx);
        });
        match &profile.source {
            AgentSource::Custom { command, args, env } => {
                let cmd_str = command.display().to_string();
                let args_str = format_args_line(args);
                let env_str = format_env_lines(env);
                self.command_input
                    .update(cx, |s, cx| s.set_value(&cmd_str, window, cx));
                self.args_input
                    .update(cx, |s, cx| s.set_value(&args_str, window, cx));
                self.env_input
                    .update(cx, |s, cx| s.set_value(&env_str, window, cx));
            }
            AgentSource::Registry { registry_id, env } => {
                let env_str = format_env_lines(env);
                self.command_input
                    .update(cx, |s, cx| s.set_value(registry_id, window, cx));
                self.args_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.env_input
                    .update(cx, |s, cx| s.set_value(&env_str, window, cx));
            }
        }
        cx.notify();
    }

    fn reset_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_id = None;
        self.form_error = None;
        self.name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.command_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.args_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.env_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    fn save_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name_input.read(cx).value().trim().to_string();
        let command_raw = self.command_input.read(cx).value().trim().to_string();
        let args_raw = self.args_input.read(cx).value().to_string();
        let env_raw = self.env_input.read(cx).text().to_string();

        if name.is_empty() {
            self.form_error = Some("Please enter a display name for the agent.".to_string());
            cx.notify();
            return;
        }
        if command_raw.is_empty() {
            self.form_error = Some("Please enter an executable or command.".to_string());
            cx.notify();
            return;
        }
        let env = match parse_env_lines(&env_raw) {
            Ok(map) => map,
            Err(err) => {
                self.form_error = Some(err);
                cx.notify();
                return;
            }
        };
        let args = parse_args_line(&args_raw);

        let save_result = self.chat.update(cx, |chat, cx| {
            let id = self
                .editing_id
                .clone()
                .unwrap_or_else(|| chat.agent_profiles.unique_id_for_name(&name));
            let profile =
                AgentProfile::custom(id.clone(), name, PathBuf::from(command_raw), args, env);
            chat.upsert_agent_profile(profile, window, cx)
        });

        match save_result {
            Ok(()) => self.reset_form(window, cx),
            Err(err) => {
                self.form_error = Some(format!("Failed to save config: {err}"));
                cx.notify();
            }
        }
    }
}

impl Render for AgentsManagerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (profiles, default_id) = {
            let chat = self.chat.read(cx);
            (
                chat.agent_profiles.profiles().to_vec(),
                chat.agent_profiles.default_agent_id().map(str::to_string),
            )
        };

        let mut list = div()
            .flex()
            .flex_col()
            .gap_1p5()
            .max_h(px(220.))
            .overflow_y_scrollbar();

        if profiles.is_empty() {
            list = list.child(
                Label::new("No saved ACP agents yet. Add one below to connect in one click.")
                    .id("agents-empty")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, profile) in profiles.into_iter().enumerate() {
                let is_default = default_id.as_deref() == Some(profile.id.as_str());
                let is_editing = self.editing_id.as_deref() == Some(profile.id.as_str());
                let profile_for_edit = profile.clone();
                let id_for_connect = profile.id.clone();
                let id_for_default = profile.id.clone();
                let id_for_delete = profile.id.clone();

                list = list.child(
                    div()
                        .id(("agent-profile-row", ix))
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(if is_editing {
                            cx.theme().accent
                        } else {
                            cx.theme().border
                        })
                        .bg(cx.theme().secondary)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_grow(1.0)
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Label::new(profile.name.clone())
                                                .id(("agent-profile-name", ix))
                                                .text_sm(),
                                        )
                                        .when(is_default, |d| {
                                            d.child(Tag::secondary().xsmall().child("Default"))
                                        }),
                                )
                                .child(
                                    Label::new(profile.display_command())
                                        .id(("agent-profile-cmd", ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "agent-profile-connect-{ix}"
                                    )))
                                    .primary()
                                    .xsmall()
                                    .label("Connect")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.chat.update(cx, |chat, cx| {
                                            chat.connect_profile_by_id(&id_for_connect, cx);
                                        });
                                        window.close_sheet(cx);
                                    })),
                                )
                                .when(!is_default, |d| {
                                    d.child(
                                        Button::new(SharedString::from(format!(
                                            "agent-profile-default-{ix}"
                                        )))
                                        .ghost()
                                        .xsmall()
                                        .label("Default")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let res = this.chat.update(cx, |chat, cx| {
                                                chat.set_default_agent_profile(
                                                    id_for_default.clone(),
                                                    window,
                                                    cx,
                                                )
                                            });
                                            if let Err(err) = res {
                                                this.form_error =
                                                    Some(format!("Failed to save default: {err}"));
                                            }
                                            cx.notify();
                                        })),
                                    )
                                })
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "agent-profile-edit-{ix}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label("Edit")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.load_for_edit(&profile_for_edit, window, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "agent-profile-delete-{ix}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(Icon::new(IconName::Delete))
                                    .tooltip("Delete agent profile")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.editing_id.as_deref()
                                            == Some(id_for_delete.as_str())
                                        {
                                            this.reset_form(window, cx);
                                        }
                                        let res = this.chat.update(cx, |chat, cx| {
                                            chat.delete_agent_profile(&id_for_delete, window, cx)
                                        });
                                        if let Err(err) = res {
                                            this.form_error =
                                                Some(format!("Failed to delete profile: {err}"));
                                        }
                                        cx.notify();
                                    })),
                                ),
                        ),
                );
            }
        }

        let is_editing = self.editing_id.is_some();
        let form = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                Label::new(if is_editing {
                    "Edit Agent Profile"
                } else {
                    "Add Custom ACP Agent"
                })
                .id("agent-form-heading")
                .text_sm(),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        Label::new("Name")
                            .id("agent-form-name-label")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(Input::new(&self.name_input)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        Label::new("Command")
                            .id("agent-form-cmd-label")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(Input::new(&self.command_input)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        Label::new("Arguments")
                            .id("agent-form-args-label")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(Input::new(&self.args_input)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        Label::new("Environment (KEY=VALUE per line)")
                            .id("agent-form-env-label")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(Textarea::new(&self.env_input)),
            )
            .when_some(self.form_error.clone(), |d, err| {
                d.child(Alert::error("agent-form-error", err))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .when(is_editing, |d| {
                        d.child(
                            Button::new("agent-form-reset")
                                .ghost()
                                .small()
                                .label("Cancel edit")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_form(window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("agent-form-save")
                            .primary()
                            .small()
                            .label(if is_editing {
                                "Update Agent"
                            } else {
                                "Save Agent"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_form(window, cx);
                            })),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap_3()
            .size_full()
            .child(list)
            .child(Separator::horizontal())
            .child(form)
    }
}

/// Open the interactive "Manage Agents" slide-over sheet.
pub(crate) fn open_agents_manager_sheet(
    chat: Entity<ChatAI>,
    config_path: String,
    window: &mut Window,
    cx: &mut Context<ChatAI>,
) {
    let manager_view = cx.new(|cx| AgentsManagerView::new(chat, window, cx));

    window.open_sheet(cx, move |sheet, _window, cx| {
        let path_for_copy = config_path.clone();
        sheet
            .title("Manage ACP Agents")
            .size(px(540.))
            .child(manager_view.clone())
            .footer(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        Label::new(config_path.clone())
                            .id("agents-config-path")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        Button::new("agents-copy-config-path")
                            .small()
                            .ghost()
                            .label("Copy path")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    path_for_copy.clone(),
                                ));
                            }),
                    ),
            )
    });
}
