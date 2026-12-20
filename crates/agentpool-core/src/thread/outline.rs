//! A session's outline: one summary per turn (a prompt and everything up to the next one),
//! for navigators that show a whole session at a glance (a turn rail, a strip of turns).
//!
//! Everything comes from what ACP reports: tool kinds and statuses, locations, diffs, the
//! commands of shell calls (and, through shlens, the files a command writes or deletes,
//! which ACP has no field for), errors, subagents and timestamps.

use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;

use chrono::{DateTime, Utc};

use super::rows::{MessageRole, ToolCategory, ToolState, activity_label};
use super::{AcpThread, ThreadEntry, ToolCallEntry};
use crate::services::agent::ToolCallBlock;
use crate::shell;

/// How many tool calls of each kind a turn made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnCounts {
    pub tools: usize,
    pub edits: usize,
    pub deletes: usize,
    pub moves: usize,
    pub commands: usize,
    pub reads: usize,
    pub searches: usize,
    pub fetches: usize,
    pub subagents: usize,
    pub thoughts: usize,
    /// Tool calls that failed.
    pub failed: usize,
    /// Error entries (the turn itself failed).
    pub errors: usize,
    /// Assistant messages.
    pub replies: usize,
}

/// One turn of a session.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutline {
    /// Position among the session's turns, from 0.
    pub index: usize,
    /// Entries of the turn: its prompt (unless the session starts without one) and what
    /// followed, up to the next prompt.
    pub entries: Range<usize>,
    /// First line of the prompt, empty for a start without one (a replay, or a subagent's
    /// task, which is in `task` then).
    pub prompt: String,
    /// The full prompt text (or the subagent's task), for a hover card.
    pub prompt_full: String,
    /// "Edited 3 files and ran 2 commands" over all the turn's tool calls; empty without any.
    pub activity: String,
    pub counts: TurnCounts,
    /// Files the turn changed (edit / write / move targets, diffs, and files shell commands
    /// write), in the order first seen.
    pub files_changed: Vec<String>,
    /// Files the turn deleted (delete tool calls, shell commands that delete).
    pub files_deleted: Vec<String>,
    /// When the turn's first entry arrived (for a loaded session: when it was replayed).
    pub started_at: DateTime<Utc>,
    /// When its last entry arrived or its last tool call finished.
    pub ended_at: DateTime<Utc>,
    /// The agent is still working on it (the last turn of a running session).
    pub running: bool,
    /// A size for drawing the turn in proportion to the others: its entries, with tool
    /// output and long messages counting a bit more. At least 1.
    pub weight: f32,
}

impl TurnOutline {
    /// The turn's label when it has no prompt of its own.
    pub fn title(&self) -> &str {
        if self.prompt.is_empty() {
            "Start of session"
        } else {
            &self.prompt
        }
    }
}

/// Where each turn starts: at every user message, plus at 0 when the session starts
/// without one.
fn turn_starts(entries: &[ThreadEntry]) -> Vec<usize> {
    let mut starts: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(ix, e)| matches!(e, ThreadEntry::User(_)).then_some(ix))
        .collect();
    if !entries.is_empty() && starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    starts
}

/// The outline of `thread` (its own entries; subagents have outlines of their own).
pub fn outline(thread: &AcpThread) -> Vec<TurnOutline> {
    let entries = thread.entries();
    let starts = turn_starts(entries);
    let count = starts.len();
    starts
        .iter()
        .enumerate()
        .map(|(index, &start)| {
            let end = starts.get(index + 1).copied().unwrap_or(entries.len());
            let last = index + 1 == count;
            summarize(thread, index, start..end, last && thread.is_running())
        })
        .collect()
}

fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    const MAX: usize = 160;
    if line.chars().count() > MAX {
        let cut: String = line.chars().take(MAX - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        line.to_string()
    }
}

fn push_unique(list: &mut Vec<String>, seen: &mut BTreeSet<String>, path: String) {
    if !path.is_empty() && seen.insert(path.clone()) {
        list.push(path);
    }
}

