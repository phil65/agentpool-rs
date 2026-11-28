//! Bottom status bar displaying ACP v2 connection, capabilities, activity, live usage, and debug log trigger.

use gpui_kit::{
    Context, ParentElement as _, Styled as _,
    component::{
        ActiveTheme as _, Sizable as _, button::*, h_flex, label::Label, status_bar::StatusBar,
    },
    prelude::FluentBuilder as _,
};

use crate::{chat::ChatAI, services::agent::ConnectionStatus};

pub(crate) fn render_status_bar(chat: &ChatAI, cx: &mut Context<ChatAI>) -> StatusBar {
    let conn = chat.active_connection();
    let log_count = conn.debug_log.read(cx).len();
    let thread = conn.active_session().thread.read(cx);
    let caps = conn.capabilities.clone();
    let open_count = conn.open_sessions.len();
    let total_agents = chat.connections.len();
    let is_replaying = thread.is_replaying();
    let requires_action = thread.requires_action();
    let is_running = thread.is_running();
    let active_title = thread.title().map(str::to_string);
    let usage_text = thread.usage().map(|u| u.format_compact());

    let agents_suffix = if total_agents > 1 {
        format!(" · {total_agents} agents")
    } else {
        String::new()
    };

    let status_label = match &conn.status {
        ConnectionStatus::Disconnected => format!("Disconnected{agents_suffix}"),
        ConnectionStatus::Connecting(_) => format!("Connecting...{agents_suffix}"),
        ConnectionStatus::AuthRequired { agent_name, .. } => {
            format!("{agent_name} · Auth required{agents_suffix}")
        }
        ConnectionStatus::Connected { agent_name, .. } => {
            let session_label = active_title
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| {
                    conn.active_session_id()
                        .map(|sid| sid.chars().take(12).collect())
                        .unwrap_or_else(|| "session".to_string())
                });
            let mut cap_tags = Vec::new();
            if caps.prompt.embedded_context {
                cap_tags.push("ctx");
            }
            if caps.prompt.image {
                cap_tags.push("img");
            }
            if caps.prompt.audio {
                cap_tags.push("audio");
            }
            if caps.can_delete_session {
                cap_tags.push("del");
            }
            let activity_suffix = if is_replaying {
                " · Replaying..."
            } else if requires_action {
                " · Action required"
            } else if is_running {
                " · Running"
            } else {
                ""
            };
            let open_suffix = if open_count > 1 {
                format!(" · {open_count} open")
            } else {
                String::new()
            };
            if cap_tags.is_empty() {
                format!("{agent_name} · {session_label}{open_suffix}{agents_suffix}{activity_suffix}")
            } else {
                format!(
                    "{agent_name} · {session_label}{open_suffix}{agents_suffix} · [{}]{activity_suffix}",
                    cap_tags.join(",")
                )
            }
        }
    };

    let right_slot = h_flex()
        .items_center()
        .gap_2()
        .when_some(usage_text, |d, usage| {
            d.child(
                Label::new(usage)
                    .id("status-usage")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            )
        })
        .child(
            Button::new("open-acp-debug-log")
                .xsmall()
                .outline()
                .cursor_pointer()
                .label(format!("ACP Log ({log_count})"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_debug_log_sheet(window, cx);
                })),
        );

    StatusBar::new()
        .left(
            Label::new(status_label)
                .id("status-left")
                .text_xs()
                .text_color(if requires_action {
                    cx.theme().warning
                } else {
                    cx.theme().muted_foreground
                }),
        )
        .right(right_slot)
}
