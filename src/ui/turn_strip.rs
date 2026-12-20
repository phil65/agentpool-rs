//! The turn strip: a thin bar under the composer with one mark per turn of the viewed thread,
//! left to right, like chapter marks on a video timeline.
//!
//! What a mark says:
//! - **width**: how much the turn holds (its outline weight, damped so short turns stay
//!   clickable);
//! - **height**: how much the agent did (tool calls, log scale), so the strip reads as a small
//!   histogram of activity and plain question/answer turns stay low;
//! - **colour**: what kind of turn it was, quiet unless it matters: grey for talk and tools,
//!   the accent for turns that changed files, info for subagents, danger for a turn that ended
//!   in an error, and a danger cap on a turn with failed tool calls;
//! - the running turn pulses.
//!
//! A soft band marks the turns on screen. Hovering shows a card about the turn under the
//! pointer; pressing jumps to it, and dragging scrubs through the session.
//!
//! The strip is one canvas plus a few overlays, whatever the session's length: turns narrower
//! than a few points share a bucket (one bar summing them up), and the pointer still picks the
//! single turn under it inside the bucket.

use std::ops::Range;
use std::path::Path;
use std::rc::Rc;

use agentpool_core::thread::outline::{TurnOutline, turns_in_view};
use chrono::{DateTime, Utc};
use rune::{
    Color, Cursor, Drag, El, Key, KeyEvent, LoopSpec, Phase, Shape, Tx, canvas_with, col, el, icon,
    row, spacer, text,
};
use rune_kit::{HoverCard, Kit, Placement};
use rune_theme_opencode::icons;

use crate::state::{AppState, PaneTarget};

/// Height of the strip (its hit area).
pub(crate) const STRIP_H: f32 = 12.0;
/// Bars stand on this line.
const BASELINE: f32 = 9.5;
/// Bar heights: a turn without tool calls, and the busiest turns.
const BAR_MIN: f32 = 2.0;
const BAR_MAX: f32 = 8.5;
/// Tool calls at which a bar reaches full height (log scale below).
const BUSY_TOOLS: f32 = 24.0;
/// The narrowest a turn gets (bar and gap) before turns share buckets.
const MIN_PITCH: f32 = 4.0;
/// Gap between bars (wider between wide bars).
fn gap(w: f32) -> f32 {
    if w >= 8.0 { 2.0 } else { 1.0 }
}
/// The on-screen marker: a line under the bars.
const MARKER_Y: f32 = 10.5;
const MARKER_H: f32 = 1.5;
/// Turn widths follow `weight^WEIGHT_DAMPING`, so one huge turn doesn't squeeze the rest.
const WEIGHT_DAMPING: f32 = 0.7;
/// Opacity of the bars of turns off screen.
const DIMMED: f32 = 0.55;
/// Files listed in the hover card before "+N more".
const CARD_FILES: usize = 4;

/// What colour a mark gets, in order of precedence (a bucket takes its strongest turn's).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Tone {
    /// Only prompt and replies.
    Talk,
    /// Tool calls that changed nothing.
    Tools,
    /// Started subagents.
    Subagents,
    /// Changed, moved or deleted files.
    Changes,
    /// The turn ended in an error.
    Error,
}

/// One turn, reduced to what the strip draws.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Mark {
    weight: f32,
    /// Bar height between 0 (no tool calls) and 1 (busy).
    level: f32,
    tone: Tone,
    failed: bool,
    running: bool,
}

impl Mark {
    fn of(turn: &TurnOutline) -> Mark {
        let c = &turn.counts;
        let tone = if c.errors > 0 {
            Tone::Error
        } else if c.edits + c.deletes + c.moves > 0
            || !turn.files_changed.is_empty()
            || !turn.files_deleted.is_empty()
        {
            Tone::Changes
        } else if c.subagents > 0 {
            Tone::Subagents
        } else if c.tools > 0 {
            Tone::Tools
        } else {
            Tone::Talk
        };
        Mark {
            weight: turn.weight.max(1.0),
            level: ((c.tools as f32).ln_1p() / BUSY_TOOLS.ln_1p()).min(1.0),
            tone,
            failed: c.failed > 0,
            running: turn.running,
        }
    }
}

/// A drawn bar: one turn, or a bucket of neighbouring turns.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Seg {
    pub x: f32,
    pub w: f32,
    pub turns: Range<usize>,
    level: f32,
    tone: Tone,
    failed: bool,
    running: bool,
}

