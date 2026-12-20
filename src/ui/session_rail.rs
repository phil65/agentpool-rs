//! The turn rail: a slim strip on the transcript's right edge that is its scroll bar and an
//! overview of the whole session at once.
//!
//! - One mark per turn (a prompt and everything up to the next one), top to bottom, each as
//!   long as the turn is heavy ([`TurnOutline::weight`], compressed so short turns stay
//!   visible). When turns would come closer than [`MIN_PITCH`], neighbours share a mark, so a
//!   1,000-turn session draws about a hundred marks, never one element per turn.
//! - A mark's colour says what the turn did: quiet for a plain answer, muted for tool work,
//!   accent where it changed files, danger where the turn ended in an error, and the running
//!   turn pulses. A dot beside it flags failed tool calls (danger) or subagents (a ring).
//! - A translucent band covers the turns on screen; dragging it (or anywhere on the rail)
//!   scrubs the transcript, a click jumps to the turn under the pointer.
//! - Hovering opens a card with the turn's prompt, what it did, the files it changed or
//!   deleted, what failed and how long it took.
//! - Alt+Up / Alt+Down step to the previous / next turn ([`on_key`]).

use std::ops::Range;
use std::rc::Rc;

use agentpool_core::thread::outline::{TurnOutline, turns_in_view};
use rune::{Color, Cursor, Drag, El, Key, KeyEvent, LoopSpec, Phase, Tx, col, el, icon, row, text};
use rune_kit::{HoverCard, Kit, Placement, Spinner};
use rune_theme_opencode::icons;

use crate::state::{AppState, PaneTarget};

/// Width of the rail (its hit area); the marks are thinner, at its right.
pub const RAIL_W: f32 = 16.0;
/// Space above and below the rail inside the transcript frame.
pub const RAIL_INSET: f32 = 8.0;
/// Closest two marks may be (a mark and the gap below it). Closer turns share a mark.
const MIN_PITCH: f32 = 6.0;
/// Gap between two marks.
const GAP: f32 = 2.0;
const PILL_W: f32 = 3.0;
const PILL_HOVER_W: f32 = 5.0;
/// Space between a mark and the rail's right edge.
const PILL_RIGHT: f32 = 4.0;
const DOT: f32 = 4.0;
/// Shortest the on-screen band is drawn.
const MIN_BAND: f32 = 10.0;
/// Rail height assumed before the first layout.
const FALLBACK_H: f32 = 600.0;
/// Pointer travel before a press on the rail scrubs instead of clicking.
const DRAG_SLOP: f32 = 3.0;
/// Files listed per kind in the hover card.
const CARD_FILES: usize = 4;
const CARD_W: f32 = 320.0;

/// Where every turn sits on the rail, and which turns share a mark.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RailLayout {
    pub height: f32,
    /// Top of every turn, then the rail's bottom (`turns + 1` values).
    pub edges: Vec<f32>,
    /// First entry of every turn, then the entry count.
    pub entry_edges: Vec<usize>,
    /// The marks drawn, each a run of turns.
    pub marks: Vec<Range<usize>>,
}

/// A turn's share of the rail: its weight, compressed so a long turn takes more room without
/// squeezing the short ones to nothing, and rounded so a streaming turn moves the marks only
/// now and then.
fn units(turn: &TurnOutline) -> f32 {
    let w = (turn.weight * 2.0).round() / 2.0;
    w.max(1.0).powf(0.7)
}

/// Sizes for `units` filling `height`, each at least `min`, in proportion otherwise (water
/// filling). `None` when `min` each doesn't fit.
fn fill_with_min(units: &[f32], height: f32, min: f32) -> Option<Vec<f32>> {
    let n = units.len();
    if n == 0 || n as f32 * min > height {
        return None;
    }
    let mut fixed = vec![false; n];
    loop {
        let free_units: f32 = (0..n).filter(|&i| !fixed[i]).map(|i| units[i]).sum();
        let fixed_n = fixed.iter().filter(|f| **f).count();
        let free_h = height - fixed_n as f32 * min;
        if free_units <= 0.0 {
            return Some(vec![height / n as f32; n]);
        }
        let scale = free_h / free_units;
        let mut changed = false;
        for i in 0..n {
            if !fixed[i] && units[i] * scale < min {
                fixed[i] = true;
                changed = true;
            }
        }
        if !changed {
            return Some(
                (0..n)
                    .map(|i| if fixed[i] { min } else { units[i] * scale })
                    .collect(),
            );
        }
    }
}

impl RailLayout {
    pub fn new(turns: &[TurnOutline], entry_count: usize, height: f32) -> Self {
        let height = height.max(1.0);
        let u: Vec<f32> = turns.iter().map(units).collect();
        let (sizes, bucketed) = match fill_with_min(&u, height, MIN_PITCH) {
            Some(sizes) => (sizes, false),
            None => {
                let total: f32 = u.iter().sum::<f32>().max(1.0);
                (u.iter().map(|x| x * height / total).collect(), true)
            }
        };
        let mut edges = Vec::with_capacity(turns.len() + 1);
        let mut y = 0.0;
        for s in &sizes {
            edges.push(y);
            y += s;
        }
        edges.push(height);

        let marks = if bucketed {
            let mut marks: Vec<Range<usize>> = Vec::new();
            let mut start = 0;
            for i in 0..turns.len() {
                if edges[i + 1] - edges[start] >= MIN_PITCH {
                    marks.push(start..i + 1);
                    start = i + 1;
                }
            }
            if start < turns.len() {
                match marks.last_mut() {
                    Some(last) => last.end = turns.len(),
                    None => marks.push(start..turns.len()),
                }
            }
            marks
        } else {
            (0..turns.len()).map(|i| i..i + 1).collect()
        };

        let mut entry_edges: Vec<usize> = turns.iter().map(|t| t.entries.start).collect();
        entry_edges.push(entry_count.max(turns.last().map_or(0, |t| t.entries.end)));
        Self {
            height,
            edges,
            entry_edges,
            marks,
        }
    }

