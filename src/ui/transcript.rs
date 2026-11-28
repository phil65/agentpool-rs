//! Transcript rendering for [`crate::thread::ThreadEntry`] items and empty state.

use gpui_kit::{
    AnyElement, ClipboardItem, Context, Div, Hsla, InteractiveElement as _, IntoElement as _,
    ObjectFit, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, TestSupportExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, alert::Alert,
        attachment::{Attachment, AttachmentContent, AttachmentTitle},
        button::*,
        clipboard::Clipboard,
        collapsible::Collapsible,
        diff::Diff,
        h_flex,
        input::Input,
        label::Label,
        marker::{Marker, MarkerContent, MarkerLoadingStyle},
        scroll::ScrollableElement as _,
        spinner::Spinner,
        tag::Tag,
        text::TextView,
    },
    div, img,
    prelude::FluentBuilder as _,
    px, rgb,
};

use crate::{
    chat::ChatAI,
    mermaid::MermaidPlugin,
    services::agent::ToolCallBlock,
    thread::{
        AcpThread, AssistantChunk, AssistantMessage, CachedText, CompactionEntry,
        SessionMessageEntry, TerminalColor, TerminalLine, ThreadEntry, ToolCallEntry, UserMessage,
        total_match_count,
    },
};

/// Maximum tail lines rendered as GPUI DOM rows in a single terminal card.
/// Full scrollback remains available via the lazy Copy action.
const MAX_RENDERED_TERMINAL_LINES: usize = 200;

pub(crate) fn render_transcript_search_bar(
    chat: &ChatAI,
    cx: &mut Context<ChatAI>,
) -> Option<AnyElement> {
    let session = chat.active_session();
    if !session.search_open {
        return None;
    }

    let match_count = session.search_matches.len();
    let total_hits = total_match_count(&session.search_matches);
    let has_query = !session.search_query.trim().is_empty();
    let status_text = if !has_query {
        String::new()
    } else if match_count == 0 {
        "No matches".to_string()
    } else {
        let current = session.search_cursor + 1;
        if total_hits == match_count {
            format!("{current} / {match_count}")
        } else {
            format!("{current} / {match_count} ({total_hits} hits)")
        }
    };

    Some(
        div()
            .id("transcript-search-bar")
            .test_support()
            .mb_2()
            .px_2p5()
            .py_1p5()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .flex()
            .items_center()
            .gap_1p5()
            .child(
                Icon::new(IconName::Search)
                    .small()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .flex_grow(1.0)
                    .min_w_0()
                    .child(Input::new(&session.search_input).small().cleanable(true)),
            )
            .when(!status_text.is_empty(), |d| {
                d.child(
                    Label::new(status_text)
                        .id("transcript-search-status")
                        .text_xs()
                        .text_color(if match_count == 0 {
                            cx.theme().warning
                        } else {
                            cx.theme().muted_foreground
                        })
                        .px_1(),
                )
            })
            .child(
                Button::new("transcript-search-prev")
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::ChevronUp))
                    .tooltip("Previous match (Shift+Enter)")
                    .disabled(match_count == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.step_transcript_search(false, cx);
                    })),
            )
            .child(
                Button::new("transcript-search-next")
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::ChevronDown))
                    .tooltip("Next match (Enter)")
                    .disabled(match_count == 0)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.step_transcript_search(true, cx);
                    })),
            )
            .child(
                Button::new("transcript-search-close")
                    .xsmall()
                    .ghost()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::Close))
                    .tooltip("Close search (Esc)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_transcript_search(window, cx);
                    })),
            )
            .into_any_element(),
    )
}

