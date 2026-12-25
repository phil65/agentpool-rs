//! GPUI-free, backend-agnostic terminal buffer for ACP v2 agent-owned terminals.
//!
//! Currently backed by `vt100`. All `vt100` types remain strictly private to this
//! module so the VT backend can later be swapped (e.g. to `libghostty-vt`) without
//! touching protocol handling or GPUI rendering.

use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::services::agent::TerminalExitInfo;

/// Default terminal viewport columns when the agent does not specify `TerminalSize`.
pub const DEFAULT_TERMINAL_COLS: u16 = 120;
/// Default terminal viewport rows when the agent does not specify `TerminalSize`.
pub const DEFAULT_TERMINAL_ROWS: u16 = 32;
/// Maximum scrollback lines retained per agent-owned terminal.
const DEFAULT_SCROLLBACK_LINES: usize = 1000;
/// Most columns of a terminal, whatever size the agent reports.
const MAX_TERMINAL_COLS: u16 = 1000;
/// Most cells of the grid, which the VT parser allocates at once (about 32 bytes per cell).
const MAX_TERMINAL_CELLS: u32 = 200_000;

/// The grid for a terminal the agent reports as `cols` x `rows`.
fn grid_size(cols: u16, rows: u16) -> (NonZeroU16, NonZeroU16) {
    let cols = cols.clamp(1, MAX_TERMINAL_COLS);
    let max_rows = MAX_TERMINAL_CELLS / u32::from(cols);
    let rows = rows.clamp(1, u16::try_from(max_rows).unwrap_or(u16::MAX));
    (
        NonZeroU16::new(cols).expect("non-zero cols"),
        NonZeroU16::new(rows).expect("non-zero rows"),
    )
}

/// Backend-agnostic ANSI / RGB terminal color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalColor {
    #[default]
    Default,
    /// Standard 16-color or 256-color palette index.
    Idx(u8),
    /// 24-bit truecolor RGB.
    Rgb(u8, u8, u8),
}

/// Visual attributes for a contiguous run of terminal cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalStyle {
    pub fg: TerminalColor,
    pub bg: TerminalColor,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

/// A styled text run within a single rendered terminal line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSpan {
    pub text: String,
    pub style: TerminalStyle,
}

/// A single rendered line of terminal output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLine {
    pub spans: Vec<TerminalSpan>,
}

impl TerminalLine {
    /// Concatenate all spans in this line into plain unstyled text.
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for span in &self.spans {
            out.push_str(&span.text);
        }
        out
    }
}

struct TerminalBufferInner {
    parser: vt100::Parser,
    /// Cached immutable scrollback rows (`0..sb_len`), appended incrementally as lines scroll
    /// off the top of the active viewport instead of re-scanning up to 1,000 rows per frame.
    scrollback_cache: Vec<TerminalLine>,
    scrollback_valid: bool,
    /// Set whenever a `feed` contains an ESC byte (`0x1b`), prompting a single-row anchor check
    /// against `scrollback_cache[0]` to catch `\x1b[3J` (clear scrollback) or `\x1bc` (RIS).
    check_scrollback_anchor: bool,
    cached_lines: Arc<[TerminalLine]>,
    dirty: bool,
    #[cfg(test)]
    rebuild_count: usize,
    #[cfg(test)]
    extracted_rows: usize,
}

/// Virtual terminal screen buffer isolating the VT parser implementation.
///
/// Feeding bytes only advances the VT parser (`O(chunk)`); styled lines are rebuilt
/// lazily on read (`lines()` / `plain_text()`) and shared via `Arc<[TerminalLine]>`
/// so bursty terminal streams or collapsed tool cards never pay per-chunk full-grid scans.
pub struct TerminalBuffer {
    inner: Mutex<TerminalBufferInner>,
    rows: NonZeroU16,
    cols: NonZeroU16,
    scrollback_capacity: usize,
    last_byte_was_cr: bool,
}

impl std::fmt::Debug for TerminalBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (lines, dirty) = self
            .inner
            .lock()
            .map(|g| (g.cached_lines.len(), g.dirty))
            .unwrap_or((0, false));
        f.debug_struct("TerminalBuffer")
            .field("cols", &self.cols.get())
            .field("rows", &self.rows.get())
            .field("cached_lines", &lines)
            .field("dirty", &dirty)
            .finish()
    }
}

impl Default for TerminalBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_TERMINAL_COLS, DEFAULT_TERMINAL_ROWS)
    }
}

