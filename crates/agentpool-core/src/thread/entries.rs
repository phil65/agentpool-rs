//! Typed transcript entry models for an ACP conversation thread.
//!
//! Kept free of GPUI/UI dependencies so the thread state machine is headless,
//! deterministic, and straightforward to unit-test.

use std::fmt;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Utc};

use crate::services::agent::{ToolCallBlock, ToolCallLocationUi};

static NEXT_IMAGE_KEY: AtomicU64 = AtomicU64::new(1);
static NEXT_AUDIO_KEY: AtomicU64 = AtomicU64::new(1);

/// Basic PCM/IEEE-float RIFF/WAVE header metadata parsed from raw audio bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WavInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub duration_secs: f32,
}

/// Decoded interleaved `f32` PCM samples from a RIFF/WAVE clip.
#[derive(Debug, Clone)]
pub struct DecodedWav {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples_f32: Vec<f32>,
}

const MAX_DECODED_WAV_SAMPLES: usize = 48_000 * 2 * 60 * 10;

/// Parse RIFF/WAVE (`audio/wav`) metadata if `bytes` is a supported PCM or IEEE-float WAV file.
pub fn parse_wav_info(bytes: &[u8]) -> Option<WavInfo> {
    let (fmt_tag, channels, sample_rate, bits_per_sample, data) = parse_wav_chunks(bytes)?;
    let supported = matches!((fmt_tag, bits_per_sample), (1, 8 | 16 | 24 | 32) | (3, 32));
    if !supported || channels == 0 || sample_rate == 0 {
        return None;
    }
    let bytes_per_frame = usize::from(channels) * usize::from(bits_per_sample / 8);
    if bytes_per_frame == 0 {
        return None;
    }
    let frames = data.len() / bytes_per_frame;
    let duration_secs = frames as f32 / sample_rate as f32;
    Some(WavInfo {
        sample_rate,
        channels,
        bits_per_sample,
        duration_secs,
    })
}

/// Decode a standard PCM (8/16/24/32-bit) or 32-bit IEEE-float RIFF/WAVE buffer into
/// interleaved `f32` samples in `[-1.0, 1.0]`.
pub fn decode_wav_pcm(bytes: &[u8]) -> Option<DecodedWav> {
    let (fmt_tag, channels, sample_rate, bits_per_sample, data) = parse_wav_chunks(bytes)?;
    if channels == 0 || sample_rate == 0 {
        return None;
    }
    let bytes_per_sample = usize::from(bits_per_sample / 8);
    if bytes_per_sample == 0 {
        return None;
    }
    let total_samples = (data.len() / bytes_per_sample).min(MAX_DECODED_WAV_SAMPLES);
    let mut samples_f32 = Vec::with_capacity(total_samples);
    match (fmt_tag, bits_per_sample) {
        (1, 8) => {
            for &b in data.iter().take(total_samples) {
                samples_f32.push((f32::from(b) - 128.0) / 128.0);
            }
        }
        (1, 16) => {
            for &chunk in data.as_chunks::<2>().0.iter().take(total_samples) {
                let s = i16::from_le_bytes(chunk);
                samples_f32.push(f32::from(s) / 32768.0);
            }
        }
        (1, 24) => {
            for &chunk in data.as_chunks::<3>().0.iter().take(total_samples) {
                let sign = if chunk[2] & 0x80 != 0 { 0xFF } else { 0x00 };
                let s = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], sign]);
                samples_f32.push((s as f32) / 8_388_608.0);
            }
        }
        (1, 32) => {
            for &chunk in data.as_chunks::<4>().0.iter().take(total_samples) {
                let s = i32::from_le_bytes(chunk);
                samples_f32.push((s as f32) / 2_147_483_648.0);
            }
        }
        (3, 32) => {
            for &chunk in data.as_chunks::<4>().0.iter().take(total_samples) {
                let s = f32::from_le_bytes(chunk);
                samples_f32.push(if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                });
            }
        }
        _ => return None,
    }
    if samples_f32.is_empty() {
        return None;
    }
    Some(DecodedWav {
        sample_rate,
        channels,
        samples_f32,
    })
}

fn parse_wav_chunks(bytes: &[u8]) -> Option<(u16, u16, u32, u16, &[u8])> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    let mut data: Option<&[u8]> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        let end = pos.saturating_add(len).min(bytes.len());
        let payload = &bytes[pos..end];
        if id == b"fmt " && payload.len() >= 16 {
            let fmt_tag = u16::from_le_bytes([payload[0], payload[1]]);
            let channels = u16::from_le_bytes([payload[2], payload[3]]);
            let sample_rate = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let bits_per_sample = u16::from_le_bytes([payload[14], payload[15]]);
            fmt = Some((fmt_tag, channels, sample_rate, bits_per_sample));
        } else if id == b"data" {
            data = Some(payload);
        }
        if fmt.is_some() && data.is_some() {
            break;
        }
        let step = len.saturating_add(len & 1);
        pos = pos.saturating_add(step);
    }
    let (fmt_tag, channels, sample_rate, bits_per_sample) = fmt?;
    Some((fmt_tag, channels, sample_rate, bits_per_sample, data?))
}

