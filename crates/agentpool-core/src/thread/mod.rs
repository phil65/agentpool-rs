//! Headless ACP conversation thread state machine.
//!
//! `AcpThread` owns the protocol-level conversation state (entries, streaming
//! coalescing, tool call upserts, context compaction, permissions, elicitations,
//! config options, slash commands, context usage, execution plans, capabilities,
//! and nested subagent threads) with zero GPUI dependency.

pub mod debug_log;
pub mod entries;
pub mod export;
pub mod files;
pub mod git_workspace;
pub mod history;
pub mod outline;
pub mod queue;
pub mod rows;
pub mod search;
pub mod sessions;
pub mod skills;
pub mod terminal;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::services::agent::{
    AgentEvent, BackgroundWorkUi, ConfigOptionUi, CostInfo, CursorAnchorUi, CursorCapabilitiesUi,
    CursorPositionUi, ElicitationModeUi, FieldPatch, PendingElicitation, PendingPermission,
    PlanSnapshot, PromptCapabilitiesInfo, PromptSuggestionUi, SessionActivity,
    SessionCapabilitiesInfo, SessionCursorUi, SlashCommandUi, TerminalExitInfo,
    TokenUsageBreakdown, ToolCallBlock, ToolCallLocationUi, UsageInfo,
};

pub use debug_log::{DebugDirection, DebugLog, DebugLogEntry, DebugLogFilter};
pub use entries::{
    AssistantChunk, AssistantMessage, CachedText, CompactionEntry, DecodedWav, ErrorEntry,
    NoticeEntry, SessionMessageEntry, ThreadEntry, ToolCallEntry, UserMessage, WavInfo,
    decode_wav_pcm, parse_wav_info,
};
pub use export::{
    ExportFormat, export_thread_json, export_thread_markdown, suggested_export_filename,
};
pub use files::{
    MAX_WORKSPACE_FILES, extract_at_file_query, match_workspace_files, scan_workspace_files,
    strip_at_file_query,
};
pub use git_workspace::{
    DiffLineKind, DirEntryItem, GitChangesSnapshot, GitFileStatus, GitStatusSnapshot,
    load_git_changes, load_git_status, read_directory_entries,
};
pub use history::PromptHistory;
pub use queue::{MessageQueue, QueueEntryId};
pub use rows::{
    ActivityGroup, MessageRole, RowProjectionCache, ToolCategory, ToolState, TranscriptRow,
    activity_label, activity_label_parts, entry_key, project_rows, verb as tool_verb,
};
pub use search::{
    TranscriptSearchMatch, search_thread_entries, total_match_count, update_search_matches,
};
pub use sessions::{
    SessionListState, filter_sessions, format_relative_time, group_sessions_by_directory,
    normalize_dir_key, session_matches_cwd,
};
pub use skills::{
    InspectableSkillSource, LocalSkill, merge_skills_for_inspector, resolve_skill_path,
    scan_local_skills,
};
pub use terminal::{TerminalColor, TerminalLine, TerminalState};

/// Lifecycle state of foreground agent execution on a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadStatus {
    Idle { stop_reason: Option<String> },
    Running,
    RequiresAction,
}

impl ThreadStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running | Self::RequiresAction)
    }

    pub fn requires_action(&self) -> bool {
        matches!(self, Self::RequiresAction)
    }
}

/// Fork / rewind cursor actions currently anchored to a single transcript entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct EntryCursorActions {
    pub fork_cursor_id: Option<String>,
    pub fork_position: Option<CursorPositionUi>,
    pub rewind_cursor_id: Option<String>,
    pub rewind_position: Option<CursorPositionUi>,
}

impl EntryCursorActions {
    pub fn is_empty(&self) -> bool {
        self.fork_cursor_id.is_none() && self.rewind_cursor_id.is_none()
    }
}

/// Describes how a mutation affected [`AcpThread::entries`] so a virtualized
/// list (such as GPUI's `MessageScroller`) can perform exact splices or targeted
/// item remeasurements instead of resetting the entire list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadChange {
    /// No entries were added, modified, or removed.
    None,
    /// Non-entry thread state changed (status, permissions, config options, usage, plans).
    StateOnly,
    /// New entries were appended at `range`.
    Appended(Range<usize>),
    /// An existing entry at `index` was modified in place.
    Updated(usize),
    /// The thread was cleared/reset (or had structural reconciliation requiring a full reset).
    Reset,
}

/// One telemetry sample recorded along a session's timeline for Context / Cost / Token plots.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageSample {
    /// 0-based turn index when this sample was recorded.
    pub turn_ix: usize,
    pub timestamp: DateTime<Utc>,
    /// Context window tokens used, if reported.
    pub context_used: Option<u64>,
    /// Context window capacity, if reported.
    pub context_size: Option<u64>,
    /// Cumulative session cost reported by the agent, if any.
    pub cost_amount: Option<f64>,
    pub cost_currency: Option<String>,
    /// Tokens used in this turn (`TokenUsage`) since the last compaction, if reported.
    pub turn_tokens: Option<u64>,
    /// Whether this sample marks a context compaction drop.
    pub is_compaction: bool,
}

impl UsageSample {
    /// Context window fill ratio in `0.0..=100.0`, if both `context_used` and `context_size > 0`
    /// were reported.
    pub fn context_percent(&self) -> Option<f32> {
        let used = self.context_used?;
        let size = self.context_size.filter(|&s| s > 0)?;
        Some(((used as f64 / size as f64) * 100.0).clamp(0.0, 100.0) as f32)
    }
}

/// Protocol-level state for a single ACP conversation session.
#[derive(Debug)]
pub struct AcpThread {
    session_id: Option<String>,
    title: Option<String>,
    /// Optional role/purpose Markdown reported via `SubagentUpdate`.
    description: Option<String>,
    /// Optional working directory reported via `SubagentUpdate`.
    cwd: Option<PathBuf>,
    /// Whether `session/cancel` is explicitly permitted on this subagent session.
    can_cancel: bool,
    entries: Vec<ThreadEntry>,
    status: ThreadStatus,
    /// Local start time of the current foreground run, including time awaiting user action.
    running_since: Option<DateTime<Utc>>,
    /// Whether the agent has begun the turn itself or accepted its prompt. Until then the turn ends
    /// if a prompt is rejected.
    turn_accepted: bool,
    is_replaying: bool,
    pending_permissions: Vec<PendingPermission>,
    pending_elicitations: Vec<PendingElicitation>,
    config_options: Vec<ConfigOptionUi>,
    available_commands: Vec<SlashCommandUi>,
    prompt_suggestions: Vec<PromptSuggestionUi>,
    replay_cursor: Option<String>,
    /// All announced ACP v2 session cursors on the active session, in arrival order.
    cursors: Vec<SessionCursorUi>,
    /// Active independent background work reported on `state_update.background`.
    /// `None` means the agent has not reported background work; `Some([])` means none is running.
    background_work: Option<Vec<BackgroundWorkUi>>,
    usage: Option<UsageInfo>,
    last_turn_tokens: Option<TokenUsageBreakdown>,
    /// Sum of all `TokenUsage` events.
    counted_tokens: Option<TokenUsageBreakdown>,
    /// The agent's own total. Includes subagents, so it is never added to `counted_tokens`.
    cumulative_tokens: Option<TokenUsageBreakdown>,
    /// Whether the current turn has reported tokens.
    turn_has_usage: bool,
    turns_with_usage: u64,
    usage_history: Vec<UsageSample>,
    plans: Vec<PlanSnapshot>,
    capabilities: SessionCapabilitiesInfo,
    /// Agent-owned live terminal states keyed by `terminal_id`.
    terminals: HashMap<String, TerminalState>,
    /// Child threads keyed by child `session_id` (for ACP subagents).
    subagents: HashMap<String, AcpThread>,
    /// Deterministic insertion order of direct child `session_id`s.
    subagent_order: Vec<String>,
    /// O(1) entry lookup indices maintained across appends, patches, and resets.
    user_msg_index: HashMap<String, usize>,
    /// `(is_thought, message_id) -> (entry_ix, chunk_ix)`
    assistant_chunk_index: HashMap<(bool, String), (usize, usize)>,
    /// Agent messages with image or audio parts, whose text can be in several parts.
    media_messages: HashSet<String>,
    /// The part of a sent prompt the agent has not echoed yet, by message ID.
    pending_echo: HashMap<String, Range<usize>>,
    tool_call_index: HashMap<String, usize>,
    session_msg_index: HashMap<String, usize>,
    compaction_index: HashMap<String, usize>,
    terminal_to_tool_call: HashMap<String, usize>,
    subagent_to_tool_call: HashMap<String, usize>,
    /// Monotonic counter bumped whenever `entries` (or a referenced terminal) changes.
    entries_revision: u64,
    /// Latest `entries_revision` that modified an entry before the tail or reset `entries`.
    last_non_tail_rev: u64,
    /// Monotonic counter bumped whenever child subagents' metadata or status changes.
    subagents_revision: u64,
    /// Per-entry revision parallel to `entries` (`entry_revisions[ix]` = revision of last write).
    entry_revisions: Vec<u64>,
}

impl Default for AcpThread {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpThread {
    pub fn new() -> Self {
        Self {
            session_id: None,
            title: None,
            description: None,
            cwd: None,
            can_cancel: false,
            entries: Vec::new(),
            status: ThreadStatus::Idle { stop_reason: None },
            running_since: None,
            turn_accepted: false,
            is_replaying: false,
            pending_permissions: Vec::new(),
            pending_elicitations: Vec::new(),
            config_options: Vec::new(),
            available_commands: Vec::new(),
            prompt_suggestions: Vec::new(),
            replay_cursor: None,
            cursors: Vec::new(),
            background_work: None,
            usage: None,
            last_turn_tokens: None,
            counted_tokens: None,
            cumulative_tokens: None,
            turn_has_usage: false,
            turns_with_usage: 0,
            usage_history: Vec::new(),
            plans: Vec::new(),
            capabilities: SessionCapabilitiesInfo::default(),
            terminals: HashMap::new(),
            subagents: HashMap::new(),
            subagent_order: Vec::new(),
            user_msg_index: HashMap::new(),
            assistant_chunk_index: HashMap::new(),
            media_messages: HashSet::new(),
            pending_echo: HashMap::new(),
            tool_call_index: HashMap::new(),
            session_msg_index: HashMap::new(),
            compaction_index: HashMap::new(),
            terminal_to_tool_call: HashMap::new(),
            subagent_to_tool_call: HashMap::new(),
            entries_revision: 1,
            last_non_tail_rev: 1,
            subagents_revision: 1,
            entry_revisions: Vec::new(),
        }
    }

    pub fn terminal(&self, id: &str) -> Option<&TerminalState> {
        self.terminals.get(id)
    }

    pub fn tool_call(&self, id: &str) -> Option<&ToolCallEntry> {
        let &ix = self.tool_call_index.get(id)?;
        match self.entries.get(ix) {
            Some(ThreadEntry::ToolCall(tc)) => Some(tc),
            _ => None,
        }
    }

    pub fn background_work(&self) -> &[BackgroundWorkUi] {
        self.background_work.as_deref().unwrap_or(&[])
    }

    pub fn background_work_reported(&self) -> Option<&[BackgroundWorkUi]> {
        self.background_work.as_deref()
    }

