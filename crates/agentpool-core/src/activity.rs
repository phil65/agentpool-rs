//! Headless git-graph activity timeline model projected from an [`AcpThread`].
//!
//! Flattens a root session and all nested child/descendant subagent branches into an
//! ordered sequence of lane-assigned [`ActivityNode`]s with explicit fork/merge curves
//! and per-row pass-through rails — completely independent of any UI framework so it can
//! be rendered in Rune, GPUI, TUI, or exported cleanly.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};

use crate::{
    services::agent::ToolCallBlock,
    thread::{AcpThread, AssistantChunk, ThreadEntry},
};

const ROOT_BRANCH_ID: &str = "__root__";

/// Classification of one row in the agent activity timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityNodeKind {
    UserPrompt,
    Thought,
    AssistantReply,
    ToolCall,
    SubagentFork,
    SubagentJoin,
    SessionMessage,
    Compaction,
    Error,
}

/// Visual status of an activity node or branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityStatus {
    Running,
    RequiresAction,
    Completed,
    Failed,
    Cancelled,
    Info,
}

/// Summary metadata for one branch (root session or subagent) shown in the legend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityBranchSummary {
    /// `None` for the root session, `Some(session_id)` for a subagent branch.
    pub session_id: Option<String>,
    pub title: String,
    pub color_ix: usize,
    pub status: ActivityStatus,
    pub step_count: usize,
}

/// One visual row in the flattened branching timeline graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityNode {
    /// Stable node identifier for UI keys & selection.
    pub id: String,
    /// `None` for root session, `Some(subagent_session_id)` for a subagent branch.
    pub session_id: Option<String>,
    /// Index of this node's originating entry in its owning thread (if applicable).
    pub entry_ix: Option<usize>,
    /// Assigned horizontal lane (`0` = root agent, `1..N` = subagent branches).
    pub lane: usize,
    /// Deterministic branch color index (`0` = root, `1..` = subagents).
    pub color_ix: usize,
    pub kind: ActivityNodeKind,
    pub status: ActivityStatus,
    pub title: String,
    pub detail: Option<String>,
    /// Optional elapsed wall-clock duration in milliseconds (for completed tool calls).
    pub duration_ms: Option<u64>,
    /// Number of changed files when this node carries a diff block.
    pub diff_files: Option<usize>,
    pub timestamp: DateTime<Utc>,
    /// Vertical rails `(lane, color_ix)` passing through the top half (`y: 0..mid`) of this row.
    pub rails_before: Vec<(usize, usize)>,
    /// Vertical rails `(lane, color_ix)` passing through the bottom half (`y: mid..h`) of this row.
    pub rails_after: Vec<(usize, usize)>,
    /// Smooth Bézier curve forking from `self.lane` (at `mid`) out to `(child_lane, child_color)` (at `h`).
    pub fork_to: Option<(usize, usize)>,
    /// Smooth Bézier curve merging from `(child_lane, child_color)` (at `0`) into `self.lane` (at `mid`).
    pub merge_from: Option<(usize, usize)>,
}

/// Complete projected timeline graph for one root [`AcpThread`] and all its subagents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityGraph {
    pub nodes: Vec<ActivityNode>,
    pub branches: Vec<ActivityBranchSummary>,
    /// Peak number of concurrent horizontal lanes (at least `1` when non-empty).
    pub max_lanes: usize,
}

/// One horizontal execution bar in a [`TurnWaterfall`] (Gantt-style view of a single turn).
#[derive(Debug, Clone, PartialEq)]
pub struct WaterfallSpan {
    pub id: String,
    pub label: String,
    pub detail: Option<String>,
    pub lane: usize,
    pub color_ix: usize,
    pub kind: ActivityNodeKind,
    pub status: ActivityStatus,
    /// Normalized start offset in `0.0..=1.0` along the run's compressed active timeline.
    pub start_frac: f32,
    /// Normalized width in `0.0..=1.0` along the run's compressed active timeline.
    pub width_frac: f32,
    pub duration_ms: Option<u64>,
    pub entry_ix: Option<usize>,
    pub session_id: Option<String>,
}

/// Compressed active-time waterfall/Gantt projection for one run/turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnWaterfall {
    pub spans: Vec<WaterfallSpan>,
    pub total_duration_ms: u64,
    pub lane_count: usize,
}

