//! Workspace chrome rendering (title bar, subagent breadcrumbs/footer, overlays stack,
//! and primary session pane layout).
//!
//! Kept in `src/ui/` so `src/chat/` stays focused on workspace/session coordination rather
//! than assembling GPUI widget trees.

use agentpool_core::services::agent::ConnectionStatus;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement as _, ParentElement as _, Pixels,
    SharedString, StatefulInteractiveElement as _, Styled as _,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, TitleBar, alert::Alert,
        button::*, h_flex, label::Label, message_scroller::MessageScroller, spinner::Spinner,
        tag::Tag,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    ui::{
        agents::render_connect_bar,
        composer::render_composer,
        overlays::{
            render_agent_stderr_tail, render_auth_card, render_elicitation_card,
            render_message_queue_bar, render_permission_bar, render_plan_bar,
        },
        transcript::{render_empty_state, render_entry, render_transcript_search_bar},
    },
};

#[inline(never)]
pub(crate) fn render_title_bar(
    chat: &ChatAI,
    viewport_width: Pixels,
    cx: &mut Context<ChatAI>,
) -> AnyElement {
    let conn = chat.active_connection();
    let active_title = conn
        .active_session()
        .thread
        .read(cx)
        .title()
        .map(str::to_string);
    let is_connected = conn.is_connected();
    let is_auth_required = conn.is_auth_required();
    let can_logout = conn.can_logout();
    let can_llm_providers = conn.capabilities.can_llm_providers;

    let title_text = match &conn.status {
        ConnectionStatus::Disconnected => "AgentPool (ACP v2)".to_string(),
        ConnectionStatus::Connecting(cmd) => format!("Connecting: {cmd}..."),
        ConnectionStatus::AuthRequired {
            agent_name,
            agent_version,
            ..
        } => match agent_version {
            Some(ver) => format!("{agent_name} v{ver} (Sign in required)"),
            None => format!("{agent_name} (Sign in required)"),
        },
        ConnectionStatus::Connected {
            agent_name,
            agent_version,
            ..
        } => {
            let base = match agent_version {
                Some(ver) => format!("{agent_name} v{ver}"),
                None => agent_name.clone(),
            };
            match active_title {
                Some(t) if !t.trim().is_empty() => format!("{base} — {t}"),
                _ => base,
            }
        }
    };

    let sidebar_toggle = Button::new("toggle-sidebar")
        .icon(Icon::new(if chat.sidebar_open {
            IconName::PanelLeftClose
        } else {
            IconName::PanelLeftOpen
        }))
        .small()
        .ghost()
        .cursor_pointer()
        .tooltip(if chat.sidebar_open {
            "Hide sessions sidebar"
        } else {
            "Show sessions sidebar"
        })
        .on_click(cx.listener(ChatAI::toggle_sidebar));

    let theme_toggle = Button::new("theme-mode")
        .map(|this| {
            if cx.theme().mode.is_dark() {
                this.icon(Icon::empty().path("icons/sun.svg"))
            } else {
                this.icon(Icon::empty().path("icons/moon.svg"))
            }
        })
        .small()
        .tooltip("Change mode")
        .ghost()
        .cursor_pointer()
        .on_click(cx.listener(ChatAI::change_mode));

    let new_session_btn = Button::new("new-session")
        .icon(Icon::empty().path("icons/square-pen.svg"))
        .tooltip("New ACP session")
        .small()
        .ghost()
        .cursor_pointer()
        .on_click(cx.listener(ChatAI::new_session));

    let logout_btn = Button::new("logout-agent")
        .small()
        .outline()
        .cursor_pointer()
        .label("Sign out")
        .on_click(cx.listener(ChatAI::on_logout_click));

    let disconnect_btn = Button::new("disconnect-agent")
        .small()
        .outline()
        .cursor_pointer()
        .label("Disconnect")
        .on_click(cx.listener(ChatAI::on_connect_click));

    let palette_btn = Button::new("open-command-palette")
        .icon(Icon::new(IconName::Search))
        .small()
        .ghost()
        .cursor_pointer()
        .tooltip("Command Palette (Cmd+K / Ctrl+K)")
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_command_palette(window, cx);
        }));

    let files_panel_btn = Button::new("toggle-files-panel")
        .icon(Icon::new(IconName::Folder))
        .small()
        .ghost()
        .cursor_pointer()
        .tooltip("Project Files (Cmd/Ctrl+Shift+E)")
        .on_click(cx.listener(|this, _, window, cx| {
            this.toggle_files_panel(window, cx);
        }));

    let changes_panel_btn = Button::new("toggle-changes-panel")
        .icon(Icon::new(gpui_kit::assets::IconName::FileCode))
        .small()
        .ghost()
        .cursor_pointer()
        .tooltip("Git Changes (Cmd/Ctrl+Shift+G)")
        .on_click(cx.listener(|this, _, window, cx| {
            this.toggle_changes_panel(window, cx);
        }));

    let setup_btn = Button::new("open-session-setup")
        .icon(Icon::new(IconName::FolderOpen))
        .small()
        .outline()
        .cursor_pointer()
        .label("Context")
        .tooltip("Configure additional directories, system prompt & MCP servers")
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_session_setup_sheet(window, cx);
        }));

    let agents_btn = Button::new("open-agents-manager")
        .icon(Icon::new(IconName::Bot))
        .small()
        .outline()
        .cursor_pointer()
        .label("Agents")
        .tooltip("Manage saved ACP agents & browse ACP Registry")
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_agents_manager_sheet(window, cx);
        }));

    let providers_btn = Button::new("open-llm-providers")
        .icon(Icon::new(IconName::Settings2))
        .small()
        .outline()
        .cursor_pointer()
        .label("Providers")
        .tooltip("Configure LLM provider endpoints & headers (providers/*)")
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_providers_sheet(window, cx);
        }));

    let settings_btn = Button::new("open-settings")
        .icon(Icon::new(IconName::Settings))
        .small()
        .ghost()
        .cursor_pointer()
        .tooltip("Application settings")
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_settings_sheet(window, cx);
        }));

    TitleBar::new()
        .child(
            h_flex()
                .w_full()
                .max_w((viewport_width - px(8.0)).max(px(320.0)))
                .min_w_0()
                .overflow_hidden()
                .py_1()
                .pr_1()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .items_center()
                        .gap_1()
                        .child(sidebar_toggle)
                        .child(
                            div().flex_1().w_full().min_w_0().overflow_hidden().child(
                                Label::new(title_text)
                                    .id("header-title")
                                    .w_full()
                                    .truncate(),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .pr(px(5.0))
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(palette_btn)
                        .child(files_panel_btn)
                        .child(changes_panel_btn)
                        .child(setup_btn)
                        .child(agents_btn)
                        .when(is_connected && can_llm_providers, |d| {
                            d.child(providers_btn)
                        })
                        .when(is_connected, |d| d.child(new_session_btn))
                        .when(can_logout, |d| d.child(logout_btn))
                        .when(is_connected || is_auth_required, |d| {
                            d.child(disconnect_btn)
                        })
                        .child(settings_btn)
                        .child(theme_toggle),
                ),
        )
        .into_any_element()
}