impl TerminalBuffer {
    /// Create a fresh terminal buffer with `(cols, rows)` dimensions. Very large ones are reduced
    /// to 1000 columns and 200,000 cells.
    pub fn new(cols: u16, rows: u16) -> Self {
        let (cols, rows) = grid_size(cols, rows);
        Self {
            inner: Mutex::new(TerminalBufferInner {
                parser: vt100::Parser::new(rows, cols, DEFAULT_SCROLLBACK_LINES),
                scrollback_cache: Vec::new(),
                scrollback_valid: true,
                check_scrollback_anchor: false,
                cached_lines: Arc::from([]),
                dirty: false,
                #[cfg(test)]
                rebuild_count: 0,
                #[cfg(test)]
                extracted_rows: 0,
            }),
            rows,
            cols,
            scrollback_capacity: DEFAULT_SCROLLBACK_LINES,
            last_byte_was_cr: false,
        }
    }

    /// Append raw terminal output bytes (VT/ANSI sequences, `\r` progress bars, UTF-8).
    ///
    /// Does not extract styled lines eagerly; lines are rebuilt lazily on next read.
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // Normalize bare `\n` (from non-PTY piped commands) to `\r\n` while keeping
        // standalone `\r` intact so progress-bar overwrites work as expected.
        let mut saw_esc = false;
        let mut normalized = Vec::with_capacity(bytes.len() + 16);
        for &b in bytes {
            if b == 0x1b {
                saw_esc = true;
            }
            if b == b'\n' && !self.last_byte_was_cr {
                normalized.push(b'\r');
            }
            normalized.push(b);
            self.last_byte_was_cr = b == b'\r';
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.parser.process(&normalized);
        if saw_esc {
            inner.check_scrollback_anchor = true;
        }
        inner.dirty = true;
    }

    /// Replace the entire terminal output with an authoritative snapshot (`TerminalUpdate.output`).
    pub fn replace(&mut self, bytes: &[u8]) {
        self.reset_parser();
        self.feed(bytes);
    }

    /// Clear all terminal output and scrollback.
    pub fn clear(&mut self) {
        self.reset_parser();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.scrollback_cache.clear();
        inner.scrollback_valid = true;
        inner.check_scrollback_anchor = false;
        inner.cached_lines = Arc::from([]);
        inner.dirty = false;
    }

    /// Resize the virtual terminal grid (preserving existing content where supported), within the
    /// limits of [`Self::new`].
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = grid_size(cols, rows);
        if self.cols == cols && self.rows == rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.parser.set_size(rows, cols);
        inner.scrollback_cache.clear();
        inner.scrollback_valid = false;
        inner.dirty = true;
    }

    /// Shared snapshot of rendered styled lines (scrollback + active screen, trailing blank lines trimmed).
    ///
    /// Lazily rebuilds from the VT parser only when bytes or resize occurred since the last read.
    pub fn lines(&self) -> Arc<[TerminalLine]> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.dirty {
            rebuild_lines_inner(&mut inner, self.rows, self.cols);
        }
        Arc::clone(&inner.cached_lines)
    }

    /// Plain unstyled text of all rendered lines (ideal for clipboard copy).
    pub fn plain_text(&self) -> String {
        let lines = self.lines();
        lines
            .iter()
            .map(TerminalLine::plain_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn reset_parser(&mut self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.parser = vt100::Parser::new(self.rows, self.cols, self.scrollback_capacity);
        inner.scrollback_cache.clear();
        inner.scrollback_valid = true;
        inner.check_scrollback_anchor = false;
        inner.dirty = true;
        self.last_byte_was_cr = false;
    }

    #[cfg(test)]
    fn rebuild_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rebuild_count
    }

    #[cfg(test)]
    fn extracted_rows(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extracted_rows
    }
}

fn extract_scrollback_tail(
    screen: &mut vt100::Screen,
    mut remaining: usize,
    rows_usize: usize,
    cols_u16: u16,
    out: &mut Vec<TerminalLine>,
) -> usize {
    let mut count = 0;
    while remaining > 0 {
        screen.set_scrollback(remaining);
        let chunk = remaining.min(rows_usize);
        for r in 0..chunk {
            out.push(extract_row(screen, r as u16, cols_u16));
            count += 1;
        }
        remaining -= chunk;
    }
    screen.set_scrollback(0);
    count
}

