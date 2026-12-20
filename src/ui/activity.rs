//! Git-graph style Agent Activity Timeline rendered with Rune `Shape` vector paths.
//!
//! Renders the headless [`ActivityGraph`] projected from `AcpThread` as:
//! - A clickable branch legend header (Root + every subagent branch with live status & counts)
//! - A scrollable timeline whose left gutter draws GPU-antialiased vertical lane rails,
//!   cubic Bézier fork/merge curves, and status dots via `rune::Shape` + `rune::Path`,
//!   aligned row-for-row with interactive step cards on the right.

use agentpool_core::activity::{
    ActivityGraph, ActivityNode, ActivityNodeKind, ActivityStatus, format_duration,
};
use rune::{
    Color, El, GrowthSpec, LineCap, Path, ScrollSpec, Shape, col, el, oklch, row, spacer, text,
};
use rune_kit::{Badge, BadgeVariant, Button, ButtonVariant, ControlSize, Kit};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};

use crate::state::AppState;

pub(crate) const ROW_HEIGHT: f32 = 36.0;
pub(crate) const LANE_WIDTH: f32 = 18.0;
pub(crate) const LEFT_PAD: f32 = 12.0;
const RAIL_STROKE: f32 = 2.0;

/// Perceptually balanced OKLCH branch palette adapting automatically to dark/light themes.
pub(crate) fn branch_color(color_ix: usize, k: &Kit) -> Color {
    if color_ix == 0 {
        return k.c.text_accent;
    }
    let hues = [295.0_f32, 165.0, 62.0, 350.0, 205.0, 125.0];
    let hue = hues[(color_ix - 1) % hues.len()];
    if k.dark {
        oklch(0.73, 0.15, hue)
    } else {
        oklch(0.52, 0.16, hue)
    }
}

fn lane_x(lane: usize) -> f32 {
    LEFT_PAD + (lane as f32) * LANE_WIDTH
}

pub(crate) fn build_row_graph_shape(node: &ActivityNode, k: &Kit, row_bg: Color) -> Shape {
    let mid_y = ROW_HEIGHT * 0.5;
    let mut shape = Shape::new();

    // 1. Pass-through vertical rails in top half (0..mid_y)
    for &(lane, cix) in &node.rails_before {
        let x = lane_x(lane);
        shape = shape.line(
            [x, 0.0],
            [x, mid_y],
            RAIL_STROKE,
            LineCap::Butt,
            branch_color(cix, k),
        );
    }

    // 2. Pass-through vertical rails in bottom half (mid_y..ROW_HEIGHT)
    for &(lane, cix) in &node.rails_after {
        let x = lane_x(lane);
        shape = shape.line(
            [x, mid_y],
            [x, ROW_HEIGHT],
            RAIL_STROKE,
            LineCap::Butt,
            branch_color(cix, k),
        );
    }

    // 3. Smooth cubic Bézier merge curve entering from child lane (0) into node.lane (mid_y)
    if let Some((src_lane, src_cix)) = node.merge_from {
        let x0 = lane_x(src_lane);
        let x1 = lane_x(node.lane);
        let curve = Path::new().move_to([x0, 0.0]).cubic_to(
            [x0, mid_y * 0.72],
            [x1, mid_y * 0.28],
            [x1, mid_y],
        );
        shape = shape.stroke_path(
            &curve,
            RAIL_STROKE,
            LineCap::Round,
            branch_color(src_cix, k),
        );
    }

    // 4. Smooth cubic Bézier fork curve exiting from node.lane (mid_y) to child lane (ROW_HEIGHT)
    if let Some((dst_lane, dst_cix)) = node.fork_to {
        let x0 = lane_x(node.lane);
        let x1 = lane_x(dst_lane);
        let curve = Path::new().move_to([x0, mid_y]).cubic_to(
            [x0, mid_y + (ROW_HEIGHT - mid_y) * 0.72],
            [x1, mid_y + (ROW_HEIGHT - mid_y) * 0.28],
            [x1, ROW_HEIGHT],
        );
        shape = shape.stroke_path(
            &curve,
            RAIL_STROKE,
            LineCap::Round,
            branch_color(dst_cix, k),
        );
    }

    // 5. Status / kind commit dot centered on (lane_x(node.lane), mid_y)
    let cx = lane_x(node.lane);
    let color = match node.status {
        ActivityStatus::Failed => k.c.danger.fg,
        ActivityStatus::RequiresAction => k.c.warning.fg,
        ActivityStatus::Cancelled => k.c.text_faint,
        _ => branch_color(node.color_ix, k),
    };

    // Subtle background cutout ring so dots pop crisply off intersecting rails
    let cutout_r = 5.8;
    shape = shape.rounded_rect(
        [
            cx - cutout_r,
            mid_y - cutout_r,
            cutout_r * 2.0,
            cutout_r * 2.0,
        ],
        cutout_r,
        row_bg,
    );

    match node.status {
        ActivityStatus::Running | ActivityStatus::RequiresAction => {
            // Soft outer halo + bright hollow ring for active work
            let halo_r = 7.8;
            shape = shape.rounded_rect(
                [cx - halo_r, mid_y - halo_r, halo_r * 2.0, halo_r * 2.0],
                halo_r,
                color.alpha(0.24),
            );
            let outer_r = 4.6;
            shape = shape.rounded_rect(
                [cx - outer_r, mid_y - outer_r, outer_r * 2.0, outer_r * 2.0],
                outer_r,
                color,
            );
            let inner_r = 2.0;
            shape = shape.rounded_rect(
                [cx - inner_r, mid_y - inner_r, inner_r * 2.0, inner_r * 2.0],
                inner_r,
                row_bg,
            );
        }
        _ => match node.kind {
            ActivityNodeKind::UserPrompt => {
                // Rounded-square commit node for prompt turn boundaries
                let r = 4.4;
                shape = shape.rounded_rect([cx - r, mid_y - r, r * 2.0, r * 2.0], 2.0, color);
            }
            ActivityNodeKind::SubagentFork | ActivityNodeKind::SubagentJoin => {
                // Ringed branch point node
                let outer_r = 4.8;
                shape = shape.rounded_rect(
                    [cx - outer_r, mid_y - outer_r, outer_r * 2.0, outer_r * 2.0],
                    outer_r,
                    color,
                );
                let inner_r = 2.1;
                shape = shape.rounded_rect(
                    [cx - inner_r, mid_y - inner_r, inner_r * 2.0, inner_r * 2.0],
                    inner_r,
                    row_bg,
                );
            }
            ActivityNodeKind::Thought => {
                // Smaller muted dot for reasoning blocks
                let r = 3.0;
                shape =
                    shape.rounded_rect([cx - r, mid_y - r, r * 2.0, r * 2.0], r, color.alpha(0.65));
            }
            _ => {
                let r = 4.0;
                shape = shape.rounded_rect([cx - r, mid_y - r, r * 2.0, r * 2.0], r, color);
            }
        },
    }

    shape
}

