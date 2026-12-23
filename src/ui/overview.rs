//! Phase-aware Run Overview for chat sessions.
//!
//! Designed around how long-running agents are actually supervised:
//! - **Top synced telemetry + turn band**: Context % (with compaction drops), Cumulative Cost ($),
//!   or Tokens/Turn plotted directly above 1:1 aligned turn activity bars. Clicking any turn
//!   focuses that run (defaults to Latest).
//! - **While a run is active** (tools / subagents executing before a final answer lands):
//!   the **Live Run Stage** takes hero priority (KPIs, live Waterfall/Graph trace, and recent
//!   tool calls).
//! - **Once the final answer arrives** (or on any completed turn): the **Latest Answer** +
//!   clickable **Changed Files** strip take hero priority, while the run collapses into a sleek
//!   summary card that expands into the full Waterfall or git-style Graph trace on demand.

use std::path::PathBuf;

use agentpool_core::{
    activity::{
        ActivityGraph, ActivityNode, ActivityNodeKind, ActivityStatus, TurnWaterfall,
        format_duration,
    },
    services::agent::{ToolCallBlock, format_tokens},
    settings::ChatViewMode,
    thread::{
        AcpThread, AssistantChunk, ThreadEntry, ToolCallEntry, UsageSample, outline::TurnOutline,
    },
};
use rune::{
    Cursor, Drag, El, LineCap, Path, Phase, ScrollSpec, Shape, Tx, canvas_with, col, el, row,
    spacer, text,
};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, CalloutVariant, ControlSize, IconButton,
    IconButtonVariant, Kit, Markdown, Spinner,
};
use rune_theme_opencode::icons;

use crate::state::{AppState, PaneTarget, TelemetryMetric, TraceViewMode};

use super::activity::{LANE_WIDTH, LEFT_PAD, ROW_HEIGHT, branch_color, build_row_graph_shape};

/// Width of the reading column (matches `timeline/mod.rs`).
const COLUMN_MAX_W: f32 = 900.0;
const PLOT_H: f32 = 56.0;
const TURN_BARS_H: f32 = 22.0;
const PLOT_GAP: f32 = 6.0;
const CANVAS_H: f32 = PLOT_H + PLOT_GAP + TURN_BARS_H;
const PLOT_PAD_X: f32 = 10.0;