#[inline(never)]
fn render_subagent_chrome(
    chat: &ChatAI,
    sub_sid: &str,
    cx: &mut Context<ChatAI>,
) -> (AnyElement, AnyElement) {
    let root = chat.active_thread_entity().read(cx);
    let crumbs = root.breadcrumb_path(sub_sid).unwrap_or_else(|| {
        vec![
            (String::new(), "Main session".to_string()),
            (sub_sid.to_string(), sub_sid.to_string()),
        ]
    });
    let parent_sub_id = root.find_parent_subagent_id(sub_sid);
    let viewed = chat.viewed_thread(root);
    let is_running = viewed.is_running();
    let requires_action = viewed.requires_action();
    let can_cancel = viewed.can_cancel();
    let description = viewed.description().map(str::to_string);
    let cancel_sid = sub_sid.to_string();

    let mut crumb_row = h_flex().items_center().gap_1().flex_wrap().min_w_0();
    let last_ix = crumbs.len().saturating_sub(1);
    for (ix, (cid, label)) in crumbs.into_iter().enumerate() {
        if ix > 0 {
            crumb_row = crumb_row.child(
                Icon::new(IconName::ChevronRight)
                    .xsmall()
                    .text_color(cx.theme().muted_foreground),
            );
        }
        if ix == last_ix {
            crumb_row = crumb_row.child(
                Label::new(label)
                    .id(("subagent-crumb-active", ix))
                    .text_xs(),
            );
        } else {
            let target = if ix == 0 { None } else { Some(cid) };
            crumb_row = crumb_row.child(
                Button::new(SharedString::from(format!("subagent-crumb-{ix}")))
                    .xsmall()
                    .outline()
                    .cursor_pointer()
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.inspect_subagent(target.clone(), cx);
                    })),
            );
        }
    }

    let status_tag = if requires_action {
        Tag::warning().outline().xsmall().child("Needs action")
    } else if is_running {
        Tag::info().outline().xsmall().child("Running")
    } else {
        Tag::secondary().outline().xsmall().child("Idle")
    };

    let split_conn = chat.active_connection_id;
    let split_root_sid = chat
        .active_connection()
        .active_session_id()
        .map(str::to_string);
    let split_sub_sid = sub_sid.to_string();

    let back_target = parent_sub_id.clone();
    let header_bar = div()
        .id("subagent-breadcrumb-bar")
        .mb_2()
        .px_3()
        .py_2()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .flex()
        .flex_col()
        .gap_1()
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .min_w_0()
                        .child(
                            Button::new("subagent-back-to-parent")
                                .xsmall()
                                .outline()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::ArrowLeft))
                                .label("Back")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.inspect_subagent(back_target.clone(), cx);
                                })),
                        )
                        .when(is_running && !requires_action, |r| {
                            r.child(Spinner::new().xsmall())
                        })
                        .child(crumb_row)
                        .child(status_tag),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .when_some(split_root_sid, |r, root_sid| {
                            r.child(
                                Button::new("subagent-view-split")
                                    .xsmall()
                                    .outline()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::LayoutDashboard))
                                    .label("Open in split")
                                    .tooltip("Pin this subagent in a side-by-side split pane")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_session_in_split(
                                            split_conn,
                                            root_sid.clone(),
                                            Some(split_sub_sid.clone()),
                                            window,
                                            cx,
                                        );
                                        this.inspect_subagent(None, cx);
                                    })),
                            )
                        })
                        .when(can_cancel && is_running, |r| {
                            r.child(
                                Button::new("subagent-view-cancel")
                                    .xsmall()
                                    .danger()
                                    .cursor_pointer()
                                    .label("Cancel subagent")
                                    .tooltip(
                                        "Cancel this subagent's current work (session/cancel)",
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cancel_subagent(cancel_sid.clone(), cx);
                                    })),
                            )
                        }),
                ),
        )
        .when_some(description.filter(|d| !d.trim().is_empty()), |d, desc| {
            d.child(
                Label::new(desc)
                    .id("subagent-view-desc")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            )
        })
        .into_any_element();

    let footer_back = parent_sub_id;
    let readonly_footer = div()
        .id("subagent-readonly-footer")
        .px_3()
        .py_2()
        .rounded_xl()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            h_flex()
                .items_center()
                .gap_1p5()
                .child(Icon::new(IconName::Bot).xsmall())
                .child(
                    Label::new(
                        "Inspecting subagent session (read-only) — prompts are sent to the parent session.",
                    )
                    .id("subagent-readonly-label")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
                ),
        )
        .child(
            Button::new("subagent-return-parent")
                .xsmall()
                .outline()
                .cursor_pointer()
                .label("Return to parent")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.inspect_subagent(footer_back.clone(), cx);
                })),
        )
        .into_any_element();

    (header_bar, readonly_footer)
}