    pub fn has_background_work(&self) -> bool {
        self.background_work
            .as_deref()
            .is_some_and(|items| !items.is_empty())
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn set_session_id(&mut self, session_id: Option<String>) {
        self.session_id = session_id;
    }

    pub fn set_capabilities(&mut self, capabilities: SessionCapabilitiesInfo) {
        self.capabilities = capabilities;
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    pub fn cwd(&self) -> Option<&std::path::Path> {
        self.cwd.as_deref()
    }

    pub fn set_cwd(&mut self, cwd: Option<PathBuf>) {
        self.cwd = cwd;
    }

    pub fn can_cancel(&self) -> bool {
        self.can_cancel
    }

    pub fn subagent_display_title(&self) -> String {
        if let Some(title) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            return title.to_string();
        }
        if let Some(sid) = self.session_id.as_deref().filter(|s| !s.is_empty()) {
            return format!("Subagent {}", sid.chars().take(12).collect::<String>());
        }
        "Subagent".to_string()
    }

    pub fn entries(&self) -> &[ThreadEntry] {
        &self.entries
    }

    /// Monotonic revision bumped whenever `entries` (or a referenced terminal) changes.
    pub fn entries_revision(&self) -> u64 {
        self.entries_revision
    }

    /// Latest `entries_revision` that modified an entry strictly before the tail or reset `entries`.
    /// When a cache's `last_rev >= thread.last_non_tail_revision()` and `entries.len() >= prev_len`,
    /// no entry strictly before `prev_len.saturating_sub(1)` changed.
    pub fn last_non_tail_revision(&self) -> u64 {
        self.last_non_tail_rev
    }

    /// The `entries_revision` at which `entries[ix]` was last appended or updated.
    pub fn entry_revision(&self, ix: usize) -> u64 {
        self.entry_revisions
            .get(ix)
            .copied()
            .unwrap_or(self.entries_revision)
    }

    /// Monotonic revision bumped whenever child subagents' metadata or status changes.
    pub fn subagents_revision(&self) -> u64 {
        self.subagents_revision
    }

    #[allow(dead_code)]
    pub fn status(&self) -> &ThreadStatus {
        &self.status
    }

    pub fn is_running(&self) -> bool {
        self.status.is_running()
    }

    pub fn running_since(&self) -> Option<DateTime<Utc>> {
        self.is_running().then_some(self.running_since).flatten()
    }

    pub fn requires_action(&self) -> bool {
        self.status.requires_action()
    }

    pub fn is_replaying(&self) -> bool {
        self.is_replaying
    }

    /// Clears the active history-replay flag (e.g. if the agent disconnects mid-resume).
    pub fn finish_replay(&mut self) {
        self.is_replaying = false;
    }

    /// End a running turn or replay whose agent is gone: it can neither finish it nor take
    /// answers to its open requests. The transcript stays.
    pub fn abort_turn(&mut self) {
        self.status = ThreadStatus::Idle { stop_reason: None };
        self.is_replaying = false;
        self.pending_permissions.clear();
        self.pending_elicitations.clear();
        for child in self.subagents.values_mut() {
            child.abort_turn();
        }
        self.subagents_revision = self.subagents_revision.wrapping_add(1);
    }

    pub fn pending_permissions(&self) -> &[PendingPermission] {
        &self.pending_permissions
    }

    pub fn pending_elicitations(&self) -> &[PendingElicitation] {
        &self.pending_elicitations
    }

    pub fn config_options(&self) -> &[ConfigOptionUi] {
        &self.config_options
    }

    pub fn available_commands(&self) -> &[SlashCommandUi] {
        &self.available_commands
    }

    pub fn prompt_suggestions(&self) -> &[PromptSuggestionUi] {
        &self.prompt_suggestions
    }

    pub fn replay_cursor(&self) -> Option<&str> {
        self.replay_cursor.as_deref()
    }

    pub fn cursors(&self) -> &[SessionCursorUi] {
        &self.cursors
    }

    pub fn cursor(&self, cursor_id: &str) -> Option<&SessionCursorUi> {
        self.cursors.iter().find(|c| c.cursor_id == cursor_id)
    }

    /// Resolve a cursor anchor to `(entry_ix, optional_assistant_chunk_ix, position)`.
    fn resolve_cursor_anchor(
        &self,
        anchor: &CursorAnchorUi,
    ) -> Option<(usize, Option<usize>, CursorPositionUi)> {
        match anchor {
            CursorAnchorUi::UserMessage {
                message_id,
                position,
            } => self
                .user_msg_index
                .get(message_id)
                .map(|&ix| (ix, None, *position)),
            CursorAnchorUi::AgentMessage {
                message_id,
                position,
            } if self.media_messages.contains(message_id) => {
                let mut parts = self.message_parts(message_id);
                match position {
                    CursorPositionUi::Before => parts.next(),
                    CursorPositionUi::After => parts.next_back(),
                }
                .map(|(ix, cix)| (ix, Some(cix), *position))
            }
            CursorAnchorUi::AgentMessage {
                message_id,
                position,
            } => self
                .assistant_chunk_index
                .get(&(false, message_id.clone()))
                .map(|&(ix, cix)| (ix, Some(cix), *position)),
            CursorAnchorUi::AgentThought {
                message_id,
                position,
            } => self
                .assistant_chunk_index
                .get(&(true, message_id.clone()))
                .map(|&(ix, cix)| (ix, Some(cix), *position)),
            CursorAnchorUi::SessionMessage {
                message_id,
                position,
            } => self
                .session_msg_index
                .get(message_id)
                .map(|&ix| (ix, None, *position)),
            CursorAnchorUi::ToolCall {
                tool_call_id,
                position,
            } => self
                .tool_call_index
                .get(tool_call_id)
                .map(|&ix| (ix, None, *position)),
            CursorAnchorUi::Compaction {
                compaction_id,
                position,
            } => self
                .compaction_index
                .get(compaction_id)
                .map(|&ix| (ix, None, *position)),
        }
    }

    /// Return the fork/rewind cursor actions anchored to `entry_ix`, if any.
    ///
    /// When multiple cursors anchor to the same entry, prefers `After` over
    /// `Before` (and later-announced cursors on ties).
    pub fn entry_cursor_actions(&self, entry_ix: usize) -> EntryCursorActions {
        let mut actions = EntryCursorActions::default();
        if self.cursors.is_empty() {
            return actions;
        }
        for cursor in &self.cursors {
            let Some(anchor) = cursor.anchor.as_ref() else {
                continue;
            };
            let Some((ix, _, pos)) = self.resolve_cursor_anchor(anchor) else {
                continue;
            };
            if ix != entry_ix {
                continue;
            }
            if cursor.capabilities.can_fork
                && (actions.fork_position != Some(CursorPositionUi::After)
                    || pos == CursorPositionUi::After)
            {
                actions.fork_cursor_id = Some(cursor.cursor_id.clone());
                actions.fork_position = Some(pos);
            }
            if cursor.capabilities.can_rewind
                && (actions.rewind_position != Some(CursorPositionUi::After)
                    || pos == CursorPositionUi::After)
            {
                actions.rewind_cursor_id = Some(cursor.cursor_id.clone());
                actions.rewind_position = Some(pos);
            }
        }
        actions
    }

    fn apply_session_rewound(&mut self, cursor_id: &str) -> ThreadChange {
        self.replay_cursor = Some(cursor_id.to_string());
        self.prompt_suggestions.clear();
        self.pending_permissions.clear();
        self.pending_elicitations.clear();
        self.background_work = None;

        let cursor_pos = self.cursors.iter().position(|c| c.cursor_id == cursor_id);
        let resolved = cursor_pos
            .and_then(|pos| self.cursors[pos].anchor.as_ref())
            .and_then(|anchor| self.resolve_cursor_anchor(anchor));

        if let Some((entry_ix, chunk_opt, pos)) = resolved {
            if let Some(cix) = chunk_opt {
                self.entries.truncate(entry_ix + 1);
                if let Some(ThreadEntry::Assistant(msg)) = self.entries.get_mut(entry_ix) {
                    match pos {
                        CursorPositionUi::Before => msg.chunks.truncate(cix),
                        CursorPositionUi::After => msg.chunks.truncate(cix + 1),
                    }
                    if msg.chunks.is_empty() {
                        self.entries.pop();
                    }
                }
            } else {
                match pos {
                    CursorPositionUi::Before => self.entries.truncate(entry_ix),
                    CursorPositionUi::After => self.entries.truncate(entry_ix + 1),
                }
            }
            self.rebuild_entry_indices();
            // Keep cursors whose anchor still exists in the truncated thread;
            // for unanchored cursors, keep only those at or before the rewound cursor.
            let old_cursors = std::mem::take(&mut self.cursors);
            let mut kept = Vec::with_capacity(old_cursors.len());
            for (idx, cursor) in old_cursors.into_iter().enumerate() {
                let keep = match cursor.anchor.as_ref() {
                    Some(anchor) => self.resolve_cursor_anchor(anchor).is_some(),
                    None => cursor_pos.is_none_or(|cpos| idx <= cpos),
                };
                if keep {
                    kept.push(cursor);
                }
            }
            self.cursors = kept;
            let change = ThreadChange::Reset;
            self.record_entry_change(&change);
            change
        } else {
            if let Some(cpos) = cursor_pos {
                self.cursors.truncate(cpos + 1);
            }
            ThreadChange::StateOnly
        }
    }

    pub fn usage(&self) -> Option<&UsageInfo> {
        self.usage.as_ref()
    }

    /// Chronological per-turn usage, cost, and compaction samples recorded for this thread.
    pub fn usage_history(&self) -> &[UsageSample] {
        &self.usage_history
    }

    pub fn last_turn_tokens(&self) -> Option<&TokenUsageBreakdown> {
        self.last_turn_tokens.as_ref()
    }

    /// Tokens of the session: the agent's own total, else the sum of what it reported.
    pub fn session_tokens(&self) -> Option<&TokenUsageBreakdown> {
        self.cumulative_tokens
            .as_ref()
            .or(self.counted_tokens.as_ref())
    }

    pub fn turns_with_usage(&self) -> u64 {
        self.turns_with_usage
    }

    pub fn has_any_usage(&self) -> bool {
        self.usage.is_some() || self.last_turn_tokens.is_some() || self.session_tokens().is_some()
    }

    /// Return the agent-advertised `/compact` slash command if available.
    pub fn compact_command(&self) -> Option<&SlashCommandUi> {
        self.available_commands
            .iter()
            .find(|cmd| !cmd.is_skill && cmd.name.eq_ignore_ascii_case("compact"))
    }

    pub fn plans(&self) -> &[PlanSnapshot] {
        &self.plans
    }

    #[allow(dead_code)]
    pub fn capabilities(&self) -> &SessionCapabilitiesInfo {
        &self.capabilities
    }

    #[allow(dead_code)]
    pub fn prompt_capabilities(&self) -> &PromptCapabilitiesInfo {
        &self.capabilities.prompt
    }

    #[allow(dead_code)]
    pub fn subagents(&self) -> &HashMap<String, AcpThread> {
        &self.subagents
    }

    pub fn subagent_order(&self) -> &[String] {
        &self.subagent_order
    }

    /// Direct child subagents in deterministic announcement order.
    pub fn ordered_subagents(&self) -> Vec<(&str, &AcpThread)> {
        self.subagent_order
            .iter()
            .filter_map(|sid| self.subagents.get(sid).map(|child| (sid.as_str(), child)))
            .collect()
    }

    /// Recursive DFS lookup for `self` or any descendant subagent thread by `session_id`.
    pub fn find_thread(&self, session_id: &str) -> Option<&AcpThread> {
        if self.session_id.as_deref() == Some(session_id) {
            return Some(self);
        }
        if let Some(direct) = self.subagents.get(session_id) {
            return Some(direct);
        }
        for sid in &self.subagent_order {
            if let Some(child) = self.subagents.get(sid)
                && let Some(found) = child.find_thread(session_id)
            {
                return Some(found);
            }
        }
        None
    }

    /// Mutable recursive DFS lookup for `self` or any descendant subagent thread by `session_id`.
    pub fn find_thread_mut(&mut self, session_id: &str) -> Option<&mut AcpThread> {
        if self.session_id.as_deref() == Some(session_id) {
            return Some(self);
        }
        if self.subagents.contains_key(session_id) {
            return self.subagents.get_mut(session_id);
        }
        for child in self.subagents.values_mut() {
            if let Some(found) = child.find_thread_mut(session_id) {
                return Some(found);
            }
        }
        None
    }

    /// Return the breadcrumb chain `[(session_id, display_title), ...]` from this root thread
    /// down to `target_session_id` (inclusive), or `None` if `target_session_id` is not in the tree.
    pub fn breadcrumb_path(&self, target_session_id: &str) -> Option<Vec<(String, String)>> {
        let root_id = self.session_id.clone().unwrap_or_default();
        let root_title = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "Main session".to_string());

        if self.session_id.as_deref() == Some(target_session_id) {
            return Some(vec![(root_id, root_title)]);
        }

        for sid in &self.subagent_order {
            if let Some(child) = self.subagents.get(sid)
                && let Some(mut child_path) = child.breadcrumb_path_as_child(sid, target_session_id)
            {
                let mut path = Vec::with_capacity(child_path.len() + 1);
                path.push((root_id, root_title));
                path.append(&mut child_path);
                return Some(path);
            }
        }
        None
    }

    fn breadcrumb_path_as_child(
        &self,
        own_id: &str,
        target_session_id: &str,
    ) -> Option<Vec<(String, String)>> {
        let own_title = self.subagent_display_title();
        if own_id == target_session_id {
            return Some(vec![(own_id.to_string(), own_title)]);
        }
        for sid in &self.subagent_order {
            if let Some(child) = self.subagents.get(sid)
                && let Some(mut rest) = child.breadcrumb_path_as_child(sid, target_session_id)
            {
                let mut path = Vec::with_capacity(rest.len() + 1);
                path.push((own_id.to_string(), own_title));
                path.append(&mut rest);
                return Some(path);
            }
        }
        None
    }

    /// Find the immediate parent session ID of `target_session_id` (`None` if direct child of root
    /// or not found — caller can use `None` to return to root).
    pub fn find_parent_subagent_id(&self, target_session_id: &str) -> Option<String> {
        if self.subagents.contains_key(target_session_id) {
            return None;
        }
        for sid in &self.subagent_order {
            if let Some(child) = self.subagents.get(sid) {
                if child.subagents.contains_key(target_session_id) {
                    return Some(sid.clone());
                }
                if let Some(parent) = child.find_parent_subagent_id(target_session_id) {
                    return Some(parent);
                }
            }
        }
        None
    }

    /// From idle to running, whether the agent said so or a prompt was sent.
    fn begin_turn(&mut self) {
        self.running_since = Some(Utc::now());
        self.turn_has_usage = false;
    }

    /// Record a user prompt entry optimistically when sent.
    pub fn push_user_message(
        &mut self,
        content: impl Into<String>,
        attachments: Vec<PathBuf>,
    ) -> ThreadChange {
        let ix = self.entries.len();
        self.entries
            .push(ThreadEntry::User(UserMessage::new(content, attachments)));
        if !self.status.is_running() {
            self.begin_turn();
            self.turn_accepted = false;
        }
        self.status = ThreadStatus::Running;
        self.prompt_suggestions.clear();
        let change = ThreadChange::Appended(ix..ix + 1);
        self.record_entry_change(&change);
        change
    }

    /// Append a local error entry (e.g., failed channel send).
    pub fn push_error(&mut self, message: impl Into<String>) -> ThreadChange {
        let ix = self.entries.len();
        self.entries
            .push(ThreadEntry::Error(ErrorEntry::new(message)));
        self.status = ThreadStatus::Idle { stop_reason: None };
        let change = ThreadChange::Appended(ix..ix + 1);
        self.record_entry_change(&change);
        change
    }

    /// Remove and return a pending permission once the user responds.
    pub fn resolve_permission(&mut self, request_id: u64) -> Option<PendingPermission> {
        let pos = self
            .pending_permissions
            .iter()
            .position(|p| p.request_id == request_id)?;
        Some(self.pending_permissions.remove(pos))
    }

    /// Remove and return a pending elicitation once the user responds.
    pub fn resolve_elicitation(&mut self, request_id: u64) -> Option<PendingElicitation> {
        let pos = self
            .pending_elicitations
            .iter()
            .position(|e| e.request_id == request_id)?;
        Some(self.pending_elicitations.remove(pos))
    }

    /// Clear conversation entries and bind to a new or resumed session.
    pub fn reset_session(
        &mut self,
        session_id: Option<String>,
        title: Option<String>,
        config_options: Vec<ConfigOptionUi>,
        available_commands: Vec<SlashCommandUi>,
    ) -> ThreadChange {
        self.session_id = session_id;
        self.title = title;
        self.description = None;
        self.cwd = None;
        self.can_cancel = false;
        self.entries.clear();
        self.status = ThreadStatus::Idle { stop_reason: None };
        self.is_replaying = false;
        self.pending_permissions.clear();
        self.pending_elicitations.clear();
        self.config_options = config_options;
        self.available_commands = available_commands;
        self.prompt_suggestions.clear();
        self.replay_cursor = None;
        self.cursors.clear();
        self.background_work = None;
        self.usage = None;
        self.last_turn_tokens = None;
        self.counted_tokens = None;
        self.cumulative_tokens = None;
        self.turn_has_usage = false;
        self.turns_with_usage = 0;
        self.usage_history.clear();
        self.plans.clear();
        self.terminals.clear();
        self.subagents.clear();
        self.subagent_order.clear();
        self.subagents_revision = self.subagents_revision.wrapping_add(1);
        self.clear_entry_indices();
        self.media_messages.clear();
        self.pending_echo.clear();
        let change = ThreadChange::Reset;
        self.record_entry_change(&change);
        change
    }

    fn record_entry_change(&mut self, change: &ThreadChange) {
        match change {
            ThreadChange::None | ThreadChange::StateOnly => {
                if self.entry_revisions.len() != self.entries.len() {
                    self.entries_revision = self.entries_revision.wrapping_add(1);
                    let rev = self.entries_revision;
                    self.last_non_tail_rev = rev;
                    self.entry_revisions.resize(self.entries.len(), rev);
                }
            }
            ThreadChange::Appended(range) => {
                self.entries_revision = self.entries_revision.wrapping_add(1);
                let rev = self.entries_revision;
                if range.start < self.entry_revisions.len() {
                    self.last_non_tail_rev = rev;
                }
                self.entry_revisions.resize(self.entries.len(), rev);
                let end = range.end.min(self.entry_revisions.len());
                if range.start < end {
                    for slot in &mut self.entry_revisions[range.start..end] {
                        *slot = rev;
                    }
                }
            }
            ThreadChange::Updated(ix) => {
                self.entries_revision = self.entries_revision.wrapping_add(1);
                let rev = self.entries_revision;
                self.entry_revisions.resize(self.entries.len(), rev);
                if *ix + 1 < self.entries.len() {
                    self.last_non_tail_rev = rev;
                }
                if let Some(slot) = self.entry_revisions.get_mut(*ix) {
                    *slot = rev;
                }
            }
            ThreadChange::Reset => {
                self.entries_revision = self.entries_revision.wrapping_add(1);
                let rev = self.entries_revision;
                self.last_non_tail_rev = rev;
                self.entry_revisions.clear();
                self.entry_revisions.resize(self.entries.len(), rev);
            }
        }
    }

    fn clear_entry_indices(&mut self) {
        self.user_msg_index.clear();
        self.assistant_chunk_index.clear();
        self.tool_call_index.clear();
        self.session_msg_index.clear();
        self.compaction_index.clear();
        self.terminal_to_tool_call.clear();
        self.subagent_to_tool_call.clear();
    }

    fn rebuild_entry_indices(&mut self) {
        self.clear_entry_indices();
        for (ix, entry) in self.entries.iter().enumerate() {
            match entry {
                ThreadEntry::User(u) => {
                    if let Some(id) = &u.message_id {
                        self.user_msg_index.insert(id.clone(), ix);
                    }
                }
                ThreadEntry::Assistant(msg) => {
                    for (chunk_ix, chunk) in msg.chunks.iter().enumerate() {
                        match chunk {
                            AssistantChunk::Text { message_id, .. } => {
                                self.assistant_chunk_index
                                    .insert((false, message_id.clone()), (ix, chunk_ix));
                            }
                            AssistantChunk::Thought { message_id, .. } => {
                                self.assistant_chunk_index
                                    .insert((true, message_id.clone()), (ix, chunk_ix));
                            }
                            AssistantChunk::Image { .. } | AssistantChunk::Audio { .. } => {}
                        }
                    }
                }
                ThreadEntry::ToolCall(tc) => {
                    self.tool_call_index.insert(tc.id.clone(), ix);
                    for block in &tc.blocks {
                        match block {
                            ToolCallBlock::Terminal { terminal_id } => {
                                self.terminal_to_tool_call.insert(terminal_id.clone(), ix);
                            }
                            ToolCallBlock::SubagentSession { session_id } => {
                                self.subagent_to_tool_call.insert(session_id.clone(), ix);
                            }
                            _ => {}
                        }
                    }
                }
                ThreadEntry::SessionMessage(msg) => {
                    self.session_msg_index.insert(msg.message_id.clone(), ix);
                }
                ThreadEntry::Compaction(comp) => {
                    self.compaction_index.insert(comp.id.clone(), ix);
                }
                ThreadEntry::Notice(_) | ThreadEntry::Error(_) => {}
            }
        }
    }

    fn index_tool_call_blocks(&mut self, entry_ix: usize, blocks: &[ToolCallBlock]) {
        for block in blocks {
            match block {
                ToolCallBlock::Terminal { terminal_id } => {
                    self.terminal_to_tool_call
                        .insert(terminal_id.clone(), entry_ix);
                }
                ToolCallBlock::SubagentSession { session_id } => {
                    self.subagent_to_tool_call
                        .insert(session_id.clone(), entry_ix);
                }
                _ => {}
            }
        }
    }