/// Paths a unified diff changes (`+++ b/…`), and deletes (`+++ /dev/null` after `--- a/…`).
fn diff_paths(patch: &str) -> (Vec<String>, Vec<String>) {
    let strip = |p: &str| {
        let p = p.split('\t').next().unwrap_or(p).trim();
        p.strip_prefix("a/")
            .or_else(|| p.strip_prefix("b/"))
            .unwrap_or(p)
            .to_string()
    };
    let mut changed = Vec::new();
    let mut deleted = Vec::new();
    let mut old: Option<String> = None;
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("--- ") {
            old = (rest.trim() != "/dev/null").then(|| strip(rest));
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            if rest.trim() == "/dev/null" {
                deleted.extend(old.take());
            } else {
                changed.push(strip(rest));
            }
        }
    }
    (changed, deleted)
}

fn summarize(thread: &AcpThread, index: usize, range: Range<usize>, running: bool) -> TurnOutline {
    let entries = &thread.entries()[range.clone()];
    let mut counts = TurnCounts::default();
    let mut calls: Vec<&ToolCallEntry> = Vec::new();
    let mut files_changed = Vec::new();
    let mut files_deleted = Vec::new();
    let mut seen_changed = BTreeSet::new();
    let mut seen_deleted = BTreeSet::new();
    let mut prompt_full = String::new();
    let mut started_at: Option<DateTime<Utc>> = None;
    let mut ended_at: Option<DateTime<Utc>> = None;
    let mut weight = 0.0f32;
    let mut note = |t: DateTime<Utc>| {
        started_at = Some(started_at.map_or(t, |s| s.min(t)));
        ended_at = Some(ended_at.map_or(t, |e| e.max(t)));
    };

    for (offset, entry) in entries.iter().enumerate() {
        weight += 1.0;
        match entry {
            ThreadEntry::User(user) => {
                note(user.timestamp);
                if offset == 0 {
                    prompt_full = user.content[..].to_string();
                }
            }
            ThreadEntry::SessionMessage(sm) => {
                note(sm.timestamp);
                if offset == 0 && prompt_full.is_empty() {
                    prompt_full = sm.content[..].to_string();
                }
                // A subagent that runs as a session of its own shows only as its task.
                if matches!(MessageRole::of(thread, sm), MessageRole::Delegated { .. }) {
                    counts.subagents += 1;
                }
            }
            ThreadEntry::Assistant(msg) => {
                note(msg.timestamp);
                counts.replies += 1;
                let len: usize = msg
                    .chunks
                    .iter()
                    .map(|c| match c {
                        super::AssistantChunk::Text { content, .. }
                        | super::AssistantChunk::Thought { content, .. } => content[..].len(),
                        super::AssistantChunk::Image { .. } => 400,
                        super::AssistantChunk::Audio { .. } => 120,
                    })
                    .sum();
                weight += (len as f32 / 800.0).min(6.0);
            }
            ThreadEntry::ToolCall(tc) => {
                note(tc.timestamp);
                if let Some(done) = tc.completed_at {
                    note(done);
                }
                calls.push(tc);
                counts.tools += 1;
                if ToolState::of(tc) == ToolState::Failed {
                    counts.failed += 1;
                }
                let category = ToolCategory::of(tc);
                match category {
                    ToolCategory::Edit => counts.edits += 1,
                    ToolCategory::Delete => counts.deletes += 1,
                    ToolCategory::Move => counts.moves += 1,
                    ToolCategory::Execute => counts.commands += 1,
                    ToolCategory::Read | ToolCategory::List => counts.reads += 1,
                    ToolCategory::Search => counts.searches += 1,
                    ToolCategory::Fetch => counts.fetches += 1,
                    ToolCategory::Subagent => counts.subagents += 1,
                    ToolCategory::Think => counts.thoughts += 1,
                    ToolCategory::SwitchMode | ToolCategory::Other => {}
                }
                let output = tc.raw_output.as_deref().map_or(0, str::len);
                weight += (output as f32 / 4000.0).min(2.0);

                let location_paths = || tc.locations.iter().map(|l| l.path.display().to_string());
                match category {
                    ToolCategory::Edit | ToolCategory::Move => {
                        for path in location_paths() {
                            push_unique(&mut files_changed, &mut seen_changed, path);
                        }
                    }
                    ToolCategory::Delete => {
                        for path in location_paths() {
                            push_unique(&mut files_deleted, &mut seen_deleted, path);
                        }
                    }
                    _ => {}
                }
                for block in &tc.blocks {
                    if let ToolCallBlock::Diff {
                        patch: Some(patch), ..
                    } = block
                    {
                        weight += 1.0;
                        let (changed, deleted) = diff_paths(patch);
                        for path in changed {
                            push_unique(&mut files_changed, &mut seen_changed, path);
                        }
                        for path in deleted {
                            push_unique(&mut files_deleted, &mut seen_deleted, path);
                        }
                    }
                }
                if category == ToolCategory::Execute {
                    let terminal_command = tc.blocks.iter().find_map(|b| match b {
                        ToolCallBlock::Terminal { terminal_id } => {
                            thread.terminal(terminal_id).and_then(|t| t.command.clone())
                        }
                        _ => None,
                    });
                    if let Some(command) = shell::command_of(tc, terminal_command.as_deref()) {
                        let ex = shell::explain(&command, None);
                        for path in &ex.files_written {
                            push_unique(&mut files_changed, &mut seen_changed, path.clone());
                        }
                        for path in &ex.files_deleted {
                            push_unique(&mut files_deleted, &mut seen_deleted, path.clone());
                        }
                    }
                }
            }
            ThreadEntry::Error(err) => {
                note(err.timestamp);
                counts.errors += 1;
            }
            ThreadEntry::Compaction(comp) => note(comp.timestamp),
            ThreadEntry::Notice(_) => {}
        }
    }

    let now = Utc::now();
    TurnOutline {
        index,
        entries: range,
        prompt: first_line(&prompt_full),
        prompt_full,
        activity: if calls.is_empty() {
            String::new()
        } else {
            activity_label(&calls)
        },
        counts,
        files_changed,
        files_deleted,
        started_at: started_at.unwrap_or(now),
        ended_at: ended_at.unwrap_or(now),
        running,
        weight: weight.max(1.0),
    }
}

