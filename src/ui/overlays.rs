//! Interactive overlay cards & drawers (Auth, Permissions, Elicitation, Plans, Message Queue, Debug Log).

use gpui_kit::{
    ClipboardItem, Context, Div, InteractiveElement as _, ParentElement as _, SharedString,
    Styled as _, Window,
    component::{
        ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, button::*,
        collapsible::Collapsible, h_flex, label::Label, scroll::ScrollableElement as _,
        text::TextView,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    services::agent::{
        AgentRequest, AuthMethodKindUi, ConnectionStatus, ElicitationDecision, ElicitationModeUi,
        PermissionDecision, PlanContentUi, PlanItemStatus, spawn_terminal_auth,
    },
    ui::elicitation::render_elicitation_questionnaire,
};

pub(crate) fn render_plan_bar(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Option<Div> {
    let scope = chat.active_transcript_scope();
    let root = chat.active_thread_entity().read(cx);
    let plans = chat.viewed_thread(root).plans();
    if plans.is_empty() {
        return None;
    }

    let expanded = chat.active_session().plan_expanded;
    let total_items: usize = plans
        .iter()
        .map(|p| match &p.content {
            PlanContentUi::Items(items) => items.len(),
            PlanContentUi::Markdown { .. } => 1,
        })
        .sum();
    let done_items: usize = plans
        .iter()
        .map(|p| match &p.content {
            PlanContentUi::Items(items) => items
                .iter()
                .filter(|i| i.status == PlanItemStatus::Completed)
                .count(),
            PlanContentUi::Markdown { .. } => 0,
        })
        .sum();

    let summary = if done_items > 0 {
        format!("Plan ({done_items}/{total_items} completed)")
    } else {
        format!(
            "Plan ({total_items} step{})",
            if total_items == 1 { "" } else { "s" }
        )
    };

    let header = h_flex()
        .justify_between()
        .items_center()
        .gap_2()
        .child(
            Label::new(summary)
                .id("plan-header-label")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        )
        .child(
            Button::new("plan-toggle")
                .xsmall()
                .outline()
                .cursor_pointer()
                .label(if expanded { "Hide" } else { "Show" })
                .on_click(cx.listener(|this, _, _, cx| {
                    let session = this.active_session_mut();
                    session.plan_expanded = !session.plan_expanded;
                    cx.notify();
                })),
        );

    let mut collapsible = Collapsible::new().open(expanded).child(header);
    if expanded {
        let mut body = div().pt_1().flex().flex_col().gap_1();
        for (p_ix, plan) in plans.iter().enumerate() {
            match &plan.content {
                PlanContentUi::Items(items) => {
                    for (item_ix, item) in items.iter().enumerate() {
                        let text_color = if item.status == PlanItemStatus::Completed {
                            cx.theme().muted_foreground
                        } else {
                            cx.theme().foreground
                        };
                        body = body.child(
                            div()
                                .id(SharedString::from(format!("plan-item-{p_ix}-{item_ix}")))
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Label::new(item.status.badge().to_string())
                                        .id(SharedString::from(format!(
                                            "plan-badge-{p_ix}-{item_ix}"
                                        )))
                                        .text_xs()
                                        .text_color(cx.theme().accent),
                                )
                                .child(
                                    Label::new(item.content.clone())
                                        .id(SharedString::from(format!(
                                            "plan-content-{p_ix}-{item_ix}"
                                        )))
                                        .text_xs()
                                        .text_color(text_color),
                                ),
                        );
                    }
                }
                PlanContentUi::Markdown { content, .. } => {
                    let md_id: SharedString = format!("plan-md-{scope}-{p_ix}").into();
                    body = body.child(TextView::markdown(md_id, content.clone()).selectable(true));
                }
            }
        }
        collapsible = collapsible.content(body);
    }

    Some(
        div()
            .mb_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .child(collapsible),
    )
}

pub(crate) fn render_message_queue_bar(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Option<Div> {
    let queue = &chat.active_session().message_queue;
    if queue.is_empty() {
        return None;
    }

    let mut rows = div().flex().flex_col().gap_1();
    for (ix, item) in queue.iter().enumerate() {
        let id = item.id;
        let preview: String = item.content.chars().take(120).collect();
        rows = rows.child(
            h_flex()
                .justify_between()
                .gap_2()
                .child(
                    Label::new(preview)
                        .id(("queue-item", ix))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .when(ix == 0, |d| {
                            d.child(
                                Button::new("queue-send-now")
                                    .xsmall()
                                    .outline()
                                    .cursor_pointer()
                                    .label("Send now")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.send_queued_now(cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new(SharedString::from(format!("queue-remove-{ix}")))
                                .xsmall()
                                .outline()
                                .cursor_pointer()
                                .label("Remove")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_queued_message(id, cx);
                                })),
                        ),
                ),
        );
    }

    let is_paused = queue.is_paused();
    let queue_len = queue.len();
    Some(
        div()
            .mb_2()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .flex()
            .flex_col()
            .gap_1()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        Label::new(if is_paused {
                            format!("Queued ({queue_len}, paused)")
                        } else {
                            format!("Queued ({queue_len})")
                        })
                        .id("queue-header")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        Button::new("queue-toggle-pause")
                            .xsmall()
                            .outline()
                            .cursor_pointer()
                            .label(if is_paused { "Resume" } else { "Pause" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_queue_paused(cx);
                            })),
                    ),
            )
            .child(rows),
    )
}

