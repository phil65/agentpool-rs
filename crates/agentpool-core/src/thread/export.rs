//! GPUI-free Markdown and JSON transcript exporters for [`AcpThread`].

use std::fmt::Write as _;

use serde::Serialize;

use crate::services::agent::{PlanContentUi, PlanItemStatus, ToolCallBlock};
use crate::thread::{AcpThread, AssistantChunk, ThreadEntry};

/// Output format for exporting a conversation transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Markdown,
    Json,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Json => "json",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Markdown => "Markdown",
            Self::Json => "JSON",
        }
    }
}

/// Build a filesystem-safe suggested filename for exporting `thread`.
pub fn suggested_export_filename(thread: &AcpThread, format: ExportFormat) -> String {
    let raw = thread
        .title()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| thread.session_id().map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("transcript");

    let mut slug = String::with_capacity(raw.len().min(64));
    let mut prev_dash = false;
    for ch in raw.chars() {
        if slug.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let stem = if slug.is_empty() { "transcript" } else { slug };
    format!("{stem}.{}", format.extension())
}

/// Export `thread` (including any nested subagent threads) as readable Markdown.
pub fn export_thread_markdown(thread: &AcpThread) -> String {
    let mut out = String::new();
    write_thread_markdown(&mut out, thread, 1);
    out
}

/// Export `thread` (including any nested subagent threads) as pretty-printed JSON.
pub fn export_thread_json(thread: &AcpThread) -> anyhow::Result<String> {
    let snapshot = ExportedThread::from_thread(thread);
    Ok(serde_json::to_string_pretty(&snapshot)?)
}

fn write_thread_markdown(out: &mut String, thread: &AcpThread, heading_level: usize) {
    let h_root = heading(heading_level);
    let h_entry = heading(heading_level + 1);
    let h_detail = heading(heading_level + 2);

    let title = thread
        .title()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(if heading_level == 1 {
            "Conversation Transcript"
        } else {
            "Subagent Transcript"
        });
    let _ = writeln!(out, "{h_root} {title}\n");

    let mut has_meta = false;
    if let Some(sid) = thread.session_id().filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "- **Session ID:** `{sid}`");
        has_meta = true;
    }
    if let Some(cwd) = thread.cwd() {
        let _ = writeln!(out, "- **Working Directory:** `{}`", cwd.display());
        has_meta = true;
    }
    if let Some(usage) = thread.usage() {
        let _ = writeln!(out, "- **Usage:** {}", usage.format_compact());
        has_meta = true;
    }
    if has_meta {
        out.push('\n');
    }

    if let Some(desc) = thread
        .description()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        let _ = writeln!(out, "{desc}\n");
    }

    if !thread.plans().is_empty() {
        let _ = writeln!(out, "{h_entry} Execution Plan\n");
        for plan in thread.plans() {
            match &plan.content {
                PlanContentUi::Items(items) => {
                    for item in items {
                        let box_mark = match item.status {
                            PlanItemStatus::Completed => "[x]",
                            PlanItemStatus::Cancelled => "[-]",
                            PlanItemStatus::InProgress => "[~]",
                            PlanItemStatus::Pending | PlanItemStatus::Other(_) => "[ ]",
                        };
                        if item.priority.trim().is_empty() {
                            let _ = writeln!(out, "- {box_mark} {}", item.content);
                        } else {
                            let _ = writeln!(
                                out,
                                "- {box_mark} {} *(priority: {})*",
                                item.content, item.priority
                            );
                        }
                    }
                    out.push('\n');
                }
                PlanContentUi::Markdown { content, path } => {
                    if let Some(path) = path {
                        let _ = writeln!(out, "*Plan file:* `{}`\n", path.display());
                    }
                    if !content.trim().is_empty() {
                        let _ = writeln!(out, "{}\n", content.trim());
                    }
                }
            }
        }
    }

    for entry in thread.entries() {
        match entry {
            ThreadEntry::User(user) => {
                let _ = writeln!(out, "{h_entry} User *({})*\n", user.timestamp.to_rfc3339());
                if !user.attachments.is_empty() {
                    let names = user
                        .attachments
                        .iter()
                        .map(|p| format!("`{}`", p.display()))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = writeln!(out, "*Attachments:* {names}\n");
                }
                if !user.content.trim().is_empty() {
                    let _ = writeln!(out, "{}\n", user.content.trim_end());
                }
            }
            ThreadEntry::Assistant(assistant) => {
                let _ = writeln!(
                    out,
                    "{h_entry} Assistant *({})*\n",
                    assistant.timestamp.to_rfc3339()
                );
                for chunk in &assistant.chunks {
                    match chunk {
                        AssistantChunk::Text { content, .. } => {
                            if !content.trim().is_empty() {
                                let _ = writeln!(out, "{}\n", content.trim_end());
                            }
                        }
                        AssistantChunk::Thought { content, .. } => {
                            if !content.trim().is_empty() {
                                let _ = writeln!(
                                    out,
                                    "<details>\n<summary>Thought</summary>\n\n{}\n\n</details>\n",
                                    content.trim_end()
                                );
                            }
                        }
                        AssistantChunk::Image { mime_type, .. } => {
                            let _ = writeln!(out, "*[Inline image: `{mime_type}`]*\n");
                        }
                        AssistantChunk::Audio { mime_type, .. } => {
                            let _ = writeln!(out, "*[Inline audio: `{mime_type}`]*\n");
                        }
                    }
                }
            }
            ThreadEntry::ToolCall(tc) => {
                let mut meta = vec![tc.status.as_str()];
                if let Some(kind) = tc.kind.as_deref().filter(|k| !k.is_empty()) {
                    meta.insert(0, kind);
                }
                let _ = writeln!(
                    out,
                    "{h_detail} Tool Call: {} *({})*\n",
                    tc.title,
                    meta.join(" · ")
                );
                if !tc.locations.is_empty() {
                    let locs = tc
                        .locations
                        .iter()
                        .map(|l| match l.line {
                            Some(line) => format!("`{}:{line}`", l.path.display()),
                            None => format!("`{}`", l.path.display()),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = writeln!(out, "*Locations:* {locs}\n");
                }
                for block in &tc.blocks {
                    match block {
                        ToolCallBlock::Text(text) => {
                            if !text.trim().is_empty() {
                                let _ = writeln!(out, "{}\n", text.trim_end());
                            }
                        }
                        ToolCallBlock::Diff { patch, .. } => {
                            if let Some(patch) = patch.as_deref().filter(|p| !p.trim().is_empty()) {
                                write_fenced_block(out, "diff", patch);
                            }
                        }
                        ToolCallBlock::Terminal { terminal_id } => {
                            if let Some(term) = thread.terminal(terminal_id) {
                                let mut header = String::from("*Terminal");
                                if let Some(cmd) = term.command.as_deref().filter(|c| !c.is_empty())
                                {
                                    let _ = write!(header, ":* `{cmd}`");
                                } else {
                                    header.push_str(":*");
                                }
                                if let Some(exit) = &term.exit_status {
                                    let _ = write!(header, " ({})", exit.display_label());
                                }
                                let _ = writeln!(out, "{header}\n");
                                let plain = term.buffer.plain_text();
                                if !plain.trim().is_empty() {
                                    write_fenced_block(out, "text", &plain);
                                }
                            } else {
                                let _ = writeln!(out, "*[Terminal `{terminal_id}`]*\n");
                            }
                        }
                        ToolCallBlock::SubagentSession { session_id } => {
                            let _ = writeln!(out, "*[Delegated to subagent `{session_id}`]*\n");
                        }
                    }
                }
                if let Some(raw_in) = tc.raw_input.as_deref().filter(|s| !s.trim().is_empty()) {
                    let _ = writeln!(out, "<details>\n<summary>Raw input</summary>\n");
                    write_fenced_block(out, "json", raw_in);
                    let _ = writeln!(out, "</details>\n");
                }
                if let Some(raw_out) = tc.raw_output.as_deref().filter(|s| !s.trim().is_empty()) {
                    let _ = writeln!(out, "<details>\n<summary>Raw output</summary>\n");
                    write_fenced_block(out, "text", raw_out);
                    let _ = writeln!(out, "</details>\n");
                }
            }
            ThreadEntry::SessionMessage(sm) => {
                let from = sm.sender_session_id.as_deref().unwrap_or("session");
                let to = sm.recipient_session_id.as_deref().unwrap_or("session");
                let _ = writeln!(
                    out,
                    "{h_detail} Session Message (`{from}` -> `{to}`)\n\n{}\n",
                    sm.content.trim_end()
                );
            }
            ThreadEntry::Compaction(c) => {
                let _ = writeln!(out, "{h_detail} Context Compaction ({})\n", c.status);
                if !c.summary.trim().is_empty() {
                    let _ = writeln!(out, "{}\n", c.summary.trim_end());
                }
                if let Some(err) = c.error.as_deref().filter(|e| !e.trim().is_empty()) {
                    let _ = writeln!(out, "> **Error:** {err}\n");
                }
            }
            ThreadEntry::Notice(notice) => {
                write_blockquote(out, "Notice", &notice.content);
            }
            ThreadEntry::Error(err) => {
                write_blockquote(out, "Error", &err.content);
            }
        }
    }

    let subagents = thread.ordered_subagents();
    if !subagents.is_empty() {
        let _ = writeln!(out, "---\n\n{h_entry} Subagents\n");
        for (_, child) in subagents {
            write_thread_markdown(out, child, (heading_level + 2).min(6));
        }
    }
}

fn heading(level: usize) -> &'static str {
    match level {
        1 => "#",
        2 => "##",
        3 => "###",
        4 => "####",
        5 => "#####",
        _ => "######",
    }
}

