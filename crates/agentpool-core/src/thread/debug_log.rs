//! Ring-buffered ACP v2 protocol debug log.
//!
//! Pure Rust (no GPUI dependency) so it can be unit-tested and reused in any frontend.

use std::collections::VecDeque;

use chrono::{DateTime, Utc};

const DEFAULT_MAX_ENTRIES: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugDirection {
    Incoming,
    Outgoing,
    System,
    /// A line the agent process wrote to stderr.
    Stderr,
}

impl DebugDirection {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Incoming => "IN",
            Self::Outgoing => "OUT",
            Self::System => "SYS",
            Self::Stderr => "ERR",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugLogEntry {
    pub seq: u64,
    pub timestamp: DateTime<Utc>,
    pub direction: DebugDirection,
    pub kind: String,
    pub summary: String,
    /// Lowercased `badge`, `kind` and `summary` (one per line), built once at push time so
    /// filtering a full log on every render allocates nothing per entry.
    search_text: String,
}

/// A direction filter plus case-insensitive substring query, normalized once per render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugLogFilter {
    direction: Option<DebugDirection>,
    needle: String,
}

impl DebugLogFilter {
    pub fn new(direction: Option<DebugDirection>, query: &str) -> Self {
        Self {
            direction,
            needle: query.trim().to_ascii_lowercase(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.direction.is_some() || !self.needle.is_empty()
    }

    /// Returns `true` when `entry` matches the direction filter and the query (against its
    /// `kind`, `summary`, or direction badge).
    pub fn matches(&self, entry: &DebugLogEntry) -> bool {
        if let Some(dir) = self.direction
            && entry.direction != dir
        {
            return false;
        }
        self.needle.is_empty() || entry.search_text.contains(&self.needle)
    }
}

impl DebugLogEntry {
    /// Returns `true` when this entry matches an optional direction filter and
    /// case-insensitive substring query (against `kind`, `summary`, or direction badge).
    #[cfg(test)]
    pub fn matches_filter(&self, direction: Option<DebugDirection>, query: &str) -> bool {
        DebugLogFilter::new(direction, query).matches(self)
    }
}

#[derive(Debug, Clone)]
pub struct DebugLog {
    entries: VecDeque<DebugLogEntry>,
    max_entries: usize,
    next_seq: u64,
    revision: u64,
}

impl Default for DebugLog {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_MAX_ENTRIES)
    }
}

impl DebugLog {
    pub fn with_capacity(max_entries: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(max_entries.min(1024)),
            max_entries: max_entries.max(1),
            next_seq: 1,
            revision: 0,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn push(
        &mut self,
        direction: DebugDirection,
        kind: impl Into<String>,
        summary: impl Into<String>,
    ) {
        if self.entries.len() >= self.max_entries {
            self.entries.pop_front();
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let kind = kind.into();
        let summary = summary.into();
        let mut search_text =
            String::with_capacity(direction.badge().len() + kind.len() + summary.len() + 2);
        for part in [direction.badge(), kind.as_str(), summary.as_str()] {
            if !search_text.is_empty() {
                search_text.push('\n');
            }
            search_text.push_str(&part.to_ascii_lowercase());
        }
        self.entries.push_back(DebugLogEntry {
            seq,
            timestamp: Utc::now(),
            direction,
            kind,
            summary,
            search_text,
        });
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn entries(&self) -> &VecDeque<DebugLogEntry> {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.revision = self.revision.wrapping_add(1);
    }

    /// Format the log as plain text for clipboard export.
    pub fn format_plain_text(&self) -> String {
        self.entries
            .iter()
            .map(|e| {
                format!(
                    "[{}] #{} {} {}: {}",
                    e.timestamp.format("%H:%M:%S%.3f"),
                    e.seq,
                    e.direction.badge(),
                    e.kind,
                    e.summary
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_evicts_oldest_entries() {
        let mut log = DebugLog::with_capacity(2);
        log.push(DebugDirection::Outgoing, "prompt", "hello");
        log.push(DebugDirection::Incoming, "chunk", "hi");
        log.push(DebugDirection::Incoming, "state", "idle");

        assert_eq!(log.len(), 2);
        assert_eq!(log.entries()[0].seq, 2);
        assert_eq!(log.entries()[1].seq, 3);
    }

    #[test]
    fn filters_entries_by_direction_and_case_insensitive_query() {
        let mut log = DebugLog::with_capacity(10);
        log.push(DebugDirection::Incoming, "plan_update", "plan-1 4 items");
        log.push(DebugDirection::Outgoing, "session/prompt", "42 chars");
        log.push(DebugDirection::System, "error", "connection reset");

        let entries: Vec<_> = log.entries().iter().collect();
        assert!(entries[0].matches_filter(None, ""));
        assert!(entries[0].matches_filter(Some(DebugDirection::Incoming), "PLAN"));
        assert!(!entries[0].matches_filter(Some(DebugDirection::Outgoing), ""));
        assert!(entries[1].matches_filter(Some(DebugDirection::Outgoing), "42 chars"));
        assert!(entries[2].matches_filter(Some(DebugDirection::System), "RESET"));
        assert!(!entries[2].matches_filter(None, "nonexistent"));
    }
}