pub(crate) fn render_elicitation_card(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Option<Div> {
    let elicit = chat
        .active_thread_entity()
        .read(cx)
        .pending_elicitations()
        .first()?
        .clone();
    let req_id = elicit.request_id;

    let mut card = div()
        .mb_2()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().accent)
        .bg(cx.theme().popover)
        .flex()
        .flex_col()
        .gap_2();

    match &elicit.mode {
        ElicitationModeUi::Form {
            title,
            description,
            fields,
        } => {
            card = card
                .child(
                    Label::new(
                        title
                            .clone()
                            .unwrap_or_else(|| "Agent input requested".to_string()),
                    )
                    .id("elicit-title"),
                )
                .child(
                    Label::new(elicit.message.clone())
                        .id("elicit-message")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .when_some(description.clone(), |d, desc| {
                    d.child(
                        Label::new(desc)
                            .id("elicit-desc")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                });

            if let Some((active_id, state, _)) = &chat.active_session().active_elicitation
                && *active_id == req_id
            {
                card = card.child(render_elicitation_questionnaire(state, fields, cx));
            }

            let mut footer = h_flex().justify_end().gap_2();
            if fields.is_empty() {
                footer = footer.child(
                    Button::new(SharedString::from(format!("elicit-{req_id}-accept")))
                        .small()
                        .primary()
                        .cursor_pointer()
                        .label("Accept")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.respond_elicitation(
                                req_id,
                                ElicitationDecision::Accept(Vec::new()),
                                window,
                                cx,
                            );
                        })),
                );
            }
            footer = footer
                .child(
                    Button::new(SharedString::from(format!("elicit-{req_id}-decline")))
                        .small()
                        .outline()
                        .cursor_pointer()
                        .label("Decline")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.respond_elicitation(
                                req_id,
                                ElicitationDecision::Decline,
                                window,
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("elicit-{req_id}-cancel")))
                        .small()
                        .outline()
                        .cursor_pointer()
                        .label("Cancel")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.respond_elicitation(
                                req_id,
                                ElicitationDecision::Cancel,
                                window,
                                cx,
                            );
                        })),
                );
            card = card.child(footer);
        }
        ElicitationModeUi::Url { url, .. } => {
            let url_for_open = url.clone();
            card = card
                .child(Label::new("External action required").id("elicit-url-title"))
                .child(
                    Label::new(elicit.message.clone())
                        .id("elicit-url-msg")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    div()
                        .p_2()
                        .rounded_sm()
                        .bg(cx.theme().muted)
                        .child(Label::new(url.clone()).id("elicit-url-value").text_xs()),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .gap_2()
                        .child(
                            Button::new(SharedString::from(format!("elicit-{req_id}-open")))
                                .small()
                                .primary()
                                .cursor_pointer()
                                .label("Open URL")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.open_url(&url_for_open);
                                })),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "elicit-{req_id}-accept"
                                    )))
                                    .small()
                                    .outline()
                                    .cursor_pointer()
                                    .label("Done")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.respond_elicitation(
                                            req_id,
                                            ElicitationDecision::Accept(Vec::new()),
                                            window,
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "elicit-{req_id}-decline"
                                    )))
                                    .small()
                                    .outline()
                                    .cursor_pointer()
                                    .label("Decline")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.respond_elicitation(
                                            req_id,
                                            ElicitationDecision::Decline,
                                            window,
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "elicit-{req_id}-cancel"
                                    )))
                                    .small()
                                    .outline()
                                    .cursor_pointer()
                                    .label("Cancel")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.respond_elicitation(
                                            req_id,
                                            ElicitationDecision::Cancel,
                                            window,
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                );
        }
    }

    Some(card)
}

