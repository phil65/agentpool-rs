//! Transcript rendering for [`crate::thread::ThreadEntry`] items and empty state.

use gpui_kit::{
    AnyElement, ClipboardItem, Context, Div, Hsla, InteractiveElement as _, IntoElement as _,
    ObjectFit, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, TestSupportExt as _,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
        alert::Alert,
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

use agentpool_core::{
    services::agent::ToolCallBlock,
    thread::{
        AcpThread, AssistantChunk, AssistantMessage, CachedText, CompactionEntry,
        SessionMessageEntry, TerminalColor, TerminalLine, ThreadEntry, ToolCallEntry, UserMessage,
        total_match_count,
    },
};

use crate::{
    chat::{ChatAI, ConnectionId, OpenSession},
    mermaid::MermaidPlugin,
};

/// Scoped target context for rendering one transcript entry in either the Primary pane
/// (`id_prefix == ""`) or a Pinned split pane (`id_prefix == "p{uid}-"`).
struct EntryPaneCtx<'a> {
    session: &'a OpenSession,
    conn_id: ConnectionId,
    session_id: Option<&'a str>,
    subagent_id: Option<&'a str>,
    scope: &'a str,
    view_scope: &'a str,
    id_prefix: &'a str,
}

impl<'a> EntryPaneCtx<'a> {
    fn id(&self, base: impl std::fmt::Display) -> SharedString {
        if self.id_prefix.is_empty() {
            SharedString::from(format!("{base}"))
        } else {
            SharedString::from(format!("{}{base}", self.id_prefix))
        }
    }

    fn is_primary(&self) -> bool {
        self.id_prefix.is_empty()
    }
}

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
    let conn = chat.active_connection();
    let session = conn.active_session();
    let scope = chat.active_transcript_scope();
    let view_scope = session.viewed_scope_key();
    let subagent_id = session.viewed_subagent_id.as_deref();
    let session_id = conn.active_session_id();
    let pane = EntryPaneCtx {
        session,
        conn_id: conn.id,
        session_id,
        subagent_id,
        scope: &scope,
        view_scope,
        id_prefix: "",
    };
    render_entry_in_ctx(&pane, ix, cx)
}

/// Render transcript entry `ix` for a specific pinned `(conn_id, session_id, subagent_id)`
/// pane with globally unique AccessKit element IDs scoped by `pane_uid`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_entry_for_pane(
    chat: &ChatAI,
    conn_id: ConnectionId,
    session_id: &str,
    subagent_id: Option<&str>,
    pane_uid: u64,
    ix: usize,
    cx: &mut Context<ChatAI>,
) -> AnyElement {
    let Some(conn) = chat.connection_by_id(conn_id) else {
        return div().into_any_element();
    };
    let Some(session) = conn.open_sessions.get(session_id) else {
        return div().into_any_element();
    };
    let id_prefix = format!("p{pane_uid}-");
    let view_scope = subagent_id.unwrap_or("root");
    let scope = format!("p{pane_uid}-c{conn_id}-{session_id}-{view_scope}");
    let pane = EntryPaneCtx {
        session,
        conn_id,
        session_id: Some(session_id),
        subagent_id,
        scope: &scope,
        view_scope,
        id_prefix: &id_prefix,
    };
    render_entry_in_ctx(&pane, ix, cx)
}

