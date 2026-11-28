//! Session setup sheet for ACP v2 `additional_directories`, `system_prompt`, and `mcp_servers`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    PathPromptOptions, Render, SharedString, Styled as _, Window,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _,
        alert::Alert,
        button::*,
        h_flex,
        input::{Input, InputState, Textarea, TextareaState},
        label::Label,
        separator::Separator,
        switch::Switch,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    services::agent::{McpServerConfig, SessionSetupOptions, format_args_line, parse_args_line},
    settings::McpServerPreset,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpAddMode {
    Stdio,
    Http,
    Acp,
}

struct SessionSetupView {
    chat: Entity<ChatAI>,
    additional_directories: Vec<PathBuf>,
    system_prompt_input: Entity<TextareaState>,
    mcp_presets: Vec<McpServerPreset>,
    mcp_mode: McpAddMode,
    mcp_name_input: Entity<InputState>,
    mcp_command_or_url_input: Entity<InputState>,
    mcp_args_input: Entity<InputState>,
    mcp_error: Option<String>,
}

impl SessionSetupView {
    fn new(
        chat: Entity<ChatAI>,
        initial: SessionSetupOptions,
        mut initial_presets: Vec<McpServerPreset>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        for server in initial.mcp_servers {
            if !initial_presets.iter().any(|p| p.name() == server.name()) {
                initial_presets.push(McpServerPreset::enabled(server));
            }
        }
        let initial_prompt = initial.system_prompt.unwrap_or_default();
        let system_prompt_input = cx.new(|cx| {
            let mut s = TextareaState::new(window, cx)
                .auto_grow(3, 6)
                .soft_wrap(true)
                .placeholder(
                    "Optional instructions appended to the agent's system prompt (when session.systemPrompt is supported)",
                );
            if !initial_prompt.is_empty() {
                s.set_value(&initial_prompt, window, cx);
            }
            s
        });
        let mcp_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Server name (e.g. filesystem)"));
        let mcp_command_or_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Command (e.g. npx) or https://... URL")
        });
        let mcp_args_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Stdio args (e.g. -y @modelcontextprotocol/server-filesystem .)")
        });

        Self {
            chat,
            additional_directories: initial.additional_directories,
            system_prompt_input,
            mcp_presets: initial_presets,
            mcp_mode: McpAddMode::Stdio,
            mcp_name_input,
            mcp_command_or_url_input,
            mcp_args_input,
            mcp_error: None,
        }
    }

    fn build_options(&self, cx: &App) -> (SessionSetupOptions, Vec<McpServerPreset>) {
        let raw_prompt = self.system_prompt_input.read(cx).text().to_string();
        let system_prompt = (!raw_prompt.trim().is_empty()).then_some(raw_prompt);
        let enabled_servers = self
            .mcp_presets
            .iter()
            .filter(|preset| preset.enabled)
            .map(|preset| preset.server.clone())
            .collect();
        (
            SessionSetupOptions {
                additional_directories: self.additional_directories.clone(),
                system_prompt,
                mcp_servers: enabled_servers,
            },
            self.mcp_presets.clone(),
        )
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

    fn add_mcp_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.mcp_name_input.read(cx).value().trim().to_string();
        let target = self
            .mcp_command_or_url_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let args_raw = self.mcp_args_input.read(cx).value().to_string();

        if name.is_empty() {
            self.mcp_error = Some("Enter a name for the MCP server.".to_string());
            cx.notify();
            return;
        }
        if target.is_empty() {
            self.mcp_error = Some(match self.mcp_mode {
                McpAddMode::Stdio | McpAddMode::Acp => {
                    "Enter a stdio executable/command.".to_string()
                }
                McpAddMode::Http => "Enter an HTTP MCP server URL.".to_string(),
            });
            cx.notify();
            return;
        }

        let server = match self.mcp_mode {
            McpAddMode::Stdio => McpServerConfig::Stdio {
                name: name.clone(),
                command: PathBuf::from(target),
                args: parse_args_line(&args_raw),
                env: BTreeMap::new(),
            },
            McpAddMode::Http => McpServerConfig::Http {
                name: name.clone(),
                url: target,
                headers: BTreeMap::new(),
            },
            McpAddMode::Acp => McpServerConfig::Acp {
                name: name.clone(),
                command: PathBuf::from(target),
                args: parse_args_line(&args_raw),
                env: BTreeMap::new(),
            },
        };

        self.mcp_presets.retain(|p| p.name() != name);
        self.mcp_presets.push(McpServerPreset::enabled(server));
        self.mcp_error = None;
        self.mcp_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.mcp_command_or_url_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.mcp_args_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }
}