impl TurnWaterfall {
    /// Projects a turn's [`ActivityGraph`] into normalized horizontal Gantt spans with idle gaps
    /// compressed and parallel subagent branches aligned on their own lanes.
    pub fn from_graph(graph: &ActivityGraph) -> Self {
        let nodes: Vec<&ActivityNode> = graph
            .nodes
            .iter()
            .filter(|n| {
                !matches!(
                    n.kind,
                    ActivityNodeKind::UserPrompt | ActivityNodeKind::SubagentJoin
                )
            })
            .collect();
        if nodes.is_empty() {
            return Self::default();
        }

        const MAX_GAP_MS: u64 = 4_000;
        const DEFAULT_STEP_MS: u64 = 450;

        let base_ts = nodes[0].timestamp.timestamp_millis();
        let raw_span_ms: i64 = nodes
            .last()
            .map(|n| n.timestamp.timestamp_millis().saturating_sub(base_ts))
            .unwrap_or(0);
        let has_real_timestamps = raw_span_ms > 200;

        let mut raw_intervals: Vec<(u64, u64)> = Vec::with_capacity(nodes.len());
        let mut cursor_ms: u64 = 0;
        let mut prev_ts_ms: i64 = base_ts;

        for node in &nodes {
            let dur = node
                .duration_ms
                .filter(|&d| d > 0)
                .unwrap_or(DEFAULT_STEP_MS);
            let start = if has_real_timestamps {
                let ts = node.timestamp.timestamp_millis();
                let delta = ts.saturating_sub(prev_ts_ms).max(0) as u64;
                prev_ts_ms = ts.max(prev_ts_ms);
                cursor_ms = cursor_ms.saturating_add(delta.min(MAX_GAP_MS));
                cursor_ms
            } else {
                let s = cursor_ms;
                if node.lane == 0 {
                    cursor_ms = cursor_ms.saturating_add(dur);
                } else {
                    cursor_ms = cursor_ms.saturating_add((dur / 2).max(150));
                }
                s
            };
            raw_intervals.push((start, start.saturating_add(dur)));
        }

        let total_ms = raw_intervals
            .iter()
            .map(|&(_, end)| end)
            .max()
            .unwrap_or(1)
            .max(1);
        let denom = total_ms as f32;

        let spans = nodes
            .into_iter()
            .zip(raw_intervals)
            .map(|(node, (start, end))| {
                let start_frac = (start as f32 / denom).clamp(0.0, 0.96);
                let raw_w = ((end.saturating_sub(start)) as f32 / denom).max(0.03);
                let width_frac = raw_w.min(1.0 - start_frac).max(0.02);
                WaterfallSpan {
                    id: node.id.clone(),
                    label: node.title.clone(),
                    detail: node.detail.clone(),
                    lane: node.lane,
                    color_ix: node.color_ix,
                    kind: node.kind,
                    status: node.status,
                    start_frac,
                    width_frac,
                    duration_ms: node.duration_ms,
                    entry_ix: node.entry_ix,
                    session_id: node.session_id.clone(),
                }
            })
            .collect();

        Self {
            spans,
            total_duration_ms: total_ms,
            lane_count: graph.max_lanes.max(1),
        }
    }
}

/// Format a millisecond duration compactly (`120ms`, `1.4s`, `2m 15s`).
pub fn format_duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        let secs = (ms as f64) / 1_000.0;
        if secs < 10.0 {
            format!("{secs:.1}s")
        } else {
            format!("{secs:.0}s")
        }
    } else {
        let total_secs = ms / 1_000;
        let mins = total_secs / 60;
        let rem = total_secs % 60;
        format!("{mins}m {rem:02}s")
    }
}

struct RawEvent {
    id: String,
    branch_id: String,
    session_id: Option<String>,
    entry_ix: Option<usize>,
    kind: ActivityNodeKind,
    status: ActivityStatus,
    title: String,
    detail: Option<String>,
    duration_ms: Option<u64>,
    diff_files: Option<usize>,
    timestamp: DateTime<Utc>,
    /// Causal sort key `(effective_ts_ms, seq)` keeping child events strictly after their fork
    /// and joins strictly after the child's final event even when timestamps match.
    sort_ts_ms: i64,
    seq: usize,
    fork_child_id: Option<String>,
    join_child_id: Option<String>,
}

impl ActivityGraph {
    /// Project a live [`AcpThread`] (including nested subagent branches) into a flattened,
    /// lane-assigned git-graph timeline.
    pub fn from_thread(root: &AcpThread) -> Self {
        Self::from_thread_internal(root, None)
    }

    /// Project a single turn's entry slice (`entry_range`) of `root` (including any subagents
    /// spawned inside that turn) into a scoped git-graph timeline.
    pub fn from_thread_range(root: &AcpThread, entry_range: std::ops::Range<usize>) -> Self {
        Self::from_thread_internal(root, Some(entry_range))
    }