    /// If `grandchild_sid` was previously created as an orphan direct child of `self`
    /// (because its events arrived before its real parent announced it), move it under
    /// `parent_sid` without losing its entries or creating a duplicate node.
    fn reparent_orphan_subagent(&mut self, parent_sid: &str, grandchild_sid: &str) {
        if parent_sid == grandchild_sid {
            return;
        }
        if !self.subagents.contains_key(grandchild_sid) {
            return;
        }
        if self.find_thread(parent_sid).is_none() {
            return;
        }
        if let Some(orphan) = self.subagents.remove(grandchild_sid) {
            self.subagent_order.retain(|sid| sid != grandchild_sid);
            if let Some(parent) = self.find_thread_mut(parent_sid) {
                if !parent.subagents.contains_key(grandchild_sid) {
                    parent.subagents.insert(grandchild_sid.to_string(), orphan);
                    parent.subagent_order.push(grandchild_sid.to_string());
                } else if let Some(existing) = parent.subagents.get_mut(grandchild_sid) {
                    // Merge any entries that arrived on the orphan if the target was empty.
                    if existing.entries.is_empty() && !orphan.entries.is_empty() {
                        *existing = orphan;
                    }
                }
            }
        }
    }

    /// Apply an incoming [`AgentEvent`] to this thread tree, returning the [`ThreadChange`]
    /// scoped to `viewed_session_id` (`None` = this root thread, `Some(sid)` = inspected subagent).
    pub fn apply_event_for_view(
        &mut self,
        event: &AgentEvent,
        viewed_session_id: Option<&str>,
    ) -> ThreadChange {
        if let AgentEvent::SessionEvent {
            session_id,
            event: inner,
        } = event
        {
            if self.session_id.is_none() || self.session_id.as_deref() == Some(session_id.as_str())
            {
                return self.apply_event_for_view(inner, viewed_session_id);
            }
            return ThreadChange::None;
        }

        let Some(view_sid) = viewed_session_id else {
            return self.apply_event(event);
        };
        if self.session_id.as_deref() == Some(view_sid) {
            return self.apply_event(event);
        }

        match event {
            AgentEvent::SubagentEvent {
                session_id,
                event: inner,
            } if session_id == view_sid => {
                if let AgentEvent::SubagentUpdated {
                    session_id: grandchild_sid,
                    ..
                } = inner.as_ref()
                {
                    self.reparent_orphan_subagent(session_id, grandchild_sid);
                }
                if let Some(child) = self.find_thread_mut(session_id) {
                    child.apply_event(inner)
                } else {
                    self.apply_event(event);
                    ThreadChange::StateOnly
                }
            }
            AgentEvent::SubagentEvent { session_id, .. } => {
                let change = self.apply_event(event);
                if matches!(change, ThreadChange::Reset) {
                    ThreadChange::Reset
                } else if let Some(viewed) = self.find_thread(view_sid)
                    && let Some(ix) = viewed.find_tool_call_referencing_subagent(session_id)
                {
                    ThreadChange::Updated(ix)
                } else {
                    ThreadChange::StateOnly
                }
            }
            AgentEvent::SessionCreated { .. }
            | AgentEvent::SessionResuming { .. }
            | AgentEvent::Disconnected { .. } => {
                self.apply_event(event);
                ThreadChange::Reset
            }
            AgentEvent::Connected { session_id, .. }
                if self.session_id.as_deref() != Some(session_id.as_str()) =>
            {
                self.apply_event(event);
                ThreadChange::Reset
            }
            _ => {
                let change = self.apply_event(event);
                if matches!(change, ThreadChange::Reset) {
                    ThreadChange::Reset
                } else {
                    ThreadChange::StateOnly
                }
            }
        }
    }

    /// Apply an incoming [`AgentEvent`] to this thread's state.
    pub fn apply_event(&mut self, event: &AgentEvent) -> ThreadChange {
        if matches!(
            event,
            AgentEvent::SubagentUpdated { .. }
                | AgentEvent::SubagentEvent { .. }
                | AgentEvent::Disconnected { .. }
        ) {
            self.subagents_revision = self.subagents_revision.wrapping_add(1);
        }
        let change = self.apply_event_inner(event);
        if matches!(
            event,
            AgentEvent::Disconnected { .. } | AgentEvent::AuthRequired { .. }
        ) {
            self.entries_revision = self.entries_revision.wrapping_add(1);
            self.last_non_tail_rev = self.entries_revision;
        }
        self.record_entry_change(&change);
        change
    }

    fn apply_event_inner(&mut self, event: &AgentEvent) -> ThreadChange {
        match event {
            AgentEvent::Connecting { .. } | AgentEvent::AuthInProgress { .. } => {
                self.status = ThreadStatus::Idle { stop_reason: None };
                self.is_replaying = false;
                self.pending_permissions.clear();
                self.pending_elicitations.clear();
                ThreadChange::StateOnly
            }
            AgentEvent::AuthStatusUpdated(_)
            | AgentEvent::QuotaUpdated(_)
            | AgentEvent::Initialized { .. }
            | AgentEvent::SessionStatusReported { .. }
            | AgentEvent::SessionOptionsLoaded { .. }
            | AgentEvent::ProvidersListed(_) => ThreadChange::None,
            AgentEvent::AuthRequired { .. } => {
                self.session_id = None;
                self.title = None;
                self.status = ThreadStatus::Idle { stop_reason: None };
                self.is_replaying = false;
                self.pending_permissions.clear();
                self.pending_elicitations.clear();
                self.prompt_suggestions.clear();
                self.replay_cursor = None;
                self.terminals.clear();
                ThreadChange::StateOnly
            }
            AgentEvent::Connected {
                session_id,
                config_options,
                available_commands,
                capabilities,
                ..
            } => {
                self.capabilities = capabilities.clone();
                let is_different_session = self.session_id.as_deref() != Some(session_id.as_str());
                if is_different_session && !self.entries.is_empty() {
                    self.reset_session(
                        Some(session_id.clone()),
                        None,
                        config_options.clone(),
                        available_commands.clone(),
                    )
                } else {
                    self.session_id = Some(session_id.clone());
                    self.config_options = config_options.clone();
                    self.available_commands = available_commands.clone();
                    self.status = ThreadStatus::Idle { stop_reason: None };
                    self.is_replaying = false;
                    ThreadChange::StateOnly
                }
            }
            AgentEvent::Disconnected { .. } => {
                self.session_id = None;
                self.title = None;
                self.status = ThreadStatus::Idle { stop_reason: None };
                self.is_replaying = false;
                self.pending_permissions.clear();
                self.pending_elicitations.clear();
                self.config_options.clear();
                self.available_commands.clear();
                self.prompt_suggestions.clear();
                self.replay_cursor = None;
                self.usage = None;
                self.last_turn_tokens = None;
                self.counted_tokens = None;
                self.cumulative_tokens = None;
                self.turn_has_usage = false;
                self.turns_with_usage = 0;
                self.usage_history.clear();
                self.plans.clear();
                self.terminals.clear();
                self.subagents.clear();
                self.subagent_order.clear();
                ThreadChange::StateOnly
            }
            AgentEvent::SessionCreated {
                session_id,
                cwd,
                config_options,
                available_commands,
                ..
            } => {
                let change = self.reset_session(
                    Some(session_id.clone()),
                    None,
                    config_options.clone(),
                    available_commands.clone(),
                );
                if let Some(dir) = cwd {
                    self.cwd = Some(dir.clone());
                }
                change
            }
            AgentEvent::SessionResuming { session_id, title } => {
                let same = self.session_id.as_deref() == Some(session_id.as_str());
                let cwd = self.cwd.take().filter(|_| same);
                let change = self.reset_session(
                    Some(session_id.clone()),
                    title.clone(),
                    Vec::new(),
                    Vec::new(),
                );
                self.cwd = cwd;
                self.is_replaying = true;
                change
            }
            AgentEvent::SessionResumed {
                session_id,
                title,
                config_options,
                available_commands,
            } => {
                self.session_id = Some(session_id.clone());
                if self.title.is_none() {
                    self.title = title.clone();
                }
                self.config_options = config_options.clone();
                self.available_commands = available_commands.clone();
                self.is_replaying = false;
                ThreadChange::StateOnly
            }
            AgentEvent::SessionEvent { session_id, event } => {
                if self.session_id.is_none()
                    || self.session_id.as_deref() == Some(session_id.as_str())
                {
                    self.apply_event(event)
                } else {
                    ThreadChange::None
                }
            }
            AgentEvent::SessionsListed { .. }
            | AgentEvent::DelegatedSessionFailed { .. }
            | AgentEvent::SessionClosed { .. }
            | AgentEvent::SessionDeleted { .. }
            | AgentEvent::SessionArchived { .. } => ThreadChange::None,
            AgentEvent::SessionInfoUpdated {
                session_id, title, ..
            } => {
                if self.session_id.as_deref() == Some(session_id.as_str()) {
                    match title {
                        FieldPatch::Set(t) => self.title = Some(t.clone()),
                        FieldPatch::Clear => self.title = None,
                        FieldPatch::Unchanged => {}
                    }
                    ThreadChange::StateOnly
                } else {
                    ThreadChange::None
                }
            }
            AgentEvent::PromptAccepted { message_id } => {
                self.turn_accepted = true;
                self.bind_prompt_message_id(message_id)
            }
            AgentEvent::UserMessageChunk { message_id, text } => {
                self.append_user_chunk(message_id, text)
            }
            AgentEvent::UserMessagePatch {
                message_id,
                content,
            } => self.patch_user_message(message_id, content),
            AgentEvent::AgentMessageChunk { message_id, text } => {
                self.append_assistant_chunk(false, message_id, text)
            }
            AgentEvent::AgentImageChunk {
                message_id,
                mime_type,
                data_base64,
            } => self.append_assistant_image(message_id, mime_type, data_base64),
            AgentEvent::AgentAudioChunk {
                message_id,
                mime_type,
                data_base64,
            } => self.append_assistant_audio(message_id, mime_type, data_base64),
            AgentEvent::AgentMessagePatch {
                message_id,
                content,
            } => self.patch_assistant_chunk(false, message_id, content),
            AgentEvent::AgentThoughtChunk { message_id, text } => {
                self.append_assistant_chunk(true, message_id, text)
            }
            AgentEvent::AgentThoughtPatch {
                message_id,
                content,
            } => self.patch_assistant_chunk(true, message_id, content),
            AgentEvent::ToolCallUpdate {
                id,
                title,
                name,
                kind,
                status,
                blocks,
                locations,
                raw_input,
                raw_output,
                cancellable,
            } => self.upsert_tool_call(
                id,
                title,
                name.as_deref(),
                kind,
                status,
                blocks,
                locations,
                raw_input,
                raw_output,
                cancellable,
            ),
            AgentEvent::ToolCallContentChunk { id, block } => {
                self.append_tool_call_block(id, block)
            }
            AgentEvent::TerminalUpdated {
                terminal_id,
                command,
                cwd,
                output,
                exit_status,
                size,
                cancellable,
            } => self.upsert_terminal(
                terminal_id,
                command,
                cwd,
                output,
                exit_status,
                size,
                cancellable,
            ),
            AgentEvent::TerminalOutputChunk { terminal_id, bytes } => {
                self.append_terminal_output(terminal_id, bytes)
            }
            AgentEvent::CompactionUpdate {
                id,
                status,
                summary,
                error,
            } => {
                let is_completed = matches!(status, FieldPatch::Set(s) if s == "completed");
                let change = self.upsert_compaction(id, status, summary, error);
                if is_completed {
                    self.record_usage_sample(true, None);
                }
                change
            }
            AgentEvent::CompactionSummaryChunk { id, text } => {
                self.append_compaction_summary(id, text)
            }
            AgentEvent::SessionState(activity) => {
                if !self.status.is_running() && !matches!(activity, SessionActivity::Idle { .. }) {
                    self.begin_turn();
                    self.turn_accepted = true;
                }
                self.status = match activity {
                    SessionActivity::Idle { stop_reason } => ThreadStatus::Idle {
                        stop_reason: stop_reason.clone(),
                    },
                    SessionActivity::Running => {
                        self.prompt_suggestions.clear();
                        ThreadStatus::Running
                    }
                    SessionActivity::RequiresAction => ThreadStatus::RequiresAction,
                };
                ThreadChange::StateOnly
            }
            AgentEvent::BackgroundWorkUpdated(items) => {
                self.background_work = Some(items.clone());
                ThreadChange::StateOnly
            }
            AgentEvent::ReplayComplete => {
                self.is_replaying = false;
                ThreadChange::StateOnly
            }
            AgentEvent::ConfigOptionsUpdated(options) => {
                self.config_options = options.clone();
                ThreadChange::StateOnly
            }
            AgentEvent::AvailableCommandsUpdated(commands) => {
                self.available_commands = commands.clone();
                ThreadChange::StateOnly
            }
            AgentEvent::PromptSuggestionsUpdated(suggestions) => {
                self.prompt_suggestions = suggestions.clone();
                ThreadChange::StateOnly
            }
            AgentEvent::CursorUpdated {
                session_id,
                cursor,
                anchor,
                capabilities,
            } => {
                if self.session_id.as_deref() == Some(session_id.as_str()) {
                    self.replay_cursor = cursor.clone();
                    if let Some(cid) = cursor {
                        if let Some(existing) =
                            self.cursors.iter_mut().find(|c| c.cursor_id == *cid)
                        {
                            if existing.anchor.is_none() && anchor.is_some() {
                                existing.anchor = anchor.clone();
                            }
                            match capabilities {
                                FieldPatch::Unchanged => {}
                                FieldPatch::Clear => {
                                    existing.capabilities = CursorCapabilitiesUi::default();
                                }
                                FieldPatch::Set(caps) => existing.capabilities = *caps,
                            }
                        } else {
                            let initial_caps = match capabilities {
                                FieldPatch::Set(caps) => *caps,
                                FieldPatch::Clear | FieldPatch::Unchanged => {
                                    CursorCapabilitiesUi::default()
                                }
                            };
                            self.cursors.push(SessionCursorUi {
                                cursor_id: cid.clone(),
                                anchor: anchor.clone(),
                                capabilities: initial_caps,
                            });
                        }
                    }
                    ThreadChange::StateOnly
                } else {
                    ThreadChange::None
                }
            }
            AgentEvent::SessionRewound {
                session_id,
                cursor_id,
            } => {
                if self.session_id.as_deref() == Some(session_id.as_str()) {
                    self.apply_session_rewound(cursor_id)
                } else {
                    ThreadChange::None
                }
            }
            AgentEvent::UsageUpdated {
                used,
                size,
                cost,
                cumulative,
            } => {
                match cumulative {
                    FieldPatch::Set(total) => self.cumulative_tokens = Some(total.clone()),
                    FieldPatch::Clear => self.cumulative_tokens = None,
                    FieldPatch::Unchanged => {}
                }
                let prev = self.usage.as_ref();
                let next_used = match used {
                    FieldPatch::Set(v) => Some(*v),
                    FieldPatch::Clear => None,
                    FieldPatch::Unchanged => prev.map(|u| u.used),
                };
                let next_size = match size {
                    FieldPatch::Set(v) => Some(*v),
                    FieldPatch::Clear => None,
                    FieldPatch::Unchanged => prev.map(|u| u.size),
                };
                let next_cost: Option<CostInfo> = match cost {
                    FieldPatch::Set(c) => Some(c.clone()),
                    FieldPatch::Clear => None,
                    FieldPatch::Unchanged => prev.and_then(|u| u.cost.clone()),
                };
                self.usage = if next_used.is_none() && next_size.is_none() && next_cost.is_none() {
                    None
                } else {
                    Some(UsageInfo {
                        used: next_used.unwrap_or(0),
                        size: next_size.unwrap_or(0),
                        cost: next_cost,
                    })
                };
                if self.usage.is_some() {
                    self.record_usage_sample(false, None);
                }
                ThreadChange::StateOnly
            }
            AgentEvent::TokenUsage(new) => {
                // Not part of the history: what comes during a replay was counted back then.
                if self.is_replaying {
                    return ThreadChange::None;
                }
                if !self.turn_has_usage {
                    self.turn_has_usage = true;
                    self.last_turn_tokens = None;
                    self.turns_with_usage = self.turns_with_usage.saturating_add(1);
                }
                for sum in [&mut self.last_turn_tokens, &mut self.counted_tokens] {
                    sum.get_or_insert_default().accumulate(new);
                }
                self.record_usage_sample(false, Some(new.total_tokens));
                ThreadChange::StateOnly
            }
            AgentEvent::PlanUpdated(snapshot) => {
                if let Some(existing) = self
                    .plans
                    .iter_mut()
                    .find(|p| p.plan_id == snapshot.plan_id)
                {
                    *existing = snapshot.clone();
                } else {
                    self.plans.push(snapshot.clone());
                }
                ThreadChange::StateOnly
            }
            AgentEvent::PlanRemoved { plan_id } => {
                self.plans.retain(|p| p.plan_id != *plan_id);
                ThreadChange::StateOnly
            }
            AgentEvent::PermissionRequested(perm) => {
                self.pending_permissions.push(perm.clone());
                ThreadChange::StateOnly
            }
            AgentEvent::PermissionCancelled { request_id } => {
                if self.resolve_permission(*request_id).is_some() {
                    ThreadChange::StateOnly
                } else {
                    ThreadChange::None
                }
            }
            AgentEvent::ElicitationRequested(elicit) => {
                self.pending_elicitations.push(elicit.clone());
                ThreadChange::StateOnly
            }
            AgentEvent::ElicitationCancelled { request_id } => {
                if self.resolve_elicitation(*request_id).is_some() {
                    ThreadChange::StateOnly
                } else {
                    ThreadChange::None
                }
            }
            AgentEvent::ElicitationCompleted { elicitation_id } => {
                let before = self.pending_elicitations.len();
                self.pending_elicitations.retain(|e| {
                    !matches!(
                        &e.mode,
                        ElicitationModeUi::Url {
                            elicitation_id: id,
                            ..
                        } if id == elicitation_id
                    )
                });
                if self.pending_elicitations.len() != before {
                    ThreadChange::StateOnly
                } else {
                    ThreadChange::None
                }
            }
            AgentEvent::SubagentUpdated {
                parent_session_id,
                session_id,
                title,
                description,
                state,
                cwd,
                cancellable,
            } => {
                if self.session_id.as_deref() != Some(parent_session_id.as_str())
                    && parent_session_id != session_id
                    && self.find_thread(parent_session_id).is_some()
                {
                    self.reparent_orphan_subagent(parent_session_id, session_id);
                    if let Some(parent) = self.find_thread_mut(parent_session_id) {
                        parent.upsert_subagent(
                            session_id,
                            title,
                            description,
                            state,
                            cwd,
                            cancellable,
                        );
                    }
                    if let Some(ix) = self.find_tool_call_referencing_subagent(session_id) {
                        ThreadChange::Updated(ix)
                    } else {
                        ThreadChange::StateOnly
                    }
                } else {
                    self.upsert_subagent(session_id, title, description, state, cwd, cancellable)
                }
            }
            AgentEvent::SessionMessagePatch {
                message_id,
                sender_session_id,
                recipient_session_id,
                content,
            } => self.upsert_session_message(
                message_id,
                sender_session_id,
                recipient_session_id,
                content,
            ),
            AgentEvent::SessionMessageChunk { message_id, text } => {
                self.append_session_message_chunk(message_id, text)
            }
            AgentEvent::SubagentEvent { session_id, event } => {
                if let AgentEvent::SubagentUpdated {
                    session_id: grandchild_sid,
                    ..
                } = event.as_ref()
                {
                    self.reparent_orphan_subagent(session_id, grandchild_sid);
                }
                if let Some(child) = self.find_thread_mut(session_id) {
                    child.apply_event(event);
                } else {
                    let child = self.ensure_direct_subagent_mut(session_id);
                    child.apply_event(event);
                }
                if let Some(ix) = self.find_tool_call_referencing_subagent(session_id) {
                    ThreadChange::Updated(ix)
                } else {
                    ThreadChange::StateOnly
                }
            }
            AgentEvent::McpMessageHandled { .. } | AgentEvent::AgentStderr(_) => ThreadChange::None,
            AgentEvent::Notice(msg) => {
                let ix = self.entries.len();
                self.entries
                    .push(ThreadEntry::Notice(NoticeEntry::new(msg.clone())));
                ThreadChange::Appended(ix..ix + 1)
            }
            AgentEvent::Error(err) | AgentEvent::PromptRejected { error: err, .. } => {
                // Other requests (an option, a rename, a cancel) can fail while a turn runs on, and
                // so can a prompt sent during the turn.
                if matches!(event, AgentEvent::PromptRejected { .. })
                    && !(self.is_running() && self.turn_accepted)
                {
                    self.status = ThreadStatus::Idle { stop_reason: None };
                    self.is_replaying = false;
                }
                if self.session_id.is_some() {
                    let ix = self.entries.len();
                    self.entries
                        .push(ThreadEntry::Error(ErrorEntry::new(err.clone())));
                    ThreadChange::Appended(ix..ix + 1)
                } else {
                    ThreadChange::StateOnly
                }
            }
        }
    }

