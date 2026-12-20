//! Conservative unmeasured-only lower-bound row height estimates for `El::virtual_row_estimates`,
//! adapted from `opencode-rune` (`crates/session-view/src/timeline/row_height.rs`, MIT).
//!
//! All estimates are strictly conservative lower bounds (`<= actual laid-out height`) capped to a
//! 16 KiB UTF-8 prefix (`O(1)` per cold row) with a direct-mapped thread-local slot cache so cold
//! opens and upward scrolls / rail jumps never assume a 1,500 pt Markdown reply is 24 pt tall.

use std::cell::RefCell;
use std::hash::{DefaultHasher, Hash, Hasher};

use agentpool_core::thread::{AssistantChunk, ThreadEntry, TranscriptRow};

use crate::state::{AppState, PaneTarget};

/// Default reading column text width (`COLUMN_MAX_W - 2 * 20.0`) before the first layout callback.
const DEFAULT_TEXT_W: f32 = 820.0;
const MIN_ESTIMATE_COL_W: f32 = 160.0;
const MIN_ROW_ESTIMATE: f32 = PROSE_LINE_H;
const MAX_ESTIMATE: f32 = 4096.0;
/// Hard O(1) prefix byte cap scanned per cold row before any trimming or splitting.
const ESTIMATE_MAX_BYTES: usize = 16_384;

// Conservative per-line floors (pt), strictly below actual typography in `rune-theme-opencode`.
const PROSE_LINE_H: f32 = 18.0;
const CODE_LINE_H: f32 = 18.0;
const TABLE_ROW_H: f32 = 18.0;
const THOUGHT_LINE_H: f32 = 15.0;
const USER_LINE_H: f32 = 18.0;
const USER_PAD_Y: f32 = 16.0;
const USER_BUBBLE_MAX_W: f32 = 620.0;
const USER_FOLD_LINES: usize = 8;
const USER_FOLDED_CAP: f32 = (USER_FOLD_LINES as f32) * USER_LINE_H + USER_PAD_Y;

const EST_CACHE_SLOTS: usize = 2048;

#[derive(Clone, Copy, Default)]
struct EstSlot {
    tag: u64,
    height: f32,
}

thread_local! {
    static EST_CACHE: RefCell<Vec<EstSlot>> = const { RefCell::new(Vec::new()) };
}

#[inline]
fn effective_col_w(s: &AppState, target: &PaneTarget) -> f32 {
    let width = target.text_width(s);
    if width.is_finite() && width >= MIN_ESTIMATE_COL_W {
        if s.sidebar_pane.is_resizing() || s.inspector_pane.is_resizing() {
            // A wider estimate is still a lower bound for the actual wrapped row. Bucket
            // width changes so a drag does not rescan every row on almost every pixel.
            (width / 64.0).ceil() * 64.0
        } else {
            width
        }
    } else {
        DEFAULT_TEXT_W
    }
}

/// Version stamp for `El::virtual_row_estimates_version`.
///
/// Deliberately omits `entries_revision()` so tail streaming token deltas and pure tail row
/// appends keep `estimates_version` invariant (`El::virtual_rows_append_only` then queries only
/// newly appended suffix rows instead of rescanning `0..row_count`).
pub(crate) fn estimates_version(s: &AppState, target: &PaneTarget, prefix_version: u64) -> u64 {
    let session = target.session(s);
    let col_bucket = (effective_col_w(s, target) / 4.0).round() as u32;
    let mut prompts_acc = 0u64;
    for k in &session.expanded_prompts {
        let mut ph = DefaultHasher::new();
        k.hash(&mut ph);
        prompts_acc = prompts_acc.wrapping_add(ph.finish());
    }
    let mut h = DefaultHasher::new();
    (
        target.scroll_key(s),
        prefix_version,
        col_bucket,
        session.expanded_prompts.len(),
        prompts_acc,
        session.entry_view_state.revision(),
    )
        .hash(&mut h);
    h.finish()
}