/// GPUI-free growable text buffer with a lazily-populated, pointer-stable `Arc<str>` cache.
///
/// Streaming mutations (`push_str`, `set`, `clear`) invalidate the cached `Arc<str>` in O(1)
/// without allocating; UI renders call [`CachedText::as_arc_str`] so repeated frames hand
/// `gpui-base`'s `TextView` the exact same pointer, hitting its O(1) fast path.
pub struct CachedText {
    raw: String,
    shared: Mutex<Option<Arc<str>>>,
}

impl CachedText {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            raw: text.into(),
            shared: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Return a pointer-stable `Arc<str>` snapshot of this text, allocating only after mutation.
    pub fn as_arc_str(&self) -> Arc<str> {
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Arc::clone(existing);
        }
        let arc: Arc<str> = Arc::from(self.raw.as_str());
        *guard = Some(Arc::clone(&arc));
        arc
    }

    pub fn push_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.raw.push_str(s);
        *self.shared.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn set(&mut self, s: impl Into<String>) {
        let next = s.into();
        if self.raw == next {
            return;
        }
        self.raw = next;
        *self.shared.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn clear(&mut self) {
        if self.raw.is_empty() {
            return;
        }
        self.raw.clear();
        *self.shared.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Clone for CachedText {
    fn clone(&self) -> Self {
        let shared = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Self {
            raw: self.raw.clone(),
            shared: Mutex::new(shared),
        }
    }
}

impl PartialEq for CachedText {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw
    }
}

impl Eq for CachedText {}

impl PartialEq<str> for CachedText {
    fn eq(&self, other: &str) -> bool {
        self.raw == other
    }
}

impl PartialEq<&str> for CachedText {
    fn eq(&self, other: &&str) -> bool {
        self.raw == *other
    }
}

impl PartialEq<String> for CachedText {
    fn eq(&self, other: &String) -> bool {
        self.raw == *other
    }
}

impl Deref for CachedText {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

impl AsRef<str> for CachedText {
    fn as_ref(&self) -> &str {
        &self.raw
    }
}

impl fmt::Debug for CachedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.raw, f)
    }
}

impl fmt::Display for CachedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.raw, f)
    }
}

impl From<String> for CachedText {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl From<&str> for CachedText {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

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
    pub content: CachedText,
    pub attachments: Vec<PathBuf>,
    pub timestamp: DateTime<Utc>,
}

impl UserMessage {
    pub fn new(content: impl Into<String>, attachments: Vec<PathBuf>) -> Self {
        Self {
            message_id: None,
            content: CachedText::new(content),
            attachments,
            timestamp: Utc::now(),
        }
    }

    pub fn with_id(message_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            message_id: Some(message_id.into()),
            content: CachedText::new(content),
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
        content: CachedText,
    },
    Thought {
        message_id: String,
        content: CachedText,
    },
    Image {
        /// Unique monotonic key for O(1) GPU image cache lookup without re-hashing bytes.
        image_key: u64,
        message_id: String,
        mime_type: String,
        /// Base64 payload decoded once at ingestion time (`None` if invalid base64).
        decoded_bytes: Option<Arc<[u8]>>,
    },
    Audio {
        /// Unique monotonic key for playback tracking and export filenames.
        audio_key: u64,
        message_id: String,
        mime_type: String,
        /// Base64 payload decoded once at ingestion time (`None` if invalid base64).
        decoded_bytes: Option<Arc<[u8]>>,
    },
}

impl AssistantChunk {
    pub fn new_image(message_id: String, mime_type: String, data_base64: &str) -> Self {
        let decoded_bytes = BASE64
            .decode(data_base64)
            .ok()
            .filter(|b| !b.is_empty())
            .map(Arc::<[u8]>::from);
        Self::Image {
            image_key: NEXT_IMAGE_KEY.fetch_add(1, Ordering::Relaxed),
            message_id,
            mime_type,
            decoded_bytes,
        }
    }

    pub fn new_audio(message_id: String, mime_type: String, data_base64: &str) -> Self {
        let decoded_bytes = BASE64
            .decode(data_base64)
            .ok()
            .filter(|b| !b.is_empty())
            .map(Arc::<[u8]>::from);
        Self::Audio {
            audio_key: NEXT_AUDIO_KEY.fetch_add(1, Ordering::Relaxed),
            message_id,
            mime_type,
            decoded_bytes,
        }
    }

    pub fn message_id(&self) -> &str {
        match self {
            Self::Text { message_id, .. }
            | Self::Thought { message_id, .. }
            | Self::Image { message_id, .. }
            | Self::Audio { message_id, .. } => message_id,
        }
    }

    #[cfg(test)]
    pub fn content(&self) -> &str {
        match self {
            Self::Text { content, .. } | Self::Thought { content, .. } => content.as_str(),
            Self::Image { mime_type, .. } | Self::Audio { mime_type, .. } => mime_type,
        }
    }