pub(crate) fn render_entry(chat: &ChatAI, ix: usize, cx: &mut Context<ChatAI>) -> AnyElement {
    let scope = chat.active_transcript_scope();
    let view_scope = chat.active_session().viewed_scope_key();
    let search_match = chat.active_session().entry_search_match(ix);
    let root = chat.active_thread_entity().read(cx);
    let viewed = chat.viewed_thread(root);
    let Some(entry) = viewed.entries().get(ix) else {
        return div().into_any_element();
    };

    let elem = match entry {
        ThreadEntry::User(user) => render_user(&scope, ix, user, cx),
        ThreadEntry::Assistant(msg) => render_assistant(chat, &scope, view_scope, ix, msg, cx),
        ThreadEntry::ToolCall(tc) => {
            render_tool_call(chat, root, viewed, &scope, view_scope, ix, tc, cx)
        }
        ThreadEntry::SessionMessage(msg) => render_session_message(root, &scope, ix, msg, cx),
        ThreadEntry::Compaction(comp) => render_compaction(chat, &scope, view_scope, ix, comp, cx),
        ThreadEntry::Notice(notice) => render_notice(ix, &notice.content, cx),
        ThreadEntry::Error(err) => render_error(ix, &err.content),
    };

    let mut wrapper = div().id(("chat-entry", ix)).p_1();
    if let Some((hits, is_active)) = search_match {
        let hit_label = if hits == 1 {
            "1 match".to_string()
        } else {
            format!("{hits} matches")
        };
        let badge = if is_active {
            Tag::primary().xsmall().child(hit_label)
        } else {
            Tag::secondary().outline().xsmall().child(hit_label)
        };
        wrapper = wrapper.child(
            div()
                .id(("chat-entry-match", ix))
                .test_support()
                .rounded_lg()
                .border_1()
                .border_color(if is_active {
                    cx.theme().accent
                } else {
                    cx.theme().accent.opacity(0.45)
                })
                .bg(if is_active {
                    cx.theme().accent.opacity(0.08)
                } else {
                    cx.theme().accent.opacity(0.03)
                })
                .p_1()
                .flex()
                .flex_col()
                .gap_1()
                .child(h_flex().justify_end().px_1().child(badge))
                .child(elem),
        );
    } else {
        wrapper = wrapper.child(elem);
    }

    wrapper.into_any_element()
}

pub(crate) fn render_empty_state(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Div {
    let conn = chat.active_connection();
    let is_connected = conn.is_connected();
    let is_connecting = conn.is_connecting();
    let is_auth_required = conn.is_auth_required();
    let session = chat.active_session();
    let viewing_subagent = session.viewed_subagent_id.is_some();
    let (is_replaying, viewed_running) = {
        let root = session.thread.read(cx);
        let viewed = session.viewed_thread(root);
        (root.is_replaying(), viewed.is_running())
    };

    div()
        .flex()
        .flex_col()
        .flex_grow(1.0)
        .min_h_0()
        .justify_center()
        .items_center()
        .gap_3()
        .p_6()
        .when(!is_connected && !is_connecting && !is_auth_required, |d| {
            d.child(
                Label::new(
                    "Enter an ACP v2 agent command above (or pass --agent / ACP_AGENT) to start.",
                )
                .id("empty-offline-hint")
                .text_sm()
                .text_color(cx.theme().muted_foreground),
            )
        })
        .when(is_connected && is_replaying, |d| {
            d.child(
                Label::new("Replaying session history...")
                    .id("empty-replaying")
                    .text_sm()
                    .text_color(cx.theme().muted_foreground),
            )
        })
        .when(is_connected && !is_replaying && viewing_subagent, |d| {
            d.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .when(viewed_running, |r| r.child(Spinner::new().xsmall()))
                    .when(!viewed_running, |r| r.child(Icon::new(IconName::Bot).small()))
                    .child(
                        Label::new(if viewed_running {
                            "Subagent is running — waiting for output..."
                        } else {
                            "This subagent session has no messages yet."
                        })
                        .id("empty-subagent-hint")
                        .text_sm()
                        .text_color(cx.theme().muted_foreground),
                    ),
            )
        })
        .when(is_connected && !is_replaying && !viewing_subagent, |d| {
            d.child(
                div()
                    .flex()
                    .w_full()
                    .gap_2()
                    .justify_start()
                    .items_center()
                    .child(Icon::empty().path("icons/pencil-line.svg"))
                    .child(
                        Label::new("Connected over ACP v2 — ask anything")
                            .id("empty-connected-hint"),
                    ),
            )
        })
}