    fn bind_prompt_message_id(&mut self, message_id: &str) -> ThreadChange {
        let already_bound = self.find_user_message_by_id(message_id);
        let unbound = self.find_last_unbound_user_message();

        match (already_bound, unbound) {
            (Some(bound_ix), Some(unbound_ix)) if bound_ix != unbound_ix => {
                let attachments = if let ThreadEntry::User(u) = &self.entries[unbound_ix] {
                    u.attachments.clone()
                } else {
                    Vec::new()
                };
                if let ThreadEntry::User(bound) = &mut self.entries[bound_ix]
                    && bound.attachments.is_empty()
                {
                    bound.attachments = attachments;
                }
                self.entries.remove(unbound_ix);
                self.rebuild_entry_indices();
                ThreadChange::Reset
            }
            (None, Some(unbound_ix)) => {
                self.bind_user_message(unbound_ix, message_id);
                ThreadChange::StateOnly
            }
            _ => ThreadChange::None,
        }
    }

    fn current_turn_ix(&self) -> usize {
        let user_turns = self
            .entries
            .iter()
            .filter(|e| matches!(e, ThreadEntry::User(_)))
            .count();
        let has_leading_non_user = self
            .entries
            .first()
            .is_some_and(|e| !matches!(e, ThreadEntry::User(_)));
        let total = user_turns + usize::from(has_leading_non_user);
        total.saturating_sub(1)
    }

    fn record_usage_sample(&mut self, is_compaction: bool, turn_tokens: Option<u64>) {
        let turn_ix = self.current_turn_ix();
        let usage = self.usage.as_ref();
        let context_used = usage.map(|u| u.used);
        let context_size = usage.filter(|u| u.size > 0).map(|u| u.size);
        let cost_amount = usage.and_then(|u| u.cost.as_ref()).map(|c| c.amount);
        let cost_currency = usage
            .and_then(|u| u.cost.as_ref())
            .map(|c| c.currency.clone());

        if !is_compaction
            && let Some(last) = self.usage_history.last_mut()
            && last.turn_ix == turn_ix
            && !last.is_compaction
        {
            last.timestamp = Utc::now();
            if context_used.is_some() {
                last.context_used = context_used;
            }
            if context_size.is_some() {
                last.context_size = context_size;
            }
            if cost_amount.is_some() {
                last.cost_amount = cost_amount;
                last.cost_currency = cost_currency;
            }
            if let Some(toks) = turn_tokens {
                last.turn_tokens = Some(last.turn_tokens.unwrap_or(0).saturating_add(toks));
            }
            return;
        }

        // Keep history bounded even in thousand-turn sessions.
        const MAX_USAGE_HISTORY: usize = 512;
        if self.usage_history.len() >= MAX_USAGE_HISTORY {
            self.usage_history.remove(0);
        }
        self.usage_history.push(UsageSample {
            turn_ix,
            timestamp: Utc::now(),
            context_used,
            context_size,
            cost_amount,
            cost_currency,
            turn_tokens,
            is_compaction,
        });
    }

    fn append_user_chunk(&mut self, message_id: &str, delta: &str) -> ThreadChange {
        if let Some(ix) = self.find_user_message_by_id(message_id) {
            if !self.skip_echo(ix, message_id, delta)
                && let ThreadEntry::User(u) = &mut self.entries[ix]
            {
                u.content.push_str(delta);
            }
            return ThreadChange::Updated(ix);
        }

        if !self.is_replaying
            && let Some(ix) = self.find_last_unbound_user_message()
        {
            self.bind_user_message(ix, message_id);
            self.skip_echo(ix, message_id, delta);
            return ThreadChange::Updated(ix);
        }

        let ix = self.entries.len();
        self.entries
            .push(ThreadEntry::User(UserMessage::with_id(message_id, delta)));
        self.user_msg_index.insert(message_id.to_string(), ix);
        ThreadChange::Appended(ix..ix + 1)
    }

    /// Give the prompt at `ix`, which was sent from here, the message ID of the agent.
    fn bind_user_message(&mut self, ix: usize, message_id: &str) {
        if let ThreadEntry::User(u) = &mut self.entries[ix] {
            u.message_id = Some(message_id.to_string());
            self.pending_echo
                .insert(message_id.to_string(), 0..u.content.len());
        }
        self.user_msg_index.insert(message_id.to_string(), ix);
    }

    /// Whether `delta` is the next part of the agent's echo of a prompt sent from here.
    fn skip_echo(&mut self, ix: usize, message_id: &str, delta: &str) -> bool {
        let Some(pending) = self.pending_echo.get_mut(message_id) else {
            return false;
        };
        let ThreadEntry::User(u) = &self.entries[ix] else {
            return false;
        };
        let is_echo = u
            .content
            .get(pending.clone())
            .is_some_and(|rest| rest.starts_with(delta));
        if is_echo {
            pending.start += delta.len();
        }
        is_echo
    }

    fn patch_user_message(&mut self, message_id: &str, patch: &FieldPatch<String>) -> ThreadChange {
        if let Some(ix) = self.find_user_message_by_id(message_id) {
            if let ThreadEntry::User(u) = &mut self.entries[ix] {
                match patch {
                    FieldPatch::Unchanged => return ThreadChange::None,
                    FieldPatch::Clear => u.content.clear(),
                    FieldPatch::Set(text) => u.content.set(text.clone()),
                }
                self.pending_echo.remove(message_id);
            }
            return ThreadChange::Updated(ix);
        }

        if !self.is_replaying
            && let Some(ix) = self.find_last_unbound_user_message()
        {
            self.bind_user_message(ix, message_id);
            if let FieldPatch::Set(text) = patch
                && !text.is_empty()
                && let ThreadEntry::User(u) = &mut self.entries[ix]
            {
                u.content.set(text.clone());
                self.pending_echo.remove(message_id);
            }
            return ThreadChange::Updated(ix);
        }

        match patch {
            FieldPatch::Unchanged | FieldPatch::Clear => ThreadChange::None,
            FieldPatch::Set(text) => {
                let ix = self.entries.len();
                self.entries.push(ThreadEntry::User(UserMessage::with_id(
                    message_id,
                    text.clone(),
                )));
                self.user_msg_index.insert(message_id.to_string(), ix);
                ThreadChange::Appended(ix..ix + 1)
            }
        }
    }

    fn find_user_message_by_id(&self, message_id: &str) -> Option<usize> {
        let &ix = self.user_msg_index.get(message_id)?;
        if let Some(ThreadEntry::User(u)) = self.entries.get(ix)
            && u.message_id.as_deref() == Some(message_id)
        {
            Some(ix)
        } else {
            None
        }
    }

    fn find_last_unbound_user_message(&self) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .rev()
            .find_map(|(ix, entry)| {
                if let ThreadEntry::User(u) = entry
                    && u.message_id.is_none()
                {
                    Some(ix)
                } else {
                    None
                }
            })
    }

    fn append_assistant_image(
        &mut self,
        message_id: &str,
        mime_type: &str,
        data_base64: &str,
    ) -> ThreadChange {
        let new_chunk =
            AssistantChunk::new_image(message_id.to_string(), mime_type.to_string(), data_base64);
        self.media_messages.insert(message_id.to_string());
        if let Some(last_ix) = self.entries.len().checked_sub(1)
            && let ThreadEntry::Assistant(msg) = &mut self.entries[last_ix]
        {
            msg.chunks.push(new_chunk);
            return ThreadChange::Updated(last_ix);
        }

        let ix = self.entries.len();
        self.entries
            .push(ThreadEntry::Assistant(AssistantMessage::new(new_chunk)));
        ThreadChange::Appended(ix..ix + 1)
    }

    fn append_assistant_audio(
        &mut self,
        message_id: &str,
        mime_type: &str,
        data_base64: &str,
    ) -> ThreadChange {
        let new_chunk =
            AssistantChunk::new_audio(message_id.to_string(), mime_type.to_string(), data_base64);
        self.media_messages.insert(message_id.to_string());
        if let Some(last_ix) = self.entries.len().checked_sub(1)
            && let ThreadEntry::Assistant(msg) = &mut self.entries[last_ix]
        {
            msg.chunks.push(new_chunk);
            return ThreadChange::Updated(last_ix);
        }

        let ix = self.entries.len();
        self.entries
            .push(ThreadEntry::Assistant(AssistantMessage::new(new_chunk)));
        ThreadChange::Appended(ix..ix + 1)
    }

    fn append_assistant_chunk(
        &mut self,
        is_thought: bool,
        message_id: &str,
        delta: &str,
    ) -> ThreadChange {
        let after_media = !is_thought
            && self.media_messages.contains(message_id)
            && self
                .message_parts(message_id)
                .next_back()
                .is_some_and(|at| {
                    self.assistant_chunk_index.get(&(false, message_id.into())) != Some(&at)
                });
        if !after_media
            && let Some((entry_ix, chunk)) = self.find_assistant_chunk_mut(is_thought, message_id)
            && let Some(buf) = chunk.content_mut()
        {
            buf.push_str(delta);
            return ThreadChange::Updated(entry_ix);
        }

        let new_chunk = make_chunk(is_thought, message_id.to_string(), delta.to_string());
        if let Some(last_ix) = self.entries.len().checked_sub(1)
            && let ThreadEntry::Assistant(msg) = &mut self.entries[last_ix]
        {
            let chunk_ix = msg.chunks.len();
            msg.chunks.push(new_chunk);
            self.assistant_chunk_index
                .insert((is_thought, message_id.to_string()), (last_ix, chunk_ix));
            return ThreadChange::Updated(last_ix);
        }

        let ix = self.entries.len();
        self.entries
            .push(ThreadEntry::Assistant(AssistantMessage::new(new_chunk)));
        self.assistant_chunk_index
            .insert((is_thought, message_id.to_string()), (ix, 0));
        ThreadChange::Appended(ix..ix + 1)
    }

    fn patch_assistant_chunk(
        &mut self,
        is_thought: bool,
        message_id: &str,
        patch: &FieldPatch<String>,
    ) -> ThreadChange {
        if !is_thought
            && !matches!(patch, FieldPatch::Unchanged)
            && self.media_messages.remove(message_id)
        {
            let text = match patch {
                FieldPatch::Set(text) => text.clone(),
                _ => String::new(),
            };
            return self.replace_message_parts(message_id, text);
        }
        match patch {
            FieldPatch::Unchanged => ThreadChange::None,
            FieldPatch::Clear => {
                if let Some((entry_ix, chunk)) =
                    self.find_assistant_chunk_mut(is_thought, message_id)
                    && let Some(buf) = chunk.content_mut()
                {
                    buf.clear();
                    ThreadChange::Updated(entry_ix)
                } else {
                    ThreadChange::None
                }
            }
            FieldPatch::Set(new_content) => {
                if let Some((entry_ix, chunk)) =
                    self.find_assistant_chunk_mut(is_thought, message_id)
                    && let Some(buf) = chunk.content_mut()
                {
                    buf.set(new_content.clone());
                    return ThreadChange::Updated(entry_ix);
                }

                let new_chunk = make_chunk(is_thought, message_id.to_string(), new_content.clone());
                if let Some(last_ix) = self.entries.len().checked_sub(1)
                    && let ThreadEntry::Assistant(msg) = &mut self.entries[last_ix]
                {
                    let chunk_ix = msg.chunks.len();
                    msg.chunks.push(new_chunk);
                    self.assistant_chunk_index
                        .insert((is_thought, message_id.to_string()), (last_ix, chunk_ix));
                    return ThreadChange::Updated(last_ix);
                }

                let ix = self.entries.len();
                self.entries
                    .push(ThreadEntry::Assistant(AssistantMessage::new(new_chunk)));
                self.assistant_chunk_index
                    .insert((is_thought, message_id.to_string()), (ix, 0));
                ThreadChange::Appended(ix..ix + 1)
            }
        }
    }