fn render_entry_in_ctx(pane: &EntryPaneCtx<'_>, ix: usize, cx: &mut Context<ChatAI>) -> AnyElement {
    let search_match = if pane.is_primary() {
        pane.session.entry_search_match(ix)
    } else {
        None
    };
    let root = pane.session.thread.read(cx);
    let viewed = match pane.subagent_id {
        Some(sub_sid) => root.find_thread(sub_sid).unwrap_or(root),
        None => root,
    };
    let Some(entry) = viewed.entries().get(ix) else {
        return div().into_any_element();
    };

    let elem = match entry {
        ThreadEntry::User(user) => render_user(pane, ix, user, cx),
        ThreadEntry::Assistant(msg) => render_assistant(pane, ix, msg, cx),
        ThreadEntry::ToolCall(tc) => render_tool_call(pane, root, viewed, ix, tc, cx),
        ThreadEntry::SessionMessage(msg) => render_session_message(pane, root, ix, msg, cx),
        ThreadEntry::Compaction(comp) => render_compaction(pane, ix, comp, cx),
        ThreadEntry::Notice(notice) => render_notice(pane, ix, &notice.content, cx),
        ThreadEntry::Error(err) => render_error(pane, ix, &err.content),
    };

    let mut wrapper = if pane.is_primary() {
        div().id(("chat-entry", ix)).p_1()
    } else {
        div().id(pane.id(format!("chat-entry-{ix}"))).p_1()
    };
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
                    .when(!viewed_running, |r| {
                        r.child(Icon::new(IconName::Bot).small())
                    })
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
    pane: &EntryPaneCtx<'_>,
    ix: usize,
    msg: &AssistantMessage,
    cx: &Context<ChatAI>,
) -> Div {
    let mut container = div().flex().flex_col().gap_2();

    for (chunk_ix, chunk) in msg.chunks.iter().enumerate() {
        match chunk {
            AssistantChunk::Thought { content, .. } => {
                let expanded = pane.session.entry_view_state.is_thinking_expanded(
                    pane.view_scope,
                    ix,
                    chunk_ix,
                );
                let is_streaming = pane.session.entry_view_state.is_actively_streaming_thought(
                    pane.view_scope,
                    ix,
                    chunk_ix,
                );
                let btn_id = pane.id(format!("thought-toggle-{ix}-{chunk_ix}"));
                let marker_id = pane.id(format!("thought-marker-{ix}-{chunk_ix}"));
                let toggle_conn = pane.conn_id;
                let toggle_sid = pane.session_id.map(str::to_string);
                let toggle_scope = pane.view_scope.to_string();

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
                                this.toggle_thinking_block_in(
                                    toggle_conn,
                                    toggle_sid.as_deref(),
                                    &toggle_scope,
                                    ix,
                                    chunk_ix,
                                    cx,
                                );
                            })),
                    );

                let has_body = !content.trim().is_empty();
                let show_body = expanded && has_body;
                let mut collapsible = Collapsible::new().open(show_body).child(header);
                if show_body {
                    let md_id: SharedString =
                        format!("thought-{}-{ix}-{chunk_ix}", pane.scope).into();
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
                let md_id: SharedString = format!("chat-{}-{ix}-{chunk_ix}", pane.scope).into();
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
                    pane,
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
        let copy_conn = pane.conn_id;
        let copy_sid = pane.session_id.map(str::to_string);
        let copy_sub = pane.subagent_id.map(str::to_string);
        container = container.child(
            h_flex().px_2().justify_end().child(
                Clipboard::new(pane.id(format!("assistant-copy-{ix}")))
                    .xsmall()
                    .tooltip("Copy response Markdown")
                    .accessibility_label("Copy response")
                    .value_fn(move |_window, cx| {
                        let chat = chat_entity.read(cx);
                        let Some(thread_entity) =
                            chat.thread_entity_for(copy_conn, copy_sid.as_deref())
                        else {
                            return SharedString::default();
                        };
                        let root = thread_entity.read(cx);
                        let viewed = match copy_sub.as_deref() {
                            Some(sub) => root.find_thread(sub).unwrap_or(root),
                            None => root,
                        };
                        let joined = match viewed.entries().get(ix) {
                            Some(ThreadEntry::Assistant(a)) => a
                                .chunks
                                .iter()
                                .filter_map(|c| match c {
                                    AssistantChunk::Text { content, .. } if !content.is_empty() => {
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
    pane: &EntryPaneCtx<'_>,
    ix: usize,
    chunk_ix: usize,
    image_key: u64,
    mime_type: &str,
    decoded_bytes: Option<&[u8]>,
    cx: &Context<ChatAI>,
) -> Div {
    if let Some(image) = pane
        .session
        .cached_image(image_key, mime_type, decoded_bytes)
    {
        let img_for_click = image.clone();
        let ext = image.format().extension();
        let title = format!("Inline Image ({mime_type})");
        let filename = format!("image-{image_key}.{ext}");
        let card_id = pane.id(format!("assistant-img-{ix}-{chunk_ix}"));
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
            .id(pane.id(format!("assistant-img-fallback-{ix}-{chunk_ix}")))
            .text_xs()
            .text_color(cx.theme().muted_foreground),
    )
}

fn render_tool_call(
    pane: &EntryPaneCtx<'_>,
    root: &AcpThread,
    viewed: &AcpThread,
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
    let expanded =
        pane.session
            .entry_view_state
            .is_tool_call_expanded(pane.view_scope, &tc.id, default_open);
    let has_content = tc.has_content();
    let show_body = expanded && has_content;
    let is_running = tc.is_running();
    let toggle_id = pane.id(format!("tool-toggle-{ix}"));
    let cancel_btn_id = pane.id(format!("tool-cancel-{ix}"));
    let marker_id = pane.id(format!("tool-marker-{ix}"));
    let tool_id_for_toggle = tc.id.clone();
    let tool_id_for_cancel = tc.id.clone();
    let toggle_conn = pane.conn_id;
    let toggle_sid = pane.session_id.map(str::to_string);
    let toggle_scope = pane.view_scope.to_string();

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
                        .id(pane.id(format!("tool-status-{ix}")))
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
                                this.toggle_tool_call_in(
                                    toggle_conn,
                                    toggle_sid.as_deref(),
                                    &toggle_scope,
                                    ix,
                                    &tool_id_for_toggle,
                                    default_open,
                                    cx,
                                );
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
                Button::new(pane.id(format!("tool-{ix}-loc-{loc_ix}")))
                    .xsmall()
                    .outline()
                    .cursor_pointer()
                    .icon(Icon::new(IconName::FileText))
                    .label(loc.display_label())
                    .tooltip(format!("Open {tooltip} in docked read-only editor"))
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
        // Pointer-stable sources: unchanged tool calls hit `TextView`'s O(1) fast path.
        let markdown = tc.markdown();
        let block_md = |block_ix: usize| -> Option<SharedString> {
            markdown
                .blocks
                .get(block_ix)
                .cloned()
                .flatten()
                .map(SharedString::new)
        };

        for (block_ix, block) in tc.blocks.iter().enumerate() {
            match block {
                ToolCallBlock::Text(_) => {
                    let md_id: SharedString =
                        format!("tool-{}-{ix}-text-{block_ix}", pane.scope).into();
                    let text = block_md(block_ix).unwrap_or_default();
                    body = body.child(TextView::markdown(md_id, text).selectable(true));
                }
                ToolCallBlock::Diff {
                    patch,
                    changed_files,
                } => {
                    if let Some((_, diff_state)) = pane.session.diff_states.get(&tc.id) {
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
                    } else if patch.is_some()
                        && let Some(fenced) = block_md(block_ix)
                    {
                        let md_id: SharedString =
                            format!("tool-{}-{ix}-diff-{block_ix}", pane.scope).into();
                        body = body.child(TextView::markdown(md_id, fenced).selectable(true));
                    } else {
                        body = body.child(
                            Label::new(format!("Updated {changed_files} file(s)"))
                                .id(pane.id(format!("tool-diff-summary-{ix}-{block_ix}")))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        );
                    }
                }
                ToolCallBlock::Terminal { terminal_id } => {
                    body = body.child(render_terminal_block(
                        pane,
                        viewed,
                        ix,
                        block_ix,
                        terminal_id,
                        cx,
                    ));
                }
                ToolCallBlock::SubagentSession { session_id } => {
                    body = body.child(render_subagent_block(
                        pane, root, ix, block_ix, session_id, cx,
                    ));
                }
            }
        }

        if let Some(raw_in) = markdown.raw_input.clone().map(SharedString::new) {
            let md_id: SharedString = format!("tool-{}-{ix}-raw-in", pane.scope).into();
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        Label::new("Input")
                            .id(pane.id(format!("tool-raw-in-label-{ix}")))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(TextView::markdown(md_id, raw_in).selectable(true)),
            );
        }

        if let Some(raw_out) = markdown.raw_output.clone().map(SharedString::new) {
            let md_id: SharedString = format!("tool-{}-{ix}-raw-out", pane.scope).into();
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        Label::new("Output")
                            .id(pane.id(format!("tool-raw-out-label-{ix}")))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(TextView::markdown(md_id, raw_out).selectable(true)),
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
    pane: &EntryPaneCtx<'_>,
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
                format!(
                    "Subagent {}",
                    session_id.chars().take(12).collect::<String>()
                ),
                None,
                false,
                false,
                false,
                0,
            )
        });

    let inspect_sid = session_id.to_string();
    let split_sid = session_id.to_string();
    let split_conn = pane.conn_id;
    let split_root_sid = pane.session_id.map(str::to_string);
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
                                .id(pane.id(format!("tool-sub-title-{entry_ix}-{block_ix}")))
                                .text_xs(),
                        )
                        .child(status_tag)
                        .when(entry_count > 0, |r| {
                            r.child(
                                Label::new(format!(
                                    "{entry_count} {}",
                                    if entry_count == 1 { "item" } else { "items" }
                                ))
                                .id(pane.id(format!("tool-sub-count-{entry_ix}-{block_ix}")))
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
                                Button::new(
                                    pane.id(format!("tool-{entry_ix}-sub-{block_ix}-cancel")),
                                )
                                .danger()
                                .xsmall()
                                .cursor_pointer()
                                .label("Cancel")
                                .tooltip("Cancel this subagent (session/cancel)")
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.cancel_subagent(cancel_sid.clone(), cx);
                                    },
                                )),
                            )
                        })
                        .when_some(split_root_sid, |r, root_sid| {
                            r.child(
                                Button::new(
                                    pane.id(format!("tool-{entry_ix}-sub-{block_ix}-split")),
                                )
                                .outline()
                                .xsmall()
                                .cursor_pointer()
                                .icon(Icon::new(IconName::LayoutDashboard))
                                .label("Split")
                                .tooltip("Open subagent side-by-side in a split pane")
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.open_session_in_split(
                                            split_conn,
                                            root_sid.clone(),
                                            Some(split_sid.clone()),
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            )
                        })
                        .child(
                            Button::new(pane.id(format!("tool-{entry_ix}-sub-{block_ix}-inspect")))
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
                .id(pane.id(format!("tool-sub-desc-{entry_ix}-{block_ix}")))
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        );
    }

    card
}

fn render_session_message(
    pane: &EntryPaneCtx<'_>,
    root: &AcpThread,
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

    let md_id: SharedString = format!("session-msg-{}-{ix}", pane.scope).into();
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
                        .id(pane.id(format!("session-msg-dir-{ix}")))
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
    pane: &EntryPaneCtx<'_>,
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
            .bg(TerminalPalette::from_theme(cx.theme()).bg)
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(Icon::new(IconName::SquareTerminal).xsmall())
                    .child(
                        Label::new(format!("Terminal {terminal_id} (waiting for output...)"))
                            .id(pane.id(format!("tool-term-pending-{entry_ix}-{block_ix}")))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    ),
            );
    };

    let palette = TerminalPalette::from_theme(cx.theme());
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
    let copy_conn = pane.conn_id;
    let copy_sid = pane.session_id.map(str::to_string);
    let copy_sub = pane.subagent_id.map(str::to_string);

    let status_pill: AnyElement = if let Some(es) = &term.exit_status {
        let label = es.display_label();
        if es.is_success() {
            Tag::success()
                .outline()
                .xsmall()
                .child(label)
                .into_any_element()
        } else {
            Tag::danger()
                .outline()
                .xsmall()
                .child(label)
                .into_any_element()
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
        .border_color(palette.border)
        .bg(palette.header_bg)
        .child(
            h_flex()
                .items_center()
                .gap_1p5()
                .min_w_0()
                .flex_grow(1.0)
                .child(
                    Icon::new(IconName::SquareTerminal)
                        .xsmall()
                        .text_color(palette.meta),
                )
                .child(
                    Label::new(cmd_title)
                        .id(pane.id(format!("tool-term-cmd-{entry_ix}-{block_ix}")))
                        .text_xs()
                        .text_color(palette.fg),
                )
                .when_some(cwd_label, |d, dir| {
                    d.child(
                        Label::new(dir)
                            .id(pane.id(format!("tool-term-cwd-{entry_ix}-{block_ix}")))
                            .text_xs()
                            .text_color(palette.meta),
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
                        Button::new(pane.id(format!("tool-{entry_ix}-term-{block_ix}-copy")))
                            .outline()
                            .xsmall()
                            .cursor_pointer()
                            .label("Copy")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let plain = this
                                    .thread_entity_for(copy_conn, copy_sid.as_deref())
                                    .and_then(|entity| {
                                        let root = entity.read(cx);
                                        let viewed = match copy_sub.as_deref() {
                                            Some(sub) => root.find_thread(sub).unwrap_or(root),
                                            None => root,
                                        };
                                        viewed
                                            .terminal(&term_id_for_copy)
                                            .map(|t| t.buffer.plain_text())
                                    });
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
                        Button::new(pane.id(format!("tool-{entry_ix}-term-{block_ix}-cancel")))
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

    let mut viewport = div()
        .id(pane.id(format!("tool-term-viewport-{entry_ix}-{block_ix}")))
        .p_2()
        .max_h(px(260.))
        .overflow_y_scrollbar()
        .flex()
        .flex_col()
        .gap_0p5()
        .font_family("monospace")
        .text_xs()
        .text_color(palette.fg);

    if lines.is_empty() {
        viewport = viewport.child(div().text_color(palette.meta).child(if is_running {
            "Running..."
        } else {
            "(no output)"
        }));
    } else {
        let total = lines.len();
        let start = total.saturating_sub(MAX_RENDERED_TERMINAL_LINES);
        if start > 0 {
            viewport = viewport.child(div().pb_1().text_color(palette.meta).child(format!(
                "… {start} earlier lines omitted (Copy exports all {total} lines)"
            )));
        }
        for line in &lines[start..] {
            viewport = viewport.child(render_terminal_line(line, &palette));
        }
    }

    div()
        .rounded_md()
        .overflow_hidden()
        .border_1()
        .border_color(palette.border)
        .bg(palette.bg)
        .flex()
        .flex_col()
        .child(term_header)
        .child(viewport)
}

fn render_terminal_line(line: &TerminalLine, palette: &TerminalPalette) -> Div {
    if line.spans.is_empty() {
        return div().min_h(px(14.)).child(" ");
    }
    let mut row = div().flex().flex_wrap().items_baseline().min_h(px(14.));
    for span in &line.spans {
        let mut fg = palette.color(span.style.fg).unwrap_or(palette.fg);
        let mut bg = palette.color(span.style.bg);
        if span.style.inverse {
            let orig_fg = fg;
            fg = bg.unwrap_or(palette.bg);
            bg = Some(orig_fg);
        }
        let mut el = div()
            .whitespace_nowrap()
            .text_color(fg)
            .when_some(bg, |d, color| d.bg(color))
            .when(span.style.bold, |d| {
                d.font_weight(gpui_kit::FontWeight::BOLD)
            })
            .when(span.style.italic, |d| d.italic())
            .when(span.style.underline, |d| d.underline())
            .when(span.style.dim, |d| d.opacity(0.65));
        el = el.child(span.text.clone());
        row = row.child(el);
    }
    row
}

/// Terminal card colors derived from the active theme, so agent terminals follow light and
/// dark mode (and custom themes) instead of always rendering as a dark console.
///
/// The 16 ANSI colors map onto the theme's base palette: normal colors use the base shade,
/// bright colors its light shade in dark mode (in light mode the light shade is too pale on a
/// light background, so bright colors stay on the base shade). Black and white follow the
/// theme's foreground so default-colored and "white" output stays readable in both modes.
/// Truecolor and the 256-color cube/grayscale stay exact.
pub(crate) struct TerminalPalette {
    pub(crate) fg: Hsla,
    pub(crate) bg: Hsla,
    pub(crate) header_bg: Hsla,
    pub(crate) border: Hsla,
    /// Secondary text: icon, cwd, "(no output)", omitted-lines note.
    pub(crate) meta: Hsla,
    ansi: [Hsla; 16],
}

impl TerminalPalette {
    pub(crate) fn from_theme(theme: &gpui_kit::component::theme::Theme) -> Self {
        let dark = theme.mode.is_dark();
        let bright = |base: Hsla, light: Hsla| if dark { light } else { base };
        let (black, white, bright_black, bright_white) = if dark {
            (
                theme.muted,
                theme.muted_foreground,
                theme.muted_foreground,
                theme.foreground,
            )
        } else {
            (
                theme.foreground,
                theme.muted_foreground,
                theme.muted_foreground,
                theme.muted_foreground,
            )
        };
        Self {
            fg: theme.foreground,
            bg: theme.background,
            header_bg: theme.muted,
            border: theme.border,
            meta: theme.muted_foreground,
            ansi: [
                black,
                theme.red,
                theme.green,
                theme.yellow,
                theme.blue,
                theme.magenta,
                theme.cyan,
                white,
                bright_black,
                bright(theme.red, theme.red_light),
                bright(theme.green, theme.green_light),
                bright(theme.yellow, theme.yellow_light),
                bright(theme.blue, theme.blue_light),
                bright(theme.magenta, theme.magenta_light),
                bright(theme.cyan, theme.cyan_light),
                bright_white,
            ],
        }
    }

    /// Resolve a cell color; `None` means the terminal default (`fg` / `bg`).
    pub(crate) fn color(&self, color: TerminalColor) -> Option<Hsla> {
        match color {
            TerminalColor::Default => None,
            TerminalColor::Rgb(r, g, b) => Some(rgb_u8(r, g, b)),
            TerminalColor::Idx(idx @ 0..=15) => Some(self.ansi[idx as usize]),
            TerminalColor::Idx(idx @ 16..=231) => {
                const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
                let n = idx - 16;
                Some(rgb_u8(
                    CUBE[(n / 36) as usize],
                    CUBE[((n % 36) / 6) as usize],
                    CUBE[(n % 6) as usize],
                ))
            }
            TerminalColor::Idx(idx) => {
                let v = 8 + 10 * (idx - 232);
                Some(rgb_u8(v, v, v))
            }
        }
    }
}

fn rgb_u8(r: u8, g: u8, b: u8) -> Hsla {
    rgb(((r as u32) << 16) | ((g as u32) << 8) | (b as u32)).into()
}

fn render_compaction(
    pane: &EntryPaneCtx<'_>,
    ix: usize,
    comp: &CompactionEntry,
    cx: &Context<ChatAI>,
) -> Div {
    let expanded = pane
        .session
        .entry_view_state
        .is_compaction_expanded(pane.view_scope, &comp.id);
    let has_details = comp.has_details();
    let show_body = expanded && has_details;
    let is_in_progress = comp.is_in_progress();
    let comp_id_for_toggle = comp.id.clone();
    let toggle_conn = pane.conn_id;
    let toggle_sid = pane.session_id.map(str::to_string);
    let toggle_scope = pane.view_scope.to_string();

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
                .id(pane.id(format!("compaction-marker-{ix}")))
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
                        .id(pane.id(format!("compaction-status-{ix}")))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground),
                )
                .when(has_details, |d| {
                    d.child(
                        Button::new(pane.id(format!("compaction-toggle-{ix}")))
                            .outline()
                            .xsmall()
                            .cursor_pointer()
                            .label(if expanded { "Hide" } else { "Summary" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_compaction_in(
                                    toggle_conn,
                                    toggle_sid.as_deref(),
                                    &toggle_scope,
                                    ix,
                                    &comp_id_for_toggle,
                                    cx,
                                );
                            })),
                    )
                }),
        );

    let mut collapsible = Collapsible::new().open(show_body).child(header);
    if show_body {
        let mut body = div().pt_1().flex().flex_col().gap_1();
        if let Some(err) = &comp.error {
            body = body.child(Alert::error(
                pane.id(format!("compaction-err-{ix}")),
                err.clone(),
            ));
        }
        if !comp.summary.trim().is_empty() {
            let md_id: SharedString = format!("compaction-summary-{}-{ix}", pane.scope).into();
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

fn render_user(
    pane: &EntryPaneCtx<'_>,
    ix: usize,
    user: &UserMessage,
    cx: &Context<ChatAI>,
) -> Div {
    let id: SharedString = format!("user-{}-{ix}", pane.scope).into();

    let attachments_row = (!user.attachments.is_empty()).then(|| {
        let mut row = h_flex().gap_1().flex_wrap();
        for (att_ix, path) in user.attachments.iter().enumerate() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let att_id = pane.id(format!("user-{ix}-att-{att_ix}"));
            row = row.child(
                Attachment::new()
                    .id(att_id)
                    .small()
                    .content(AttachmentContent::new().title(AttachmentTitle::new(name))),
            );
        }
        row
    });

    let copy_text =
        (!user.content.trim().is_empty()).then(|| SharedString::new(user.content.as_arc_str()));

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
                    Clipboard::new(pane.id(format!("user-copy-{ix}")))
                        .xsmall()
                        .tooltip("Copy message")
                        .accessibility_label("Copy message")
                        .value(value),
                ),
            )
        })
}