/// Callback for `El::virtual_row_estimates` on `transcript-entries`.
pub(crate) fn estimate_row_for(s: &AppState, target: &PaneTarget, row_ix: usize) -> Option<f32> {
    let col_w = effective_col_w(s, target);
    if !col_w.is_finite() || col_w < MIN_ESTIMATE_COL_W {
        return None;
    }
    let session = target.session(s);
    let sub_id = target.effective_subagent_id(s);
    let thread = session.thread_for(sub_id);
    let entries = thread.entries();
    let is_running = thread.is_running();
    let scope = sub_id.unwrap_or("");

    let (row, stamp) = session.with_row_projection_for(sub_id, |proj| {
        let r = proj.rows().get(row_ix)?.clone();
        Some((r, proj.row_stamp(row_ix)))
    })?;

    match row {
        TranscriptRow::Activity(_) => None,
        TranscriptRow::Entry { key, entry_ix } => {
            if is_running && entry_ix + 1 == entries.len() {
                // Live streaming tail row is measured directly by Rune.
                return None;
            }
            match entries.get(entry_ix)? {
                ThreadEntry::User(user) => {
                    let expanded = session.expanded_prompts.contains(key.as_str());
                    estimate_user(&user.content, col_w, !expanded)
                }
                ThreadEntry::Assistant(msg) => {
                    if msg.chunks.iter().any(|c| {
                        matches!(
                            c,
                            AssistantChunk::Image { .. } | AssistantChunk::Audio { .. }
                        )
                    }) {
                        return None;
                    }
                    let col_w_tenths = (col_w * 10.0).ceil() as usize;
                    if col_w_tenths == 0 {
                        return None;
                    }
                    let mut total = 0.0f32;
                    for (cix, chunk) in msg.chunks.iter().enumerate() {
                        match chunk {
                            AssistantChunk::Thought { content, .. } => {
                                if session
                                    .entry_view_state
                                    .is_thinking_expanded(scope, entry_ix, cix)
                                {
                                    let inner_tenths =
                                        ((col_w - 16.0).max(80.0) * 10.0).ceil() as usize;
                                    let lines = estimate_plain_lines(content, inner_tenths);
                                    total += 18.0 + (lines as f32) * THOUGHT_LINE_H;
                                } else {
                                    total += 18.0;
                                }
                            }
                            AssistantChunk::Text { content, .. } => {
                                let body: &str = content;
                                if body.is_empty() {
                                    continue;
                                }
                                let mut th = DefaultHasher::new();
                                (
                                    std::ptr::from_ref(thread) as usize,
                                    entry_ix,
                                    cix,
                                    stamp,
                                    col_w_tenths,
                                )
                                    .hash(&mut th);
                                let tag = th.finish().max(1);
                                total += cached_markdown_estimate(tag, body, col_w_tenths)?;
                            }
                            AssistantChunk::Image { .. } | AssistantChunk::Audio { .. } => {
                                return None;
                            }
                        }
                    }
                    finalize_estimate(total)
                }
                _ => None,
            }
        }
    }
}

fn cached_markdown_estimate(tag: u64, body: &str, col_w_tenths: usize) -> Option<f32> {
    let idx = (tag as usize) & (EST_CACHE_SLOTS - 1);
    if let Some(h) =
        EST_CACHE.with_borrow(|slots| slots.get(idx).filter(|e| e.tag == tag).map(|e| e.height))
    {
        return (h >= MIN_ROW_ESTIMATE).then_some(h);
    }
    let est = estimate_markdown(body, col_w_tenths);
    EST_CACHE.with_borrow_mut(|slots| {
        if slots.is_empty() {
            slots.resize(EST_CACHE_SLOTS, EstSlot::default());
        }
        slots[idx] = EstSlot {
            tag,
            height: est.unwrap_or(0.0),
        };
    });
    est
}