/// A fingerprint of what a turn's summary depends on, cheap to compute (no allocation).
fn turn_signature(thread: &AcpThread, range: Range<usize>, running: bool) -> u64 {
    let mut h = rustc_hash::FxHasher::default();
    range.hash(&mut h);
    running.hash(&mut h);
    for entry in &thread.entries()[range] {
        std::mem::discriminant(entry).hash(&mut h);
        match entry {
            ThreadEntry::User(u) => u.content[..].len().hash(&mut h),
            ThreadEntry::SessionMessage(m) => m.content[..].len().hash(&mut h),
            ThreadEntry::Assistant(m) => {
                m.chunks.len().hash(&mut h);
                for c in &m.chunks {
                    match c {
                        super::AssistantChunk::Text { content, .. }
                        | super::AssistantChunk::Thought { content, .. } => {
                            content[..].len().hash(&mut h)
                        }
                        super::AssistantChunk::Image { .. } => 1u8.hash(&mut h),
                        super::AssistantChunk::Audio { .. } => 2u8.hash(&mut h),
                    }
                }
            }
            ThreadEntry::ToolCall(tc) => {
                tc.id.hash(&mut h);
                tc.status.hash(&mut h);
                tc.kind.hash(&mut h);
                tc.title.hash(&mut h);
                tc.blocks.len().hash(&mut h);
                tc.locations.len().hash(&mut h);
                tc.raw_input.as_deref().map(str::len).hash(&mut h);
                tc.raw_output.as_deref().map(str::len).hash(&mut h);
                tc.completed_at.hash(&mut h);
                for b in &tc.blocks {
                    if let ToolCallBlock::Diff { patch, .. } = b {
                        patch.as_deref().map(str::len).hash(&mut h);
                    }
                }
            }
            ThreadEntry::Error(e) => e.content[..].len().hash(&mut h),
            ThreadEntry::Compaction(c) => c.status.hash(&mut h),
            ThreadEntry::Notice(_) => {}
        }
    }
    h.finish()
}

/// Keeps a thread's outline between views, summarizing again only the turns whose entries
/// changed: while the agent streams, that is the last one, updated in O(1) without rescanning
/// earlier turns.
#[derive(Debug, Default)]
pub struct OutlineCache {
    last_entries_rev: u64,
    last_running: bool,
    prev_entry_count: usize,
    starts: Vec<usize>,
    /// Signature of each turn in `turns`.
    signatures: Vec<u64>,
    /// Handed out to views; updated in place (`Rc::make_mut`), so a streamed token copies
    /// nothing unless a view still holds the previous outline.
    turns: Rc<Vec<TurnOutline>>,
}

