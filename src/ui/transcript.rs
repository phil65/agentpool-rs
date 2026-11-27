//! Transcript rendering for [`crate::thread::ThreadEntry`] items and empty state.

use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use gpui_kit::{
    AnyElement, Context, Div, Image, ImageFormat, InteractiveElement as _, IntoElement as _,
    ObjectFit, ParentElement as _, SharedString, Styled as _, StyledImage as _,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _, alert::Alert,
        attachment::{Attachment, AttachmentContent, AttachmentTitle},
        button::*, collapsible::Collapsible, diff::Diff, h_flex, label::Label,
        marker::{Marker, MarkerContent, MarkerLoadingStyle},
        tag::Tag,
        text::TextView,
    },
    div, img,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    chat::ChatAI,
    mermaid::MermaidPlugin,
    services::agent::ToolCallBlock,
    thread::{
        AssistantChunk, AssistantMessage, CompactionEntry, ThreadEntry, ToolCallEntry, UserMessage,
    },
};

pub(crate) fn render_entry(chat: &ChatAI, ix: usize, cx: &mut Context<ChatAI>) -> AnyElement {
    let Some(entry) = chat.thread.read(cx).entries().get(ix).cloned() else {
        return div().into_any_element();
    };

    let elem = match &entry {
        ThreadEntry::User(user) => render_user(ix, user, cx),
        ThreadEntry::Assistant(msg) => render_assistant(chat, ix, msg, cx),
        ThreadEntry::ToolCall(tc) => render_tool_call(chat, ix, tc, cx),
        ThreadEntry::Compaction(comp) => render_compaction(chat, ix, comp, cx),
        ThreadEntry::Notice(notice) => render_notice(ix, &notice.content, cx),
        ThreadEntry::Error(err) => render_error(ix, &err.content),
    };

    div()
        .id(("chat-entry", ix))
        .p_1()
        .child(elem)
        .into_any_element()
}

pub(crate) fn render_empty_state(chat: &ChatAI, cx: &mut Context<ChatAI>) -> Div {
    let is_connected = chat.connection_status.is_connected();
    let is_connecting = chat.connection_status.is_connecting();
    let is_auth_required = chat.connection_status.is_auth_required();
    let is_replaying = chat.thread.read(cx).is_replaying();

    div()
        .flex()
        .flex_col()
        .flex_grow(1.0)
        .justify_end()
        .gap_3()
        .p_4()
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
        .when(is_connected && !is_replaying, |d| {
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

fn render_assistant(chat: &ChatAI, ix: usize, msg: &AssistantMessage, cx: &mut Context<ChatAI>) -> Div {
    let mut container = div().flex().flex_col().gap_2();

    for (chunk_ix, chunk) in msg.chunks.iter().enumerate() {
        match chunk {
            AssistantChunk::Thought { content, .. } => {
                let key = (ix, chunk_ix);
                let expanded = chat.entry_view_state.is_thinking_expanded(key);
                let is_streaming = chat.entry_view_state.is_actively_streaming_thought(key);
                let md_id: SharedString = format!("thought-{ix}-{chunk_ix}").into();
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
                            .ghost()
                            .xsmall()
                            .label(if expanded { "Hide" } else { "Show" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_thinking_block(ix, chunk_ix, cx);
                            })),
                    );

                let has_body = !content.trim().is_empty();
                let block = div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(cx.theme().muted)
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        Collapsible::new()
                            .open(expanded && has_body)
                            .child(header)
                            .content(
                                div().pt_1().child(
                                    TextView::markdown(md_id, content.clone()).selectable(true),
                                ),
                            ),
                    );

                container = container.child(block);
            }
            AssistantChunk::Text { content, .. } => {
                let md_id: SharedString = format!("chat-{ix}-{chunk_ix}").into();
                container = container.child(
                    div().p_2().child(
                        TextView::markdown(md_id, content.clone())
                            .selectable(true)
                            .plugin(MermaidPlugin),
                    ),
                );
            }
            AssistantChunk::Image {
                mime_type,
                data_base64,
                ..
            } => {
                container = container.child(render_inline_image(
                    ix,
                    chunk_ix,
                    mime_type,
                    data_base64,
                    cx,
                ));
            }
        }
    }

    container
}

fn render_inline_image(
    ix: usize,
    chunk_ix: usize,
    mime_type: &str,
    data_base64: &str,
    cx: &Context<ChatAI>,
) -> Div {
    let format = match mime_type.to_ascii_lowercase().as_str() {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" | "image/jpg" => Some(ImageFormat::Jpeg),
        "image/gif" => Some(ImageFormat::Gif),
        "image/webp" => Some(ImageFormat::Webp),
        "image/svg+xml" => Some(ImageFormat::Svg),
        _ => None,
    };

    if let Some(fmt) = format
        && let Ok(bytes) = BASE64.decode(data_base64)
        && !bytes.is_empty()
    {
        let image = Arc::new(Image::from_bytes(fmt, bytes));
        return div().p_2().child(
            img(image)
                .max_w(px(480.))
                .max_h(px(360.))
                .object_fit(ObjectFit::Contain)
                .rounded_md()
                .border_1()
                .border_color(cx.theme().border),
        );
    }

    div().px_2().py_1().child(
        Label::new(format!("[image: {mime_type}]"))
            .id(("assistant-img-fallback", ix * 100 + chunk_ix))
            .text_xs()
            .text_color(cx.theme().muted_foreground),
    )
}