/// Compact `[ Overview | Transcript ]` mode toggle + active-turn KPI strip rendered above
/// non-empty chat sessions.
pub fn render_mode_bar(s: &AppState, target: &PaneTarget, k: &Kit) -> Option<El> {
    let session = target.session(s);
    let sub_id = target.effective_subagent_id(s);
    let thread = session.thread_for(sub_id);
    if thread.entries().is_empty() {
        return None;
    }

    let mode = session.view_mode;
    let turns = session.turn_outline_for(sub_id);
    let turn_count = turns.len();
    let selected_ix = effective_turn_index(session.overview_selected_turn, turn_count);
    let selected_turn = turns.get(selected_ix);

    let t_ov = target.clone();
    let t_tr = target.clone();
    let switcher = row()
        .key(target.key("view-mode-switch"))
        .center_y()
        .gap(2.0)
        .padding(2.0)
        .radius(k.radius.md)
        .fill(k.c.bg_deep)
        .border(1.0, k.c.border_muted)
        .child(
            Button::new("Overview")
                .variant(if mode == ChatViewMode::Overview {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::GhostMuted
                })
                .control_size(ControlSize::Small)
                .on_press(move |app: &mut AppState| {
                    t_ov.session_mut(app).view_mode = ChatViewMode::Overview;
                })
                .build(k)
                .key(target.key("view-mode-overview")),
        )
        .child(
            Button::new("Transcript")
                .variant(if mode == ChatViewMode::Transcript {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::GhostMuted
                })
                .control_size(ControlSize::Small)
                .on_press(move |app: &mut AppState| {
                    t_tr.session_mut(app).view_mode = ChatViewMode::Transcript;
                })
                .build(k)
                .key(target.key("view-mode-transcript")),
        );

    let mut bar = row()
        .key(target.key("chat-mode-bar"))
        .w_full()
        .center_y()
        .gap(8.0)
        .px(8.0)
        .py(4.0)
        .child(switcher);

    // Compact run KPIs for the selected/latest turn.
    if let Some(turn) = selected_turn {
        if mode == ChatViewMode::Overview && turn_count > 1 {
            let t_prev = target.clone();
            let t_next = target.clone();
            let can_prev = selected_ix > 0;
            let can_next = selected_ix + 1 < turn_count;
            bar = bar
                .child(
                    IconButton::new(&icons::CHEVRON_LEFT)
                        .variant(IconButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .help("Previous turn")
                        .disabled(!can_prev)
                        .on_press(move |app: &mut AppState| {
                            let s = t_prev.session_mut(app);
                            let next_ix = selected_ix.saturating_sub(1);
                            s.overview_selected_turn = Some(next_ix);
                        })
                        .build(k)
                        .key(target.key("overview-turn-prev")),
                )
                .child(
                    text(format!("Run {} / {}", selected_ix + 1, turn_count))
                        .font(k.ty.small_medium)
                        .color(k.c.text_base),
                )
                .child(
                    IconButton::new(&icons::CHEVRON_RIGHT)
                        .variant(IconButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .help("Next turn")
                        .disabled(!can_next)
                        .on_press(move |app: &mut AppState| {
                            let s = t_next.session_mut(app);
                            let next_ix = selected_ix + 1;
                            s.overview_selected_turn = if next_ix + 1 >= turn_count {
                                None
                            } else {
                                Some(next_ix)
                            };
                        })
                        .build(k)
                        .key(target.key("overview-turn-next")),
                );
            if session.overview_selected_turn.is_some() {
                let t_latest = target.clone();
                bar = bar.child(
                    Button::new("Latest")
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .on_press(move |app: &mut AppState| {
                            t_latest.session_mut(app).overview_selected_turn = None;
                        })
                        .build(k)
                        .key(target.key("overview-turn-latest")),
                );
            }
        }

        let mut kpis = Vec::new();
        if turn.running {
            kpis.push(("Running".to_string(), BadgeVariant::Accent));
        } else if turn.counts.errors > 0 || turn.counts.failed > 0 {
            kpis.push(("Needs attention".to_string(), BadgeVariant::Danger));
        }
        if turn.counts.tools > 0 {
            kpis.push((
                format!(
                    "{} {}",
                    turn.counts.tools,
                    if turn.counts.tools == 1 {
                        "tool"
                    } else {
                        "tools"
                    }
                ),
                BadgeVariant::Neutral,
            ));
        }
        let changed = turn.files_changed.len() + turn.files_deleted.len();
        if changed > 0 {
            kpis.push((
                format!("{changed} {}", if changed == 1 { "file" } else { "files" }),
                BadgeVariant::Accent,
            ));
        }
        if let Some(usage) = thread.usage() {
            if let Some(pct) = usage.percent() {
                let variant = if usage.is_critical() {
                    BadgeVariant::Danger
                } else if usage.is_near_limit() {
                    BadgeVariant::Warning
                } else {
                    BadgeVariant::Neutral
                };
                kpis.push((format!("{pct}% ctx"), variant));
            }
            if let Some(cost) = &usage.cost {
                let sym = if cost.currency.eq_ignore_ascii_case("USD") {
                    "$"
                } else {
                    ""
                };
                kpis.push((format!("{sym}{:.2}", cost.amount), BadgeVariant::Neutral));
            }
        }

        bar = bar.child(spacer());
        let mut kpi_row = row().center_y().gap(6.0);
        for (ix, (label, variant)) in kpis.into_iter().enumerate() {
            kpi_row = kpi_row.child(
                Badge::new(label)
                    .variant(variant)
                    .build(k)
                    .key(target.key(&format!("mode-kpi-{ix}"))),
            );
        }
        bar = bar.child(kpi_row);
    }

    Some(bar)
}

/// Renders the primary phase-aware Run Overview canvas for a session pane.
pub fn render_overview(s: &AppState, target: &PaneTarget, k: &Kit) -> El {
    let session = target.session(s);
    let sub_id = target.effective_subagent_id(s);
    let thread = session.thread_for(sub_id);
    let entries = thread.entries();

    if entries.is_empty() {
        let mut discard = Vec::new();
        return super::timeline::render_transcript(s, target, k, &mut discard);
    }

    let turns = session.turn_outline_for(sub_id);
    if turns.is_empty() {
        let mut discard = Vec::new();
        return super::timeline::render_transcript(s, target, k, &mut discard);
    }

    let selected_ix = effective_turn_index(session.overview_selected_turn, turns.len());
    let turn = &turns[selected_ix];
    let is_latest = selected_ix + 1 == turns.len();
    let is_replaying = thread.is_replaying() && target.connection(s).is_connected();

    let graph = ActivityGraph::from_thread_range(thread, turn.entries.clone());
    let waterfall = TurnWaterfall::from_graph(&graph);

    let analysis = analyze_turn(entries, turn);
    let is_live_working = is_latest
        && turn.running
        && (analysis.has_active_tool
            || analysis.final_answer_entry.is_none()
            || (turn.counts.tools > 0 && analysis.final_answer_before_last_tool));

    let mut column = col()
        .key(target.key("overview-column"))
        .w_full()
        .max_w(COLUMN_MAX_W)
        .px(16.0)
        .pt(6.0)
        .pb(20.0)
        .gap(14.0);

    // 1. Top synced Telemetry Line Plot + aligned Turn Strip.
    column = column.child(render_telemetry_band(
        s,
        target,
        thread,
        &turns,
        selected_ix,
        k,
    ));

    // 2. Phase-aware Turn Hero.
    if is_live_working {
        column = column.child(render_live_run_stage(
            s, target, entries, turn, &analysis, &graph, &waterfall, k,
        ));
    } else {
        column = column.child(render_completed_turn_hero(
            s, target, entries, turn, &analysis, &graph, &waterfall, k,
        ));
    }

    if is_replaying {
        column = column.child(
            row()
                .key(target.key("transcript-replaying"))
                .w_full()
                .center_y()
                .gap(8.0)
                .child(Spinner::new().size(12.0).color(k.c.text_accent).build(k))
                .child(
                    text(format!("Loading conversation… ({} items)", entries.len()))
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                ),
        );
    }

    let scroll_key = target.key("overview-scroll");
    col()
        .key(scroll_key)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_center()
        .scroll(ScrollSpec::default())
        .child(column)
}

fn effective_turn_index(selected: Option<usize>, turn_count: usize) -> usize {
    if turn_count == 0 {
        return 0;
    }
    match selected {
        Some(ix) if ix < turn_count => ix,
        _ => turn_count - 1,
    }
}

struct TurnAnalysis<'a> {
    final_answer_entry: Option<(usize, &'a agentpool_core::thread::AssistantMessage)>,
    final_answer_before_last_tool: bool,
    has_active_tool: bool,
    recent_tools: Vec<(usize, &'a ToolCallEntry)>,
    turn_errors: Vec<String>,
    /// File path -> `(title, unified_patch)` for diffs generated in this turn.
    file_diffs: Vec<(String, String, String)>,
}

fn analyze_turn<'a>(entries: &'a [ThreadEntry], turn: &TurnOutline) -> TurnAnalysis<'a> {
    let mut final_answer_entry: Option<(usize, &'a agentpool_core::thread::AssistantMessage)> =
        None;
    let mut last_tool_ix: Option<usize> = None;
    let mut has_active_tool = false;
    let mut tools: Vec<(usize, &'a ToolCallEntry)> = Vec::new();
    let mut turn_errors: Vec<String> = Vec::new();
    let mut file_diffs: Vec<(String, String, String)> = Vec::new();

    for ix in turn.entries.clone() {
        let Some(entry) = entries.get(ix) else {
            continue;
        };
        match entry {
            ThreadEntry::Assistant(msg) => {
                let has_visible_text = msg.chunks.iter().any(|c| match c {
                    AssistantChunk::Text { content, .. } => !content.as_arc_str().trim().is_empty(),
                    AssistantChunk::Image { .. } | AssistantChunk::Audio { .. } => true,
                    AssistantChunk::Thought { .. } => false,
                });
                if has_visible_text {
                    final_answer_entry = Some((ix, msg));
                }
            }
            ThreadEntry::ToolCall(tc) => {
                last_tool_ix = Some(ix);
                if matches!(tc.status.as_str(), "pending" | "in_progress" | "running") {
                    has_active_tool = true;
                }
                for block in &tc.blocks {
                    if let ToolCallBlock::Diff {
                        patch: Some(patch), ..
                    } = block
                    {
                        let path = tc
                            .locations
                            .first()
                            .map(|l| l.path.display().to_string())
                            .unwrap_or_else(|| tc.title.clone());
                        let title = format!("Diff · {path}");
                        file_diffs.push((path, title, patch.clone()));
                    }
                }
                tools.push((ix, tc));
            }
            ThreadEntry::Error(err) => {
                let msg = err.content.as_arc_str().trim().to_string();
                if !msg.is_empty() {
                    turn_errors.push(msg);
                }
            }
            _ => {}
        }
    }

    let final_answer_before_last_tool = match (final_answer_entry, last_tool_ix) {
        (Some((ans_ix, _)), Some(tool_ix)) => ans_ix < tool_ix,
        _ => false,
    };

    let recent_tools = if tools.len() > 4 {
        tools.split_off(tools.len() - 4)
    } else {
        tools
    };

    TurnAnalysis {
        final_answer_entry,
        final_answer_before_last_tool,
        has_active_tool,
        recent_tools,
        turn_errors,
        file_diffs,
    }
}

// -----------------------------------------------------------------------------
// 1. Synced Telemetry Line Plot + Aligned Turn Strip
// -----------------------------------------------------------------------------

#[derive(Clone)]
struct PlotSeries {
    values: Vec<f32>,
    max_val: f32,
    compactions: Vec<bool>,
    has_real_metric: bool,
    headline: String,
    accent: rune::Color,
}

fn build_plot_series(
    thread: &AcpThread,
    turns: &[TurnOutline],
    metric: TelemetryMetric,
    focus_ix: usize,
    k: &Kit,
) -> PlotSeries {
    let n = turns.len().max(1);
    let history = thread.usage_history();

    let mut compactions = vec![false; n];
    for sample in history {
        if sample.is_compaction && sample.turn_ix < n {
            compactions[sample.turn_ix] = true;
        }
    }
    for (ix, turn) in turns.iter().enumerate() {
        if turn
            .entries
            .clone()
            .any(|eix| matches!(thread.entries().get(eix), Some(ThreadEntry::Compaction(_))))
        {
            compactions[ix] = true;
        }
    }

    let sample_for_turn = |turn_ix: usize| -> Option<&UsageSample> {
        history
            .iter()
            .rev()
            .find(|s| s.turn_ix == turn_ix && !s.is_compaction)
            .or_else(|| history.iter().rev().find(|s| s.turn_ix == turn_ix))
    };

    match metric {
        TelemetryMetric::Context => {
            let mut vals: Vec<Option<f32>> = vec![None; n];
            for (ix, slot) in vals.iter_mut().enumerate() {
                if let Some(s) = sample_for_turn(ix) {
                    *slot = s.context_percent();
                }
            }
            if vals.iter().all(Option::is_none)
                && let Some(pct) = thread.usage().and_then(|u| u.percent())
            {
                vals[n - 1] = Some(pct as f32);
            }
            if vals.iter().any(Option::is_some) {
                let values = forward_fill_series(&vals);
                let focus_pct = values.get(focus_ix).copied().unwrap_or(0.0);
                let headline = if let Some(u) = thread.usage() {
                    if u.size > 0 && focus_ix + 1 == n {
                        format!(
                            "Context · {:.0}% ({} / {})",
                            focus_pct,
                            format_tokens(u.used),
                            format_tokens(u.size)
                        )
                    } else {
                        format!("Context · {:.0}% at run {}", focus_pct, focus_ix + 1)
                    }
                } else {
                    format!("Context · {:.0}%", focus_pct)
                };
                return PlotSeries {
                    values,
                    max_val: 100.0,
                    compactions,
                    has_real_metric: true,
                    headline,
                    accent: k.c.text_accent,
                };
            }
        }
        TelemetryMetric::Cost => {
            let mut vals: Vec<Option<f32>> = vec![None; n];
            let mut currency = "USD".to_string();
            for (ix, slot) in vals.iter_mut().enumerate() {
                if let Some(s) = sample_for_turn(ix)
                    && let Some(amount) = s.cost_amount
                {
                    *slot = Some(amount.max(0.0) as f32);
                    if let Some(cur) = &s.cost_currency {
                        currency = cur.clone();
                    }
                }
            }
            if vals.iter().all(Option::is_none)
                && let Some(cost) = thread.usage().and_then(|u| u.cost.as_ref())
            {
                vals[n - 1] = Some(cost.amount.max(0.0) as f32);
                currency = cost.currency.clone();
            }
            if vals.iter().any(Option::is_some) {
                let values = forward_fill_series(&vals);
                let max_val = values.iter().copied().fold(0.01_f32, f32::max).max(0.01);
                let focus_cost = values.get(focus_ix).copied().unwrap_or(0.0);
                let sym = if currency.eq_ignore_ascii_case("USD") {
                    "$"
                } else {
                    ""
                };
                return PlotSeries {
                    values,
                    max_val: max_val * 1.12,
                    compactions,
                    has_real_metric: true,
                    headline: format!("Cumulative Cost · {sym}{focus_cost:.3}"),
                    accent: k.c.success.fg,
                };
            }
        }
        TelemetryMetric::Tokens => {
            let mut vals: Vec<f32> = vec![0.0; n];
            let mut any = false;
            for (ix, slot) in vals.iter_mut().enumerate() {
                // A compaction splits a turn into several samples, each with its own tokens.
                for toks in history
                    .iter()
                    .filter(|s| s.turn_ix == ix)
                    .filter_map(|s| s.turn_tokens)
                {
                    *slot += toks as f32;
                    any = true;
                }
            }
            if !any && let Some(last) = thread.last_turn_tokens() {
                vals[n - 1] = last.total_tokens as f32;
                any = true;
            }
            if any {
                let max_val = vals.iter().copied().fold(1.0_f32, f32::max);
                let focus_toks = vals.get(focus_ix).copied().unwrap_or(0.0) as u64;
                let total_label = thread
                    .session_tokens()
                    .map(|t| format!(" (session {})", format_tokens(t.total_tokens)))
                    .unwrap_or_default();
                return PlotSeries {
                    values: vals,
                    max_val: max_val * 1.15,
                    compactions,
                    has_real_metric: true,
                    headline: format!("Turn Tokens · {}{total_label}", format_tokens(focus_toks)),
                    accent: k.c.info.fg,
                };
            }
        }
    }

    // Graceful fallback when the agent hasn't emitted context/cost/token snapshots yet:
    // plot cumulative tool + step activity across turns so the chart is always informative.
    let mut acc = 0.0_f32;
    let mut values = Vec::with_capacity(n);
    for turn in turns {
        acc += (turn.counts.tools as f32).max(0.5);
        values.push(acc);
    }
    let max_val = values.iter().copied().fold(1.0_f32, f32::max) * 1.15;
    let total_tools: usize = turns.iter().map(|t| t.counts.tools).sum();
    PlotSeries {
        values,
        max_val,
        compactions,
        has_real_metric: false,
        headline: format!(
            "{} · {} tool calls across {} {}",
            metric.label(),
            total_tools,
            turns.len(),
            if turns.len() == 1 { "run" } else { "runs" }
        ),
        accent: k.c.text_accent,
    }
}

fn forward_fill_series(raw: &[Option<f32>]) -> Vec<f32> {
    let mut out = Vec::with_capacity(raw.len());
    let mut last = 0.0_f32;
    for v in raw {
        if let Some(val) = v {
            last = *val;
        }
        out.push(last);
    }
    out
}

fn render_telemetry_band(
    s: &AppState,
    target: &PaneTarget,
    thread: &AcpThread,
    turns: &[TurnOutline],
    selected_ix: usize,
    k: &Kit,
) -> El {
    let session = target.session(s);
    let metric = session.overview_metric;
    let hover_ix = session.overview_hover_turn.filter(|&i| i < turns.len());
    let focus_ix = hover_ix.unwrap_or(selected_ix);

    let series = build_plot_series(thread, turns, metric, focus_ix, k);
    let focus_turn = &turns[focus_ix];
    let focus_subtitle = if let Some(hix) = hover_ix {
        format!(
            "Run {}: {} · {}",
            hix + 1,
            focus_turn.title(),
            if focus_turn.activity.is_empty() {
                "reply".to_string()
            } else {
                focus_turn.activity.clone()
            }
        )
    } else if !series.has_real_metric {
        "Activity curve (waiting for agent usage/cost reports)".to_string()
    } else {
        format!(
            "Run {} selected · click any bar to inspect",
            selected_ix + 1
        )
    };

    let mut metric_pills = row().center_y().gap(2.0);
    for m in [
        TelemetryMetric::Context,
        TelemetryMetric::Cost,
        TelemetryMetric::Tokens,
    ] {
        let t_m = target.clone();
        let pill_key = match m {
            TelemetryMetric::Context => "overview-metric-context",
            TelemetryMetric::Cost => "overview-metric-cost",
            TelemetryMetric::Tokens => "overview-metric-tokens",
        };
        metric_pills = metric_pills.child(
            Button::new(m.label())
                .variant(if metric == m {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::GhostMuted
                })
                .control_size(ControlSize::Small)
                .on_press(move |app: &mut AppState| {
                    t_m.session_mut(app).overview_metric = m;
                })
                .build(k)
                .key(target.key(pill_key)),
        );
    }

    let mut hdr = row()
        .key(target.key("overview-telemetry-hdr"))
        .w_full()
        .center_y()
        .gap(8.0)
        .child(
            col()
                .min_w(0.0)
                .shrink()
                .gap(1.0)
                .child(
                    text(series.headline.clone())
                        .font(k.ty.small_medium)
                        .color(k.c.text_base)
                        .truncate(),
                )
                .child(
                    text(focus_subtitle)
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .truncate(),
                ),
        )
        .child(spacer());
    if thread.has_background_work() {
        let count = thread.background_work().len();
        hdr = hdr.child(
            Badge::new(if count == 1 {
                "1 background".to_string()
            } else {
                format!("{count} background")
            })
            .variant(BadgeVariant::Accent)
            .build(k)
            .key(target.key("overview-bg-badge")),
        );
    }
    let hdr = hdr.child(metric_pills);

    let turn_meta: Vec<(usize, bool, bool, bool, bool)> = turns
        .iter()
        .map(|t| {
            (
                t.counts.tools,
                !t.files_changed.is_empty() || !t.files_deleted.is_empty(),
                t.counts.subagents > 0,
                t.counts.errors > 0 || t.counts.failed > 0,
                t.running,
            )
        })
        .collect();

    let kit = k.clone();
    let series_for_draw = series.clone();
    let plot_canvas = canvas_with(move |[w, _h], _| {
        draw_synced_telemetry_canvas(w, &series_for_draw, &turn_meta, selected_ix, hover_ix, &kit)
    })
    .w_full()
    .h_full();

    let turn_count = turns.len();
    let t_move = target.clone();
    let t_hover = target.clone();
    let t_drag = target.clone();
    let interactive_plot = el()
        .key(target.key("overview-telemetry-canvas"))
        .w_full()
        .h(CANVAS_H)
        .cursor(Cursor::Pointer)
        .child(plot_canvas)
        .on_pointer_move_local(move |app: &mut AppState, pt, tx| {
            let hit = hit_turn_index(pt.x, pt.w, turn_count);
            let sess = t_move.session_mut(app);
            if sess.overview_hover_turn == hit {
                tx.live_only();
            } else {
                sess.overview_hover_turn = hit;
            }
        })
        .on_hover_change(move |app: &mut AppState, inside, tx| {
            let sess = t_hover.session_mut(app);
            if inside || sess.overview_hover_turn.is_none() {
                tx.live_only();
            } else {
                sess.overview_hover_turn = None;
            }
        })
        .on_drag(move |app: &mut AppState, d: &mut Drag, tx: &mut Tx| {
            if d.phase == Phase::Up {
                tx.live_only();
                return;
            }
            let Some(ix) = hit_turn_index(d.x, d.w, turn_count) else {
                tx.live_only();
                return;
            };
            if d.phase == Phase::Move && d.data == (ix + 1) as f32 {
                tx.live_only();
                return;
            }
            d.data = (ix + 1) as f32;
            let sess = t_drag.session_mut(app);
            sess.overview_hover_turn = Some(ix);
            sess.overview_selected_turn = if ix + 1 >= turn_count { None } else { Some(ix) };
        });

    col()
        .key(target.key("overview-telemetry-band"))
        .w_full()
        .padding(10.0)
        .gap(6.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(hdr)
        .child(interactive_plot)
}

fn hit_turn_index(x: f32, width: f32, count: usize) -> Option<usize> {
    if count == 0 || width <= PLOT_PAD_X * 2.0 {
        return None;
    }
    let usable = (width - PLOT_PAD_X * 2.0).max(1.0);
    let rel = ((x - PLOT_PAD_X) / usable).clamp(0.0, 0.9999);
    Some(((rel * count as f32) as usize).min(count - 1))
}

fn draw_synced_telemetry_canvas(
    width: f32,
    series: &PlotSeries,
    turns: &[(usize, bool, bool, bool, bool)],
    selected_ix: usize,
    hover_ix: Option<usize>,
    k: &Kit,
) -> Shape {
    let mut shape = Shape::new();
    let n = turns.len();
    if n == 0 || width <= PLOT_PAD_X * 2.0 {
        return shape;
    }

    let left = PLOT_PAD_X;
    let usable_w = (width - PLOT_PAD_X * 2.0).max(1.0);
    let step_w = usable_w / (n as f32);

    // Subtle horizontal gridlines inside the top plot area.
    let grid_color = k.alpha(k.c.border_muted, 0.55);
    for frac in [0.0_f32, 0.5, 1.0] {
        let y = 4.0 + (PLOT_H - 8.0) * frac;
        shape = shape.line(
            [left, y],
            [left + usable_w, y],
            1.0,
            LineCap::Butt,
            grid_color,
        );
    }

    let plot_bottom = PLOT_H - 4.0;
    let plot_top = 5.0;
    let plot_span = (plot_bottom - plot_top).max(1.0);
    let max_val = series.max_val.max(0.001);

    let point_for = |ix: usize| -> [f32; 2] {
        let x = left + (ix as f32 + 0.5) * step_w;
        let v = series.values.get(ix).copied().unwrap_or(0.0).max(0.0);
        let norm = (v / max_val).clamp(0.0, 1.0);
        let y = plot_bottom - norm * plot_span;
        [x, y]
    };

    // Vertical highlight guide for selected and hovered turns connecting plot <-> turn bar.
    let active_guide = hover_ix.unwrap_or(selected_ix);
    let [gx, _] = point_for(active_guide);
    shape = shape.line(
        [gx, plot_top],
        [gx, CANVAS_H],
        1.0,
        LineCap::Butt,
        k.alpha(series.accent, 0.30),
    );

    // Compaction markers: dashed vertical tick + small diamond on the plot.
    for (ix, &compacted) in series.compactions.iter().enumerate() {
        if compacted && ix < n {
            let [cx, cy] = point_for(ix);
            let mut y = plot_top;
            while y < plot_bottom {
                shape = shape.line(
                    [cx, y],
                    [cx, (y + 3.0).min(plot_bottom)],
                    1.2,
                    LineCap::Butt,
                    k.alpha(k.c.warning.fg, 0.7),
                );
                y += 6.0;
            }
            shape = shape.rounded_rect([cx - 3.0, cy - 3.0, 6.0, 6.0], 1.5, k.c.warning.fg);
        }
    }

    // Area fill + smooth polyline across all turns.
    if n >= 2 {
        let mut area = Path::new();
        let p0 = point_for(0);
        area = area.move_to([p0[0], plot_bottom]).line_to(p0);
        for ix in 1..n {
            area = area.line_to(point_for(ix));
        }
        let plast = point_for(n - 1);
        area = area.line_to([plast[0], plot_bottom]).close();
        shape = shape.fill_path(&area, k.alpha(series.accent, 0.14));

        let mut line = Path::new().move_to(p0);
        for ix in 1..n {
            line = line.line_to(point_for(ix));
        }
        shape = shape.stroke_path(&line, 1.8, LineCap::Round, series.accent);
    } else {
        // Single turn: draw a clean horizontal baseline stub + dot.
        let p0 = point_for(0);
        shape = shape.line(
            [left, p0[1]],
            [left + usable_w, p0[1]],
            1.6,
            LineCap::Round,
            k.alpha(series.accent, 0.6),
        );
    }

    // Data points (skip dense dots when > 48 turns except selected/hovered).
    for ix in 0..n {
        let is_sel = ix == selected_ix;
        let is_hov = hover_ix == Some(ix);
        if n > 48 && !is_sel && !is_hov {
            continue;
        }
        let [px, py] = point_for(ix);
        let r = if is_sel || is_hov { 3.5 } else { 2.0 };
        shape = shape.rounded_rect(
            [px - r, py - r, r * 2.0, r * 2.0],
            r,
            if is_sel || is_hov {
                series.accent
            } else {
                k.alpha(series.accent, 0.85)
            },
        );
    }

    // Bottom aligned turn bars (1:1 X coordinates with plot points!).
    let bar_bottom = CANVAS_H - 3.0;
    let bar_max_h = TURN_BARS_H - 5.0;
    let bar_gap = if step_w >= 10.0 { 3.0 } else { 1.0 };
    for (ix, &(tools, has_edits, has_subagents, has_error, running)) in turns.iter().enumerate() {
        let x0 = left + (ix as f32) * step_w + bar_gap * 0.5;
        let bw = (step_w - bar_gap).max(2.0);
        let height_norm = if tools == 0 {
            0.22
        } else {
            (((tools as f32) + 1.0).ln() / 24.0_f32.ln()).clamp(0.32, 1.0)
        };
        let bh = (bar_max_h * height_norm).max(3.5);
        let by = bar_bottom - bh;
        let is_sel = ix == selected_ix;
        let is_hov = hover_ix == Some(ix);

        let base_color = if has_error {
            k.c.danger.fg
        } else if running || has_edits {
            k.c.text_accent
        } else if has_subagents {
            k.c.info.fg
        } else {
            k.c.text_muted
        };
        let alpha = if is_sel {
            1.0
        } else if is_hov {
            0.85
        } else {
            0.48
        };
        shape = shape.rounded_rect([x0, by, bw, bh], 2.0, k.alpha(base_color, alpha));
        if is_sel {
            shape = shape.rounded_rect([x0, CANVAS_H - 2.0, bw, 2.0], 1.0, k.c.text_accent);
        }
    }

    shape
}

// -----------------------------------------------------------------------------
// 2A. Live Run Stage (Hero while tools / subagents are actively executing)
// -----------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_live_run_stage(
    s: &AppState,
    target: &PaneTarget,
    entries: &[ThreadEntry],
    turn: &TurnOutline,
    analysis: &TurnAnalysis<'_>,
    graph: &ActivityGraph,
    waterfall: &TurnWaterfall,
    k: &Kit,
) -> El {
    let mut stage = col()
        .key(target.key("overview-live-stage"))
        .w_full()
        .gap(12.0);

    // Active prompt + live spinner header.
    let mut live_hdr = col()
        .key(target.key("overview-live-header"))
        .w_full()
        .padding(12.0)
        .gap(6.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_focus)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(Spinner::new().size(14.0).color(k.c.text_accent).build(k))
                .child(
                    text("Agent is working…")
                        .font(k.ty.body_medium)
                        .color(k.c.text_base),
                )
                .child(spacer())
                .child(
                    text(turn_summary_line(turn))
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                ),
        );
    if !turn.prompt.is_empty() {
        live_hdr = live_hdr.child(
            text(turn.prompt.as_str())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .truncate(),
        );
    }
    stage = stage.child(live_hdr);

    // Live execution trace (Waterfall / Graph).
    stage = stage.child(render_trace_panel(s, target, graph, waterfall, k));

    // Recent tool calls (last 3-4 steps) so the user can glance at what's happening now.
    if !analysis.recent_tools.is_empty() {
        let mut recent = col()
            .key(target.key("overview-recent-tools"))
            .w_full()
            .padding(10.0)
            .gap(6.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_muted)
            .child(
                text("Recent activity")
                    .font(k.ty.small_medium)
                    .color(k.c.text_muted),
            );
        for (rix, (entry_ix, tc)) in analysis.recent_tools.iter().enumerate() {
            let is_running = matches!(tc.status.as_str(), "pending" | "in_progress" | "running");
            let is_failed = matches!(tc.status.as_str(), "failed" | "error");
            let dur = tc.completed_at.and_then(|done| {
                let ms = done
                    .signed_duration_since(tc.timestamp)
                    .num_milliseconds()
                    .max(0) as u64;
                (ms > 0).then(|| format_duration(ms))
            });
            let t_jump = target.clone();
            let target_ix = *entry_ix;
            let mut r = row()
                .key(target.key(&format!("overview-recent-tc-{rix}")))
                .w_full()
                .center_y()
                .gap(8.0)
                .px(6.0)
                .py(4.0)
                .radius(k.radius.sm)
                .cursor(Cursor::Pointer)
                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                    jump_to_transcript_entry(app, &t_jump, target_ix, tx);
                });
            if is_running {
                r = r.child(Spinner::new().size(11.0).color(k.c.text_accent).build(k));
            } else {
                let dot_color = if is_failed {
                    k.c.danger.fg
                } else {
                    k.c.success.fg
                };
                r = r.child(el().size(7.0, 7.0).radius(4.0).fill(dot_color));
            }
            r = r
                .child(
                    el().min_w(0.0).shrink().child(
                        text(tc.title.as_str())
                            .font(k.ty.small)
                            .color(k.c.text_base)
                            .truncate(),
                    ),
                )
                .child(spacer());
            if let Some(d) = dur {
                r = r.child(text(d).font(k.ty.mono).color(k.c.text_muted));
            }
            recent = recent.child(r);
        }
        stage = stage.child(recent);
    }

    // If partial answer text is already streaming, show it below the live trace.
    if let Some((ans_ix, msg)) = analysis.final_answer_entry {
        stage = stage.child(render_answer_card(s, target, ans_ix, msg, true, k));
    }

    let _ = entries;
    stage
}