impl OutlineCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The outline of `thread`, brought up to date.
    pub fn update(&mut self, thread: &AcpThread) -> Rc<Vec<TurnOutline>> {
        let entries = thread.entries();
        let cur_rev = thread.entries_revision();
        let cur_running = thread.is_running();

        if self.last_entries_rev == cur_rev
            && self.last_running == cur_running
            && self.prev_entry_count == entries.len()
        {
            return self.turns.clone();
        }

        let tail_only = self.last_entries_rev > 0
            && entries.len() >= self.prev_entry_count
            && self.last_entries_rev >= thread.last_non_tail_revision();

        let first_dirty_turn = if tail_only {
            let check_from = self.prev_entry_count.saturating_sub(1);
            while self.starts.last().is_some_and(|&s| s >= check_from) {
                self.starts.pop();
            }
            for (ix, entry) in entries.iter().enumerate().skip(check_from) {
                if matches!(entry, ThreadEntry::User(_)) {
                    self.starts.push(ix);
                } else if ix == 0 && self.starts.is_empty() {
                    self.starts.push(0);
                }
            }
            let count = self.starts.len();
            if self.signatures.len() > count {
                self.signatures.truncate(count);
                Rc::make_mut(&mut self.turns).truncate(count);
            }
            // Only turns whose entries reach `>= check_from` (or the previous last turn if
            // `is_running` flipped) could have changed.
            self.starts
                .partition_point(|&s| s < check_from)
                .saturating_sub(1)
        } else {
            self.starts = turn_starts(entries);
            let count = self.starts.len();
            if self.signatures.len() > count {
                self.signatures.truncate(count);
                Rc::make_mut(&mut self.turns).truncate(count);
            }
            0
        };

        let count = self.starts.len();
        for index in first_dirty_turn..count {
            let start = self.starts[index];
            let end = self.starts.get(index + 1).copied().unwrap_or(entries.len());
            let running = index + 1 == count && cur_running;
            let sig = turn_signature(thread, start..end, running);
            if self.signatures.get(index) == Some(&sig) {
                continue;
            }
            let turn = summarize(thread, index, start..end, running);
            let turns = Rc::make_mut(&mut self.turns);
            if index < self.signatures.len() {
                self.signatures[index] = sig;
                turns[index] = turn;
            } else {
                self.signatures.push(sig);
                turns.push(turn);
            }
        }

        self.last_entries_rev = cur_rev;
        self.last_running = cur_running;
        self.prev_entry_count = entries.len();
        self.turns.clone()
    }
}

/// The turn holding entry `entry_ix`.
pub fn turn_of_entry(turns: &[TurnOutline], entry_ix: usize) -> Option<usize> {
    turns
        .iter()
        .position(|t| t.entries.contains(&entry_ix))
        .or_else(|| {
            (!turns.is_empty() && entry_ix >= turns[turns.len() - 1].entries.end)
                .then(|| turns.len() - 1)
        })
}

