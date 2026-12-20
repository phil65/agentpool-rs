use agentpool_core::thread::ExportFormat;
use rune::{Cursor, El, ScrollSpec, col, el, row, text};
use rune_kit::{Dialog, Kit, TextInput, shell::DockAxis};

use crate::state::{AppState, InspectorTab};

type PaletteAction = (&'static str, &'static str, Box<dyn Fn(&mut AppState)>);

pub(super) fn render_command_palette(s: &AppState, k: &Kit, layer: &mut Vec<El>) {
    let q = s.palette_query.text.trim().to_ascii_lowercase();
    let is_connected = s.active_connection().is_connected();

    let mut actions: Vec<PaletteAction> = vec![
        (
            "New Agent Connection",
            "Open a parallel ACP connection",
            Box::new(|app| {
                app.add_connection();
                app.active_modal = None;
            }),
        ),
        (
            "Manage ACP Agents & Registry",
            "Edit local/remote profiles or browse the ACP Registry",
            Box::new(|app| app.open_agents_modal()),
        ),
        (
            "Session Context & MCP Servers",
            "Configure system prompt, workspace MCP, and MCP servers",
            Box::new(|app| app.open_setup_modal()),
        ),
        (
            "Application Settings",
            "Theme, notifications, session grouping, and voice input",
            Box::new(|app| app.open_settings_modal()),
        ),
        (
            "Split Right",
            "Split the focused pane horizontally with a side-by-side pane",
            Box::new(|app| {
                app.split_focused_pane(DockAxis::Horizontal);
                app.active_modal = None;
            }),
        ),
        (
            "Split Down",
            "Split the focused pane vertically with a stacked pane",
            Box::new(|app| {
                app.split_focused_pane(DockAxis::Vertical);
                app.active_modal = None;
            }),
        ),
        (
            if s.focused_pane_target().session(s).view_mode
                == agentpool_core::settings::ChatViewMode::Overview
            {
                "Switch to Transcript View"
            } else {
                "Switch to Run Overview"
            },
            "Toggle between phase-aware Run Overview and full linear Transcript (Cmd/Ctrl+Shift+O)",
            Box::new(|app| {
                let target = app.focused_pane_target();
                let sess = target.session_mut(app);
                sess.view_mode = match sess.view_mode {
                    agentpool_core::settings::ChatViewMode::Overview => {
                        agentpool_core::settings::ChatViewMode::Transcript
                    }
                    agentpool_core::settings::ChatViewMode::Transcript => {
                        agentpool_core::settings::ChatViewMode::Overview
                    }
                };
                app.active_modal = None;
            }),
        ),
        (
            if s.workspace.is_maximized() {
                "Restore Maximized Pane"
            } else {
                "Maximize Focused Pane"
            },
            "Toggle full-workspace focus on the active split pane (Cmd/Ctrl+Shift+Z)",
            Box::new(|app| {
                app.toggle_maximize_focused_pane();
                app.active_modal = None;
            }),
        ),
        (
            "Close Pane / Tab",
            "Close the active tab or collapse the focused split pane",
            Box::new(|app| {
                app.close_active_tab_in_focused_pane();
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Sidebar",
            "Show or hide the sessions sidebar",
            Box::new(|app| {
                app.toggle_sidebar();
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Current Folder Sessions Only",
            "Filter sidebar sessions to the active workspace directory",
            Box::new(|app| {
                app.toggle_filter_cwd();
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Activity Timeline",
            "View branching git-graph timeline of agent & subagent activity",
            Box::new(|app| {
                app.toggle_inspector_tab(InspectorTab::Activity);
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Debug Log Inspector",
            "Inspect live ACP JSON-RPC traffic",
            Box::new(|app| {
                app.toggle_inspector_tab(InspectorTab::DebugLog);
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Project Files",
            "Browse workspace files and attach to prompts",
            Box::new(|app| {
                app.toggle_inspector_tab(InspectorTab::Files);
                app.active_modal = None;
            }),
        ),
        (
            "Toggle Git Changes",
            "Inspect modified files and unified diffs",
            Box::new(|app| {
                app.toggle_inspector_tab(InspectorTab::GitChanges);
                app.active_modal = None;
            }),
        ),
        (
            "Export Transcript (Markdown)",
            "Write active session transcript as .md",
            Box::new(|app| {
                app.export_active_transcript(ExportFormat::Markdown);
                app.active_modal = None;
            }),
        ),
        (
            "Export Transcript (JSON)",
            "Write active session transcript as .json",
            Box::new(|app| {
                app.export_active_transcript(ExportFormat::Json);
                app.active_modal = None;
            }),
        ),
    ];

    if s.workspace
        .focused_group()
        .is_some_and(|g| g.tabs.len() > 1)
    {
        actions.insert(
            4,
            (
                "Next Tab",
                "Switch to the next tab in the focused pane (Ctrl+Tab / Cmd+Shift+])",
                Box::new(|app| {
                    app.cycle_tab_in_focused_pane(1);
                    app.active_modal = None;
                }),
            ),
        );
        actions.insert(
            5,
            (
                "Previous Tab",
                "Switch to the previous tab in the focused pane (Ctrl+Shift+Tab / Cmd+Shift+[)",
                Box::new(|app| {
                    app.cycle_tab_in_focused_pane(-1);
                    app.active_modal = None;
                }),
            ),
        );
    }

    if is_connected {
        actions.insert(
            0,
            (
                "New Session",
                "Start a fresh ACP session",
                Box::new(|app| {
                    app.create_new_session();
                    app.active_modal = None;
                }),
            ),
        );
        actions.insert(
            1,
            (
                "New Session in Split",
                "Open a fresh ACP chat side-by-side in a split pane",
                Box::new(|app| {
                    app.create_new_session_in_split();
                    app.active_modal = None;
                }),
            ),
        );
        actions.insert(
            2,
            (
                "Fork Active Session",
                if s.can_fork_active_session() {
                    "Branch conversation history into a new session"
                } else {
                    "Send a message and wait for the turn to finish before forking"
                },
                Box::new(|app| {
                    app.fork_active_session();
                    app.active_modal = None;
                }),
            ),
        );
    }

    let mut list = col().key("palette-list").w_full().gap(2.0);
    let mut shown = 0usize;
    for (ix, (label, desc, handler)) in actions.into_iter().enumerate() {
        if !q.is_empty()
            && !label.to_ascii_lowercase().contains(&q)
            && !desc.to_ascii_lowercase().contains(&q)
        {
            continue;
        }
        shown += 1;
        let disabled = label == "Fork Active Session" && !s.can_fork_active_session();
        let shortcut = match label {
            "New Session" => Some(if cfg!(target_os = "macos") {
                "⌘N"
            } else if cfg!(target_os = "linux") {
                "Super+N"
            } else {
                "Ctrl+N"
            }),
            "Split Right" => Some(if cfg!(target_os = "macos") {
                "⌘\\"
            } else if cfg!(target_os = "linux") {
                "Super+\\"
            } else {
                "Ctrl+\\"
            }),
            "Split Down" => Some(if cfg!(target_os = "macos") {
                "⇧⌘\\"
            } else if cfg!(target_os = "linux") {
                "Super+Shift+\\"
            } else {
                "Ctrl+Shift+\\"
            }),
            "Close Pane / Tab" => Some(if cfg!(target_os = "macos") {
                "⌘W"
            } else if cfg!(target_os = "linux") {
                "Super+W"
            } else {
                "Ctrl+W"
            }),
            "Toggle Sidebar" => Some(if cfg!(target_os = "macos") {
                "⌘B"
            } else if cfg!(target_os = "linux") {
                "Super+B"
            } else {
                "Ctrl+B"
            }),
            "Application Settings" => Some(if cfg!(target_os = "macos") {
                "⌘,"
            } else if cfg!(target_os = "linux") {
                "Super+,"
            } else {
                "Ctrl+,"
            }),
            _ => None,
        };
        let mut item = row()
            .key(format!("pal-item-{ix}"))
            .role("button")
            .label(label)
            .help(desc)
            .tab_index(0)
            .cursor(Cursor::Pointer)
            .w_full()
            .h(48.0)
            .px(10.0)
            .center_y()
            .gap(10.0)
            .radius(k.radius.sm)
            .hover_fill(k.c.hover)
            .on_press(move |app: &mut AppState| {
                if !disabled {
                    handler(app);
                }
            })
            .child(
                col()
                    .key(format!("pal-text-{ix}"))
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(2.0)
                    .child(
                        text(label)
                            .font(k.ty.small_medium)
                            .color(k.c.text_base)
                            .truncate(),
                    )
                    .child(text(desc).font(k.ty.small).color(k.c.text_muted).truncate()),
            );
        if let Some(shortcut) = shortcut {
            item = item.child(
                el().key(format!("pal-shortcut-{ix}"))
                    .px(6.0)
                    .py(3.0)
                    .radius(k.radius.sm)
                    .fill(k.c.layer_02)
                    .child(text(shortcut).font(k.ty.small).color(k.c.text_muted)),
            );
        }
        list = list.child(item.opacity(if disabled { 0.5 } else { 1.0 }));
    }

    if shown == 0 {
        list = list.child(
            text("No matching commands")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }

    Dialog::new("dialog-command-palette", "Command Palette")
        .open(true)
        .width(620.0)
        .height(480.0)
        .body_scrollable(false)
        .click_outside(true)
        .on_close(|app: &mut AppState| app.active_modal = None)
        .child(
            col()
                .key("palette-body")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .gap(8.0)
                .child(
                    TextInput::new(&s.palette_query)
                        .width(None)
                        .placeholder("Type a command…")
                        .on_edit(|app: &mut AppState| &mut app.palette_query)
                        .build(k),
                )
                .child(list.grow(1.0).min_h(0.0).scroll(ScrollSpec {
                    stick_bottom: false,
                })),
        )
        .build(k, layer);
}