    fn turns(&self) -> usize {
        self.edges.len() - 1
    }

    /// The turn drawn at `y` (rail points).
    pub fn turn_at(&self, y: f32) -> usize {
        let n = self.turns();
        self.edges[1..n]
            .partition_point(|&bottom| bottom <= y)
            .min(n.saturating_sub(1))
    }

    /// The mark that draws `turn`.
    pub fn mark_of(&self, turn: usize) -> usize {
        self.marks
            .partition_point(|m| m.end <= turn)
            .min(self.marks.len().saturating_sub(1))
    }

    /// Top and bottom of a mark.
    pub fn mark_span(&self, mark: usize) -> (f32, f32) {
        let m = &self.marks[mark];
        (self.edges[m.start], self.edges[m.end])
    }

    /// Where entry `ix` sits on the rail (its turn's span, shared out by entries).
    pub fn y_of_entry(&self, ix: usize) -> f32 {
        let n = self.turns();
        if n == 0 || ix >= self.entry_edges[n] {
            return self.height;
        }
        let t = self.entry_edges[1..n].partition_point(|&s| s <= ix);
        let start = self.entry_edges[t];
        let end = self.entry_edges[t + 1].max(start + 1);
        let frac = (ix.saturating_sub(start)) as f32 / (end - start) as f32;
        self.edges[t] + frac * (self.edges[t + 1] - self.edges[t])
    }

    /// The entry drawn at `y`.
    pub fn entry_at(&self, y: f32) -> usize {
        let t = self.turn_at(y);
        let (start, end) = (self.entry_edges[t], self.entry_edges[t + 1]);
        let span = (self.edges[t + 1] - self.edges[t]).max(f32::EPSILON);
        let frac = ((y - self.edges[t]) / span).clamp(0.0, 1.0);
        let len = end.saturating_sub(start);
        (start + (frac * len as f32) as usize).min(end.saturating_sub(1).max(start))
    }

    /// The band over the entries on screen, `(top, bottom)`, at least [`MIN_BAND`] tall.
    pub fn band(&self, visible: &Range<usize>) -> Option<(f32, f32)> {
        if visible.is_empty() || self.turns() == 0 {
            return None;
        }
        let top = self.y_of_entry(visible.start);
        let bottom = self.y_of_entry(visible.end).max(top);
        let h = (bottom - top).max(MIN_BAND).min(self.height);
        let top = top.min(self.height - h).max(0.0);
        Some((top, top + h))
    }
}

