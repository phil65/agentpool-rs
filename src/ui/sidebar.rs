//! Left sidebar: multi-connection switcher, session search/grouping/pinning, and nested subagent trees.

use agentpool_core::{
    settings::SessionGrouping,
    thread::{
        AcpThread, filter_sessions, format_relative_time, group_sessions_by_directory,
        normalize_dir_key, session_matches_cwd,
    },
};
use chrono::{DateTime, Utc};
use rune::{El, col, el, row, spacer, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, TextInput,
    shell::{RowStatus, Sidebar, SidebarRow, SidebarSection},
};
use rune_theme_opencode::icons;

use crate::state::{ActiveModal, AppState, ConnectionState, WorkspaceDragPayload};

const AGENT_FILTER_KEY: &str = "sidebar-agent-filter";

fn collect_subagent_rows(
    thread: &AcpThread,
    depth: u8,
    collapsed: &std::collections::HashSet<String>,
    out: &mut Vec<(String, String, String, u8, bool, bool)>,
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
        let requires_action = sub.requires_action()
            || !sub.pending_elicitations().is_empty()
            || !sub.pending_permissions().is_empty();
        let subtitle = if is_running {
            session_subtitle(Some(sub), None, false, false, Utc::now())
        } else {
            sub.description().unwrap_or("Finished").to_string()
        };
        out.push((
            sid.clone(),
            title,
            subtitle,
            depth,
            is_running,
            requires_action,
        ));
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
    s.open_select.hash(&mut h);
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
                os.thread.is_replaying(),
                os.thread.has_background_work(),
                os.thread.background_work().len(),
                os.thread.requires_action(),
                !os.thread.pending_elicitations().is_empty(),
                !os.thread.pending_permissions().is_empty(),
                os.thread.usage().and_then(|usage| usage.percent()),
                os.has_unread,
                os.thread.subagents_revision(),
            )));
        }
        conn.open_sessions.len().hash(&mut h);
        open_acc.hash(&mut h);
    }
    // Refresh relative times and elapsed runs when another view commit arrives.
    (Utc::now().timestamp() / 60).hash(&mut h);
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
            IconButton::new(&icons::LAYOUT_RIGHT)
                .variant(IconButtonVariant::GhostMuted)
                .help("New session in split")
                .on_press(|app: &mut AppState| {
                    app.create_new_session_in_split();
                })
                .build(k)
                .key("sidebar-new-split-btn"),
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