    /// Positions `(entry, chunk)` of the text, image and audio parts of an agent message.
    fn message_parts<'a>(
        &'a self,
        message_id: &'a str,
    ) -> impl DoubleEndedIterator<Item = (usize, usize)> + 'a {
        self.entries
            .iter()
            .enumerate()
            .flat_map(move |(ix, entry)| {
                let chunks = match entry {
                    ThreadEntry::Assistant(msg) => msg.chunks.as_slice(),
                    _ => &[],
                };
                chunks
                    .iter()
                    .enumerate()
                    .filter(move |(_, c)| !c.is_thought() && c.message_id() == message_id)
                    .map(move |(cix, _)| (ix, cix))
            })
    }

    /// Put `text` where an agent message begins and remove its other parts.
    fn replace_message_parts(&mut self, message_id: &str, text: String) -> ThreadChange {
        let parts: Vec<_> = self.message_parts(message_id).collect();
        let Some((&(first_ix, first_cix), rest)) = parts.split_first() else {
            return ThreadChange::None;
        };
        for &(ix, cix) in rest.iter().rev() {
            if let ThreadEntry::Assistant(msg) = &mut self.entries[ix] {
                msg.chunks.remove(cix);
            }
        }
        if let ThreadEntry::Assistant(msg) = &mut self.entries[first_ix] {
            msg.chunks[first_cix] = make_chunk(false, message_id.to_string(), text);
        }
        self.entries
            .retain(|e| !matches!(e, ThreadEntry::Assistant(msg) if msg.chunks.is_empty()));
        self.rebuild_entry_indices();
        ThreadChange::Reset
    }

    fn find_assistant_chunk_mut(
        &mut self,
        is_thought: bool,
        message_id: &str,
    ) -> Option<(usize, &mut AssistantChunk)> {
        let &(entry_ix, chunk_ix) = self
            .assistant_chunk_index
            .get(&(is_thought, message_id.to_string()))?;
        if let Some(ThreadEntry::Assistant(msg)) = self.entries.get_mut(entry_ix)
            && let Some(chunk) = msg.chunks.get_mut(chunk_ix)
        {
            let kind_matches = if is_thought {
                chunk.is_thought()
            } else {
                chunk.is_text()
            };
            if kind_matches && chunk.message_id() == message_id {
                return Some((entry_ix, chunk));
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_tool_call(
        &mut self,
        id: &str,
        title: &FieldPatch<String>,
        name: Option<&str>,
        kind: &FieldPatch<String>,
        status: &FieldPatch<String>,
        blocks: &FieldPatch<Vec<ToolCallBlock>>,
        locations: &FieldPatch<Vec<ToolCallLocationUi>>,
        raw_input: &FieldPatch<String>,
        raw_output: &FieldPatch<String>,
        cancellable: &FieldPatch<bool>,
    ) -> ThreadChange {
        if let Some((ix, tc)) = self.find_tool_call_mut(id) {
            match title {
                FieldPatch::Set(t) => tc.title = t.clone(),
                FieldPatch::Clear => tc.title = id.to_string(),
                FieldPatch::Unchanged => {}
            }
            // The name stands in only while the call has no title of its own (its id).
            if let Some(name) = name
                && !matches!(title, FieldPatch::Set(t) if !t.is_empty())
                && (tc.title.is_empty() || tc.title == id)
            {
                tc.title = name.to_string();
            }
            match kind {
                FieldPatch::Set(k) => tc.kind = Some(k.clone()),
                FieldPatch::Clear => tc.kind = None,
                FieldPatch::Unchanged => {}
            }
            match status {
                FieldPatch::Set(s) => {
                    tc.status = s.clone();
                    if ToolCallEntry::is_terminal_status(&tc.status) {
                        tc.completed_at.get_or_insert_with(chrono::Utc::now);
                    } else {
                        tc.completed_at = None;
                    }
                }
                FieldPatch::Clear => {
                    tc.status = "pending".to_string();
                    tc.completed_at = None;
                }
                FieldPatch::Unchanged => {}
            }
            let new_blocks = match blocks {
                FieldPatch::Set(b) => {
                    tc.blocks = b.clone();
                    Some(b.as_slice())
                }
                FieldPatch::Clear => {
                    tc.blocks.clear();
                    None
                }
                FieldPatch::Unchanged => None,
            };
            match locations {
                FieldPatch::Set(locs) => tc.locations = locs.clone(),
                FieldPatch::Clear => tc.locations.clear(),
                FieldPatch::Unchanged => {}
            }
            match raw_input {
                FieldPatch::Set(s) => tc.raw_input = Some(s.clone()),
                FieldPatch::Clear => tc.raw_input = None,
                FieldPatch::Unchanged => {}
            }
            match raw_output {
                FieldPatch::Set(s) => tc.raw_output = Some(s.clone()),
                FieldPatch::Clear => tc.raw_output = None,
                FieldPatch::Unchanged => {}
            }
            match cancellable {
                FieldPatch::Set(c) => tc.cancellable = *c,
                FieldPatch::Clear => tc.cancellable = false,
                FieldPatch::Unchanged => {}
            }
            if !matches!(blocks, FieldPatch::Unchanged)
                || !matches!(raw_input, FieldPatch::Unchanged)
                || !matches!(raw_output, FieldPatch::Unchanged)
            {
                tc.touch_content();
            }
            if let Some(blocks_slice) = new_blocks {
                self.index_tool_call_blocks(ix, blocks_slice);
            }
            return ThreadChange::Updated(ix);
        }

        let initial_title = match title {
            FieldPatch::Set(t) if !t.is_empty() => t.clone(),
            _ => name.map_or_else(|| id.to_string(), str::to_string),
        };
        let initial_kind = match kind {
            FieldPatch::Set(k) => Some(k.clone()),
            _ => None,
        };
        let initial_status = match status {
            FieldPatch::Set(s) => s.clone(),
            _ => "pending".to_string(),
        };
        let initial_blocks = match blocks {
            FieldPatch::Set(b) => b.clone(),
            _ => Vec::new(),
        };
        let initial_locations = match locations {
            FieldPatch::Set(l) => l.clone(),
            _ => Vec::new(),
        };
        let initial_raw_input = match raw_input {
            FieldPatch::Set(s) => Some(s.clone()),
            _ => None,
        };
        let initial_raw_output = match raw_output {
            FieldPatch::Set(s) => Some(s.clone()),
            _ => None,
        };
        let initial_cancellable = match cancellable {
            FieldPatch::Set(c) => *c,
            _ => false,
        };

        let ix = self.entries.len();
        self.index_tool_call_blocks(ix, &initial_blocks);
        self.tool_call_index.insert(id.to_string(), ix);
        self.entries.push(ThreadEntry::ToolCall(ToolCallEntry::new(
            id.to_string(),
            initial_title,
            initial_kind,
            initial_status,
            initial_blocks,
            initial_locations,
            initial_raw_input,
            initial_raw_output,
            initial_cancellable,
        )));
        ThreadChange::Appended(ix..ix + 1)
    }

    fn append_tool_call_block(&mut self, id: &str, block: &ToolCallBlock) -> ThreadChange {
        if let Some((ix, tc)) = self.find_tool_call_mut(id) {
            if let (Some(ToolCallBlock::Text(existing)), ToolCallBlock::Text(delta)) =
                (tc.blocks.last_mut(), block)
            {
                if !existing.is_empty() {
                    existing.push('\n');
                }
                existing.push_str(delta);
            } else {
                tc.blocks.push(block.clone());
            }
            tc.touch_content();
            self.index_tool_call_blocks(ix, std::slice::from_ref(block));
            return ThreadChange::Updated(ix);
        }

        let ix = self.entries.len();
        self.index_tool_call_blocks(ix, std::slice::from_ref(block));
        self.tool_call_index.insert(id.to_string(), ix);
        self.entries.push(ThreadEntry::ToolCall(ToolCallEntry::new(
            id.to_string(),
            id.to_string(),
            None,
            "running".to_string(),
            vec![block.clone()],
            Vec::new(),
            None,
            None,
            false,
        )));
        ThreadChange::Appended(ix..ix + 1)
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_terminal(
        &mut self,
        terminal_id: &str,
        command: &FieldPatch<String>,
        cwd: &FieldPatch<PathBuf>,
        output: &FieldPatch<Vec<u8>>,
        exit_status: &FieldPatch<TerminalExitInfo>,
        size: &FieldPatch<(u16, u16)>,
        cancellable: &FieldPatch<bool>,
    ) -> ThreadChange {
        let term = self.terminals.entry(terminal_id.to_string()).or_default();

        match command {
            FieldPatch::Set(c) => term.command = Some(c.clone()),
            FieldPatch::Clear => term.command = None,
            FieldPatch::Unchanged => {}
        }
        match cwd {
            FieldPatch::Set(p) => term.cwd = Some(p.clone()),
            FieldPatch::Clear => term.cwd = None,
            FieldPatch::Unchanged => {}
        }
        match size {
            FieldPatch::Set((cols, rows)) => {
                term.size = Some((*cols, *rows));
                term.buffer.resize(*cols, *rows);
            }
            FieldPatch::Clear => {
                term.size = None;
            }
            FieldPatch::Unchanged => {}
        }
        match output {
            FieldPatch::Set(bytes) => term.buffer.replace(bytes),
            FieldPatch::Clear => term.buffer.clear(),
            FieldPatch::Unchanged => {}
        }
        match exit_status {
            FieldPatch::Set(es) => term.exit_status = Some(es.clone()),
            FieldPatch::Clear => term.exit_status = None,
            FieldPatch::Unchanged => {}
        }
        match cancellable {
            FieldPatch::Set(c) => term.cancellable = *c,
            FieldPatch::Clear => term.cancellable = false,
            FieldPatch::Unchanged => {}
        }

        if let Some(ix) = self.find_tool_call_referencing_terminal(terminal_id) {
            ThreadChange::Updated(ix)
        } else {
            ThreadChange::StateOnly
        }
    }

    fn append_terminal_output(&mut self, terminal_id: &str, bytes: &[u8]) -> ThreadChange {
        let term = self.terminals.entry(terminal_id.to_string()).or_default();
        term.buffer.feed(bytes);
        if let Some(ix) = self.find_tool_call_referencing_terminal(terminal_id) {
            ThreadChange::Updated(ix)
        } else {
            ThreadChange::StateOnly
        }
    }

    fn find_tool_call_referencing_terminal(&self, terminal_id: &str) -> Option<usize> {
        let &ix = self.terminal_to_tool_call.get(terminal_id)?;
        if matches!(self.entries.get(ix), Some(ThreadEntry::ToolCall(_))) {
            Some(ix)
        } else {
            None
        }
    }

    pub fn find_tool_call_referencing_subagent(&self, session_id: &str) -> Option<usize> {
        let &ix = self.subagent_to_tool_call.get(session_id)?;
        if matches!(self.entries.get(ix), Some(ThreadEntry::ToolCall(_))) {
            Some(ix)
        } else {
            None
        }
    }

    fn ensure_direct_subagent_mut(&mut self, session_id: &str) -> &mut AcpThread {
        if !self.subagents.contains_key(session_id) {
            let mut child = AcpThread::new();
            child.session_id = Some(session_id.to_string());
            self.subagents.insert(session_id.to_string(), child);
            self.subagent_order.push(session_id.to_string());
        }
        self.subagents
            .get_mut(session_id)
            .expect("subagent inserted")
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_subagent(
        &mut self,
        session_id: &str,
        title: &FieldPatch<String>,
        description: &FieldPatch<String>,
        state: &FieldPatch<SessionActivity>,
        cwd: &FieldPatch<PathBuf>,
        cancellable: &FieldPatch<bool>,
    ) -> ThreadChange {
        let child = self.ensure_direct_subagent_mut(session_id);
        match title {
            FieldPatch::Set(t) => child.title = Some(t.clone()),
            FieldPatch::Clear => child.title = None,
            FieldPatch::Unchanged => {}
        }
        match description {
            FieldPatch::Set(d) => child.description = Some(d.clone()),
            FieldPatch::Clear => child.description = None,
            FieldPatch::Unchanged => {}
        }
        match state {
            FieldPatch::Set(activity) => {
                if !child.status.is_running() && !matches!(activity, SessionActivity::Idle { .. }) {
                    child.begin_turn();
                }
                child.status = match activity {
                    SessionActivity::Idle { stop_reason } => ThreadStatus::Idle {
                        stop_reason: stop_reason.clone(),
                    },
                    SessionActivity::Running => ThreadStatus::Running,
                    SessionActivity::RequiresAction => ThreadStatus::RequiresAction,
                };
            }
            FieldPatch::Clear => {
                child.status = ThreadStatus::Idle { stop_reason: None };
            }
            FieldPatch::Unchanged => {}
        }
        match cwd {
            FieldPatch::Set(p) => child.cwd = Some(p.clone()),
            FieldPatch::Clear => child.cwd = None,
            FieldPatch::Unchanged => {}
        }
        match cancellable {
            FieldPatch::Set(c) => child.can_cancel = *c,
            FieldPatch::Clear => child.can_cancel = false,
            FieldPatch::Unchanged => {}
        }

        if let Some(ix) = self.find_tool_call_referencing_subagent(session_id) {
            ThreadChange::Updated(ix)
        } else {
            ThreadChange::StateOnly
        }
    }

    fn find_session_message_mut(
        &mut self,
        message_id: &str,
    ) -> Option<(usize, &mut SessionMessageEntry)> {
        let &ix = self.session_msg_index.get(message_id)?;
        if let Some(ThreadEntry::SessionMessage(msg)) = self.entries.get_mut(ix)
            && msg.message_id == message_id
        {
            Some((ix, msg))
        } else {
            None
        }
    }

    fn upsert_session_message(
        &mut self,
        message_id: &str,
        sender_session_id: &FieldPatch<String>,
        recipient_session_id: &FieldPatch<String>,
        content: &FieldPatch<String>,
    ) -> ThreadChange {
        if let Some((ix, msg)) = self.find_session_message_mut(message_id) {
            match sender_session_id {
                FieldPatch::Set(s) => msg.sender_session_id = Some(s.clone()),
                FieldPatch::Clear => msg.sender_session_id = None,
                FieldPatch::Unchanged => {}
            }
            match recipient_session_id {
                FieldPatch::Set(r) => msg.recipient_session_id = Some(r.clone()),
                FieldPatch::Clear => msg.recipient_session_id = None,
                FieldPatch::Unchanged => {}
            }
            match content {
                FieldPatch::Set(c) => msg.content.set(c.clone()),
                FieldPatch::Clear => msg.content.clear(),
                FieldPatch::Unchanged => {}
            }
            return ThreadChange::Updated(ix);
        }

        let sender = match sender_session_id {
            FieldPatch::Set(s) => Some(s.clone()),
            _ => None,
        };
        let recipient = match recipient_session_id {
            FieldPatch::Set(r) => Some(r.clone()),
            _ => None,
        };
        let text = match content {
            FieldPatch::Set(c) => c.clone(),
            _ => String::new(),
        };
        let ix = self.entries.len();
        self.session_msg_index.insert(message_id.to_string(), ix);
        self.entries
            .push(ThreadEntry::SessionMessage(SessionMessageEntry::new(
                message_id, sender, recipient, text,
            )));
        ThreadChange::Appended(ix..ix + 1)
    }

    fn append_session_message_chunk(&mut self, message_id: &str, text: &str) -> ThreadChange {
        if text.is_empty() {
            return ThreadChange::None;
        }
        if let Some((ix, msg)) = self.find_session_message_mut(message_id) {
            msg.content.push_str(text);
            return ThreadChange::Updated(ix);
        }
        let ix = self.entries.len();
        self.session_msg_index.insert(message_id.to_string(), ix);
        self.entries
            .push(ThreadEntry::SessionMessage(SessionMessageEntry::new(
                message_id, None, None, text,
            )));
        ThreadChange::Appended(ix..ix + 1)
    }

    fn find_tool_call_mut(&mut self, id: &str) -> Option<(usize, &mut ToolCallEntry)> {
        let &ix = self.tool_call_index.get(id)?;
        if let Some(ThreadEntry::ToolCall(tc)) = self.entries.get_mut(ix)
            && tc.id == id
        {
            Some((ix, tc))
        } else {
            None
        }
    }

    fn upsert_compaction(
        &mut self,
        id: &str,
        status: &FieldPatch<String>,
        summary: &FieldPatch<String>,
        error: &FieldPatch<String>,
    ) -> ThreadChange {
        if let Some((ix, comp)) = self.find_compaction_mut(id) {
            match status {
                FieldPatch::Set(s) => comp.status = s.clone(),
                FieldPatch::Clear => comp.status = "in_progress".to_string(),
                FieldPatch::Unchanged => {}
            }
            match summary {
                FieldPatch::Set(s) => comp.summary.set(s.clone()),
                FieldPatch::Clear => comp.summary.clear(),
                FieldPatch::Unchanged => {}
            }
            match error {
                FieldPatch::Set(e) => comp.error = Some(e.clone()),
                FieldPatch::Clear => comp.error = None,
                FieldPatch::Unchanged => {}
            }
            return ThreadChange::Updated(ix);
        }

        let initial_status = match status {
            FieldPatch::Set(s) => s.clone(),
            _ => "in_progress".to_string(),
        };
        let initial_summary = match summary {
            FieldPatch::Set(s) => s.clone(),
            _ => String::new(),
        };
        let initial_error = match error {
            FieldPatch::Set(e) => Some(e.clone()),
            _ => None,
        };

        let ix = self.entries.len();
        self.compaction_index.insert(id.to_string(), ix);
        self.entries
            .push(ThreadEntry::Compaction(CompactionEntry::new(
                id.to_string(),
                initial_status,
                initial_summary,
                initial_error,
            )));
        ThreadChange::Appended(ix..ix + 1)
    }

    fn append_compaction_summary(&mut self, id: &str, delta: &str) -> ThreadChange {
        if let Some((ix, comp)) = self.find_compaction_mut(id) {
            comp.summary.push_str(delta);
            return ThreadChange::Updated(ix);
        }

        let ix = self.entries.len();
        self.compaction_index.insert(id.to_string(), ix);
        self.entries
            .push(ThreadEntry::Compaction(CompactionEntry::new(
                id.to_string(),
                "in_progress".to_string(),
                delta.to_string(),
                None,
            )));
        ThreadChange::Appended(ix..ix + 1)
    }

    fn find_compaction_mut(&mut self, id: &str) -> Option<(usize, &mut CompactionEntry)> {
        let &ix = self.compaction_index.get(id)?;
        if let Some(ThreadEntry::Compaction(comp)) = self.entries.get_mut(ix)
            && comp.id == id
        {
            Some((ix, comp))
        } else {
            None
        }
    }
}

fn make_chunk(is_thought: bool, message_id: String, content: String) -> AssistantChunk {
    if is_thought {
        AssistantChunk::Thought {
            message_id,
            content: CachedText::new(content),
        }
    } else {
        AssistantChunk::Text {
            message_id,
            content: CachedText::new(content),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent::{PlanContentUi, PlanItemStatus, PlanItemUi};

    #[test]
    fn groups_interleaved_thought_and_text_in_single_assistant_entry() {
        let mut thread = AcpThread::new();
        assert_eq!(
            thread.push_user_message("hello", vec![]),
            ThreadChange::Appended(0..1)
        );
        assert!(thread.is_running());

        assert_eq!(
            thread.apply_event(&AgentEvent::AgentThoughtChunk {
                message_id: "t1".into(),
                text: "Let me ".into(),
            }),
            ThreadChange::Appended(1..2)
        );
        assert_eq!(
            thread.apply_event(&AgentEvent::AgentThoughtChunk {
                message_id: "t1".into(),
                text: "think.".into(),
            }),
            ThreadChange::Updated(1)
        );
        assert_eq!(
            thread.apply_event(&AgentEvent::AgentMessageChunk {
                message_id: "m1".into(),
                text: "Hi!".into(),
            }),
            ThreadChange::Updated(1)
        );

        assert_eq!(thread.entries().len(), 2);
        let ThreadEntry::Assistant(msg) = &thread.entries()[1] else {
            panic!("expected assistant entry");
        };
        assert_eq!(msg.chunks.len(), 2);
        assert_eq!(msg.chunks[0].content(), "Let me think.");
        assert!(msg.chunks[0].is_thought());
        assert_eq!(msg.chunks[1].content(), "Hi!");
        assert!(!msg.chunks[1].is_thought());
    }

    #[test]
    fn a_lost_connection_ends_the_turns_of_subagents() {
        let mut thread = AcpThread::new();
        thread.set_session_id(Some("root".into()));
        thread.apply_event(&AgentEvent::SubagentUpdated {
            parent_session_id: "root".into(),
            session_id: "child".into(),
            title: FieldPatch::Unchanged,
            description: FieldPatch::Unchanged,
            state: FieldPatch::Set(SessionActivity::Running),
            cwd: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });
        assert!(thread.subagents()["child"].is_running());
        thread.abort_turn();
        assert!(!thread.subagents()["child"].is_running());
    }

    fn user_chunk(text: &str) -> AgentEvent {
        AgentEvent::UserMessageChunk {
            message_id: "u".into(),
            text: text.into(),
        }
    }

    fn user_text(thread: &AcpThread) -> &str {
        match thread.entries() {
            [ThreadEntry::User(u)] => u.content.as_str(),
            other => panic!("expected one user message, got {other:?}"),
        }
    }

    #[test]
    fn chunks_of_a_loaded_user_message_are_all_kept() {
        for chunks in [&["- ", "one\n", "- ", "two"][..], &["10", "1", " MB"]] {
            let mut thread = AcpThread::new();
            for chunk in chunks {
                thread.apply_event(&user_chunk(chunk));
            }
            assert_eq!(user_text(&thread), chunks.concat());
        }
    }

    #[test]
    fn the_echo_of_a_sent_prompt_is_not_shown_twice() {
        let sent = "- one\n- two";
        let accepted = AgentEvent::PromptAccepted {
            message_id: "u".into(),
        };
        for accepted_first in [true, false] {
            for chunks in [&[sent][..], &["- ", "one\n", "- ", "two"]] {
                let mut thread = AcpThread::new();
                thread.push_user_message(sent, vec![]);
                if accepted_first {
                    thread.apply_event(&accepted);
                }
                for chunk in chunks {
                    thread.apply_event(&user_chunk(chunk));
                }
                assert_eq!(user_text(&thread), sent);

                // What the agent adds to the prompt is shown.
                thread.apply_event(&user_chunk(" (attached: a.txt)"));
                assert_eq!(user_text(&thread), format!("{sent} (attached: a.txt)"));
            }
        }
    }

    fn agent_text(text: &str) -> AgentEvent {
        AgentEvent::AgentMessageChunk {
            message_id: "m".into(),
            text: text.into(),
        }
    }

    fn agent_image() -> AgentEvent {
        AgentEvent::AgentImageChunk {
            message_id: "m".into(),
            mime_type: "image/png".into(),
            data_base64: "AAAA".into(),
        }
    }

    /// The parts of all agent messages, an image as its mime type.
    fn agent_parts(thread: &AcpThread) -> Vec<&str> {
        thread
            .entries()
            .iter()
            .filter_map(|e| match e {
                ThreadEntry::Assistant(msg) => Some(&msg.chunks),
                _ => None,
            })
            .flatten()
            .map(|c| c.content())
            .collect()
    }

    #[test]
    fn text_after_an_image_stays_after_it() {
        let mut thread = AcpThread::new();
        let streamed = [
            agent_text("Before"),
            agent_text(": "),
            agent_image(),
            agent_text("After"),
            agent_text(": "),
            agent_image(),
        ];
        for event in &streamed {
            thread.apply_event(event);
        }
        let parts = ["Before: ", "image/png", "After: ", "image/png"];
        assert_eq!(agent_parts(&thread), parts);

        // The whole message replaces all of its streamed parts, also those after a tool call.
        thread.apply_event(&AgentEvent::Notice("tool ran".into()));
        thread.apply_event(&agent_text("Done."));
        for event in [
            AgentEvent::AgentMessagePatch {
                message_id: "m".into(),
                content: FieldPatch::Set("Final".into()),
            },
            agent_text("!"),
        ] {
            thread.apply_event(&event);
        }
        assert_eq!(agent_parts(&thread), ["Final!"]);
        assert_eq!(thread.entries().len(), 2);
    }

    #[test]
    fn a_cursor_next_to_a_message_with_images_covers_all_its_parts() {
        for (position, left) in [
            (CursorPositionUi::Before, &["first"][..]),
            (
                CursorPositionUi::After,
                &["first", "Before", "image/png", "After", "image/png"],
            ),
        ] {
            let mut thread = AcpThread::new();
            thread.set_session_id(Some("s".into()));
            thread.apply_event(&AgentEvent::AgentMessageChunk {
                message_id: "m0".into(),
                text: "first".into(),
            });
            for event in [
                agent_text("Before"),
                agent_image(),
                agent_text("After"),
                agent_image(),
            ] {
                thread.apply_event(&event);
            }
            thread.apply_event(&AgentEvent::CursorUpdated {
                session_id: "s".into(),
                cursor: Some("c".into()),
                anchor: Some(CursorAnchorUi::AgentMessage {
                    message_id: "m".into(),
                    position,
                }),
                capabilities: FieldPatch::Unchanged,
            });
            thread.push_user_message("next", vec![]);
            thread.apply_event(&AgentEvent::SessionRewound {
                session_id: "s".into(),
                cursor_id: "c".into(),
            });
            assert_eq!(agent_parts(&thread), left);
            assert_eq!(thread.entries().len(), 1);
        }
    }

    #[test]
    fn reconciles_optimistic_user_message_with_live_echo() {
        let mut thread = AcpThread::new();
        thread.push_user_message("hello world", vec![]);

        assert_eq!(
            thread.apply_event(&AgentEvent::UserMessagePatch {
                message_id: "u1".into(),
                content: FieldPatch::Set("hello world".into()),
            }),
            ThreadChange::Updated(0)
        );
        assert_eq!(
            thread.apply_event(&AgentEvent::PromptAccepted {
                message_id: "u1".into(),
            }),
            ThreadChange::None
        );
        assert_eq!(thread.entries().len(), 1);
        let ThreadEntry::User(u) = &thread.entries()[0] else {
            panic!("expected user entry");
        };
        assert_eq!(u.message_id.as_deref(), Some("u1"));
        assert_eq!(u.content, "hello world");
    }

    #[test]
    fn handles_compaction_requires_action_and_url_elicitation_complete() {
        let mut thread = AcpThread::new();

        // RequiresAction state
        thread.apply_event(&AgentEvent::SessionState(SessionActivity::RequiresAction));
        assert!(thread.is_running());
        assert!(thread.requires_action());

        // URL elicitation requested then auto-completed by agent notification
        thread.apply_event(&AgentEvent::ElicitationRequested(PendingElicitation {
            request_id: 9,
            message: "Sign in".into(),
            mode: ElicitationModeUi::Url {
                url: "https://example.com/auth".into(),
                elicitation_id: "elicit-42".into(),
            },
        }));
        assert_eq!(thread.pending_elicitations().len(), 1);
        assert_eq!(
            thread.apply_event(&AgentEvent::ElicitationCompleted {
                elicitation_id: "elicit-42".into(),
            }),
            ThreadChange::StateOnly
        );
        assert!(thread.pending_elicitations().is_empty());

        // Compaction lifecycle: start -> summary chunks -> completed
        assert_eq!(
            thread.apply_event(&AgentEvent::CompactionUpdate {
                id: "cmp-1".into(),
                status: FieldPatch::Set("in_progress".into()),
                summary: FieldPatch::Unchanged,
                error: FieldPatch::Unchanged,
            }),
            ThreadChange::Appended(0..1)
        );
        assert_eq!(
            thread.apply_event(&AgentEvent::CompactionSummaryChunk {
                id: "cmp-1".into(),
                text: "Summarized 14 turns.".into(),
            }),
            ThreadChange::Updated(0)
        );
        assert_eq!(
            thread.apply_event(&AgentEvent::CompactionUpdate {
                id: "cmp-1".into(),
                status: FieldPatch::Set("completed".into()),
                summary: FieldPatch::Unchanged,
                error: FieldPatch::Unchanged,
            }),
            ThreadChange::Updated(0)
        );

        let ThreadEntry::Compaction(c) = &thread.entries()[0] else {
            panic!("expected compaction entry");
        };
        assert_eq!(c.status, "completed");
        assert_eq!(c.summary, "Summarized 14 turns.");
    }

    #[test]
    fn replays_resumed_session_history_and_tracks_usage_and_plans() {
        let mut thread = AcpThread::new();
        thread.push_user_message("old turn", vec![]);

        assert_eq!(
            thread.apply_event(&AgentEvent::SessionResuming {
                session_id: "s-hist".into(),
                title: Some("History Session".into()),
            }),
            ThreadChange::Reset
        );
        assert!(thread.is_replaying());
        assert_eq!(thread.title(), Some("History Session"));

        assert_eq!(
            thread.apply_event(&AgentEvent::UserMessagePatch {
                message_id: "u-1".into(),
                content: FieldPatch::Set("Past question".into()),
            }),
            ThreadChange::Appended(0..1)
        );
        assert_eq!(
            thread.apply_event(&AgentEvent::AgentMessagePatch {
                message_id: "a-1".into(),
                content: FieldPatch::Set("Past answer".into()),
            }),
            ThreadChange::Appended(1..2)
        );
        thread.apply_event(&AgentEvent::ReplayComplete);
        assert!(!thread.is_replaying());
        assert_eq!(thread.entries().len(), 2);

        thread.apply_event(&AgentEvent::UsageUpdated {
            used: FieldPatch::Set(12_000),
            size: FieldPatch::Set(200_000),
            cost: FieldPatch::Set(CostInfo {
                amount: 0.042,
                currency: "USD".into(),
            }),
            cumulative: FieldPatch::Unchanged,
        });
        assert_eq!(thread.usage().unwrap().percent(), Some(6));
        thread.apply_event(&AgentEvent::UsageUpdated {
            used: FieldPatch::Set(24_000),
            size: FieldPatch::Set(200_000),
            cost: FieldPatch::Unchanged,
            cumulative: FieldPatch::Unchanged,
        });
        assert!(thread.usage().unwrap().cost.is_some());

        thread.apply_event(&AgentEvent::PlanUpdated(PlanSnapshot {
            plan_id: "p1".into(),
            content: PlanContentUi::Items(vec![PlanItemUi {
                content: "Step 1".into(),
                priority: "high".into(),
                status: PlanItemStatus::InProgress,
            }]),
        }));
        assert_eq!(thread.plans().len(), 1);
        thread.apply_event(&AgentEvent::PlanRemoved {
            plan_id: "p1".into(),
        });
        assert!(thread.plans().is_empty());
    }

    #[test]
    fn a_tool_name_is_a_fallback_title_and_never_replaces_one() {
        fn update(id: &str, title: FieldPatch<String>, name: Option<&str>) -> AgentEvent {
            AgentEvent::ToolCallUpdate {
                id: id.into(),
                title,
                name: name.map(str::to_string),
                kind: FieldPatch::Unchanged,
                status: FieldPatch::Unchanged,
                blocks: FieldPatch::Unchanged,
                locations: FieldPatch::Unchanged,
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Unchanged,
            }
        }
        fn title(thread: &AcpThread, ix: usize) -> String {
            let ThreadEntry::ToolCall(tc) = &thread.entries()[ix] else {
                panic!("expected tool call entry");
            };
            tc.title.clone()
        }

        let mut thread = AcpThread::new();
        // A titled call keeps its title when a later update carries only the name.
        thread.apply_event(&update(
            "a",
            FieldPatch::Set("Read src/main.rs".into()),
            None,
        ));
        thread.apply_event(&update("a", FieldPatch::Unchanged, Some("Read")));
        assert_eq!(title(&thread, 0), "Read src/main.rs");
        // A call created with only a name shows the name, and a real title replaces it.
        thread.apply_event(&update("b", FieldPatch::Unchanged, Some("Bash")));
        assert_eq!(title(&thread, 1), "Bash");
        thread.apply_event(&update(
            "b",
            FieldPatch::Set("`ls -la`".into()),
            Some("Bash"),
        ));
        assert_eq!(title(&thread, 1), "`ls -la`");
        // A call that only had its id as title takes the name once it arrives.
        thread.apply_event(&update("c", FieldPatch::Unchanged, None));
        assert_eq!(title(&thread, 2), "c");
        thread.apply_event(&update("c", FieldPatch::Unchanged, Some("WebFetch")));
        assert_eq!(title(&thread, 2), "WebFetch");
    }

    #[test]
    fn tool_call_markdown_is_pointer_stable_until_content_changes() {
        fn update(raw_output: FieldPatch<String>, status: &str) -> AgentEvent {
            AgentEvent::ToolCallUpdate {
                id: "tc-1".into(),
                title: FieldPatch::Unchanged,
                name: None,
                kind: FieldPatch::Unchanged,
                status: FieldPatch::Set(status.into()),
                blocks: FieldPatch::Unchanged,
                locations: FieldPatch::Unchanged,
                raw_input: FieldPatch::Unchanged,
                raw_output,
                cancellable: FieldPatch::Unchanged,
            }
        }
        use std::sync::Arc;

        fn markdown(thread: &AcpThread) -> Arc<entries::ToolCallMarkdown> {
            let ThreadEntry::ToolCall(tc) = &thread.entries()[0] else {
                panic!("expected tool call entry");
            };
            tc.markdown()
        }

        let mut thread = AcpThread::new();
        thread.apply_event(&update(FieldPatch::Set("{\"a\":1}".into()), "in_progress"));
        thread.apply_event(&AgentEvent::ToolCallContentChunk {
            id: "tc-1".into(),
            block: ToolCallBlock::Text("line 1".into()),
        });
        let first = markdown(&thread);
        assert_eq!(first.raw_output.as_deref(), Some("```json\n{\"a\":1}\n```"));
        assert_eq!(first.blocks[0].as_deref(), Some("line 1"));
        assert!(
            Arc::ptr_eq(&first, &markdown(&thread)),
            "unchanged: same snapshot"
        );

        // A status-only update keeps the snapshot.
        thread.apply_event(&update(FieldPatch::Unchanged, "running"));
        assert!(Arc::ptr_eq(&first, &markdown(&thread)));

        // Streaming text and a new raw output rebuild it.
        thread.apply_event(&AgentEvent::ToolCallContentChunk {
            id: "tc-1".into(),
            block: ToolCallBlock::Text("line 2".into()),
        });
        let second = markdown(&thread);
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.blocks[0].as_deref(), Some("line 1\nline 2"));

        thread.apply_event(&update(FieldPatch::Set("{\"a\":2}".into()), "completed"));
        let third = markdown(&thread);
        assert_eq!(third.raw_output.as_deref(), Some("```json\n{\"a\":2}\n```"));
        assert!(Arc::ptr_eq(&third, &markdown(&thread)));
    }

    #[test]
    fn tool_call_upsert_and_streaming_content() {
        let mut thread = AcpThread::new();
        assert_eq!(
            thread.apply_event(&AgentEvent::ToolCallUpdate {
                id: "tc-1".into(),
                title: FieldPatch::Set("Read file".into()),
                name: None,
                kind: FieldPatch::Set("read".into()),
                status: FieldPatch::Set("in_progress".into()),
                blocks: FieldPatch::Unchanged,
                locations: FieldPatch::Set(vec![ToolCallLocationUi {
                    path: PathBuf::from("/workspace/foo.rs"),
                    line: Some(12),
                }]),
                raw_input: FieldPatch::Set("{\"path\":\"foo.rs\"}".into()),
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Set(true),
            }),
            ThreadChange::Appended(0..1)
        );
        assert_eq!(
            thread.apply_event(&AgentEvent::ToolCallContentChunk {
                id: "tc-1".into(),
                block: ToolCallBlock::Text("line 1".into()),
            }),
            ThreadChange::Updated(0)
        );
        assert_eq!(
            thread.apply_event(&AgentEvent::ToolCallContentChunk {
                id: "tc-1".into(),
                block: ToolCallBlock::Diff {
                    patch: Some("--- a/foo.rs\n+++ b/foo.rs\n@@ -1 +1 @@\n-old\n+new\n".into()),
                    changed_files: 1,
                },
            }),
            ThreadChange::Updated(0)
        );
        assert_eq!(
            thread.apply_event(&AgentEvent::ToolCallUpdate {
                id: "tc-1".into(),
                title: FieldPatch::Unchanged,
                name: None,
                kind: FieldPatch::Unchanged,
                status: FieldPatch::Set("completed".into()),
                blocks: FieldPatch::Unchanged,
                locations: FieldPatch::Unchanged,
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Set(false),
            }),
            ThreadChange::Updated(0)
        );

        let ThreadEntry::ToolCall(tc) = &thread.entries()[0] else {
            panic!("expected tool call entry");
        };
        assert_eq!(tc.title, "Read file");
        assert_eq!(tc.kind.as_deref(), Some("read"));
        assert_eq!(tc.status, "completed");
        assert!(!tc.cancellable);
        assert_eq!(tc.locations.len(), 1);
        assert_eq!(tc.locations[0].display_label(), "foo.rs:12");
        assert_eq!(tc.blocks.len(), 2);
        assert!(tc.combined_diff_patch().is_some());
    }

    #[test]
    fn session_reset_clears_entries_and_permissions() {
        let mut thread = AcpThread::new();
        thread.push_user_message("hi", vec![]);
        assert_eq!(
            thread.apply_event(&AgentEvent::SessionCreated {
                session_id: "s-2".into(),
                cwd: Some(PathBuf::from("/workspace/sub")),
                config_options: vec![],
                available_commands: vec![],
                delegation_id: None,
            }),
            ThreadChange::Reset
        );
        assert_eq!(thread.session_id(), Some("s-2"));
        assert_eq!(thread.cwd(), Some(std::path::Path::new("/workspace/sub")));
        assert!(thread.entries().is_empty());
        assert!(!thread.is_running());
    }

    #[test]
    fn tracks_and_clears_prompt_suggestions_and_replay_cursor() {
        let mut thread = AcpThread::new();
        thread.apply_event(&AgentEvent::SessionCreated {
            session_id: "s-1".into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: None,
        });

        // Suggestions update replaces suggestions.
        assert_eq!(
            thread.apply_event(&AgentEvent::PromptSuggestionsUpdated(vec![
                "Write unit tests".into(),
                "Refactor module".into(),
            ])),
            ThreadChange::StateOnly
        );
        assert_eq!(
            thread.prompt_suggestions(),
            &[
                PromptSuggestionUi::text("Write unit tests"),
                PromptSuggestionUi::text("Refactor module"),
            ]
        );

        // Starting a new turn via Running clears suggestions.
        assert_eq!(
            thread.apply_event(&AgentEvent::SessionState(SessionActivity::Running)),
            ThreadChange::StateOnly
        );
        assert!(thread.prompt_suggestions().is_empty());

        // Sending a user message also clears suggestions.
        thread.apply_event(&AgentEvent::PromptSuggestionsUpdated(vec![
            "Next step".into(),
        ]));
        assert_eq!(thread.prompt_suggestions().len(), 1);
        thread.push_user_message("Go ahead", vec![]);
        assert!(thread.prompt_suggestions().is_empty());

        // Cursor updates only apply to the active session.
        assert_eq!(
            thread.apply_event(&AgentEvent::CursorUpdated {
                session_id: "other-session".into(),
                cursor: Some("cur-other".into()),
                anchor: None,
                capabilities: FieldPatch::Unchanged,
            }),
            ThreadChange::None
        );
        assert_eq!(thread.replay_cursor(), None);

        assert_eq!(
            thread.apply_event(&AgentEvent::CursorUpdated {
                session_id: "s-1".into(),
                cursor: Some("cur-1".into()),
                anchor: None,
                capabilities: FieldPatch::Unchanged,
            }),
            ThreadChange::StateOnly
        );
        assert_eq!(thread.replay_cursor(), Some("cur-1"));

        // Resetting session clears prompt suggestions, cursors, and replay cursor.
        thread.apply_event(&AgentEvent::PromptSuggestionsUpdated(vec![
            "Follow up".into(),
        ]));
        thread.apply_event(&AgentEvent::SessionCreated {
            session_id: "s-2".into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: None,
        });
        assert!(thread.prompt_suggestions().is_empty());
        assert_eq!(thread.replay_cursor(), None);
        assert!(thread.cursors().is_empty());
    }

    #[test]
    fn tracks_cursor_anchors_capabilities_and_rewinds_transcript() {
        let mut thread = AcpThread::new();
        thread.apply_event(&AgentEvent::SessionCreated {
            session_id: "s-1".into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: None,
        });

        // Turn 1: user u1 + assistant (thought t1, text a1)
        thread.apply_event(&AgentEvent::UserMessageChunk {
            message_id: "u1".into(),
            text: "First question".into(),
        });
        thread.apply_event(&AgentEvent::AgentThoughtChunk {
            message_id: "t1".into(),
            text: "Thinking".into(),
        });
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "a1".into(),
            text: "First answer".into(),
        });
        // Turn 2: user u2 + assistant a2
        thread.apply_event(&AgentEvent::UserMessageChunk {
            message_id: "u2".into(),
            text: "Second question".into(),
        });
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "a2".into(),
            text: "Second answer".into(),
        });
        assert_eq!(thread.entries().len(), 4);

        // Announce anchored cursors with fork & rewind capabilities.
        thread.apply_event(&AgentEvent::CursorUpdated {
            session_id: "s-1".into(),
            cursor: Some("cur-after-a1".into()),
            anchor: Some(CursorAnchorUi::AgentMessage {
                message_id: "a1".into(),
                position: CursorPositionUi::After,
            }),
            capabilities: FieldPatch::Set(CursorCapabilitiesUi {
                can_fork: true,
                can_rewind: true,
            }),
        });
        thread.apply_event(&AgentEvent::CursorUpdated {
            session_id: "s-1".into(),
            cursor: Some("cur-before-u2".into()),
            anchor: Some(CursorAnchorUi::UserMessage {
                message_id: "u2".into(),
                position: CursorPositionUi::Before,
            }),
            capabilities: FieldPatch::Set(CursorCapabilitiesUi {
                can_fork: false,
                can_rewind: true,
            }),
        });
        thread.apply_event(&AgentEvent::CursorUpdated {
            session_id: "s-1".into(),
            cursor: Some("cur-after-a2".into()),
            anchor: Some(CursorAnchorUi::AgentMessage {
                message_id: "a2".into(),
                position: CursorPositionUi::After,
            }),
            capabilities: FieldPatch::Set(CursorCapabilitiesUi {
                can_fork: true,
                can_rewind: false,
            }),
        });
        // Omitted capabilities leaves existing capabilities unchanged; Clear wipes them.
        thread.apply_event(&AgentEvent::CursorUpdated {
            session_id: "s-1".into(),
            cursor: Some("cur-after-a1".into()),
            anchor: None,
            capabilities: FieldPatch::Unchanged,
        });
        assert_eq!(
            thread.entry_cursor_actions(1),
            EntryCursorActions {
                fork_cursor_id: Some("cur-after-a1".into()),
                fork_position: Some(CursorPositionUi::After),
                rewind_cursor_id: Some("cur-after-a1".into()),
                rewind_position: Some(CursorPositionUi::After),
            }
        );
        assert_eq!(
            thread.entry_cursor_actions(2),
            EntryCursorActions {
                fork_cursor_id: None,
                fork_position: None,
                rewind_cursor_id: Some("cur-before-u2".into()),
                rewind_position: Some(CursorPositionUi::Before),
            }
        );

        // Clearing capabilities hides actions for cur-after-a2.
        thread.apply_event(&AgentEvent::CursorUpdated {
            session_id: "s-1".into(),
            cursor: Some("cur-after-a2".into()),
            anchor: None,
            capabilities: FieldPatch::Clear,
        });
        assert!(thread.entry_cursor_actions(3).is_empty());

        // Rewind to `cur-before-u2` (Before u2) drops Turn 2, prunes invalidated cursors,
        // clears prompt suggestions, and keeps Turn 1 intact.
        thread.apply_event(&AgentEvent::PromptSuggestionsUpdated(vec!["Next".into()]));
        assert_eq!(
            thread.apply_event(&AgentEvent::SessionRewound {
                session_id: "s-1".into(),
                cursor_id: "cur-before-u2".into(),
            }),
            ThreadChange::Reset
        );
        assert_eq!(thread.entries().len(), 2);
        assert!(thread.prompt_suggestions().is_empty());
        assert_eq!(thread.replay_cursor(), Some("cur-before-u2"));
        assert_eq!(thread.cursors().len(), 1);
        assert_eq!(thread.cursors()[0].cursor_id, "cur-after-a1");

        // Rewind to mid-assistant chunk (Before a1 keeps thought t1 only).
        thread.apply_event(&AgentEvent::CursorUpdated {
            session_id: "s-1".into(),
            cursor: Some("cur-before-a1".into()),
            anchor: Some(CursorAnchorUi::AgentMessage {
                message_id: "a1".into(),
                position: CursorPositionUi::Before,
            }),
            capabilities: FieldPatch::Set(CursorCapabilitiesUi {
                can_fork: false,
                can_rewind: true,
            }),
        });
        assert_eq!(
            thread.apply_event(&AgentEvent::SessionRewound {
                session_id: "s-1".into(),
                cursor_id: "cur-before-a1".into(),
            }),
            ThreadChange::Reset
        );
        assert_eq!(thread.entries().len(), 2);
        match &thread.entries()[1] {
            ThreadEntry::Assistant(msg) => {
                assert_eq!(msg.chunks.len(), 1);
                assert!(msg.chunks[0].is_thought());
            }
            other => panic!("expected Assistant entry with thought only, got {other:?}"),
        }
    }

    #[test]
    fn tracks_and_clears_background_work_snapshots() {
        let mut thread = AcpThread::new();
        thread.apply_event(&AgentEvent::SessionCreated {
            session_id: "s-1".into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: None,
        });
        assert_eq!(thread.background_work_reported(), None);
        assert!(!thread.has_background_work());

        let snapshot = vec![
            BackgroundWorkUi::Terminal {
                terminal_id: "term-1".into(),
            },
            BackgroundWorkUi::ToolCall {
                tool_call_id: "tc-1".into(),
            },
            BackgroundWorkUi::Subagent {
                session_id: "sub-1".into(),
            },
            BackgroundWorkUi::Other {
                kind: "_custom_watcher".into(),
            },
        ];
        assert_eq!(
            thread.apply_event(&AgentEvent::BackgroundWorkUpdated(snapshot.clone())),
            ThreadChange::StateOnly
        );
        assert_eq!(thread.background_work_reported(), Some(snapshot.as_slice()));
        assert!(thread.has_background_work());

        // Empty list explicitly reports "nothing running", distinct from unreported `None`.
        assert_eq!(
            thread.apply_event(&AgentEvent::BackgroundWorkUpdated(vec![])),
            ThreadChange::StateOnly
        );
        assert_eq!(thread.background_work_reported(), Some(&[][..]));
        assert!(!thread.has_background_work());

        // Resetting session clears reported state back to `None`.
        thread.apply_event(&AgentEvent::SessionCreated {
            session_id: "s-2".into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: None,
        });
        assert_eq!(thread.background_work_reported(), None);
    }

    #[test]
    fn decodes_wav_pcm_and_ingests_agent_audio_chunks() {
        use base64::Engine as _;

        // Build a 0.5s 16 kHz mono PCM16 WAV (8000 samples).
        let samples: Vec<i16> = (0..8_000)
            .map(|i| if i % 2 == 0 { 16384 } else { -16384 })
            .collect();
        let wav = {
            let data_bytes = (samples.len() * 2) as u32;
            let riff_size = 36 + data_bytes;
            let mut buf = Vec::with_capacity(44 + data_bytes as usize);
            buf.extend_from_slice(b"RIFF");
            buf.extend_from_slice(&riff_size.to_le_bytes());
            buf.extend_from_slice(b"WAVEfmt ");
            buf.extend_from_slice(&16u32.to_le_bytes());
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&1u16.to_le_bytes());
            buf.extend_from_slice(&16_000u32.to_le_bytes());
            buf.extend_from_slice(&32_000u32.to_le_bytes());
            buf.extend_from_slice(&2u16.to_le_bytes());
            buf.extend_from_slice(&16u16.to_le_bytes());
            buf.extend_from_slice(b"data");
            buf.extend_from_slice(&data_bytes.to_le_bytes());
            for s in &samples {
                buf.extend_from_slice(&s.to_le_bytes());
            }
            buf
        };

        let info = parse_wav_info(&wav).expect("valid WAV header");
        assert_eq!(info.sample_rate, 16_000);
        assert_eq!(info.channels, 1);
        assert_eq!(info.bits_per_sample, 16);
        assert!((info.duration_secs - 0.5).abs() < 0.01);

        let decoded = decode_wav_pcm(&wav).expect("valid PCM WAV");
        assert_eq!(decoded.samples_f32.len(), 8_000);
        assert!((decoded.samples_f32[0] - 0.5).abs() < 0.01);
        assert!(parse_wav_info(b"not a wav file").is_none());

        let mut thread = AcpThread::new();
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "a1".into(),
            text: "Here is the audio:".into(),
        });
        let b64 = base64::engine::general_purpose::STANDARD.encode(&wav);
        assert_eq!(
            thread.apply_event(&AgentEvent::AgentAudioChunk {
                message_id: "a1".into(),
                mime_type: "audio/wav".into(),
                data_base64: b64,
            }),
            ThreadChange::Updated(0)
        );
        match &thread.entries()[0] {
            ThreadEntry::Assistant(msg) => {
                assert_eq!(msg.chunks.len(), 2);
                assert!(matches!(
                    &msg.chunks[1],
                    AssistantChunk::Audio { mime_type, decoded_bytes: Some(bytes), .. }
                        if mime_type == "audio/wav" && bytes.as_ref() == wav.as_slice()
                ));
            }
            other => panic!("expected Assistant entry, got {other:?}"),
        }

        let md = export_thread_markdown(&thread);
        assert!(md.contains("*[Inline audio: `audio/wav`]*"));
        let json = export_thread_json(&thread).expect("json export");
        assert!(json.contains("\"audio/wav\""));
    }

    #[test]
    fn rewind_keeps_row_projection_outline_and_activity_caches_consistent() {
        let mut thread = AcpThread::new();
        let mut rows_cache = RowProjectionCache::default();
        let mut outline_cache = crate::thread::outline::OutlineCache::default();

        thread.apply_event(&AgentEvent::SessionCreated {
            session_id: "s-rw".into(),
            cwd: None,
            config_options: vec![],
            available_commands: vec![],
            delegation_id: None,
        });
        thread.apply_event(&AgentEvent::UserMessageChunk {
            message_id: "u1".into(),
            text: "First turn".into(),
        });
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "a1".into(),
            text: "First reply".into(),
        });
        thread.apply_event(&AgentEvent::CursorUpdated {
            session_id: "s-rw".into(),
            cursor: Some("cur-1".into()),
            anchor: Some(CursorAnchorUi::AgentMessage {
                message_id: "a1".into(),
                position: CursorPositionUi::After,
            }),
            capabilities: FieldPatch::Set(CursorCapabilitiesUi {
                can_fork: true,
                can_rewind: true,
            }),
        });
        thread.apply_event(&AgentEvent::UserMessageChunk {
            message_id: "u2".into(),
            text: "Second turn".into(),
        });
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "a2".into(),
            text: "Second reply".into(),
        });

        rows_cache.update(&thread);
        let turns_before = outline_cache.update(&thread);
        let prefix_before = rows_cache.prefix_version();
        assert_eq!(rows_cache.rows().len(), 4);
        assert_eq!(turns_before.len(), 2);

        assert_eq!(
            thread.apply_event(&AgentEvent::SessionRewound {
                session_id: "s-rw".into(),
                cursor_id: "cur-1".into(),
            }),
            ThreadChange::Reset
        );
        rows_cache.update(&thread);
        let turns_after = outline_cache.update(&thread);
        let graph = crate::activity::ActivityGraph::from_thread(&thread);

        assert_eq!(rows_cache.rows().len(), 2);
        assert!(rows_cache.prefix_version() > prefix_before);
        assert_eq!(turns_after.len(), 1);
        assert_eq!(turns_after[0].entries, 0..2);
        assert_eq!(graph.nodes.len(), 2);
    }

    #[test]
    fn tracks_agent_owned_terminals_and_notifies_referencing_tool_calls() {
        let mut thread = AcpThread::new();
        thread.apply_event(&AgentEvent::ToolCallUpdate {
            id: "tc-term".into(),
            title: FieldPatch::Set("Run cargo test".into()),
            name: None,
            kind: FieldPatch::Set("execute".into()),
            status: FieldPatch::Set("running".into()),
            blocks: FieldPatch::Set(vec![ToolCallBlock::Terminal {
                terminal_id: "term-1".into(),
            }]),
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Set(false),
        });

        let change = thread.apply_event(&AgentEvent::TerminalUpdated {
            terminal_id: "term-1".into(),
            command: FieldPatch::Set("cargo test".into()),
            cwd: FieldPatch::Set(PathBuf::from("/workspace")),
            output: FieldPatch::Unchanged,
            exit_status: FieldPatch::Unchanged,
            size: FieldPatch::Set((100, 24)),
            cancellable: FieldPatch::Set(true),
        });
        assert_eq!(change, ThreadChange::Updated(0));

        let chunk_change = thread.apply_event(&AgentEvent::TerminalOutputChunk {
            terminal_id: "term-1".into(),
            bytes: b"\x1b[32mok\x1b[0m\n".to_vec(),
        });
        assert_eq!(chunk_change, ThreadChange::Updated(0));

        let term = thread.terminal("term-1").unwrap();
        assert_eq!(term.command.as_deref(), Some("cargo test"));
        assert!(term.is_running());
        assert!(term.cancellable);
        assert_eq!(term.buffer.plain_text(), "ok");

        // Exit status marks terminal finished
        thread.apply_event(&AgentEvent::TerminalUpdated {
            terminal_id: "term-1".into(),
            command: FieldPatch::Unchanged,
            cwd: FieldPatch::Unchanged,
            output: FieldPatch::Unchanged,
            exit_status: FieldPatch::Set(TerminalExitInfo {
                exit_code: Some(0),
                signal: None,
            }),
            size: FieldPatch::Unchanged,
            cancellable: FieldPatch::Set(false),
        });
        let term = thread.terminal("term-1").unwrap();
        assert!(!term.is_running());
        assert!(!term.cancellable);
        assert_eq!(term.exit_status.as_ref().unwrap().display_label(), "exit 0");
    }

    #[test]
    fn routes_nested_subagents_session_messages_and_breadcrumbs() {
        let mut thread = AcpThread::new();
        thread.apply_event(&AgentEvent::Connected {
            agent_name: "RootAgent".into(),
            agent_version: None,
            session_id: "s-root".into(),
            config_options: vec![],
            available_commands: vec![],
            auth_methods: vec![],
            capabilities: SessionCapabilitiesInfo::default(),
        });

        // Parent spawns a tool call referencing subagent `s-child`
        thread.apply_event(&AgentEvent::ToolCallUpdate {
            id: "tc-sub".into(),
            title: FieldPatch::Set("Delegate research".into()),
            name: None,
            kind: FieldPatch::Set("other".into()),
            status: FieldPatch::Set("running".into()),
            blocks: FieldPatch::Set(vec![ToolCallBlock::SubagentSession {
                session_id: "s-child".into(),
            }]),
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Set(false),
        });

        // SubagentUpdate triggers Updated(0) on parent tool call
        let change = thread.apply_event(&AgentEvent::SubagentUpdated {
            parent_session_id: "s-root".into(),
            session_id: "s-child".into(),
            title: FieldPatch::Set("Codebase Researcher".into()),
            description: FieldPatch::Set("Find auth token handlers".into()),
            state: FieldPatch::Set(SessionActivity::Running),
            cwd: FieldPatch::Set(PathBuf::from("/workspace")),
            cancellable: FieldPatch::Set(true),
        });
        assert_eq!(change, ThreadChange::Updated(0));

        // Child announces grandchild `s-grand` and streams a message + session_message
        thread.apply_event(&AgentEvent::SubagentEvent {
            session_id: "s-child".into(),
            event: Box::new(AgentEvent::SubagentUpdated {
                parent_session_id: "s-child".into(),
                session_id: "s-grand".into(),
                title: FieldPatch::Set("Leaf Worker".into()),
                description: FieldPatch::Unchanged,
                state: FieldPatch::Set(SessionActivity::Running),
                cwd: FieldPatch::Unchanged,
                cancellable: FieldPatch::Set(false),
            }),
        });

        // When viewing `s-child`, child events return Appended/Updated while root events return StateOnly
        let child_change = thread.apply_event_for_view(
            &AgentEvent::SubagentEvent {
                session_id: "s-child".into(),
                event: Box::new(AgentEvent::SessionMessagePatch {
                    message_id: "sm-1".into(),
                    sender_session_id: FieldPatch::Set("s-root".into()),
                    recipient_session_id: FieldPatch::Set("s-child".into()),
                    content: FieldPatch::Set("Please audit auth.".into()),
                }),
            },
            Some("s-child"),
        );
        assert_eq!(child_change, ThreadChange::Appended(0..1));

        let child_chunk_change = thread.apply_event_for_view(
            &AgentEvent::SubagentEvent {
                session_id: "s-child".into(),
                event: Box::new(AgentEvent::SessionMessageChunk {
                    message_id: "sm-1".into(),
                    text: " Focus on OAuth.".into(),
                }),
            },
            Some("s-child"),
        );
        assert_eq!(child_chunk_change, ThreadChange::Updated(0));

        let bg_root_change = thread.apply_event_for_view(
            &AgentEvent::Notice("Root background notice".into()),
            Some("s-child"),
        );
        assert_eq!(bg_root_change, ThreadChange::StateOnly);
        assert_eq!(thread.entries().len(), 2);

        // Verify grandchild lookup, breadcrumbs, parent resolution, and SessionMessage content
        let child = thread.find_thread("s-child").unwrap();
        assert_eq!(child.title(), Some("Codebase Researcher"));
        assert!(child.can_cancel());
        assert!(child.is_running());
        match &child.entries()[0] {
            ThreadEntry::SessionMessage(sm) => {
                assert_eq!(sm.sender_session_id.as_deref(), Some("s-root"));
                assert_eq!(sm.recipient_session_id.as_deref(), Some("s-child"));
                assert_eq!(sm.content, "Please audit auth. Focus on OAuth.");
            }
            other => panic!("expected SessionMessage, got {other:?}"),
        }

        let grand = thread.find_thread("s-grand").unwrap();
        assert_eq!(grand.title(), Some("Leaf Worker"));
        assert_eq!(thread.find_parent_subagent_id("s-child"), None);
        assert_eq!(
            thread.find_parent_subagent_id("s-grand").as_deref(),
            Some("s-child")
        );

        let crumbs = thread.breadcrumb_path("s-grand").unwrap();
        assert_eq!(
            crumbs,
            vec![
                ("s-root".to_string(), "Main session".to_string()),
                ("s-child".to_string(), "Codebase Researcher".to_string()),
                ("s-grand".to_string(), "Leaf Worker".to_string()),
            ]
        );
    }

    #[test]
    fn reparents_out_of_order_grandchild_subagent_without_duplicates_or_data_loss() {
        let mut thread = AcpThread::new();
        thread.set_session_id(Some("s-root".into()));

        // Announce child `s-child` first
        thread.apply_event(&AgentEvent::SubagentUpdated {
            parent_session_id: "s-root".into(),
            session_id: "s-child".into(),
            title: FieldPatch::Set("Parent Subagent".into()),
            description: FieldPatch::Unchanged,
            state: FieldPatch::Set(SessionActivity::Running),
            cwd: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });

        // Out-of-order: grandchild `s-grand` emits a message BEFORE `s-child` announces it.
        thread.apply_event(&AgentEvent::SubagentEvent {
            session_id: "s-grand".into(),
            event: Box::new(AgentEvent::AgentMessageChunk {
                message_id: "gm-1".into(),
                text: "Early grandchild output".into(),
            }),
        });
        assert!(thread.subagents().contains_key("s-grand"));

        // Now `s-child` announces `s-grand` as its child -> must reparent, not duplicate!
        thread.apply_event(&AgentEvent::SubagentEvent {
            session_id: "s-child".into(),
            event: Box::new(AgentEvent::SubagentUpdated {
                parent_session_id: "s-child".into(),
                session_id: "s-grand".into(),
                title: FieldPatch::Set("Grandchild".into()),
                description: FieldPatch::Unchanged,
                state: FieldPatch::Set(SessionActivity::Running),
                cwd: FieldPatch::Unchanged,
                cancellable: FieldPatch::Unchanged,
            }),
        });

        assert!(
            !thread.subagents().contains_key("s-grand"),
            "orphan direct child must be removed from root"
        );
        assert_eq!(thread.subagent_order(), &["s-child".to_string()]);
        assert_eq!(
            thread.find_parent_subagent_id("s-grand").as_deref(),
            Some("s-child")
        );
        let grand = thread.find_thread("s-grand").expect("grandchild exists");
        assert_eq!(grand.title(), Some("Grandchild"));
        assert_eq!(grand.entries().len(), 1);
        match &grand.entries()[0] {
            ThreadEntry::Assistant(msg) => {
                assert_eq!(msg.chunks[0].content(), "Early grandchild output");
            }
            other => panic!("expected preserved assistant entry, got {other:?}"),
        }
    }

    #[test]
    fn cached_text_preserves_arc_pointer_across_reads_and_invalidates_on_mutation() {
        let mut text = CachedText::new("hello");
        let a = text.as_arc_str();
        let b = text.as_arc_str();
        assert_eq!(
            a.as_ptr(),
            b.as_ptr(),
            "unchanged reads must reuse Arc<str>"
        );

        text.push_str(" world");
        let c = text.as_arc_str();
        assert_eq!(&*c, "hello world");
        assert_ne!(a.as_ptr(), c.as_ptr());

        let d = text.as_arc_str();
        assert_eq!(c.as_ptr(), d.as_ptr());
    }

    #[test]
    fn token_usage_adds_up_per_turn_and_session_and_the_agents_total_wins() {
        let mut thread = AcpThread::new();
        let call = |total, input, output, thought| TokenUsageBreakdown {
            total_tokens: total,
            input_tokens: input,
            output_tokens: output,
            thought_tokens: thought,
            cached_read_tokens: None,
            cached_write_tokens: None,
        };
        let first = call(1_300, Some(1_000), Some(300), Some(200));
        let second = call(2_500, Some(2_000), Some(500), None);
        let running = AgentEvent::SessionState(SessionActivity::Running);
        let idle = AgentEvent::SessionState(SessionActivity::Idle {
            stop_reason: Some("EndTurn".into()),
        });

        // Of the past.
        thread.apply_event(&AgentEvent::SessionResuming {
            session_id: "s-1".into(),
            title: None,
        });
        thread.apply_event(&AgentEvent::TokenUsage(first.clone()));
        assert!(!thread.has_any_usage());
        thread.apply_event(&AgentEvent::ReplayComplete);

        // Two model calls in one turn, with a question to the user in between.
        thread.apply_event(&running);
        thread.apply_event(&AgentEvent::TokenUsage(first.clone()));
        thread.apply_event(&AgentEvent::SessionState(SessionActivity::RequiresAction));
        thread.apply_event(&running);
        thread.apply_event(&AgentEvent::TokenUsage(second.clone()));
        thread.apply_event(&idle);
        let turn = call(3_800, Some(3_000), Some(800), Some(200));
        assert_eq!(thread.turns_with_usage(), 1);
        assert_eq!(thread.last_turn_tokens(), Some(&turn));
        assert_eq!(thread.session_tokens(), Some(&turn));

        // The next turn starts at zero, the session goes on. Only the total is known. Sending a
        // prompt already makes the thread running.
        thread.push_user_message("next", vec![]);
        thread.apply_event(&running);
        assert_eq!(thread.last_turn_tokens(), Some(&turn));
        let bare = call(100, None, None, None);
        thread.apply_event(&AgentEvent::TokenUsage(bare.clone()));
        thread.apply_event(&idle);
        assert_eq!(thread.turns_with_usage(), 2);
        assert_eq!(thread.last_turn_tokens(), Some(&bare));
        // Input and output of one call only would look like those of the session.
        let session = call(3_900, None, None, Some(200));
        assert_eq!(thread.session_tokens(), Some(&session));

        // The agent's total has the subagents too. It replaces the sum, also when it goes down.
        let total = |cumulative| AgentEvent::UsageUpdated {
            used: FieldPatch::Unchanged,
            size: FieldPatch::Unchanged,
            cost: FieldPatch::Unchanged,
            cumulative,
        };
        for tokens in [9_000, 50] {
            thread.apply_event(&total(FieldPatch::Set(call(tokens, None, None, None))));
            assert_eq!(thread.session_tokens().unwrap().total_tokens, tokens);
        }
        thread.apply_event(&total(FieldPatch::Unchanged));
        assert_eq!(thread.session_tokens().unwrap().total_tokens, 50);
        thread.apply_event(&total(FieldPatch::Clear));
        assert_eq!(thread.session_tokens().unwrap().total_tokens, 3_900);
        assert_eq!(thread.usage(), None);

        // UsageInfo threshold & formatting helpers
        thread.apply_event(&AgentEvent::UsageUpdated {
            used: FieldPatch::Set(156_000),
            size: FieldPatch::Set(200_000),
            cost: FieldPatch::Set(CostInfo {
                amount: 0.42,
                currency: "USD".into(),
            }),
            cumulative: FieldPatch::Unchanged,
        });
        let usage = thread.usage().unwrap();
        assert_eq!(usage.percent(), Some(78));
        assert_eq!(usage.remaining(), Some(44_000));
        assert!(usage.is_near_limit());
        assert!(!usage.is_critical());
        assert_eq!(
            crate::services::agent::format_exact_tokens(156_000),
            "156,000"
        );
    }

    #[test]
    fn a_failed_side_request_does_not_end_the_turn() {
        let mut thread = AcpThread::new();
        thread.set_session_id(Some("s1".into()));
        thread.push_user_message("long task", vec![]);
        thread.apply_event(&AgentEvent::SessionState(SessionActivity::Running));

        thread.apply_event(&AgentEvent::Error("Failed to update session option".into()));
        assert!(thread.is_running());
        assert!(matches!(
            thread.entries().last(),
            Some(ThreadEntry::Error(_))
        ));

        thread.apply_event(&AgentEvent::PromptRejected {
            error: "Prompt rejected".into(),
            idempotency_key: "k".into(),
            fallback_content: "long task".into(),
            raw_blocks: vec![],
        });
        assert!(!thread.is_running());
    }

    #[test]
    fn a_prompt_rejected_during_a_turn_does_not_end_it() {
        let rejected = || AgentEvent::PromptRejected {
            error: "Prompt rejected: busy".into(),
            idempotency_key: "k".into(),
            fallback_content: "and this".into(),
            raw_blocks: vec![],
        };
        let running = || AgentEvent::SessionState(SessionActivity::Running);
        let idle = || AgentEvent::SessionState(SessionActivity::Idle { stop_reason: None });
        let mut thread = AcpThread::new();
        thread.set_session_id(Some("s1".into()));
        thread.push_user_message("long task", vec![]);
        thread.apply_event(&AgentEvent::PromptAccepted {
            message_id: "m-1".into(),
        });
        thread.apply_event(&running());
        thread.push_user_message("and this", vec![]);
        thread.apply_event(&rejected());
        assert!(thread.is_running());
        thread.apply_event(&idle());
        assert!(!thread.is_running());

        // The first prompt of the next turn.
        thread.push_user_message("next", vec![]);
        thread.apply_event(&rejected());
        assert!(!thread.is_running());

        // A turn the agent has begun on its own.
        thread.apply_event(&running());
        thread.push_user_message("hello", vec![]);
        thread.apply_event(&rejected());
        assert!(thread.is_running());
    }
}
