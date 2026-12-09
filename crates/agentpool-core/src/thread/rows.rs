//! UI-agnostic projection of a thread's entries into transcript rows.
//!
//! Runs of tool calls fold into one activity row labelled with what the agent did ("Read 3
//! files, 2 searches"), as opencode's timeline does (`session-view/src/turns`,
//! `activity/rules.rs`, `activity/label.rs` in anomalyco/opencode-rune, MIT), classified here
//! from ACP's `ToolKind` instead of opencode tool names. Row keys come from ids where the
//! entry has one, so a group keeps its identity while steps are added to it.

use crate::services::agent::ToolCallBlock;

use super::{ThreadEntry, ToolCallEntry};

/// What a tool call does, from ACP `ToolKind` (plus subagent launches, which are rows of
/// their own).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolCategory {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Subagent,
    Other,
}

impl ToolCategory {
    pub fn of(tc: &ToolCallEntry) -> Self {
        if tc
            .blocks
            .iter()
            .any(|b| matches!(b, ToolCallBlock::SubagentSession { .. }))
        {
            return Self::Subagent;
        }
        match tc.kind.as_deref() {
            Some("read") => Self::Read,
            Some("edit") => Self::Edit,
            Some("delete") => Self::Delete,
            Some("move") => Self::Move,
            Some("search") => Self::Search,
            Some("execute") => Self::Execute,
            Some("think") => Self::Think,
            Some("fetch") => Self::Fetch,
            Some("switch_mode") => Self::SwitchMode,
            Some("subagent") => Self::Subagent,
            _ => Self::Other,
        }
    }

    /// Folds into an activity group with its neighbours (subagent launches stand alone).
    pub fn groups(self) -> bool {
        !matches!(self, Self::Subagent)
    }
}

/// Tool status as the UI shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl ToolState {
    pub fn of(tc: &ToolCallEntry) -> Self {
        match tc.status.as_str() {
            "completed" => Self::Completed,
            "failed" | "error" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Running,
        }
    }
}

/// One row of the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptRow {
    /// A single entry rendered on its own (messages, a lone tool call, notices, …).
    Entry { key: String, entry_ix: usize },
    /// Two or more consecutive tool calls folded into one activity row.
    Activity(ActivityGroup),
}

impl TranscriptRow {
    pub fn key(&self) -> &str {
        match self {
            Self::Entry { key, .. } => key,
            Self::Activity(group) => &group.key,
        }
    }

    /// Entry indices this row covers, in order.
    pub fn entry_range(&self) -> std::ops::RangeInclusive<usize> {
        match self {
            Self::Entry { entry_ix, .. } => *entry_ix..=*entry_ix,
            Self::Activity(group) => group.first_ix..=group.last_ix,
        }
    }
}

/// Consecutive tool calls shown as one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityGroup {
    /// `"activity-{first tool call id}"`: stable while later steps join.
    pub key: String,
    pub first_ix: usize,
    pub last_ix: usize,
    /// Muted verb of the label ("Read").
    pub verb: &'static str,
    /// Counts after the verb ("3 files, 2 searches").
    pub detail: String,
    pub running: usize,
    pub failed: usize,
    /// Title of the newest running step, shown beside the label while the group works.
    pub current: Option<String>,
}

/// Stable element key of a transcript entry: tool calls and compactions key on their ACP ids
/// (so updates never remount a neighbour), the rest on their position in the append-only list.
pub fn entry_key(entry: &ThreadEntry, ix: usize) -> String {
    match entry {
        ThreadEntry::User(_) => format!("entry-user-{ix}"),
        ThreadEntry::Assistant(_) => format!("entry-asst-{ix}"),
        ThreadEntry::ToolCall(tc) => format!("entry-tc-{}", tc.id),
        ThreadEntry::Compaction(comp) => format!("entry-comp-{}", comp.id),
        ThreadEntry::SessionMessage(_) => format!("entry-sm-{ix}"),
        ThreadEntry::Error(_) => format!("entry-err-{ix}"),
        ThreadEntry::Notice(_) => format!("entry-notice-{ix}"),
    }
}

