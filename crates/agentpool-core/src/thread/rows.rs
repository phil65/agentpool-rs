//! UI-agnostic projection of a thread's entries into transcript rows.
//!
//! Runs of tool calls fold into one activity row labelled with what the agent did ("Read 3
//! files, 2 searches"), as opencode's timeline does (`session-view/src/turns`,
//! `activity/rules.rs`, `activity/label.rs` in anomalyco/opencode-rune, MIT), classified here
//! from ACP's `ToolKind` instead of opencode tool names. Row keys come from ids where the
//! entry has one, so a group keeps its identity while steps are added to it.

use crate::services::agent::ToolCallBlock;

use super::{AcpThread, SessionMessageEntry, ThreadEntry, ToolCallEntry};

/// What a session message means in the transcript it shows in.
///
/// Agents that run subagents as sessions of their own (claude-agent-acp) announce them with
/// `subagent_update` and hand them their task as a `session_message`, with no tool call in
/// the parent: that message is the only place the launch can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageRole {
    /// This session handed a task to one of its subagents, which no tool call shows.
    Delegated { subagent: String },
    /// One of this session's subagents reported back.
    Reply { subagent: String },
    /// The session that started this one gave it its task.
    Task { from: Option<String> },
    /// This session wrote to another one (its parent, or a subagent a tool call shows).
    Sent { to: Option<String> },
    /// A message between other sessions.
    Other,
}

impl MessageRole {
    pub fn of(thread: &AcpThread, message: &SessionMessageEntry) -> Self {
        let own = thread.session_id();
        let sender = message.sender_session_id.as_deref();
        let recipient = message.recipient_session_id.as_deref();
        let is_sub = |sid: &str| thread.subagents().contains_key(sid);
        if let Some(sub) = recipient.filter(|r| is_sub(r))
            && (sender.is_none() || sender == own)
        {
            if thread.find_tool_call_referencing_subagent(sub).is_some() {
                return Self::Sent {
                    to: Some(sub.to_string()),
                };
            }
            return Self::Delegated {
                subagent: sub.to_string(),
            };
        }
        if let Some(sub) = sender.filter(|s| is_sub(s))
            && (recipient.is_none() || recipient == own)
        {
            return Self::Reply {
                subagent: sub.to_string(),
            };
        }
        if recipient.is_some() && recipient == own {
            return Self::Task {
                from: sender.map(str::to_string),
            };
        }
        if sender.is_some() && sender == own {
            return Self::Sent {
                to: recipient.map(str::to_string),
            };
        }
        Self::Other
    }
}