fn rebuild_lines_inner(inner: &mut TerminalBufferInner, rows: NonZeroU16, cols: NonZeroU16) {
    let screen = inner.parser.screen_mut();
    let rows_usize = usize::from(rows.get());
    let cols_u16 = cols.get();
    let alt_screen = screen.alternate_screen();
    let sb_len = screen.scrollback_len();
    let sb_cap = screen.scrollback_capacity();
    let mut extracted = 0usize;

    // 1. Update scrollback cache incrementally when lines only appended below capacity.
    let mut can_append = inner.scrollback_valid
        && !alt_screen
        && sb_len < sb_cap
        && sb_len >= inner.scrollback_cache.len();

    if can_append && inner.check_scrollback_anchor && !inner.scrollback_cache.is_empty() {
        screen.set_scrollback(sb_len);
        let oldest = extract_row(screen, 0, cols_u16);
        extracted += 1;
        screen.set_scrollback(0);
        if oldest != inner.scrollback_cache[0] {
            can_append = false;
        }
    }
    inner.check_scrollback_anchor = false;

    if can_append {
        let delta = sb_len - inner.scrollback_cache.len();
        if delta > 0 {
            extracted += extract_scrollback_tail(
                screen,
                delta,
                rows_usize,
                cols_u16,
                &mut inner.scrollback_cache,
            );
        }
    } else {
        inner.scrollback_cache.clear();
        if sb_len > 0 {
            inner.scrollback_cache.reserve(sb_len);
            extracted += extract_scrollback_tail(
                screen,
                sb_len,
                rows_usize,
                cols_u16,
                &mut inner.scrollback_cache,
            );
        }
        inner.scrollback_valid = !alt_screen && sb_len < sb_cap;
    }

    let mut all_lines = Vec::with_capacity(inner.scrollback_cache.len() + rows_usize);
    all_lines.extend(inner.scrollback_cache.iter().cloned());

    // 2. Read active screen rows.
    for r in 0..rows_usize {
        all_lines.push(extract_row(screen, r as u16, cols_u16));
        extracted += 1;
    }

    // 3. Trim trailing empty lines so short outputs stay compact.
    while all_lines.last().is_some_and(|line| line.spans.is_empty()) {
        all_lines.pop();
    }

    inner.cached_lines = Arc::from(all_lines);
    inner.dirty = false;
    #[cfg(test)]
    {
        inner.rebuild_count += 1;
        inner.extracted_rows += extracted;
    }
    #[cfg(not(test))]
    let _ = extracted;
}

fn convert_color(color: vt100::Color) -> TerminalColor {
    match color {
        vt100::Color::Default => TerminalColor::Default,
        vt100::Color::Idx(i) => TerminalColor::Idx(i),
        vt100::Color::Rgb(r, g, b) => TerminalColor::Rgb(r, g, b),
    }
}