fn render_assistant(
    chat: &ChatAI,
    scope: &str,
    view_scope: &str,
    ix: usize,
    msg: &AssistantMessage,
    cx: &Context<ChatAI>,
) -> Div {
    let mut container = div().flex().flex_col().gap_2();

    for (chunk_ix, chunk) in msg.chunks.iter().enumerate() {
        match chunk {
            AssistantChunk::Thought { content, .. } => {
                let expanded = chat
                    .active_session()
                    .entry_view_state
                    .is_thinking_expanded(view_scope, ix, chunk_ix);
                let is_streaming = chat
                    .active_session()
                    .entry_view_state
                    .is_actively_streaming_thought(view_scope, ix, chunk_ix);
                let btn_id: SharedString = format!("thought-toggle-{ix}-{chunk_ix}").into();
                let marker_id: SharedString = format!("thought-marker-{ix}-{chunk_ix}").into();

                let header = h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        Marker::new()
                            .id(marker_id)
                            .loading(is_streaming)
                            .with_loading_style(MarkerLoadingStyle::Shimmer)
                            .content(MarkerContent::new().text(if is_streaming {
                                "Thinking..."
                            } else {
                                "Thought"
                            })),
                    )
                    .child(
                        Button::new(btn_id)
                            .outline()
                            .xsmall()
                            .cursor_pointer()
                            .label(if expanded { "Hide" } else { "Show" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_thinking_block(ix, chunk_ix, cx);
                            })),
                    );

                let has_body = !content.trim().is_empty();
                let show_body = expanded && has_body;
                let mut collapsible = Collapsible::new().open(show_body).child(header);
                if show_body {
                    let md_id: SharedString = format!("thought-{scope}-{ix}-{chunk_ix}").into();
                    collapsible = collapsible.content(
                        div().pt_1().child(
                            TextView::markdown(md_id, SharedString::new(content.as_arc_str()))
                                .selectable(true),
                        ),
                    );
                }

                let block = div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(cx.theme().muted)
                    .text_color(cx.theme().muted_foreground)
                    .child(collapsible);

                container = container.child(block);
            }
            AssistantChunk::Text { content, .. } => {
                let md_id: SharedString = format!("chat-{scope}-{ix}-{chunk_ix}").into();
                container = container.child(
                    div().p_2().child(
                        TextView::markdown(md_id, SharedString::new(content.as_arc_str()))
                            .selectable(true)
                            .plugin(MermaidPlugin),
                    ),
                );
            }
            AssistantChunk::Image {
                image_key,
                mime_type,
                decoded_bytes,
                ..
            } => {
                container = container.child(render_inline_image(
                    chat,
                    ix,
                    chunk_ix,
                    *image_key,
                    mime_type,
                    decoded_bytes.as_deref(),
                    cx,
                ));
            }
        }
    }

    let has_text = msg
        .chunks
        .iter()
        .any(|c| matches!(c, AssistantChunk::Text { content, .. } if !content.trim().is_empty()));
    if has_text {
        let chat_entity = cx.entity().clone();
        container = container.child(
            h_flex()
                .px_2()
                .justify_end()
                .child(
                    Clipboard::new(SharedString::from(format!("assistant-copy-{ix}")))
                        .xsmall()
                        .tooltip("Copy response Markdown")
                        .accessibility_label("Copy response")
                        .value_fn(move |_window, cx| {
                            let chat = chat_entity.read(cx);
                            let root = chat.active_thread_entity().read(cx);
                            let viewed = chat.viewed_thread(root);
                            let joined = match viewed.entries().get(ix) {
                                Some(ThreadEntry::Assistant(a)) => a
                                    .chunks
                                    .iter()
                                    .filter_map(|c| match c {
                                        AssistantChunk::Text { content, .. }
                                            if !content.is_empty() =>
                                        {
                                            Some(content.as_ref())
                                        }
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n\n"),
                                _ => String::new(),
                            };
                            SharedString::from(joined)
                        }),
                ),
        );
    }

    container
}

fn render_inline_image(
    chat: &ChatAI,
    ix: usize,
    chunk_ix: usize,
    image_key: u64,
    mime_type: &str,
    decoded_bytes: Option<&[u8]>,
    cx: &Context<ChatAI>,
) -> Div {
    if let Some(image) = chat
        .active_session()
        .cached_image(image_key, mime_type, decoded_bytes)
    {
        let img_for_click = image.clone();
        let ext = image.format().extension();
        let title = format!("Inline Image ({mime_type})");
        let filename = format!("image-{image_key}.{ext}");
        let card_id: SharedString = format!("assistant-img-{ix}-{chunk_ix}").into();
        return div().p_2().child(
            div()
                .id(card_id)
                .test_support()
                .cursor_pointer()
                .p_1()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().border)
                .hover(|s| s.border_color(cx.theme().accent))
                .overflow_hidden()
                .on_click(move |_, window, cx| {
                    crate::ui::lightbox::open_image_lightbox(
                        title.clone(),
                        img_for_click.clone(),
                        filename.clone(),
                        window,
                        cx,
                    );
                })
                .child(
                    img(image)
                        .max_w(px(480.))
                        .max_h(px(360.))
                        .object_fit(ObjectFit::Contain),
                ),
        );
    }

    div().px_2().py_1().child(
        Label::new(format!("[image: {mime_type}]"))
            .id(SharedString::from(format!(
                "assistant-img-fallback-{ix}-{chunk_ix}"
            )))
            .text_xs()
            .text_color(cx.theme().muted_foreground),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_tool_call(
    chat: &ChatAI,
    root: &AcpThread,
    viewed: &AcpThread,
    scope: &str,
    view_scope: &str,
    ix: usize,
    tc: &ToolCallEntry,
    cx: &Context<ChatAI>,
) -> Div {
    let default_open = tc.blocks.iter().any(|b| {
        matches!(
            b,
            ToolCallBlock::Terminal { .. } | ToolCallBlock::SubagentSession { .. }
        )
    });
    let expanded = chat
        .active_session()
        .entry_view_state
        .is_tool_call_expanded(view_scope, &tc.id, default_open);
    let has_content = tc.has_content();
    let show_body = expanded && has_content;
    let is_running = tc.is_running();
    let toggle_id: SharedString = format!("tool-toggle-{ix}").into();
    let cancel_btn_id: SharedString = format!("tool-cancel-{ix}").into();
    let marker_id: SharedString = format!("tool-marker-{ix}").into();
    let tool_id_for_toggle = tc.id.clone();
    let tool_id_for_cancel = tc.id.clone();

    let header = h_flex()
        .justify_between()
        .items_center()
        .gap_2()
        .child(
            h_flex()
                .items_center()
                .gap_1p5()
                .min_w_0()
                .child(
                    Marker::new()
                        .id(marker_id)
                        .loading(is_running)
                        .with_loading_style(MarkerLoadingStyle::Spinner)
                        .content(MarkerContent::new().text(tc.title.clone())),
                )
                .when_some(tc.kind.clone(), |d, kind| {
                    d.child(Tag::secondary().xsmall().child(kind))
                }),
        )
        .child(
            h_flex()
                .gap_1p5()
                .items_center()
                .flex_shrink_0()
                .child(
                    Label::new(tc.status.clone())
                        .id(("tool-status", ix))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .when(tc.cancellable && is_running, |d| {
                    d.child(
                        Button::new(cancel_btn_id)
                            .danger()
                            .xsmall()
                            .cursor_pointer()
                            .label("Cancel")
                            .tooltip("Cancel this tool call (tool_call/cancel)")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.cancel_tool_call(tool_id_for_cancel.clone(), cx);
                            })),
                    )
                })
                .when(has_content, |d| {
                    d.child(
                        Button::new(toggle_id)
                            .outline()
                            .xsmall()
                            .cursor_pointer()
                            .label(if expanded { "Hide" } else { "Details" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_tool_call(ix, &tool_id_for_toggle, default_open, cx);
                            })),
                    )
                }),
        );

    let locations_row = (!tc.locations.is_empty()).then(|| {
        let mut row = h_flex().pt_1().gap_1().flex_wrap().items_center();
        for (loc_ix, loc) in tc.locations.iter().enumerate() {
            let loc_path = loc.path.clone();
            let loc_line = loc.line;
            let tooltip = loc.path.display().to_string();
            row = row.child(
                Button::new(SharedString::from(format!("tool-{ix}-loc-{loc_ix}")))
                    .xsmall()
                    .outline()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::FileText))
                    .label(loc.display_label())
                    .tooltip(format!("Open {tooltip} in read-only editor"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_file_location(loc_path.clone(), loc_line, window, cx);
                    })),
            );
        }
        row
    });

    let header_block = div()
        .flex()
        .flex_col()
        .child(header)
        .when_some(locations_row, |d, row| d.child(row));

    let mut collapsible = Collapsible::new().open(show_body).child(header_block);

    // Skip constructing expensive body subtrees (TextView, Diff, Terminal DOM) while collapsed.
    if show_body {
        let mut body = div().pt_2().flex().flex_col().gap_2();
        let mut rendered_diff_entity = false;

        for (block_ix, block) in tc.blocks.iter().enumerate() {
            match block {
                ToolCallBlock::Text(text) => {
                    let md_id: SharedString = format!("tool-{scope}-{ix}-text-{block_ix}").into();
                    body = body.child(TextView::markdown(md_id, text.clone()).selectable(true));
                }
                ToolCallBlock::Diff {
                    patch,
                    changed_files,
                } => {
                    if let Some((_, diff_state)) = chat.active_session().diff_states.get(&tc.id) {
                        if !rendered_diff_entity {
                            rendered_diff_entity = true;
                            body = body.child(
                                div()
                                    .h(px(280.))
                                    .w_full()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .child(Diff::new(diff_state).header_visible(true)),
                            );
                        }
                    } else if let Some(patch_text) = patch {
                        let md_id: SharedString =
                            format!("tool-{scope}-{ix}-diff-{block_ix}").into();
                        body = body.child(
                            TextView::markdown(md_id, format!("```diff\n{patch_text}\n```"))
                                .selectable(true),
                        );
                    } else {
                        body = body.child(
                            Label::new(format!("Updated {changed_files} file(s)"))
                                .id(SharedString::from(format!(
                                    "tool-diff-summary-{ix}-{block_ix}"
                                )))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        );
                    }
                }
                ToolCallBlock::Terminal { terminal_id } => {
                    body = body.child(render_terminal_block(
                        viewed,
                        ix,
                        block_ix,
                        terminal_id,
                        cx,
                    ));
                }
                ToolCallBlock::SubagentSession { session_id } => {
                    body = body.child(render_subagent_block(root, ix, block_ix, session_id, cx));
                }
            }
        }

        if let Some(raw_in) = &tc.raw_input {
            let md_id: SharedString = format!("tool-{scope}-{ix}-raw-in").into();
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        Label::new("Input")
                            .id(("tool-raw-in-label", ix))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        TextView::markdown(md_id, format!("```json\n{raw_in}\n```"))
                            .selectable(true),
                    ),
            );
        }

        if let Some(raw_out) = &tc.raw_output {
            let md_id: SharedString = format!("tool-{scope}-{ix}-raw-out").into();
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        Label::new("Output")
                            .id(("tool-raw-out-label", ix))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        TextView::markdown(md_id, format!("```json\n{raw_out}\n```"))
                            .selectable(true),
                    ),
            );
        }

        collapsible = collapsible.content(body);
    }

    div()
        .p_2()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .rounded_md()
        .child(collapsible)
}

