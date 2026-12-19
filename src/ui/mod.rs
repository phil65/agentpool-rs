//! Root Rune view assembling `SplitView` (sidebar, toolbar, main transcript/composer pane,
//! optional right inspector), bottom status bar, and overlay/modal layer.

pub mod activity;
pub mod composer;
pub mod inspector;
pub mod mcp_registry;
pub mod modals;
pub mod overlays;
pub mod row_height;
pub mod session_rail;
pub mod sidebar;
pub mod sketch;
pub mod status_bar;
pub mod timeline;
pub mod transcript;
pub mod turn_strip;

use agentpool_core::services::agent::{ConfigCategoryUi, ConfigOptionKindUi, ConnectionStatus};
use rune::{Cx, El, col, el, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, Preview, root,
    shell::{SidebarPeek, SplitView, Toolbar},
};
use rune_theme_opencode::icons;

use crate::state::{ActiveModal, AppState, InspectorTab};

fn build_toolbar(s: &AppState, k: &Kit, system_dark: bool) -> Toolbar {
    let conn = s.active_connection();
    let model_name = conn
        .active_session()
        .thread
        .config_options()
        .iter()
        .find_map(|opt| {
            if opt.category != ConfigCategoryUi::Model {
                return None;
            }
            let ConfigOptionKindUi::Select {
                current_value,
                options,
            } = &opt.kind
            else {
                return None;
            };
            options
                .iter()
                .find(|choice| &choice.value == current_value)
                .map(|choice| choice.name.as_str())
        });
    let picker_label_full = match model_name {
        Some(model) => format!("{} · {model}", conn.display_name()),
        None => conn.display_name(),
    };
    let picker_label = if picker_label_full.chars().count() > 38 {
        format!(
            "{}…",
            picker_label_full.chars().take(37).collect::<String>()
        )
    } else {
        picker_label_full.clone()
    };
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

    tb = tb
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
        )
        .trailing(
            Button::new(picker_label)
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .icon(&icons::MODELS)
                .help(format!("Choose agent and model · {picker_label_full}"))
                .on_press(|app: &mut AppState| app.open_agent_picker())
                .build(k)
                .key("tb-agents"),
        );

    if conn.is_connected() && conn.capabilities.can_llm_providers {
        tb = tb.trailing(
            Button::new("Providers")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .icon(&icons::PROVIDERS)
                .on_press(|app: &mut AppState| {
                    app.active_modal = Some(ActiveModal::Providers);
                })
                .build(k)
                .key("tb-providers"),
        );
    }

    if conn.is_connected() || conn.is_auth_required() {
        tb = tb.trailing(
            Button::new("Disconnect")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| app.disconnect_active())
                .build(k)
                .key("tb-disconnect"),
        );
    }

    tb = tb
        .trailing(
            IconButton::new(&icons::SETTINGS_GEAR)
                .variant(IconButtonVariant::GhostMuted)
                .help("Settings")
                .on_press(|app: &mut AppState| app.open_settings_modal())
                .build(k)
                .key("tb-settings"),
        )
        .trailing(
            IconButton::new(&icons::APPEARANCE)
                .variant(IconButtonVariant::GhostMuted)
                .help("Toggle Light/Dark Theme")
                .on_press(move |app: &mut AppState| app.toggle_theme(system_dark))
                .build(k)
                .key("tb-theme"),
        );

    tb
}

pub fn view(s: &AppState, cx: &mut Cx<AppState>) -> El {
    let system_dark = cx.system_dark();
    let dark = s.is_dark(system_dark);
    let k = rune_theme_opencode::kit(dark);
    let mut layer: Vec<El> = Vec::new();

    let conn = s.active_connection();
    let session = conn.active_session();
    let show_connect = !conn.is_connected() && !conn.is_auth_required();
    let viewed_sub = session.viewed_subagent_id.clone();

    let mut main_pane = col()
        .key("main-pane")
        .w_full()
        .h_full()
        .padding(12.0)
        .gap(10.0)
        .fill(k.c.bg_base)
        // Alt+Up / Alt+Down step through turns, also while the composer has focus.
        .on_key_preview(session_rail::on_key);

    if show_connect {
        main_pane = main_pane.child(transcript::render_connect_bar(s, k));
    }

    let sub_footer = if let Some(sub_sid) = viewed_sub.as_deref() {
        let (hdr, ftr) = transcript::render_subagent_chrome(s, sub_sid, k);
        main_pane = main_pane.child(hdr);
        Some(ftr)
    } else {
        None
    };

    if let Some(search) = transcript::render_search_bar(s, k) {
        main_pane = main_pane.child(search);
    }

    main_pane = main_pane.child(timeline::render_transcript(s, k, &mut layer));

    if let Some(ov) = overlays::render_overlays_stack(s, k) {
        main_pane = main_pane.child(ov);
    }

    if let Some(ftr) = sub_footer {
        main_pane = main_pane.child(ftr);
    } else {
        main_pane = main_pane.child(composer::render_composer(s, k, &mut layer));
    }

    // The turn strip tucks under the composer, into the pane's bottom padding.
    if let Some(strip) = turn_strip::render_turn_strip(s, k, &mut layer) {
        main_pane = main_pane.pb(2.0).child(
            el().key("turn-strip-wrap")
                .w_full()
                .mt(-6.0)
                .px(10.0)
                .child(strip),
        );
    }

    let split = SplitView::new(main_pane)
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
        .toolbar(build_toolbar(s, k, system_dark))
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