pub(crate) fn render_permission_bar(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Option<Div> {
    let perm = chat
        .active_thread_entity()
        .read(cx)
        .pending_permissions()
        .first()?
        .clone();
    let req_id = perm.request_id;

    let mut buttons = h_flex().gap_2().flex_wrap();
    for opt in perm.options {
        let opt_id = opt.option_id.clone();
        let btn_id: SharedString = format!("perm-{req_id}-{opt_id}").into();
        let btn = Button::new(btn_id)
            .small()
            .cursor_pointer()
            .label(opt.name)
            .map(|b| if opt.is_allow { b.primary() } else { b.outline() })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.respond_permission(req_id, PermissionDecision::Selected(opt_id.clone()), cx);
            }));
        buttons = buttons.child(btn);
    }

    buttons = buttons.child(
        Button::new(SharedString::from(format!("perm-{req_id}-cancel")))
            .small()
            .outline()
            .cursor_pointer()
            .label("Cancel")
            .on_click(cx.listener(move |this, _, _, cx| {
                this.respond_permission(req_id, PermissionDecision::Cancelled, cx);
            })),
    );

    Some(
        div()
            .mb_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().warning)
            .bg(cx.theme().popover)
            .flex()
            .flex_col()
            .gap_2()
            .child(Label::new(format!("Permission required: {}", perm.title)).id("perm-title"))
            .when_some(perm.description, |d, desc| {
                d.child(
                    Label::new(desc)
                        .id("perm-desc")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
            })
            .child(buttons),
    )
}

