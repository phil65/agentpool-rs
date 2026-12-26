//! Root Rune view assembling `SplitView` (sidebar, toolbar, main transcript/composer pane,
//! optional right inspector), bottom status bar, and overlay/modal layer.

pub mod activity;
pub mod composer;
pub mod inspector;
pub mod mcp_registry;
pub mod modals;
pub mod overlays;
pub mod overview;
pub mod row_height;
pub mod sidebar;
pub mod sketch;
pub mod status_bar;
pub mod timeline;
pub mod transcript;
pub mod turn_strip;
pub mod workspace_tabs;

use std::cell::RefCell;

use agentpool_core::services::agent::ConnectionStatus;
use rune::{Cx, DragPayload, El, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, Preview, root,
    shell::{
        Dock, DockAxis, SidebarPeek, SplitView, TabItem, TabItemStatus, TabOrientation, TabStrip,
        Toolbar,
    },
};
use rune_theme_opencode::icons;

use crate::state::{
    ActiveModal, AppState, InspectorTab, PaneId, WorkspaceDragPayload, WorkspaceTab,
};

fn build_toolbar(s: &AppState, k: &Kit) -> Toolbar {
    let conn = s.active_connection();
    let active_title = conn.active_session().thread.title().map(str::to_string);
    let title = match &conn.status {
        ConnectionStatus::Disconnected => "AgentPool (ACP v2 · Rune)".to_string(),
        ConnectionStatus::Connecting(cmd) => format!("Connecting: {cmd}…"),
        ConnectionStatus::AuthRequired { agent_name, .. } => {
            format!("{agent_name} (Sign in required)")
        }
        ConnectionStatus::Connected {
            agent_name,
            agent_version,
            ..
        } => {
            let base = match agent_version {
                Some(v) => format!("{agent_name} v{v}"),
                None => agent_name.clone(),
            };
            match active_title {
                Some(t) if !t.trim().is_empty() => format!("{base} — {t}"),
                _ => base,
            }
        }
    };

    let mut tb = Toolbar::new().leading(
        text(title)
            .key("toolbar-title")
            .font(k.ty.ui_medium)
            .color(k.c.text_base)
            .truncate(),
    );

    let is_connected = conn.is_connected();
    tb = tb
        .trailing(
            IconButton::new(&icons::LAYOUT_RIGHT)
                .variant(IconButtonVariant::GhostMuted)
                .help(if is_connected {
                    "New chat in split pane"
                } else {
                    "Split pane right"
                })
                .shortcut("cmd+\\")
                .on_press(|app: &mut AppState| {
                    if app.active_connection().is_connected() {
                        app.create_new_session_in_split();
                    } else {
                        app.split_focused_pane(DockAxis::Horizontal);
                    }
                })
                .build(k)
                .key("tb-split"),
        )
        .trailing(
            IconButton::new(&icons::MAGNIFYING_GLASS)
                .variant(IconButtonVariant::GhostMuted)
                .help("Command Palette")
                .shortcut("cmd+k")
                .on_press(|app: &mut AppState| {
                    app.palette_query = rune::TextEdit::new("");
                    app.active_modal = Some(ActiveModal::CommandPalette);
                })
                .build(k)
                .key("tb-palette"),
        )
        .trailing(
            IconButton::new(&icons::FORK)
                .variant(
                    if s.inspector_pane.is_open() && s.inspector_tab == InspectorTab::Activity {
                        IconButtonVariant::Neutral
                    } else {
                        IconButtonVariant::GhostMuted
                    },
                )
                .help("Activity Timeline")
                .on_press(|app: &mut AppState| app.toggle_inspector_tab(InspectorTab::Activity))
                .build(k)
                .key("tb-activity"),
        )
        .trailing(
            IconButton::new(&icons::FILE_TREE)
                .variant(
                    if s.inspector_pane.is_open() && s.inspector_tab == InspectorTab::Files {
                        IconButtonVariant::Neutral
                    } else {
                        IconButtonVariant::GhostMuted
                    },
                )
                .help("Project Files")
                .on_press(|app: &mut AppState| app.toggle_inspector_tab(InspectorTab::Files))
                .build(k)
                .key("tb-files"),
        )
        .trailing(
            IconButton::new(&icons::BRANCH)
                .variant(
                    if s.inspector_pane.is_open() && s.inspector_tab == InspectorTab::GitChanges {
                        IconButtonVariant::Neutral
                    } else {
                        IconButtonVariant::GhostMuted
                    },
                )
                .help("Git Changes")
                .on_press(|app: &mut AppState| app.toggle_inspector_tab(InspectorTab::GitChanges))
                .build(k)
                .key("tb-git"),
        )
        .trailing(
            Button::new("Context")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .icon(&icons::MCP)
                .on_press(|app: &mut AppState| app.open_setup_modal())
                .build(k)
                .key("tb-context"),
        );

    tb
}