#[inline]
fn cap_utf8(s: &str, max_bytes: usize) -> &str {
    let mut end = s.len().min(max_bytes);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[inline]
fn finalize_estimate(h: f32) -> Option<f32> {
    (h.is_finite() && h > 0.0).then(|| h.clamp(MIN_ROW_ESTIMATE, MAX_ESTIMATE))
}

#[inline]
fn wrapped_lines(tenths: usize, width_tenths: usize) -> usize {
    if tenths == 0 || width_tenths == 0 {
        1
    } else {
        1usize.saturating_add(tenths.saturating_sub(1) / width_tenths)
    }
}

#[inline]
fn glyph_min_tenths(c: char, mono: bool) -> usize {
    match c as u32 {
        0x20 => {
            if mono {
                0
            } else {
                25
            }
        }
        0x21..=0x7E if mono => 60,
        0x21..=0x7E => match c {
            'i' | 'l' | 'I' | 'j' | 't' | 'f' | 'r' | '.' | ',' | ':' | ';' | '!' | '|' | '\''
            | '"' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '/' | '\\' | '-' | '^' => 25,
            _ => 50,
        },
        0x3099..=0x309A | 0x0640 => 0,
        0x3040..=0x30FF | 0x3400..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF01..=0xFF60 => {
            100
        }
        0x00C0..=0x024F | 0x0386..=0x03CE | 0x0400..=0x0481 | 0x048A..=0x052F | 0x0660..=0x0669 => {
            if mono {
                50
            } else {
                25
            }
        }
        0x05D0..=0x05EA | 0x0621..=0x064A => 25,
        _ => 0,
    }
}

fn plain_visible_tenths(line: &str) -> usize {
    let (mut tenths, mut prev_space) = (0usize, true);
    for c in line.trim_end().chars() {
        if matches!(c, ' ' | '\t') {
            if !prev_space {
                tenths = tenths.saturating_add(25);
                prev_space = true;
            }
        } else {
            prev_space = false;
            tenths = tenths.saturating_add(glyph_min_tenths(c, false));
        }
    }
    tenths
}

fn estimate_plain_lines(text: &str, width_tenths: usize) -> usize {
    let slice = cap_utf8(text, ESTIMATE_MAX_BYTES).trim_end();
    if slice.is_empty() || width_tenths == 0 {
        return 1;
    }
    let mut lines = 0usize;
    for raw in slice.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        lines = lines.saturating_add(wrapped_lines(plain_visible_tenths(line), width_tenths));
    }
    lines.max(1)
}

pub(crate) fn estimate_user(text: &str, col_w: f32, fold_user: bool) -> Option<f32> {
    let slice = cap_utf8(text, ESTIMATE_MAX_BYTES).trim_end();
    if slice.is_empty() {
        return None;
    }
    let bubble_w = col_w.min(USER_BUBBLE_MAX_W) - 28.0;
    if !bubble_w.is_finite() || bubble_w <= 0.0 {
        return None;
    }
    let bubble_w_tenths = (bubble_w * 10.0).ceil() as usize;
    if bubble_w_tenths == 0 {
        return None;
    }
    let cap = if fold_user {
        USER_FOLDED_CAP
    } else {
        MAX_ESTIMATE
    };
    let mut lines = 0usize;
    for raw in slice.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        lines = lines.saturating_add(wrapped_lines(plain_visible_tenths(line), bubble_w_tenths));
        if (lines as f32) * USER_LINE_H + USER_PAD_Y >= cap {
            return finalize_estimate(cap);
        }
    }
    finalize_estimate(((lines as f32) * USER_LINE_H + USER_PAD_Y).min(cap))
}

enum InlineMode {
    Text { prev_space: bool },
    LinkDest { depth: usize },
    BracketSkip { depth: usize },
    HtmlTag,
}

impl Default for InlineMode {
    fn default() -> Self {
        Self::Text { prev_space: true }
    }
}