fn render_tool_call(chat: &ChatAI, ix: usize, tc: &ToolCallEntry, cx: &mut Context<ChatAI>) -> Div {
    let expanded = chat.entry_view_state.is_tool_call_expanded(&tc.id);
    let has_content = tc.has_content();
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
                            .ghost()
                            .xsmall()
                            .label(if expanded { "Hide" } else { "Details" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_tool_call(ix, &tool_id_for_toggle, cx);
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
                    .ghost()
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

    let mut body = div().pt_2().flex().flex_col().gap_2();
    let mut rendered_diff_entity = false;

    for (block_ix, block) in tc.blocks.iter().enumerate() {
        match block {
            ToolCallBlock::Text(text) => {
                let md_id: SharedString = format!("tool-{ix}-text-{block_ix}").into();
                body = body.child(TextView::markdown(md_id, text.clone()).selectable(true));
            }
            ToolCallBlock::Diff {
                patch,
                changed_files,
            } => {
                if let Some((_, diff_state)) = chat.diff_states.get(&tc.id) {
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
                    let md_id: SharedString = format!("tool-{ix}-diff-{block_ix}").into();
                    body = body.child(
                        TextView::markdown(md_id, format!("```diff\n{patch_text}\n```"))
                            .selectable(true),
                    );
                } else {
                    body = body.child(
                        Label::new(format!("Updated {changed_files} file(s)"))
                            .id(("tool-diff-summary", ix * 100 + block_ix))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    );
                }
            }
            ToolCallBlock::Terminal { terminal_id } => {
                body = body.child(
                    Marker::new()
                        .id(SharedString::from(format!("tool-{ix}-term-{block_ix}")))
                        .content(MarkerContent::new().text(format!("Terminal {terminal_id}"))),
                );
            }
            ToolCallBlock::SubagentSession { session_id } => {
                body = body.child(
                    Marker::new()
                        .id(SharedString::from(format!("tool-{ix}-sub-{block_ix}")))
                        .content(
                            MarkerContent::new().text(format!("Subagent session {session_id}")),
                        ),
                );
            }
        }
    }

    if let Some(raw_in) = &tc.raw_input {
        let md_id: SharedString = format!("tool-{ix}-raw-in").into();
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
                    TextView::markdown(md_id, format!("```json\n{raw_in}\n```")).selectable(true),
                ),
        );
    }

    if let Some(raw_out) = &tc.raw_output {
        let md_id: SharedString = format!("tool-{ix}-raw-out").into();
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
                    TextView::markdown(md_id, format!("```json\n{raw_out}\n```")).selectable(true),
                ),
        );
    }

    let header_block = div()
        .flex()
        .flex_col()
        .child(header)
        .when_some(locations_row, |d, row| d.child(row));

    div()
        .p_2()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .rounded_md()
        .child(
            Collapsible::new()
                .open(expanded && has_content)
                .child(header_block)
                .content(body),
        )
}

fn render_compaction(
    chat: &ChatAI,
    ix: usize,
    comp: &CompactionEntry,
    cx: &mut Context<ChatAI>,
) -> Div {
    let expanded = chat.entry_view_state.is_compaction_expanded(&comp.id);
    let has_details = comp.has_details();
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
                            .ghost()
                            .xsmall()
                            .label(if expanded { "Hide" } else { "Summary" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_compaction(ix, &comp_id_for_toggle, cx);
                            })),
                    )
                }),
        );

    let mut body = div().pt_1().flex().flex_col().gap_1();
    if let Some(err) = &comp.error {
        body = body.child(Alert::error(
            SharedString::from(format!("compaction-err-{ix}")),
            err.clone(),
        ));
    }
    if !comp.summary.trim().is_empty() {
        let md_id: SharedString = format!("compaction-summary-{ix}").into();
        body = body.child(TextView::markdown(md_id, comp.summary.clone()).selectable(true));
    }

    div()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().muted)
        .child(
            Collapsible::new()
                .open(expanded && has_details)
                .child(header)
                .content(body),
        )
}

fn render_user(ix: usize, user: &UserMessage, cx: &Context<ChatAI>) -> Div {
    let id: SharedString = format!("user-{ix}").into();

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
            TextView::markdown(id, user.content.clone())
                .selectable(true)
                .plugin(MermaidPlugin),
        )
}

fn render_notice(ix: usize, content: &str, cx: &Context<ChatAI>) -> Div {
    div()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().muted)
        .child(
            Label::new(content.to_string())
                .id(("notice", ix))
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        )
}

fn render_error(ix: usize, content: &str) -> Div {
    let id: SharedString = format!("error-{ix}").into();
    div().child(Alert::error(id, content.to_string()))
}