#[inline(never)]
fn render_overlays_stack(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Option<AnyElement> {
    let last_error = chat.active_connection().last_error.clone();
    let stderr_tail = render_agent_stderr_tail(chat, cx);
    let auth_card = render_auth_card(chat, cx);
    let permission_bar = render_permission_bar(chat, cx);
    let elicitation_card = render_elicitation_card(chat, cx);
    let plan_bar = render_plan_bar(chat, cx);
    let queue_bar = render_message_queue_bar(chat, cx);

    let has_overlays = last_error.is_some()
        || auth_card.is_some()
        || permission_bar.is_some()
        || elicitation_card.is_some()
        || plan_bar.is_some()
        || queue_bar.is_some();

    has_overlays.then(|| {
        div()
            .id("workspace-overlays-stack")
            .flex_shrink_0()
            .max_h(px(340.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .when_some(last_error, |d, err| {
                d.child(div().mb_2().child(Alert::error("acp-error", err)))
            })
            .when_some(stderr_tail, |d, tail| d.child(tail))
            .when_some(auth_card, |d, card| d.child(card))
            .when_some(permission_bar, |d, bar| d.child(bar))
            .when_some(elicitation_card, |d, card| d.child(card))
            .when_some(plan_bar, |d, bar| d.child(bar))
            .when_some(queue_bar, |d, bar| d.child(bar))
            .into_any_element()
    })
}

/// Render the Primary session pane (used by `SessionPanel` inside `DockArea::Center`).
pub(crate) fn render_primary_session_pane(
    chat: &ChatAI,
    cx: &mut Context<ChatAI>,
) -> AnyElement {
    let transcript_scope = chat.active_transcript_scope();
    let conn = chat.active_connection();
    let active = conn.active_session();
    let items_len = active.viewed_thread(active.thread.read(cx)).entries().len();
    let viewed_subagent_id = active.viewed_subagent_id.clone();
    let active_scroller = active.scroller.clone();
    let show_connect_bar = !conn.is_connected() && !conn.is_auth_required();

    let connect_bar = show_connect_bar.then(|| render_connect_bar(chat, cx));
    let search_bar = render_transcript_search_bar(chat, cx);
    let empty_content = (items_len == 0).then(|| render_empty_state(chat, cx));
    let overlays_stack = render_overlays_stack(chat, cx);
    let (subagent_header, subagent_footer) = match viewed_subagent_id.as_deref() {
        Some(sub_sid) => {
            let (h, f) = render_subagent_chrome(chat, sub_sid, cx);
            (Some(h), Some(f))
        }
        None => (None, None),
    };
    let composer = viewed_subagent_id
        .is_none()
        .then(|| render_composer(chat, cx));

    let scroller_id: SharedString = format!("chat-scroller-{transcript_scope}").into();
    div()
        .p_2()
        .v_flex()
        .flex_grow(1.0)
        .min_w_0()
        .min_h_0()
        .size_full()
        .overflow_hidden()
        .when_some(connect_bar, |d, bar| d.child(bar))
        .when_some(subagent_header, |d, bar| d.child(bar))
        .when_some(search_bar, |d, bar| d.child(bar))
        .when_some(empty_content, |d, empty| d.child(empty))
        .when(items_len > 0, |d| {
            d.child(
                div()
                    .p_2()
                    .flex_grow(1.0)
                    .min_h_0()
                    .size_full()
                    .flex()
                    .child(
                        MessageScroller::new(
                            scroller_id,
                            active_scroller,
                            cx.processor(|this, ix, _window, cx| render_entry(this, ix, cx)),
                        )
                        .with_bottom_fade(cx.theme().background)
                        .size_full(),
                    ),
            )
        })
        .when_some(overlays_stack, |d, stack| d.child(stack))
        .when_some(subagent_footer, |d, footer| d.child(footer))
        .when_some(composer, |d, c| d.child(c))
        .into_any_element()
}