// -----------------------------------------------------------------------------
// 2B. Completed Turn Hero (Latest Answer + Changed Files + Collapsible Trace)
// -----------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_completed_turn_hero(
    s: &AppState,
    target: &PaneTarget,
    _entries: &[ThreadEntry],
    turn: &TurnOutline,
    analysis: &TurnAnalysis<'_>,
    graph: &ActivityGraph,
    waterfall: &TurnWaterfall,
    k: &Kit,
) -> El {
    let session = target.session(s);
    let trace_expanded = session.overview_trace_expanded;
    let mut hero = col()
        .key(target.key("overview-completed-hero"))
        .w_full()
        .gap(12.0);

    // Compact prompt header.
    if !turn.prompt.is_empty() {
        hero = hero.child(
            row()
                .key(target.key("overview-prompt"))
                .w_full()
                .center_y()
                .gap(8.0)
                .px(12.0)
                .py(8.0)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_muted)
                .child(text("Prompt").font(k.ty.small_medium).color(k.c.text_muted))
                .child(
                    el().min_w(0.0).shrink().child(
                        text(turn.prompt.as_str())
                            .font(k.ty.small)
                            .color(k.c.text_base)
                            .truncate(),
                    ),
                ),
        );
    }

    // Compact collapsible Run Summary bar (expands into full Waterfall / Graph trace).
    let has_trace_steps = !waterfall.spans.is_empty() || graph.nodes.len() > 1;
    if has_trace_steps {
        let t_toggle = target.clone();
        let t_open_tr = target.clone();
        let turn_start = turn.entries.start;
        let summary_text = turn_summary_line(turn);
        let status_color = if turn.counts.errors > 0 || turn.counts.failed > 0 {
            k.c.danger.fg
        } else {
            k.c.success.fg
        };

        let mut summary_bar = row()
            .key(target.key("overview-run-summary"))
            .w_full()
            .center_y()
            .gap(8.0)
            .px(12.0)
            .py(8.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_muted)
            .child(el().size(7.0, 7.0).radius(4.0).fill(status_color))
            .child(
                el().min_w(0.0).shrink().child(
                    text(summary_text)
                        .font(k.ty.small)
                        .color(k.c.text_base)
                        .truncate(),
                ),
            )
            .child(spacer())
            .child(
                Button::new(if trace_expanded {
                    "Hide trace"
                } else {
                    "Show trace"
                })
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .icon(if trace_expanded {
                    &icons::CHEVRON_DOWN
                } else {
                    &icons::CHEVRON_RIGHT
                })
                .on_press(move |app: &mut AppState| {
                    let sess = t_toggle.session_mut(app);
                    sess.overview_trace_expanded = !sess.overview_trace_expanded;
                })
                .build(k)
                .key(target.key("overview-trace-toggle")),
            )
            .child(
                Button::new("Transcript")
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .on_press(move |app: &mut AppState, tx: &mut Tx| {
                        jump_to_transcript_entry(app, &t_open_tr, turn_start, tx);
                    })
                    .build(k)
                    .key(target.key("overview-open-transcript")),
            );
        if !waterfall.spans.is_empty() && !trace_expanded {
            // Tiny inline mini-waterfall preview right inside the collapsed summary card.
            let mini_spans = waterfall.spans.clone();
            let kit = k.clone();
            let mini = el()
                .key(target.key("overview-mini-waterfall"))
                .w(88.0)
                .h(12.0)
                .child(
                    canvas_with(move |[w, h], _| draw_mini_waterfall(w, h, &mini_spans, &kit))
                        .w_full()
                        .h_full(),
                );
            summary_bar = summary_bar.child(mini);
        }
        hero = hero.child(summary_bar);

        if trace_expanded {
            hero = hero.child(render_trace_panel(s, target, graph, waterfall, k));
        }
    }

    // Hero: Latest Answer Card!
    if let Some((ans_ix, msg)) = analysis.final_answer_entry {
        hero = hero.child(render_answer_card(s, target, ans_ix, msg, false, k));
    } else if !analysis.turn_errors.is_empty() {
        hero = hero.child(
            Callout::new()
                .variant(CalloutVariant::Danger)
                .title("Run error")
                .child(
                    text(analysis.turn_errors.join("\n"))
                        .font(k.ty.small)
                        .color(k.c.danger.fg)
                        .wrap(),
                )
                .build(k)
                .key(target.key("overview-turn-error")),
        );
    } else {
        hero = hero.child(
            el().key(target.key("overview-no-answer"))
                .w_full()
                .padding(16.0)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_muted)
                .child(
                    text("No final text answer in this run — expand the trace above or switch to Transcript to inspect tool steps.")
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                ),
        );
    }

    // Actionable Changed Files strip (clicking opens Diff tab if available, else File tab in split).
    if !turn.files_changed.is_empty() || !turn.files_deleted.is_empty() {
        let cwd = target.cwd(s);
        let mut chips = row().w_full().gap(6.0).flex_wrap();
        for (fix, rel) in turn.files_changed.iter().enumerate() {
            let matched_diff = analysis
                .file_diffs
                .iter()
                .rev()
                .find(|(p, _, _)| p == rel || p.ends_with(rel) || rel.ends_with(p))
                .map(|(_, title, patch)| (title.clone(), patch.clone()));
            let open_path: PathBuf = cwd.join(rel);
            let label = rel
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(rel);
            chips = chips.child(
                Button::new(format!("M  {label}"))
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Small)
                    .help(format!("Open {rel} in split"))
                    .on_press(move |app: &mut AppState| {
                        if let Some((title, patch)) = &matched_diff {
                            app.open_diff_in_tab(title.clone(), patch.clone(), true);
                        } else {
                            app.open_file_in_tab(open_path.clone(), true);
                        }
                    })
                    .build(k)
                    .key(target.key(&format!("overview-file-changed-{fix}"))),
            );
        }
        for (dix, rel) in turn.files_deleted.iter().enumerate() {
            let label = rel
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(rel);
            chips = chips.child(
                Badge::new(format!("D  {label}"))
                    .variant(BadgeVariant::Danger)
                    .build(k)
                    .key(target.key(&format!("overview-file-deleted-{dix}"))),
            );
        }
        hero = hero.child(
            col()
                .key(target.key("overview-changed-files"))
                .w_full()
                .padding(10.0)
                .gap(6.0)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_muted)
                .child(
                    text("Changed files")
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted),
                )
                .child(chips),
        );
    }

    hero
}