fn prose_visible_tenths(line: &str, mode: &mut InlineMode) -> usize {
    let trimmed = line.trim();
    if let InlineMode::Text { prev_space } = mode {
        *prev_space = true;
    }
    let (mut tenths, mut chars) = (0usize, trimmed.char_indices().peekable());
    while let Some((idx, c)) = chars.next() {
        match mode {
            InlineMode::LinkDest { depth } => match c {
                '\\' => {
                    let _ = chars.next();
                }
                '(' => *depth = depth.saturating_add(1),
                ')' => {
                    *depth = depth.saturating_sub(1);
                    if *depth == 0 {
                        *mode = InlineMode::Text { prev_space: false };
                    }
                }
                _ => {}
            },
            InlineMode::BracketSkip { depth } => match c {
                '\\' => {
                    let _ = chars.next();
                }
                '[' => *depth = depth.saturating_add(1),
                ']' => {
                    *depth = depth.saturating_sub(1);
                    if *depth == 0 {
                        *mode = match chars.peek().map(|&(_, n)| n) {
                            Some('(') => {
                                let _ = chars.next();
                                InlineMode::LinkDest { depth: 1 }
                            }
                            Some('[') => {
                                let _ = chars.next();
                                InlineMode::BracketSkip { depth: 1 }
                            }
                            _ => InlineMode::Text { prev_space: false },
                        };
                    }
                }
                _ => {}
            },
            InlineMode::HtmlTag => {
                if c == '>' {
                    *mode = InlineMode::Text { prev_space: false };
                }
            }
            InlineMode::Text { prev_space } => match c {
                '!' | ']' if chars.peek().is_some_and(|&(_, n)| n == '[') => {
                    let _ = chars.next();
                    *mode = InlineMode::BracketSkip { depth: 1 };
                }
                ']' if chars.peek().is_some_and(|&(_, n)| n == '(') => {
                    let _ = chars.next();
                    *mode = InlineMode::LinkDest { depth: 1 };
                }
                '<' if chars.peek().is_some_and(|&(_, n)| {
                    n.is_ascii_alphabetic() || matches!(n, '/' | '!' | '?')
                }) =>
                {
                    *mode = InlineMode::HtmlTag;
                }
                '&' => {
                    let rest = &trimmed[idx + 1..];
                    if let Some(semi) = rest.bytes().take(32).position(|b| b == b';')
                        && semi > 0
                        && rest[..semi]
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'#')
                    {
                        while chars.peek().is_some_and(|&(j, _)| j <= idx + 1 + semi) {
                            let _ = chars.next();
                        }
                    } else {
                        *prev_space = false;
                        tenths = tenths.saturating_add(50);
                    }
                }
                '*' | '_' | '~' | '`' | '\\' | '[' | ']' => {}
                ' ' | '\t' => {
                    if !*prev_space {
                        tenths = tenths.saturating_add(25);
                        *prev_space = true;
                    }
                }
                _ if c.is_ascii_whitespace() => {}
                _ => {
                    *prev_space = false;
                    tenths = tenths.saturating_add(glyph_min_tenths(c, false));
                }
            },
        }
    }
    tenths
}

fn leading_indent(line: &str) -> (usize, usize) {
    let (bytes, mut i, mut indent) = (line.as_bytes(), 0usize, 0usize);
    while let Some(&b) = bytes.get(i) {
        match b {
            b' ' => indent = indent.saturating_add(1),
            b'\t' => indent = indent.saturating_add(4),
            _ => break,
        }
        i += 1;
    }
    (i, indent)
}

enum FenceOpen {
    None,
    Bail,
    Code { marker: u8, len: usize },
}

fn parse_fence_open(line: &str) -> FenceOpen {
    let bytes = line.as_bytes();
    let (mut i, indent) = leading_indent(line);
    let Some(&marker) = bytes.get(i).filter(|&&b| b == b'`' || b == b'~') else {
        return FenceOpen::None;
    };
    let start = i;
    while bytes.get(i) == Some(&marker) {
        i += 1;
    }
    let (len, info) = (i - start, &line[i..]);
    if len < 3 || (marker == b'`' && info.contains('`')) {
        return FenceOpen::None;
    }
    if info.contains(['&', '\\']) {
        return FenceOpen::Bail;
    }
    let lang = info
        .trim_start_matches([' ', '\t'])
        .split([' ', '\t', ',', ';', '{', ':'])
        .next()
        .unwrap_or("");
    if lang.eq_ignore_ascii_case("mermaid")
        || lang.eq_ignore_ascii_case("excalidraw")
        || lang.eq_ignore_ascii_case("math")
        || lang.eq_ignore_ascii_case("latex")
        || lang.eq_ignore_ascii_case("ui")
    {
        return FenceOpen::Bail;
    }
    if indent <= 3 {
        FenceOpen::Code { marker, len }
    } else {
        FenceOpen::None
    }
}

