//! Slide-over sheet for configuring ACP v2 LLM Providers (`unstable_llm_providers`).
//!
//! Displays providers reported by `providers/list`, lets users update routing
//! (`providers/set` with protocol, base URL, and optional headers), and disable
//! non-required providers (`providers/disable`). Credentials/headers are sent
//! straight to the connected ACP agent and never persisted to disk.

use std::collections::BTreeMap;

use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, TestSupportExt as _, Window,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
        WindowExt as _,
        button::*,
        h_flex,
        input::{Input, InputState, Textarea, TextareaState},
        label::Label,
        separator::Separator,
        tag::Tag,
        v_flex,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    services::agent::{LlmProtocolUi, ProviderInfoUi, parse_env_lines},
};

struct ProvidersSheetView {
    chat: Entity<ChatAI>,
    editing_provider_id: Option<String>,
    selected_protocol: LlmProtocolUi,
    base_url_input: Entity<InputState>,
    headers_input: Entity<TextareaState>,
    validation_error: Option<String>,
}

impl ProvidersSheetView {
    fn new(chat: Entity<ChatAI>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let base_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://api.anthropic.com")
        });
        let headers_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 5)
                .soft_wrap(false)
                .placeholder("Optional headers (one KEY=VALUE per line, e.g. Authorization=Bearer sk-...)")
        });
        Self {
            chat,
            editing_provider_id: None,
            selected_protocol: LlmProtocolUi::Anthropic,
            base_url_input,
            headers_input,
            validation_error: None,
        }
    }

    fn start_editing(
        &mut self,
        provider: &ProviderInfoUi,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_provider_id = Some(provider.provider_id.clone());
        self.selected_protocol = provider
            .current
            .as_ref()
            .map(|c| c.api_type.clone())
            .or_else(|| provider.supported.first().cloned())
            .unwrap_or(LlmProtocolUi::Anthropic);
        let url = provider
            .current
            .as_ref()
            .map(|c| c.base_url.clone())
            .unwrap_or_default();
        self.base_url_input.update(cx, |input, cx| {
            input.set_value(&url, window, cx);
            input.focus(window, cx);
        });
        self.headers_input
            .update(cx, |ta, cx| ta.set_value("", window, cx));
        self.validation_error = None;
        cx.notify();
    }

    fn save_editing(&mut self, cx: &mut Context<Self>) {
        let Some(provider_id) = self.editing_provider_id.clone() else {
            return;
        };
        let base_url = self.base_url_input.read(cx).value().trim().to_string();
        if base_url.is_empty() {
            self.validation_error = Some("Base URL is required.".to_string());
            cx.notify();
            return;
        }
        let raw_headers = self.headers_input.read(cx).text().to_string();
        let headers: BTreeMap<String, String> = match parse_env_lines(&raw_headers) {
            Ok(map) => map,
            Err(err) => {
                self.validation_error = Some(format!("Invalid headers: {err}"));
                cx.notify();
                return;
            }
        };
        let api_type = self.selected_protocol.clone();
        self.chat.update(cx, |chat, cx| {
            chat.set_llm_provider(provider_id, api_type, base_url, headers, cx);
        });
        self.editing_provider_id = None;
        self.validation_error = None;
        cx.notify();
    }
}