/// Project `entries` into rows, folding runs of two or more groupable tool calls.
pub fn project_rows(entries: &[ThreadEntry]) -> Vec<TranscriptRow> {
    let mut rows = Vec::with_capacity(entries.len());
    let mut ix = 0;
    while ix < entries.len() {
        let run_end = groupable_run_end(entries, ix);
        if run_end - ix >= 2 {
            rows.push(TranscriptRow::Activity(group(entries, ix, run_end - 1)));
            ix = run_end;
        } else {
            rows.push(TranscriptRow::Entry {
                key: entry_key(&entries[ix], ix),
                entry_ix: ix,
            });
            ix += 1;
        }
    }
    rows
}

/// End (exclusive) of the run of groupable tool calls starting at `start`.
fn groupable_run_end(entries: &[ThreadEntry], start: usize) -> usize {
    let mut end = start;
    while let Some(ThreadEntry::ToolCall(tc)) = entries.get(end) {
        if !ToolCategory::of(tc).groups() {
            break;
        }
        end += 1;
    }
    end
}

fn group(entries: &[ThreadEntry], first_ix: usize, last_ix: usize) -> ActivityGroup {
    let calls: Vec<&ToolCallEntry> = entries[first_ix..=last_ix]
        .iter()
        .filter_map(|e| match e {
            ThreadEntry::ToolCall(tc) => Some(tc),
            _ => None,
        })
        .collect();
    let running = calls
        .iter()
        .filter(|tc| ToolState::of(tc) == ToolState::Running)
        .count();
    let failed = calls
        .iter()
        .filter(|tc| ToolState::of(tc) == ToolState::Failed)
        .count();
    let current = calls
        .iter()
        .rev()
        .find(|tc| ToolState::of(tc) == ToolState::Running)
        .map(|tc| tc.title.clone());
    let label = activity_label_parts(&calls);
    ActivityGroup {
        key: format!("activity-{}", calls[0].id),
        first_ix,
        last_ix,
        verb: label.0,
        detail: label.1,
        running,
        failed,
        current,
    }
}

/// "Read 3 files, 2 searches, 1 command": the verb of the first kind of work, then a count per
/// category in the order categories first appear (opencode's `activity/label.rs` style).
pub fn activity_label(calls: &[&ToolCallEntry]) -> String {
    let (verb, detail) = activity_label_parts(calls);
    if detail.is_empty() {
        verb.to_string()
    } else {
        format!("{verb} {detail}")
    }
}

