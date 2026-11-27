//! GPUI-free, backend-agnostic terminal buffer for ACP v2 agent-owned terminals.
//!
//! Currently backed by `vt100`. All `vt100` types remain strictly private to this
//! module so the VT backend can later be swapped (e.g. to `libghostty-vt`) without
//! touching protocol handling or GPUI rendering.

use std::num::NonZeroU16;
use std::path::PathBuf;

use crate::services::agent::TerminalExitInfo;

/// Default terminal viewport columns when the agent does not specify `TerminalSize`.
pub const DEFAULT_TERMINAL_COLS: u16 = 120;
/// Default terminal viewport rows when the agent does not specify `TerminalSize`.
pub const DEFAULT_TERMINAL_ROWS: u16 = 32;
/// Maximum scrollback lines retained per agent-owned terminal.
const DEFAULT_SCROLLBACK_LINES: usize = 1000;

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

/// Virtual terminal screen buffer isolating the VT parser implementation.
pub struct TerminalBuffer {
    parser: vt100::Parser,
    rows: NonZeroU16,
    cols: NonZeroU16,
    scrollback_capacity: usize,
    last_byte_was_cr: bool,
    cached_lines: Vec<TerminalLine>,
}

impl std::fmt::Debug for TerminalBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalBuffer")
            .field("cols", &self.cols.get())
            .field("rows", &self.rows.get())
            .field("lines", &self.cached_lines.len())
            .finish()
    }
}

impl Default for TerminalBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_TERMINAL_COLS, DEFAULT_TERMINAL_ROWS)
    }
}

impl TerminalBuffer {
    /// Create a fresh terminal buffer with `(cols, rows)` dimensions.
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = NonZeroU16::new(cols.max(1)).expect("non-zero cols");
        let rows = NonZeroU16::new(rows.max(1)).expect("non-zero rows");
        Self {
            parser: vt100::Parser::new(rows, cols, DEFAULT_SCROLLBACK_LINES),
            rows,
            cols,
            scrollback_capacity: DEFAULT_SCROLLBACK_LINES,
            last_byte_was_cr: false,
            cached_lines: Vec::new(),
        }
    }

    /// Append raw terminal output bytes (VT/ANSI sequences, `\r` progress bars, UTF-8).
    pub fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // Normalize bare `\n` (from non-PTY piped commands) to `\r\n` while keeping
        // standalone `\r` intact so progress-bar overwrites work as expected.
        let mut normalized = Vec::with_capacity(bytes.len() + 16);
        for &b in bytes {
            if b == b'\n' && !self.last_byte_was_cr {
                normalized.push(b'\r');
            }
            normalized.push(b);
            self.last_byte_was_cr = b == b'\r';
        }
        self.parser.process(&normalized);
        self.rebuild_lines();
    }

    /// Replace the entire terminal output with an authoritative snapshot (`TerminalUpdate.output`).
    pub fn replace(&mut self, bytes: &[u8]) {
        self.reset_parser();
        self.feed(bytes);
    }

    /// Clear all terminal output and scrollback.
    pub fn clear(&mut self) {
        self.reset_parser();
        self.cached_lines.clear();
    }

    /// Resize the virtual terminal grid (preserving existing content where supported).
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = NonZeroU16::new(cols.max(1)).expect("non-zero cols");
        let rows = NonZeroU16::new(rows.max(1)).expect("non-zero rows");
        if self.cols == cols && self.rows == rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.parser.set_size(rows, cols);
        self.rebuild_lines();
    }

    /// Pre-rendered styled lines (scrollback + active screen, trailing blank lines trimmed).
    pub fn lines(&self) -> &[TerminalLine] {
        &self.cached_lines
    }

    /// Plain unstyled text of all rendered lines (ideal for clipboard copy).
    pub fn plain_text(&self) -> String {
        self.cached_lines
            .iter()
            .map(TerminalLine::plain_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn reset_parser(&mut self) {
        self.parser = vt100::Parser::new(self.rows, self.cols, self.scrollback_capacity);
        self.last_byte_was_cr = false;
    }

    fn rebuild_lines(&mut self) {
        let screen = self.parser.screen_mut();
        let rows = usize::from(self.rows.get());
        let cols = self.cols.get();
        let sb_len = screen.scrollback_len();

        let mut all_lines = Vec::with_capacity(sb_len + rows);

        // 1. Read scrollback history in viewport-sized chunks from oldest to newest.
        if sb_len > 0 {
            let mut remaining = sb_len;
            while remaining > 0 {
                screen.set_scrollback(remaining);
                let chunk = remaining.min(rows);
                for r in 0..chunk {
                    all_lines.push(extract_row(screen, r as u16, cols));
                }
                remaining -= chunk;
            }
            screen.set_scrollback(0);
        }

        // 2. Read active screen rows.
        for r in 0..rows {
            all_lines.push(extract_row(screen, r as u16, cols));
        }

        // 3. Trim trailing empty lines so short outputs stay compact.
        while all_lines
            .last()
            .is_some_and(|line| line.spans.is_empty())
        {
            all_lines.pop();
        }

        self.cached_lines = all_lines;
    }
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
}