    fn from_thread_internal(root: &AcpThread, entry_range: Option<std::ops::Range<usize>>) -> Self {
        let mut raw_events: Vec<RawEvent> = Vec::new();
        let mut seq_counter = 0usize;
        let mut color_map: HashMap<String, usize> = HashMap::new();
        color_map.insert(ROOT_BRANCH_ID.to_string(), 0);
        let mut next_color = 1usize;
        let mut branches: Vec<ActivityBranchSummary> = Vec::new();
        let mut emitted_children: HashSet<String> = HashSet::new();

        let root_status = thread_activity_status(root);
        let root_title = root
            .title()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("Main agent")
            .to_string();

        collect_thread_events(
            root,
            ROOT_BRANCH_ID,
            None,
            None,
            entry_range,
            &mut raw_events,
            &mut seq_counter,
            &mut color_map,
            &mut next_color,
            &mut branches,
            &mut emitted_children,
        );

        let root_steps = raw_events
            .iter()
            .filter(|e| e.branch_id == ROOT_BRANCH_ID)
            .count();
        branches.insert(
            0,
            ActivityBranchSummary {
                session_id: None,
                title: root_title,
                color_ix: 0,
                status: root_status,
                step_count: root_steps,
            },
        );

        if raw_events.is_empty() {
            return Self {
                nodes: Vec::new(),
                branches,
                max_lanes: 0,
            };
        }

        // Sort chronologically while preserving causal ordering (fork -> child steps -> join).
        raw_events.sort_by_key(|e| (e.sort_ts_ms, e.seq));

        // Track which branches are still active (running or awaiting action) after the final event.
        let active_branch_ids: HashSet<String> = branches
            .iter()
            .filter(|b| {
                matches!(
                    b.status,
                    ActivityStatus::Running | ActivityStatus::RequiresAction
                )
            })
            .map(|b| {
                b.session_id
                    .clone()
                    .unwrap_or_else(|| ROOT_BRANCH_ID.to_string())
            })
            .collect();

        // Assign horizontal lanes dynamically and compute exact pass-through rails per row.
        let mut live_lanes: Vec<Option<String>> = vec![Some(ROOT_BRANCH_ID.to_string())];
        let mut branch_to_lane: HashMap<String, usize> = HashMap::new();
        branch_to_lane.insert(ROOT_BRANCH_ID.to_string(), 0);

        let mut nodes: Vec<ActivityNode> = Vec::with_capacity(raw_events.len());
        let mut max_lanes = 1usize;
        let total = raw_events.len();

        for (row_ix, ev) in raw_events.into_iter().enumerate() {
            let lane = match branch_to_lane.get(&ev.branch_id).copied() {
                Some(l) => l,
                None => {
                    let allocated = allocate_lane(&mut live_lanes, &ev.branch_id);
                    branch_to_lane.insert(ev.branch_id.clone(), allocated);
                    allocated
                }
            };
            let color_ix = *color_map.get(&ev.branch_id).unwrap_or(&0);

            // Snapshot rails entering the top half of this row (exclude the merging child rail,
            // which enters via its smooth Bézier merge curve instead of a straight vertical line).
            let merge_from = ev.join_child_id.as_ref().and_then(|cid| {
                let child_lane = branch_to_lane.get(cid).copied()?;
                let child_color = *color_map.get(cid).unwrap_or(&1);
                Some((child_lane, child_color))
            });

            let rails_before = if row_ix == 0 {
                Vec::new()
            } else {
                collect_rails(&live_lanes, &color_map, merge_from.map(|(l, _)| l))
            };

            // Release merged child lane.
            if let Some((child_lane, _)) = merge_from
                && child_lane > 0
                && let Some(slot) = live_lanes.get_mut(child_lane)
            {
                *slot = None;
            }

            // Allocate forked child lane.
            let fork_to = ev.fork_child_id.as_ref().map(|cid| {
                let child_lane = match branch_to_lane.get(cid).copied() {
                    Some(existing) => {
                        if let Some(slot) = live_lanes.get_mut(existing) {
                            *slot = Some(cid.clone());
                        }
                        existing
                    }
                    None => {
                        let allocated = allocate_lane(&mut live_lanes, cid);
                        branch_to_lane.insert(cid.clone(), allocated);
                        allocated
                    }
                };
                let child_color = *color_map.get(cid).unwrap_or(&1);
                (child_lane, child_color)
            });

            max_lanes = max_lanes.max(live_lanes.len());

            // Snapshot rails exiting the bottom half of this row (exclude the newly forked child
            // lane, which exits via its smooth Bézier fork curve and starts straight on the next row).
            let rails_after = if row_ix + 1 == total {
                live_lanes
                    .iter()
                    .enumerate()
                    .filter_map(|(l, slot)| {
                        let bid = slot.as_ref()?;
                        if fork_to.is_some_and(|(fl, _)| fl == l) {
                            return None;
                        }
                        active_branch_ids
                            .contains(bid)
                            .then(|| (l, *color_map.get(bid).unwrap_or(&0)))
                    })
                    .collect()
            } else {
                collect_rails(&live_lanes, &color_map, fork_to.map(|(l, _)| l))
            };

            nodes.push(ActivityNode {
                id: ev.id,
                session_id: ev.session_id,
                entry_ix: ev.entry_ix,
                lane,
                color_ix,
                kind: ev.kind,
                status: ev.status,
                title: ev.title,
                detail: ev.detail,
                duration_ms: ev.duration_ms,
                diff_files: ev.diff_files,
                timestamp: ev.timestamp,
                rails_before,
                rails_after,
                fork_to,
                merge_from,
            });
        }

        Self {
            nodes,
            branches,
            max_lanes,
        }
    }
}