fn is_fence_close(line: &str, marker: u8, open_len: usize) -> bool {
    let bytes = line.as_bytes();
    let mut i = bytes.iter().take(3).take_while(|&&b| b == b' ').count();
    let start = i;
    while bytes.get(i) == Some(&marker) {
        i += 1;
    }
    i - start >= open_len && bytes[i..].iter().all(|&b| b == b' ' || b == b'\t')
}

fn strip_blockquote_max(mut line: &str, max: usize) -> (usize, &str) {
    let mut depth = 0usize;
    while depth < max
        && let Some(rest) = Some(line.trim_start_matches(' '))
            .filter(|t| line.len() - t.len() <= 3)
            .and_then(|t| t.strip_prefix('>'))
    {
        depth = depth.saturating_add(1);
        line = rest.strip_prefix(' ').unwrap_or(rest);
    }
    (depth, line)
}

fn is_unbounded_html_open(trimmed: &str) -> bool {
    let Some(a) = trimmed.strip_prefix('<') else {
        return false;
    };
    if a.starts_with('?')
        || a.starts_with("![")
        || a.strip_prefix('!')
            .and_then(|s| s.as_bytes().first())
            .is_some_and(u8::is_ascii_alphabetic)
    {
        return true;
    }
    let t = a
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/'))
        .next()
        .unwrap_or("");
    t.eq_ignore_ascii_case("style")
        || t.eq_ignore_ascii_case("script")
        || t.eq_ignore_ascii_case("pre")
        || t.eq_ignore_ascii_case("textarea")
}

fn is_thematic_break(trimmed: &str) -> bool {
    let (mut marker, mut count) = (0u8, 0usize);
    for b in trimmed.bytes() {
        match b {
            b' ' | b'\t' => {}
            b'-' | b'*' | b'_' if marker == 0 || marker == b => {
                marker = b;
                count = count.saturating_add(1);
            }
            _ => return false,
        }
    }
    count >= 3
}

fn parse_atx_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    let rest = (1..=6).contains(&hashes).then(|| &trimmed[hashes..])?;
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let body = rest.trim().trim_end_matches('#');
    Some(if body.ends_with([' ', '\t']) || body.is_empty() {
        body.trim_end()
    } else {
        rest.trim()
    })
}

fn parse_list_item(trimmed: &str, can_interrupt_ordered: bool) -> Option<&str> {
    let bytes = trimmed.as_bytes();
    if bytes
        .first()
        .is_some_and(|&b| matches!(b, b'-' | b'*' | b'+'))
        && bytes.get(1).is_some_and(|&b| b == b' ' || b == b'\t')
    {
        let r = trimmed[2..].trim_start_matches([' ', '\t']);
        let r = r
            .strip_prefix("[ ] ")
            .or_else(|| r.strip_prefix("[x] "))
            .or_else(|| r.strip_prefix("[X] "))
            .unwrap_or(r);
        return (!r.is_empty()).then_some(r);
    }
    let d = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&d)
        && bytes.get(d).is_some_and(|&b| b == b'.' || b == b')')
        && bytes.get(d + 1).is_some_and(|&b| b == b' ' || b == b'\t')
        && (can_interrupt_ordered || &trimmed[..d] == "1")
    {
        let r = trimmed[d + 2..].trim_start_matches([' ', '\t']);
        return (!r.is_empty()).then_some(r);
    }
    None
}