fn render_answer_card(
    s: &AppState,
    target: &PaneTarget,
    ans_ix: usize,
    msg: &agentpool_core::thread::AssistantMessage,
    streaming: bool,
    k: &Kit,
) -> El {
    let text_width = target.text_width(s);
    let mut card = col()
        .key(target.key("overview-answer-card"))
        .w_full()
        .padding(18.0)
        .gap(10.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base);

    let last_chunk = msg.chunks.len().saturating_sub(1);
    for (cix, chunk) in msg.chunks.iter().enumerate() {
        match chunk {
            AssistantChunk::Text { content, .. } => {
                let src = content.as_arc_str();
                if src.trim().is_empty() {
                    continue;
                }
                let md = Markdown::new(src.as_ref())
                    .code_frame(super::sketch::code_frame(k, text_width))
                    .code_frame_key((k.dark, text_width as u32))
                    .streaming(streaming && cix == last_chunk)
                    .selectable(true)
                    .copy_source(true);
                card = card.child(
                    el().key(target.key(&format!("overview-md-{ans_ix}-{cix}")))
                        .w_full()
                        .child(md.build(k)),
                );
            }
            AssistantChunk::Image { .. }
            | AssistantChunk::Audio { .. }
            | AssistantChunk::Thought { .. } => {}
        }
    }
    card
}

