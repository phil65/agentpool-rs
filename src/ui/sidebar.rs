//! Collapsible ACP v2 sessions sidebar (`session/list`, `session/resume`, `session/fork`,
//! `session/set_title`, `session/archive`/`unarchive`, `session/delete`).

use gpui_kit::{
    Context, Div, InteractiveElement as _, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
        button::*, h_flex, input::Input, label::Label, scroll::ScrollableElement as _,
        separator::Separator, tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{chat::ChatAI, thread::format_relative_time};

pub(crate) fn render_sessions_sidebar(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Stateful<Div> {
    let is_connected = chat.connection_status.is_connected();
    let active_sid = chat.connection_status.active_session_id().map(str::to_string);
    let caps = chat.thread.read(cx).capabilities().clone();
    let sessions = chat.session_list.sessions().to_vec();
    let filter_cwd = chat.session_list.filter_cwd();
    let show_archived = chat.session_list.show_archived();
    let is_loading = chat.session_list.is_loading();
    let has_more = chat.session_list.has_more();
    let renaming_sid = chat.renaming_session_id.clone();

    let header = div()
        .px_2()
        .py_2()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            h_flex()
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
                        .when(caps.can_archive_session, |d| {
                            d.child(
                                Button::new("sidebar-toggle-archived")
                                    .xsmall()
                                    .map(|b| if show_archived { b.primary() } else { b.ghost() })
                                    .disabled(!is_connected)
                                    .label("Archived")
                                    .tooltip("Include archived sessions")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_show_archived_sessions(cx);
                                    })),
                            )
                        })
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
            let is_renaming = renaming_sid.as_deref() == Some(session.session_id.as_str());
            let is_archived = session.archived;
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
            let fork_sid = session.session_id.clone();
            let rename_sid = session.session_id.clone();
            let rename_initial = title.clone();
            let archive_sid = session.session_id.clone();
            let delete_sid = session.session_id.clone();

            let mut row = div()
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
                .flex_col()
                .gap_1();

            if is_renaming {
                row = row.child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(div().flex_grow(1.0).child(Input::new(&chat.rename_session_input)))
                        .child(
                            Button::new(SharedString::from(format!("session-rename-save-{ix}")))
                                .xsmall()
                                .primary()
                                .label("Save")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.commit_rename_session(window, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("session-rename-cancel-{ix}")))
                                .xsmall()
                                .ghost()
                                .icon(Icon::new(IconName::Close))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_rename_session(cx);
                                })),
                        ),
                );
            } else {
                let mut actions = h_flex().items_center().gap_0p5().flex_shrink_0();
                if caps.can_fork_session {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("session-fork-{ix}")))
                            .xsmall()
                            .ghost()
                            .label("Fork")
                            .tooltip("Fork session")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.fork_session(fork_sid.clone(), cx);
                            })),
                    );
                }
                if caps.can_set_title {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("session-rename-{ix}")))
                            .xsmall()
                            .ghost()
                            .label("Rename")
                            .tooltip("Rename session")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.start_rename_session(
                                    rename_sid.clone(),
                                    &rename_initial,
                                    window,
                                    cx,
                                );
                            })),
                    );
                }
                if caps.can_archive_session {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("session-archive-{ix}")))
                            .xsmall()
                            .ghost()
                            .label(if is_archived { "Restore" } else { "Archive" })
                            .tooltip(if is_archived {
                                "Unarchive session"
                            } else {
                                "Archive session"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if is_archived {
                                    this.unarchive_session(archive_sid.clone(), cx);
                                } else {
                                    this.archive_session(archive_sid.clone(), cx);
                                }
                            })),
                    );
                }
                if caps.can_delete_session {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("session-delete-{ix}")))
                            .xsmall()
                            .ghost()
                            .icon(Icon::new(IconName::Delete))
                            .tooltip("Delete session")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.delete_session(delete_sid.clone(), cx);
                            })),
                    );
                }

                let has_extra_actions =
                    caps.can_fork_session || caps.can_set_title || caps.can_archive_session;

                if has_extra_actions {
                    row = row
                        .child(
                            div()
                                .id(("session-select", ix))
                                .w_full()
                                .cursor_pointer()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.resume_session(resume_target.clone(), cx);
                                }))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            Label::new(title)
                                                .id(("session-title", ix))
                                                .text_xs(),
                                        )
                                        .when(is_archived, |d| {
                                            d.child(
                                                Tag::secondary()
                                                    .outline()
                                                    .xsmall()
                                                    .child("Archived"),
                                            )
                                        }),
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
                        .child(actions);
                } else {
                    row = row.child(
                        h_flex()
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
                            .child(actions),
                    );
                }
            }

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
        .w(px(250.0))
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
