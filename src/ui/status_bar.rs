//! Bottom status bar: connection indicator, agent/cwd, auth badge, usage readout, and inspector toggle.

use std::hash::{DefaultHasher, Hash, Hasher};

use agentpool_core::{
    services::agent::{AuthStateUi, ConnectionStatus, QuotaMeterUi, QuotaPoolStateUi, QuotaPoolUi},
    usage::{UsageSeverity, UsageSnapshot},
};
use rune::{El, SurfaceFit, col, el, row, spacer, text};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit, ProgressCircle};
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
    for quota_conn in s
        .connections
        .iter()
        .filter(|conn| !conn.delegated && (conn.active_profile_id.is_some() || conn.is_connected()))
    {
        quota_conn.id.hash(&mut h);
        std::mem::discriminant(&quota_conn.status).hash(&mut h);
        quota_conn.last_error.hash(&mut h);
        quota_conn.display_name().hash(&mut h);
        quota_conn.active_profile_id.hash(&mut h);
        quota_conn
            .active_profile_id
            .as_ref()
            .is_some_and(|id| s.agent_picker_icons.contains_key(id))
            .hash(&mut h);
        if quota_conn.is_connected() {
            quota_conn.capabilities.can_quota.hash(&mut h);
            // Quota percentages are floating point, so hash their bit patterns explicitly.
            if let Some(pools) = &quota_conn.quota {
                pools.len().hash(&mut h);
                for pool in pools {
                    pool.id.hash(&mut h);
                    pool.label.hash(&mut h);
                    pool.description.hash(&mut h);
                    pool.state.map(|state| state as u8).hash(&mut h);
                    for meter in &pool.meters {
                        meter.id.hash(&mut h);
                        meter.label.hash(&mut h);
                        meter.used_percent.map(f64::to_bits).hash(&mut h);
                        meter.used.map(f64::to_bits).hash(&mut h);
                        meter.limit.map(f64::to_bits).hash(&mut h);
                        meter.remaining.map(f64::to_bits).hash(&mut h);
                        meter.unit.hash(&mut h);
                        meter.window.hash(&mut h);
                        meter.resets_at.hash(&mut h);
                        meter.status.map(|status| status as u8).hash(&mut h);
                    }
                }
            }
        }
    }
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

    let mut quota_strip = row()
        .key("status-quotas")
        .center_y()
        .gap(6.0)
        .max_w(700.0)
        .shrink()
        .min_w(0.0)
        .scroll_x();
    if s.connections
        .iter()
        .any(|conn| !conn.delegated && (conn.active_profile_id.is_some() || conn.is_connected()))
    {
        quota_strip = quota_strip.child(
            text("Limits")
                .key("status-quota-heading")
                .font(k.ty.small)
                .color(k.c.text_faint),
        );
    }
    for quota_conn in s
        .connections
        .iter()
        .filter(|conn| !conn.delegated && (conn.active_profile_id.is_some() || conn.is_connected()))
    {
        let provider_name = quota_conn.display_name();
        let icon = quota_conn
            .active_profile_id
            .as_ref()
            .and_then(|id| s.agent_picker_icons.get(id));
        let icon_el = if let Some(image) = icon {
            el().size(14.0, 14.0)
                .pixels_fit(image.pixels(), SurfaceFit::Fit)
        } else {
            text(provider_name.chars().next().unwrap_or('?').to_string())
                .font(k.ty.small_medium)
                .color(k.c.text_muted)
        };
        let mut group = row()
            .key(format!("status-quota-{}", quota_conn.id))
            .center_y()
            .gap(4.0)
            .child(icon_el.key("status-quota-icon").help(provider_name.clone()));
        if !quota_conn.is_connected() {
            let (label, explanation) = match &quota_conn.status {
                ConnectionStatus::Connecting(_) => ("…", format!("Connecting to {provider_name}")),
                ConnectionStatus::AuthRequired { .. } => (
                    "Sign in",
                    format!("{provider_name} requires authentication."),
                ),
                ConnectionStatus::Disconnected => (
                    "Offline",
                    quota_conn
                        .last_error
                        .clone()
                        .unwrap_or_else(|| format!("{provider_name} is disconnected.")),
                ),
                ConnectionStatus::Connected { .. } => unreachable!(),
            };
            group = group.child(
                text(label)
                    .key("status-quota-connection-state")
                    .font(k.ty.small)
                    .color(k.c.text_faint)
                    .help(explanation),
            );
            quota_strip = quota_strip.child(group);
            continue;
        }
        let mut has_quota_meters = false;
        if let Some(pools) = &quota_conn.quota {
            let meters: Vec<_> = pools
                .iter()
                .flat_map(|pool| pool.meters.iter().map(move |meter| (pool, meter)))
                .collect();
            if !meters.is_empty() {
                has_quota_meters = true;
                for (pool, meter) in meters.iter().take(3) {
                    let percent = quota_used_percent(meter);
                    let label = meter.label.as_deref().unwrap_or(&meter.id);
                    let compact = if label.chars().count() > 14 {
                        format!("{}…", label.chars().take(13).collect::<String>())
                    } else {
                        label.to_string()
                    };
                    let percent_label = percent
                        .map(|value| {
                            format!("{}% left", (100.0 - value).clamp(0.0, 100.0).round() as u32)
                        })
                        .or_else(|| {
                            meter.remaining.map(|remaining| {
                                meter.unit.as_ref().map_or_else(
                                    || format!("{remaining} left"),
                                    |unit| format!("{remaining} {unit} left"),
                                )
                            })
                        })
                        .unwrap_or_else(|| "—".to_string());
                    let color = if matches!(
                        pool.state,
                        Some(QuotaPoolStateUi::Exhausted | QuotaPoolStateUi::Unavailable)
                    ) || meter.status.is_some_and(|status| {
                        matches!(
                            status,
                            agentpool_core::services::agent::QuotaMeterStatusUi::Exceeded
                        )
                    }) || percent.is_some_and(|value| value >= 95.0)
                    {
                        k.c.danger.fg
                    } else if percent.is_some_and(|value| value >= 80.0)
                        || meter.status.is_some_and(|status| {
                            matches!(
                                status,
                                agentpool_core::services::agent::QuotaMeterStatusUi::Warning
                            )
                        })
                    {
                        k.c.warning.fg
                    } else {
                        k.c.text_muted
                    };
                    group = group.child(
                        row()
                            .key(format!("quota-meter-{}-{}", pool.id, meter.id))
                            .center_y()
                            .gap(4.0)
                            .help(format!("{provider_name}\n{}", quota_help(pool, meter)))
                            .child(
                                ProgressCircle::new(
                                    percent.unwrap_or(0.0).clamp(0.0, 100.0) as f32 / 100.0,
                                )
                                .size(14.0)
                                .build(k),
                            )
                            .child(
                                text(format!("{compact} {percent_label}"))
                                    .font(k.ty.small)
                                    .color(color),
                            ),
                    );
                }
                if meters.len() > 3 {
                    group = group.child(
                        text(format!("+{}", meters.len() - 3))
                            .key("status-quota-more")
                            .font(k.ty.small)
                            .color(k.c.text_muted)
                            .help(
                                meters
                                    .iter()
                                    .skip(3)
                                    .map(|(pool, meter)| quota_help(pool, meter))
                                    .collect::<Vec<_>>()
                                    .join("\n\n"),
                            ),
                    );
                }
            }
        }
        if !has_quota_meters {
            let explanation = if quota_conn.capabilities.can_quota {
                format!("{provider_name} has not reported any quota limits.")
            } else {
                format!("{provider_name} does not advertise ACP quota support.")
            };
            group = group.child(
                text("—")
                    .key("status-quota-unavailable")
                    .font(k.ty.small)
                    .color(k.c.text_faint)
                    .help(explanation),
            );
        }
        quota_strip = quota_strip.child(group);
    }
    right = right.child(quota_strip);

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

