//! Left sidebar: multi-connection switcher, session search/grouping/pinning, and nested subagent trees.

use agentpool_core::{
    settings::SessionGrouping,
    thread::{
        AcpThread, filter_sessions, format_relative_time, group_sessions_by_directory,
        normalize_dir_key, session_matches_cwd,
    },
};
use rune::{El, col, el, row, spacer, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, TextInput,
    shell::{RowStatus, Sidebar, SidebarRow, SidebarSection},
};
use rune_theme_opencode::icons;

use crate::state::{ActiveModal, AppState, ConnectionState};

const AGENT_FILTER_KEY: &str = "sidebar-agent-filter";

fn collect_subagent_rows(
    thread: &AcpThread,
    depth: u8,
    collapsed: &std::collections::HashSet<String>,
    out: &mut Vec<(String, String, u8, bool, bool)>,
) {
    for (sid_key, sub) in thread.subagents() {
        let sid = sub.session_id().unwrap_or(sid_key.as_str()).to_string();
        if sid.is_empty() {
            continue;
        }
        let title = sub
            .title()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(&sid)
            .to_string();
        let is_running = sub.is_running();
        let requires_action = sub.requires_action();
        out.push((sid.clone(), title, depth, is_running, requires_action));
        if !collapsed.contains(&sid) {
            collect_subagent_rows(sub, depth.saturating_add(1), collapsed, out);
        }
    }
}

fn hash_one<T: std::hash::Hash>(val: T) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    val.hash(&mut h);
    h.finish()
}

fn sidebar_version(s: &AppState, dark: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    dark.hash(&mut h);
    s.active_connection_id.hash(&mut h);
    s.sidebar_connection_filter_id.hash(&mut h);
    (s.open_select.as_deref() == Some(AGENT_FILTER_KEY)).hash(&mut h);
    s.connections.len().hash(&mut h);
    for c in &s.connections {
        c.id.hash(&mut h);
        c.display_name().hash(&mut h);
    }
    s.sidebar_search.hash(&mut h);
    s.renaming_session_id.hash(&mut h);
    if s.renaming_session_id.is_some() {
        s.rename_input.hash(&mut h);
    }

    let settings = s.settings_store.settings();
    settings.show_archived_sessions.hash(&mut h);
    settings.filter_sessions_by_cwd.hash(&mut h);
    (settings.session_grouping == SessionGrouping::ByDirectory).hash(&mut h);
    let mut pinned_acc = 0u64;
    for pid in &settings.pinned_sessions {
        pinned_acc = pinned_acc.wrapping_add(hash_one(pid));
    }
    settings.pinned_sessions.len().hash(&mut h);
    pinned_acc.hash(&mut h);

    for conn in &s.connections {
        conn.cwd.hash(&mut h);
        conn.is_connected().hash(&mut h);
        conn.active_session_id.hash(&mut h);
        s.can_fork_active_session().hash(&mut h);
        conn.active_session().viewed_subagent_id.hash(&mut h);
        conn.capabilities.can_set_title.hash(&mut h);
        conn.capabilities.can_archive_session.hash(&mut h);
        conn.capabilities.can_delete_session.hash(&mut h);
        conn.session_list.revision().hash(&mut h);
        conn.session_list.sessions().len().hash(&mut h);

        let mut dirs_acc = 0u64;
        for d in &conn.collapsed_dirs {
            dirs_acc = dirs_acc.wrapping_add(hash_one(d));
        }
        conn.collapsed_dirs.len().hash(&mut h);
        dirs_acc.hash(&mut h);

        let mut subs_acc = 0u64;
        for sid in &conn.collapsed_subagents {
            subs_acc = subs_acc.wrapping_add(hash_one(sid));
        }
        conn.collapsed_subagents.len().hash(&mut h);
        subs_acc.hash(&mut h);

        let mut open_acc = 0u64;
        for (sid, os) in &conn.open_sessions {
            open_acc = open_acc.wrapping_add(hash_one((
                sid,
                os.thread.is_running(),
                os.thread.requires_action(),
                os.has_unread,
                os.thread.subagents_revision(),
            )));
        }
        conn.open_sessions.len().hash(&mut h);
        open_acc.hash(&mut h);

        // Refresh relative session timestamps once per minute.
    }
    (chrono::Utc::now().timestamp() / 60).hash(&mut h);
    h.finish()
}

pub fn render_sidebar(s: &AppState, k: &Kit) -> El {
    let version = sidebar_version(s, k.dark);
    rune::memo("sidebar", version, || render_sidebar_inner(s, k))
}