fn extract_row(screen: &vt100::Screen, row: u16, cols: u16) -> TerminalLine {
    // Find the rightmost cell that has either text content or a non-default background/inverse.
    let mut last_meaningful_col: Option<u16> = None;
    for col in 0..cols {
        if let Some(cell) = screen.cell(row, col) {
            if cell.is_wide_continuation() {
                continue;
            }
            let has_text = cell.has_contents() && cell.contents() != " ";
            let has_bg = cell.bgcolor() != vt100::Color::Default || cell.inverse();
            if has_text || has_bg {
                last_meaningful_col = Some(col);
            }
        }
    }

    let Some(end_col) = last_meaningful_col else {
        return TerminalLine { spans: Vec::new() };
    };

    let mut spans: Vec<TerminalSpan> = Vec::new();
    for col in 0..=end_col {
        let Some(cell) = screen.cell(row, col) else {
            continue;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        let style = TerminalStyle {
            fg: convert_color(cell.fgcolor()),
            bg: convert_color(cell.bgcolor()),
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        };
        let text = if cell.has_contents() {
            cell.contents()
        } else {
            " "
        };

        if let Some(last) = spans.last_mut()
            && last.style == style
        {
            last.text.push_str(text);
        } else {
            spans.push(TerminalSpan {
                text: text.to_string(),
                style,
            });
        }
    }

    TerminalLine { spans }
}

/// Complete live state for an ACP v2 agent-owned terminal.
#[derive(Debug)]
pub struct TerminalState {
    pub command: Option<String>,
    pub cwd: Option<PathBuf>,
    pub exit_status: Option<TerminalExitInfo>,
    pub size: Option<(u16, u16)>,
    pub cancellable: bool,
    pub buffer: TerminalBuffer,
}

impl Default for TerminalState {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalState {
    pub fn new() -> Self {
        Self {
            command: None,
            cwd: None,
            exit_status: None,
            size: None,
            cancellable: false,
            buffer: TerminalBuffer::default(),
        }
    }

    pub fn is_running(&self) -> bool {
        self.exit_status.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_huge_size_does_not_allocate_a_huge_grid() {
        for (cols, rows) in [
            (2000, 2000),
            (u16::MAX, 1),
            (1, u16::MAX),
            (u16::MAX, u16::MAX),
        ] {
            let mut resized = TerminalBuffer::default();
            resized.resize(cols, rows);
            for mut buf in [TerminalBuffer::new(cols, rows), resized] {
                let cells = usize::from(buf.cols.get()) * usize::from(buf.rows.get());
                assert!(cells <= 200_000, "{cols} x {rows}: {cells} cells");
                buf.feed(b"x\n");
                assert_eq!(buf.plain_text(), "x");
            }
        }
        // Sizes of real terminals stay as they are.
        for (cols, rows) in [(80, 24), (500, 200), (1000, 200), (80, 1000)] {
            let buf = TerminalBuffer::new(cols, rows);
            assert_eq!((buf.cols.get(), buf.rows.get()), (cols, rows));
        }
    }

    #[test]
    fn parses_ansi_colors_styles_and_carriage_return_progress_bars() {
        let mut buf = TerminalBuffer::new(80, 10);
        buf.feed(b"Building...\r\x1b[1;32mDone!\x1b[0m\x1b[K\n");
        buf.feed(b"\x1b[38;2;255;128;0morange\x1b[0m plain\n");

        assert_eq!(buf.lines().len(), 2);
        assert_eq!(buf.lines()[0].plain_text(), "Done!");
        assert_eq!(buf.lines()[0].spans[0].style.fg, TerminalColor::Idx(2));
        assert!(buf.lines()[0].spans[0].style.bold);

        assert_eq!(buf.lines()[1].plain_text(), "orange plain");
        assert_eq!(
            buf.lines()[1].spans[0].style.fg,
            TerminalColor::Rgb(255, 128, 0)
        );
        assert_eq!(buf.lines()[1].spans[1].style.fg, TerminalColor::Default);
    }

    #[test]
    fn preserves_scrollback_and_supports_authoritative_replace_and_clear() {
        let mut buf = TerminalBuffer::new(40, 3);
        for i in 1..=6 {
            buf.feed(format!("line {i}\n").as_bytes());
        }
        assert_eq!(
            buf.plain_text(),
            "line 1\nline 2\nline 3\nline 4\nline 5\nline 6"
        );

        // Authoritative snapshot replaces prior output + scrollback
        buf.replace(b"fresh snapshot\n");
        assert_eq!(buf.plain_text(), "fresh snapshot");

        buf.clear();
        assert!(buf.lines().is_empty());
    }

    #[test]
    fn handles_chunked_crlf_and_resize() {
        let mut buf = TerminalBuffer::new(20, 4);
        buf.feed(b"hello\r");
        buf.feed(b"\nworld");
        assert_eq!(buf.plain_text(), "hello\nworld");

        buf.resize(60, 10);
        assert_eq!(buf.plain_text(), "hello\nworld");
    }

    #[test]
    fn lazily_rebuilds_lines_once_across_many_feeds_and_shares_arc_snapshot() {
        let mut buf = TerminalBuffer::new(80, 10);
        for i in 0..64 {
            buf.feed(format!("chunk {i}\n").as_bytes());
        }
        assert_eq!(
            buf.rebuild_count(),
            0,
            "feed must not eagerly rebuild lines"
        );

        let first = buf.lines();
        assert_eq!(first.len(), 64);
        assert_eq!(buf.rebuild_count(), 1);

        let second = buf.lines();
        assert_eq!(buf.rebuild_count(), 1, "repeated reads must hit cache");
        assert!(Arc::ptr_eq(&first, &second));

        buf.feed(b"chunk 64\n");
        let third = buf.lines();
        assert_eq!(third.len(), 65);
        assert_eq!(buf.rebuild_count(), 2);
    }

    #[test]
    fn incremental_scrollback_avoids_rescanning_history_and_handles_reset() {
        let mut buf = TerminalBuffer::new(40, 4);
        // Push 200 lines one-by-one, reading `lines()` after every single feed.
        // Without incremental scrollback caching this would extract ~20,000+ rows (quadratic);
        // with incremental caching each feed only extracts the 4 active rows + 1 new scrollback row.
        for i in 0..200 {
            buf.feed(format!("row {i}\n").as_bytes());
            let snap = buf.lines();
            assert_eq!(snap.len(), i + 1);
            assert_eq!(snap[0].plain_text(), "row 0");
            assert_eq!(snap[i].plain_text(), format!("row {i}"));
        }
        assert!(
            buf.extracted_rows() < 1_500,
            "expected linear row extraction, got {}",
            buf.extracted_rows()
        );

        // Full terminal reset (`RIS`: ESC c) followed by more lines must invalidate the
        // scrollback cache via the anchor check so stale lines never linger.
        let mut reset_payload = b"\x1bc".to_vec();
        for i in 0..220 {
            reset_payload.extend_from_slice(format!("after {i}\n").as_bytes());
        }
        buf.feed(&reset_payload);
        let after = buf.lines();
        assert_eq!(after.len(), 220);
        assert_eq!(after[0].plain_text(), "after 0");
        assert_eq!(after[219].plain_text(), "after 219");
    }
}