impl Seg {
    fn bar_h(&self) -> f32 {
        BAR_MIN + self.level * (BAR_MAX - BAR_MIN)
    }

    fn bar_w(&self) -> f32 {
        (self.w - gap(self.w)).max(1.0)
    }
}

/// Lays the turns out over `width` points: one bar per turn when each gets at least
/// [`MIN_PITCH`], otherwise equal buckets of neighbouring turns (at most `width / MIN_PITCH`).
pub(crate) fn layout(marks: &[Mark], width: f32) -> Vec<Seg> {
    let n = marks.len();
    if n == 0 || width < MIN_PITCH {
        return Vec::new();
    }
    if n as f32 * MIN_PITCH <= width {
        let shares: Vec<f32> = marks
            .iter()
            .map(|m| m.weight.powf(WEIGHT_DAMPING))
            .collect();
        let total: f32 = shares.iter().sum();
        let spare = width - n as f32 * MIN_PITCH;
        let mut x = 0.0;
        return marks
            .iter()
            .zip(&shares)
            .enumerate()
            .map(|(ix, (m, share))| {
                let w = MIN_PITCH + spare * share / total;
                let seg = Seg {
                    x,
                    w,
                    turns: ix..ix + 1,
                    level: m.level,
                    tone: m.tone,
                    failed: m.failed,
                    running: m.running,
                };
                x += w;
                seg
            })
            .collect();
    }
    let buckets = ((width / MIN_PITCH).floor() as usize).clamp(1, n);
    let pitch = width / buckets as f32;
    (0..buckets)
        .map(|b| {
            let turns = b * n / buckets..(b + 1) * n / buckets;
            let group = &marks[turns.clone()];
            Seg {
                x: b as f32 * pitch,
                w: pitch,
                level: group.iter().map(|m| m.level).sum::<f32>() / group.len().max(1) as f32,
                tone: bucket_tone(group),
                failed: group.iter().any(|m| m.failed),
                running: group.iter().any(|m| m.running),
                turns,
            }
        })
        .collect()
}

/// A bucket's colour: an error shows whenever one of its turns ended in one; otherwise the
/// kind most of its turns are (ties go to the more telling kind), so a bucket of four
/// explorations and one edit stays quiet instead of every bucket turning to the accent.
fn bucket_tone(group: &[Mark]) -> Tone {
    if group.iter().any(|m| m.tone == Tone::Error) {
        return Tone::Error;
    }
    let mut counts = [0usize; 4];
    for m in group {
        counts[m.tone as usize] += 1;
    }
    [Tone::Talk, Tone::Tools, Tone::Subagents, Tone::Changes]
        .into_iter()
        .max_by_key(|t| (counts[*t as usize], *t))
        .unwrap_or(Tone::Talk)
}

/// The segment at `x` (clamped to the strip).
fn seg_at(segs: &[Seg], x: f32) -> Option<&Seg> {
    let ix = segs.partition_point(|s| s.x + s.w <= x);
    segs.get(ix.min(segs.len().saturating_sub(1)))
}

/// The turn under `x`: inside a bucket, the one at the pointer's position within it.
pub(crate) fn turn_at(segs: &[Seg], x: f32) -> Option<usize> {
    let seg = seg_at(segs, x)?;
    let len = seg.turns.len();
    if len <= 1 {
        return Some(seg.turns.start);
    }
    let frac = ((x - seg.x) / seg.w).clamp(0.0, 0.999);
    Some(seg.turns.start + (frac * len as f32) as usize)
}

/// The segment holding turn `turn`.
fn seg_of(segs: &[Seg], turn: usize) -> Option<&Seg> {
    let ix = segs.partition_point(|s| s.turns.end <= turn);
    segs.get(ix).filter(|s| s.turns.contains(&turn))
}

/// From the left of the first to the right of the last segment showing `turns`.
pub(crate) fn span_of(segs: &[Seg], turns: &Range<usize>) -> Option<(f32, f32)> {
    if turns.is_empty() {
        return None;
    }
    let first = seg_of(segs, turns.start)?;
    let last = seg_of(segs, turns.end - 1)?;
    Some((first.x, last.bar_w() + last.x))
}

/// The strip's colours, resolved once per view.
struct Palette {
    talk: Color,
    tools: Color,
    subagents: Color,
    changes: Color,
    error: Color,
    running: Color,
}