fn quota_used_percent(meter: &QuotaMeterUi) -> Option<f64> {
    meter
        .used_percent
        .or_else(|| {
            let limit = meter.limit?;
            if limit <= 0.0 {
                return None;
            }
            meter
                .used
                .or_else(|| meter.remaining.map(|left| limit - left))
                .map(|used| used / limit * 100.0)
        })
        .filter(|percent| percent.is_finite())
}

fn quota_help(pool: &QuotaPoolUi, meter: &QuotaMeterUi) -> String {
    let mut lines = vec![format!(
        "{} · {}",
        pool.label.as_deref().unwrap_or(&pool.id),
        meter.label.as_deref().unwrap_or(&meter.id)
    )];
    if let Some(description) = &pool.description {
        lines.push(description.clone());
    }
    if let Some(percent) = quota_used_percent(meter) {
        lines.push(format!("{percent:.0}% used"));
    }
    if let Some(limit) = meter.limit {
        lines.push(format!(
            "Limit: {limit} {}",
            meter.unit.as_deref().unwrap_or("")
        ));
    }
    if let Some(remaining) = meter.remaining {
        lines.push(format!(
            "Remaining: {remaining} {}",
            meter.unit.as_deref().unwrap_or("")
        ));
    }
    if let Some(reset) = &meter.resets_at {
        let local = chrono::DateTime::parse_from_rfc3339(reset)
            .map(|time| {
                time.with_timezone(&chrono::Local)
                    .format("%b %-d, %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|_| reset.clone());
        lines.push(format!("Resets: {local}"));
    }
    if let Some(state) = pool.state
        && state != QuotaPoolStateUi::Available
    {
        lines.push(format!("Pool: {state:?}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inactive_connection_quota_invalidates_status_bar() {
        let mut state = AppState::init();
        crate::demo::scene_full(&mut state);
        let before = status_bar_version(&state, true);
        state.connections[1].quota = Some(vec![QuotaPoolUi {
            id: "plan".into(),
            label: None,
            description: None,
            state: None,
            meters: vec![QuotaMeterUi {
                id: "week".into(),
                label: Some("Weekly".into()),
                used_percent: Some(50.0),
                used: None,
                limit: None,
                remaining: None,
                unit: None,
                window: None,
                resets_at: None,
                status: None,
            }],
        }]);
        assert_ne!(before, status_bar_version(&state, true));
    }

    #[test]
    fn quota_percent_uses_reported_percentage_or_amounts() {
        let meter = QuotaMeterUi {
            id: "credits".into(),
            label: None,
            used_percent: None,
            used: None,
            limit: Some(200.0),
            remaining: Some(50.0),
            unit: Some("credits".into()),
            window: None,
            resets_at: None,
            status: None,
        };
        assert_eq!(quota_used_percent(&meter), Some(75.0));
        assert_eq!(
            quota_used_percent(&QuotaMeterUi {
                used_percent: Some(42.0),
                ..meter
            }),
            Some(42.0)
        );
    }
}