// -----------------------------------------------------------------------------
// 3. Per-Turn Execution Trace (Waterfall Gantt | Git-Style Branching Graph)
// -----------------------------------------------------------------------------

fn render_trace_panel(
    s: &AppState,
    target: &PaneTarget,
    graph: &ActivityGraph,
    waterfall: &TurnWaterfall,
    k: &Kit,
) -> El {
    let trace_mode = target.session(s).overview_trace_mode;
    let t_wf = target.clone();
    let t_gr = target.clone();

    let hdr = row()
        .key(target.key("overview-trace-hdr"))
        .w_full()
        .center_y()
        .gap(8.0)
        .child(
            text(format!(
                "Execution Trace · {} {}",
                waterfall.spans.len(),
                if waterfall.spans.len() == 1 {
                    "step"
                } else {
                    "steps"
                }
            ))
            .font(k.ty.small_medium)
            .color(k.c.text_base),
        )
        .child(spacer())
        .child(
            Button::new("Waterfall")
                .variant(if trace_mode == TraceViewMode::Waterfall {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::GhostMuted
                })
                .control_size(ControlSize::Small)
                .on_press(move |app: &mut AppState| {
                    t_wf.session_mut(app).overview_trace_mode = TraceViewMode::Waterfall;
                })
                .build(k)
                .key(target.key("overview-trace-waterfall")),
        )
        .child(
            Button::new("Graph")
                .variant(if trace_mode == TraceViewMode::Graph {
                    ButtonVariant::Neutral
                } else {
                    ButtonVariant::GhostMuted
                })
                .control_size(ControlSize::Small)
                .on_press(move |app: &mut AppState| {
                    t_gr.session_mut(app).overview_trace_mode = TraceViewMode::Graph;
                })
                .build(k)
                .key(target.key("overview-trace-graph")),
        );

    let body = match trace_mode {
        TraceViewMode::Waterfall => render_waterfall_body(target, waterfall, k),
        TraceViewMode::Graph => render_graph_body(target, graph, k),
    };

    col()
        .key(target.key("overview-trace-panel"))
        .w_full()
        .padding(12.0)
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(hdr)
        .child(body)
}