fn render_sidebar_inner(s: &AppState, k: &Kit) -> El {
    // Filtering the list never changes the composer selection. Session rows route to their owner.
    let filter_open = s.open_select.as_deref() == Some(AGENT_FILTER_KEY);
    let selected_conn = s
        .sidebar_connection_filter_id
        .and_then(|id| s.connections.iter().find(|c| c.id == id));
    let agent_label =
        selected_conn.map_or_else(|| "All agents".to_string(), ConnectionState::display_name);
    let short_label = if agent_label.chars().count() > 18 {
        format!("{}…", agent_label.chars().take(17).collect::<String>())
    } else {
        agent_label.clone()
    };
    let filter_menu = if filter_open {
        let mut menu = col()
            .key("conn-filter-menu")
            .w_full()
            .padding(4.0)
            .gap(2.0)
            .radius(k.radius.md)
            .fill(k.c.layer_02)
            .border(1.0, k.c.border_base);
        menu = menu.child(
            Button::new(if selected_conn.is_none() {
                "✓  All agents"
            } else {
                "All agents"
            })
            .variant(if selected_conn.is_none() {
                ButtonVariant::Neutral
            } else {
                ButtonVariant::Ghost
            })
            .control_size(ControlSize::Regular)
            .on_press(|app: &mut AppState| {
                app.sidebar_connection_filter_id = None;
                app.open_select = None;
            })
            .build(k)
            .key("conn-filter-option-all"),
        );
        for c in &s.connections {
            let cid = c.id;
            let selected = Some(cid) == s.sidebar_connection_filter_id;
            let label = c.display_name();
            menu = menu.child(
                el().key(format!("conn-filter-option-wrap-{cid}"))
                    .w_full()
                    .child(
                        Button::new(if selected {
                            format!("✓  {label}")
                        } else {
                            label
                        })
                        .variant(if selected {
                            ButtonVariant::Neutral
                        } else {
                            ButtonVariant::Ghost
                        })
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.sidebar_connection_filter_id = Some(cid);
                            app.open_select = None;
                        })
                        .build(k)
                        .key(format!("conn-filter-option-{cid}")),
                    ),
            );
        }
        Some(menu)
    } else {
        None
    };

    let show_archived = s.settings_store.settings().show_archived_sessions;
    let filter_cwd = s.settings_store.settings().filter_sessions_by_cwd;
    let search_bar = row()
        .key("sidebar-search-row")
        .w_full()
        .center_y()
        .gap(4.0)
        .child(
            el().key("sidebar-search-wrap").grow(1.0).min_w(0.0).child(
                TextInput::new(&s.sidebar_search)
                    .width(None)
                    .placeholder("Filter sessions…")
                    .on_edit(|app: &mut AppState| &mut app.sidebar_search)
                    .build(k),
            ),
        );
    let filters_row = row()
        .key("sidebar-filters-row")
        .w_full()
        .center_y()
        .gap(4.0)
        .child(
            Button::new(format!("{short_label}  ▾"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .help(format!("Filter sessions by agent: {agent_label}"))
                .on_press(|app: &mut AppState| {
                    app.open_select = if app.open_select.as_deref() == Some(AGENT_FILTER_KEY) {
                        None
                    } else {
                        Some(AGENT_FILTER_KEY.to_string())
                    };
                })
                .build(k)
                .key("conn-filter-button"),
        )
        .child(spacer())
        .child(
            IconButton::new(&icons::WORKSPACE_ISOLATED)
                .variant(if filter_cwd {
                    IconButtonVariant::Neutral
                } else {
                    IconButtonVariant::GhostMuted
                })
                .help(if filter_cwd {
                    "Show sessions from all folders"
                } else {
                    "Show current folder only"
                })
                .on_press(|app: &mut AppState| app.toggle_filter_cwd())
                .build(k),
        )
        .child(
            IconButton::new(&icons::ARCHIVE)
                .variant(if show_archived {
                    IconButtonVariant::Neutral
                } else {
                    IconButtonVariant::GhostMuted
                })
                .help(if show_archived {
                    "Hide archived sessions"
                } else {
                    "Show archived sessions"
                })
                .on_press(|app: &mut AppState| app.toggle_show_archived())
                .build(k),
        )
        .child(el().w(1.0).h(18.0).fill(k.c.border_base))
        .child(
            IconButton::new(
                if s.settings_store.settings().session_grouping == SessionGrouping::ByDirectory {
                    &icons::FOLDER
                } else {
                    &icons::BULLET_LIST
                },
            )
            .variant(IconButtonVariant::GhostMuted)
            .help(
                if s.settings_store.settings().session_grouping == SessionGrouping::ByDirectory {
                    "Show a flat session list"
                } else {
                    "Group sessions by folder"
                },
            )
            .on_press(|app: &mut AppState| app.toggle_session_grouping())
            .build(k),
        );

    let new_session_row = row()
        .key("sidebar-actions")
        .w_full()
        .center_y()
        .gap(6.0)
        .child(
            el().key("sidebar-new-btn").grow(1.0).child(
                Button::new("New Session")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .icon(&icons::NEW_SESSION)
                    .help(format!(
                        "New session with {}",
                        s.active_connection().display_name()
                    ))
                    .on_press(|app: &mut AppState| app.create_new_session())
                    .build(k),
            ),
        )
        .child(
            IconButton::new(&icons::FORK)
                .variant(IconButtonVariant::GhostMuted)
                .help("Fork session")
                .disabled(!s.can_fork_active_session())
                .on_press(|app: &mut AppState| app.fork_active_session())
                .build(k),
        );

    let mut sidebar = Sidebar::new()
        .label("Sessions sidebar")
        .header(new_session_row)
        .header(search_bar)
        .header(filters_row);
    if let Some(menu) = filter_menu {
        sidebar = sidebar.header(menu);
    }

    let query = s.sidebar_search.text.trim();
    let show_agent_names = s.sidebar_connection_filter_id.is_none() && s.connections.len() > 1;
    let mut any_visible = false;
    for conn in &s.connections {
        if s.sidebar_connection_filter_id
            .is_some_and(|id| id != conn.id)
        {
            continue;
        }
        let (next_sidebar, visible) =
            add_connection_sessions(sidebar, s, k, conn, query, filter_cwd, show_agent_names);
        sidebar = next_sidebar;
        any_visible |= visible;
    }
    if !any_visible {
        let message = if !query.is_empty() {
            "No matching sessions"
        } else if filter_cwd {
            "No sessions in current folder"
        } else if s.connections.iter().all(|conn| !conn.is_connected()) {
            "Connect an ACP agent to start"
        } else {
            "No sessions yet"
        };
        sidebar = sidebar.child(
            col()
                .key("sidebar-empty")
                .padding(12.0)
                .gap(4.0)
                .child(text(message).font(k.ty.small_medium).color(k.c.text_muted)),
        );
    }

    // Sidebar footer with quick modal shortcuts
    let footer = row()
        .key("sidebar-footer")
        .w_full()
        .center_y()
        .gap(4.0)
        .child(
            Button::new("Agents")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .icon(&icons::MODELS)
                .on_press(|app: &mut AppState| app.open_agents_modal())
                .build(k),
        )
        .child(
            Button::new("MCP")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .icon(&icons::MCP)
                .on_press(|app: &mut AppState| app.open_setup_modal())
                .build(k),
        )
        .child(spacer())
        .child(
            IconButton::new(&icons::SETTINGS_GEAR)
                .variant(IconButtonVariant::GhostMuted)
                .help("Settings")
                .on_press(|app: &mut AppState| app.open_settings_modal())
                .build(k),
        )
        .child(
            IconButton::new(&icons::POST_SKILL)
                .variant(IconButtonVariant::GhostMuted)
                .help("Skills Inspector")
                .on_press(|app: &mut AppState| {
                    app.active_modal = Some(ActiveModal::SkillsInspector);
                })
                .build(k),
        );

    sidebar.footer(footer).build(k)
}

fn section_title(label: &str, conn: &ConnectionState, show_agent_names: bool) -> String {
    if show_agent_names {
        format!("{} · {label}", conn.display_name())
    } else {
        label.to_string()
    }
}

fn add_connection_sessions(
    mut sidebar: Sidebar,
    s: &AppState,
    k: &Kit,
    conn: &ConnectionState,
    query: &str,
    filter_cwd: bool,
    show_agent_names: bool,
) -> (Sidebar, bool) {
    let active_sid = (conn.id == s.active_connection_id)
        .then_some(conn.active_session_id.as_deref())
        .flatten();
    let viewed_sub_id = (conn.id == s.active_connection_id)
        .then_some(conn.active_session().viewed_subagent_id.as_deref())
        .flatten();
    let mut filtered = filter_sessions(conn.session_list.sessions(), query);
    if filter_cwd {
        filtered.retain(|sess| session_matches_cwd(sess, &conn.cwd));
    }
    let any_visible = !filtered.is_empty();

    let build_session_row = |sid: String,
                             title: String,
                             updated_at: Option<String>,
                             is_pinned: bool,
                             is_archived: bool|
     -> Vec<El> {
        let conn_id = conn.id;
        let is_selected = active_sid == Some(sid.as_str()) && viewed_sub_id.is_none();
        let is_renaming = conn_id == s.active_connection_id
            && s.renaming_session_id.as_deref() == Some(sid.as_str());
        let open_sess = conn.open_sessions.get(&sid);
        let status = open_sess.and_then(|os| {
            if os.thread.requires_action() {
                Some(RowStatus::Attention)
            } else if os.thread.is_running() {
                Some(RowStatus::Busy)
            } else if os.has_unread {
                Some(RowStatus::Unread)
            } else {
                None
            }
        });

        let sid_select = sid.clone();
        let sid_close = sid.clone();
        let sid_pin = sid.clone();
        let sid_rename = sid.clone();
        let title_for_rename = title.clone();
        let sid_dbl = sid.clone();
        let title_for_dbl = title.clone();
        let sid_archive = sid.clone();
        let sid_delete = sid.clone();

        let mut r = SidebarRow::new(title)
            .icon(if is_archived {
                &icons::ARCHIVE
            } else if is_pinned {
                &icons::NEW_SESSION_ACTIVE
            } else {
                &icons::BUBBLE_5
            })
            .selected(is_selected)
            .on_select(move |app: &mut AppState, _| {
                app.switch_connection(conn_id);
                app.resume_or_switch_session(&sid_select);
            });

        if conn.capabilities.can_set_title && !is_renaming {
            r = r.on_double_click(move |app: &mut AppState, _| {
                app.switch_connection(conn_id);
                app.begin_rename_session(&sid_dbl, &title_for_dbl);
            });
        }

        if is_renaming {
            r = r.renaming(
                &s.rename_input,
                |app: &mut AppState| &mut app.rename_input,
                |app: &mut AppState, _| app.commit_rename_session(),
                |app: &mut AppState, _| app.renaming_session_id = None,
            );
        } else {
            if !is_selected && let Some(ts) = format_relative_time(updated_at.as_deref()) {
                r = r.detail(ts);
            }
            if let Some(st) = status {
                r = r.status(st);
            }
            if is_selected {
                let mut actions = row().center_y().gap(2.0).child(
                    IconButton::new(if is_pinned {
                        &icons::CHECK
                    } else {
                        &icons::PLUS_SMALL
                    })
                    .variant(IconButtonVariant::GhostMuted)
                    .help(if is_pinned {
                        "Unpin session"
                    } else {
                        "Pin session"
                    })
                    .on_press(move |app: &mut AppState| app.toggle_pin_session(conn_id, &sid_pin))
                    .build(k),
                );
                if conn.capabilities.can_set_title {
                    actions = actions.child(
                        IconButton::new(&icons::EDIT)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Rename session")
                            .on_press(move |app: &mut AppState| {
                                app.switch_connection(conn_id);
                                app.begin_rename_session(&sid_rename, &title_for_rename);
                            })
                            .build(k),
                    );
                }
                if conn.capabilities.can_archive_session {
                    actions = actions.child(
                        IconButton::new(&icons::ARCHIVE)
                            .variant(IconButtonVariant::GhostMuted)
                            .help(if is_archived {
                                "Unarchive session"
                            } else {
                                "Archive session"
                            })
                            .on_press(move |app: &mut AppState| {
                                app.switch_connection(conn_id);
                                app.archive_session(&sid_archive, !is_archived);
                            })
                            .build(k),
                    );
                }
                if conn.capabilities.can_delete_session {
                    actions = actions.child(
                        IconButton::new(&icons::TRASH)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Delete session")
                            .on_press(move |app: &mut AppState| {
                                app.switch_connection(conn_id);
                                app.delete_session(&sid_delete);
                            })
                            .build(k),
                    );
                }
                r = r.trailing(actions);
            } else if conn.open_sessions.len() > 1 && open_sess.is_some() {
                r = r.on_close(move |app: &mut AppState, _| {
                    app.switch_connection(conn_id);
                    app.close_session(&sid_close);
                });
            } else {
                r = r.trailing(
                    IconButton::new(if is_pinned {
                        &icons::CHECK
                    } else {
                        &icons::PLUS_SMALL
                    })
                    .variant(IconButtonVariant::GhostMuted)
                    .help(if is_pinned {
                        "Unpin session"
                    } else {
                        "Pin session"
                    })
                    .on_press(move |app: &mut AppState| app.toggle_pin_session(conn_id, &sid_pin))
                    .build(k),
                );
            }
        }

        let mut rows = vec![
            el().key(format!("sess-row-{}-{sid}", conn.id))
                .w_full()
                .child(r.build(k)),
        ];

        // Render nested subagents beneath open sessions
        if let Some(os) = open_sess {
            let mut subs = Vec::new();
            collect_subagent_rows(&os.thread, 1, &conn.collapsed_subagents, &mut subs);
            for (sub_id, sub_title, depth, is_running, req_action) in subs {
                let sub_selected =
                    active_sid == Some(sid.as_str()) && viewed_sub_id == Some(sub_id.as_str());
                let sub_for_click = sub_id.clone();
                let parent_for_click = sid.clone();
                let mut sr = SidebarRow::new(sub_title)
                    .icon(&icons::BRANCH)
                    .depth(depth)
                    .selected(sub_selected)
                    .on_select(move |app: &mut AppState, _| {
                        app.switch_connection(conn_id);
                        app.resume_or_switch_session(&parent_for_click);
                        app.inspect_subagent(Some(sub_for_click.clone()));
                    });
                if req_action {
                    sr = sr.status(RowStatus::Attention);
                } else if is_running {
                    sr = sr.status(RowStatus::Busy);
                }
                rows.push(
                    el().key(format!("sub-row-{}-{sid}-{sub_id}", conn.id))
                        .w_full()
                        .child(sr.build(k)),
                );
            }
        }
        rows
    };

    // Pinned section
    let pinned: Vec<_> = filtered
        .iter()
        .copied()
        .filter(|sess| s.is_session_pinned(conn.id, &sess.session_id))
        .collect();
    let has_pinned = !pinned.is_empty();
    if has_pinned {
        let mut sec = SidebarSection::new(section_title("Pinned", conn, show_agent_names))
            .key(format!("sec-pinned-{}", conn.id))
            .count(pinned.len());
        for sess in pinned {
            let title = sess
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| sess.session_id.clone());
            for row_el in build_session_row(
                sess.session_id.clone(),
                title,
                sess.updated_at.clone(),
                true,
                sess.archived,
            ) {
                sec = sec.row(row_el);
            }
        }
        sidebar = sidebar.section(sec);
    }

    // Recent / grouped sessions
    let unpinned: Vec<_> = filtered
        .into_iter()
        .filter(|sess| !s.is_session_pinned(conn.id, &sess.session_id))
        .collect();

    if !unpinned.is_empty() {
        match s.settings_store.settings().session_grouping {
            SessionGrouping::Flat => {
                let mut sec =
                    SidebarSection::new(section_title("Sessions", conn, show_agent_names))
                        .key(format!("sec-recent-{}", conn.id))
                        .count(unpinned.len());
                for sess in unpinned {
                    let title = sess
                        .title
                        .clone()
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| sess.session_id.clone());
                    for row_el in build_session_row(
                        sess.session_id.clone(),
                        title,
                        sess.updated_at.clone(),
                        false,
                        sess.archived,
                    ) {
                        sec = sec.row(row_el);
                    }
                }
                sidebar = sidebar.section(sec);
            }
            SessionGrouping::ByDirectory => {
                let groups = group_sessions_by_directory(&unpinned);
                for group in groups {
                    let dir_key = normalize_dir_key(&group.cwd);
                    let dir_for_toggle = group.cwd.clone();
                    let collapsed = conn.collapsed_dirs.contains(&dir_key);
                    let conn_id = conn.id;
                    let mut sec =
                        SidebarSection::new(section_title(&group.label, conn, show_agent_names))
                            .key(format!("sec-dir-{}-{}", conn.id, dir_key.display()))
                            .collapsed(collapsed)
                            .count(group.sessions.len())
                            .on_toggle(move |app: &mut AppState, _| {
                                app.toggle_dir_collapsed(conn_id, &dir_for_toggle)
                            });
                    for sess in group.sessions {
                        let title = sess
                            .title
                            .clone()
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or_else(|| sess.session_id.clone());
                        for row_el in build_session_row(
                            sess.session_id.clone(),
                            title,
                            sess.updated_at.clone(),
                            false,
                            sess.archived,
                        ) {
                            sec = sec.row(row_el);
                        }
                    }
                    sidebar = sidebar.section(sec);
                }
            }
        }
    }

    (sidebar, any_visible)
}
