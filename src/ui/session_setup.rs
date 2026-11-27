//! Session setup sheet for ACP v2 `additional_directories` and `system_prompt`.

use std::path::PathBuf;

use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    PathPromptOptions, Render, SharedString, Styled as _, Window,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, button::*, h_flex,
        input::{Textarea, TextareaState},
        label::Label,
        separator::Separator,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{chat::ChatAI, services::agent::SessionSetupOptions};

struct SessionSetupView {
    chat: Entity<ChatAI>,
    additional_directories: Vec<PathBuf>,
    system_prompt_input: Entity<TextareaState>,
}

impl SessionSetupView {
    fn new(
        chat: Entity<ChatAI>,
        initial: SessionSetupOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_prompt = initial.system_prompt.unwrap_or_default();
        let system_prompt_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .auto_grow(3, 8)
                .soft_wrap(true)
                .placeholder(
                    "Optional instructions appended to the agent's system prompt (when session.systemPrompt is supported)",
                );
            if !initial_prompt.is_empty() {
                s.set_value(&initial_prompt, window, cx);
            }
            s
        });

        Self {
            chat,
            additional_directories: initial.additional_directories,
            system_prompt_input,
        }
    }

    fn build_options(&self, cx: &App) -> SessionSetupOptions {
        let raw_prompt = self.system_prompt_input.read(cx).text().to_string();
        let system_prompt = (!raw_prompt.trim().is_empty()).then_some(raw_prompt);
        SessionSetupOptions {
            additional_directories: self.additional_directories.clone(),
            system_prompt,
        }
    }

    fn on_add_directory(&mut self, cx: &mut Context<Self>) {
        let options = PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Select additional workspace directories".into()),
        };
        let rx = cx.prompt_for_paths(options);
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                cx.update(|cx| {
                    let _ = this.update(cx, |view, cx| {
                        for path in paths {
                            if !view.additional_directories.contains(&path) {
                                view.additional_directories.push(path);
                            }
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }
}

use gpui_kit::App;

impl Render for SessionSetupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (is_connected, can_add_dirs, can_sys_prompt) = {
            let chat = self.chat.read(cx);
            let caps = chat.thread.read(cx).capabilities();
            (
                chat.connection_status.is_connected(),
                caps.can_additional_directories,
                caps.can_system_prompt,
            )
        };

        let mut dirs_list = div().flex().flex_col().gap_1();
        if self.additional_directories.is_empty() {
            dirs_list = dirs_list.child(
                Label::new("No additional workspace roots configured.")
                    .id("setup-dirs-empty")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, dir) in self.additional_directories.iter().enumerate() {
                dirs_list = dirs_list.child(
                    div()
                        .id(("setup-dir-row", ix))
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(cx.theme().secondary)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            Label::new(dir.display().to_string())
                                .id(("setup-dir-path", ix))
                                .text_xs(),
                        )
                        .child(
                            Button::new(SharedString::from(format!("setup-dir-remove-{ix}")))
                                .xsmall()
                                .ghost()
                                .icon(Icon::new(IconName::Close))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if ix < this.additional_directories.len() {
                                        this.additional_directories.remove(ix);
                                        cx.notify();
                                    }
                                })),
                        ),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap_3()
            .size_full()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        Label::new("Additional Directories")
                                            .id("setup-dirs-heading")
                                            .text_sm(),
                                    )
                                    .when(is_connected && !can_add_dirs, |d| {
                                        d.child(
                                            Tag::secondary()
                                                .xsmall()
                                                .child("Not advertised by agent"),
                                        )
                                    }),
                            )
                            .child(
                                Button::new("setup-add-dir")
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(IconName::Plus))
                                    .label("Add folder")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.on_add_directory(cx);
                                    })),
                            ),
                    )
                    .child(dirs_list),
            )
            .child(Separator::horizontal())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Label::new("System Prompt (Append)")
                                    .id("setup-sysprompt-heading")
                                    .text_sm(),
                            )
                            .when(is_connected && !can_sys_prompt, |d| {
                                d.child(
                                    Tag::secondary()
                                        .xsmall()
                                        .child("Not advertised by agent"),
                                )
                            }),
                    )
                    .child(Textarea::new(&self.system_prompt_input)),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("setup-save")
                            .small()
                            .ghost()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let opts = this.build_options(cx);
                                this.chat.update(cx, |chat, cx| {
                                    chat.set_session_setup(opts, false, cx);
                                });
                                window.close_sheet(cx);
                            })),
                    )
                    .when(is_connected, |d| {
                        d.child(
                            Button::new("setup-save-new-session")
                                .small()
                                .primary()
                                .label("Save & Start New Session")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let opts = this.build_options(cx);
                                    this.chat.update(cx, |chat, cx| {
                                        chat.set_session_setup(opts, true, cx);
                                    });
                                    window.close_sheet(cx);
                                })),
                        )
                    }),
            )
    }
}

/// Open the ACP v2 Session Setup sheet (`additional_directories` & `system_prompt`).
pub(crate) fn open_session_setup_sheet(
    chat: Entity<ChatAI>,
    initial: SessionSetupOptions,
    window: &mut Window,
    cx: &mut Context<ChatAI>,
) {
    let view = cx.new(|cx| SessionSetupView::new(chat, initial, window, cx));
    window.open_sheet(cx, move |sheet, _window, _cx| {
        sheet
            .title("Session Context & System Prompt")
            .size(px(480.))
            .child(view.clone())
    });
}