fn render_subagent_block(
    root: &AcpThread,
    entry_ix: usize,
    block_ix: usize,
    session_id: &str,
    cx: &Context<ChatAI>,
) -> Div {
    let info = root.find_thread(session_id).map(|sub| {
        (
            sub.subagent_display_title(),
            sub.description().map(str::to_string),
            sub.is_running(),
            sub.requires_action(),
            sub.can_cancel(),
            sub.entries().len(),
        )
    });

    let (title, description, is_running, requires_action, can_cancel, entry_count) = info
        .unwrap_or_else(|| {
            (
                format!("Subagent {}", session_id.chars().take(12).collect::<String>()),
                None,
                false,
                false,
                false,
                0,
            )
        });

    let inspect_sid = session_id.to_string();
    let cancel_sid = session_id.to_string();

    let status_tag = if requires_action {
        Tag::warning().outline().xsmall().child("Needs action")
    } else if is_running {
        Tag::info().outline().xsmall().child("Running")
    } else {
        Tag::secondary().outline().xsmall().child("Idle")
    };

    let mut card = div()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().background)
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
                        .when(is_running && !requires_action, |r| {
                            r.child(Spinner::new().xsmall())
                        })
                        .when(!is_running || requires_action, |r| {
                            r.child(Icon::new(IconName::Bot).xsmall())
                        })
                        .child(
                            Label::new(title)
                                .id(SharedString::from(format!(
                                    "tool-sub-title-{entry_ix}-{block_ix}"
                                )))
                                .text_xs(),
                        )
                        .child(status_tag)
                        .when(entry_count > 0, |r| {
                            r.child(
                                Label::new(format!(
                                    "{entry_count} {}",
                                    if entry_count == 1 { "item" } else { "items" }
                                ))
                                .id(SharedString::from(format!(
                                    "tool-sub-count-{entry_ix}-{block_ix}"
                                )))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                            )
                        }),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .when(can_cancel && is_running, |r| {
                            r.child(
                                Button::new(SharedString::from(format!(
                                    "tool-{entry_ix}-sub-{block_ix}-cancel"
                                )))
                                .danger()
                                .xsmall()
                                .cursor_pointer()
                                .label("Cancel")
                                .tooltip("Cancel this subagent (session/cancel)")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.cancel_subagent(cancel_sid.clone(), cx);
                                })),
                            )
                        })
                        .child(
                            Button::new(SharedString::from(format!(
                                "tool-{entry_ix}-sub-{block_ix}-inspect"
                            )))
                            .outline()
                            .xsmall()
                            .cursor_pointer()
                            .icon(Icon::new(IconName::ChevronRight))
                            .label("Inspect")
                            .tooltip("Inspect subagent transcript")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.inspect_subagent(Some(inspect_sid.clone()), cx);
                            })),
                        ),
                ),
        );

    if let Some(desc) = description.filter(|d| !d.trim().is_empty()) {
        card = card.child(
            Label::new(desc)
                .id(SharedString::from(format!(
                    "tool-sub-desc-{entry_ix}-{block_ix}"
                )))
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        );
    }

    card
}