    pub fn content_mut(&mut self) -> Option<&mut CachedText> {
        match self {
            Self::Text { content, .. } | Self::Thought { content, .. } => Some(content),
            Self::Image { .. } | Self::Audio { .. } => None,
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
    /// Timestamp when the tool call first entered a terminal status (`completed`/`failed`/`error`/`cancelled`).
    pub completed_at: Option<DateTime<Utc>>,
    /// Pointer-stable Markdown sources for the expanded body; see [`ToolCallEntry::markdown`].
    markdown: ToolCallMarkdownCache,
}

/// Markdown sources for one tool call's expanded body, built once per content revision so
/// repeated frames hand `TextView` the same `Arc<str>` (its O(1) fast path) instead of a
/// freshly formatted `String` (an allocation, a copy and a full comparison per frame).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ToolCallMarkdown {
    /// Per block (same index as `ToolCallEntry::blocks`): the text of a `Text` block, or the
    /// fenced patch of a `Diff` block that carries one; `None` for other blocks.
    pub blocks: Vec<Option<Arc<str>>>,
    /// `raw_input` as a fenced JSON block.
    pub raw_input: Option<Arc<str>>,
    /// `raw_output` as a fenced JSON block.
    pub raw_output: Option<Arc<str>>,
}

impl ToolCallMarkdown {
    fn build(entry: &ToolCallEntry) -> Self {
        let blocks = entry
            .blocks
            .iter()
            .map(|block| match block {
                ToolCallBlock::Text(text) => Some(Arc::from(text.as_str())),
                ToolCallBlock::Diff {
                    patch: Some(patch), ..
                } => Some(Arc::from(format!("```diff\n{patch}\n```"))),
                _ => None,
            })
            .collect();
        let fenced_json = |raw: &Option<String>| {
            raw.as_deref()
                .map(|raw| Arc::from(format!("```json\n{raw}\n```")))
        };
        Self {
            blocks,
            raw_input: fenced_json(&entry.raw_input),
            raw_output: fenced_json(&entry.raw_output),
        }
    }
}

/// Lazily built [`ToolCallMarkdown`], invalidated by [`ToolCallEntry::touch_content`].
/// Ignored by `PartialEq` (it is derived state).
#[derive(Default)]
struct ToolCallMarkdownCache {
    rev: u64,
    built: Mutex<Option<(u64, Arc<ToolCallMarkdown>)>>,
}

impl Clone for ToolCallMarkdownCache {
    fn clone(&self) -> Self {
        Self {
            rev: self.rev,
            built: Mutex::new(self.built.lock().unwrap_or_else(|e| e.into_inner()).clone()),
        }
    }
}

impl PartialEq for ToolCallMarkdownCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for ToolCallMarkdownCache {}

impl fmt::Debug for ToolCallMarkdownCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCallMarkdownCache")
            .field("rev", &self.rev)
            .finish_non_exhaustive()
    }
}

impl ToolCallEntry {
    pub fn is_terminal_status(status: &str) -> bool {
        matches!(status, "completed" | "failed" | "error" | "cancelled")
    }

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
        let now = Utc::now();
        let completed_at = Self::is_terminal_status(&status).then_some(now);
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
            timestamp: now,
            completed_at,
            markdown: ToolCallMarkdownCache::default(),
        }
    }

    /// Mark `blocks`, `raw_input` or `raw_output` as changed so [`Self::markdown`] rebuilds.
    pub fn touch_content(&mut self) {
        self.markdown.rev = self.markdown.rev.wrapping_add(1);
    }

    /// Markdown sources for the expanded body, rebuilt only after [`Self::touch_content`].
    pub fn markdown(&self) -> Arc<ToolCallMarkdown> {
        let mut built = self
            .markdown
            .built
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((rev, md)) = built.as_ref()
            && *rev == self.markdown.rev
        {
            return Arc::clone(md);
        }
        let md = Arc::new(ToolCallMarkdown::build(self));
        *built = Some((self.markdown.rev, Arc::clone(&md)));
        md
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
    pub content: CachedText,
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
            content: CachedText::new(content),
            timestamp: Utc::now(),
        }
    }
}

/// A context compaction milestone emitted via `compaction_update` / `compaction_summary_chunk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionEntry {
    pub id: String,
    pub status: String,
    pub summary: CachedText,
    pub error: Option<String>,
    pub timestamp: DateTime<Utc>,
}

impl CompactionEntry {
    pub fn new(id: String, status: String, summary: String, error: Option<String>) -> Self {
        Self {
            id,
            status,
            summary: CachedText::new(summary),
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
    pub content: CachedText,
    pub timestamp: DateTime<Utc>,
}

impl NoticeEntry {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: CachedText::new(content),
            timestamp: Utc::now(),
        }
    }
}

/// An error surfaced within an active thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorEntry {
    pub content: CachedText,
    pub timestamp: DateTime<Utc>,
}

impl ErrorEntry {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: CachedText::new(content),
            timestamp: Utc::now(),
        }
    }
}
