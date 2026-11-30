//! Context window fill ring and detailed usage popover (ACP `UsageUpdate` + `IdleStateUpdate.usage`).

use gpui_kit::{
    Anchor, AnyElement, App, Context, Hsla, InteractiveElement as _, IntoElement as _,
    ParentElement as _, SharedString, Styled as _, TestSupportExt as _, WeakEntity,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _,
        button::*,
        h_flex,
        label::Label,
        popover::{Popover, PopoverState},
        progress::{Progress, ProgressCircle},
        separator::Separator,
        tag::Tag,
        v_flex,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    services::agent::{TokenUsageBreakdown, UsageInfo, format_exact_tokens, format_tokens},
};

/// Owned snapshot of context window & token usage state for rendering triggers and popovers
/// without holding a live borrow on `ChatAI` inside `Popover::content`.
#[derive(Debug, Clone)]
pub(crate) struct UsageSnapshot {
    pub(crate) usage: Option<UsageInfo>,
    pub(crate) last_turn_tokens: Option<TokenUsageBreakdown>,
    pub(crate) session_tokens: Option<TokenUsageBreakdown>,
    pub(crate) completed_turns: u64,
    pub(crate) compact_command: Option<String>,
    pub(crate) is_connected: bool,
}

impl UsageSnapshot {
    pub(crate) fn from_chat(chat: &ChatAI, cx: &Context<ChatAI>) -> Option<Self> {
        let conn = chat.active_connection();
        let thread = conn.active_session().thread.read(cx);
        if !thread.has_any_usage() {
            return None;
        }
        Some(Self {
            usage: thread.usage().cloned(),
            last_turn_tokens: thread.last_turn_tokens().cloned(),
            session_tokens: thread.session_tokens().cloned(),
            completed_turns: thread.completed_turns_with_usage(),
            compact_command: thread.compact_command().map(|c| c.name.clone()),
            is_connected: conn.is_connected(),
        })
    }

    fn percent(&self) -> Option<u64> {
        self.usage.as_ref().and_then(UsageInfo::percent)
    }

    fn percent_f32(&self) -> Option<f32> {
        self.usage.as_ref().and_then(UsageInfo::percent_f32)
    }

    fn is_near_limit(&self) -> bool {
        self.usage.as_ref().is_some_and(UsageInfo::is_near_limit)
    }

    fn is_critical(&self) -> bool {
        self.usage.as_ref().is_some_and(UsageInfo::is_critical)
    }

    fn ring_color(&self, cx: &App) -> Hsla {
        if self.is_critical() {
            cx.theme().danger
        } else if self.is_near_limit() {
            cx.theme().warning
        } else if self.percent().is_some() {
            cx.theme().primary
        } else {
            cx.theme().muted_foreground
        }
    }

    /// Short trigger label for the composer footer (e.g. `21%` or `18.4k`).
    fn compact_ring_label(&self) -> String {
        if let Some(pct) = self.percent() {
            format!("{pct}%")
        } else if let Some(u) = &self.usage {
            format_tokens(u.used)
        } else if let Some(turn) = &self.last_turn_tokens {
            format_tokens(turn.total_tokens)
        } else if let Some(total) = &self.session_tokens {
            format_tokens(total.total_tokens)
        } else {
            String::new()
        }
    }

    /// Compact readout for the bottom status bar.
    fn status_bar_label(&self) -> String {
        if let Some(u) = &self.usage {
            u.format_compact()
        } else if let Some(total) = &self.session_tokens {
            format!("{} tok", format_tokens(total.total_tokens))
        } else if let Some(turn) = &self.last_turn_tokens {
            format!("{} tok", format_tokens(turn.total_tokens))
        } else {
            String::new()
        }
    }

    fn tooltip_text(&self) -> String {
        let mut parts = Vec::new();
        if let Some(u) = &self.usage {
            parts.push(format!("Context: {}", u.format_compact()));
        }
        if let Some(turn) = &self.last_turn_tokens {
            parts.push(format!(
                "Last turn: {} in / {} out",
                format_tokens(turn.input_tokens),
                format_tokens(turn.output_tokens)
            ));
        }
        parts.push("Click for detailed usage".to_string());
        parts.join(" · ")
    }
}