fn session_subtitle(
    thread: Option<&AcpThread>,
    updated_at: Option<&str>,
    unread: bool,
    archived: bool,
    now: DateTime<Utc>,
) -> String {
    let mut parts = Vec::with_capacity(3);
    if let Some(thread) = thread {
        if !thread.pending_elicitations().is_empty() {
            parts.push("Needs response".to_string());
        } else if !thread.pending_permissions().is_empty() {
            parts.push("Needs permission".to_string());
        } else if thread.requires_action() {
            parts.push("Needs input".to_string());
        } else if thread.is_replaying() {
            parts.push("Loading…".to_string());
        } else if thread.is_running() {
            let elapsed = thread
                .running_since()
                .map(|start| now.signed_duration_since(start).num_seconds().max(0));
            parts.push(match elapsed {
                Some(secs) if secs >= 3600 => {
                    format!("Running · {}h {}m", secs / 3600, secs % 3600 / 60)
                }
                Some(secs) if secs >= 60 => format!("Running · {}m", secs / 60),
                _ => "Running".to_string(),
            });
        } else if thread.has_background_work() {
            let count = thread.background_work().len();
            parts.push(if count == 1 {
                "Background".to_string()
            } else {
                format!("Background ({count})")
            });
        } else if unread {
            parts.push("Unread".to_string());
        }
        if let Some(percent) = thread.usage().and_then(|usage| usage.percent()) {
            parts.push(format!("{percent}% context"));
        }
    }
    if parts.is_empty() && archived {
        parts.push("Archived".to_string());
    }
    if thread.is_none_or(|thread| !thread.is_running())
        && let Some(updated) = format_relative_time(updated_at)
    {
        parts.push(updated);
    }
    if parts.is_empty() {
        parts.push("Ready".to_string());
    }
    parts.join(" · ")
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
    let now = Utc::now();
    let now_minute = now.timestamp() / 60;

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
        let menu_key = format!("sidebar-session-actions-{conn_id}-{sid}");
        let menu_open = s.open_select.as_deref() == Some(menu_key.as_str());
        let row_key = format!("sess-row-{conn_id}-{sid}");

        let row_version = {
            use std::hash::{Hash, Hasher};
            let mut rh = std::collections::hash_map::DefaultHasher::new();
            k.dark.hash(&mut rh);
            title.hash(&mut rh);
            updated_at.hash(&mut rh);
            is_pinned.hash(&mut rh);
            is_archived.hash(&mut rh);
            is_selected.hash(&mut rh);
            is_renaming.hash(&mut rh);
            if is_renaming {
                s.rename_input.hash(&mut rh);
            }
            conn.capabilities.can_set_title.hash(&mut rh);
            now_minute.hash(&mut rh);
            if let Some(os) = open_sess {
                true.hash(&mut rh);
                os.thread.is_running().hash(&mut rh);
                os.thread.is_replaying().hash(&mut rh);
                os.thread.background_work().len().hash(&mut rh);
                os.thread
                    .running_since()
                    .map(|t| t.timestamp() / 60)
                    .hash(&mut rh);
                os.thread.requires_action().hash(&mut rh);
                (!os.thread.pending_elicitations().is_empty()).hash(&mut rh);
                (!os.thread.pending_permissions().is_empty()).hash(&mut rh);
                os.thread.usage().and_then(|u| u.percent()).hash(&mut rh);
                os.has_unread.hash(&mut rh);
            } else {
                false.hash(&mut rh);
            }
            rh.finish()
        };

        let row_el = rune::memo(&row_key, row_version, || {
            let subtitle = session_subtitle(
                open_sess.map(|os| &os.thread),
                updated_at.as_deref(),
                open_sess.is_some_and(|os| os.has_unread),
                is_archived,
                now,
            );
            let status = open_sess.and_then(|os| {
                if os.thread.requires_action()
                    || !os.thread.pending_elicitations().is_empty()
                    || !os.thread.pending_permissions().is_empty()
                {
                    Some(RowStatus::Attention)
                } else if os.thread.is_running()
                    || os.thread.is_replaying()
                    || os.thread.has_background_work()
                {
                    Some(RowStatus::Busy)
                } else if os.has_unread {
                    Some(RowStatus::Unread)
                } else {
                    None
                }
            });

            let sid_select = sid.clone();
            let sid_dbl = sid.clone();
            let title_for_dbl = title.clone();
            let menu_key_for_click = menu_key.clone();

            let mut r = SidebarRow::new(title.clone())
                .subtitle(subtitle)
                .icon(if is_archived {
                    &icons::ARCHIVE
                } else if is_pinned {
                    &icons::NEW_SESSION_ACTIVE
                } else {
                    &icons::BUBBLE_5
                })
                .selected(is_selected)
                .on_select(move |app: &mut AppState, _| {
                    app.open_select = None;
                    app.switch_connection(conn_id);
                    app.resume_or_switch_session(&sid_select);
                });
            if open_sess.is_some_and(|os| {
                os.thread.requires_action()
                    || !os.thread.pending_elicitations().is_empty()
                    || !os.thread.pending_permissions().is_empty()
            }) {
                r = r.subtitle_color(k.c.warning.fg);
            } else if open_sess.is_some_and(|os| {
                os.thread.is_running() || os.thread.has_background_work() || os.has_unread
            }) {
                r = r.subtitle_color(k.c.text_muted);
            }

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
                if let Some(st) = status {
                    r = r.status(st);
                }
                r = r.trailing(
                    IconButton::new(&icons::OUTLINE_DOTS)
                        .variant(IconButtonVariant::GhostMuted)
                        .help(format!("Actions for {title}"))
                        .on_press(move |app: &mut AppState| {
                            app.open_select = if app.open_select.as_deref()
                                == Some(menu_key_for_click.as_str())
                            {
                                None
                            } else {
                                Some(menu_key_for_click.clone())
                            };
                        })
                        .build(k)
                        .key(format!("sess-actions-{conn_id}-{sid}")),
                );
            }

            let built = r.build(k).key(row_key.clone());
            if is_renaming {
                built
            } else {
                built
                    .drag_payload(WorkspaceDragPayload::SidebarSession {
                        connection_id: conn_id,
                        session_id: sid.clone(),
                    })
                    .drag_preview_label(title.clone())
                    .drag_ghost_offset(10.0, 10.0)
            }
        });

        let mut rows = vec![row_el];

        if menu_open {
            let sid_split = sid.clone();
            let sid_tab = sid.clone();
            let sid_pin = sid.clone();
            let mut menu = col()
                .key(menu_key)
                .w_full()
                .pl(32.0)
                .gap(2.0)
                .child(
                    Button::new("Open in split")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .icon(&icons::LAYOUT_RIGHT)
                        .on_press(move |app: &mut AppState| {
                            app.open_select = None;
                            app.open_session_in_split(conn_id, sid_split.clone());
                        })
                        .build(k)
                        .key(format!("sess-action-split-{conn_id}-{sid}")),
                )
                .child(
                    Button::new("Open in new tab")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .icon(&icons::PLUS_SMALL)
                        .on_press(move |app: &mut AppState| {
                            app.open_select = None;
                            app.open_session_in_new_tab(conn_id, sid_tab.clone());
                        })
                        .build(k)
                        .key(format!("sess-action-tab-{conn_id}-{sid}")),
                )
                .child(
                    Button::new(if is_pinned { "Unpin" } else { "Pin" })
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.toggle_pin_session(conn_id, &sid_pin);
                            app.open_select = None;
                        })
                        .build(k)
                        .key(format!("sess-action-pin-{conn_id}-{sid}")),
                );
            if conn.capabilities.can_set_title {
                let sid_rename = sid.clone();
                let title_for_rename = title.clone();
                menu = menu.child(
                    Button::new("Rename")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.open_select = None;
                            app.switch_connection(conn_id);
                            app.begin_rename_session(&sid_rename, &title_for_rename);
                        })
                        .build(k)
                        .key(format!("sess-action-rename-{conn_id}-{sid}")),
                );
            }
            if conn.capabilities.can_archive_session {
                let sid_archive = sid.clone();
                menu = menu.child(
                    Button::new(if is_archived { "Unarchive" } else { "Archive" })
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.open_select = None;
                            app.switch_connection(conn_id);
                            app.archive_session(&sid_archive, !is_archived);
                        })
                        .build(k)
                        .key(format!("sess-action-archive-{conn_id}-{sid}")),
                );
            }
            if conn.open_sessions.len() > 1 && open_sess.is_some() {
                let sid_close = sid.clone();
                menu = menu.child(
                    Button::new("Close")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.open_select = None;
                            app.switch_connection(conn_id);
                            app.close_session(&sid_close);
                        })
                        .build(k)
                        .key(format!("sess-action-close-{conn_id}-{sid}")),
                );
            }
            if conn.capabilities.can_delete_session {
                let sid_delete = sid.clone();
                menu = menu.child(
                    Button::new("Delete")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.open_select = None;
                            app.switch_connection(conn_id);
                            app.delete_session(&sid_delete);
                        })
                        .build(k)
                        .key(format!("sess-action-delete-{conn_id}-{sid}")),
                );
            }
            rows.push(menu);
        }

        // Render nested subagents beneath open sessions
        if let Some(os) = open_sess {
            let mut subs = Vec::new();
            collect_subagent_rows(&os.thread, 1, &conn.collapsed_subagents, &mut subs);
            for (sub_id, sub_title, subtitle, depth, is_running, req_action) in subs {
                let sub_selected =
                    active_sid == Some(sid.as_str()) && viewed_sub_id == Some(sub_id.as_str());
                let sub_for_click = sub_id.clone();
                let parent_for_click = sid.clone();
                let mut sr = SidebarRow::new(sub_title)
                    .subtitle(subtitle)
                    .icon(&icons::BRANCH)
                    .depth(depth)
                    .selected(sub_selected)
                    .on_select(move |app: &mut AppState, _| {
                        app.switch_connection(conn_id);
                        app.resume_or_switch_session(&parent_for_click);
                        app.inspect_subagent(Some(sub_for_click.clone()));
                    });
                if req_action {
                    sr = sr.subtitle_color(k.c.warning.fg);
                } else if is_running {
                    sr = sr.subtitle_color(k.c.text_muted);
                }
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

    // The search above covers the sessions listed so far.
    if conn.is_connected() && conn.session_list.has_more() {
        let conn_id = conn.id;
        let label = section_title("Load more sessions", conn, show_agent_names);
        sidebar = sidebar.child(
            Button::new(label)
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState| app.load_more_sessions(conn_id))
                .build(k)
                .key(format!("sess-more-{conn_id}")),
        );
    }

    (sidebar, any_visible)
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::{
        AgentEvent, ElicitationModeUi, FieldPatch, PendingElicitation, SessionActivity,
    };

    use agentpool_core::services::agent::{AgentRequest, SessionSummary};

    use super::*;
    use crate::demo;

    #[test]
    fn further_pages_of_sessions_can_be_loaded() {
        let mut s = AppState::init();
        demo::scene_full(&mut s);
        let (tx, sent) = async_channel::unbounded();
        s.connection_mut(1).unwrap().request_tx = tx;
        let env = rune::Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = rune::Runtime::new(s, crate::ui::view, (1320.0, 2000.0), env);
        let mut list = |ids: &[&str], cursor: Option<&str>, append| {
            let session = |id: &&str| SessionSummary {
                session_id: id.to_string(),
                cwd: "/work".into(),
                additional_directories: vec![],
                title: None,
                updated_at: None,
                archived: false,
            };
            let listed = AgentEvent::SessionsListed {
                sessions: ids.iter().map(session).collect(),
                next_cursor: cursor.map(str::to_string),
                append,
            };
            rt.update(|s, _| {
                s.handle_agent_events_for(1, vec![listed]);
                s.load_more_sessions(1);
            });
            for _ in 0..30 {
                rt.frame(1.0 / 30.0);
            }
            let asked = std::iter::from_fn(|| sent.try_recv().ok()).find_map(|r| match r {
                AgentRequest::ListSessions { cursor, .. } => cursor,
                _ => None,
            });
            (rt.presented("sess-more-1").is_some(), asked)
        };
        assert_eq!(
            list(&["a", "b"], Some("p2"), false),
            (true, Some("p2".into()))
        );
        assert_eq!(list(&["c"], None, true), (false, None));
        assert_eq!(rt.state.connections[0].session_list.sessions().len(), 3);
    }

    #[test]
    fn subtitle_uses_live_status_and_context_only_when_reported() {
        let mut thread = AcpThread::new();
        thread.push_user_message("Hello", Vec::new());
        assert!(thread.running_since().is_some());
        thread.apply_event(&AgentEvent::UsageUpdated {
            used: FieldPatch::Set(2_000),
            size: FieldPatch::Set(10_000),
            cost: FieldPatch::Unchanged,
            cumulative: FieldPatch::Unchanged,
        });
        let now = thread.running_since().unwrap() + chrono::Duration::minutes(3);
        assert_eq!(
            session_subtitle(Some(&thread), None, false, false, now),
            "Running · 3m · 20% context"
        );

        thread.apply_event(&AgentEvent::ElicitationRequested(PendingElicitation {
            request_id: 7,
            message: "Choose a path".into(),
            mode: ElicitationModeUi::Url {
                url: "https://example.com".into(),
                elicitation_id: "elicit-7".into(),
            },
        }));
        assert_eq!(
            session_subtitle(Some(&thread), None, false, false, now),
            "Needs response · 20% context"
        );
        thread.resolve_elicitation(7);

        thread.apply_event(&AgentEvent::SessionState(SessionActivity::RequiresAction));
        assert_eq!(
            thread.running_since(),
            Some(now - chrono::Duration::minutes(3))
        );
        assert_eq!(
            session_subtitle(Some(&thread), None, false, false, now),
            "Needs input · 20% context"
        );
        thread.apply_event(&AgentEvent::SessionState(SessionActivity::Idle {
            stop_reason: None,
        }));
        assert!(thread.running_since().is_none());
        assert_eq!(
            session_subtitle(Some(&thread), None, true, false, now),
            "Unread · 20% context"
        );
    }
}