pub fn render_activity_tab(s: &AppState, k: &Kit) -> El {
    let session = s.active_connection().active_session();
    let graph = ActivityGraph::from_thread(&session.thread);
    let viewed_sub = session.viewed_subagent_id.as_deref();

    if graph.nodes.is_empty() {
        return col()
            .key("activity-empty")
            .w_full()
            .grow(1.0)
            .center()
            .padding(16.0)
            .gap(4.0)
            .child(
                text("No agent activity yet")
                    .font(k.ty.small_medium)
                    .color(k.c.text_base),
            )
            .child(
                text("Send a prompt to watch tool calls and subagent branches live.")
                    .font(k.ty.small)
                    .color(k.c.text_muted),
            );
    }

    // Branch legend header strip (clickable to inspect any branch or return to root)
    let mut legend = row()
        .key("activity-branches")
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(6.0)
        .flex_wrap()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted);

    for (bix, branch) in graph.branches.iter().enumerate() {
        let is_selected = branch.session_id.as_deref() == viewed_sub;
        let dot_color = branch_color(branch.color_ix, k);
        let target_sid = branch.session_id.clone();
        let short_name = if branch.session_id.is_none() {
            "Main".to_string()
        } else {
            let mut s: String = branch.title.chars().take(18).collect();
            if branch.title.chars().count() > 18 {
                s.push('…');
            }
            s
        };
        let label = format!("{short_name} ({})", branch.step_count);
        legend = legend.child(
            row()
                .key(format!("branch-chip-{bix}"))
                .center_y()
                .gap(4.0)
                .child(el().size(7.0, 7.0).radius(4.0).fill(dot_color))
                .child(
                    Button::new(label)
                        .variant(if is_selected {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::GhostMuted
                        })
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| {
                            app.inspect_subagent(target_sid.clone());
                        })
                        .build(k),
                ),
        );
    }
    if session.thread.has_background_work() {
        let bg_count = session.thread.background_work().len();
        legend = legend.child(spacer()).child(
            Badge::new(if bg_count == 1 {
                "1 background".to_string()
            } else {
                format!("{bg_count} background")
            })
            .variant(BadgeVariant::Accent)
            .build(k)
            .key("activity-bg-badge"),
        );
    }

    let gutter_w = LEFT_PAD * 2.0 + (graph.max_lanes.saturating_sub(1) as f32) * LANE_WIDTH;
    let node_count = graph.nodes.len();
    let graph = Arc::new(graph);
    let keys_graph = Arc::clone(&graph);
    let rows_graph = Arc::clone(&graph);
    let kit = k.clone();
    let mut version_hash = DefaultHasher::new();
    session.thread.entries_revision().hash(&mut version_hash);
    session.thread.subagents_revision().hash(&mut version_hash);
    viewed_sub.hash(&mut version_hash);
    k.dark.hash(&mut version_hash);
    let version = version_hash.finish();
    let viewed_sub = viewed_sub.map(str::to_owned);
    let list = col()
        .key("activity-rows")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            node_count,
            ROW_HEIGHT,
            move |_: &AppState, ix| keys_graph.nodes[ix].id.clone().into(),
            move |_: &AppState, ix| {
                render_activity_row(&rows_graph.nodes[ix], viewed_sub.as_deref(), gutter_w, &kit)
            },
        )
        .virtual_rows_version(version);

    col()
        .key("activity-panel")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(legend)
        .child(
            col()
                .key("activity-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec { stick_bottom: true })
                .child(list),
        )
}