/// Render the compact circular context-window fill ring next to the composer controls.
pub(crate) fn render_composer_usage_ring(
    chat: &ChatAI,
    cx: &mut Context<ChatAI>,
) -> Option<AnyElement> {
    let snapshot = UsageSnapshot::from_chat(chat, cx)?;
    let chat_weak = cx.weak_entity();
    let ring_color = snapshot.ring_color(cx);
    let pct_f32 = snapshot.percent_f32();
    let label_text = snapshot.compact_ring_label();
    let tooltip = snapshot.tooltip_text();
    let label_color = if snapshot.is_critical() {
        cx.theme().danger
    } else if snapshot.is_near_limit() {
        cx.theme().warning
    } else {
        cx.theme().muted_foreground
    };

    let trigger = Button::new("composer-context-ring")
        .xsmall()
        .ghost()
        .cursor_pointer()
        .tooltip(tooltip)
        .child(
            h_flex()
                .items_center()
                .gap_1()
                .when_some(pct_f32, |d, pct| {
                    d.child(
                        ProgressCircle::new("composer-context-ring-arc")
                            .value(pct)
                            .color(ring_color)
                            .size(px(14.))
                            .accessibility_label(format!(
                                "Context window {}% used",
                                pct.round() as u64
                            )),
                    )
                })
                .child(
                    Label::new(label_text)
                        .id("composer-context-ring-label")
                        .text_xs()
                        .text_color(label_color),
                ),
        );

    Some(
        Popover::new("composer-context-usage-popover")
            .anchor(Anchor::BottomRight)
            .arrow(true)
            .trigger(trigger)
            .content(move |popover_state, _window, cx| {
                render_usage_popover_body(
                    "composer",
                    &snapshot,
                    chat_weak.clone(),
                    popover_state,
                    cx,
                )
            })
            .into_any_element(),
    )
}

/// Render the status-bar usage trigger (tiny fill ring + compact readout) with detailed popover.
pub(crate) fn render_status_bar_usage(
    chat: &ChatAI,
    cx: &mut Context<ChatAI>,
) -> Option<AnyElement> {
    let snapshot = UsageSnapshot::from_chat(chat, cx)?;
    let chat_weak = cx.weak_entity();
    let ring_color = snapshot.ring_color(cx);
    let pct_f32 = snapshot.percent_f32();
    let label_text = snapshot.status_bar_label();
    let label_color = if snapshot.is_critical() {
        cx.theme().danger
    } else if snapshot.is_near_limit() {
        cx.theme().warning
    } else {
        cx.theme().muted_foreground
    };

    let trigger = Button::new("status-usage")
        .xsmall()
        .ghost()
        .cursor_pointer()
        .tooltip("Click for detailed context window & token usage")
        .child(
            h_flex()
                .items_center()
                .gap_1p5()
                .when_some(pct_f32, |d, pct| {
                    d.child(
                        ProgressCircle::new("status-usage-ring-arc")
                            .value(pct)
                            .color(ring_color)
                            .size(px(12.))
                            .accessibility_label(format!(
                                "Context window {}% used",
                                pct.round() as u64
                            )),
                    )
                })
                .child(
                    Label::new(label_text)
                        .id("status-usage-label")
                        .text_xs()
                        .text_color(label_color),
                ),
        );

    Some(
        Popover::new("status-usage-popover")
            .anchor(Anchor::BottomRight)
            .arrow(true)
            .trigger(trigger)
            .content(move |popover_state, _window, cx| {
                render_usage_popover_body("status", &snapshot, chat_weak.clone(), popover_state, cx)
            })
            .into_any_element(),
    )
}