/// What a tool call does, from ACP `ToolKind` (plus subagent launches, which are rows of
/// their own).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolCategory {
    Read,
    /// Listing a folder: ACP has no kind for it (agents send `read`), recognised by the title.
    List,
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
        let title = tc.title.trim_start().to_ascii_lowercase();
        match tc.kind.as_deref() {
            Some("read") if starts_with_word(&title, &["list", "listed", "listing", "ls"]) => {
                Self::List
            }
            Some("read") => Self::Read,
            Some("edit") => Self::Edit,
            Some("delete") => Self::Delete,
            Some("move") => Self::Move,
            Some("search") => Self::Search,
            // codex-acp marks MCP and dynamic tools `execute` too: a command it is only when
            // there is one (a terminal, a command in its input, a backticked title, or the
            // "Terminal" placeholder claude-agent-acp sends before the command streams in).
            Some("execute") if is_shell_call(tc, &title) => Self::Execute,
            Some("execute") => Self::Other,
            Some("think") => Self::Think,
            // claude-agent-acp sends WebSearch as `fetch`.
            Some("fetch") if starts_with_word(&title, &["search", "searching", "web"]) => {
                Self::Search
            }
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

/// Whether `title`'s first word (ignoring a trailing `:`) is one of `words`.
fn starts_with_word(title: &str, words: &[&str]) -> bool {
    title
        .split(|c: char| c.is_whitespace() || c == ':')
        .next()
        .is_some_and(|first| words.contains(&first))
}

/// An `execute` tool call that runs a shell command (rather than an MCP or dynamic tool that
/// an agent also marks `execute`).
fn is_shell_call(tc: &ToolCallEntry, lower_title: &str) -> bool {
    if tc
        .blocks
        .iter()
        .any(|b| matches!(b, ToolCallBlock::Terminal { .. }))
    {
        return true;
    }
    if crate::shell::command_of(tc, None).is_some() {
        return true;
    }
    // Before the command arrives: no input yet, or a placeholder title.
    tc.raw_input.is_none() || lower_title == "terminal"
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
    project_rows_from(entries, 0, &mut rows);
    rows
}

fn project_rows_from(entries: &[ThreadEntry], start: usize, rows: &mut Vec<TranscriptRow>) {
    let mut ix = start;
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
}

fn roll_key_hash(prev: u64, key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    key.hash(&mut h);
    prev.wrapping_mul(0x517cc1b727220a95)
        .wrapping_add(h.finish())
}

/// Incremental cache for [`project_rows`], per-row content revision stamps, and key-list version.
///
/// Unchanged frames return in O(1); streaming tokens and tail appends re-project only the tail
/// row(s) in O(1) without touching or hashing settled prefix rows.
#[derive(Debug, Default)]
pub struct RowProjectionCache {
    last_entries_rev: u64,
    prev_entry_count: usize,
    rows: Vec<TranscriptRow>,
    stamps: Vec<u64>,
    key_hash_prefix: Vec<u64>,
    version: u64,
    prefix_version: u64,
}

impl RowProjectionCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bring the cached row projection up to date with `thread`.
    pub fn update(&mut self, thread: &AcpThread) {
        let entries = thread.entries();
        let cur_rev = thread.entries_revision();
        if self.last_entries_rev == cur_rev && self.prev_entry_count == entries.len() {
            return;
        }

        let old_row_count = self.rows.len();
        let old_full_hash = self.version;

        if entries.is_empty() {
            if old_row_count > 0 {
                self.prefix_version = self.prefix_version.wrapping_add(1);
            }
            self.rows.clear();
            self.stamps.clear();
            self.key_hash_prefix.clear();
            self.version = 0;
            self.last_entries_rev = cur_rev;
            self.prev_entry_count = 0;
            return;
        }

        let dirty_entry_ix = if self.last_entries_rev == 0 || entries.len() < self.prev_entry_count
        {
            0
        } else if self.last_entries_rev >= thread.last_non_tail_revision() {
            self.prev_entry_count.saturating_sub(1)
        } else {
            (0..entries.len())
                .find(|&ix| thread.entry_revision(ix) > self.last_entries_rev)
                .unwrap_or(self.prev_entry_count)
        };

        // Keep prefix rows that end strictly before `dirty_entry_ix - 1`, so an adjacent
        // tool call at `dirty_entry_ix - 1` can still merge with a new tool call at `dirty_entry_ix`.
        let keep_rows = if dirty_entry_ix <= 1 {
            0
        } else {
            self.rows
                .partition_point(|r| *r.entry_range().end() + 1 < dirty_entry_ix)
        };

        self.rows.truncate(keep_rows);
        self.stamps.truncate(keep_rows);
        self.key_hash_prefix.truncate(keep_rows);

        let resume_entry_ix = keep_rows
            .checked_sub(1)
            .map_or(0, |last_row| *self.rows[last_row].entry_range().end() + 1);

        project_rows_from(entries, resume_entry_ix, &mut self.rows);

        let mut hash_acc = self
            .key_hash_prefix
            .last()
            .copied()
            .unwrap_or(0xcbf29ce484222325);
        for row in &self.rows[keep_rows..] {
            let range = row.entry_range();
            let mut max_rev = 0u64;
            for ix in range {
                max_rev = max_rev.max(thread.entry_revision(ix));
            }
            self.stamps.push(max_rev);
            hash_acc = roll_key_hash(hash_acc, row.key());
            self.key_hash_prefix.push(hash_acc);
        }

        let prefix_preserved = self.rows.len() >= old_row_count
            && (old_row_count == 0 || self.key_hash_prefix[old_row_count - 1] == old_full_hash);
        if !prefix_preserved {
            self.prefix_version = self.prefix_version.wrapping_add(1);
        }

        self.version = hash_acc;
        self.last_entries_rev = cur_rev;
        self.prev_entry_count = entries.len();
    }

    pub fn rows(&self) -> &[TranscriptRow] {
        &self.rows
    }

    pub fn stamps(&self) -> &[u64] {
        &self.stamps
    }

    pub fn row_stamp(&self, row_ix: usize) -> u64 {
        self.stamps.get(row_ix).copied().unwrap_or(0)
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// Monotonic counter bumped only when an existing row key in `[0..prev_len)` changes or rows
    /// shrink/reset; stays invariant across pure tail row appends (`El::virtual_rows_prefix_version`).
    pub fn prefix_version(&self) -> u64 {
        self.prefix_version
    }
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

/// "Read 3 files, searched twice and ran 1 command": one clause per kind of work, in the order
/// they first appear, each with its own verb, at most four before "and N more".
pub fn activity_label(calls: &[&ToolCallEntry]) -> String {
    let (verb, detail) = activity_label_parts(calls);
    if detail.is_empty() {
        verb.to_string()
    } else {
        format!("{verb} {detail}")
    }
}

/// Clauses an activity label names before it sums up the rest ("… and 3 more").
const MAX_CLAUSES: usize = 4;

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
    // Over the limit, the changes and commands stay named and reads / searches are summed up.
    let mut keep: Vec<usize> = (0..counts.len()).collect();
    keep.sort_by_key(|&i| (importance(counts[i].0), i));
    keep.truncate(MAX_CLAUSES);
    keep.sort_unstable();
    let rest: usize = (0..counts.len())
        .filter(|i| !keep.contains(i))
        .map(|i| counts[i].1)
        .sum();
    let mut clauses: Vec<String> = keep
        .iter()
        .enumerate()
        .map(|(pos, &i)| {
            let (cat, n) = counts[i];
            if pos == 0 {
                lead_noun(cat, n)
            } else {
                clause(cat, n)
            }
        })
        .collect();
    if rest > 0 {
        clauses.push(format!("{rest} more"));
    }
    let lead_verb = keep.first().map_or("Used", |&i| verb(counts[i].0));
    let detail = match clauses.split_last() {
        Some((last, init)) if !init.is_empty() => format!("{} and {last}", init.join(", ")),
        _ => clauses.join(""),
    };
    (lead_verb, detail)
}

/// A clause after the first, with its own verb: "ran 2 commands", "searched once", "thought".
fn clause(cat: ToolCategory, n: usize) -> String {
    match cat {
        ToolCategory::Think if n == 1 => "thought".to_string(),
        ToolCategory::Think => format!("thought {n} times"),
        ToolCategory::SwitchMode => "switched mode".to_string(),
        _ => format!("{} {}", verb(cat).to_lowercase(), lead_noun(cat, n)),
    }
}

/// Which clauses stay named when a label is over [`MAX_CLAUSES`] (lower first).
fn importance(cat: ToolCategory) -> u8 {
    match cat {
        ToolCategory::Edit | ToolCategory::Delete | ToolCategory::Move => 0,
        ToolCategory::Execute | ToolCategory::Subagent => 1,
        ToolCategory::Fetch | ToolCategory::Search | ToolCategory::Other => 2,
        ToolCategory::Read | ToolCategory::List => 3,
        ToolCategory::Think | ToolCategory::SwitchMode => 4,
    }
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
        ToolCategory::List => "Listed",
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
        ToolCategory::List => ("folder", "folders"),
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
            ("Read", "1 file, searched once and ran 1 command")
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
        assert_eq!(
            (g.verb, g.detail.as_str()),
            ("Read", "2 files and edited 1 file")
        );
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
        assert_eq!(activity_label(&calls), "Edited 2 files and searched once");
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
        assert_eq!(
            activity_label(&calls),
            "Ran 2 commands, searched twice and fetched 1 page"
        );
    }

    fn titled(id: &str, kind: &str, title: &str, raw_input: Option<&str>) -> ToolCallEntry {
        ToolCallEntry::new(
            id.into(),
            title.into(),
            Some(kind.into()),
            "completed".into(),
            Vec::new(),
            Vec::new(),
            raw_input.map(str::to_string),
            None,
            false,
        )
    }

    #[test]
    fn categories_follow_what_real_agents_send() {
        let cat = |kind, title, raw| ToolCategory::of(&titled("x", kind, title, raw));
        assert_eq!(
            cat("read", "Listed: /workspace/src", None),
            ToolCategory::List
        );
        assert_eq!(cat("read", "List files in 'src'", None), ToolCategory::List);
        assert_eq!(cat("read", "Read src/main.rs", None), ToolCategory::Read);
        assert_eq!(cat("fetch", "Search \"acp\"", None), ToolCategory::Search);
        assert_eq!(cat("fetch", "Fetch https://x", None), ToolCategory::Fetch);
        // codex-acp MCP / dynamic tools are `execute` without a command.
        assert_eq!(
            cat("execute", "github.create_issue", Some(r#"{"title": "x"}"#)),
            ToolCategory::Other
        );
        assert_eq!(
            cat("execute", "Run", Some(r#"{"command": "ls"}"#)),
            ToolCategory::Execute
        );
        // claude-agent-acp's placeholder before the command streams in.
        assert_eq!(
            cat("execute", "Terminal", Some("{}")),
            ToolCategory::Execute
        );
    }

    #[test]
    fn long_labels_keep_changes_and_commands_named() {
        let entries = [
            titled("1", "read", "Read a", None),
            titled("2", "search", "grep x", None),
            titled("3", "read", "List files in 'src'", None),
            titled("4", "fetch", "Fetch https://x", None),
            titled("5", "edit", "Edit a", None),
            titled("6", "execute", "`make`", None),
        ];
        let calls: Vec<&ToolCallEntry> = entries.iter().collect();
        assert_eq!(
            activity_label(&calls),
            "Searched once, fetched 1 page, edited 1 file, ran 1 command and 2 more"
        );
        assert_eq!(activity_label(&calls[..1]), "Read 1 file");
        let thoughts = [
            titled("t", "think", "Think", None),
            titled("u", "think", "Think", None),
        ];
        let both = [&entries[0], &thoughts[0], &thoughts[1]];
        assert_eq!(activity_label(&both), "Read 1 file and thought 2 times");
    }

    #[test]
    fn row_projection_cache_matches_full_projection_across_streaming_grouping_and_updates() {
        use crate::services::agent::{AgentEvent, FieldPatch};

        let tool_ev = |id: &str, kind: &str, status: &str| AgentEvent::ToolCallUpdate {
            id: id.into(),
            title: FieldPatch::Set(format!("tool {id}")),
            name: None,
            kind: FieldPatch::Set(kind.into()),
            status: FieldPatch::Set(status.into()),
            blocks: FieldPatch::Unchanged,
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        };

        let mut thread = AcpThread::new();
        let mut cache = RowProjectionCache::new();

        // Turn 1: user prompt + two tool calls that fold into an activity group + streamed reply
        thread.push_user_message("hello", Vec::new());
        cache.update(&thread);
        assert_eq!(cache.rows(), project_rows(thread.entries()).as_slice());
        let user_stamp = cache.row_stamp(0);

        thread.apply_event(&tool_ev("t1", "read", "in_progress"));
        cache.update(&thread);
        assert_eq!(cache.rows(), project_rows(thread.entries()).as_slice());
        assert_eq!(cache.prefix_version(), 0, "pure append preserves prefix");

        // Second groupable tool call folds `entry-tc-t1` into `activity-t1`, mutating row 1's key.
        thread.apply_event(&tool_ev("t2", "search", "completed"));
        cache.update(&thread);
        assert_eq!(cache.rows(), project_rows(thread.entries()).as_slice());
        assert_eq!(cache.rows().len(), 2);
        let prefix_after_fold = cache.prefix_version();
        assert_eq!(prefix_after_fold, 1);

        // Appending a new assistant reply preserves `[0..2)` keys, so `prefix_version` stays put.
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "m1".into(),
            text: "first ".into(),
        });
        cache.update(&thread);
        assert_eq!(cache.prefix_version(), prefix_after_fold);
        let group_stamp_before_mid_update = cache.row_stamp(1);
        let msg_stamp_1 = cache.row_stamp(2);

        // Stream another token: settled rows keep their stamps, tail row stamp advances.
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "m1".into(),
            text: "second".into(),
        });
        cache.update(&thread);
        assert_eq!(cache.rows(), project_rows(thread.entries()).as_slice());
        assert_eq!(cache.row_stamp(0), user_stamp);
        assert_eq!(cache.row_stamp(1), group_stamp_before_mid_update);
        assert!(cache.row_stamp(2) > msg_stamp_1);

        // Mid-list update (`t1` completes while `m1` is at the tail): group updates in place.
        thread.apply_event(&tool_ev("t1", "read", "completed"));
        cache.update(&thread);
        assert_eq!(cache.rows(), project_rows(thread.entries()).as_slice());
        assert!(cache.row_stamp(1) > group_stamp_before_mid_update);

        // Reset clears everything cleanly.
        thread.reset_session(Some("s2".into()), None, Vec::new(), Vec::new());
        cache.update(&thread);
        assert!(cache.rows().is_empty());
        assert_eq!(cache.version(), 0);
    }
}