fn allocate_lane(live_lanes: &mut Vec<Option<String>>, branch_id: &str) -> usize {
    for (ix, slot) in live_lanes.iter_mut().enumerate().skip(1) {
        if slot.is_none() {
            *slot = Some(branch_id.to_string());
            return ix;
        }
    }
    let ix = live_lanes.len();
    live_lanes.push(Some(branch_id.to_string()));
    ix
}

fn collect_rails(
    live_lanes: &[Option<String>],
    color_map: &HashMap<String, usize>,
    skip_lane: Option<usize>,
) -> Vec<(usize, usize)> {
    live_lanes
        .iter()
        .enumerate()
        .filter_map(|(l, slot)| {
            if skip_lane == Some(l) {
                return None;
            }
            let bid = slot.as_ref()?;
            Some((l, *color_map.get(bid).unwrap_or(&0)))
        })
        .collect()
}

fn thread_activity_status(thread: &AcpThread) -> ActivityStatus {
    if thread.requires_action() {
        ActivityStatus::RequiresAction
    } else if thread.is_running() {
        ActivityStatus::Running
    } else {
        ActivityStatus::Completed
    }
}

fn tool_status_to_activity(status: &str) -> ActivityStatus {
    match status {
        "completed" => ActivityStatus::Completed,
        "failed" | "error" => ActivityStatus::Failed,
        "cancelled" => ActivityStatus::Cancelled,
        "pending" | "in_progress" | "running" => ActivityStatus::Running,
        _ => ActivityStatus::Info,
    }
}