fn render_usage_popover_body(
    scope: &'static str,
    snapshot: &UsageSnapshot,
    chat_weak: WeakEntity<ChatAI>,
    _popover_state: &mut PopoverState,
    cx: &mut Context<PopoverState>,
) -> AnyElement {
    let ring_color = snapshot.ring_color(cx);
    let pct = snapshot.percent();
    let pct_f32 = snapshot.percent_f32();
    let is_near = snapshot.is_near_limit();
    let is_critical = snapshot.is_critical();

    let header = h_flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            Label::new("Context & Usage")
                .id(SharedString::from(format!("{scope}-usage-pop-title")))
                .text_sm()
                .font_medium()
                .text_color(cx.theme().foreground),
        )
        .when_some(pct, |d, p| {
            let tag = if is_critical {
                Tag::danger().outline().xsmall().child(format!("{p}% used"))
            } else if is_near {
                Tag::warning()
                    .outline()
                    .xsmall()
                    .child(format!("{p}% used"))
            } else {
                Tag::secondary()
                    .outline()
                    .xsmall()
                    .child(format!("{p}% used"))
            };
            d.child(tag)
        });

    let context_section = snapshot.usage.as_ref().map(|u| {
        let mut block = v_flex().gap_1p5();
        if let Some(p_f32) = pct_f32 {
            block = block.child(
                Progress::new(SharedString::from(format!("{scope}-usage-pop-bar")))
                    .small()
                    .value(p_f32)
                    .color(ring_color)
                    .w_full(),
            );
        }
        let used_value = if u.used >= 1_000 {
            format!(
                "{} ({})",
                format_tokens(u.used),
                format_exact_tokens(u.used)
            )
        } else {
            format_exact_tokens(u.used)
        };
        block = block.child(metric_row(
            format!("{scope}-usage-used"),
            "Context used",
            used_value,
            cx.theme().foreground,
            cx,
        ));
        if let Some(remaining) = u.remaining() {
            let rem_value = format!("{} of {}", format_tokens(remaining), format_tokens(u.size));
            block = block.child(metric_row(
                format!("{scope}-usage-remaining"),
                "Remaining capacity",
                rem_value,
                cx.theme().muted_foreground,
                cx,
            ));
        }
        if is_near {
            let banner_color = if is_critical {
                cx.theme().danger
            } else {
                cx.theme().warning
            };
            let banner_text = if is_critical {
                "Context window nearly full — compact soon."
            } else {
                "Context above 75% — consider compacting."
            };
            block = block.child(
                div()
                    .id(SharedString::from(format!("{scope}-usage-limit-banner")))
                    .test_support()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(banner_color.opacity(0.4))
                    .bg(banner_color.opacity(0.08))
                    .child(
                        Label::new(banner_text)
                            .id(SharedString::from(format!("{scope}-usage-limit-text")))
                            .text_xs()
                            .text_color(banner_color),
                    ),
            );
        }
        block
    });

    let last_turn_section = snapshot.last_turn_tokens.as_ref().map(|tokens| {
        render_token_breakdown_section(
            &format!("{scope}-last-turn"),
            "Last turn tokens",
            tokens,
            cx,
        )
    });

    let session_total_section = (snapshot.completed_turns > 1)
        .then_some(snapshot.session_tokens.as_ref())
        .flatten()
        .map(|tokens| {
            render_token_breakdown_section(
                &format!("{scope}-session-total"),
                &format!("Session total ({} turns)", snapshot.completed_turns),
                tokens,
                cx,
            )
        });

    let no_breakdown_hint =
        (snapshot.last_turn_tokens.is_none() && snapshot.session_tokens.is_none()).then(|| {
            Label::new("Per-turn token breakdown not reported by agent.")
                .id(SharedString::from(format!("{scope}-usage-no-breakdown")))
                .text_xs()
                .text_color(cx.theme().muted_foreground)
        });

    let cost_section = snapshot
        .usage
        .as_ref()
        .and_then(UsageInfo::format_cost)
        .map(|cost_str| {
            v_flex()
                .gap_1p5()
                .child(Separator::horizontal())
                .child(metric_row(
                    format!("{scope}-usage-cost"),
                    "Session cost",
                    cost_str,
                    cx.theme().foreground,
                    cx,
                ))
        });

    let compact_section = snapshot
        .compact_command
        .clone()
        .filter(|_| snapshot.is_connected)
        .map(|cmd_name| {
            let label = format!("Compact context (/{cmd_name})");
            let mut btn = Button::new(SharedString::from(format!("{scope}-usage-compact-btn")))
                .xsmall()
                .w_full()
                .cursor_pointer()
                .icon(Icon::new(IconName::Minimize))
                .label(label)
                .on_click(cx.listener(move |state, _, window, cx| {
                    state.dismiss(window, cx);
                    let cmd = cmd_name.clone();
                    let _ = chat_weak.update(cx, |chat, cx| {
                        chat.insert_slash_command(&cmd, window, cx);
                    });
                }));
            btn = if is_near {
                btn.warning()
            } else {
                btn.outline()
            };
            v_flex().gap_1p5().child(Separator::horizontal()).child(btn)
        });

    v_flex()
        .id(SharedString::from(format!("{scope}-usage-popover-card")))
        .test_support()
        .w(px(284.))
        .gap_2()
        .child(header)
        .when_some(context_section, |d, sec| d.child(sec))
        .when_some(last_turn_section, |d, sec| {
            d.child(Separator::horizontal()).child(sec)
        })
        .when_some(session_total_section, |d, sec| {
            d.child(Separator::horizontal()).child(sec)
        })
        .when_some(no_breakdown_hint, |d, hint| d.child(hint))
        .when_some(cost_section, |d, sec| d.child(sec))
        .when_some(compact_section, |d, sec| d.child(sec))
        .into_any_element()
}