pub(crate) fn render_auth_card(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Option<Div> {
    let ConnectionStatus::AuthRequired {
        agent_name,
        methods,
        message,
        in_progress,
        ..
    } = &chat.active_connection().status
    else {
        return None;
    };

    let is_busy = in_progress.is_some();
    let mut method_list = div().flex().flex_col().gap_2();

    for (ix, method) in methods.iter().enumerate() {
        let method_id = method.method_id.clone();
        let method_name = method.name.clone();
        let desc = method.description.clone();

        let row = match &method.kind {
            AuthMethodKindUi::Agent => {
                let is_this_loading = in_progress.as_deref() == Some(method.name.as_str());
                let btn_id: SharedString = format!("auth-agent-{ix}").into();
                let req_method_id = method_id.clone();
                let req_method_name = method_name.clone();

                div()
                    .id(("auth-method", ix))
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary)
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        h_flex()
                            .justify_between()
                            .gap_2()
                            .child(Label::new(method_name).id(("auth-name", ix)).text_sm())
                            .child(
                                Button::new(btn_id)
                                    .primary()
                                    .small()
                                    .cursor_pointer()
                                    .loading(is_this_loading)
                                    .disabled(is_busy)
                                    .label(if is_this_loading {
                                        "Signing in..."
                                    } else {
                                        "Sign in"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let _ = this.active_connection().send(
                                            AgentRequest::Authenticate {
                                                method_id: req_method_id.clone(),
                                                method_name: req_method_name.clone(),
                                            },
                                        );
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when_some(desc, |d, text| {
                        d.child(
                            Label::new(text)
                                .id(("auth-desc", ix))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                    })
            }
            AuthMethodKindUi::Terminal {
                base_command,
                args,
                env,
                display_command,
            } => {
                let base = base_command.clone();
                let args = args.clone();
                let env = env.clone();
                let cmd_for_copy = display_command.clone();
                let cmd_display = display_command.clone();

                div()
                    .id(("auth-method", ix))
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary)
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(Label::new(method_name).id(("auth-name", ix)).text_sm())
                    .when_some(desc, |d, text| {
                        d.child(
                            Label::new(text)
                                .id(("auth-desc", ix))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        )
                    })
                    .child(
                        div()
                            .p_2()
                            .rounded_sm()
                            .bg(cx.theme().muted)
                            .child(Label::new(cmd_display).id(("auth-cmd", ix)).text_xs()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new(SharedString::from(format!("auth-term-run-{ix}")))
                                    .primary()
                                    .small()
                                    .cursor_pointer()
                                    .label("Run in Terminal")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let cwd = this.active_connection().cwd.clone();
                                        if let Err(err) =
                                            spawn_terminal_auth(&base, &args, &env, &cwd)
                                        {
                                            this.active_connection_mut().last_error =
                                                Some(format!("{err}"));
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("auth-term-copy-{ix}")))
                                    .outline()
                                    .small()
                                    .cursor_pointer()
                                    .label("Copy command")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            cmd_for_copy.clone(),
                                        ));
                                    })),
                            ),
                    )
            }
        };

        method_list = method_list.child(row);
    }

    Some(
        div()
            .mb_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().accent)
            .bg(cx.theme().popover)
            .flex()
            .flex_col()
            .gap_2()
            .child(Label::new(format!("Sign in to {agent_name}")).id("auth-card-title"))
            .when_some(message.clone(), |d, msg| {
                d.child(
                    Label::new(msg)
                        .id("auth-card-msg")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
            })
            .when(methods.is_empty(), |d| {
                d.child(
                    Label::new("Authenticate the agent in your environment, then click Retry.")
                        .id("auth-card-empty")
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
            })
            .child(method_list)
            .child(
                h_flex().justify_end().child(
                    Button::new("auth-retry-session")
                        .outline()
                        .small()
                        .cursor_pointer()
                        .disabled(is_busy)
                        .label("I've signed in — Retry")
                        .on_click(cx.listener(ChatAI::on_retry_session)),
                ),
            ),
    )
}

pub(crate) fn open_debug_log_sheet(chat: &ChatAI, window: &mut Window, cx: &mut Context<ChatAI>) {
    let debug_log = chat.active_connection().debug_log.clone();
    window.open_sheet(cx, move |sheet, _window, cx| {
        let entries: Vec<_> = debug_log.read(cx).entries().iter().rev().cloned().collect();
        let plain_text = debug_log.read(cx).format_plain_text();
        let clear_log = debug_log.clone();

        let mut list_body = div()
            .flex()
            .flex_col()
            .gap_1()
            .size_full()
            .overflow_y_scrollbar();

        if entries.is_empty() {
            list_body = list_body.child(
                Label::new("No ACP protocol events recorded yet.")
                    .id("debug-empty")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            for (ix, entry) in entries.into_iter().enumerate() {
                let ts = entry.timestamp.format("%H:%M:%S%.3f").to_string();
                list_body = list_body.child(
                    div()
                        .id(("debug-entry", ix))
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(cx.theme().secondary)
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .justify_between()
                                .gap_2()
                                .child(
                                    Label::new(format!(
                                        "[{}] {}",
                                        entry.direction.badge(),
                                        entry.kind
                                    ))
                                    .id(("debug-kind", ix))
                                    .text_xs(),
                                )
                                .child(
                                    Label::new(ts)
                                        .id(("debug-ts", ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                        )
                        .child(
                            Label::new(entry.summary)
                                .id(("debug-summary", ix))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        ),
                );
            }
        }

        sheet
            .title(format!("ACP Debug Log ({})", debug_log.read(cx).len()))
            .size(px(420.))
            .child(list_body)
            .footer(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("debug-log-copy")
                            .small()
                            .outline()
                            .cursor_pointer()
                            .label("Copy")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    plain_text.clone(),
                                ));
                            }),
                    )
                    .child(
                        Button::new("debug-log-clear")
                            .small()
                            .outline()
                            .cursor_pointer()
                            .label("Clear")
                            .on_click(move |_, _, cx| {
                                clear_log.update(cx, |log, cx| {
                                    log.clear();
                                    cx.notify();
                                });
                            }),
                    ),
            )
    });
}
