//! Typed transcript entry models for an ACP conversation thread.
//!
//! Kept free of GPUI/UI dependencies so the thread state machine is headless,
//! deterministic, and straightforward to unit-test.

use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::services::agent::{ToolCallBlock, ToolCallLocationUi};

/// A single ordered item in an [`crate::thread::AcpThread`] transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadEntry {
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolCall(ToolCallEntry),
    SessionMessage(SessionMessageEntry),
    Compaction(CompactionEntry),
    Notice(NoticeEntry),
    Error(ErrorEntry),
}

/// A prompt submitted by the user (either optimistically sent or replayed from ACP v2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMessage {
    /// Canonical ACP v2 `message_id` once accepted/echoed/replayed, if known.
    pub message_id: Option<String>,
    pub content: String,
    pub attachments: Vec<PathBuf>,
    pub timestamp: DateTime<Utc>,
}

impl UserMessage {
    pub fn new(content: impl Into<String>, attachments: Vec<PathBuf>) -> Self {
        Self {
            message_id: None,
            content: content.into(),
            attachments,
            timestamp: Utc::now(),
        }
    }

    pub fn with_id(message_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            message_id: Some(message_id.into()),
            content: content.into(),
            attachments: Vec::new(),
            timestamp: Utc::now(),
        }
    }
}

/// An assistant turn composed of ordered text and thought chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantMessage {
    pub chunks: Vec<AssistantChunk>,
    pub timestamp: DateTime<Utc>,
}

impl AssistantMessage {
    pub fn new(initial_chunk: AssistantChunk) -> Self {
        Self {
            chunks: vec![initial_chunk],
            timestamp: Utc::now(),
        }
    }
}

/// A contiguous text, reasoning, or inline image chunk within an [`AssistantMessage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantChunk {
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
        data_base64: String,
    },
}

impl AssistantChunk {
    pub fn message_id(&self) -> &str {
        match self {
            Self::Text { message_id, .. }
            | Self::Thought { message_id, .. }
            | Self::Image { message_id, .. } => message_id,
        }
    }

    #[cfg(test)]
    pub fn content(&self) -> &str {
        match self {
            Self::Text { content, .. } | Self::Thought { content, .. } => content,
            Self::Image { mime_type, .. } => mime_type,
        }
    }

    pub fn content_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Text { content, .. } | Self::Thought { content, .. } => Some(content),
            Self::Image { .. } => None,
        }
    }

    pub fn is_thought(&self) -> bool {
        matches!(self, Self::Thought { .. })
    }

    pub fn is_text(&self) -> bool {
        matches!(self, Self::Text { .. })
    }
}

/// A tool invocation reported by the ACP agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallEntry {
    pub id: String,
    pub title: String,
    pub kind: Option<String>,
    pub status: String,
    pub blocks: Vec<ToolCallBlock>,
    pub locations: Vec<ToolCallLocationUi>,
    pub raw_input: Option<String>,
    pub raw_output: Option<String>,
    pub cancellable: bool,
    pub timestamp: DateTime<Utc>,
}

impl ToolCallEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        title: String,
        kind: Option<String>,
        status: String,
        blocks: Vec<ToolCallBlock>,
        locations: Vec<ToolCallLocationUi>,
        raw_input: Option<String>,
        raw_output: Option<String>,
        cancellable: bool,
    ) -> Self {
        Self {
            id,
            title,
            kind,
            status,
            blocks,
            locations,
            raw_input,
            raw_output,
            cancellable,
            timestamp: Utc::now(),
        }
    }

    pub fn has_content(&self) -> bool {
        !self.blocks.is_empty() || self.raw_input.is_some() || self.raw_output.is_some()
    }

    pub fn is_running(&self) -> bool {
        matches!(self.status.as_str(), "running" | "in_progress" | "pending")
    }

    /// Concatenates any unified diff patches carried by this tool call.
    pub fn combined_diff_patch(&self) -> Option<String> {
        let patches: Vec<&str> = self
            .blocks
            .iter()
            .filter_map(|b| match b {
                ToolCallBlock::Diff { patch: Some(p), .. } if !p.trim().is_empty() => {
                    Some(p.as_str())
                }
                _ => None,
            })
            .collect();
        if patches.is_empty() {
            None
        } else {
            Some(patches.join("\n"))
        }
    }
}

/// An inter-session delegation message (`session_message` / `session_message_chunk`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessageEntry {
    pub message_id: String,
    pub sender_session_id: Option<String>,
    pub recipient_session_id: Option<String>,
    pub content: String,
    pub timestamp: DateTime<Utc>,
}

impl SessionMessageEntry {
    pub fn new(
        message_id: impl Into<String>,
        sender_session_id: Option<String>,
        recipient_session_id: Option<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            message_id: message_id.into(),
            sender_session_id,
            recipient_session_id,
            content: content.into(),
            timestamp: Utc::now(),
        }
    }
}

/// A context compaction milestone emitted via `compaction_update` / `compaction_summary_chunk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionEntry {
    pub id: String,
    pub status: String,
    pub summary: String,
    pub error: Option<String>,
    pub timestamp: DateTime<Utc>,
}

impl CompactionEntry {
    pub fn new(id: String, status: String, summary: String, error: Option<String>) -> Self {
        Self {
            id,
            status,
            summary,
            error,
            timestamp: Utc::now(),
        }
    }

    pub fn is_in_progress(&self) -> bool {
        self.status == "in_progress"
    }

    pub fn has_details(&self) -> bool {
        !self.summary.trim().is_empty() || self.error.is_some()
    }
}

/// An informational notice emitted by the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeEntry {
    pub content: String,
    pub timestamp: DateTime<Utc>,
}

impl NoticeEntry {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            timestamp: Utc::now(),
        }
    }
}

/// An error surfaced within an active thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorEntry {
    pub content: String,
    pub timestamp: DateTime<Utc>,
}

impl ErrorEntry {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            timestamp: Utc::now(),
        }
    }
}