fn write_blockquote(out: &mut String, label: &str, text: &str) {
    let mut lines = text.lines();
    if let Some(first) = lines.next() {
        let _ = writeln!(out, "> **{label}:** {first}");
        for line in lines {
            let _ = writeln!(out, "> {line}");
        }
        out.push('\n');
    }
}

fn write_fenced_block(out: &mut String, lang: &str, content: &str) {
    let fence = markdown_fence(content);
    let _ = writeln!(out, "{fence}{lang}");
    let _ = writeln!(out, "{}", content.trim_end());
    let _ = writeln!(out, "{fence}\n");
}

fn markdown_fence(content: &str) -> String {
    let mut max_run = 0usize;
    let mut current = 0usize;
    for b in content.bytes() {
        if b == b'`' {
            current += 1;
            max_run = max_run.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

// ============================================================================
// JSON Export Schema
// ============================================================================

#[derive(Debug, Serialize)]
struct ExportedThread {
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<ExportedUsage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    plans: Vec<ExportedPlan>,
    entries: Vec<ExportedEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    subagents: Vec<ExportedThread>,
}

#[derive(Debug, Serialize)]
struct ExportedUsage {
    used: u64,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_currency: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ExportedPlan {
    Items {
        plan_id: String,
        items: Vec<ExportedPlanItem>,
    },
    Markdown {
        plan_id: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
}

#[derive(Debug, Serialize)]
struct ExportedPlanItem {
    content: String,
    priority: String,
    status: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ExportedEntry {
    User {
        #[serde(skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        content: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        timestamp: String,
    },
    Assistant {
        chunks: Vec<ExportedAssistantChunk>,
        timestamp: String,
    },
    ToolCall {
        id: String,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        status: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        locations: Vec<ExportedLocation>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        blocks: Vec<ExportedToolCallBlock>,
        #[serde(skip_serializing_if = "Option::is_none")]
        raw_input: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        raw_output: Option<String>,
        timestamp: String,
    },
    SessionMessage {
        message_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sender_session_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        recipient_session_id: Option<String>,
        content: String,
        timestamp: String,
    },
    Compaction {
        id: String,
        status: String,
        summary: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        timestamp: String,
    },
    Notice {
        content: String,
        timestamp: String,
    },
    Error {
        content: String,
        timestamp: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ExportedAssistantChunk {
    Text {
        message_id: String,
        content: String,
    },
    Thought {
        message_id: String,
        content: String,
    },
    Image {
        message_id: String,
        mime_type: String,
        byte_len: usize,
    },
    Audio {
        message_id: String,
        mime_type: String,
        byte_len: usize,
    },
}

#[derive(Debug, Serialize)]
struct ExportedLocation {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ExportedToolCallBlock {
    Text {
        content: String,
    },
    Diff {
        #[serde(skip_serializing_if = "Option::is_none")]
        patch: Option<String>,
        changed_files: usize,
    },
    Terminal {
        terminal_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_status: Option<String>,
        output: String,
    },
    SubagentSession {
        session_id: String,
    },
}

impl ExportedThread {
    fn from_thread(thread: &AcpThread) -> Self {
        let usage = thread.usage().map(|u| ExportedUsage {
            used: u.used,
            size: u.size,
            cost_amount: u.cost.as_ref().map(|c| c.amount),
            cost_currency: u.cost.as_ref().map(|c| c.currency.clone()),
        });

        let plans = thread
            .plans()
            .iter()
            .map(|p| match &p.content {
                PlanContentUi::Items(items) => ExportedPlan::Items {
                    plan_id: p.plan_id.clone(),
                    items: items
                        .iter()
                        .map(|i| ExportedPlanItem {
                            content: i.content.clone(),
                            priority: i.priority.clone(),
                            status: match &i.status {
                                PlanItemStatus::Pending => "pending".to_string(),
                                PlanItemStatus::InProgress => "in_progress".to_string(),
                                PlanItemStatus::Completed => "completed".to_string(),
                                PlanItemStatus::Cancelled => "cancelled".to_string(),
                                PlanItemStatus::Other(s) => s.clone(),
                            },
                        })
                        .collect(),
                },
                PlanContentUi::Markdown { content, path } => ExportedPlan::Markdown {
                    plan_id: p.plan_id.clone(),
                    content: content.clone(),
                    path: path.as_ref().map(|p| p.display().to_string()),
                },
            })
            .collect();

        let entries = thread
            .entries()
            .iter()
            .map(|entry| match entry {
                ThreadEntry::User(u) => ExportedEntry::User {
                    message_id: u.message_id.clone(),
                    content: u.content.to_string(),
                    attachments: u
                        .attachments
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect(),
                    timestamp: u.timestamp.to_rfc3339(),
                },
                ThreadEntry::Assistant(a) => ExportedEntry::Assistant {
                    chunks: a
                        .chunks
                        .iter()
                        .map(|chunk| match chunk {
                            AssistantChunk::Text {
                                message_id,
                                content,
                            } => ExportedAssistantChunk::Text {
                                message_id: message_id.clone(),
                                content: content.to_string(),
                            },
                            AssistantChunk::Thought {
                                message_id,
                                content,
                            } => ExportedAssistantChunk::Thought {
                                message_id: message_id.clone(),
                                content: content.to_string(),
                            },
                            AssistantChunk::Image {
                                message_id,
                                mime_type,
                                decoded_bytes,
                                ..
                            } => ExportedAssistantChunk::Image {
                                message_id: message_id.clone(),
                                mime_type: mime_type.clone(),
                                byte_len: decoded_bytes.as_ref().map_or(0, |b| b.len()),
                            },
                            AssistantChunk::Audio {
                                message_id,
                                mime_type,
                                decoded_bytes,
                                ..
                            } => ExportedAssistantChunk::Audio {
                                message_id: message_id.clone(),
                                mime_type: mime_type.clone(),
                                byte_len: decoded_bytes.as_ref().map_or(0, |b| b.len()),
                            },
                        })
                        .collect(),
                    timestamp: a.timestamp.to_rfc3339(),
                },
                ThreadEntry::ToolCall(tc) => ExportedEntry::ToolCall {
                    id: tc.id.clone(),
                    title: tc.title.clone(),
                    kind: tc.kind.clone(),
                    status: tc.status.clone(),
                    locations: tc
                        .locations
                        .iter()
                        .map(|l| ExportedLocation {
                            path: l.path.display().to_string(),
                            line: l.line,
                        })
                        .collect(),
                    blocks: tc
                        .blocks
                        .iter()
                        .map(|b| match b {
                            ToolCallBlock::Text(text) => ExportedToolCallBlock::Text {
                                content: text.clone(),
                            },
                            ToolCallBlock::Diff {
                                patch,
                                changed_files,
                            } => ExportedToolCallBlock::Diff {
                                patch: patch.clone(),
                                changed_files: *changed_files,
                            },
                            ToolCallBlock::Terminal { terminal_id } => {
                                if let Some(term) = thread.terminal(terminal_id) {
                                    ExportedToolCallBlock::Terminal {
                                        terminal_id: terminal_id.clone(),
                                        command: term.command.clone(),
                                        cwd: term.cwd.as_ref().map(|p| p.display().to_string()),
                                        exit_status: term
                                            .exit_status
                                            .as_ref()
                                            .map(|e| e.display_label()),
                                        output: term.buffer.plain_text(),
                                    }
                                } else {
                                    ExportedToolCallBlock::Terminal {
                                        terminal_id: terminal_id.clone(),
                                        command: None,
                                        cwd: None,
                                        exit_status: None,
                                        output: String::new(),
                                    }
                                }
                            }
                            ToolCallBlock::SubagentSession { session_id } => {
                                ExportedToolCallBlock::SubagentSession {
                                    session_id: session_id.clone(),
                                }
                            }
                        })
                        .collect(),
                    raw_input: tc.raw_input.clone(),
                    raw_output: tc.raw_output.clone(),
                    timestamp: tc.timestamp.to_rfc3339(),
                },
                ThreadEntry::SessionMessage(sm) => ExportedEntry::SessionMessage {
                    message_id: sm.message_id.clone(),
                    sender_session_id: sm.sender_session_id.clone(),
                    recipient_session_id: sm.recipient_session_id.clone(),
                    content: sm.content.to_string(),
                    timestamp: sm.timestamp.to_rfc3339(),
                },
                ThreadEntry::Compaction(c) => ExportedEntry::Compaction {
                    id: c.id.clone(),
                    status: c.status.clone(),
                    summary: c.summary.to_string(),
                    error: c.error.clone(),
                    timestamp: c.timestamp.to_rfc3339(),
                },
                ThreadEntry::Notice(n) => ExportedEntry::Notice {
                    content: n.content.to_string(),
                    timestamp: n.timestamp.to_rfc3339(),
                },
                ThreadEntry::Error(e) => ExportedEntry::Error {
                    content: e.content.to_string(),
                    timestamp: e.timestamp.to_rfc3339(),
                },
            })
            .collect();

        let subagents = thread
            .ordered_subagents()
            .into_iter()
            .map(|(_, child)| Self::from_thread(child))
            .collect();

        Self {
            session_id: thread.session_id().map(str::to_string),
            title: thread.title().map(str::to_string),
            description: thread.description().map(str::to_string),
            cwd: thread.cwd().map(|p| p.display().to_string()),
            usage,
            plans,
            entries,
            subagents,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::services::agent::{
        AgentEvent, CostInfo, FieldPatch, PlanItemUi, PlanSnapshot, TerminalExitInfo,
        ToolCallLocationUi,
    };

    fn sample_thread() -> AcpThread {
        let mut thread = AcpThread::new();
        thread.set_session_id(Some("sess-export-1".into()));
        thread.apply_event(&AgentEvent::SessionInfoUpdated {
            session_id: "sess-export-1".into(),
            title: FieldPatch::Set("Fix Parser & Export!".into()),
            updated_at: FieldPatch::Unchanged,
        });
        thread.apply_event(&AgentEvent::UsageUpdated {
            used: FieldPatch::Set(4_200),
            size: FieldPatch::Set(128_000),
            cost: FieldPatch::Set(CostInfo {
                amount: 0.0125,
                currency: "USD".into(),
            }),
            cumulative: FieldPatch::Unchanged,
        });
        thread.apply_event(&AgentEvent::PlanUpdated(PlanSnapshot {
            plan_id: "plan-1".into(),
            content: PlanContentUi::Items(vec![PlanItemUi {
                content: "Add export module".into(),
                priority: "high".into(),
                status: PlanItemStatus::Completed,
            }]),
        }));
        thread.push_user_message("Export this thread", vec![PathBuf::from("README.md")]);
        thread.apply_event(&AgentEvent::AgentThoughtChunk {
            message_id: "t-1".into(),
            text: "Checking transcript structure.".into(),
        });
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "m-1".into(),
            text: "Here is the summary:\n\n```rust\nfn ok() {}\n```".into(),
        });
        thread.apply_event(&AgentEvent::ToolCallUpdate {
            id: "tc-1".into(),
            title: FieldPatch::Set("Run tests".into()),
            name: None,
            kind: FieldPatch::Set("execute".into()),
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Set(vec![
                ToolCallBlock::Diff {
                    patch: Some("--- a/foo.rs\n+++ b/foo.rs\n+let x = 1;".into()),
                    changed_files: 1,
                },
                ToolCallBlock::Terminal {
                    terminal_id: "term-1".into(),
                },
            ]),
            locations: FieldPatch::Set(vec![ToolCallLocationUi {
                path: PathBuf::from("src/foo.rs"),
                line: Some(12),
            }]),
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });
        thread.apply_event(&AgentEvent::TerminalUpdated {
            terminal_id: "term-1".into(),
            command: FieldPatch::Set("cargo test".into()),
            cwd: FieldPatch::Unchanged,
            output: FieldPatch::Set(b"\x1b[32mok\x1b[0m\n".to_vec()),
            exit_status: FieldPatch::Set(TerminalExitInfo {
                exit_code: Some(0),
                signal: None,
            }),
            size: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });
        thread.apply_event(&AgentEvent::SubagentUpdated {
            session_id: "sub-1".into(),
            parent_session_id: "sess-export-1".into(),
            title: FieldPatch::Set("Code Reviewer".into()),
            description: FieldPatch::Set("Reviews the diff".into()),
            state: FieldPatch::Unchanged,
            cwd: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });
        thread.apply_event(&AgentEvent::SubagentEvent {
            session_id: "sub-1".into(),
            event: Box::new(AgentEvent::AgentMessageChunk {
                message_id: "sub-m-1".into(),
                text: "Looks good!".into(),
            }),
        });
        thread
    }

    #[test]
    fn suggested_export_filename_sanitizes_title_and_falls_back() {
        let thread = sample_thread();
        assert_eq!(
            suggested_export_filename(&thread, ExportFormat::Markdown),
            "fix-parser-export.md"
        );
        assert_eq!(
            suggested_export_filename(&thread, ExportFormat::Json),
            "fix-parser-export.json"
        );

        let empty = AcpThread::new();
        assert_eq!(
            suggested_export_filename(&empty, ExportFormat::Markdown),
            "transcript.md"
        );
    }

    #[test]
    fn markdown_export_includes_entries_terminals_diffs_and_subagents() {
        let thread = sample_thread();
        let md = export_thread_markdown(&thread);

        assert!(md.contains("# Fix Parser & Export!"));
        assert!(md.contains("`sess-export-1`"));
        assert!(md.contains("- [x] Add export module"));
        assert!(md.contains("Export this thread"));
        assert!(md.contains("`README.md`"));
        assert!(md.contains("<summary>Thought</summary>"));
        assert!(md.contains("Here is the summary:"));
        assert!(md.contains("Tool Call: Run tests"));
        assert!(md.contains("```diff\n--- a/foo.rs"));
        assert!(md.contains("`cargo test` (exit 0)"));
        assert!(md.contains("```text\nok\n```"));
        assert!(md.contains("## Subagents"));
        assert!(md.contains("Code Reviewer"));
        assert!(md.contains("Looks good!"));
    }

    #[test]
    fn json_export_is_valid_and_preserves_structure() {
        let thread = sample_thread();
        let json_str = export_thread_json(&thread).expect("json export");
        let parsed: serde_json::Value = serde_json::from_str(&json_str).expect("valid json");

        assert_eq!(parsed["session_id"], "sess-export-1");
        assert_eq!(parsed["title"], "Fix Parser & Export!");
        assert_eq!(parsed["plans"][0]["type"], "items");
        assert_eq!(parsed["entries"][0]["type"], "user");
        assert_eq!(parsed["entries"][1]["type"], "assistant");
        assert_eq!(parsed["entries"][2]["type"], "tool_call");
        assert_eq!(parsed["entries"][2]["blocks"][1]["output"], "ok");
        assert_eq!(parsed["subagents"][0]["title"], "Code Reviewer");
    }

    #[test]
    fn markdown_fence_expands_past_nested_backticks() {
        assert_eq!(markdown_fence("plain text"), "```");
        assert_eq!(markdown_fence("```rust\nfn a() {}\n```"), "````");
    }
}