/// The turns with entries in `visible` (entry indices), as a range of turn indices.
pub fn turns_in_view(turns: &[TurnOutline], visible: Range<usize>) -> Range<usize> {
    if visible.is_empty() || turns.is_empty() {
        return 0..0;
    }
    let first = turn_of_entry(turns, visible.start).unwrap_or(0);
    let last = turn_of_entry(turns, visible.end - 1).unwrap_or(first);
    first..last + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent::{AgentEvent, FieldPatch, ToolCallLocationUi};

    fn tool(id: &str, title: &str, kind: &str, status: &str, path: Option<&str>) -> AgentEvent {
        AgentEvent::ToolCallUpdate {
            id: id.into(),
            title: FieldPatch::Set(title.into()),
            name: None,
            kind: FieldPatch::Set(kind.into()),
            status: FieldPatch::Set(status.into()),
            blocks: FieldPatch::Unchanged,
            locations: match path {
                Some(p) => FieldPatch::Set(vec![ToolCallLocationUi {
                    path: p.into(),
                    line: None,
                }]),
                None => FieldPatch::Unchanged,
            },
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        }
    }

    fn user(text: &str) -> AgentEvent {
        AgentEvent::UserMessageChunk {
            message_id: format!("u-{text}"),
            text: text.into(),
        }
    }

    fn reply(id: &str, text: &str) -> AgentEvent {
        AgentEvent::AgentMessageChunk {
            message_id: id.into(),
            text: text.into(),
        }
    }

    #[test]
    fn turns_follow_prompts_and_sum_up_what_happened() {
        let mut thread = AcpThread::new();
        for ev in [
            user("Fix the parser\nand add a test"),
            tool(
                "r1",
                "Read src/parse.rs",
                "read",
                "completed",
                Some("src/parse.rs"),
            ),
            tool(
                "e1",
                "Edit src/parse.rs",
                "edit",
                "completed",
                Some("src/parse.rs"),
            ),
            tool("x1", "`rm -rf target/tmp`", "execute", "failed", None),
            reply("m1", "Done."),
            user("Now the docs"),
            tool(
                "e2",
                "Edit README.md",
                "edit",
                "in_progress",
                Some("README.md"),
            ),
        ] {
            thread.apply_event(&ev);
        }
        let turns = outline(&thread);
        assert_eq!(turns.len(), 2);
        let first = &turns[0];
        assert_eq!(first.prompt, "Fix the parser");
        assert_eq!(first.prompt_full, "Fix the parser\nand add a test");
        assert_eq!(first.entries, 0..5);
        assert_eq!(first.counts.reads, 1);
        assert_eq!(first.counts.edits, 1);
        assert_eq!(first.counts.commands, 1);
        assert_eq!(first.counts.failed, 1);
        assert_eq!(first.counts.replies, 1);
        assert_eq!(first.files_changed, vec!["src/parse.rs".to_string()]);
        // shlens: the command deletes a folder, which ACP has no field for.
        assert_eq!(first.files_deleted, vec!["target/tmp".to_string()]);
        assert_eq!(
            first.activity,
            "Read 1 file, edited 1 file and ran 1 command"
        );
        assert_eq!(turns[1].files_changed, vec!["README.md".to_string()]);
        assert_eq!(turns_in_view(&turns, 3..6), 0..2);
        assert_eq!(turn_of_entry(&turns, 6), Some(1));
    }

    #[test]
    fn a_session_without_a_first_prompt_starts_with_its_own_turn() {
        let mut thread = AcpThread::new();
        thread.apply_event(&reply("m0", "Resumed."));
        thread.apply_event(&user("Go on"));
        let turns = outline(&thread);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].title(), "Start of session");
        assert_eq!(turns[1].prompt, "Go on");
    }

    /// claude-agent-acp runs subagents as sessions of their own: no tool call, only the task
    /// the parent hands over as a session message. The turn still counts them.
    #[test]
    fn subagents_without_a_tool_call_count_by_their_task() {
        use crate::services::agent::SessionActivity;

        let mut thread = AcpThread::new();
        thread.set_session_id(Some("root".into()));
        thread.apply_event(&user("Survey the docs"));
        thread.apply_event(&AgentEvent::SubagentUpdated {
            parent_session_id: "root".into(),
            session_id: "agent_docs".into(),
            title: FieldPatch::Set("Survey the docs".into()),
            description: FieldPatch::Unchanged,
            state: FieldPatch::Set(SessionActivity::Running),
            cwd: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });
        thread.apply_event(&AgentEvent::SessionMessagePatch {
            message_id: "m-task".into(),
            sender_session_id: FieldPatch::Set("root".into()),
            recipient_session_id: FieldPatch::Set("agent_docs".into()),
            content: FieldPatch::Set("List every page under docs/.".into()),
        });
        let turns = outline(&thread);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].counts.subagents, 1);
        assert_eq!(turns[0].counts.tools, 0);
    }

    #[test]
    fn diffs_name_changed_and_deleted_files() {
        let (changed, deleted) =
            diff_paths("--- a/src/a.rs\n+++ b/src/a.rs\n@@\n--- a/old.txt\n+++ /dev/null\n");
        assert_eq!(changed, vec!["src/a.rs".to_string()]);
        assert_eq!(deleted, vec!["old.txt".to_string()]);
    }

    #[test]
    fn the_cache_summarizes_only_changed_turns() {
        let mut thread = AcpThread::new();
        thread.apply_event(&user("one"));
        thread.apply_event(&reply("m1", "a"));
        thread.apply_event(&user("two"));
        thread.apply_event(&reply("m2", "b"));
        let mut cache = OutlineCache::new();
        let before = cache.update(&thread);
        thread.apply_event(&reply("m2", "more"));
        let after = cache.update(&thread);
        assert_eq!(before[0], after[0]);
        assert_ne!(before[1], after[1]);
        assert_eq!(*after, outline(&thread));
        // Unchanged: the same shared outline comes back.
        let again = cache.update(&thread);
        assert!(Rc::ptr_eq(&after, &again));
    }
}