fn truncate_one_line(raw: &str, max_chars: usize) -> String {
    let first_line = raw
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut out: String = first_line.chars().take(max_chars).collect();
    if first_line.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn collect_thread_events(
    thread: &AcpThread,
    branch_id: &str,
    session_id: Option<String>,
    min_sort_ts_ms: Option<i64>,
    entry_range: Option<std::ops::Range<usize>>,
    out: &mut Vec<RawEvent>,
    seq_counter: &mut usize,
    color_map: &mut HashMap<String, usize>,
    next_color: &mut usize,
    branches: &mut Vec<ActivityBranchSummary>,
    emitted_children: &mut HashSet<String>,
) -> i64 {
    let mut last_ts_ms = min_sort_ts_ms.unwrap_or(0);

    let next_ts = |ts: DateTime<Utc>, floor: i64| -> i64 {
        let raw = ts.timestamp_millis();
        raw.max(floor)
    };

    for (ix, entry) in thread.entries().iter().enumerate() {
        if let Some(range) = &entry_range
            && !range.contains(&ix)
        {
            continue;
        }
        match entry {
            ThreadEntry::User(user) => {
                let ts_ms = next_ts(user.timestamp, last_ts_ms);
                last_ts_ms = ts_ms;
                let preview = truncate_one_line(&user.content.as_arc_str(), 56);
                let title = if preview.is_empty() {
                    "User prompt".to_string()
                } else {
                    preview
                };
                let detail = (!user.attachments.is_empty())
                    .then(|| format!("{} file(s)", user.attachments.len()));
                let seq = *seq_counter;
                *seq_counter += 1;
                out.push(RawEvent {
                    id: format!("{branch_id}:user:{ix}"),
                    branch_id: branch_id.to_string(),
                    session_id: session_id.clone(),
                    entry_ix: Some(ix),
                    kind: ActivityNodeKind::UserPrompt,
                    status: ActivityStatus::Info,
                    title,
                    detail,
                    duration_ms: None,
                    diff_files: None,
                    timestamp: user.timestamp,
                    sort_ts_ms: ts_ms,
                    seq,
                    fork_child_id: None,
                    join_child_id: None,
                });
            }
            ThreadEntry::Assistant(msg) => {
                let ts_ms = next_ts(msg.timestamp, last_ts_ms);
                last_ts_ms = ts_ms;
                let is_last = ix + 1 == thread.entries().len();
                let mut thought_chars = 0usize;
                let mut text_preview = String::new();
                for chunk in &msg.chunks {
                    match chunk {
                        AssistantChunk::Thought { content, .. } => {
                            thought_chars += content.as_arc_str().trim().len();
                        }
                        AssistantChunk::Text { content, .. } => {
                            if text_preview.is_empty() {
                                text_preview = truncate_one_line(&content.as_arc_str(), 56);
                            }
                        }
                        AssistantChunk::Image { .. } | AssistantChunk::Audio { .. } => {}
                    }
                }
                if thought_chars > 0 {
                    let seq = *seq_counter;
                    *seq_counter += 1;
                    out.push(RawEvent {
                        id: format!("{branch_id}:thought:{ix}"),
                        branch_id: branch_id.to_string(),
                        session_id: session_id.clone(),
                        entry_ix: Some(ix),
                        kind: ActivityNodeKind::Thought,
                        status: if is_last && thread.is_running() && text_preview.is_empty() {
                            ActivityStatus::Running
                        } else {
                            ActivityStatus::Completed
                        },
                        title: "Reasoning".to_string(),
                        detail: Some(format!("{thought_chars} chars")),
                        duration_ms: None,
                        diff_files: None,
                        timestamp: msg.timestamp,
                        sort_ts_ms: ts_ms,
                        seq,
                        fork_child_id: None,
                        join_child_id: None,
                    });
                }
                if !text_preview.is_empty() {
                    let seq = *seq_counter;
                    *seq_counter += 1;
                    out.push(RawEvent {
                        id: format!("{branch_id}:reply:{ix}"),
                        branch_id: branch_id.to_string(),
                        session_id: session_id.clone(),
                        entry_ix: Some(ix),
                        kind: ActivityNodeKind::AssistantReply,
                        status: if is_last && thread.is_running() {
                            ActivityStatus::Running
                        } else {
                            ActivityStatus::Completed
                        },
                        title: text_preview,
                        detail: None,
                        duration_ms: None,
                        diff_files: None,
                        timestamp: msg.timestamp,
                        sort_ts_ms: ts_ms,
                        seq,
                        fork_child_id: None,
                        join_child_id: None,
                    });
                }
            }
            ThreadEntry::ToolCall(tc) => {
                let ts_ms = next_ts(tc.timestamp, last_ts_ms);
                last_ts_ms = ts_ms;

                let subagent_id = tc.blocks.iter().find_map(|b| match b {
                    ToolCallBlock::SubagentSession { session_id } => Some(session_id.clone()),
                    _ => None,
                });
                let diff_files = tc.blocks.iter().fold(0usize, |acc, b| match b {
                    ToolCallBlock::Diff { changed_files, .. } => acc + *changed_files,
                    _ => acc,
                });
                let duration_ms = tc.completed_at.map(|done| {
                    done.signed_duration_since(tc.timestamp)
                        .num_milliseconds()
                        .max(0) as u64
                });

                if let Some(child_sid) = subagent_id
                    && let Some(child_thread) = thread.find_thread(&child_sid)
                    && emitted_children.insert(child_sid.clone())
                {
                    let child_color = *color_map.entry(child_sid.clone()).or_insert_with(|| {
                        let c = *next_color;
                        *next_color += 1;
                        c
                    });
                    let child_title = child_thread
                        .title()
                        .filter(|t| !t.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| tc.title.clone());
                    let seq = *seq_counter;
                    *seq_counter += 1;
                    out.push(RawEvent {
                        id: format!("{branch_id}:fork:{child_sid}"),
                        branch_id: branch_id.to_string(),
                        session_id: Some(child_sid.clone()),
                        entry_ix: Some(ix),
                        kind: ActivityNodeKind::SubagentFork,
                        status: thread_activity_status(child_thread),
                        title: format!("Spawn {child_title}"),
                        detail: child_thread.description().map(|d| truncate_one_line(d, 44)),
                        duration_ms,
                        diff_files: None,
                        timestamp: tc.timestamp,
                        sort_ts_ms: ts_ms,
                        seq,
                        fork_child_id: Some(child_sid.clone()),
                        join_child_id: None,
                    });

                    let before_len = out.len();
                    let child_end_ms = collect_thread_events(
                        child_thread,
                        &child_sid,
                        Some(child_sid.clone()),
                        Some(ts_ms),
                        None,
                        out,
                        seq_counter,
                        color_map,
                        next_color,
                        branches,
                        emitted_children,
                    );
                    let child_steps = out.len().saturating_sub(before_len);
                    let child_status = thread_activity_status(child_thread);
                    branches.push(ActivityBranchSummary {
                        session_id: Some(child_sid.clone()),
                        title: child_title.clone(),
                        color_ix: child_color,
                        status: child_status,
                        step_count: child_steps,
                    });

                    // Emit a merge node back into the parent lane once the child is no longer active.
                    if matches!(child_status, ActivityStatus::Completed) {
                        let join_ts_ms = child_end_ms.max(ts_ms);
                        let join_seq = *seq_counter;
                        *seq_counter += 1;
                        out.push(RawEvent {
                            id: format!("{branch_id}:join:{child_sid}"),
                            branch_id: branch_id.to_string(),
                            session_id: Some(child_sid.clone()),
                            entry_ix: Some(ix),
                            kind: ActivityNodeKind::SubagentJoin,
                            status: tool_status_to_activity(&tc.status),
                            title: format!("Merged {child_title}"),
                            detail: Some(format!("{child_steps} step(s)")),
                            duration_ms,
                            diff_files: None,
                            timestamp: tc.completed_at.unwrap_or(tc.timestamp),
                            sort_ts_ms: join_ts_ms,
                            seq: join_seq,
                            fork_child_id: None,
                            join_child_id: Some(child_sid),
                        });
                    }
                    continue;
                }

                let detail = tc
                    .locations
                    .first()
                    .map(|loc| {
                        loc.path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| loc.path.display().to_string())
                    })
                    .or_else(|| tc.kind.clone());
                let seq = *seq_counter;
                *seq_counter += 1;
                out.push(RawEvent {
                    id: format!("{branch_id}:tc:{}", tc.id),
                    branch_id: branch_id.to_string(),
                    session_id: session_id.clone(),
                    entry_ix: Some(ix),
                    kind: ActivityNodeKind::ToolCall,
                    status: tool_status_to_activity(&tc.status),
                    title: tc.title.clone(),
                    detail,
                    duration_ms,
                    diff_files: (diff_files > 0).then_some(diff_files),
                    timestamp: tc.timestamp,
                    sort_ts_ms: ts_ms,
                    seq,
                    fork_child_id: None,
                    join_child_id: None,
                });
            }
            ThreadEntry::SessionMessage(sm) => {
                let ts_ms = next_ts(sm.timestamp, last_ts_ms);
                last_ts_ms = ts_ms;
                let seq = *seq_counter;
                *seq_counter += 1;
                out.push(RawEvent {
                    id: format!("{branch_id}:smsg:{ix}"),
                    branch_id: branch_id.to_string(),
                    session_id: session_id.clone(),
                    entry_ix: Some(ix),
                    kind: ActivityNodeKind::SessionMessage,
                    status: ActivityStatus::Info,
                    title: format!(
                        "Message from {}",
                        sm.sender_session_id.as_deref().unwrap_or("subagent")
                    ),
                    detail: Some(truncate_one_line(&sm.content.as_arc_str(), 44)),
                    duration_ms: None,
                    diff_files: None,
                    timestamp: sm.timestamp,
                    sort_ts_ms: ts_ms,
                    seq,
                    fork_child_id: None,
                    join_child_id: None,
                });
            }
            ThreadEntry::Compaction(comp) => {
                let ts_ms = next_ts(comp.timestamp, last_ts_ms);
                last_ts_ms = ts_ms;
                let seq = *seq_counter;
                *seq_counter += 1;
                out.push(RawEvent {
                    id: format!("{branch_id}:comp:{}", comp.id),
                    branch_id: branch_id.to_string(),
                    session_id: session_id.clone(),
                    entry_ix: Some(ix),
                    kind: ActivityNodeKind::Compaction,
                    status: tool_status_to_activity(&comp.status),
                    title: "Context compacted".to_string(),
                    detail: None,
                    duration_ms: None,
                    diff_files: None,
                    timestamp: comp.timestamp,
                    sort_ts_ms: ts_ms,
                    seq,
                    fork_child_id: None,
                    join_child_id: None,
                });
            }
            ThreadEntry::Error(err) => {
                let ts_ms = next_ts(err.timestamp, last_ts_ms);
                last_ts_ms = ts_ms;
                let seq = *seq_counter;
                *seq_counter += 1;
                out.push(RawEvent {
                    id: format!("{branch_id}:err:{ix}"),
                    branch_id: branch_id.to_string(),
                    session_id: session_id.clone(),
                    entry_ix: Some(ix),
                    kind: ActivityNodeKind::Error,
                    status: ActivityStatus::Failed,
                    title: truncate_one_line(&err.content.as_arc_str(), 56),
                    detail: None,
                    duration_ms: None,
                    diff_files: None,
                    timestamp: err.timestamp,
                    sort_ts_ms: ts_ms,
                    seq,
                    fork_child_id: None,
                    join_child_id: None,
                });
            }
            ThreadEntry::Notice(_) => {}
        }
    }

    // Also include any direct child subagents announced via `SubagentUpdate` that were not
    // referenced by an explicit `ToolCallBlock::SubagentSession` (full-thread view only).
    if entry_range.is_some() {
        return last_ts_ms;
    }
    for (child_sid, child_thread) in thread.subagents() {
        if !emitted_children.insert(child_sid.clone()) {
            continue;
        }
        let child_color = *color_map.entry(child_sid.clone()).or_insert_with(|| {
            let c = *next_color;
            *next_color += 1;
            c
        });
        let child_title = child_thread
            .title()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(child_sid.as_str())
            .to_string();
        let now = Utc::now();
        let fork_ts_ms = next_ts(now, last_ts_ms);
        last_ts_ms = fork_ts_ms;
        let seq = *seq_counter;
        *seq_counter += 1;
        out.push(RawEvent {
            id: format!("{branch_id}:fork:{child_sid}"),
            branch_id: branch_id.to_string(),
            session_id: Some(child_sid.clone()),
            entry_ix: None,
            kind: ActivityNodeKind::SubagentFork,
            status: thread_activity_status(child_thread),
            title: format!("Spawn {child_title}"),
            detail: child_thread.description().map(|d| truncate_one_line(d, 44)),
            duration_ms: None,
            diff_files: None,
            timestamp: now,
            sort_ts_ms: fork_ts_ms,
            seq,
            fork_child_id: Some(child_sid.clone()),
            join_child_id: None,
        });

        let before_len = out.len();
        let child_end_ms = collect_thread_events(
            child_thread,
            child_sid,
            Some(child_sid.clone()),
            Some(fork_ts_ms),
            None,
            out,
            seq_counter,
            color_map,
            next_color,
            branches,
            emitted_children,
        );
        let child_steps = out.len().saturating_sub(before_len);
        let child_status = thread_activity_status(child_thread);
        branches.push(ActivityBranchSummary {
            session_id: Some(child_sid.clone()),
            title: child_title.clone(),
            color_ix: child_color,
            status: child_status,
            step_count: child_steps,
        });

        if matches!(child_status, ActivityStatus::Completed) {
            let join_seq = *seq_counter;
            *seq_counter += 1;
            out.push(RawEvent {
                id: format!("{branch_id}:join:{child_sid}"),
                branch_id: branch_id.to_string(),
                session_id: Some(child_sid.clone()),
                entry_ix: None,
                kind: ActivityNodeKind::SubagentJoin,
                status: ActivityStatus::Completed,
                title: format!("Merged {child_title}"),
                detail: Some(format!("{child_steps} step(s)")),
                duration_ms: None,
                diff_files: None,
                timestamp: now,
                sort_ts_ms: child_end_ms.max(fork_ts_ms),
                seq: join_seq,
                fork_child_id: None,
                join_child_id: Some(child_sid.clone()),
            });
        }
    }

    last_ts_ms
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent::{AgentEvent, FieldPatch, SessionActivity};

    #[test]
    fn projects_branching_subagents_with_lanes_forks_and_merges() {
        let mut root = AcpThread::new();
        root.set_session_id(Some("root".into()));
        root.push_user_message("Refactor core crate", vec![]);

        // Register a completed subagent branch and a still-running subagent branch
        root.apply_event(&AgentEvent::SubagentUpdated {
            parent_session_id: "root".into(),
            session_id: "sub-audit".into(),
            title: FieldPatch::Set("Audit widgets".into()),
            description: FieldPatch::Set("Inspect rune-kit".into()),
            state: FieldPatch::Set(SessionActivity::Idle { stop_reason: None }),
            cwd: FieldPatch::Unchanged,
            cancellable: FieldPatch::Set(false),
        });
        root.apply_event(&AgentEvent::ToolCallUpdate {
            id: "tc-sub-1".into(),
            title: FieldPatch::Set("Audit widgets".into()),
            name: None,
            kind: FieldPatch::Set("subagent".into()),
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Set(vec![ToolCallBlock::SubagentSession {
                session_id: "sub-audit".into(),
            }]),
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });
        root.apply_event(&AgentEvent::SubagentEvent {
            session_id: "sub-audit".into(),
            event: Box::new(AgentEvent::ToolCallUpdate {
                id: "tc-read".into(),
                title: FieldPatch::Set("Read lib.rs".into()),
                name: None,
                kind: FieldPatch::Set("read".into()),
                status: FieldPatch::Set("completed".into()),
                blocks: FieldPatch::Unchanged,
                locations: FieldPatch::Unchanged,
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Unchanged,
            }),
        });

        // Second subagent still running
        root.apply_event(&AgentEvent::SubagentUpdated {
            parent_session_id: "root".into(),
            session_id: "sub-bench".into(),
            title: FieldPatch::Set("Run benchmarks".into()),
            description: FieldPatch::Unchanged,
            state: FieldPatch::Set(SessionActivity::Running),
            cwd: FieldPatch::Unchanged,
            cancellable: FieldPatch::Set(true),
        });
        root.apply_event(&AgentEvent::SubagentEvent {
            session_id: "sub-bench".into(),
            event: Box::new(AgentEvent::ToolCallUpdate {
                id: "tc-bench".into(),
                title: FieldPatch::Set("cargo bench".into()),
                name: None,
                kind: FieldPatch::Set("execute".into()),
                status: FieldPatch::Set("running".into()),
                blocks: FieldPatch::Unchanged,
                locations: FieldPatch::Unchanged,
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Unchanged,
            }),
        });

        let graph = ActivityGraph::from_thread(&root);
        assert!(graph.max_lanes >= 2);
        assert_eq!(graph.branches.len(), 3); // root + 2 subagents

        let fork_audit = graph
            .nodes
            .iter()
            .find(|n| {
                n.kind == ActivityNodeKind::SubagentFork
                    && n.session_id.as_deref() == Some("sub-audit")
            })
            .expect("should emit fork for sub-audit");
        assert_eq!(fork_audit.lane, 0);
        assert!(fork_audit.fork_to.is_some());

        let join_audit = graph
            .nodes
            .iter()
            .find(|n| {
                n.kind == ActivityNodeKind::SubagentJoin
                    && n.session_id.as_deref() == Some("sub-audit")
            })
            .expect("completed subagent should emit merge back to parent");
        assert_eq!(join_audit.lane, 0);
        assert!(join_audit.merge_from.is_some());

        // Still-running subagent has a fork, no join yet, and its lane stays open on the final row
        assert!(
            graph
                .nodes
                .iter()
                .all(|n| !(n.kind == ActivityNodeKind::SubagentJoin
                    && n.session_id.as_deref() == Some("sub-bench")))
        );
        let last = graph.nodes.last().expect("non-empty graph");
        assert!(
            !last.rails_after.is_empty(),
            "running branch rail should remain open at bottom of timeline"
        );
    }

    #[test]
    fn formats_durations_compactly() {
        assert_eq!(format_duration(42), "42ms");
        assert_eq!(format_duration(1_450), "1.4s");
        assert_eq!(format_duration(12_300), "12s");
        assert_eq!(format_duration(135_000), "2m 15s");
    }

    #[test]
    fn scoped_turn_graph_and_waterfall_cover_only_selected_range() {
        let mut root = AcpThread::new();
        root.apply_event(&AgentEvent::UserMessagePatch {
            message_id: "u1".into(),
            content: FieldPatch::Set("First turn".into()),
        });
        root.apply_event(&AgentEvent::ToolCallUpdate {
            id: "tc1".into(),
            title: FieldPatch::Set("Read Cargo.toml".into()),
            name: None,
            kind: FieldPatch::Set("read".into()),
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Unchanged,
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });
        root.apply_event(&AgentEvent::AgentMessagePatch {
            message_id: "a1".into(),
            content: FieldPatch::Set("Done turn 1".into()),
        });
        root.apply_event(&AgentEvent::UserMessagePatch {
            message_id: "u2".into(),
            content: FieldPatch::Set("Second turn".into()),
        });
        root.apply_event(&AgentEvent::ToolCallUpdate {
            id: "tc2".into(),
            title: FieldPatch::Set("Run cargo test".into()),
            name: None,
            kind: FieldPatch::Set("execute".into()),
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Unchanged,
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });

        let turn2_graph = ActivityGraph::from_thread_range(&root, 3..5);
        assert!(
            turn2_graph
                .nodes
                .iter()
                .all(|n| n.title != "Read Cargo.toml")
        );
        assert!(
            turn2_graph
                .nodes
                .iter()
                .any(|n| n.title == "Run cargo test")
        );

        let wf = TurnWaterfall::from_graph(&turn2_graph);
        assert_eq!(wf.spans.len(), 1);
        assert_eq!(wf.spans[0].label, "Run cargo test");
        assert!(wf.spans[0].start_frac >= 0.0 && wf.spans[0].width_frac > 0.0);
    }
}