fn render_notice(
    pane: &EntryPaneCtx<'_>,
    ix: usize,
    content: &CachedText,
    cx: &Context<ChatAI>,
) -> Div {
    div()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().muted)
        .child(
            Label::new(SharedString::new(content.as_arc_str()))
                .id(pane.id(format!("notice-{ix}")))
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        )
}

fn render_error(pane: &EntryPaneCtx<'_>, ix: usize, content: &CachedText) -> Div {
    let id = pane.id(format!("error-{ix}"));
    div().child(Alert::error(id, SharedString::new(content.as_arc_str())))
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use gpui_kit::TestAppContext;
    use gpui_kit::component::{ActiveTheme as _, Theme};

    use super::TerminalPalette;
    use agentpool_core::thread::TerminalColor;

    #[gpui_kit::test]
    fn terminal_palette_follows_light_and_dark_themes(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            for (name, dark) in [("Catppuccin Latte", false), ("Catppuccin Macchiato", true)] {
                let config = Rc::new(crate::theme::THEMES[name].clone());
                Theme::update(cx, |theme| theme.apply_config(&config));
                let theme = cx.theme();
                assert_eq!(theme.mode.is_dark(), dark, "{name}");
                let palette = TerminalPalette::from_theme(theme);

                assert_eq!(palette.fg, theme.foreground);
                assert_eq!(palette.bg, theme.background);
                assert_eq!(palette.color(TerminalColor::Default), None);
                assert_eq!(palette.color(TerminalColor::Idx(1)), Some(theme.red));
                let bright_red = if dark { theme.red_light } else { theme.red };
                assert_eq!(
                    palette.color(TerminalColor::Idx(9)),
                    Some(bright_red),
                    "{name}"
                );
                // "white" output must not vanish on a light background.
                assert_ne!(palette.color(TerminalColor::Idx(7)), Some(palette.bg));
                assert_eq!(
                    palette.color(TerminalColor::Rgb(1, 2, 3)),
                    Some(gpui_kit::rgb(0x010203).into())
                );
            }
        });
    }
}
