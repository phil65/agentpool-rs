//! A look at the current or last prompt in a session the server still has open.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

use agentpool_core::services::agent::{
    BackgroundWorkUi, PlanContentUi, PlanItemStatus, TokenUsageBreakdown, ToolCallBlock,
};
use agentpool_core::thread::{
    AcpThread, AssistantChunk, ThreadEntry, ToolCallEntry, ToolState, outline::tool_files,
};
use anyhow::{Result, anyhow, bail};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::agent::describe_call;

pub const NAME: &str = "session_activity";
const CALLS: usize = 50;
const PAGE: usize = 32_000;
const MARKS: usize = 32;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Read {
    /// Session ID from `running_prompts` or `ask_agent`.
    pub session: String,
    /// Agent ID or name. Needed only if several agents have that session ID.
    pub agent: Option<String>,
    /// A mark from this session. Show only changes since then, including updates to earlier calls.
    since: Option<u64>,
    /// Instead of the overview, give the input and output of this tool call ID.
    call: Option<String>,
    /// With `call`, pass back next_offset for the next part of a large call.
    offset: Option<usize>,
}

impl Read {
    pub fn missing(&self) -> anyhow::Error {
        let query = json!({"id": self.session});
        anyhow!(
            "This server has no open thread for `{}`. Try `past_sessions` with {query}.",
            self.session
        )
    }
}

pub fn tool() -> Tool {
    Tool::new(
        NAME,
        "See what an agent is doing or how its last prompt ended. Shows the question it waits for, \
         plan, answer so far (last 1500 characters), last 50 calls with inputs and errors, running \
         terminals, file changes and tokens as reported. Use `call` for outputs. For large calls \
         join the JSON parts in offset order. Poll with `since` and the last mark. The last 32 \
         distinct marks are kept. Available until the session closes or this server drops the agent. \
         By default it ends idle agents after 10 minutes if they can reopen their sessions. \
         Reading doesn't keep them alive. For older sessions use `past_sessions`.",
        schema_for_type::<Read>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true))
}

/// A prompt can span several user messages (steering) and even turns (a schema reminder).
#[derive(Default)]
pub struct Progress {
    start: Option<usize>,
    tokens: Option<TokenUsageBreakdown>,
    marks: VecDeque<(u64, Snapshot)>,
}

/// Keep no tool inputs or outputs here. Entry revisions catch changes in place, while plan,
/// permissions and usage can all change without touching an entry.
#[derive(PartialEq)]
struct Snapshot {
    start: usize,
    revision: u64,
    fields: BTreeMap<String, u64>,
    answer_bytes: usize,
    answer_tail: String,
}

impl Progress {
    pub fn begin(&mut self, start: usize) {
        self.start = Some(start);
        self.tokens = None;
    }

    pub fn add(&mut self, usage: &TokenUsageBreakdown) {
        if let Some(sum) = &mut self.tokens {
            let missing_cache =
                sum.cached_read_tokens.is_none() || usage.cached_read_tokens.is_none();
            sum.accumulate(usage);
            // A partial cache count would overstate the new input.
            if missing_cache {
                sum.cached_read_tokens = None;
            }
        } else {
            self.tokens = Some(usage.clone());
        }
    }

    pub fn read(
        &mut self,
        read: &Read,
        thread: &AcpThread,
        running: bool,
        question: Option<String>,
    ) -> Result<String> {
        if read.call.is_some() && read.since.is_some() {
            bail!("Use `since` for the overview or `call` for one tool call.");
        }
        if read.offset.is_some() && read.call.is_none() {
            bail!("`offset` needs a `call`.");
        }
        let entries = thread.entries();
        let start = self
            .start
            .filter(|&start| start <= entries.len())
            .unwrap_or_else(|| {
                entries
                    .iter()
                    .rposition(|e| matches!(e, ThreadEntry::User(_)))
                    .unwrap_or(0)
            });
        let entries = &entries[start..];
        let before = match read.since {
            Some(mark) => {
                let Some((_, snapshot)) = self.marks.iter().find(|(id, _)| *id == mark) else {
                    bail!(
                        "Unknown or expired mark for this session. Leave out `since` to get a new one."
                    );
                };
                (snapshot.start == start).then_some(snapshot)
            }
            None => None,
        };
        let mut out = overview(thread, entries, running, question, self.tokens.as_ref());
        let since = before.map_or(0, |s| s.revision);
        let snapshot = Snapshot::capture(start, thread, &mut out, before);
        let mark = self.remember(snapshot);
        if let Some(id) = &read.call {
            return detail(thread, id, read.offset.unwrap_or(0), mark);
        }
        out.insert("mark".into(), json!(mark));
        with_calls(out, thread, start, since)
    }