fn render_session_message(
    root: &AcpThread,
    scope: &str,
    ix: usize,
    msg: &SessionMessageEntry,
    cx: &Context<ChatAI>,
) -> Div {
    let resolve_label = |sid: &str| -> String {
        if let Some(t) = root.find_thread(sid) {
            if root.session_id() == Some(sid) {
                t.title()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| "Main session".to_string())
            } else {
                t.subagent_display_title()
            }
        } else {
            sid.chars().take(12).collect()
        }
    };

    let direction_label = match (&msg.sender_session_id, &msg.recipient_session_id) {
        (Some(s), Some(r)) => format!("{} -> {}", resolve_label(s), resolve_label(r)),
        (Some(s), None) => format!("From {}", resolve_label(s)),
        (None, Some(r)) => format!("To {}", resolve_label(r)),
        (None, None) => "Session message".to_string(),
    };

    let md_id: SharedString = format!("session-msg-{scope}-{ix}").into();
    div()
        .p_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().muted)
        .flex()
        .flex_col()
        .gap_1()
        .child(
            h_flex()
                .items_center()
                .gap_1p5()
                .child(Icon::new(IconName::Bot).xsmall())
                .child(Tag::info().outline().xsmall().child("Delegation"))
                .child(
                    Label::new(direction_label)
                        .id(("session-msg-dir", ix))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                ),
        )
        .when(!msg.content.trim().is_empty(), |d| {
            d.child(
                TextView::markdown(md_id, SharedString::new(msg.content.as_arc_str()))
                    .selectable(true)
                    .plugin(MermaidPlugin),
            )
        })
}

