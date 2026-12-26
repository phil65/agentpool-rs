//! Styled VT100 terminal output rendering (`AnsiLog` / `AnsiLogView`).

use agentpool_core::thread::{TerminalColor, TerminalState};
use rune::{El, Span, el, rich, text};
use rune_kit::{AnsiColor, AnsiPalette, Kit};

use super::TERMINAL_TAIL_LINES;

/// Styled VT100 terminal output resolved through [`AnsiPalette::from_kit`] so 16/256/truecolor
/// ANSI output, bold, dim, italic, underline, and inverse video follow dark/light themes cleanly.
pub(super) fn terminal_block(k: &Kit, key: &str, term: &TerminalState) -> Option<El> {
    let lines = term.buffer.lines();
    let exit_note = term
        .exit_status
        .as_ref()
        .and_then(|e| e.exit_code)
        .filter(|&c| c != 0)
        .map(|c| format!("[exit {c}]"));
    if lines.is_empty() && exit_note.is_none() {
        return None;
    }

    let palette = AnsiPalette::from_kit(k);
    let total = lines.len();
    let skip = total.saturating_sub(TERMINAL_TAIL_LINES);
    let mut buf = String::new();
    let mut spans: Vec<Span> = Vec::new();

    if skip > 0 {
        let note = format!("… {skip} earlier lines not shown\n");
        spans.push(Span::new(0, note.len() - 1).color(k.c.text_faint));
        buf.push_str(&note);
    }

    let resolve_color = |c: TerminalColor| match c {
        TerminalColor::Default => None,
        TerminalColor::Idx(idx) => Some(palette.resolve_index(idx)),
        TerminalColor::Rgb(r, g, b) => Some(palette.resolve(AnsiColor::Rgb(r, g, b))),
    };

    for (lix, line) in lines[skip..].iter().enumerate() {
        if lix > 0 {
            buf.push('\n');
        }
        for seg in &line.spans {
            if seg.text.is_empty() {
                continue;
            }
            let start = buf.len();
            buf.push_str(&seg.text);
            let end = buf.len();
            let st = seg.style;

            let raw_fg = resolve_color(st.fg);
            let raw_bg = resolve_color(st.bg);
            let (mut eff_fg, eff_bg) = if st.inverse {
                (
                    Some(raw_bg.unwrap_or(k.c.bg_deep)),
                    Some(raw_fg.unwrap_or(k.c.text_base)),
                )
            } else {
                (raw_fg, raw_bg)
            };
            if st.dim {
                let base = eff_fg.unwrap_or(k.c.text_base);
                eff_fg = Some(base.alpha(base.a * 0.62));
            }

            let mut span = Span::new(start, end);
            let mut styled = false;
            if let Some(fg) = eff_fg {
                span = span.color(fg);
                styled = true;
            }
            if let Some(bg) = eff_bg {
                span = span.bg(bg, 0.0);
                styled = true;
            }
            if st.bold {
                span = span.weight(600.0);
                styled = true;
            }
            if st.italic {
                span = span.italic();
                styled = true;
            }
            if st.underline {
                span = span.underline(eff_fg.unwrap_or(k.c.text_base));
                styled = true;
            }
            if styled {
                spans.push(span);
            }
        }
    }

    if let Some(note) = exit_note {
        if !buf.is_empty() {
            buf.push('\n');
        }
        let start = buf.len();
        buf.push_str(&note);
        spans.push(Span::new(start, buf.len()).color(k.c.danger.fg));
    }

    if buf.trim().is_empty() {
        return None;
    }

    // Not `by_line`: Rune can panic (`rune-text`, `paragraphs/layout.rs`) when it lays the lines of a
    // resized terminal out again.
    let text_el = if spans.is_empty() {
        text(buf)
            .font(k.ty.mono)
            .color(k.c.text_base)
            .wrap()
            .selectable(true)
    } else {
        rich(buf, spans)
            .font(k.ty.mono)
            .color(k.c.text_base)
            .wrap()
            .selectable(true)
    };

    Some(
        el().key(key.to_string())
            .w_full()
            .px(10.0)
            .py(8.0)
            .radius(k.radius.md)
            .fill(k.c.bg_deep)
            .child(text_el),
    )
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::{AgentEvent, FieldPatch, ToolCallBlock};
    use rune::{Env, Runtime};

    use crate::{demo, state::AppState, ui};

    fn terminal(size: (u16, u16)) -> AgentEvent {
        AgentEvent::TerminalUpdated {
            terminal_id: "term".into(),
            command: FieldPatch::Set("a".into()),
            cwd: FieldPatch::Unchanged,
            output: FieldPatch::Unchanged,
            exit_status: FieldPatch::Unchanged,
            size: FieldPatch::Set(size),
            cancellable: FieldPatch::Unchanged,
        }
    }

    fn tool_call(patch: &str) -> AgentEvent {
        let terminal = ToolCallBlock::Terminal {
            terminal_id: "term".into(),
        };
        let diff = ToolCallBlock::Diff {
            patch: Some(patch.into()),
            changed_files: 1,
        };
        AgentEvent::ToolCallUpdate {
            id: "tool".into(),
            title: FieldPatch::Set("`a`".into()),
            name: None,
            kind: FieldPatch::Set("execute".into()),
            status: FieldPatch::Set("in_progress".into()),
            blocks: FieldPatch::Set(vec![terminal, diff]),
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        }
    }

    #[test]
    fn resized_terminals_are_laid_out_again() {
        let output = || AgentEvent::TerminalOutputChunk {
            terminal_id: "term".into(),
            bytes: "\x1b[99H👨\u{200d}👩\u{200d}👧\u{301}\x1b[ra\x1b[99S\x1b[?1049l0".into(),
        };
        for (cols, rows) in [(88, 52), (51, 50), (25, 21), (99, 50)] {
            let mut s = AppState::init();
            demo::scene_full(&mut s);
            let env = Env {
                system_dark: true,
                scale: 1.0,
            };
            let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
            rt.frame(0.0);
            let mut show = |events: Vec<AgentEvent>| {
                let events = events.into_iter().map(|event| AgentEvent::SessionEvent {
                    session_id: "sess-arch".into(),
                    event: Box::new(event),
                });
                let events = events.collect();
                rt.update(|s, _| s.handle_agent_events_for(1, events));
                rt.frame(1.0 / 30.0);
            };
            let patch = "diff --git \n@@ -1 +1 @@\n-日";
            show(vec![
                tool_call(&patch[..13]),
                terminal((cols, rows)),
                output(),
            ]);
            show(vec![tool_call(patch), terminal((rows, cols)), output()]);
        }
    }
}
