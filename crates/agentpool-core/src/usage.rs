//! UI-framework-agnostic context window and token usage snapshot & formatting.

use crate::{
    services::agent::{TokenUsageBreakdown, UsageInfo, format_tokens},
    thread::AcpThread,
};

/// Visual severity level for context-window usage indicators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSeverity {
    Muted,
    Normal,
    Warning,
    Critical,
}

/// Owned snapshot of context window & token usage state for any frontend to render.
#[derive(Debug, Clone)]
pub struct UsageSnapshot {
    pub usage: Option<UsageInfo>,
    pub last_turn_tokens: Option<TokenUsageBreakdown>,
    pub session_tokens: Option<TokenUsageBreakdown>,
    /// Turns that reported tokens since the session was opened here. `session_tokens` can go back
    /// further, so don't divide one by the other.
    pub turns_with_usage: u64,
    pub compact_command: Option<String>,
    pub is_connected: bool,
}

impl UsageSnapshot {
    pub fn from_thread(thread: &AcpThread, is_connected: bool) -> Option<Self> {
        if !thread.has_any_usage() {
            return None;
        }
        Some(Self {
            usage: thread.usage().cloned(),
            last_turn_tokens: thread.last_turn_tokens().cloned(),
            session_tokens: thread.session_tokens().cloned(),
            turns_with_usage: thread.turns_with_usage(),
            compact_command: thread.compact_command().map(|c| c.name.clone()),
            is_connected,
        })
    }

    pub fn percent(&self) -> Option<u64> {
        self.usage.as_ref().and_then(UsageInfo::percent)
    }

    pub fn percent_f32(&self) -> Option<f32> {
        self.usage.as_ref().and_then(UsageInfo::percent_f32)
    }

    pub fn is_near_limit(&self) -> bool {
        self.usage.as_ref().is_some_and(UsageInfo::is_near_limit)
    }

    pub fn is_critical(&self) -> bool {
        self.usage.as_ref().is_some_and(UsageInfo::is_critical)
    }

    pub fn severity(&self) -> UsageSeverity {
        if self.is_critical() {
            UsageSeverity::Critical
        } else if self.is_near_limit() {
            UsageSeverity::Warning
        } else if self.percent().is_some() {
            UsageSeverity::Normal
        } else {
            UsageSeverity::Muted
        }
    }

    /// Short trigger label for a composer indicator (e.g. `21%` or `18.4k`).
    pub fn compact_ring_label(&self) -> String {
        if let Some(pct) = self.percent() {
            format!("{pct}%")
        } else if let Some(u) = &self.usage {
            format_tokens(u.used)
        } else if let Some(turn) = &self.last_turn_tokens {
            format_tokens(turn.total_tokens)
        } else if let Some(total) = &self.session_tokens {
            format_tokens(total.total_tokens)
        } else {
            String::new()
        }
    }

    /// Compact readout for a bottom status bar.
    pub fn status_bar_label(&self) -> String {
        if let Some(u) = &self.usage {
            u.format_compact()
        } else if let Some(total) = &self.session_tokens {
            format!("{} tok", format_tokens(total.total_tokens))
        } else if let Some(turn) = &self.last_turn_tokens {
            format!("{} tok", format_tokens(turn.total_tokens))
        } else {
            String::new()
        }
    }

    pub fn tooltip_text(&self) -> String {
        let mut parts = Vec::new();
        if let Some(u) = &self.usage {
            parts.push(format!("Context: {}", u.format_compact()));
        }
        if let Some(turn) = &self.last_turn_tokens {
            parts.push(match (turn.input_tokens, turn.output_tokens) {
                (Some(input), Some(output)) => format!(
                    "Last turn: {} in / {} out",
                    format_tokens(input),
                    format_tokens(output)
                ),
                _ => format!("Last turn: {} tokens", format_tokens(turn.total_tokens)),
            });
        }
        parts.push("Click for detailed usage".to_string());
        parts.join(" · ")
    }
}