fn render_waterfall_body(target: &PaneTarget, waterfall: &TurnWaterfall, k: &Kit) -> El {
    let mut rows = col().key(target.key("overview-wf-rows")).w_full().gap(4.0);
    for (ix, span) in waterfall.spans.iter().take(24).enumerate() {
        let color = match span.status {
            ActivityStatus::Failed => k.c.danger.fg,
            ActivityStatus::RequiresAction => k.c.warning.fg,
            ActivityStatus::Cancelled => k.c.text_faint,
            _ => branch_color(span.color_ix, k),
        };
        let start = span.start_frac;
        let width = span.width_frac;
        let track_bg = k.alpha(k.c.border_muted, 0.35);
        let bar_canvas = canvas_with(move |[w, h], _| {
            let mut sh = Shape::new().rounded_rect([0.0, h * 0.35, w, h * 0.3], 2.0, track_bg);
            let x = (start * w).clamp(0.0, (w - 4.0).max(0.0));
            let bw = (width * w).max(6.0).min((w - x).max(2.0));
            sh = sh.rounded_rect([x, 2.0, bw, (h - 4.0).max(4.0)], 3.0, color);
            sh
        })
        .w_full()
        .h_full();

        let dur_label = span
            .duration_ms
            .filter(|&ms| ms > 0)
            .map(format_duration)
            .unwrap_or_else(|| match span.status {
                ActivityStatus::Running => "running".into(),
                ActivityStatus::Failed => "failed".into(),
                _ => String::new(),
            });

        let indent = (span.lane as f32) * 10.0;
        let t_click = target.clone();
        let entry_ix = span.entry_ix;
        let sub_sid = span.session_id.clone();

        let mut r = row()
            .key(target.key(&format!("overview-wf-row-{ix}")))
            .w_full()
            .h(22.0)
            .center_y()
            .gap(8.0)
            .px(4.0)
            .radius(k.radius.sm)
            .cursor(Cursor::Pointer)
            .child(
                row()
                    .w(210.0)
                    .pl(indent)
                    .center_y()
                    .gap(5.0)
                    .child(el().size(6.0, 6.0).radius(3.0).fill(color))
                    .child(
                        el().min_w(0.0).shrink().child(
                            text(span.label.as_str())
                                .font(k.ty.small)
                                .color(k.c.text_base)
                                .truncate(),
                        ),
                    ),
            )
            .child(el().grow(1.0).min_w(60.0).h(14.0).child(bar_canvas))
            .child(
                el().w(60.0).child(
                    text(dur_label)
                        .font(k.ty.mono)
                        .color(k.c.text_muted)
                        .truncate(),
                ),
            );
        r = r.on_press(move |app: &mut AppState, tx: &mut Tx| {
            if let Some(sub) = &sub_sid {
                app.inspect_subagent_for(&t_click, Some(sub.clone()));
            } else if let Some(eix) = entry_ix {
                jump_to_transcript_entry(app, &t_click, eix, tx);
            }
        });
        rows = rows.child(r);
    }
    if waterfall.spans.len() > 24 {
        rows = rows.child(
            text(format!(
                "+ {} more steps (switch to Transcript for full list)",
                waterfall.spans.len() - 24
            ))
            .font(k.ty.small)
            .color(k.c.text_muted),
        );
    }
    rows
}

