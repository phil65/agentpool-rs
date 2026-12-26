//! UI-framework-agnostic cross-agent delegation state types and transcript extraction helpers.

use std::path::PathBuf;

use async_channel::Sender;

use crate::{
    services::workspace_mcp::{DelegationOutcome, WorkspaceTranscriptMessage},
    thread::{AssistantChunk, ThreadEntry},
};

/// Unique identifier for one live ACP agent connection in a multi-connection workspace.
pub type ConnectionId = u64;

/// State machine for one in-flight `ask_agent` delegation.
pub struct PendingDelegation {
    pub phase: DelegationPhase,
    pub reply_tx: Sender<Result<DelegationOutcome, String>>,
}

pub enum DelegationPhase {
    /// Waiting for a newly spawned connection to emit `Connected`.
    WaitingForConnect {
        connection_id: ConnectionId,
        /// The folder the caller has asked for.
        cwd: Option<PathBuf>,
        prompt: String,
        open_in_split: bool,
    },
    /// Waiting for `SessionChanged` after requesting `NewSession` on an existing connection.
    WaitingForNewSession {
        connection_id: ConnectionId,
        prompt: String,
        open_in_split: bool,
    },
    /// Prompt has been dispatched to `(connection_id, session_id)`; awaiting `Idle`.
    Running {
        connection_id: ConnectionId,
        session_id: String,
        entries_before: usize,
        /// Canonical ACP v2 `message_id` from `PromptAccepted`, once echoed.
        /// Preferred over `entries_before` so mid-turn replays/resets stay accurate.
        prompt_message_id: Option<String>,
    },
}

/// Whether `entry` always opens a new message in [`extract_transcript_messages`] (tool calls
/// may instead attach to the preceding assistant message).
fn starts_transcript_message(entry: &ThreadEntry) -> bool {
    match entry {
        ThreadEntry::User(_) | ThreadEntry::Error(_) | ThreadEntry::Notice(_) => true,
        ThreadEntry::Assistant(msg) => msg.chunks.iter().any(|chunk| {
            matches!(chunk, AssistantChunk::Text { content, .. }
                if !content.as_arc_str().trim().is_empty())
        }),
        ThreadEntry::ToolCall(_) | ThreadEntry::SessionMessage(_) | ThreadEntry::Compaction(_) => {
            false
        }
    }
}

/// Extract the last `max_messages` structured messages from an `AcpThread` entry slice.
///
/// Starts at the `max_messages`-th message-opening entry from the end, so a long session is
/// not copied in full just to keep its tail.
pub fn extract_transcript_messages(
    entries: &[ThreadEntry],
    max_messages: usize,
) -> Vec<WorkspaceTranscriptMessage> {
    if max_messages == 0 {
        return Vec::new();
    }
    let start = entries
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, entry)| starts_transcript_message(entry))
        .nth(max_messages - 1)
        .map_or(0, |(ix, _)| ix);
    let mut messages: Vec<WorkspaceTranscriptMessage> = Vec::new();
    for entry in &entries[start..] {
        match entry {
            ThreadEntry::User(user) => {
                messages.push(WorkspaceTranscriptMessage {
                    role: "user".into(),
                    text: user.content.as_arc_str().to_string(),
                    tool_calls: Vec::new(),
                });
            }
            ThreadEntry::Assistant(msg) => {
                let text = collect_assistant_text(&msg.chunks);
                if !text.is_empty() {
                    messages.push(WorkspaceTranscriptMessage {
                        role: "assistant".into(),
                        text,
                        tool_calls: Vec::new(),
                    });
                }
            }
            ThreadEntry::ToolCall(tc) => {
                let label = format!("{} [{}]", tc.title, tc.status);
                if let Some(last) = messages.last_mut()
                    && last.role == "assistant"
                {
                    last.tool_calls.push(label);
                } else {
                    messages.push(WorkspaceTranscriptMessage {
                        role: "assistant".into(),
                        text: String::new(),
                        tool_calls: vec![label],
                    });
                }
            }
            ThreadEntry::Error(err) => {
                messages.push(WorkspaceTranscriptMessage {
                    role: "error".into(),
                    text: err.content.as_arc_str().to_string(),
                    tool_calls: Vec::new(),
                });
            }
            ThreadEntry::Notice(notice) => {
                messages.push(WorkspaceTranscriptMessage {
                    role: "system".into(),
                    text: notice.content.as_arc_str().to_string(),
                    tool_calls: Vec::new(),
                });
            }
            ThreadEntry::SessionMessage(_) | ThreadEntry::Compaction(_) => {}
        }
    }
    if messages.len() > max_messages {
        let start = messages.len() - max_messages;
        messages.drain(..start);
    }
    messages
}