impl Render for ProvidersSheetView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let providers = self.chat.read(cx).active_connection().providers.clone();
        let is_connected = self.chat.read(cx).active_connection().is_connected();

        let mut list = v_flex().gap_2().w_full();
        if providers.is_empty() {
            list = list.child(
                Label::new("No configurable LLM providers reported by this agent yet.")
                    .id("providers-empty-label")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, provider) in providers.iter().enumerate() {
                let is_editing =
                    self.editing_provider_id.as_deref() == Some(provider.provider_id.as_str());
                let provider_for_edit = provider.clone();
                let pid_for_disable = provider.provider_id.clone();
                let can_disable =
                    is_connected && !provider.required && provider.current.is_some();

                let status_tag = if provider.current.is_some() {
                    Tag::success().outline().xsmall().child("Enabled")
                } else {
                    Tag::secondary().outline().xsmall().child("Disabled")
                };

                let detail_text = match &provider.current {
                    Some(cur) => format!("{} · {}", cur.api_type.label(), cur.base_url),
                    None => {
                        let supported = provider
                            .supported
                            .iter()
                            .map(LlmProtocolUi::label)
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("Supported: {supported}")
                    }
                };

                let mut card = div()
                    .id(("provider-card", ix))
                    .test_support()
                    .p_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if is_editing {
                        cx.theme().accent
                    } else {
                        cx.theme().border
                    })
                    .bg(cx.theme().secondary)
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .min_w_0()
                                    .child(
                                        Label::new(provider.provider_id.clone())
                                            .id(("provider-id", ix))
                                            .text_sm()
                                            .font_semibold(),
                                    )
                                    .child(status_tag)
                                    .when(provider.required, |d| {
                                        d.child(Tag::info().outline().xsmall().child("Required"))
                                    }),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "provider-edit-{ix}"
                                        )))
                                        .xsmall()
                                        .outline()
                                        .cursor_pointer()
                                        .disabled(!is_connected)
                                        .label(if is_editing { "Editing" } else { "Configure" })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.start_editing(&provider_for_edit, window, cx);
                                        })),
                                    )
                                    .when(can_disable, |d| {
                                        d.child(
                                            Button::new(SharedString::from(format!(
                                                "provider-disable-{ix}"
                                            )))
                                            .xsmall()
                                            .danger()
                                            .cursor_pointer()
                                            .label("Disable")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.chat.update(cx, |chat, cx| {
                                                    chat.disable_llm_provider(
                                                        pid_for_disable.clone(),
                                                        cx,
                                                    );
                                                });
                                            })),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        Label::new(detail_text)
                            .id(("provider-detail", ix))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    );

                if is_editing {
                    let mut proto_row = h_flex().gap_1().flex_wrap().items_center();
                    let protocols = if provider.supported.is_empty() {
                        vec![LlmProtocolUi::Anthropic, LlmProtocolUi::OpenAi]
                    } else {
                        provider.supported.clone()
                    };
                    for (p_ix, proto) in protocols.into_iter().enumerate() {
                        let active = self.selected_protocol == proto;
                        let label = proto.label().to_string();
                        let btn = Button::new(SharedString::from(format!(
                            "provider-proto-{ix}-{p_ix}"
                        )))
                        .xsmall()
                        .cursor_pointer()
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_protocol = proto.clone();
                            cx.notify();
                        }));
                        proto_row = proto_row.child(if active { btn.primary() } else { btn.outline() });
                    }

                    card = card
                        .child(Separator::horizontal())
                        .child(
                            v_flex()
                                .gap_1p5()
                                .child(
                                    Label::new("Protocol")
                                        .id(("provider-proto-heading", ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(proto_row)
                                .child(
                                    Label::new("Base URL")
                                        .id(("provider-url-heading", ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(Input::new(&self.base_url_input).small())
                                .child(
                                    Label::new("Headers (sent live to agent, never saved to disk)")
                                        .id(("provider-headers-heading", ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(Textarea::new(&self.headers_input))
                                .when_some(self.validation_error.clone(), |d, err| {
                                    d.child(
                                        Label::new(err)
                                            .id(("provider-validation-err", ix))
                                            .text_xs()
                                            .text_color(cx.theme().danger),
                                    )
                                })
                                .child(
                                    h_flex()
                                        .justify_end()
                                        .gap_1p5()
                                        .pt_1()
                                        .child(
                                            Button::new("provider-cancel-edit")
                                                .xsmall()
                                                .outline()
                                                .cursor_pointer()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.editing_provider_id = None;
                                                    this.validation_error = None;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("provider-save-edit")
                                                .xsmall()
                                                .primary()
                                                .cursor_pointer()
                                                .label("Apply to Agent")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.save_editing(cx);
                                                })),
                                        ),
                                ),
                        );
                }

                list = list.child(card);
            }
        }

        v_flex()
            .id("providers-sheet")
            .test_support()
            .gap_3()
            .w_full()
            .child(
                Label::new(
                    "Configure live LLM routing endpoints advertised by this ACP v2 agent.",
                )
                .id("providers-sheet-desc")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
            )
            .child(list)
    }
}

/// Open the slide-over LLM Providers sheet for the active ACP connection.
pub(crate) fn open_providers_sheet(
    chat: Entity<ChatAI>,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| ProvidersSheetView::new(chat.clone(), window, cx));
    window.open_sheet(cx, move |sheet, _window, _cx| {
        let chat_for_refresh = chat.clone();
        sheet
            .title("LLM Providers")
            .size(px(480.))
            .child(view.clone())
            .footer(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        Button::new("providers-refresh-btn")
                            .small()
                            .outline()
                            .cursor_pointer()
                            .icon(Icon::new(IconName::RefreshCw))
                            .label("Refresh")
                            .on_click(move |_, _, cx| {
                                chat_for_refresh.update(cx, |this, cx| {
                                    this.refresh_llm_providers(cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("providers-close-btn")
                            .small()
                            .outline()
                            .cursor_pointer()
                            .label("Close")
                            .on_click(|_, window, cx| {
                                window.close_sheet(cx);
                            }),
                    ),
            )
    });
}