    fn remember(&mut self, snapshot: Snapshot) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if let Some((mark, last)) = self.marks.back()
            && *last == snapshot
        {
            return *mark;
        }
        let mark = NEXT.fetch_add(1, Ordering::Relaxed);
        if self.marks.len() == MARKS {
            self.marks.pop_front();
        }
        self.marks.push_back((mark, snapshot));
        mark
    }
}

fn overview(
    thread: &AcpThread,
    entries: &[ThreadEntry],
    running: bool,
    question: Option<String>,
    tokens: Option<&TokenUsageBreakdown>,
) -> Map<String, Value> {
    let mut fields = Map::new();
    let state = if question.is_some() || thread.requires_action() {
        "waiting"
    } else if running || thread.is_running() {
        "running"
    } else {
        "ended"
    };
    fields.insert("state".into(), json!(state));
    if let Some(question) = question {
        fields.insert("question".into(), json!(question));
    }
    if !thread.plans().is_empty() {
        fields.insert("plans".into(), plans(thread));
    }
    if let Some(tokens) = tokens {
        fields.insert("usage".into(), usage(tokens));
    }
    let terminals = terminals(thread, entries);
    if !terminals.is_empty() {
        fields.insert("terminals".into(), Value::Array(terminals));
    }
    fields
}

impl Snapshot {
    /// Record the full view and leave just the changes in the response.
    fn capture(
        start: usize,
        thread: &AcpThread,
        out: &mut Map<String, Value>,
        before: Option<&Self>,
    ) -> Self {
        let (answer_bytes, answer_tail) = answer(&thread.entries()[start..]);
        // Do not keep another copy of a long plan or question with every mark.
        let fields: BTreeMap<_, _> = out
            .iter()
            .map(|(key, value)| {
                let mut hash = DefaultHasher::new();
                value.hash(&mut hash);
                (key.clone(), hash.finish())
            })
            .collect();
        let mut text = answer_tail.as_str();
        if let Some(old) = before {
            out.retain(|key, _| old.fields.get(key) != fields.get(key));
            for key in old.fields.keys().filter(|key| !fields.contains_key(*key)) {
                out.insert(key.clone(), Value::Null);
            }
            // Send only appended text. A replacement gets a fresh tail.
            if let Some(added) = answer_bytes.checked_sub(old.answer_bytes)
                && let Some(split) = text.len().checked_sub(added)
                && let Some(prefix) = text.get(..split)
                && old.answer_tail.ends_with(prefix)
            {
                text = &text[split..];
            }
        }
        if !text.is_empty() {
            out.insert("answer".into(), json!(text));
        }
        Self {
            start,
            revision: thread.entries_revision(),
            fields,
            answer_bytes,
            answer_tail,
        }
    }
}

fn with_calls(
    mut out: Map<String, Value>,
    thread: &AcpThread,
    start: usize,
    since: u64,
) -> Result<String> {
    let mut calls = Vec::new();
    let mut files = BTreeSet::new();
    if thread.entries_revision() != since {
        for (ix, entry) in thread.entries().iter().enumerate().skip(start) {
            let ThreadEntry::ToolCall(call) = entry else {
                continue;
            };
            if thread.entry_revision(ix) <= since {
                continue;
            }
            calls.push(call);
            if ToolState::of(call) == ToolState::Completed {
                let (changed, deleted) = tool_files(thread, call);
                files.extend(changed);
                files.extend(deleted);
            }
        }
    }
    if !files.is_empty() {
        out.insert("files_changed".into(), json!(files));
    }
    let skipped = calls.len().saturating_sub(CALLS);
    if skipped > 0 {
        out.insert("earlier_calls_omitted".into(), json!(skipped));
    }
    let mut result = serde_json::to_string(&out)?;
    if !calls.is_empty() {
        // Keep each call on its own line, including inputs with newlines.
        result.pop();
        result.push_str(",\"calls\":[\n");
        let lines = calls[skipped..]
            .iter()
            .map(|call| summary(thread, call).to_string());
        result.push_str(&lines.collect::<Vec<_>>().join(",\n"));
        result.push_str("\n]}");
    }
    Ok(result)
}

fn plans(thread: &AcpThread) -> Value {
    thread
        .plans()
        .iter()
        .map(|plan| match &plan.content {
            PlanContentUi::Markdown { content, .. } => json!({"id":plan.plan_id, "text":content}),
            PlanContentUi::Items(items) => {
                let items = items.iter().map(|item| {
                    let status = match &item.status {
                        PlanItemStatus::Pending => "pending",
                        PlanItemStatus::InProgress => "in_progress",
                        PlanItemStatus::Completed => "completed",
                        PlanItemStatus::Cancelled => "cancelled",
                        PlanItemStatus::Other(status) => status,
                    };
                    json!({"status":status,"text":item.content})
                });
                json!({"id":plan.plan_id,"items":items.collect::<Vec<_>>()})
            }
        })
        .collect()
}