fn tab_status(s: &AppState, tab: &WorkspaceTab) -> Option<TabItemStatus> {
    match tab {
        WorkspaceTab::Session {
            connection_id,
            session_id,
            subagent_id,
        } => {
            let conn = s.connections.iter().find(|c| c.id == *connection_id)?;
            let sess = session_id
                .as_deref()
                .and_then(|sid| conn.open_sessions.get(sid))?;
            let thread = sess.thread_for(subagent_id.as_deref());
            if thread.requires_action()
                || !thread.pending_permissions().is_empty()
                || !thread.pending_elicitations().is_empty()
            {
                Some(TabItemStatus::Attention)
            } else if thread.is_running() || (thread.is_replaying() && conn.is_connected()) {
                Some(TabItemStatus::Busy)
            } else if sess.has_unread {
                Some(TabItemStatus::Unread)
            } else {
                None
            }
        }
        WorkspaceTab::File { path } => s
            .file_previews
            .get(path)
            .is_some_and(|v| v.loading)
            .then_some(TabItemStatus::Busy),
        WorkspaceTab::Media { .. } | WorkspaceTab::Diff { .. } => None,
    }
}

/// Apply `f` to the part of a decorated tab that takes the press: its child keyed `pill`.
///
/// `TabItem::decorate` hands out the wrapper around it. Rune passes a `drag_out` set there on to
/// the pill, but not a `drag_payload`, so a drag would never start (Rune fe9b5cf).
fn on_tab_pill(mut tab: El, f: impl FnOnce(El) -> El) -> El {
    match tab
        .children
        .iter()
        .position(|c| c.key_ref() == Some("pill"))
    {
        Some(ix) => {
            let pill = f(tab.children.remove(ix));
            tab.children.insert(ix, pill);
            tab
        }
        None => f(tab),
    }
}