fn render_token_breakdown_section(
    prefix: &str,
    title: &str,
    tokens: &TokenUsageBreakdown,
    cx: &App,
) -> gpui_kit::Div {
    let mut section = v_flex().gap_1().child(
        Label::new(title.to_string())
            .id(SharedString::from(format!("{prefix}-title")))
            .text_xs()
            .font_medium()
            .text_color(cx.theme().muted_foreground),
    );

    section = section
        .child(metric_row(
            format!("{prefix}-input"),
            "Input",
            format_exact_tokens(tokens.input_tokens),
            cx.theme().foreground,
            cx,
        ))
        .child(metric_row(
            format!("{prefix}-output"),
            "Output",
            format_exact_tokens(tokens.output_tokens),
            cx.theme().foreground,
            cx,
        ));

    if let Some(thought) = tokens.thought_tokens.filter(|&v| v > 0) {
        section = section.child(metric_row(
            format!("{prefix}-thought"),
            "Reasoning",
            format_exact_tokens(thought),
            cx.theme().foreground,
            cx,
        ));
    }
    if let Some(cached_read) = tokens.cached_read_tokens.filter(|&v| v > 0) {
        section = section.child(metric_row(
            format!("{prefix}-cache-read"),
            "Cache read",
            format_exact_tokens(cached_read),
            cx.theme().success,
            cx,
        ));
    }
    if let Some(cached_write) = tokens.cached_write_tokens.filter(|&v| v > 0) {
        section = section.child(metric_row(
            format!("{prefix}-cache-write"),
            "Cache write",
            format_exact_tokens(cached_write),
            cx.theme().muted_foreground,
            cx,
        ));
    }

    section.child(metric_row(
        format!("{prefix}-total"),
        "Total",
        format_exact_tokens(tokens.total_tokens),
        cx.theme().foreground,
        cx,
    ))
}

fn metric_row(
    id_prefix: String,
    label: &str,
    value: String,
    value_color: Hsla,
    cx: &App,
) -> gpui_kit::Div {
    h_flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            Label::new(label.to_string())
                .id(SharedString::from(format!("{id_prefix}-lbl")))
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        )
        .child(
            Label::new(value)
                .id(SharedString::from(format!("{id_prefix}-val")))
                .text_xs()
                .text_color(value_color),
        )
}