impl Palette {
    fn new(k: &Kit) -> Palette {
        Palette {
            talk: k.c.border_strong,
            tools: k.c.icon_faint,
            subagents: k.c.info.icon,
            changes: k.c.icon_accent,
            error: k.c.danger.fg,
            running: k.alpha(k.c.icon_accent, 0.35),
        }
    }

    fn of(&self, seg: &Seg) -> Color {
        if seg.running {
            return self.running;
        }
        match seg.tone {
            Tone::Talk => self.talk,
            Tone::Tools => self.tools,
            Tone::Subagents => self.subagents,
            Tone::Changes => self.changes,
            Tone::Error => self.error,
        }
    }
}

/// The bars; those of turns off screen (and not under the pointer) are toned down, so the
/// turns on screen stand out.
fn paint(segs: &[Seg], palette: &Palette, lit: &Range<usize>, hover: Option<usize>) -> Shape {
    let mut shape = Shape::with_capacity(segs.len() * 2);
    for seg in segs {
        let (w, h) = (seg.bar_w(), seg.bar_h());
        let radius = (w / 2.0).min(1.5);
        let on = seg.turns.start < lit.end && lit.start < seg.turns.end
            || hover.is_some_and(|t| seg.turns.contains(&t));
        let tint = |c: Color| {
            if on {
                c
            } else {
                Color {
                    a: c.a * DIMMED,
                    ..c
                }
            }
        };
        shape = shape.rounded_rect([seg.x, BASELINE - h, w, h], radius, tint(palette.of(seg)));
        if seg.failed && seg.tone != Tone::Error {
            let cap = 2.0f32.min(h);
            shape = shape.rounded_rect([seg.x, BASELINE - h, w, cap], radius, tint(palette.error));
        }
    }
    shape
}

/// The strip under the composer, or `None` when the viewed thread has fewer than two turns
/// (one turn has nowhere to navigate to).
pub fn render_turn_strip(
    s: &AppState,
    target: &PaneTarget,
    k: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    let session = target.session(s);
    let sub_id = target.effective_subagent_id(s);
    let turns = session.turn_outline_for(sub_id);
    if turns.len() < 2 {
        return None;
    }
    let hover = session.strip_hover.filter(|t| *t < turns.len());
    let scope = target.scroll_key(s);
    if hover.is_none() {
        let memo_key = format!("turn-strip:{scope}");
        let ver = (
            k.dark,
            &scope,
            session.thread_for(sub_id).entries_revision(),
            turns.len(),
            &session.visible_entries,
            session.strip_width.to_bits(),
        );
        return Some(rune::memo(memo_key, ver, || {
            let mut discard = Vec::new();
            build_turn_strip(s, target, k, &turns, &scope, None, &mut discard)
        }));
    }
    Some(build_turn_strip(s, target, k, &turns, &scope, hover, layer))
}