impl Render for SessionSetupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (is_connected, can_add_dirs, can_sys_prompt, can_mcp_stdio, can_mcp_http, can_mcp_acp) = {
            let chat = self.chat.read(cx);
            let caps = chat.capabilities();
            (
                chat.active_connection().is_connected(),
                caps.can_additional_directories,
                caps.can_system_prompt,
                caps.can_mcp_stdio,
                caps.can_mcp_http,
                caps.can_mcp_acp,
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
                                .cursor_pointer()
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

        let mut mcp_list = div().flex().flex_col().gap_1();
        if self.mcp_presets.is_empty() {
            mcp_list = mcp_list.child(
                Label::new("No client-side MCP server presets saved.")
                    .id("setup-mcp-empty")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, preset) in self.mcp_presets.iter().enumerate() {
                let server = &preset.server;
                let enabled = preset.enabled;
                let (kind_tag, is_acp, summary) = match server {
                    McpServerConfig::Stdio { command, args, .. } => {
                        let cmd = if args.is_empty() {
                            command.display().to_string()
                        } else {
                            format!("{} {}", command.display(), format_args_line(args))
                        };
                        ("stdio", false, cmd)
                    }
                    McpServerConfig::Http { url, .. } => ("http", false, url.clone()),
                    McpServerConfig::Acp { command, args, .. } => {
                        let cmd = if args.is_empty() {
                            command.display().to_string()
                        } else {
                            format!("{} {}", command.display(), format_args_line(args))
                        };
                        ("acp", true, cmd)
                    }
                };
                mcp_list = mcp_list.child(
                    div()
                        .id(("setup-mcp-row", ix))
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(cx.theme().secondary)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_grow(1.0)
                                .min_w_0()
                                .when(!enabled, |d| d.opacity(0.6))
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            Label::new(server.name().to_string())
                                                .id(("setup-mcp-name", ix))
                                                .text_xs(),
                                        )
                                        .child(if is_acp {
                                            Tag::info().outline().xsmall().child(kind_tag)
                                        } else {
                                            Tag::secondary().xsmall().child(kind_tag)
                                        })
                                        .when(!enabled, |d| {
                                            d.child(Tag::secondary().xsmall().child("off"))
                                        }),
                                )
                                .child(
                                    Label::new(summary)
                                        .id(("setup-mcp-detail", ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    Switch::new(SharedString::from(format!(
                                        "setup-mcp-toggle-{ix}"
                                    )))
                                    .xsmall()
                                    .checked(enabled)
                                    .on_click(cx.listener(move |this, checked, _, cx| {
                                        if let Some(p) = this.mcp_presets.get_mut(ix) {
                                            p.enabled = *checked;
                                            cx.notify();
                                        }
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "setup-mcp-remove-{ix}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::Close))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if ix < this.mcp_presets.len() {
                                            this.mcp_presets.remove(ix);
                                            cx.notify();
                                        }
                                    })),
                                ),
                        ),
                );
            }
        }

        let mcp_mode = self.mcp_mode;
        let mcp_section = div()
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
                            .child(Label::new("MCP Servers").id("setup-mcp-heading").text_sm())
                            .when(
                                is_connected && !can_mcp_stdio && !can_mcp_http && !can_mcp_acp,
                                |d| {
                                    d.child(
                                        Tag::secondary()
                                            .xsmall()
                                            .child("Not advertised by agent"),
                                    )
                                },
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("setup-mcp-mode-stdio")
                                    .xsmall()
                                    .cursor_pointer()
                                    .map(|b| {
                                        if mcp_mode == McpAddMode::Stdio {
                                            b.primary()
                                        } else {
                                            b.outline()
                                        }
                                    })
                                    .label("Stdio")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mcp_mode = McpAddMode::Stdio;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("setup-mcp-mode-http")
                                    .xsmall()
                                    .cursor_pointer()
                                    .map(|b| {
                                        if mcp_mode == McpAddMode::Http {
                                            b.primary()
                                        } else {
                                            b.outline()
                                        }
                                    })
                                    .label("HTTP")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mcp_mode = McpAddMode::Http;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("setup-mcp-mode-acp")
                                    .xsmall()
                                    .cursor_pointer()
                                    .map(|b| {
                                        if mcp_mode == McpAddMode::Acp {
                                            b.primary()
                                        } else {
                                            b.outline()
                                        }
                                    })
                                    .label("ACP tunnel")
                                    .tooltip("Host stdio MCP server locally and tunnel via mcp/message")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mcp_mode = McpAddMode::Acp;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(mcp_list)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(Input::new(&self.mcp_name_input))
                    .child(Input::new(&self.mcp_command_or_url_input))
                    .when(mcp_mode != McpAddMode::Http, |d| {
                        d.child(Input::new(&self.mcp_args_input))
                    })
                    .when_some(self.mcp_error.clone(), |d, err| {
                        d.child(Alert::error("setup-mcp-error", err))
                    })
                    .child(
                        h_flex().justify_end().child(
                            Button::new("setup-mcp-add")
                                .xsmall()
                                .outline()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::Plus))
                                .label("Add MCP server")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_mcp_server(window, cx);
                                })),
                        ),
                    ),
            );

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
                                    .outline()
                                    .cursor_pointer()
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
            .child(Separator::horizontal())
            .child(mcp_section)
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("setup-save")
                            .small()
                            .outline()
                            .cursor_pointer()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let (opts, presets) = this.build_options(cx);
                                this.chat.update(cx, |chat, cx| {
                                    chat.set_session_setup(opts, presets, false, cx);
                                });
                                window.close_sheet(cx);
                            })),
                    )
                    .when(is_connected, |d| {
                        d.child(
                            Button::new("setup-save-new-session")
                                .small()
                                .primary()
                                .cursor_pointer()
                                .label("Save & Start New Session")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let (opts, presets) = this.build_options(cx);
                                    this.chat.update(cx, |chat, cx| {
                                        chat.set_session_setup(opts, presets, true, cx);
                                    });
                                    window.close_sheet(cx);
                                })),
                        )
                    }),
            )
    }
}

/// Open the ACP v2 Session Setup sheet (`additional_directories`, `system_prompt`, & `mcp_servers`).
pub(crate) fn open_session_setup_sheet(
    chat: Entity<ChatAI>,
    initial: SessionSetupOptions,
    initial_presets: Vec<McpServerPreset>,
    window: &mut Window,
    cx: &mut Context<ChatAI>,
) {
    let view = cx.new(|cx| SessionSetupView::new(chat, initial, initial_presets, window, cx));
    window.open_sheet(cx, move |sheet, _window, _cx| {
        sheet
            .title("Session Context & MCP Servers")
            .size(px(520.))
            .child(view.clone())
    });
}