fn render_pane_header(s: &AppState, pane_id: PaneId, is_focused: bool, k: &Kit) -> El {
    let pane_count = s.workspace.pane_count();
    let Some(group) = s.workspace.pane(pane_id) else {
        return el().key(format!("pane-header-{pane_id}"));
    };
    let closable = pane_count > 1 || group.tabs.len() > 1;
    let lone_tab = group.tabs.len() <= 1;
    let active_key = group.active_tab_strip_key(pane_id);
    let items: Vec<TabItem<'_, AppState>> = group
        .tabs
        .iter()
        .enumerate()
        .filter_map(|(ix, tab)| {
            let key = group.tab_strip_key(pane_id, ix)?;
            let tab_id = *group.tab_ids.get(ix)?;
            let title = s.tab_title(tab);
            let icon_ref = match tab {
                WorkspaceTab::Session { subagent_id, .. } => {
                    if subagent_id.is_some() {
                        &icons::BRANCH
                    } else {
                        &icons::BUBBLE_5
                    }
                }
                WorkspaceTab::File { path } => {
                    if path
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("excalidraw"))
                    {
                        &icons::PENCIL_LINE
                    } else {
                        &icons::FILE_DOCUMENT
                    }
                }
                WorkspaceTab::Media { .. } => &icons::PHOTO,
                WorkspaceTab::Diff { .. } => &icons::REVIEW,
            };
            let drag_title = title.clone();
            Some(
                TabItem::new(key, title)
                    .icon(icon_ref)
                    .status(tab_status(s, tab))
                    .closable(closable)
                    .drag_out(true)
                    .decorate(move |tab_el, _| {
                        on_tab_pill(tab_el, |pill| {
                            pill.drag_payload(WorkspaceDragPayload::Tab {
                                pane_id,
                                tab_id,
                                lone_tab,
                            })
                            .drag_preview_label(drag_title)
                            .drag_ghost_offset(10.0, 10.0)
                        })
                    }),
            )
        })
        .collect();

    let header_bg = if is_focused {
        k.c.layer_01
    } else {
        k.c.bg_deep
    };

    let new_tab_btn = IconButton::new(&icons::PLUS_SMALL)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help("New chat tab")
        .on_press(move |app: &mut AppState| {
            app.create_new_session_in_tab(pane_id);
        })
        .build(k)
        .key(format!("pane-new-tab-{pane_id}"));

    let strip = TabStrip::new(format!("pane-tabs-{pane_id}"), TabOrientation::Horizontal)
        .tabs(items)
        .active(active_key.as_deref())
        .viewport_width((group.strip_width > 1.0).then_some(group.strip_width))
        .row_height(26.0)
        .fill(header_bg)
        .trailing_action(new_tab_btn)
        .trailing_width(24.0)
        .drag_state(&group.tab_drag, move |app: &mut AppState| {
            app.workspace.pane_drag_mut(pane_id)
        })
        .on_select(move |app: &mut AppState, tab_key, _| {
            app.select_pane_tab_by_key(pane_id, tab_key);
        })
        .on_close(move |app: &mut AppState, tab_key, _| {
            app.close_pane_tab_by_key(pane_id, tab_key);
        })
        .on_reorder(move |app: &mut AppState, ev, _| {
            if let Some(g) = app.workspace.pane_mut(pane_id) {
                g.reorder(&ev);
                app.save_workspace_layout();
            }
        })
        .build(k)
        .accepts_payload(|_: &AppState, payload: &DragPayload| {
            payload.downcast_ref::<WorkspaceDragPayload>().is_some()
        })
        .on_payload_hover(move |app: &mut AppState, hover, tx| {
            let drag = app.workspace.pane_drag_mut(pane_id);
            if hover.left() {
                let had_gap = drag.incoming_slot().is_some();
                drag.set_incoming(None);
                if !had_gap {
                    tx.live_only();
                }
            } else if let Some(pt) = hover.point() {
                drag.set_incoming(Some([pt.window_x, pt.window_y]));
            } else {
                tx.live_only();
            }
        })
        .on_payload_drop_as(
            move |app: &mut AppState, payload: &WorkspaceDragPayload, _, _| {
                let drag = app.workspace.pane_drag_mut(pane_id);
                let slot = drag.incoming_slot();
                drag.set_incoming(None);
                app.handle_tab_strip_drop(pane_id, payload, slot);
            },
        );

    let strip_wrap = el()
        .key(format!("pane-tabs-wrap-{pane_id}"))
        .grow(1.0)
        .min_w(0.0)
        .on_layout_tx(move |app: &mut AppState, [_, _, w, _], tx| {
            if let Some(g) = app.workspace.pane_mut(pane_id)
                && (g.strip_width - w).abs() > 0.5
            {
                g.strip_width = w;
                return;
            }
            tx.live_only();
        })
        .child(strip);

    let mut actions = row()
        .key(format!("pane-actions-{pane_id}"))
        .center_y()
        .gap(2.0)
        .child(
            IconButton::new(&icons::LAYOUT_RIGHT)
                .variant(IconButtonVariant::GhostMuted)
                .help("Split Right")
                .on_press(move |app: &mut AppState| {
                    app.split_pane(pane_id, DockAxis::Horizontal);
                })
                .build(k)
                .key(format!("pane-split-right-{pane_id}")),
        )
        .child(
            IconButton::new(&icons::LAYOUT_BOTTOM)
                .variant(IconButtonVariant::GhostMuted)
                .help("Split Down")
                .on_press(move |app: &mut AppState| {
                    app.split_pane(pane_id, DockAxis::Vertical);
                })
                .build(k)
                .key(format!("pane-split-down-{pane_id}")),
        );

    if pane_count > 1 {
        let is_maximized = s.workspace.is_pane_maximized(pane_id);
        actions = actions
            .child(
                IconButton::new(if is_maximized {
                    &icons::COLLAPSE
                } else {
                    &icons::EXPAND
                })
                .variant(if is_maximized {
                    IconButtonVariant::Neutral
                } else {
                    IconButtonVariant::GhostMuted
                })
                .help(if is_maximized {
                    "Restore Pane"
                } else {
                    "Maximize Pane"
                })
                .on_press(move |app: &mut AppState| {
                    app.toggle_maximize_pane(pane_id);
                })
                .build(k)
                .key(format!("pane-maximize-{pane_id}")),
            )
            .child(
                IconButton::new(&icons::CLOSE_SMALL)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Close Pane")
                    .on_press(move |app: &mut AppState| {
                        app.close_workspace_pane(pane_id);
                    })
                    .build(k)
                    .key(format!("pane-close-{pane_id}")),
            );
    }

    let focus_bar = el()
        .key(format!("pane-focus-bar-{pane_id}"))
        .w_full()
        .h(2.0)
        .fill(if is_focused {
            k.c.icon_accent
        } else {
            k.alpha(k.c.icon_accent, 0.0)
        });

    col()
        .key(format!("pane-header-{pane_id}"))
        .w_full()
        .fill(header_bg)
        .child(focus_bar)
        .child(
            row()
                .key(format!("pane-header-row-{pane_id}"))
                .w_full()
                .h(32.0)
                .px(6.0)
                .center_y()
                .gap(4.0)
                .child(strip_wrap)
                .child(actions),
        )
        .child(
            el().key(format!("pane-header-sep-{pane_id}"))
                .w_full()
                .h(1.0)
                .fill(k.c.border_muted),
        )
}

