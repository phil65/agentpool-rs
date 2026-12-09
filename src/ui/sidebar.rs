//! Collapsible ACP v2 sessions sidebar (`session/list`, `session/resume`, `session/fork`,
//! `session/set_title`, `session/archive`/`unarchive`, `session/close`, `session/delete`,
//! live multi-session status/unread indicators, and expandable subagent tree).

use std::collections::HashSet;

use gpui_kit::{
    Anchor, Context, Div, InteractiveElement as _, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, TestSupportExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
        button::*,
        h_flex,
        input::Input,
        label::Label,
        menu::{DropdownMenu as _, PopupMenuItem},
        scroll::ScrollableElement as _,
        separator::Separator,
        spinner::Spinner,
        tag::Tag,
        tooltip::Tooltip,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use agentpool_core::{
    services::agent::{SessionStatusUi, SessionSummary},
    settings::SessionGrouping,
    thread::{
        AcpThread, ExportFormat, filter_sessions, format_relative_time, group_sessions_by_directory,
    },
};

use crate::chat::ChatAI;

struct SubagentTreeRow {
    session_id: String,
    title: String,
    depth: usize,
    has_children: bool,
    is_expanded: bool,
    is_running: bool,
    requires_action: bool,
    can_cancel: bool,
    entry_count: usize,
}

fn collect_subagent_rows(
    parent: &AcpThread,
    depth: usize,
    collapsed: &HashSet<String>,
    out: &mut Vec<SubagentTreeRow>,
) {
    for (sid, child) in parent.ordered_subagents() {
        let has_children = !child.subagent_order().is_empty();
        let is_expanded = !collapsed.contains(sid);
        out.push(SubagentTreeRow {
            session_id: sid.to_string(),
            title: child.subagent_display_title(),
            depth,
            has_children,
            is_expanded,
            is_running: child.is_running(),
            requires_action: child.requires_action(),
            can_cancel: child.can_cancel(),
            entry_count: child.entries().len(),
        });
        if has_children && is_expanded {
            collect_subagent_rows(child, depth + 1, collapsed, out);
        }
    }
}

pub(crate) fn render_sessions_sidebar(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Stateful<Div> {
    let conn = chat.active_connection();
    let active_conn_id = chat.active_connection_id;
    let total_connections = chat.connections.len();
    let is_connected = conn.is_connected();
    let active_sid = conn.active_session_id.clone();
    let viewed_subagent_id = conn.active_session().viewed_subagent_id.clone();
    let caps = conn.capabilities.clone();
    let open_session_count = conn.open_sessions.len();
    let sessions = conn.session_list.sessions().to_vec();
    let group_by_dir = chat.session_grouping() == SessionGrouping::ByDirectory;
    let collapsed_dirs = conn.collapsed_dir_groups.clone();
    let show_archived = conn.session_list.show_archived();
    let is_loading = conn.session_list.is_loading();
    let has_more = conn.session_list.has_more();
    let renaming_sid = chat.renaming_session_id.clone();
    let chat_entity = cx.entity().clone();

    // Multi-connection Agents switcher strip
    let mut connections_section = div().px_2().py_1p5().flex().flex_col().gap_1().child(
        h_flex()
            .justify_between()
            .items_center()
            .gap_1()
            .child(Label::new("Agents").id("sidebar-agents-title").text_xs())
            .child(
                Button::new("sidebar-new-connection")
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::Plus))
                    .tooltip("New parallel agent connection")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.new_connection(window, cx);
                    })),
            ),
    );

    for (conn_ix, c) in chat.connections.iter().enumerate() {
        let c_id = c.id;
        let is_active_conn = c_id == active_conn_id;
        let c_connected = c.is_connected();
        let c_connecting = c.is_connecting();
        let c_running = c.is_any_running(cx);
        let c_attention = c.any_needs_attention(cx);
        let c_unread = !is_active_conn && c.has_any_unread();
        let display_name = c.display_name();
        let cwd_short = c.cwd_basename();
        let dot_color = if c_attention {
            cx.theme().warning
        } else if c_connected {
            cx.theme().success
        } else if c_connecting {
            cx.theme().info
        } else {
            cx.theme().muted_foreground
        };

        let mut row = div()
            .id(("connection-row", conn_ix))
            .px_1p5()
            .py_1()
            .rounded_sm()
            .flex()
            .items_center()
            .justify_between()
            .gap_1()
            .when(is_active_conn, |d| d.bg(cx.theme().secondary))
            .child(
                div()
                    .id(("connection-select", conn_ix))
                    .test_support()
                    .flex_grow(1.0)
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.switch_connection(c_id, cx);
                    }))
                    .child(
                        div()
                            .size(px(7.))
                            .rounded_full()
                            .bg(dot_color)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .flex_grow(1.0)
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                Label::new(display_name)
                                    .id(("connection-name", conn_ix))
                                    .text_xs(),
                            )
                            .when(total_connections > 1, |d| {
                                d.child(
                                    Label::new(cwd_short)
                                        .id(("connection-cwd", conn_ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                )
                            }),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .when(c_running, |d| {
                        d.child(Spinner::new().xsmall().color(cx.theme().info))
                    })
                    .when(c_attention, |d| {
                        d.child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .text_color(cx.theme().warning),
                        )
                    })
                    .when(c_unread, |d| {
                        d.child(
                            div()
                                .id(("connection-unread", conn_ix))
                                .test_support()
                                .child(Tag::info().xsmall().child("New")),
                        )
                    }),
            );

        if total_connections > 1 {
            row = row.child(
                Button::new(SharedString::from(format!("connection-close-{conn_ix}")))
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::Close))
                    .tooltip("Close agent connection")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.close_connection(c_id, cx);
                    })),
            );
        }

        connections_section = connections_section.child(row);
    }

    let filter_query = chat.sidebar_search_input.read(cx).value().to_string();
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
                            Button::new("sidebar-toggle-grouping")
                                .xsmall()
                                .cursor_pointer()
                                .map(|b| {
                                    if group_by_dir {
                                        b.primary()
                                    } else {
                                        b.outline()
                                    }
                                })
                                .icon(Icon::new(if group_by_dir {
                                    IconName::FolderOpen
                                } else {
                                    IconName::Folder
                                }))
                                .tooltip(if group_by_dir {
                                    "Grouped by directory (click for flat list)"
                                } else {
                                    "Flat list (click to group by directory)"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_session_grouping(cx);
                                })),
                        )
                        .when(caps.can_archive_session, |d| {
                            d.child(
                                Button::new("sidebar-toggle-archived")
                                    .xsmall()
                                    .cursor_pointer()
                                    .map(|b| {
                                        if show_archived {
                                            b.primary()
                                        } else {
                                            b.outline()
                                        }
                                    })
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
                                .cursor_pointer()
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
                                .cursor_pointer()
                                .icon(Icon::new(IconName::Plus))
                                .disabled(!is_connected)
                                .tooltip("New ACP session")
                                .on_click(cx.listener(ChatAI::new_session)),
                        ),
                ),
        )
        .when(
            is_connected && (!sessions.is_empty() || !filter_query.is_empty()),
            |d| {
                d.child(
                    div()
                        .id("sidebar-session-filter")
                        .test_support()
                        .pt_1()
                        .child(
                            Input::new(&chat.sidebar_search_input)
                                .small()
                                .cleanable(true),
                        ),
                )
            },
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
        let filtered: Vec<_> = filter_sessions(&sessions, &filter_query)
            .into_iter()
            .cloned()
            .collect();
        if filtered.is_empty() {
            list_body = list_body.child(
                Label::new("No sessions match your filter.")
                    .id("sidebar-filter-empty")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        } else {
            let mut global_sub_ix: usize = 0;

            let (pinned_sessions, unpinned_sessions): (Vec<_>, Vec<_>) = filtered
                .into_iter()
                .partition(|s| chat.is_session_pinned(&s.session_id));

            enum SidebarListItem<'a> {
                PinnedHeading,
                RecentDividerAndHeading,
                DividerOnly,
                DirHeader {
                    g_ix: usize,
                    cwd: std::path::PathBuf,
                    label: String,
                    count: usize,
                    is_collapsed: bool,
                },
                Session {
                    ix: usize,
                    session: &'a SessionSummary,
                    is_pinned: bool,
                    show_dir_hint: bool,
                    indented: bool,
                },
            }

            let mut items: Vec<SidebarListItem<'_>> = Vec::new();
            let mut next_ix: usize = 0;

            if !pinned_sessions.is_empty() {
                items.push(SidebarListItem::PinnedHeading);
                for s in &pinned_sessions {
                    items.push(SidebarListItem::Session {
                        ix: next_ix,
                        session: s,
                        is_pinned: true,
                        show_dir_hint: true,
                        indented: false,
                    });
                    next_ix += 1;
                }
            }

            if !unpinned_sessions.is_empty() {
                if group_by_dir {
                    if !pinned_sessions.is_empty() {
                        items.push(SidebarListItem::DividerOnly);
                    }
                    let unpinned_refs: Vec<&SessionSummary> = unpinned_sessions.iter().collect();
                    for (g_ix, group) in group_sessions_by_directory(&unpinned_refs)
                        .into_iter()
                        .enumerate()
                    {
                        let is_collapsed = collapsed_dirs.contains(&group.cwd);
                        items.push(SidebarListItem::DirHeader {
                            g_ix,
                            cwd: group.cwd,
                            label: group.label,
                            count: group.sessions.len(),
                            is_collapsed,
                        });
                        if !is_collapsed {
                            for s in group.sessions {
                                items.push(SidebarListItem::Session {
                                    ix: next_ix,
                                    session: s,
                                    is_pinned: false,
                                    show_dir_hint: false,
                                    indented: true,
                                });
                                next_ix += 1;
                            }
                        }
                    }
                } else {
                    if !pinned_sessions.is_empty() {
                        items.push(SidebarListItem::RecentDividerAndHeading);
                    }
                    for s in &unpinned_sessions {
                        items.push(SidebarListItem::Session {
                            ix: next_ix,
                            session: s,
                            is_pinned: false,
                            show_dir_hint: true,
                            indented: false,
                        });
                        next_ix += 1;
                    }
                }
            }

            for item in items {
                let (ix, session, is_pinned, show_dir_hint, indented) = match item {
                    SidebarListItem::PinnedHeading => {
                        list_body = list_body.child(
                            Label::new("Pinned")
                                .id("sidebar-pinned-heading")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .px_1(),
                        );
                        continue;
                    }
                    SidebarListItem::RecentDividerAndHeading => {
                        list_body = list_body
                            .child(div().py_1().child(Separator::horizontal()))
                            .child(
                                Label::new("Recent")
                                    .id("sidebar-recent-heading")
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .px_1(),
                            );
                        continue;
                    }
                    SidebarListItem::DividerOnly => {
                        list_body = list_body.child(div().py_1().child(Separator::horizontal()));
                        continue;
                    }
                    SidebarListItem::DirHeader {
                        g_ix,
                        cwd,
                        label,
                        count,
                        is_collapsed,
                    } => {
                        let cwd_for_toggle = cwd.clone();
                        let cwd_for_new = cwd.clone();
                        let full_path = cwd.display().to_string();
                        let path_tip = full_path.clone();

                        list_body = list_body.child(
                            h_flex()
                                .id(("sidebar-dir-group", g_ix))
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .px_1()
                                .py_0p5()
                                .rounded_md()
                                .hover(|s| s.bg(cx.theme().list_hover))
                                .child(
                                    h_flex()
                                        .id(("sidebar-dir-toggle", g_ix))
                                        .test_support()
                                        .flex_grow(1.0)
                                        .min_w_0()
                                        .items_center()
                                        .gap_1()
                                        .cursor_pointer()
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(path_tip.clone()).build(window, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_dir_group_collapsed(
                                                cwd_for_toggle.clone(),
                                                cx,
                                            );
                                        }))
                                        .child(
                                            Icon::new(if is_collapsed {
                                                IconName::ChevronRight
                                            } else {
                                                IconName::ChevronDown
                                            })
                                            .xsmall()
                                            .text_color(cx.theme().muted_foreground),
                                        )
                                        .child(
                                            Icon::new(if is_collapsed {
                                                IconName::Folder
                                            } else {
                                                IconName::FolderOpen
                                            })
                                            .xsmall()
                                            .text_color(cx.theme().muted_foreground),
                                        )
                                        .child(
                                            Label::new(label)
                                                .id(("sidebar-dir-label", g_ix))
                                                .text_xs()
                                                .text_color(cx.theme().foreground),
                                        )
                                        .child(
                                            Label::new(format!("{count}"))
                                                .id(("sidebar-dir-count", g_ix))
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground),
                                        ),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "sidebar-dir-new-{g_ix}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::Plus))
                                    .tooltip(format!("New session in {full_path}"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.new_session_in_dir(cwd_for_new.clone(), cx);
                                    })),
                                ),
                        );
                        continue;
                    }
                    SidebarListItem::Session {
                        ix,
                        session,
                        is_pinned,
                        show_dir_hint,
                        indented,
                    } => (ix, session, is_pinned, show_dir_hint, indented),
                };

                let is_active = active_sid.as_deref() == Some(session.session_id.as_str());
                let is_active_root_viewed = is_active && viewed_subagent_id.is_none();
                let is_renaming = renaming_sid.as_deref() == Some(session.session_id.as_str());
                let is_archived = session.archived;
                let extra_dirs = session.additional_directories.clone();

                // Live multi-session state for any concurrently open session
                let open_info = chat.open_session(&session.session_id).map(|open| {
                    let t = open.thread.read(cx);
                    let sub_count = t.subagent_order().len();
                    let collapsed = &chat.active_connection().collapsed_subagent_nodes;
                    let expanded = !collapsed.contains(&session.session_id);
                    let mut sub_rows = Vec::new();
                    if sub_count > 0 && expanded {
                        collect_subagent_rows(t, 1, collapsed, &mut sub_rows);
                    }
                    (
                        t.is_running(),
                        open.needs_user_attention(cx),
                        open.has_unread,
                        sub_count,
                        expanded,
                        sub_rows,
                    )
                });

                let is_open = open_info.is_some();
                let remote_open = !is_open
                    && chat
                        .active_connection()
                        .remote_session_statuses
                        .get(&session.session_id)
                        == Some(&SessionStatusUi::Open);
                let can_export = chat
                    .open_session(&session.session_id)
                    .is_some_and(|open| !open.thread.read(cx).entries().is_empty());
                let (
                    session_running,
                    session_needs_action,
                    session_unread,
                    subagent_count,
                    tree_expanded,
                    subagent_rows,
                ) = open_info.unwrap_or((false, false, false, 0, true, Vec::new()));
                let has_children = subagent_count > 0;
                let can_close_open = is_open && open_session_count > 1;

                let title = session.display_title();
                let rel_time = format_relative_time(session.updated_at.as_deref());
                let dir_hint = show_dir_hint.then(|| {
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
                let archive_sid = session.session_id.clone();
                let toggle_sid = session.session_id.clone();
                let root_sid_for_subs = session.session_id.clone();

                let mut row = div()
                    .id(("session-row", ix))
                    .when(indented, |d| d.ml_2())
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if is_active_root_viewed {
                        cx.theme().accent
                    } else if is_active || session_needs_action {
                        cx.theme().border
                    } else {
                        cx.theme().transparent
                    })
                    .bg(if is_active_root_viewed {
                        cx.theme().list_active
                    } else {
                        cx.theme().transparent
                    })
                    .hover(|s| s.bg(cx.theme().list_hover))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_1();

                if is_renaming {
                    row =
                        row.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .flex_grow(1.0)
                                        .child(Input::new(&chat.rename_session_input)),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "session-rename-save-{ix}"
                                    )))
                                    .xsmall()
                                    .primary()
                                    .cursor_pointer()
                                    .label("Save")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.commit_rename_session(window, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "session-rename-cancel-{ix}"
                                    )))
                                    .xsmall()
                                    .outline()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::Close))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_rename_session(cx);
                                    })),
                                ),
                        );
                } else {
                    let mut actions = h_flex().items_center().gap_0p5().flex_shrink_0();

                    // Direct quick action: Archive / Restore only (keeps row uncluttered)
                    if caps.can_archive_session {
                        actions = actions.child(
                            Button::new(SharedString::from(format!("session-archive-{ix}")))
                                .xsmall()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::Inbox))
                                .tooltip(if is_archived {
                                    "Restore session"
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

                    // Extended session actions popup menu (`...`) — always available (Pin/Unpin is client-side)
                    {
                        let menu_caps = caps.clone();
                        let menu_chat = chat_entity.clone();
                        let menu_conn_id = chat.active_connection_id;
                        let menu_sid = session.session_id.clone();
                        let menu_title = title.clone();

                        actions = actions.child(
                            Button::new(SharedString::from(format!("session-menu-{ix}")))
                                .xsmall()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::Ellipsis))
                                .tooltip("More session actions")
                                .dropdown_menu_with_anchor(
                                    Anchor::TopRight,
                                    move |mut menu, _, _| {
                                        {
                                            let chat = menu_chat.clone();
                                            let sid = menu_sid.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new("Open in split")
                                                    .icon(Icon::new(IconName::LayoutDashboard))
                                                    .on_click(move |_, window, cx| {
                                                        chat.update(cx, |this, cx| {
                                                            this.open_session_in_split(
                                                                menu_conn_id,
                                                                sid.clone(),
                                                                None,
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    }),
                                            );
                                        }
                                        {
                                            let chat = menu_chat.clone();
                                            let sid = menu_sid.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(if is_pinned {
                                                    "Unpin session"
                                                } else {
                                                    "Pin session"
                                                })
                                                .icon(Icon::new(if is_pinned {
                                                    gpui_kit::assets::IconName::PinOff
                                                } else {
                                                    gpui_kit::assets::IconName::Pin
                                                }))
                                                .on_click(move |_, _, cx| {
                                                    chat.update(cx, |this, cx| {
                                                        this.toggle_pin_session(sid.clone(), cx);
                                                    });
                                                }),
                                            );
                                        }
                                        if menu_caps.can_fork_session {
                                            let chat = menu_chat.clone();
                                            let sid = menu_sid.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new("Fork session")
                                                    .icon(Icon::new(IconName::Copy))
                                                    .on_click(move |_, _, cx| {
                                                        chat.update(cx, |this, cx| {
                                                            this.fork_session(sid.clone(), cx);
                                                        });
                                                    }),
                                            );
                                        }
                                        if menu_caps.can_set_title {
                                            let chat = menu_chat.clone();
                                            let sid = menu_sid.clone();
                                            let current = menu_title.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new("Rename session")
                                                    .icon(Icon::new(IconName::FileText))
                                                    .on_click(move |_, window, cx| {
                                                        chat.update(cx, |this, cx| {
                                                            this.start_rename_session(
                                                                sid.clone(),
                                                                &current,
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    }),
                                            );
                                        }
                                        if menu_caps.can_archive_session {
                                            let chat = menu_chat.clone();
                                            let sid = menu_sid.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(if is_archived {
                                                    "Restore session"
                                                } else {
                                                    "Archive session"
                                                })
                                                .icon(Icon::new(IconName::Inbox))
                                                .on_click(move |_, _, cx| {
                                                    chat.update(cx, |this, cx| {
                                                        if is_archived {
                                                            this.unarchive_session(sid.clone(), cx);
                                                        } else {
                                                            this.archive_session(sid.clone(), cx);
                                                        }
                                                    });
                                                }),
                                            );
                                        }
                                        if menu_caps.can_session_status {
                                            let chat = menu_chat.clone();
                                            let sid = menu_sid.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new("Check session status")
                                                    .icon(Icon::new(IconName::RefreshCw))
                                                    .on_click(move |_, _, cx| {
                                                        chat.update(cx, |this, cx| {
                                                            this.query_session_status(
                                                                sid.clone(),
                                                                cx,
                                                            );
                                                        });
                                                    }),
                                            );
                                        }
                                        if can_export {
                                            menu = menu.separator();
                                            {
                                                let chat = menu_chat.clone();
                                                let sid = menu_sid.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new("Export Markdown...")
                                                        .icon(Icon::new(
                                                            gpui_kit::assets::IconName::FileDown,
                                                        ))
                                                        .on_click(move |_, _, cx| {
                                                            chat.update(cx, |this, cx| {
                                                                this.export_session_transcript(
                                                            &sid,
                                                            ExportFormat::Markdown,
                                                            cx,
                                                        );
                                                            });
                                                        }),
                                                );
                                            }
                                            {
                                                let chat = menu_chat.clone();
                                                let sid = menu_sid.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new("Export JSON...")
                                                        .icon(Icon::new(
                                                            gpui_kit::assets::IconName::FileCode,
                                                        ))
                                                        .on_click(move |_, _, cx| {
                                                            chat.update(cx, |this, cx| {
                                                                this.export_session_transcript(
                                                            &sid,
                                                            ExportFormat::Json,
                                                            cx,
                                                        );
                                                            });
                                                        }),
                                                );
                                            }
                                        }
                                        if can_close_open {
                                            let chat = menu_chat.clone();
                                            let sid = menu_sid.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new("Close open session")
                                                    .icon(Icon::new(IconName::Close))
                                                    .on_click(move |_, _, cx| {
                                                        chat.update(cx, |this, cx| {
                                                            this.close_session(sid.clone(), cx);
                                                        });
                                                    }),
                                            );
                                        }
                                        if menu_caps.can_delete_session {
                                            menu = menu.separator();
                                            let chat = menu_chat.clone();
                                            let sid = menu_sid.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new("Delete session")
                                                    .icon(Icon::new(IconName::Delete))
                                                    .on_click(move |_, _, cx| {
                                                        chat.update(cx, |this, cx| {
                                                            this.delete_session(sid.clone(), cx);
                                                        });
                                                    }),
                                            );
                                        }
                                        menu
                                    },
                                ),
                        );
                    }

                    if has_children {
                        row = row.child(
                            Button::new(SharedString::from(format!("session-tree-toggle-{ix}")))
                                .xsmall()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::new(if tree_expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                }))
                                .tooltip(if tree_expanded {
                                    "Collapse subagents"
                                } else {
                                    "Expand subagents"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_sidebar_tree_node(toggle_sid.clone(), cx);
                                })),
                        );
                    }

                    row = row
                        .child(
                            div()
                                .id(("session-select", ix))
                                .test_support()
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
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .when(session_running && !session_needs_action, |d| {
                                            d.child(Spinner::new().xsmall())
                                        })
                                        .when(session_needs_action, |d| {
                                            d.child(
                                                Icon::new(IconName::CircleAlert)
                                                    .xsmall()
                                                    .text_color(cx.theme().warning),
                                            )
                                        })
                                        .when(is_pinned, |d| {
                                            d.child(
                                                div()
                                                    .id(("session-pin-indicator", ix))
                                                    .test_support()
                                                    .flex_shrink_0()
                                                    .child(
                                                        Icon::new(gpui_kit::assets::IconName::Pin)
                                                            .xsmall()
                                                            .text_color(cx.theme().info),
                                                    ),
                                            )
                                        })
                                        .child(
                                            Label::new(title).id(("session-title", ix)).text_xs(),
                                        )
                                        .when(session_needs_action && !is_active, |d| {
                                            d.child(
                                                Tag::warning().outline().xsmall().child("Action"),
                                            )
                                        })
                                        .when(
                                            session_unread && !is_active && !session_needs_action,
                                            |d| {
                                                d.child(
                                                    div()
                                                        .id(("session-unread", ix))
                                                        .test_support()
                                                        .child(
                                                            Tag::info()
                                                                .outline()
                                                                .xsmall()
                                                                .child("New"),
                                                        ),
                                                )
                                            },
                                        )
                                        .when(has_children, |d| {
                                            d.child(
                                                Tag::secondary()
                                                    .outline()
                                                    .xsmall()
                                                    .child(format!("{subagent_count}")),
                                            )
                                        })
                                        .when(remote_open, |d| {
                                            d.child(Tag::info().outline().xsmall().child("Open"))
                                        })
                                        .when(is_archived, |d| {
                                            d.child(
                                                Tag::secondary()
                                                    .outline()
                                                    .xsmall()
                                                    .child("Archived"),
                                            )
                                        }),
                                )
                                .when(subtitle.is_some() || !extra_dirs.is_empty(), |d| {
                                    d.child(
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .when_some(subtitle, |r, sub| {
                                                r.child(
                                                    Label::new(sub)
                                                        .id(("session-meta", ix))
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground),
                                                )
                                            })
                                            .when(!extra_dirs.is_empty(), |r| {
                                                let extra_count = extra_dirs.len();
                                                let tip = format!(
                                                    "Additional directories:\n{}",
                                                    extra_dirs
                                                        .iter()
                                                        .map(|p| p.display().to_string())
                                                        .collect::<Vec<_>>()
                                                        .join("\n")
                                                );
                                                r.child(
                                                    div()
                                                        .id(("session-extra-dirs", ix))
                                                        .test_support()
                                                        .flex_shrink_0()
                                                        .tooltip(move |window, cx| {
                                                            Tooltip::new(tip.clone())
                                                                .build(window, cx)
                                                        })
                                                        .child(
                                                            Tag::secondary()
                                                                .outline()
                                                                .xsmall()
                                                                .child(format!("+{extra_count}")),
                                                        ),
                                                )
                                            }),
                                    )
                                }),
                        )
                        .child(actions);
                }

                list_body = list_body.child(row);

                if !subagent_rows.is_empty() {
                    for sub in &subagent_rows {
                        let sub_ix = global_sub_ix;
                        global_sub_ix += 1;

                        let is_selected = is_active
                            && viewed_subagent_id.as_deref() == Some(sub.session_id.as_str());
                        let inspect_root = root_sid_for_subs.clone();
                        let inspect_sid = sub.session_id.clone();
                        let toggle_child_sid = sub.session_id.clone();
                        let cancel_child_sid = sub.session_id.clone();

                        let status_text = if sub.requires_action {
                            "Needs action".to_string()
                        } else if sub.is_running {
                            if sub.entry_count > 0 {
                                format!("Running · {} items", sub.entry_count)
                            } else {
                                "Running".to_string()
                            }
                        } else if sub.entry_count > 0 {
                            format!(
                                "{} {}",
                                sub.entry_count,
                                if sub.entry_count == 1 {
                                    "item"
                                } else {
                                    "items"
                                }
                            )
                        } else {
                            "Idle".to_string()
                        };

                        let sub_indent =
                            px(12.0 * sub.depth as f32 + if indented { 8.0 } else { 0.0 });
                        let mut sub_row = div()
                            .id(("subagent-row", sub_ix))
                            .ml(sub_indent)
                            .pl_2()
                            .pr_1p5()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(if is_selected {
                                cx.theme().accent
                            } else {
                                cx.theme().border.opacity(0.45)
                            })
                            .bg(if is_selected {
                                cx.theme().list_active
                            } else {
                                cx.theme().transparent
                            })
                            .hover(|s| s.bg(cx.theme().list_hover))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1();

                        if sub.has_children {
                            sub_row =
                                sub_row.child(
                                    Button::new(SharedString::from(format!(
                                        "subagent-tree-toggle-{sub_ix}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::new(if sub.is_expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    }))
                                    .tooltip(if sub.is_expanded {
                                        "Collapse nested subagents"
                                    } else {
                                        "Expand nested subagents"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_sidebar_tree_node(toggle_child_sid.clone(), cx);
                                    })),
                                );
                        }

                        sub_row = sub_row.child(
                            div()
                                .id(("subagent-select", sub_ix))
                                .test_support()
                                .flex_grow(1.0)
                                .min_w_0()
                                .cursor_pointer()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.inspect_subagent_in_session(
                                        &inspect_root,
                                        inspect_sid.clone(),
                                        cx,
                                    );
                                }))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .when(sub.is_running && !sub.requires_action, |d| {
                                            d.child(Spinner::new().xsmall())
                                        })
                                        .when(sub.requires_action, |d| {
                                            d.child(
                                                Icon::new(IconName::CircleAlert)
                                                    .xsmall()
                                                    .text_color(cx.theme().warning),
                                            )
                                        })
                                        .when(!sub.is_running && !sub.requires_action, |d| {
                                            d.child(
                                                Icon::new(IconName::Bot)
                                                    .xsmall()
                                                    .text_color(cx.theme().muted_foreground),
                                            )
                                        })
                                        .child(
                                            Label::new(sub.title.clone())
                                                .id(("subagent-title", sub_ix))
                                                .text_xs(),
                                        ),
                                )
                                .child(
                                    Label::new(status_text)
                                        .id(("subagent-meta", sub_ix))
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                        );

                        let split_conn_id = chat.active_connection_id;
                        let split_root_sid = session.session_id.clone();
                        let split_child_sid = sub.session_id.clone();
                        sub_row = sub_row.child(
                            Button::new(SharedString::from(format!("subagent-split-{sub_ix}")))
                                .xsmall()
                                .ghost()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::LayoutDashboard))
                                .tooltip("Open subagent side-by-side in a split pane")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_session_in_split(
                                        split_conn_id,
                                        split_root_sid.clone(),
                                        Some(split_child_sid.clone()),
                                        window,
                                        cx,
                                    );
                                })),
                        );

                        if sub.can_cancel && sub.is_running {
                            sub_row =
                                sub_row.child(
                                    Button::new(SharedString::from(format!(
                                        "subagent-cancel-{sub_ix}"
                                    )))
                                    .xsmall()
                                    .danger()
                                    .ghost()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::Close))
                                    .tooltip("Cancel subagent (session/cancel)")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cancel_subagent(cancel_child_sid.clone(), cx);
                                    })),
                                );
                        }

                        list_body = list_body.child(sub_row);
                    }
                }
            }
        }

        if has_more {
            list_body = list_body.child(
                div().pt_1().child(
                    Button::new("sidebar-load-more")
                        .xsmall()
                        .outline()
                        .cursor_pointer()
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
        .w_full()
        .min_w_0()
        .h_full()
        .v_flex()
        .border_r_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().sidebar)
        .child(connections_section)
        .child(Separator::horizontal())
        .child(header)
        .child(Separator::horizontal())
        .child(list_body)
}