fn render_activity_row(
    node: &ActivityNode,
    viewed_sub: Option<&str>,
    gutter_w: f32,
    k: &Kit,
) -> El {
    let is_branch_focused = node.session_id.as_deref() == viewed_sub && viewed_sub.is_some();
    let row_bg = if is_branch_focused {
        k.c.layer_01
    } else {
        k.c.bg_base
    };
    let shape = build_row_graph_shape(node, k, row_bg);

    let title_color = match node.kind {
        ActivityNodeKind::Error => k.c.danger.fg,
        ActivityNodeKind::Thought => k.c.text_muted,
        ActivityNodeKind::SubagentFork | ActivityNodeKind::SubagentJoin => {
            branch_color(node.color_ix, k)
        }
        _ => k.c.text_base,
    };
    let title_font = match node.kind {
        ActivityNodeKind::UserPrompt
        | ActivityNodeKind::SubagentFork
        | ActivityNodeKind::SubagentJoin => k.ty.small_medium,
        _ => k.ty.small,
    };

    let mut text_col = col().grow(1.0).min_w(0.0).gap(1.0).child(
        text(node.title.clone())
            .font(title_font)
            .color(title_color)
            .truncate(),
    );
    if let Some(detail) = &node.detail {
        text_col = text_col.child(
            text(detail.clone())
                .font(k.ty.mono)
                .color(k.c.text_faint)
                .truncate(),
        );
    }

    let mut trailing = row().center_y().gap(4.0);
    if let Some(files) = node.diff_files {
        trailing = trailing.child(
            Badge::new(format!("{files}f"))
                .variant(BadgeVariant::Accent)
                .build(k),
        );
    }
    if let Some(ms) = node.duration_ms.filter(|&ms| ms > 0) {
        trailing = trailing.child(
            text(format_duration(ms))
                .font(k.ty.mono)
                .color(k.c.text_faint),
        );
    }
    match node.status {
        ActivityStatus::Running => {
            trailing = trailing.child(Badge::new("Live").variant(BadgeVariant::Accent).build(k));
        }
        ActivityStatus::RequiresAction => {
            trailing = trailing.child(Badge::new("Action").variant(BadgeVariant::Warning).build(k));
        }
        ActivityStatus::Failed => {
            trailing = trailing.child(Badge::new("Err").variant(BadgeVariant::Danger).build(k));
        }
        _ => {}
    }

    let target_sid = node.session_id.clone();
    row()
        .key(node.id.clone())
        .w_full()
        .h(ROW_HEIGHT)
        .pr(10.0)
        .gap(4.0)
        .center_y()
        .fill(row_bg)
        .on_press(move |app: &mut AppState| {
            app.inspect_subagent(target_sid.clone());
        })
        .child(el().key("act-rail").w(gutter_w).h(ROW_HEIGHT).shape(shape))
        .child(text_col)
        .child(spacer())
        .child(trailing)
}