fn render_session_pane_body(s: &AppState, pane_id: PaneId, k: &Kit, layer: &mut Vec<El>) -> El {
    let target = s.pane_target(pane_id);
    let conn = target.connection(s);
    let show_connect = !conn.is_connected() && !conn.is_auth_required();
    let viewed_sub = target.effective_subagent_id(s).map(str::to_string);

    let mut content = col()
        .key(target.key("main-pane"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .padding(12.0)
        .gap(10.0)
        .fill(k.c.bg_base);

    if show_connect {
        content = content.child(transcript::render_connect_bar(s, &target, k));
    }

    let sub_footer = if let Some(sub_sid) = viewed_sub.as_deref() {
        let (hdr, ftr) = transcript::render_subagent_chrome(s, &target, sub_sid, k);
        content = content.child(hdr);
        Some(ftr)
    } else {
        None
    };

    let show_overview = viewed_sub.is_none()
        && target.session(s).view_mode == agentpool_core::settings::ChatViewMode::Overview
        && !target
            .session(s)
            .thread_for(viewed_sub.as_deref())
            .entries()
            .is_empty();

    if let Some(mode_bar) = overview::render_mode_bar(s, &target, k) {
        content = content.child(mode_bar);
    }

    if let Some(search) = transcript::render_search_bar(s, &target, k) {
        content = content.child(search);
    }

    if show_overview {
        content = content.child(overview::render_overview(s, &target, k));
    } else {
        content = content.child(timeline::render_transcript(s, &target, k, layer));
    }

    if let Some(ov) = overlays::render_overlays_stack(s, &target, k) {
        content = content.child(ov);
    }

    if let Some(ftr) = sub_footer {
        content = content.child(ftr);
    } else {
        content = content.child(composer::render_composer(s, &target, k, layer));
    }

    // In Transcript mode, the turn strip tucks under the composer into the pane's bottom padding.
    // In Overview mode, the synced telemetry + turn band at the top replaces it.
    if !show_overview && let Some(strip) = turn_strip::render_turn_strip(s, &target, k, layer) {
        content = content.pb(2.0).child(
            el().key(target.key("turn-strip-wrap"))
                .w_full()
                .mt(-6.0)
                .px(10.0)
                .child(strip),
        );
    }

    content
}

fn render_pane(
    s: &AppState,
    pane_id: PaneId,
    reduced_motion: bool,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let show_chrome = s.workspace.show_pane_chrome(pane_id);
    let pane_count = s.workspace.pane_count();
    let is_focused = s.workspace.focused_pane == pane_id;

    let active_tab_info = s
        .workspace
        .pane(pane_id)
        .and_then(|g| Some((g.active_tab()?, g.active_tab_id()?)));

    let content = match active_tab_info {
        Some((WorkspaceTab::File { path }, tab_id)) => {
            workspace_tabs::render_file_tab(s, pane_id, tab_id, path, k)
        }
        Some((
            WorkspaceTab::Media {
                title,
                image,
                bytes,
                zoom,
            },
            tab_id,
        )) => workspace_tabs::render_media_tab(
            s,
            pane_id,
            tab_id,
            title,
            image,
            bytes.as_ref(),
            zoom,
            reduced_motion,
            k,
        ),
        Some((
            WorkspaceTab::Diff {
                title,
                patch,
                state,
            },
            tab_id,
        )) => workspace_tabs::render_diff_tab(s, pane_id, tab_id, title, patch, state, k),
        _ => render_session_pane_body(s, pane_id, k, layer),
    };

    if !show_chrome {
        return content.h_full();
    }

    let mut pane_shell = col()
        .key(format!("pane-shell-{pane_id}"))
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .fill(k.c.bg_base)
        .child(render_pane_header(s, pane_id, is_focused, k))
        .child(content);

    if pane_count > 1 {
        pane_shell = pane_shell.on_any_press(move |app: &mut AppState, _, p, tx| {
            let inside = p.x >= 0.0 && p.y >= 0.0 && p.x <= p.w && p.y <= p.h;
            if inside && app.workspace.focused_pane != pane_id {
                app.focus_pane(pane_id);
            } else {
                tx.live_only();
            }
        });
    }

    pane_shell
}

pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    let system_dark = cx.system_dark();
    let dark = s.is_dark(system_dark);
    let reduced_motion = cx.is_reduced_motion();
    let k = rune_theme_opencode::kit(dark);
    let layer_cell = RefCell::new(Vec::<El>::new());

    let dock = Dock::new(&s.workspace.layout, |&pane_id| {
        let mut pane_layer = layer_cell.borrow_mut();
        render_pane(s, pane_id, reduced_motion, k, &mut pane_layer)
    })
    .key("workspace-dock")
    .pane_key(|id| format!("workspace-pane-{id}"))
    .min_pane_size(260.0)
    .outer_edge_band(20.0)
    .divider_width(1.0)
    .handle_size(6.0)
    .divider_color(k.c.border_muted)
    .active_divider_color(k.c.border_focus)
    .on_ratio_change(|app: &mut AppState, path, ratio| {
        app.workspace.set_ratio(&path, ratio);
        app.sync_workspace_layout_to_settings();
    })
    .on_divider_double_press(|app: &mut AppState, path| {
        app.workspace.reset_ratio(&path);
        app.save_workspace_layout();
    })
    .on_drop_with_source(
        |payload: &WorkspaceDragPayload| match payload {
            WorkspaceDragPayload::Tab {
                pane_id,
                lone_tab: true,
                ..
            } => Some(*pane_id),
            _ => None,
        },
        |app: &mut AppState, payload: &WorkspaceDragPayload, target, _| {
            app.handle_workspace_drop(payload, target);
        },
    )
    .build(k)
    // Alt+Up / Alt+Down step through turns in the focused pane, also while the composer has focus.
    .on_key_preview(turn_strip::on_key);

    let mut layer = layer_cell.into_inner();

    let split = SplitView::new(dock)
        .sidebar(
            &s.sidebar_pane,
            |app: &mut AppState| &mut app.sidebar_pane,
            sidebar::render_sidebar(s, k),
        )
        .sidebar_peek(SidebarPeek::new())
        .reduced_motion(cx.is_reduced_motion())
        .inspector(
            &s.inspector_pane,
            |app: &mut AppState| &mut app.inspector_pane,
            inspector::render_inspector(s, k),
        )
        .toolbar(build_toolbar(s, k))
        .build(k);

    modals::mount_active_modal(s, k, &mut layer);

    if let Some(lb) = &s.lightbox {
        let (ww, wh) = cx.window_size();
        let natural = lb.image.intrinsic_size().unwrap_or([800.0, 600.0]);
        let preview = Preview::new(
            |app: &mut AppState| &mut app.image_zoom,
            natural,
            el().pixels(lb.image.pixels()),
        )
        .on_close(|app: &mut AppState, _| app.lightbox = None)
        .build(&s.image_zoom, k, [ww, wh], false);
        layer.push(preview);
    }

    let shell = col()
        .key("app-shell")
        .w_full()
        .h_full()
        .fill(k.c.page)
        .child(
            el().key("split-wrap")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(split),
        )
        .child(status_bar::render_status_bar(s, k));

    root(shell, layer)
}