fn render_graph_body(target: &PaneTarget, graph: &ActivityGraph, k: &Kit) -> El {
    let gutter_w = LEFT_PAD * 2.0 + (graph.max_lanes.saturating_sub(1) as f32) * LANE_WIDTH;
    let mut rows = col().key(target.key("overview-graph-rows")).w_full();
    for (ix, node) in graph.nodes.iter().take(24).enumerate() {
        rows = rows.child(render_compact_graph_row(target, ix, node, gutter_w, k));
    }
    if graph.nodes.len() > 24 {
        rows = rows.child(
            el().pt(4.0).child(
                text(format!("+ {} more nodes", graph.nodes.len() - 24))
                    .font(k.ty.small)
                    .color(k.c.text_muted),
            ),
        );
    }
    rows
}

fn render_compact_graph_row(
    target: &PaneTarget,
    ix: usize,
    node: &ActivityNode,
    gutter_w: f32,
    k: &Kit,
) -> El {
    let shape = build_row_graph_shape(node, k, k.c.layer_01);
    let badge_text = match node.kind {
        ActivityNodeKind::UserPrompt => "prompt",
        ActivityNodeKind::Thought => "thought",
        ActivityNodeKind::AssistantReply => "reply",
        ActivityNodeKind::ToolCall => "tool",
        ActivityNodeKind::SubagentFork => "fork",
        ActivityNodeKind::SubagentJoin => "merge",
        ActivityNodeKind::SessionMessage => "msg",
        ActivityNodeKind::Compaction => "compact",
        ActivityNodeKind::Error => "error",
    };
    let t_click = target.clone();
    let sub_sid = node.session_id.clone();
    let entry_ix = node.entry_ix;

    let mut r = row()
        .key(target.key(&format!("overview-graph-row-{ix}")))
        .w_full()
        .h(ROW_HEIGHT)
        .center_y()
        .gap(8.0)
        .cursor(Cursor::Pointer)
        .child(el().w(gutter_w).h(ROW_HEIGHT).shape(shape))
        .child(
            el().min_w(0.0).shrink().child(
                text(node.title.as_str())
                    .font(k.ty.small)
                    .color(k.c.text_base)
                    .truncate(),
            ),
        )
        .child(spacer())
        .child(text(badge_text).font(k.ty.small).color(k.c.text_muted));
    if let Some(ms) = node.duration_ms {
        r = r.child(
            text(format_duration(ms))
                .font(k.ty.mono)
                .color(k.c.text_muted),
        );
    }
    r.on_press(move |app: &mut AppState, tx: &mut Tx| {
        if let Some(sub) = &sub_sid {
            app.inspect_subagent_for(&t_click, Some(sub.clone()));
        } else if let Some(eix) = entry_ix {
            jump_to_transcript_entry(app, &t_click, eix, tx);
        }
    })
}