fn render_terminal_block(
    viewed: &AcpThread,
    entry_ix: usize,
    block_ix: usize,
    terminal_id: &str,
    cx: &Context<ChatAI>,
) -> Div {
    let Some(term) = viewed.terminal(terminal_id) else {
        return div()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(rgb(0x111318))
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(Icon::new(IconName::SquareTerminal).xsmall())
                    .child(
                        Label::new(format!("Terminal {terminal_id} (waiting for output...)"))
                            .id(SharedString::from(format!(
                                "tool-term-pending-{entry_ix}-{block_ix}"
                            )))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    ),
            );
    };

    let lines = term.buffer.lines();
    let is_running = term.is_running();
    let cancellable = term.cancellable;
    let cmd_title = term
        .command
        .as_deref()
        .filter(|c| !c.trim().is_empty())
        .map(|c| format!("$ {c}"))
        .unwrap_or_else(|| format!("Terminal {terminal_id}"));
    let cwd_label = term.cwd.as_ref().and_then(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .or_else(|| Some(p.display().to_string()))
    });

    let term_id_for_cancel = terminal_id.to_string();
    let term_id_for_copy = terminal_id.to_string();

    let status_pill: AnyElement = if let Some(es) = &term.exit_status {
        let label = es.display_label();
        if es.is_success() {
            Tag::success().outline().xsmall().child(label).into_any_element()
        } else {
            Tag::danger().outline().xsmall().child(label).into_any_element()
        }
    } else {
        h_flex()
            .items_center()
            .gap_1()
            .child(Spinner::new().xsmall())
            .child(Tag::info().outline().xsmall().child("Running"))
            .into_any_element()
    };

    let term_header = h_flex()
        .px_2p5()
        .py_1p5()
        .justify_between()
        .items_center()
        .gap_2()
        .border_b_1()
        .border_color(rgb(0x262b36))
        .bg(rgb(0x181b22))
        .child(
            h_flex()
                .items_center()
                .gap_1p5()
                .min_w_0()
                .flex_grow(1.0)
                .child(
                    Icon::new(IconName::SquareTerminal)
                        .xsmall()
                        .text_color(rgb(0x9ca3af)),
                )
                .child(
                    Label::new(cmd_title)
                        .id(SharedString::from(format!(
                            "tool-term-cmd-{entry_ix}-{block_ix}"
                        )))
                        .text_xs()
                        .text_color(rgb(0xe5e7eb)),
                )
                .when_some(cwd_label, |d, dir| {
                    d.child(
                        Label::new(dir)
                            .id(SharedString::from(format!(
                                "tool-term-cwd-{entry_ix}-{block_ix}"
                            )))
                            .text_xs()
                            .text_color(rgb(0x6b7280)),
                    )
                }),
        )
        .child(
            h_flex()
                .items_center()
                .gap_1()
                .flex_shrink_0()
                .child(status_pill)
                .when(!lines.is_empty(), |d| {
                    d.child(
                        Button::new(SharedString::from(format!(
                            "tool-{entry_ix}-term-{block_ix}-copy"
                        )))
                        .outline()
                        .xsmall()
                        .cursor_pointer()
                        .label("Copy")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let plain = {
                                let root = this.active_thread_entity().read(cx);
                                this.viewed_thread(root)
                                    .terminal(&term_id_for_copy)
                                    .map(|t| t.buffer.plain_text())
                            };
                            if let Some(text) = plain
                                && !text.is_empty()
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                            }
                        })),
                    )
                })
                .when(cancellable && is_running, |d| {
                    d.child(
                        Button::new(SharedString::from(format!(
                            "tool-{entry_ix}-term-{block_ix}-cancel"
                        )))
                        .danger()
                        .xsmall()
                        .cursor_pointer()
                        .label("Cancel")
                        .tooltip("Cancel running terminal (terminal/cancel)")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cancel_terminal(term_id_for_cancel.clone(), cx);
                        })),
                    )
                }),
        );

    let default_fg: Hsla = rgb(0xe5e7eb).into();
    let default_bg: Hsla = rgb(0x111318).into();

    let mut viewport = div()
        .id(SharedString::from(format!(
            "tool-term-viewport-{entry_ix}-{block_ix}"
        )))
        .p_2()
        .max_h(px(260.))
        .overflow_y_scrollbar()
        .flex()
        .flex_col()
        .gap_0p5()
        .font_family("monospace")
        .text_xs()
        .text_color(default_fg);

    if lines.is_empty() {
        viewport = viewport.child(
            div()
                .text_color(rgb(0x6b7280))
                .child(if is_running {
                    "Running..."
                } else {
                    "(no output)"
                }),
        );
    } else {
        let total = lines.len();
        let start = total.saturating_sub(MAX_RENDERED_TERMINAL_LINES);
        if start > 0 {
            viewport = viewport.child(
                div()
                    .pb_1()
                    .text_color(rgb(0x6b7280))
                    .child(format!(
                        "… {start} earlier lines omitted (Copy exports all {total} lines)"
                    )),
            );
        }
        for line in &lines[start..] {
            viewport = viewport.child(render_terminal_line(line, default_fg, default_bg));
        }
    }

    div()
        .rounded_md()
        .overflow_hidden()
        .border_1()
        .border_color(rgb(0x262b36))
        .bg(default_bg)
        .flex()
        .flex_col()
        .child(term_header)
        .child(viewport)
}