fn usage(tokens: &TokenUsageBreakdown) -> Value {
    let mut usage = json!({"total":tokens.total_tokens});
    if let Some(input) = tokens.input_tokens {
        if let Some(read) = tokens.cached_read_tokens {
            usage["new_input"] = json!(input.saturating_sub(read));
        } else {
            usage["input"] = json!(input);
        }
    }
    if let Some(output) = tokens.output_tokens {
        usage["output"] = json!(output);
    }
    if let Some(read) = tokens.cached_read_tokens {
        usage["cache_read"] = json!(read);
    }
    usage
}

fn terminals(thread: &AcpThread, entries: &[ThreadEntry]) -> Vec<Value> {
    let mut ids = BTreeSet::new();
    for work in thread.background_work() {
        if let BackgroundWorkUi::Terminal { terminal_id } = work {
            ids.insert(terminal_id);
        }
    }
    for entry in entries {
        if let ThreadEntry::ToolCall(call) = entry
            && call.is_running()
        {
            for block in &call.blocks {
                if let ToolCallBlock::Terminal { terminal_id } = block {
                    ids.insert(terminal_id);
                }
            }
        }
    }
    ids.into_iter()
        .filter_map(|id| {
            let terminal = thread.terminal(id);
            if terminal.is_some_and(|t| t.exit_status.is_some()) {
                return None;
            }
            let mut item = json!({"id":id});
            if let Some(command) = terminal.and_then(|t| t.command.as_deref()) {
                item["command"] = json!(short(command, 200));
            }
            Some(item)
        })
        .collect()
}

/// Only walk the last 1500 characters. Earlier chunks contribute just their byte lengths.
fn answer(entries: &[ThreadEntry]) -> (usize, String) {
    let mut bytes = 0;
    let mut tail = Vec::new();
    for entry in entries.iter().rev() {
        if let ThreadEntry::Assistant(message) = entry {
            for chunk in message.chunks.iter().rev() {
                let AssistantChunk::Text { content, .. } = chunk else {
                    continue;
                };
                let text: &str = content;
                bytes += text.len();
                tail.extend(text.chars().rev().take(1500 - tail.len()));
            }
        }
    }
    (bytes, tail.into_iter().rev().collect())
}

fn short(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}… ({} bytes)", &text[..end], text.len()),
        None => text.to_owned(),
    }
}

fn summary(thread: &AcpThread, call: &ToolCallEntry) -> Value {
    let mut item = json!({"call":call.id, "title":call.title, "status":call.status});
    if let Some(raw) = &call.raw_input {
        // The thread stores pretty JSON. Avoid parsing and re-encoding a whole file for a preview.
        item["input"] = if raw.len() > 4096 {
            json!(short(raw, 200))
        } else {
            let input = serde_json::from_str(raw).unwrap_or_else(|_| json!(raw));
            let compact = input.to_string();
            if compact.chars().nth(200).is_some() {
                json!(short(&compact, 200))
            } else {
                input
            }
        };
    }
    if ToolState::of(call) == ToolState::Failed {
        let mut detail = describe_call(thread, call);
        let mut errors = Vec::new();
        for field in ["text", "output"] {
            if let Some(value) = detail.remove(field) {
                let text = match value {
                    Value::String(text) => text,
                    value => value.to_string(),
                };
                if !errors.contains(&text) {
                    errors.push(text);
                }
            }
        }
        if !errors.is_empty() {
            item["error"] = json!(short(&errors.join("\n"), 8000));
        }
    }
    item
}

fn detail(thread: &AcpThread, id: &str, offset: usize, mark: u64) -> Result<String> {
    let call = thread.tool_call(id).ok_or_else(|| {
        anyhow!("No call `{id}` in this session. Use a call ID from `session_activity`.")
    })?;
    let mut data = describe_call(thread, call);
    // A value split across pages would no longer match on either page.
    data.values_mut().for_each(crate::mask::value);
    let json = serde_json::to_string(&data)?;
    if offset == 0 && json.len() <= PAGE {
        data.insert("mark".into(), json!(mark));
        return Ok(serde_json::to_string(&data)?);
    }
    if offset >= json.len() || !json.is_char_boundary(offset) {
        bail!("Invalid byte offset. Use the previous `next_offset` for this call.");
    }
    let end = json.floor_char_boundary((offset + PAGE).min(json.len()));
    let mut page = json!({"mark":mark,"offset":offset,"part":&json[offset..end]});
    if end < json.len() {
        page["next_offset"] = json!(end);
    }
    Ok(page.to_string())
}