fn build_turn_strip(
    s: &AppState,
    target: &PaneTarget,
    k: &Kit,
    turns: &[TurnOutline],
    scope: &str,
    hover: Option<usize>,
    layer: &mut Vec<El>,
) -> El {
    let session = target.session(s);
    let marks: Rc<Vec<Mark>> = Rc::new(turns.iter().map(Mark::of).collect());
    let width = session.strip_width;
    let segs = layout(&marks, width);
    // `visible_turns()` would bring the outline up to date a second time.
    let visible = turns_in_view(turns, session.visible_entries.clone());

    let mut strip = el()
        .key(format!("turn-strip:{scope}"))
        .w_full()
        .h(STRIP_H)
        .role("group")
        .label(format!(
            "Session turns: {} turns. Hover for a summary, press to jump.",
            turns.len()
        ))
        .cursor(Cursor::Pointer)
        // Jumping around keeps the caret in the composer.
        .focusable(false)
        .preserve_focus_on_press(true);

    // Turns on screen: a soft band with a line under it, gliding as the transcript scrolls.
    if let Some((x0, x1)) = span_of(&segs, &visible) {
        strip = strip.child(
            el().key(target.key("turn-strip-on-screen"))
                .absolute(x0 - 1.0, 0.0)
                .w(x1 - x0 + 2.0)
                .h(STRIP_H)
                .radius(3.0)
                .fill(k.c.hover)
                .animate_layout()
                .child(
                    el().absolute(1.0, MARKER_Y)
                        .w((x1 - x0).max(1.0))
                        .h(MARKER_H)
                        .radius(MARKER_H / 2.0)
                        .fill(k.c.text_faint),
                ),
        );
    }
    let hovered_seg = hover.and_then(|t| seg_of(&segs, t)).cloned();
    if let Some(seg) = &hovered_seg {
        strip = strip.child(
            el().key(target.key("turn-strip-hovered"))
                .absolute(seg.x - 1.0, 0.0)
                .w(seg.bar_w() + 2.0)
                .h(STRIP_H)
                .radius(3.0)
                .fill(k.c.pressed),
        );
    }

    let palette = Palette::new(k);
    let paint_marks = marks.clone();
    let lit = visible.clone();
    strip = strip.child(
        canvas_with(move |[w, _], _| paint(&layout(&paint_marks, w), &palette, &lit, hover))
            .key(target.key("turn-strip-bars"))
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0)),
    );

    // The running turn breathes.
    if let Some(seg) = segs.iter().rev().find(|s| s.running) {
        let h = seg.bar_h();
        strip = strip.child(
            el().key(target.key("turn-strip-running"))
                .absolute(seg.x, BASELINE - h)
                .w(seg.bar_w())
                .h(h)
                .radius((seg.bar_w() / 2.0).min(1.5))
                .fill(k.c.icon_accent)
                .looping(LoopSpec::opacity(1.6, 0.0, 0.25, 1.0)),
        );
    }

    if let (Some(turn_ix), Some(seg)) = (hover, &hovered_seg) {
        let cwd = target.cwd(s);
        let card = HoverCard::new(target.key("turn-strip-hover"))
            .trigger(el().w(seg.bar_w()).h(STRIP_H))
            .open(true)
            .placement(Placement::Top)
            .gutter(6.0)
            .width(380.0)
            .label("Turn summary")
            .child(card_body(k, &turns[turn_ix], turns.len(), &cwd, Utc::now()))
            .build(k, layer);
        strip = strip.child(
            el().absolute(seg.x, 0.0)
                .w(seg.bar_w())
                .h(STRIP_H)
                .child(card),
        );
    }

    let hover_marks = marks.clone();
    let drag_marks = marks;
    let t_layout = target.clone();
    let t_move = target.clone();
    let t_hover = target.clone();
    let t_drag = target.clone();
    strip
        .on_layout_tx(move |app: &mut AppState, [_, _, w, _], tx| {
            let session = t_layout.session_mut(app);
            if (session.strip_width - w).abs() > 0.5 {
                session.strip_width = w;
            } else {
                tx.live_only();
            }
        })
        .on_pointer_move_local(move |app: &mut AppState, p, tx| {
            let turn = turn_at(&layout(&hover_marks, p.w), p.x);
            let session = t_move.session_mut(app);
            if session.strip_hover != turn {
                session.strip_hover = turn;
            } else {
                tx.live_only();
            }
        })
        .on_hover_change(move |app: &mut AppState, inside, tx| {
            let session = t_hover.session_mut(app);
            if inside || session.strip_hover.is_none() {
                tx.live_only();
            } else {
                session.strip_hover = None;
            }
        })
        .on_drag(move |app: &mut AppState, d: &mut Drag, tx: &mut Tx| {
            if d.phase == Phase::Up {
                tx.live_only();
                return;
            }
            let Some(turn) = turn_at(&layout(&drag_marks, d.w), d.x) else {
                tx.live_only();
                return;
            };
            // A press jumps; a drag jumps again only when it reaches another turn (the turn
            // last jumped to rides along in the gesture's scratch, plus one).
            if d.phase == Phase::Move && d.data == (turn + 1) as f32 {
                tx.live_only();
                return;
            }
            d.data = (turn + 1) as f32;
            t_drag.session_mut(app).strip_hover = Some(turn);
            super::transcript::jump_to_turn_for(app, &t_drag, turn, tx);
        })
}