fn render_terminal_line(line: &TerminalLine, default_fg: Hsla, default_bg: Hsla) -> Div {
    if line.spans.is_empty() {
        return div().min_h(px(14.)).child(" ");
    }
    let mut row = div().flex().flex_wrap().items_baseline().min_h(px(14.));
    for span in &line.spans {
        let mut fg = ansi_color_to_hsla(span.style.fg).unwrap_or(default_fg);
        let mut bg = ansi_color_to_hsla(span.style.bg);
        if span.style.inverse {
            let orig_fg = fg;
            fg = bg.unwrap_or(default_bg);
            bg = Some(orig_fg);
        }
        let mut el = div()
            .whitespace_nowrap()
            .text_color(fg)
            .when_some(bg, |d, color| d.bg(color))
            .when(span.style.bold, |d| d.font_weight(gpui_kit::FontWeight::BOLD))
            .when(span.style.italic, |d| d.italic())
            .when(span.style.underline, |d| d.underline())
            .when(span.style.dim, |d| d.opacity(0.65));
        el = el.child(span.text.clone());
        row = row.child(el);
    }
    row
}

fn ansi_color_to_hsla(color: TerminalColor) -> Option<Hsla> {
    match color {
        TerminalColor::Default => None,
        TerminalColor::Rgb(r, g, b) => Some(rgb_u8(r, g, b)),
        TerminalColor::Idx(idx) => Some(ansi_256_to_hsla(idx)),
    }
}

fn rgb_u8(r: u8, g: u8, b: u8) -> Hsla {
    rgb(((r as u32) << 16) | ((g as u32) << 8) | (b as u32)).into()
}

fn ansi_256_to_hsla(idx: u8) -> Hsla {
    const ANSI16: [u32; 16] = [
        0x1f2430, // 0 black
        0xf87171, // 1 red
        0x4ade80, // 2 green
        0xfacc15, // 3 yellow
        0x60a5fa, // 4 blue
        0xc084fc, // 5 magenta
        0x22d3ee, // 6 cyan
        0xd1d5db, // 7 white
        0x6b7280, // 8 bright black
        0xfca5a5, // 9 bright red
        0x86efac, // 10 bright green
        0xfde047, // 11 bright yellow
        0x93c5fd, // 12 bright blue
        0xd8b4fe, // 13 bright magenta
        0x67e8f9, // 14 bright cyan
        0xf9fafb, // 15 bright white
    ];
    match idx {
        0..=15 => rgb(ANSI16[idx as usize]).into(),
        16..=231 => {
            const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let n = idx - 16;
            let r = CUBE[(n / 36) as usize];
            let g = CUBE[((n % 36) / 6) as usize];
            let b = CUBE[(n % 6) as usize];
            rgb_u8(r, g, b)
        }
        232..=255 => {
            let v = 8 + 10 * (idx - 232);
            rgb_u8(v, v, v)
        }
    }
}