fn table_cell_count(trimmed: &str) -> usize {
    if !trimmed.contains('|') || trimmed.contains("\\|") {
        return 0;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    if inner.trim().is_empty() {
        return 0;
    }
    let (mut in_code, mut cells) = (false, 1usize);
    for b in inner.bytes() {
        match b {
            b'`' => in_code = !in_code,
            b'|' if in_code => return 0,
            b'|' => cells = cells.saturating_add(1),
            _ => {}
        }
    }
    cells
}

fn table_separator_cells(trimmed: &str) -> usize {
    if !trimmed.contains('|') {
        return 0;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut count = 0usize;
    for seg in inner.split('|') {
        let s = seg.trim_matches([' ', '\t']);
        let s = s.strip_prefix(':').unwrap_or(s);
        let s = s.strip_suffix(':').unwrap_or(s);
        if s.is_empty() || !s.bytes().all(|b| b == b'-') {
            return 0;
        }
        count = count.saturating_add(1);
    }
    count
}

#[derive(Default)]
struct ProseAcc {
    prev_tenths: usize,
    last_tenths: usize,
    last_table_cells: usize,
    inline: InlineMode,
    in_list: bool,
    quote_depth: usize,
}

impl ProseAcc {
    #[inline]
    fn join(a: usize, b: usize) -> usize {
        if a > 0 && b > 0 {
            a.saturating_add(25).saturating_add(b)
        } else {
            a.saturating_add(b)
        }
    }

    fn flush(self, col_w_tenths: usize) -> usize {
        let total = Self::join(self.prev_tenths, self.last_tenths);
        if total > 0 {
            wrapped_lines(total, col_w_tenths)
        } else {
            0
        }
    }
}

enum ScanMode {
    Idle,
    Prose(ProseAcc),
    Fence {
        marker: u8,
        len: usize,
        quote_depth: usize,
    },
    Table,
    HtmlBlock,
    HtmlComment,
    MathBlock,
}

#[derive(Default)]
struct ScanTotals {
    prose_lines: usize,
    code_lines: usize,
    table_rows: usize,
}

enum ScanEffect {
    Continue,
    Bail,
}

fn flush_mode(mode: &mut ScanMode, totals: &mut ScanTotals, col_w_tenths: usize) {
    if let ScanMode::Prose(acc) = std::mem::replace(mode, ScanMode::Idle) {
        totals.prose_lines = totals.prose_lines.saturating_add(acc.flush(col_w_tenths));
    }
}

fn step_markdown_line(
    mode: &mut ScanMode,
    totals: &mut ScanTotals,
    raw: &str,
    col_w_tenths: usize,
) -> ScanEffect {
    let line = raw.strip_suffix('\r').unwrap_or(raw);
    if let ScanMode::Fence {
        marker,
        len,
        quote_depth: qd,
    } = *mode
    {
        let (depth, body) = strip_blockquote_max(line, qd);
        if depth < qd {
            *mode = ScanMode::Idle;
        } else if is_fence_close(body, marker, len) {
            *mode = ScanMode::Idle;
            return ScanEffect::Continue;
        } else {
            totals.code_lines = totals.code_lines.saturating_add(1);
            return ScanEffect::Continue;
        }
    }
    let (quote_depth, rest) = strip_blockquote_max(line, usize::MAX);
    match mode {
        ScanMode::HtmlComment => {
            if rest.contains("```") || rest.contains("~~~") {
                return ScanEffect::Bail;
            } else if line.contains("-->") {
                *mode = ScanMode::Idle;
            }
            return ScanEffect::Continue;
        }
        ScanMode::MathBlock => {
            if rest.contains("```") || rest.contains("~~~") {
                return ScanEffect::Bail;
            } else if rest.contains("$$") {
                *mode = ScanMode::Idle;
            }
            return ScanEffect::Continue;
        }
        ScanMode::HtmlBlock => {
            if rest.trim().is_empty() {
                *mode = ScanMode::Idle;
            } else if rest.contains("```") || rest.contains("~~~") {
                return ScanEffect::Bail;
            }
            return ScanEffect::Continue;
        }
        ScanMode::Idle | ScanMode::Prose(_) | ScanMode::Table | ScanMode::Fence { .. } => {}
    }
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        flush_mode(mode, totals, col_w_tenths);
        return ScanEffect::Continue;
    }
    let (_, indent) = leading_indent(rest);
    if matches!(mode, ScanMode::Idle) && indent >= 4 {
        return ScanEffect::Bail;
    }
    match parse_fence_open(rest) {
        FenceOpen::Bail => return ScanEffect::Bail,
        FenceOpen::Code { marker, len } => {
            flush_mode(mode, totals, col_w_tenths);
            *mode = ScanMode::Fence {
                marker,
                len,
                quote_depth,
            };
            return ScanEffect::Continue;
        }
        FenceOpen::None => {}
    }
    if indent >= 4
        && matches!(mode, ScanMode::Prose(acc) if acc.in_list)
        && !matches!(parse_fence_open(trimmed), FenceOpen::None)
    {
        return ScanEffect::Bail;
    }
    if let Some(pos) = trimmed.rfind("<!--")
        && !trimmed[pos + 4..].contains("-->")
    {
        flush_mode(mode, totals, col_w_tenths);
        *mode = ScanMode::HtmlComment;
        return ScanEffect::Continue;
    }
    if is_unbounded_html_open(trimmed) {
        return ScanEffect::Bail;
    }
    if trimmed.starts_with('<')
        && trimmed
            .as_bytes()
            .get(1)
            .is_some_and(|&b| b.is_ascii_alphabetic() || matches!(b, b'/' | b'!' | b'?'))
    {
        flush_mode(mode, totals, col_w_tenths);
        *mode = ScanMode::HtmlBlock;
        return ScanEffect::Continue;
    }
    if trimmed == "$" || trimmed.starts_with("\\[") {
        return ScanEffect::Bail;
    }
    if let Some(after) = trimmed.strip_prefix("$$") {
        flush_mode(mode, totals, col_w_tenths);
        if !after.contains("$$") {
            *mode = ScanMode::MathBlock;
        }
        return ScanEffect::Continue;
    }
    if quote_depth == 0
        && indent <= 3
        && let ScanMode::Prose(acc) = mode
        && acc.last_table_cells > 0
        && table_separator_cells(trimmed) == acc.last_table_cells
    {
        if acc.prev_tenths > 0 {
            totals.prose_lines = totals
                .prose_lines
                .saturating_add(wrapped_lines(acc.prev_tenths, col_w_tenths));
        }
        totals.table_rows = totals.table_rows.saturating_add(1);
        *mode = ScanMode::Table;
        return ScanEffect::Continue;
    }
    if is_thematic_break(trimmed)
        || (matches!(mode, ScanMode::Prose(_)) && trimmed.bytes().all(|b| b == b'='))
    {
        flush_mode(mode, totals, col_w_tenths);
        return ScanEffect::Continue;
    }
    if let Some(heading) = parse_atx_heading(trimmed) {
        flush_mode(mode, totals, col_w_tenths);
        let tenths = prose_visible_tenths(heading, &mut InlineMode::default());
        if tenths > 0 {
            totals.prose_lines = totals
                .prose_lines
                .saturating_add(wrapped_lines(tenths, col_w_tenths));
        }
        return ScanEffect::Continue;
    }
    if trimmed.starts_with('[') && !trimmed.starts_with("![") && trimmed.contains("]:") {
        return ScanEffect::Bail;
    }
    if matches!(mode, ScanMode::Table) {
        if quote_depth == 0 && trimmed.contains('|') && parse_list_item(trimmed, true).is_none() {
            if table_separator_cells(trimmed) == 0 {
                totals.table_rows = totals.table_rows.saturating_add(1);
            }
            return ScanEffect::Continue;
        }
        *mode = ScanMode::Idle;
    }
    let can_interrupt_ordered = match mode {
        ScanMode::Prose(acc) => acc.in_list,
        _ => true,
    };
    if let Some(item) = parse_list_item(trimmed, can_interrupt_ordered) {
        if !matches!(parse_fence_open(item), FenceOpen::None) {
            return ScanEffect::Bail;
        }
        flush_mode(mode, totals, col_w_tenths);
        let mut inline = InlineMode::default();
        let last_tenths = prose_visible_tenths(item, &mut inline);
        *mode = ScanMode::Prose(ProseAcc {
            last_tenths,
            inline,
            in_list: true,
            quote_depth,
            ..ProseAcc::default()
        });
        return ScanEffect::Continue;
    }
    if let ScanMode::Prose(acc) = mode
        && quote_depth <= acc.quote_depth
    {
        let tenths = prose_visible_tenths(trimmed, &mut acc.inline);
        acc.prev_tenths = ProseAcc::join(acc.prev_tenths, acc.last_tenths);
        acc.last_tenths = tenths;
        acc.last_table_cells =
            if quote_depth == 0 && indent <= 3 && matches!(acc.inline, InlineMode::Text { .. }) {
                table_cell_count(trimmed)
            } else {
                0
            };
        acc.quote_depth = quote_depth;
        return ScanEffect::Continue;
    }
    flush_mode(mode, totals, col_w_tenths);
    let mut inline = InlineMode::default();
    let last_tenths = prose_visible_tenths(trimmed, &mut inline);
    let last_table_cells =
        if quote_depth == 0 && indent <= 3 && matches!(inline, InlineMode::Text { .. }) {
            table_cell_count(trimmed)
        } else {
            0
        };
    *mode = ScanMode::Prose(ProseAcc {
        last_tenths,
        last_table_cells,
        inline,
        quote_depth,
        ..ProseAcc::default()
    });
    ScanEffect::Continue
}

pub(crate) fn estimate_markdown(body: &str, col_w_tenths: usize) -> Option<f32> {
    let (mut mode, mut totals) = (ScanMode::Idle, ScanTotals::default());
    for raw in cap_utf8(body, ESTIMATE_MAX_BYTES).split('\n') {
        if matches!(
            step_markdown_line(&mut mode, &mut totals, raw, col_w_tenths),
            ScanEffect::Bail
        ) {
            return None;
        }
    }
    flush_mode(&mut mode, &mut totals, col_w_tenths);
    finalize_estimate(
        (totals.prose_lines as f32) * PROSE_LINE_H
            + (totals.code_lines as f32) * CODE_LINE_H
            + (totals.table_rows as f32) * TABLE_ROW_H,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_long_markdown_link_urls_without_overestimating() {
        let long_url = format!("https://example.com/{}", "a".repeat(600));
        let md = format!("Read [docs]({long_url}) here.");
        let est = estimate_markdown(&md, 8000).expect("should estimate single short line");
        assert_eq!(est, PROSE_LINE_H);
    }

    #[test]
    fn bails_on_mermaid_and_excalidraw_fences() {
        assert_eq!(
            estimate_markdown("```mermaid\ngraph TD\nA-->B\n```", 8000),
            None
        );
        assert_eq!(estimate_markdown("```excalidraw\n{}\n```", 8000), None);
    }

    #[test]
    fn counts_prose_code_and_table_rows_conservatively() {
        let md = "# Heading\n\nParagraph line.\n\n```rust\nfn a() {}\nfn b() {}\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |\n";
        let est = estimate_markdown(md, 8000).expect("should estimate mixed markdown");
        // 2 prose lines + 2 code lines + 2 table rows = 6 * 18.0 = 108.0 pt
        assert_eq!(est, 6.0 * PROSE_LINE_H);
    }

    #[test]
    fn caps_folded_user_prompts_and_grows_when_expanded() {
        let long_prompt = (0..30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let folded = estimate_user(&long_prompt, 800.0, true).unwrap();
        let expanded = estimate_user(&long_prompt, 800.0, false).unwrap();
        assert_eq!(folded, USER_FOLDED_CAP);
        assert!(expanded > folded * 2.0);
    }
}