/// What a mark shows.
#[derive(Debug, Clone, Copy, PartialEq)]
struct MarkLook {
    fill: Color,
    pulse: bool,
    /// The dot beside the mark and how strongly it shows (the share of the mark's turns it
    /// stands for).
    dot: Option<(Dot, f32)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Dot {
    Failed,
    Subagent,
}

fn changed_files(t: &TurnOutline) -> bool {
    !t.files_changed.is_empty()
        || !t.files_deleted.is_empty()
        || t.counts.edits + t.counts.deletes + t.counts.moves > 0
}

/// The look of a mark over `turns` (one turn, or the run a shared mark draws). A shared mark
/// is tinted by the share of its turns that did each thing, so a run where one turn of eight
/// failed reads as "something in here", not as a wall of red.
fn look(k: &Kit, turns: &[TurnOutline]) -> MarkLook {
    let quiet = k.alpha(k.c.text_faint, 0.55);
    let work = k.alpha(k.c.text_muted, 0.75);
    let accent = k.c.icon_accent;
    let n = turns.len().max(1) as f32;
    let share = |f: &dyn Fn(&TurnOutline) -> bool| turns.iter().filter(|t| f(t)).count() as f32 / n;
    let changed = share(&changed_files);
    let worked = share(&|t| t.counts.tools > 0 || t.counts.subagents > 0);
    let errored = share(&|t| t.counts.errors > 0);
    let failed = share(&|t| t.counts.failed > 0);
    let subagents = share(&|t| t.counts.subagents > 0);
    let running = turns.iter().any(|t| t.running);
    let base = if changed > 0.0 {
        work.mix(accent, 0.45 + 0.55 * changed)
    } else if worked > 0.0 {
        work
    } else {
        quiet
    };
    let fill = if running {
        accent
    } else if errored > 0.0 {
        base.mix(k.c.danger.icon, 0.55 + 0.45 * errored)
    } else {
        base
    };
    // A shared mark gets a dot only when a good part of its turns earned one: failed tool
    // calls are common (a test run that fails on the way), dots on every mark say nothing.
    let floor = if turns.len() > 1 { 1.0 / 3.0 } else { 0.0 };
    let strength = |share: f32| 0.4 + 0.6 * share;
    let dot = if failed > floor {
        Some((Dot::Failed, strength(failed)))
    } else if subagents > floor {
        Some((Dot::Subagent, strength(subagents)))
    } else {
        None
    };
    MarkLook {
        fill,
        pulse: running,
        dot,
    }
}

fn pill_left(w: f32) -> f32 {
    RAIL_W - PILL_RIGHT - (PILL_W + w) / 2.0
}

/// Whether `next` moves the visible band on the turn rail by at least 1 pt compared to `prev`.
pub(crate) fn band_moved_noticeably(
    session: &crate::state::OpenSessionState,
    turns: &[TurnOutline],
    entry_count: usize,
    prev: &Range<usize>,
    next: &Range<usize>,
) -> bool {
    if turns.is_empty() || entry_count == 0 {
        return false;
    }
    if next.start == 0 && next.end >= entry_count && !session.rail_dragging {
        return false;
    }
    let height = if session.rail_height > 1.0 {
        session.rail_height
    } else {
        FALLBACK_H
    };
    let layout = RailLayout::new(turns, entry_count, height);
    match (layout.band(prev), layout.band(next)) {
        (Some((pt, pb)), Some((nt, nb))) => (pt - nt).abs() >= 1.0 || (pb - nb).abs() >= 1.0,
        (a, b) => a != b,
    }
}

/// The rail, pinned to the right edge of the transcript frame, or `None` when there's nothing
/// to navigate (no turns, or all of the session on screen). The open hover card goes into
/// `layer`.
pub fn render_rail(s: &AppState, target: &PaneTarget, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let session = target.session(s);
    let sub_id = target.effective_subagent_id(s);
    let thread = session.thread_for(sub_id);
    let entry_count = thread.entries().len();
    let turns = session.turn_outline_for(sub_id);
    if turns.is_empty() || entry_count == 0 {
        return None;
    }
    let visible = session.visible_entries.clone();
    let all_on_screen = visible.start == 0 && visible.end >= entry_count;
    if all_on_screen && !session.rail_dragging {
        return None;
    }
    let hover = session.rail_hover.filter(|&t| t < turns.len());
    if hover.is_none() {
        let scroll_key = target.scroll_key(s);
        let rail_key = target.key("session-rail");
        let ver = (
            k.dark,
            scroll_key,
            thread.entries_revision(),
            entry_count,
            &visible,
            session.rail_height.to_bits(),
            session.rail_dragging,
        );
        return Some(rune::memo(rail_key, ver, || {
            let mut discard = Vec::new();
            build_rail(
                s,
                target,
                k,
                &turns,
                entry_count,
                &visible,
                None,
                &mut discard,
            )
        }));
    }
    Some(build_rail(
        s,
        target,
        k,
        &turns,
        entry_count,
        &visible,
        hover,
        layer,
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_rail(
    s: &AppState,
    target: &PaneTarget,
    k: &Kit,
    turns: &[TurnOutline],
    entry_count: usize,
    visible: &Range<usize>,
    hover: Option<usize>,
    layer: &mut Vec<El>,
) -> El {
    let session = target.session(s);
    let height = if session.rail_height > 1.0 {
        session.rail_height
    } else {
        FALLBACK_H
    };
    let layout = Rc::new(RailLayout::new(turns, entry_count, height));
    let band = layout.band(visible);
    let engaged = hover.is_some() || session.rail_dragging;

    let t_layout = target.clone();
    let mut rail = el()
        .key(target.key("session-rail"))
        .pin(None, Some(RAIL_INSET), Some(0.0), Some(RAIL_INSET))
        .w(RAIL_W)
        .cursor(Cursor::Pointer)
        .wheel_scrolls(target.scroll_key(s))
        .on_layout_tx(move |app: &mut AppState, [_, _, _, h]: [f32; 4], tx| {
            let session = t_layout.session_mut(app);
            if (session.rail_height - h).abs() > 0.5 {
                session.rail_height = h;
            } else {
                tx.live_only();
            }
        });

    if let Some((top, bottom)) = band {
        rail = rail.child(
            el().key(target.key("rail-band"))
                .absolute(0.0, top)
                .size(RAIL_W, bottom - top)
                .radius(4.0)
                .fill(k.alpha(k.c.text_base, if engaged { 0.12 } else { 0.07 }))
                .a11y_hidden(),
        );
    }

    rail = rail.child(marks(target, k, turns, &layout));

    if let Some(turn) = hover {
        let (top, bottom) = layout.mark_span(layout.mark_of(turn));
        rail = rail.child(
            el().key(target.key("rail-hover-mark"))
                .absolute(pill_left(PILL_HOVER_W), top + GAP / 2.0)
                .size(PILL_HOVER_W, (bottom - top - GAP).max(2.0))
                .radius(PILL_HOVER_W / 2.0)
                .fill(k.c.text_base)
                .a11y_hidden(),
        );
        // The card hangs off the hovered turn's own place (inside a shared mark, too).
        let (t_top, t_bottom) = (layout.edges[turn], layout.edges[turn + 1]);
        let anchor = el().size(RAIL_W, (t_bottom - t_top).max(1.0));
        let card = HoverCard::new(target.key("rail-hover"))
            .trigger(anchor)
            .open(true)
            .placement(Placement::Left)
            .gutter(6.0)
            .width(CARD_W)
            .label("Turn")
            .child(turn_card(s, target, k, turns, turn))
            .build(k, layer);
        rail = rail.child(el().absolute(0.0, t_top).w(RAIL_W).child(card));
    }

    let (drag_layout, hover_layout) = (layout.clone(), layout);
    let t_move = target.clone();
    let t_hover = target.clone();
    let t_drag = target.clone();
    rail.on_pointer_move_local(move |app: &mut AppState, p, tx| {
        let turn = hover_layout.turn_at(p.y);
        let session = t_move.session_mut(app);
        if session.rail_hover == Some(turn) {
            tx.live_only();
        } else {
            session.rail_hover = Some(turn);
        }
    })
    .on_hover_change(move |app: &mut AppState, inside, tx| {
        let session = t_hover.session_mut(app);
        if inside || session.rail_dragging || session.rail_hover.is_none() {
            tx.live_only();
        } else {
            session.rail_hover = None;
        }
    })
    .on_drag(move |app: &mut AppState, d: &mut Drag, tx| {
        scrub(app, &t_drag, &drag_layout, band, d, tx);
    })
}

/// The marks, one element per mark (and one per dot).
fn marks(target: &PaneTarget, k: &Kit, turns: &[TurnOutline], layout: &RailLayout) -> El {
    // While the agent streams the view runs every token but the marks rarely change (weights
    // are rounded): build them again only when what they draw changes.
    let drawn: Vec<((f32, f32), MarkLook)> = (0..layout.marks.len())
        .map(|ix| {
            (
                layout.mark_span(ix),
                look(k, &turns[layout.marks[ix].clone()]),
            )
        })
        .collect();
    let version = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let bits = |h: &mut std::collections::hash_map::DefaultHasher, v: f32| v.to_bits().hash(h);
        bits(&mut h, layout.height);
        for ((top, bottom), look) in &drawn {
            for v in [
                *top,
                *bottom,
                look.fill.r,
                look.fill.g,
                look.fill.b,
                look.fill.a,
            ] {
                bits(&mut h, v);
            }
            look.pulse.hash(&mut h);
            if let Some((dot, strength)) = look.dot {
                (dot as u8).hash(&mut h);
                bits(&mut h, strength);
            }
        }
        // The dots' colours come from the kit too.
        for c in [k.c.danger.icon, k.c.text_muted] {
            for v in [c.r, c.g, c.b, c.a] {
                bits(&mut h, v);
            }
        }
        h.finish()
    };
    let height = layout.height;
    let marks_key = target.key("rail-marks");
    let t = target.clone();
    rune::memo(marks_key.clone(), version, move || {
        let mut layer = el()
            .key(marks_key)
            .absolute(0.0, 0.0)
            .size(RAIL_W, height)
            .a11y_hidden();
        for (ix, ((top, bottom), look)) in drawn.into_iter().enumerate() {
            let mut pill = el()
                .key(t.key(&format!("rail-mark-{ix}")))
                .absolute(pill_left(PILL_W), top + GAP / 2.0)
                .size(PILL_W, (bottom - top - GAP).max(1.0))
                .radius(PILL_W / 2.0)
                .fill(look.fill);
            if look.pulse {
                pill = pill.looping(LoopSpec::opacity(1.6, 0.0, 0.35, 1.0));
            }
            layer = layer.child(pill);
            if let Some((dot, strength)) = look.dot {
                let y = top + GAP / 2.0 + ((bottom - top - GAP).min(DOT * 2.0) - DOT) / 2.0;
                let d = el()
                    .absolute(pill_left(PILL_W) - 2.0 - DOT, y.max(top))
                    .size(DOT, DOT)
                    .radius(DOT / 2.0);
                layer = layer.child(match dot {
                    Dot::Failed => d.fill(k.alpha(k.c.danger.icon, strength)),
                    Dot::Subagent => d.border(1.0, k.alpha(k.c.text_muted, strength)),
                });
            }
        }
        layer
    })
}

/// A drag on the rail: a press and release without travel jumps to the turn under the
/// pointer; travel scrubs, keeping the band where it was grabbed (or centred on the pointer
/// when the press was off the band).
fn scrub(
    app: &mut AppState,
    target: &PaneTarget,
    layout: &RailLayout,
    band: Option<(f32, f32)>,
    d: &mut Drag,
    tx: &mut Tx,
) {
    let (band_top, band_bottom) = band.unwrap_or((0.0, MIN_BAND));
    let band_h = band_bottom - band_top;
    match d.phase {
        Phase::Down => {
            d.data = if (band_top..=band_bottom).contains(&d.y) {
                d.y - band_top
            } else {
                band_h / 2.0
            };
            let session = target.session_mut(app);
            session.rail_dragging = true;
            session.rail_scrub_entry = None;
            session.rail_hover = Some(layout.turn_at(d.y));
        }
        Phase::Move => {
            let scroll_key = target.scroll_key(app);
            let sub_owned = target.effective_subagent_id(app).map(str::to_string);
            let session = target.session_mut(app);
            if session.rail_scrub_entry.is_none() && d.dy.abs() < DRAG_SLOP {
                tx.live_only();
                return;
            }
            let next_hover = Some(layout.turn_at(d.y.clamp(0.0, layout.height)));
            let hover_changed = session.rail_hover != next_hover;
            session.rail_hover = next_hover;
            let top = (d.y - d.data).clamp(0.0, (layout.height - band_h).max(0.0));
            if top + band_h >= layout.height - 0.5 {
                if session.rail_scrub_entry != Some(usize::MAX) {
                    session.rail_scrub_entry = Some(usize::MAX);
                    session.transcript_far_from_bottom = false;
                    tx.scroll_to_bottom_instant(scroll_key);
                } else if !hover_changed {
                    tx.live_only();
                }
                return;
            }
            let entry = layout.entry_at(top);
            if session.rail_scrub_entry == Some(entry) {
                if !hover_changed {
                    tx.live_only();
                }
                return;
            }
            session.rail_scrub_entry = Some(entry);
            let entries = session.thread_for(sub_owned.as_deref()).entries();
            if let Some(raw_row) = super::timeline::row_key_for_entry(entries, entry) {
                tx.release_stick_bottom(scroll_key);
                tx.scroll_key_to(target.key(&raw_row), 0.0);
            }
        }
        Phase::Up => {
            let session = target.session_mut(app);
            let scrubbed = session.rail_scrub_entry.take().is_some();
            session.rail_dragging = false;
            let inside = (0.0..=d.w).contains(&d.x) && (0.0..=d.h).contains(&d.y);
            if !inside {
                session.rail_hover = None;
            }
            if !d.cancelled() && !scrubbed {
                super::transcript::jump_to_turn_for(app, target, layout.turn_at(d.y), tx);
            }
        }
    }
}

/// Alt+Up / Alt+Down: the previous / next turn, from what is on screen. Alt+Up first goes back
/// to the start of a turn read from its middle; Alt+Down past the last turn goes to the end.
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
    let repeat = match &session.rail_key_jump {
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
        session.rail_key_jump = Some((n - 1, visible));
        tx.scroll_to_bottom(scroll_key);
        return true;
    };
    super::transcript::jump_to_turn_for(app, &target, jump_turn, tx);
    target.session_mut(app).rail_key_jump = Some((jump_turn, visible));
    true
}

// --- The hover card ---------------------------------------------------------------------------

/// Seconds as "45s", "3m 20s", "2h 5m".
fn duration_label(secs: i64) -> String {
    let secs = secs.max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => {
            let (m, s) = (secs / 60, secs % 60);
            if s == 0 {
                format!("{m}m")
            } else {
                format!("{m}m {s}s")
            }
        }
        _ => {
            let (h, m) = (secs / 3600, secs % 3600 / 60);
            if m == 0 {
                format!("{h}h")
            } else {
                format!("{h}h {m}m")
            }
        }
    }
}

/// How long ago, coarsely: "just now", "12m ago", "3h ago", "2d ago".
fn ago_label(secs: i64) -> String {
    match secs.max(0) {
        0..60 => "just now".into(),
        s @ 60..3600 => format!("{}m ago", s / 60),
        s @ 3600..86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// When and how long, if the timestamps can say. A loaded session's turns arrive in one burst
/// when it is replayed, so their times are the replay's: a turn that took under a second
/// (no live turn does) gets no times at all rather than wrong ones.
fn time_label(t: &TurnOutline, now: i64) -> Option<String> {
    let (start, end) = (t.started_at.timestamp(), t.ended_at.timestamp());
    if t.running {
        let elapsed = now - start;
        return Some(if elapsed >= 60 {
            format!("running for {}m", elapsed / 60)
        } else {
            "running".into()
        });
    }
    let took = end - start;
    (took >= 1).then(|| format!("took {} · {}", duration_label(took), ago_label(now - end)))
}

/// `path` relative to `cwd` when inside it, and long paths cut to their last parts.
fn short_path(path: &str, cwd: &std::path::Path) -> String {
    let rel = std::path::Path::new(path)
        .strip_prefix(cwd)
        .map_or_else(|_| path.to_string(), |p| p.display().to_string());
    const MAX: usize = 44;
    if rel.chars().count() <= MAX {
        return rel;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let mut tail = String::new();
    for part in parts.iter().rev() {
        let next = if tail.is_empty() {
            part.to_string()
        } else {
            format!("{part}/{tail}")
        };
        if next.chars().count() > MAX - 2 && !tail.is_empty() {
            break;
        }
        tail = next;
    }
    format!("…/{tail}")
}

fn card_line(glyph: &'static rune::Icon, glyph_color: Color, body: El) -> El {
    row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(icon(glyph, 12.0).color(glyph_color))
        .child(el().min_w(0.0).shrink().child(body))
}

fn file_lines(
    k: &Kit,
    key: &str,
    files: &[String],
    glyph: &'static rune::Icon,
    glyph_color: Color,
    cwd: &std::path::Path,
) -> Vec<El> {
    let mono = rune::TextStyle {
        size: k.ty.small.size,
        line_height: k.ty.small.line_height,
        ..k.ty.mono
    };
    let mut out: Vec<El> = files
        .iter()
        .take(CARD_FILES)
        .enumerate()
        .map(|(ix, f)| {
            card_line(
                glyph,
                glyph_color,
                text(short_path(f, cwd))
                    .key(format!("rail-card-{key}-{ix}"))
                    .font(mono)
                    .color(k.c.text_muted)
                    .truncate(),
            )
        })
        .collect();
    if files.len() > CARD_FILES {
        out.push(
            row().w_full().child(el().w(18.0)).child(
                text(format!("+{} more", files.len() - CARD_FILES))
                    .key(format!("rail-card-{key}-more"))
                    .font(k.ty.small)
                    .color(k.c.text_faint),
            ),
        );
    }
    out
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The hover card's body for turn `ix`.
fn turn_card(s: &AppState, target: &PaneTarget, k: &Kit, turns: &[TurnOutline], ix: usize) -> El {
    let t = &turns[ix];
    let cwd = target.cwd(s);
    let mut header = row()
        .key(target.key("rail-card-header"))
        .w_full()
        .center_y()
        .gap(6.0)
        .child(
            text(format!("Turn {} of {}", ix + 1, turns.len()))
                .font(k.ty.small)
                .color(k.c.text_faint),
        )
        .child(rune::spacer());
    if t.running {
        header = header.child(Spinner::new().size(10.0).build(k));
    }
    if let Some(time) = time_label(t, now_secs()) {
        header = header.child(text(time).key("rail-card-time").font(k.ty.small).color(
            if t.running {
                k.c.text_accent
            } else {
                k.c.text_faint
            },
        ));
    }

    let prompt = if t.prompt.is_empty() {
        text(t.title().to_string()).color(k.c.text_muted)
    } else {
        let lines: Vec<&str> = t
            .prompt_full
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(3)
            .collect();
        text(lines.join("\n")).color(k.c.text_base)
    };
    let mut body = col()
        .key(target.key("rail-card"))
        .w_full()
        .gap(6.0)
        .padding(6.0)
        .child(header)
        .child(
            prompt
                .key("rail-card-prompt")
                // `small_medium` is set for one-line labels; a wrapped prompt needs leading.
                .font(k.ty.small_medium.lh(16.0))
                .wrap()
                .max_lines(3),
        );

    let activity = if t.activity.is_empty() {
        match t.counts.replies {
            0 if t.running => "Working…".to_string(),
            0 => "No reply".to_string(),
            _ => "Answered without tools".to_string(),
        }
    } else {
        t.activity.clone()
    };
    body = body.child(
        text(activity)
            .key("rail-card-activity")
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap(),
    );

    let mut details: Vec<El> = Vec::new();
    details.extend(file_lines(
        k,
        "changed",
        &t.files_changed,
        &icons::PENCIL_LINE,
        k.c.icon_accent,
        &cwd,
    ));
    details.extend(file_lines(
        k,
        "deleted",
        &t.files_deleted,
        &icons::OUTLINE_TRASH,
        k.c.danger.icon,
        &cwd,
    ));
    if t.counts.subagents > 0 && !t.activity.contains("subagent") {
        details.push(card_line(
            &icons::FORK,
            k.c.icon_muted,
            text(format!(
                "Started {}",
                plural(t.counts.subagents, "subagent", "subagents")
            ))
            .font(k.ty.small)
            .color(k.c.text_muted),
        ));
    }
    let mut problems = Vec::new();
    if t.counts.failed > 0 {
        problems.push(format!(
            "{} failed",
            plural(t.counts.failed, "tool call", "tool calls")
        ));
    }
    if t.counts.errors > 0 {
        problems.push(if t.counts.errors == 1 {
            "the turn ended in an error".to_string()
        } else {
            format!("{} errors", t.counts.errors)
        });
    }
    if !problems.is_empty() {
        let mut line = problems.join(", ");
        if let Some(first) = line.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        details.push(
            card_line(
                &icons::CIRCLE_EXCLAMATION,
                k.c.danger.icon,
                text(line).font(k.ty.small).color(k.c.danger.fg).wrap(),
            )
            .key("rail-card-problems"),
        );
    }
    if !details.is_empty() {
        body = body.child(
            col()
                .key("rail-card-details")
                .w_full()
                .gap(3.0)
                .pt(2.0)
                .children(details),
        );
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentpool_core::thread::outline::TurnCounts;

    fn turn(index: usize, entries: Range<usize>, weight: f32) -> TurnOutline {
        TurnOutline {
            index,
            entries,
            prompt: format!("turn {index}"),
            prompt_full: format!("turn {index}"),
            activity: String::new(),
            counts: TurnCounts::default(),
            files_changed: Vec::new(),
            files_deleted: Vec::new(),
            started_at: Default::default(),
            ended_at: Default::default(),
            running: false,
            weight,
        }
    }

    fn turns(weights: &[f32]) -> Vec<TurnOutline> {
        let mut start = 0;
        weights
            .iter()
            .enumerate()
            .map(|(i, &w)| {
                let len = (w as usize).max(1);
                let t = turn(i, start..start + len, w);
                start += len;
                t
            })
            .collect()
    }

    use rune::{Env, Mods, Runtime};

    use crate::{demo, ui};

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

    /// The rail's layout as the view drew it, and the rail's rect in the window.
    fn rail(rt: &Runtime<AppState>) -> (RailLayout, [f32; 4]) {
        let session = rt.state.active_session();
        let (rect, _) = rt.presented("session-rail").expect("rail drawn");
        let layout = RailLayout::new(
            &session.turn_outline(),
            session.viewed_thread().entries().len(),
            session.rail_height,
        );
        (layout, rect)
    }

    /// The window point at the middle of turn `turn` on the rail.
    fn point_of_turn(rt: &Runtime<AppState>, turn: usize) -> (f32, f32) {
        let (layout, [x, y, w, _]) = rail(rt);
        let mid = (layout.edges[turn] + layout.edges[turn + 1]) / 2.0;
        (x + w / 2.0, y + mid)
    }

    fn alt(key: Key) -> KeyEvent {
        KeyEvent {
            key,
            mods: Mods {
                alt: true,
                ..Mods::default()
            },
        }
    }

    #[test]
    fn clicking_a_mark_jumps_to_its_turn() {
        let mut rt = make_runtime(demo::scene_rail_hover);
        rt.update(|s, _| s.active_session_mut().rail_hover = None);
        settle(&mut rt);
        assert!(!rt.state.active_session().visible_turns().contains(&2));
        let (px, py) = point_of_turn(&rt, 2);
        // Pointer events at the mark: `Runtime::click` settles the stick-bottom viewport
        // back to its end in the headless harness.
        rt.pointer_move(px, py);
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        settle(&mut rt);
        let on_screen = rt.state.active_session().visible_turns();
        assert_eq!(on_screen.start, 2, "turn 2 at the top: {on_screen:?}");
        assert!(rt.state.active_session().transcript_far_from_bottom);
        // "Jump to latest" shows, clear of the rail.
        let ([jx, _, jw, _], _) = rt.presented("jump-to-latest").expect("jump button");
        let (_, [rx, ..]) = rail(&rt);
        assert!(
            jx + jw <= rx,
            "button ends at {} before the rail at {rx}",
            jx + jw
        );
    }

    #[test]
    fn hovering_a_mark_opens_its_card_and_leaving_closes_it() {
        let mut rt = make_runtime(demo::scene_rail_hover);
        rt.update(|s, _| s.active_session_mut().rail_hover = None);
        settle(&mut rt);
        assert!(rt.presented("rail-card").is_none());
        let (px, py) = point_of_turn(&rt, 14);
        rt.pointer_move(px, py);
        settle(&mut rt);
        assert_eq!(rt.state.active_session().rail_hover, Some(14));
        assert!(rt.presented("rail-card").is_some());
        assert!(rt.presented("rail-hover-mark").is_some());
        assert!(
            rt.presented("rail-card-changed-more").is_some(),
            "7 files: 4 and +3 more"
        );
        assert!(
            rt.presented("rail-card-problems").is_some(),
            "the failed test run"
        );
        // The card opens beside the rail, to its left.
        let (card, _) = rt.presented("rail-card").unwrap();
        let (_, [rx, ..]) = rail(&rt);
        assert!(
            card[0] + card[2] <= rx,
            "card {card:?} left of the rail at {rx}"
        );

        rt.pointer_move(px - 400.0, py);
        settle(&mut rt);
        assert_eq!(rt.state.active_session().rail_hover, None);
        assert!(rt.presented("rail-card").is_none());
    }

    #[test]
    fn the_band_follows_the_turns_on_screen() {
        let mut rt = make_runtime(demo::scene_rail_hover);
        rt.update(|s, _| s.active_session_mut().rail_hover = None);
        settle(&mut rt);
        let (layout, [_, ry, _, rh]) = rail(&rt);
        let ([_, by, _, bh], _) = rt.presented("rail-band").expect("band drawn");
        assert!(
            (by + bh - (ry + rh)).abs() < 1.0,
            "at the bottom, the band ends there"
        );

        rt.update(|s, tx| crate::ui::transcript::jump_to_turn(s, 3, tx));
        settle(&mut rt);
        let ([_, by, _, _], _) = rt.presented("rail-band").expect("band drawn");
        let top_turn = rt.state.active_session().visible_turns().start;
        assert_eq!(top_turn, 3);
        assert!(
            (by - ry - layout.edges[3]).abs() < 2.0,
            "band top {} at turn 3's mark {}",
            by - ry,
            layout.edges[3]
        );
    }

    #[test]
    fn dragging_the_band_scrubs_the_transcript() {
        let mut rt = make_runtime(demo::scene_rail_hover);
        rt.update(|s, _| s.active_session_mut().rail_hover = None);
        settle(&mut rt);
        let ([bx, by, bw, bh], _) = rt.presented("rail-band").expect("band drawn");
        let (_, [_, ry, _, _]) = rail(&rt);
        let (x, y) = (bx + bw / 2.0, by + bh / 2.0);
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        for step in 1..=10 {
            rt.pointer_move(x, y - (y - ry) * step as f32 / 10.0);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(x, ry);
        settle(&mut rt);
        let session = rt.state.active_session();
        assert_eq!(session.visible_turns().start, 0, "dragged to the top");
        assert!(!session.rail_dragging);
    }

    #[test]
    fn a_thousand_turns_draw_a_bounded_number_of_marks() {
        let mut rt = make_runtime(demo::scene_rail_long);
        settle(&mut rt);
        let (layout, [_, _, _, h]) = rail(&rt);
        assert_eq!(rt.state.active_session().turn_outline().len(), 1001);
        let drawn = (0..1001)
            .take_while(|i| rt.presented(&format!("rail-mark-{i}")).is_some())
            .count();
        assert_eq!(drawn, layout.marks.len());
        assert!(
            drawn <= (h / MIN_PITCH) as usize + 1,
            "{drawn} marks in {h}pt"
        );
        assert!(rt.presented("rail-card").is_some(), "the card of turn 500");
    }

    #[test]
    fn alt_arrows_step_through_turns_also_from_the_composer() {
        let mut rt = make_runtime(demo::scene_rail_hover);
        rt.update(|s, _| s.active_session_mut().rail_hover = None);
        settle(&mut rt);
        let start = rt.state.active_session().visible_turns().start;
        // With the composer focused (the usual case), the key reaches the rail first.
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
        // Plain arrows are not the rail's.
        rt.update(|s, tx| {
            let plain = KeyEvent {
                key: Key::Up,
                mods: Mods::default(),
            };
            assert!(!on_key(s, &plain, tx));
        });
    }

    #[test]
    fn the_rail_hides_when_everything_is_on_screen() {
        // One turn taller than the view: one mark, and the band as a plain scroll bar.
        let mut rt = make_runtime(demo::scene_full);
        settle(&mut rt);
        assert!(rt.presented("rail-mark-0").is_some());
        assert!(rt.presented("rail-mark-1").is_none());
        assert!(rt.presented("rail-band").is_some());
        let mut rt = make_runtime(demo::scene_rail);
        settle(&mut rt);
        assert!(rt.presented("session-rail").is_some());
        // A subagent's own (short) transcript.
        rt.update(|s, _| s.inspect_subagent(Some("sub-audit".into())));
        settle(&mut rt);
        assert!(rt.presented("session-rail").is_none());
    }

    #[test]
    fn few_turns_get_a_mark_each_in_proportion() {
        let ts = turns(&[2.0, 2.0, 40.0, 2.0]);
        let entries = ts.last().unwrap().entries.end;
        let l = RailLayout::new(&ts, entries, 400.0);
        assert_eq!(l.marks.len(), 4);
        let size = |i: usize| l.edges[i + 1] - l.edges[i];
        assert!(size(2) > 2.0 * size(0), "the long turn takes more room");
        assert!((size(0) - size(1)).abs() < 0.01);
        assert!((l.edges[4] - 400.0).abs() < 0.01);
        assert_eq!(l.turn_at(0.0), 0);
        assert_eq!(l.turn_at(399.0), 3);
        assert_eq!(l.turn_at(l.edges[2] + 1.0), 2);
    }

    #[test]
    fn short_turns_keep_a_minimum_size() {
        let mut w = vec![1.0; 20];
        w.push(4000.0);
        let ts = turns(&w);
        let entries = ts.last().unwrap().entries.end;
        let l = RailLayout::new(&ts, entries, 300.0);
        assert_eq!(l.marks.len(), 21);
        for i in 0..20 {
            assert!(l.edges[i + 1] - l.edges[i] >= MIN_PITCH - 0.01);
        }
    }

    #[test]
    fn a_thousand_turns_share_marks() {
        let ts = turns(&vec![5.0; 1000]);
        let entries = ts.last().unwrap().entries.end;
        let l = RailLayout::new(&ts, entries, 700.0);
        assert!(
            l.marks.len() <= (700.0 / MIN_PITCH) as usize + 1,
            "{}",
            l.marks.len()
        );
        assert!(l.marks.len() > 50);
        // Every turn is in exactly one mark, in order.
        assert_eq!(l.marks.first().unwrap().start, 0);
        assert_eq!(l.marks.last().unwrap().end, 1000);
        for pair in l.marks.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
        for i in 0..l.marks.len() {
            let (top, bottom) = l.mark_span(i);
            assert!(bottom - top >= MIN_PITCH - 0.01 || i + 1 == l.marks.len());
        }
        assert_eq!(l.mark_of(0), 0);
        assert_eq!(l.mark_of(999), l.marks.len() - 1);
        let t = l.turn_at(350.0);
        assert!((495..=505).contains(&t), "{t}");
    }

    #[test]
    fn the_band_covers_the_entries_on_screen() {
        let ts = turns(&[10.0, 10.0, 10.0, 10.0]);
        let l = RailLayout::new(&ts, 40, 400.0);
        let (top, bottom) = l.band(&(10..20)).unwrap();
        assert!((top - l.edges[1]).abs() < 0.5, "{top}");
        assert!((bottom - l.edges[2]).abs() < 0.5, "{bottom}");
        let (_, bottom) = l.band(&(35..40)).unwrap();
        assert_eq!(bottom, 400.0);
        assert!(l.band(&(0..0)).is_none());
        // Scrubbing maps back: the band's top is the first entry on screen.
        assert_eq!(l.entry_at(top + 0.1), 10);
        // A tiny view still gets a band you can grab.
        let (t, b) = l.band(&(5..6)).unwrap();
        assert!(b - t >= MIN_BAND);
    }

    #[test]
    fn times_show_only_what_the_timestamps_can_say() {
        assert_eq!(duration_label(45), "45s");
        assert_eq!(duration_label(200), "3m 20s");
        assert_eq!(duration_label(7500), "2h 5m");
        assert_eq!(ago_label(30), "just now");
        assert_eq!(ago_label(3 * 3600 + 5), "3h ago");
        let mut t = turns(&[3.0]).remove(0);
        // Replayed: no times.
        assert_eq!(time_label(&t, t.ended_at.timestamp() + 600), None);
        t.started_at = t.ended_at - std::time::Duration::from_secs(80);
        assert_eq!(
            time_label(&t, t.ended_at.timestamp() + 600).as_deref(),
            Some("took 1m 20s · 10m ago")
        );
    }

    #[test]
    fn long_paths_keep_their_end() {
        let cwd = std::path::Path::new("/workspace/agentpool-rs");
        assert_eq!(
            short_path("/workspace/agentpool-rs/src/ui/mod.rs", cwd),
            "src/ui/mod.rs"
        );
        let long = short_path(
            "/workspace/agentpool-rs/crates/agentpool-core/src/services/agent/client/convert.rs",
            cwd,
        );
        assert!(
            long.starts_with("…/") && long.ends_with("client/convert.rs"),
            "{long}"
        );
        assert!(long.chars().count() <= 44);
    }
}
