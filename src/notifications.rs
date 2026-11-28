//! Lightweight, GPUI-free desktop OS notification dispatcher.
//!
//! Uses native platform notification utilities (`notify-send` on Linux, `osascript`
//! on macOS) spawned asynchronously via `smol::process::Command` so no extra runtime
//! or heavy native dependency is required. Fails silently when no notification daemon
//! is available (e.g. headless Xvfb or CI).

/// Kinds of background agent events eligible for a desktop notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationEventKind {
    /// A background turn finished (`SessionActivity::Idle`).
    TurnCompleted,
    /// A session requested user approval or structured input.
    AttentionRequired,
}

/// Decide whether a desktop notification should be emitted for an incoming event.
pub fn should_notify(
    enabled: bool,
    is_focused_session: bool,
    window_active: bool,
    _kind: NotificationEventKind,
) -> bool {
    enabled && (!is_focused_session || !window_active)
}

/// Send a best-effort desktop notification asynchronously (never blocks the UI thread).
///
/// Automatically suppressed in unit/UI tests and when `AGENTPOOL_DISABLE_NOTIFICATIONS` is set.
pub async fn send_desktop_notification(title: String, body: String) {
    if cfg!(test) || std::env::var_os("AGENTPOOL_DISABLE_NOTIFICATIONS").is_some() {
        return;
    }

    let title = truncate_notification_text(&title, 120);
    let body = truncate_notification_text(&body, 240);

    #[cfg(target_os = "linux")]
    {
        let _ = smol::process::Command::new("notify-send")
            .args(["--app-name=agentpool-rs", &title, &body])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }

    #[cfg(target_os = "macos")]
    {
        let script = format_macos_notification_script(&title, &body);
        let _ = smol::process::Command::new("osascript")
            .args(["-e", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (title, body);
    }
}

#[cfg(any(target_os = "macos", test))]
fn format_macos_notification_script(title: &str, body: &str) -> String {
    format!(
        "display notification \"{}\" with title \"{}\"",
        escape_applescript(body),
        escape_applescript(title)
    )
}

#[cfg(any(target_os = "macos", test))]
fn escape_applescript(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn truncate_notification_text(input: &str, max_chars: usize) -> String {
    let trimmed = input.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_notify_respects_setting_focus_and_window_activity() {
        assert!(!should_notify(
            false,
            false,
            false,
            NotificationEventKind::TurnCompleted
        ));
        assert!(!should_notify(
            true,
            true,
            true,
            NotificationEventKind::TurnCompleted
        ));
        assert!(should_notify(
            true,
            false,
            true,
            NotificationEventKind::TurnCompleted
        ));
        assert!(should_notify(
            true,
            true,
            false,
            NotificationEventKind::AttentionRequired
        ));
        assert!(should_notify(
            true,
            false,
            false,
            NotificationEventKind::AttentionRequired
        ));
    }

    #[test]
    fn applescript_escaping_handles_quotes_backslashes_and_newlines() {
        let script = format_macos_notification_script(
            "Agent \"A\"",
            "Line 1\nC:\\tmp\\out",
        );
        assert_eq!(
            script,
            "display notification \"Line 1 C:\\\\tmp\\\\out\" with title \"Agent \\\"A\\\"\""
        );
    }

    #[test]
    fn truncate_notification_text_preserves_short_and_truncates_long_strings() {
        assert_eq!(truncate_notification_text("  Done  ", 20), "Done");
        assert_eq!(truncate_notification_text("abcdefghij", 5), "abcd…");
    }
}
