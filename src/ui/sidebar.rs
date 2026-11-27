//! Collapsible ACP v2 sessions sidebar (`session/list`, `session/resume`, `session/delete`).

use gpui_kit::{
    Context, Div, InteractiveElement as _, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
        button::*, h_flex, label::Label, scroll::ScrollableElement as _, separator::Separator,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{chat::ChatAI, thread::format_relative_time};

pub(crate) fn render_sessions_sidebar(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Stateful<Div> {
    let is_connected = chat.connection_status.is_connected();
    let active_sid = chat.connection_status.active_session_id().map(str::to_string);
    let can_delete = chat.thread.read(cx).capabilities().can_delete_session;
    let sessions = chat.session_list.sessions().to_vec();
    let filter_cwd = chat.session_list.filter_cwd();
    let is_loading = chat.session_list.is_loading();
    let has_more = chat.session_list.has_more();

    let header = h_flex()
        .px_2()
        .py_2()
        .justify_between()
        .items_center()
        .gap_1()
        .child(Label::new("Sessions").id("sidebar-title").text_sm())
        .child(
            h_flex()
                .gap_1()
                .items_center()
                .child(
                    Button::new("sidebar-filter-cwd")
                        .xsmall()
                        .ghost()
                        .disabled(!is_connected)
                        .label(if filter_cwd { "This dir" } else { "All dirs" })
                        .tooltip("Toggle working-directory filter for session/list")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_session_cwd_filter(cx);
                        })),
                )
                .child(
                    Button::new("sidebar-refresh-sessions")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(IconName::RefreshCw))
                        .loading(is_loading)
                        .disabled(!is_connected)
                        .tooltip("Refresh session list")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_sessions(cx);
                        })),
                )
                .child(
                    Button::new("sidebar-new-session")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(IconName::Plus))
                        .disabled(!is_connected)
                        .tooltip("New ACP session")
                        .on_click(cx.listener(ChatAI::new_session)),
                ),
        );

    let mut list_body = div()
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .flex_grow(1.0)
        .overflow_y_scrollbar();

    if !is_connected {
        list_body = list_body.child(
            Label::new("Connect to an ACP v2 agent to browse sessions.")
                .id("sidebar-offline")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        );
    } else if sessions.is_empty() {
        list_body = list_body.child(
            Label::new(if is_loading {
                "Loading sessions..."
            } else {
                "No saved sessions yet."
            })
            .id("sidebar-empty")
            .text_xs()
            .text_color(cx.theme().muted_foreground),
        );
    } else {
        for (ix, session) in sessions.into_iter().enumerate() {
            let is_active = active_sid.as_deref() == Some(session.session_id.as_str());
            let title = session.display_title();
            let rel_time = format_relative_time(session.updated_at.as_deref());
            let dir_hint = (!filter_cwd).then(|| {
                session
                    .cwd
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| session.cwd.display().to_string())
            });
            let subtitle = match (rel_time, dir_hint) {
                (Some(t), Some(d)) => Some(format!("{t} · {d}")),
                (Some(t), None) => Some(t),
                (None, Some(d)) => Some(d),
                (None, None) => None,
            };

            let resume_target = session.clone();
            let delete_sid = session.session_id.clone();

            let row = div()
                .id(("session-row", ix))
                .px_2()
                .py_1p5()
                .rounded_md()
                .border_1()
                .border_color(if is_active {
                    cx.theme().accent
                } else {
                    cx.theme().transparent
                })
                .bg(if is_active {
                    cx.theme().list_active
                } else {
                    cx.theme().transparent
                })
                .hover(|s| s.bg(cx.theme().list_hover))
                .flex()
                .items_center()
                .justify_between()
                .gap_1()
                .child(
                    div()
                        .id(("session-select", ix))
                        .flex_grow(1.0)
                        .min_w_0()
                        .cursor_pointer()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.resume_session(resume_target.clone(), cx);
                        }))
                        .child(
                            Label::new(title)
                                .id(("session-title", ix))
                                .text_xs(),
                        )
                        .when_some(subtitle, |d, sub| {
                            d.child(
                                Label::new(sub)
                                    .id(("session-meta", ix))
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground),
                            )
                        }),
                )
                .when(can_delete, |d| {
                    d.child(
                        Button::new(SharedString::from(format!("session-delete-{ix}")))
                            .xsmall()
                            .ghost()
                            .icon(Icon::new(IconName::Delete))
                            .tooltip("Delete session")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.delete_session(delete_sid.clone(), cx);
                            })),
                    )
                });

            list_body = list_body.child(row);
        }

        if has_more {
            list_body = list_body.child(
                div().pt_1().child(
                    Button::new("sidebar-load-more")
                        .xsmall()
                        .ghost()
                        .w_full()
                        .loading(is_loading)
                        .label("Load more sessions")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.load_more_sessions(cx);
                        })),
                ),
            );
        }
    }

    div()
        .id("sessions-sidebar")
        .w(px(240.0))
        .flex_shrink_0()
        .h_full()
        .v_flex()
        .border_r_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().sidebar)
        .child(header)
        .child(Separator::horizontal())
        .child(list_body)
}