/// [`activity_label`] split into its (muted) verb and its counts.
pub fn activity_label_parts(calls: &[&ToolCallEntry]) -> (&'static str, String) {
    let mut counts: Vec<(ToolCategory, usize)> = Vec::new();
    for tc in calls {
        let cat = ToolCategory::of(tc);
        match counts.iter_mut().find(|(c, _)| *c == cat) {
            Some((_, n)) => *n += 1,
            None => counts.push((cat, 1)),
        }
    }
    let verb = counts.first().map_or("Used", |(cat, _)| verb(*cat));
    let detail = counts
        .into_iter()
        .enumerate()
        .map(|(i, (cat, n))| {
            if i == 0 {
                lead_noun(cat, n)
            } else {
                noun(cat, n)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    (verb, detail)
}

/// The first clause follows the verb: "Edited 2 files", "Searched twice".
fn lead_noun(cat: ToolCategory, n: usize) -> String {
    let files = || format!("{n} {}", if n == 1 { "file" } else { "files" });
    match cat {
        ToolCategory::Edit | ToolCategory::Delete | ToolCategory::Move => files(),
        ToolCategory::Search => match n {
            1 => "once".to_string(),
            2 => "twice".to_string(),
            _ => format!("{n} times"),
        },
        _ => noun(cat, n),
    }
}

/// The past-tense verb for a tool call of this category ("Read", "Ran", …).
pub fn verb(cat: ToolCategory) -> &'static str {
    match cat {
        ToolCategory::Read => "Read",
        ToolCategory::Edit => "Edited",
        ToolCategory::Delete => "Deleted",
        ToolCategory::Move => "Moved",
        ToolCategory::Search => "Searched",
        ToolCategory::Execute => "Ran",
        ToolCategory::Fetch => "Fetched",
        ToolCategory::Think => "Thought",
        ToolCategory::SwitchMode => "Switched",
        ToolCategory::Subagent => "Started",
        ToolCategory::Other => "Used",
    }
}

fn noun(cat: ToolCategory, n: usize) -> String {
    let (one, many) = match cat {
        ToolCategory::Read => ("file", "files"),
        ToolCategory::Edit => ("edit", "edits"),
        ToolCategory::Delete => ("deletion", "deletions"),
        ToolCategory::Move => ("move", "moves"),
        ToolCategory::Search => ("search", "searches"),
        ToolCategory::Execute => ("command", "commands"),
        ToolCategory::Fetch => ("page", "pages"),
        ToolCategory::Think => ("thought", "thoughts"),
        ToolCategory::SwitchMode => ("mode switch", "mode switches"),
        ToolCategory::Subagent => ("subagent", "subagents"),
        ToolCategory::Other => ("tool", "tools"),
    };
    format!("{n} {}", if n == 1 { one } else { many })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::{CachedText, NoticeEntry};

    fn tc(id: &str, kind: &str, status: &str) -> ThreadEntry {
        ThreadEntry::ToolCall(ToolCallEntry::new(
            id.into(),
            format!("title {id}"),
            Some(kind.into()),
            status.into(),
            Vec::new(),
            Vec::new(),
            None,
            None,
            false,
        ))
    }

    fn notice() -> ThreadEntry {
        ThreadEntry::Notice(NoticeEntry {
            content: CachedText::new("note".to_string()),
            timestamp: chrono::Utc::now(),
        })
    }

    #[test]
    fn single_tool_calls_stand_alone_and_runs_fold() {
        let entries = vec![
            notice(),
            tc("a", "read", "completed"),
            notice(),
            tc("b", "read", "completed"),
            tc("c", "search", "completed"),
            tc("d", "execute", "in_progress"),
            notice(),
        ];
        let rows = project_rows(&entries);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[1].key(), "entry-tc-a");
        let TranscriptRow::Activity(g) = &rows[3] else {
            panic!("expected a group, got {:?}", rows[3]);
        };
        assert_eq!(g.key, "activity-b");
        assert_eq!((g.first_ix, g.last_ix), (3, 5));
        assert_eq!(
            (g.verb, g.detail.as_str()),
            ("Read", "1 file, 1 search, 1 command")
        );
        assert_eq!(g.running, 1);
        assert_eq!(g.current.as_deref(), Some("title d"));
        assert_eq!(rows[4].entry_range(), 6..=6);
    }

    #[test]
    fn group_key_is_stable_as_steps_join() {
        let mut entries = vec![tc("a", "read", "completed"), tc("b", "read", "completed")];
        let before = project_rows(&entries)[0].key().to_string();
        entries.push(tc("c", "edit", "failed"));
        let rows = project_rows(&entries);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key(), before);
        let TranscriptRow::Activity(g) = &rows[0] else {
            unreachable!()
        };
        assert_eq!((g.verb, g.detail.as_str()), ("Read", "2 files, 1 edit"));
        assert_eq!(g.failed, 1);
    }

    #[test]
    fn subagent_launches_break_groups() {
        let mut sub = ToolCallEntry::new(
            "s".into(),
            "Spawn".into(),
            Some("other".into()),
            "in_progress".into(),
            vec![ToolCallBlock::SubagentSession {
                session_id: "sub".into(),
            }],
            Vec::new(),
            None,
            None,
            false,
        );
        sub.status = "completed".into();
        let entries = vec![
            tc("a", "read", "completed"),
            ThreadEntry::ToolCall(sub),
            tc("b", "read", "completed"),
        ];
        let rows = project_rows(&entries);
        assert_eq!(rows.len(), 3);
        assert!(
            rows.iter()
                .all(|r| matches!(r, TranscriptRow::Entry { .. }))
        );
    }

    #[test]
    fn lead_clause_reads_after_its_verb() {
        let entries = [
            tc("1", "edit", "completed"),
            tc("2", "edit", "completed"),
            tc("3", "search", "completed"),
        ];
        let calls: Vec<&ToolCallEntry> = entries
            .iter()
            .filter_map(|e| match e {
                ThreadEntry::ToolCall(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(activity_label(&calls), "Edited 2 files, 1 search");
        assert_eq!(activity_label(&calls[2..]), "Searched once");
    }

    #[test]
    fn labels_count_in_first_seen_order() {
        let entries = [
            tc("1", "execute", "completed"),
            tc("2", "search", "completed"),
            tc("3", "search", "completed"),
            tc("4", "execute", "completed"),
            tc("5", "fetch", "completed"),
        ];
        let calls: Vec<&ToolCallEntry> = entries
            .iter()
            .filter_map(|e| match e {
                ThreadEntry::ToolCall(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(activity_label(&calls), "Ran 2 commands, 2 searches, 1 page");
    }
}
