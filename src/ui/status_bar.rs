//! Bottom status bar: connection indicator, agent/cwd, auth badge, usage readout, and inspector toggle.

use std::hash::{DefaultHasher, Hash, Hasher};

use agentpool_core::{
    services::agent::{AuthStateUi, ConnectionStatus},
    usage::{UsageSeverity, UsageSnapshot},
};
use rune::{El, col, el, row, spacer, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit};
use rune_theme_opencode::icons;

use crate::state::{AppState, InspectorTab};

fn status_bar_version(s: &AppState, dark: bool) -> u64 {
    let mut h = DefaultHasher::new();
    dark.hash(&mut h);
    s.active_connection_id.hash(&mut h);
    s.connections.len().hash(&mut h);
    s.toast.hash(&mut h);
    (s.inspector_pane.is_open() && s.inspector_tab == InspectorTab::DebugLog).hash(&mut h);

    let conn = s.active_connection();
    std::mem::discriminant(&conn.status).hash(&mut h);
    match &conn.status {
        ConnectionStatus::Connected {
            agent_name,
            agent_version,
            ..
        } => {
            agent_name.hash(&mut h);
            agent_version.hash(&mut h);
        }
        ConnectionStatus::Connecting(target) => target.hash(&mut h),
        ConnectionStatus::AuthRequired { agent_name, .. } => agent_name.hash(&mut h),
        ConnectionStatus::Disconnected => {}
    }
    conn.active_session_cwd().hash(&mut h);
    conn.cwd.hash(&mut h);
    conn.debug_log.len().hash(&mut h);
    conn.open_sessions.len().hash(&mut h);
    if let Some(auth) = &conn.auth_status {
        std::mem::discriminant(&auth.state).hash(&mut h);
        let acct = auth
            .accounts
            .iter()
            .find(|a| a.active == Some(true))
            .or_else(|| auth.accounts.first())
            .map(|a| a.label.as_str());
        acct.hash(&mut h);
    }

    let thread = conn.active_session().viewed_thread();
    thread.requires_action().hash(&mut h);
    thread.is_running().hash(&mut h);
    if let Some(snap) = UsageSnapshot::from_thread(thread, conn.is_connected()) {
        std::mem::discriminant(&snap.severity()).hash(&mut h);
        snap.status_bar_label().hash(&mut h);
    }
    h.finish()
}

pub fn render_status_bar(s: &AppState, k: &Kit) -> El {
    let ver = status_bar_version(s, k.dark);
    rune::memo("status-bar-wrap", ver, || render_status_bar_inner(s, k))
}

fn render_status_bar_inner(s: &AppState, k: &Kit) -> El {
    let conn = s.active_connection();
    let thread = conn.active_session().viewed_thread();

    let (dot_color, status_label) = match &conn.status {
        ConnectionStatus::Connected {
            agent_name,
            agent_version,
            ..
        } => {
            let ver = agent_version
                .as_deref()
                .map(|v| format!(" v{v}"))
                .unwrap_or_default();
            let color = if thread.requires_action() {
                k.c.warning.icon
            } else if thread.is_running() {
                k.c.info.icon
            } else {
                k.c.success.icon
            };
            (color, format!("{agent_name}{ver}"))
        }
        ConnectionStatus::Connecting(target) => (k.c.info.icon, format!("Connecting: {target}…")),
        ConnectionStatus::AuthRequired { agent_name, .. } => {
            (k.c.warning.icon, format!("{agent_name} (Sign in required)"))
        }
        ConnectionStatus::Disconnected => (k.c.text_faint, "Disconnected".to_string()),
    };

    let cwd_display = conn
        .active_session_cwd()
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| conn.cwd.display().to_string());

    let auth_badge = conn.auth_status.as_ref().map(|auth| {
        let (variant, label) = match auth.state {
            AuthStateUi::Authenticated => {
                let acct = auth
                    .accounts
                    .iter()
                    .find(|a| a.active == Some(true))
                    .or_else(|| auth.accounts.first())
                    .map(|a| a.label.as_str())
                    .unwrap_or("Signed in");
                (BadgeVariant::Success, acct.to_string())
            }
            AuthStateUi::Unauthenticated => (BadgeVariant::Warning, "Signed out".into()),
            AuthStateUi::NotRequired => (BadgeVariant::Subtle, "No auth".into()),
            AuthStateUi::Unknown => (BadgeVariant::Neutral, "Auth unknown".into()),
        };
        Badge::new(label).variant(variant).build(k)
    });

    let usage_el = UsageSnapshot::from_thread(thread, conn.is_connected()).map(|snap| {
        let variant = match snap.severity() {
            UsageSeverity::Critical => BadgeVariant::Danger,
            UsageSeverity::Warning => BadgeVariant::Warning,
            UsageSeverity::Normal => BadgeVariant::Accent,
            UsageSeverity::Muted => BadgeVariant::Subtle,
        };
        Badge::new(snap.status_bar_label())
            .variant(variant)
            .build(k)
    });

    let log_count = conn.debug_log.len();
    let open_sessions = conn.open_sessions.len();
    let conn_count = s.connections.len();

    let mut left = row()
        .key("status-left")
        .center_y()
        .gap(8.0)
        .child(
            el().key("status-dot")
                .size(7.0, 7.0)
                .radius(4.0)
                .fill(dot_color),
        )
        .child(
            text(status_label)
                .key("status-label")
                .font(k.ty.small_medium)
                .color(k.c.text_base),
        )
        .child(
            text(format!("· {cwd_display}"))
                .key("status-cwd")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );

    if let Some(badge) = auth_badge {
        left = left.child(badge.key("status-auth"));
    }

    if let Some(toast) = &s.toast {
        left = left.child(
            Badge::new(toast.clone())
                .variant(BadgeVariant::Accent)
                .build(k)
                .key("status-toast"),
        );
    }

    let mut right = row().key("status-right").center_y().gap(6.0);
    if conn_count > 1 {
        right = right.child(
            text(format!("{conn_count} agents"))
                .key("status-conns")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }
    if open_sessions > 0 {
        right = right.child(
            text(format!("{open_sessions} open"))
                .key("status-open")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }
    if let Some(u) = usage_el {
        right = right.child(u.key("status-usage"));
    }

    right = right.child(
        Button::new(format!("Logs ({log_count})"))
            .variant(
                if s.inspector_pane.is_open() && s.inspector_tab == InspectorTab::DebugLog {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::GhostMuted
                },
            )
            .control_size(ControlSize::Regular)
            .icon(&icons::CONSOLE)
            .on_press(|app: &mut AppState| app.toggle_inspector_tab(InspectorTab::DebugLog))
            .build(k)
            .key("status-logs"),
    );

    col()
        .key("status-bar-wrap")
        .w_full()
        .fill(k.c.bg_deep)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(
            row()
                .key("status-bar")
                .w_full()
                .h(30.0)
                .px(12.0)
                .center_y()
                .child(left)
                .child(spacer())
                .child(right),
        )
}