fn draw_mini_waterfall(
    w: f32,
    h: f32,
    spans: &[agentpool_core::activity::WaterfallSpan],
    k: &Kit,
) -> Shape {
    let mut sh = Shape::new().rounded_rect([0.0, 0.0, w, h], 3.0, k.alpha(k.c.border_muted, 0.25));
    let lanes = spans.iter().map(|s| s.lane).max().unwrap_or(0) + 1;
    let lane_h = (h / lanes.min(3) as f32).max(3.0);
    for span in spans {
        let color = match span.status {
            ActivityStatus::Failed => k.c.danger.fg,
            _ => branch_color(span.color_ix, k),
        };
        let x = span.start_frac * w;
        let bw = (span.width_frac * w).max(3.0).min((w - x).max(1.0));
        let y = ((span.lane % 3) as f32) * lane_h + 1.0;
        sh = sh.rounded_rect([x, y, bw, (lane_h - 2.0).max(2.0)], 1.5, color);
    }
    sh
}

fn turn_summary_line(turn: &TurnOutline) -> String {
    let mut parts = Vec::new();
    if !turn.activity.is_empty() {
        parts.push(turn.activity.clone());
    } else if turn.counts.tools > 0 {
        parts.push(format!("{} tool calls", turn.counts.tools));
    }
    if turn.counts.subagents > 0 {
        parts.push(format!(
            "{} {}",
            turn.counts.subagents,
            if turn.counts.subagents == 1 {
                "subagent"
            } else {
                "subagents"
            }
        ));
    }
    let dur_ms = turn
        .ended_at
        .signed_duration_since(turn.started_at)
        .num_milliseconds();
    if dur_ms >= 500 {
        parts.push(format_duration(dur_ms as u64));
    }
    if parts.is_empty() {
        "Direct response".to_string()
    } else {
        parts.join(" · ")
    }
}

fn jump_to_transcript_entry(app: &mut AppState, target: &PaneTarget, entry_ix: usize, tx: &mut Tx) {
    let sub = target.effective_subagent_id(app).map(str::to_string);
    let turns = target.session(app).turn_outline_for(sub.as_deref());
    let turn_ix = turns
        .iter()
        .position(|t| t.entries.contains(&entry_ix))
        .unwrap_or(0);
    target.session_mut(app).view_mode = ChatViewMode::Transcript;
    super::transcript::jump_to_turn_for(app, target, turn_ix, tx);
}