/// What the hover card says about `turn`.
fn card_body(k: &Kit, turn: &TurnOutline, count: usize, cwd: &Path, now: DateTime<Utc>) -> El {
    let mut head = row()
        .w_full()
        .center_y()
        .gap(6.0)
        .child(
            text(format!("Turn {} of {count}", turn.index + 1))
                .font(k.ty.small)
                .color(k.c.text_faint),
        )
        .child(spacer());
    if turn.running {
        head = head.child(
            text("Running")
                .key("turn-strip-card-running")
                .font(k.ty.small_medium)
                .color(k.c.text_accent),
        );
    }
    if let Some(time) = timing(turn, now) {
        head = head.child(text(time).font(k.ty.small).color(k.c.text_faint));
    }

    let prompt = if turn.prompt_full.trim().is_empty() {
        turn.title().to_string()
    } else {
        turn.prompt_full.trim().to_string()
    };
    let mut body = col()
        .key("turn-strip-card")
        .w_full()
        .padding(8.0)
        .gap(6.0)
        .child(head)
        .child(
            text(prompt)
                // `small_medium` is set for one-line labels; a wrapped prompt needs leading.
                .font(k.ty.small_medium.lh(16.0))
                .color(k.c.text_base)
                .wrap()
                .max_lines(3),
        );

    if !turn.activity.is_empty() {
        body = body.child(
            text(turn.activity.clone())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap(),
        );
    } else if turn.counts.replies > 0 && !turn.running {
        body = body.child(text("Answered").font(k.ty.small).color(k.c.text_faint));
    }

    let files = file_lines(k, turn, cwd);
    if !files.is_empty() {
        body = body.child(col().w_full().gap(2.0).children(files));
    }

    let mut problems = Vec::new();
    if turn.counts.failed > 0 {
        problems.push(if turn.counts.failed == 1 {
            "1 tool call failed".to_string()
        } else {
            format!("{} tool calls failed", turn.counts.failed)
        });
    }
    if turn.counts.errors > 0 {
        problems.push("Ended with an error".to_string());
    }
    if !problems.is_empty() {
        body = body.child(
            row()
                .w_full()
                .center_y()
                .gap(6.0)
                .child(icon(&icons::WARNING, 12.0).color(k.c.danger.fg))
                .child(
                    text(problems.join(" · "))
                        .font(k.ty.small)
                        .color(k.c.danger.fg),
                ),
        );
    }
    body
}

/// Changed files, then deleted ones, a few of each and then "+N more".
fn file_lines(k: &Kit, turn: &TurnOutline, cwd: &Path) -> Vec<El> {
    let mono = rune::TextStyle {
        size: k.ty.small.size,
        line_height: k.ty.small.line_height,
        ..k.ty.mono
    };
    let mut lines = Vec::new();
    let mut add = |paths: &[String], glyph: &'static rune::Icon, color: Color, verb: &str| {
        for path in paths.iter().take(CARD_FILES) {
            lines.push(
                row()
                    .w_full()
                    .center_y()
                    .gap(6.0)
                    .child(icon(glyph, 12.0).color(color))
                    .child(
                        text(short_path(path, cwd))
                            .font(mono)
                            .color(k.c.text_muted)
                            .truncate(),
                    ),
            );
        }
        if paths.len() > CARD_FILES {
            lines.push(
                text(format!("+{} more {verb}", paths.len() - CARD_FILES))
                    .font(k.ty.small)
                    .color(k.c.text_faint)
                    .pl(18.0),
            );
        }
    };
    add(
        &turn.files_changed,
        &icons::EDIT_SMALL_2,
        k.c.icon_muted,
        "changed",
    );
    add(
        &turn.files_deleted,
        &icons::OUTLINE_TRASH,
        k.c.danger.fg,
        "deleted",
    );
    lines
}

/// `path` relative to the session's directory when it is inside it.
fn short_path(path: &str, cwd: &Path) -> String {
    Path::new(path)
        .strip_prefix(cwd)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.to_string())
}

/// "2m 14s · 3 h ago" for a finished turn, the elapsed time for a running one. Nothing for a
/// turn that took under a second: that is a replayed (loaded) turn, whose times are when it was
/// replayed, not when it happened.
fn timing(turn: &TurnOutline, now: DateTime<Utc>) -> Option<String> {
    if turn.running {
        let secs = (now - turn.started_at).num_seconds();
        return (secs >= 1).then(|| duration_label(secs));
    }
    let took = (turn.ended_at - turn.started_at).num_seconds();
    if took < 1 {
        return None;
    }
    let ago = (now - turn.ended_at).num_seconds().max(0);
    Some(format!("{} · {}", duration_label(took), ago_label(ago)))
}

fn duration_label(secs: i64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    }
}