fn render_compaction(
    chat: &ChatAI,
    scope: &str,
    view_scope: &str,
    ix: usize,
    comp: &CompactionEntry,
    cx: &Context<ChatAI>,
) -> Div {
    let expanded = chat
        .active_session()
        .entry_view_state
        .is_compaction_expanded(view_scope, &comp.id);
    let has_details = comp.has_details();
    let show_body = expanded && has_details;
    let is_in_progress = comp.is_in_progress();
    let comp_id_for_toggle = comp.id.clone();

    let title = match comp.status.as_str() {
        "in_progress" => "Compacting conversation context...",
        "completed" => "Conversation context compacted",
        "failed" => "Context compaction failed",
        "cancelled" => "Context compaction cancelled",
        _ => "Context compaction",
    };

    let header = h_flex()
        .justify_between()
        .items_center()
        .gap_2()
        .child(
            Marker::new()
                .id(SharedString::from(format!("compaction-marker-{ix}")))
                .loading(is_in_progress)
                .with_loading_style(MarkerLoadingStyle::Shimmer)
                .content(MarkerContent::new().text(title)),
        )
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    Label::new(comp.status.clone())
                        .id(("compaction-status", ix))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .when(has_details, |d| {
                    d.child(
                        Button::new(SharedString::from(format!("compaction-toggle-{ix}")))
                            .outline()
                            .xsmall()
                            .cursor_pointer()
                            .label(if expanded { "Hide" } else { "Summary" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_compaction(ix, &comp_id_for_toggle, cx);
                            })),
                    )
                }),
        );

    let mut collapsible = Collapsible::new().open(show_body).child(header);
    if show_body {
        let mut body = div().pt_1().flex().flex_col().gap_1();
        if let Some(err) = &comp.error {
            body = body.child(Alert::error(
                SharedString::from(format!("compaction-err-{ix}")),
                err.clone(),
            ));
        }
        if !comp.summary.trim().is_empty() {
            let md_id: SharedString = format!("compaction-summary-{scope}-{ix}").into();
            body = body.child(
                TextView::markdown(md_id, SharedString::new(comp.summary.as_arc_str()))
                    .selectable(true),
            );
        }
        collapsible = collapsible.content(body);
    }

    div()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().muted)
        .child(collapsible)
}

fn render_user(scope: &str, ix: usize, user: &UserMessage, cx: &Context<ChatAI>) -> Div {
    let id: SharedString = format!("user-{scope}-{ix}").into();

    let attachments_row = (!user.attachments.is_empty()).then(|| {
        let mut row = h_flex().gap_1().flex_wrap();
        for (att_ix, path) in user.attachments.iter().enumerate() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let att_id: SharedString = format!("user-{ix}-att-{att_ix}").into();
            row = row.child(
                Attachment::new()
                    .id(att_id)
                    .small()
                    .content(AttachmentContent::new().title(AttachmentTitle::new(name))),
            );
        }
        row
    });

    let copy_text = (!user.content.trim().is_empty())
        .then(|| SharedString::new(user.content.as_arc_str()));

    div()
        .p_2()
        .border_1()
        .bg(cx.theme().list_even)
        .border_color(cx.theme().border)
        .rounded_lg()
        .flex()
        .flex_col()
        .gap_1()
        .when_some(attachments_row, |d, row| d.child(row))
        .child(
            TextView::markdown(id, SharedString::new(user.content.as_arc_str()))
                .selectable(true)
                .plugin(MermaidPlugin),
        )
        .when_some(copy_text, |d, value| {
            d.child(
                h_flex().justify_end().child(
                    Clipboard::new(SharedString::from(format!("user-copy-{ix}")))
                        .xsmall()
                        .tooltip("Copy message")
                        .accessibility_label("Copy message")
                        .value(value),
                ),
            )
        })
}

fn render_notice(ix: usize, content: &CachedText, cx: &Context<ChatAI>) -> Div {
    div()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().muted)
        .child(
            Label::new(SharedString::new(content.as_arc_str()))
                .id(("notice", ix))
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        )
}

fn render_error(ix: usize, content: &CachedText) -> Div {
    let id: SharedString = format!("error-{ix}").into();
    div().child(Alert::error(id, SharedString::new(content.as_arc_str())))
}