/// Extract assistant text, tool calls, and optional error produced after the turn's prompt.
///
/// When `prompt_message_id` is known and present in `entries`, slicing begins right after that
/// user message (surviving mid-turn session replays or entry index shifts); otherwise it falls
/// back to `entries_before`.
pub fn extract_turn_outcome(
    entries: &[ThreadEntry],
    entries_before: usize,
    prompt_message_id: Option<&str>,
) -> (String, Vec<String>, Option<String>) {
    let start = prompt_message_id
        .and_then(|mid| {
            entries.iter().rposition(|entry| {
                matches!(entry, ThreadEntry::User(u) if u.message_id.as_deref() == Some(mid))
            })
        })
        .map(|ix| ix + 1)
        .unwrap_or(entries_before);
    let slice = entries.get(start..).unwrap_or(&[]);
    let mut text_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<String> = Vec::new();
    let mut last_error: Option<String> = None;

    for entry in slice {
        match entry {
            ThreadEntry::Assistant(msg) => {
                let text = collect_assistant_text(&msg.chunks);
                if !text.is_empty() {
                    text_parts.push(text);
                }
            }
            ThreadEntry::ToolCall(tc) => {
                tool_calls.push(format!("{} [{}]", tc.title, tc.status));
            }
            ThreadEntry::Error(err) => {
                last_error = Some(err.content.as_arc_str().to_string());
            }
            _ => {}
        }
    }

    (text_parts.join("\n\n"), tool_calls, last_error)
}

fn collect_assistant_text(chunks: &[AssistantChunk]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        if let AssistantChunk::Text { content, .. } = chunk {
            out.push_str(&content.as_arc_str());
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent::{AgentEvent, FieldPatch};
    use crate::thread::AcpThread;

    fn tool_call(id: &str) -> AgentEvent {
        AgentEvent::ToolCallUpdate {
            id: id.into(),
            title: FieldPatch::Set(format!("Tool {id}")),
            name: None,
            kind: FieldPatch::Unchanged,
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Unchanged,
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        }
    }

    fn say(id: &str, text: &str) -> AgentEvent {
        AgentEvent::AgentMessageChunk {
            message_id: id.into(),
            text: text.into(),
        }
    }

    fn key(messages: &[WorkspaceTranscriptMessage]) -> Vec<(String, String, Vec<String>)> {
        messages
            .iter()
            .map(|m| (m.role.clone(), m.text.clone(), m.tool_calls.clone()))
            .collect()
    }

    #[test]
    fn transcript_tail_matches_extracting_everything_then_truncating() {
        let mut thread = AcpThread::new();
        thread.push_user_message("first question", vec![]);
        thread.apply_event(&tool_call("t0"));
        thread.apply_event(&say("m1", "answer one"));
        thread.apply_event(&tool_call("t1"));
        thread.apply_event(&tool_call("t2"));
        thread.push_user_message("second question", vec![]);
        thread.apply_event(&say("m2", "   "));
        thread.apply_event(&tool_call("t3"));
        thread.apply_event(&AgentEvent::Notice("compacted".into()));
        thread.apply_event(&say("m3", "answer three"));
        thread.apply_event(&tool_call("t4"));
        let entries = thread.entries();

        let all = extract_transcript_messages(entries, usize::MAX);
        assert!(all.len() >= 6, "{:?}", key(&all));
        for max in 0..=all.len() + 2 {
            let expected = &all[all.len().saturating_sub(max)..];
            assert_eq!(
                key(&extract_transcript_messages(entries, max)),
                key(expected),
                "max_messages = {max}"
            );
        }
    }

    #[test]
    fn extract_turn_outcome_prefers_prompt_message_id_when_indices_shift() {
        let mut thread = AcpThread::new();
        // Simulate a replayed/shifted transcript where entries_before (e.g. 99) is stale,
        // while the delegated user prompt has canonical message_id "prompt-42".
        thread.push_user_message("older turn", vec![]);
        thread.apply_event(&say("m-old", "older answer"));
        thread.push_user_message("delegated question", vec![]);
        thread.apply_event(&AgentEvent::PromptAccepted {
            message_id: "prompt-42".into(),
        });
        thread.apply_event(&tool_call("t-del"));
        thread.apply_event(&say("m-del", "delegated answer"));

        let (text, tools, err) = extract_turn_outcome(thread.entries(), 99, Some("prompt-42"));
        assert_eq!(text, "delegated answer");
        assert_eq!(tools, vec!["Tool t-del [completed]"]);
        assert!(err.is_none());

        // Fallback to entries_before when message_id is unknown.
        let (fallback_text, _, _) = extract_turn_outcome(thread.entries(), 2, None);
        assert_eq!(fallback_text, "delegated answer");
    }
}