fn ago_label(secs: i64) -> String {
    match secs {
        s if s < 60 => "just now".to_string(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86_400 => format!("{} h ago", s / 3600),
        s => format!("{} d ago", s / 86_400),
    }
}

/// Alt+Up / Alt+Down step to the previous / next turn in the focused pane's transcript.
pub fn on_key(app: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let m = ev.mods;
    if !m.alt || m.cmd || m.ctrl || m.shift || m.logo {
        return false;
    }
    let up = match ev.key {
        Key::Up => true,
        Key::Down => false,
        _ => return false,
    };
    let target = app.focused_pane_target();
    let sub = target.effective_subagent_id(app).map(str::to_string);
    let session = target.session(app);
    let turns = session.turn_outline_for(sub.as_deref());
    let n = turns.len();
    if n == 0 {
        return false;
    }
    let visible = session.visible_entries.clone();
    let repeat = match &session.turn_key_jump {
        Some((t, seen)) if *seen == visible => Some(*t),
        _ => None,
    };
    let current = repeat.unwrap_or_else(|| {
        if visible.is_empty() {
            n - 1
        } else {
            turns_in_view(&turns, visible.clone()).start
        }
    });
    let mid_turn = repeat.is_none() && visible.start > turns[current].entries.start;
    let jump_turn = if up {
        if mid_turn {
            current
        } else {
            current.saturating_sub(1)
        }
    } else if current + 1 < n {
        current + 1
    } else {
        let scroll_key = target.scroll_key(app);
        let session = target.session_mut(app);
        session.transcript_far_from_bottom = false;
        session.turn_key_jump = Some((n - 1, visible));
        tx.scroll_to_bottom(scroll_key);
        return true;
    };
    super::transcript::jump_to_turn_for(app, &target, jump_turn, tx);
    target.session_mut(app).turn_key_jump = Some((jump_turn, visible));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(weight: f32, tools: usize) -> Mark {
        Mark {
            weight,
            level: ((tools as f32).ln_1p() / BUSY_TOOLS.ln_1p()).min(1.0),
            tone: if tools > 0 { Tone::Tools } else { Tone::Talk },
            failed: false,
            running: false,
        }
    }

    #[test]
    fn few_turns_get_a_bar_each_in_proportion_and_fill_the_width() {
        let marks = vec![mark(1.0, 0), mark(20.0, 5), mark(3.0, 1)];
        let segs = layout(&marks, 300.0);
        assert_eq!(segs.len(), 3);
        let end = segs.last().map(|s| s.x + s.w).unwrap();
        assert!((end - 300.0).abs() < 0.01, "fills the width: {end}");
        assert!(segs[1].w > segs[2].w && segs[2].w > segs[0].w);
        assert!(segs.iter().all(|s| s.w >= MIN_PITCH));
        assert!(segs[1].bar_h() > segs[0].bar_h());
        assert_eq!(turn_at(&segs, 0.0), Some(0));
        assert_eq!(turn_at(&segs, 299.0), Some(2));
        assert_eq!(turn_at(&segs, 500.0), Some(2), "clamped");
    }

    #[test]
    fn many_turns_share_buckets_and_the_pointer_still_picks_one_turn() {
        let marks: Vec<Mark> = (0..1000)
            .map(|i| mark(1.0 + (i % 7) as f32, i % 5))
            .collect();
        let segs = layout(&marks, 800.0);
        assert_eq!(segs.len(), 200);
        assert_eq!(segs[0].turns, 0..5);
        assert_eq!(segs.last().unwrap().turns.end, 1000);
        // Every turn is reachable: the pointer walks through each bucket's turns.
        let picked: std::collections::BTreeSet<usize> = (0..8000)
            .filter_map(|i| turn_at(&segs, i as f32 / 10.0))
            .collect();
        assert_eq!(picked.len(), 1000);
        let (x0, x1) = span_of(&segs, &(412..415)).unwrap();
        assert!(x0 <= 412.0 / 1000.0 * 800.0 && x1 >= 414.0 / 1000.0 * 800.0 - 1.0);
    }

    #[test]
    fn times_are_shown_only_when_they_mean_something() {
        let now = Utc::now();
        let mut turn = TurnOutline {
            index: 0,
            entries: 0..2,
            prompt: "Hi".into(),
            prompt_full: "Hi".into(),
            activity: String::new(),
            counts: Default::default(),
            files_changed: Vec::new(),
            files_deleted: Vec::new(),
            started_at: now - chrono::Duration::seconds(3 * 3600 + 134),
            ended_at: now - chrono::Duration::seconds(3 * 3600),
            running: false,
            weight: 2.0,
        };
        assert_eq!(timing(&turn, now).as_deref(), Some("2m 14s · 3 h ago"));
        // A replayed turn: all its entries arrived at once.
        turn.ended_at = turn.started_at;
        assert_eq!(timing(&turn, now), None);
        turn.running = true;
        assert_eq!(timing(&turn, now).as_deref(), Some("3h 2m"));
    }

    #[test]
    fn paths_inside_the_session_directory_are_shortened() {
        let cwd = Path::new("/workspace/app");
        assert_eq!(short_path("/workspace/app/src/a.rs", cwd), "src/a.rs");
        assert_eq!(short_path("README.md", cwd), "README.md");
        assert_eq!(short_path("/etc/hosts", cwd), "/etc/hosts");
    }
}

#[cfg(test)]
mod ui_tests {
    use rune::{Env, Runtime};

    use crate::{demo, state::AppState, ui};

    fn make_runtime(scene: fn(&mut AppState)) -> Runtime<AppState> {
        let mut s = AppState::init();
        scene(&mut s);
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
        rt.frame(0.0);
        rt
    }

    fn settle(rt: &mut Runtime<AppState>) {
        for _ in 0..40 {
            rt.frame(1.0 / 30.0);
        }
    }

    fn strip_key(rt: &Runtime<AppState>) -> String {
        format!(
            "turn-strip:{}",
            rt.state.active_session().transcript_scroll_key()
        )
    }

    /// The window x of the middle of turn `turn` in the strip, and the strip's centre y.
    fn turn_point(rt: &Runtime<AppState>, turn: usize) -> (f32, f32) {
        let ([x, y, w, h], _) = rt.presented(&strip_key(rt)).expect("strip drawn");
        let marks: Vec<super::Mark> = rt
            .state
            .active_session()
            .turn_outline()
            .iter()
            .map(super::Mark::of)
            .collect();
        let segs = super::layout(&marks, w);
        let seg = super::seg_of(&segs, turn).expect("segment of the turn");
        let frac = (turn - seg.turns.start) as f32 + 0.5;
        (
            x + seg.x + seg.w * frac / seg.turns.len() as f32,
            y + h / 2.0,
        )
    }

    fn strip_elements(rt: &Runtime<AppState>) -> usize {
        rt.elements()
            .iter()
            .filter(|e| e.path.contains("turn-strip"))
            .count()
    }

    #[test]
    fn a_single_turn_has_no_strip() {
        let mut rt = make_runtime(demo::scene_full);
        settle(&mut rt);
        assert_eq!(rt.state.active_session().turn_outline().len(), 1);
        assert!(rt.presented(&strip_key(&rt)).is_none());
    }

    #[test]
    fn hovering_a_turn_shows_its_card_and_leaving_hides_it() {
        let mut rt = make_runtime(demo::scene_strip);
        settle(&mut rt);
        let turns = rt.state.active_session().turn_outline();
        let edit = turns
            .iter()
            .position(|t| !t.files_changed.is_empty())
            .expect("a turn that edits");
        let (px, py) = turn_point(&rt, edit);
        rt.pointer_move(px, py);
        settle(&mut rt);
        assert_eq!(rt.state.active_session().strip_hover, Some(edit));
        assert!(rt.presented("turn-strip-hover-card").is_some(), "card open");
        assert!(rt.presented("turn-strip-hovered").is_some());
        // The card stands above the strip, clear of it.
        let ([_, card_y, _, card_h], _) = rt.presented("turn-strip-hover-card").unwrap();
        assert!(card_y + card_h <= py, "card above the strip");

        rt.pointer_move(px, py - 200.0);
        settle(&mut rt);
        assert_eq!(rt.state.active_session().strip_hover, None);
        assert!(rt.presented("turn-strip-hover-card").is_none());
    }

    #[test]
    fn pressing_a_turn_jumps_there_and_the_on_screen_marker_follows() {
        let mut rt = make_runtime(demo::scene_full);
        rt.update(|s, _| demo::seed_strip_session(s, 60));
        settle(&mut rt);
        let count = rt.state.active_session().turn_outline().len();
        assert!(
            rt.state
                .active_session()
                .visible_turns()
                .contains(&(count - 1))
        );
        let ([bottom_x, ..], _) = rt.presented("turn-strip-on-screen").expect("marker");
        // Typing goes on after a jump: the strip takes no focus from the composer.
        let ([cx, cy, cw, _], _) = rt.presented("composer-box").expect("composer");
        rt.pointer_down(cx + cw / 2.0, cy + 20.0);
        rt.pointer_up(cx + cw / 2.0, cy + 20.0);
        settle(&mut rt);
        let focus = rt.presented_focus_key().map(str::to_string);
        assert!(focus.is_some(), "the composer has focus");

        let (px, py) = turn_point(&rt, 10);
        rt.pointer_move(px, py);
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        settle(&mut rt);
        let on_screen = rt.state.active_session().visible_turns();
        assert!(on_screen.contains(&10), "turn 10 on screen: {on_screen:?}");
        assert_eq!(rt.presented_focus_key().map(str::to_string), focus);
        let ([x, _, w, _], _) = rt.presented("turn-strip-on-screen").expect("marker");
        assert!(x < bottom_x, "the marker moved left: {x} < {bottom_x}");
        assert!(
            x <= px && px <= x + w,
            "the marker covers turn 10: {x}..{}",
            x + w
        );
    }

    #[test]
    fn dragging_along_the_strip_scrubs_through_turns() {
        let mut rt = make_runtime(demo::scene_full);
        rt.update(|s, _| demo::seed_strip_session(s, 60));
        settle(&mut rt);
        let (x5, y) = turn_point(&rt, 5);
        let (x30, _) = turn_point(&rt, 30);
        rt.pointer_move(x5, y);
        rt.pointer_down(x5, y);
        for i in 1..=10 {
            rt.pointer_move(x5 + (x30 - x5) * i as f32 / 10.0, y);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(x30, y);
        settle(&mut rt);
        let on_screen = rt.state.active_session().visible_turns();
        assert!(on_screen.contains(&30), "turn 30 on screen: {on_screen:?}");
        assert_eq!(rt.state.active_session().strip_hover, Some(30));
    }

    #[test]
    fn a_thousand_turns_cost_the_same_few_elements_as_a_dozen() {
        let mut few = make_runtime(demo::scene_strip);
        settle(&mut few);
        let mut many = make_runtime(demo::scene_strip_long);
        settle(&mut many);
        assert!(many.state.active_session().turn_outline().len() > 1000);
        let (a, b) = (strip_elements(&few), strip_elements(&many));
        assert!(
            b <= a + 1 && b < 12,
            "{a} elements for 13 turns, {b} for 1001"
        );

        // Hovering inside a bucket names the single turn under the pointer.
        let (px, py) = turn_point(&many, 500);
        many.pointer_move(px, py);
        settle(&mut many);
        assert_eq!(many.state.active_session().strip_hover, Some(500));
        assert!(many.presented("turn-strip-hover-card").is_some());
    }

    #[test]
    fn alt_arrows_step_through_turns_also_from_the_composer() {
        use rune::{Key, KeyEvent};
        let alt = |key| KeyEvent {
            key,
            mods: rune::Mods {
                alt: true,
                ..rune::Mods::default()
            },
        };
        let mut rt = make_runtime(demo::scene_strip);
        settle(&mut rt);
        let start = rt.state.active_session().visible_turns().start;
        // With the composer focused (the usual case), the key reaches turn navigation first.
        rt.update(|s, _| s.active_session_mut().composer.focused = true);
        settle(&mut rt);
        rt.key(alt(Key::Up));
        settle(&mut rt);
        rt.key(alt(Key::Up));
        settle(&mut rt);
        let after_up = rt.state.active_session().visible_turns().start;
        assert!(after_up < start, "{after_up} < {start}");
        assert_eq!(
            rt.state.active_session().composer.text,
            "",
            "no history recall"
        );
        // Without focus, the window's key handler does it.
        rt.update(|s, tx| {
            s.active_session_mut().composer.focused = false;
            assert!(AppState::on_key(s, &alt(Key::Down), tx));
        });
        settle(&mut rt);
        assert_eq!(
            rt.state.active_session().visible_turns().start,
            after_up + 1
        );
        // Plain arrows are not consumed.
        rt.update(|s, tx| {
            let plain = KeyEvent {
                key: Key::Up,
                mods: rune::Mods::default(),
            };
            assert!(!super::on_key(s, &plain, tx));
        });
    }
}
