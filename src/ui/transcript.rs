//! Transcript rendering powered by `rune-kit`:
//! - Streaming CommonMark `Markdown` with native syntax highlighting & native Mermaid diagrams
//! - Collapsible thinking blocks & tool calls
//! - Native split/unified `DiffView` for `ToolCallBlock::Diff`
//! - Styled terminal output cards for `ToolCallBlock::Terminal`
//! - Subagent breadcrumb header & read-only footer
//! - In-transcript search bar and disconnected quick-connect empty state

use std::sync::Arc;

use agentpool_core::{
    services::agent::ToolCallBlock,
    thread::{AssistantChunk, ThreadEntry, total_match_count},
};
use rune::{El, FileDialogOptions, ScrollSpec, SurfaceFit, Tx, col, el, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ControlSize, ButtonVariant, Callout, Collapsible, IconButton,
    IconButtonVariant, Kit, Markdown, Spinner, TextInput,
    diff::{DiffMode, DiffView},
};
use rune_theme_opencode::icons;

use crate::state::AppState;

pub fn render_connect_bar(s: &AppState, k: &Kit) -> El {
    let conn = s.active_connection();
    let profiles = s.agent_profiles.profiles();
    let mut card = col()
        .key("connect-bar")
        .w_full()
        .padding(12.0)
        .gap(10.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted);

    if !profiles.is_empty() {
        let mut prof_row = row().key("profile-pills").w_full().center_y().gap(6.0).wrap();
        prof_row = prof_row.child(
            text("Saved agents:")
                .font(k.ty.small_medium)
                .color(k.c.text_muted),
        );
        for (ix, p) in profiles.iter().enumerate() {
            let pid = p.id.clone();
            let is_sel = s.selected_profile_id.as_deref() == Some(p.id.as_str());
            prof_row = prof_row.child(
                el().key(format!("quick-prof-{ix}")).child(
                    Button::new(p.name.clone())
                        .variant(if is_sel {
                            ButtonVariant::Contrast
                        } else {
                            ButtonVariant::Outline
                        })
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| app.connect_profile_by_id(&pid))
                        .build(k),
                ),
            );
        }
        card = card.child(prof_row);
    }

    let quick_row = row()
        .key("quick-connect-row")
        .w_full()
        .center_y()
        .gap(8.0)
        .child(
            el().key("connect-input-wrap").grow(1.0).min_w(0.0).child(
                TextInput::new(&s.connect_command)
                    .width(None)
                    .placeholder("ACP command (e.g. claude-agent-acp) or ws:// / https:// URL…")
                    .on_edit(|app: &mut AppState| &mut app.connect_command)
                    .on_submit(|app: &mut AppState, _| {
                        let cmd = app.connect_command.text.clone();
                        app.connect_quick_command(&cmd);
                    })
                    .build(k),
            ),
        )
        .child(
            Button::new(if conn.is_connecting() {
                "Connecting…"
            } else {
                "Connect"
            })
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .on_press(|app: &mut AppState| {
                let cmd = app.connect_command.text.clone();
                app.connect_quick_command(&cmd);
            })
            .build(k),
        )
        .child(
            Button::new("Manage")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .icon(&icons::SETTINGS_GEAR)
                .on_press(|app: &mut AppState| app.open_agents_modal())
                .build(k),
        );

    card.child(quick_row)
}

pub fn render_subagent_chrome(s: &AppState, sub_sid: &str, k: &Kit) -> (El, El) {
    let session = s.active_session();
    let root = &session.thread;
    let crumbs = root.breadcrumb_path(sub_sid).unwrap_or_else(|| {
        vec![
            (String::new(), "Main session".to_string()),
            (sub_sid.to_string(), sub_sid.to_string()),
        ]
    });
    let parent_sub_id = root.find_parent_subagent_id(sub_sid);
    let viewed = session.viewed_thread();
    let is_running = viewed.is_running();
    let can_cancel = viewed.can_cancel();
    let description = viewed.description().map(str::to_string);

    let back_target = parent_sub_id.clone();
    let mut crumb_row = row()
        .key("sub-crumbs")
        .center_y()
        .gap(6.0)
        .wrap()
        .child(
            Button::new("Back")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .icon(&icons::ARROW_LEFT)
                .on_press(move |app: &mut AppState| app.inspect_subagent(back_target.clone()))
                .build(k),
        );

    if is_running {
        crumb_row = crumb_row.child(Spinner::new().size(14.0).build(k));
    }

    let last = crumbs.len().saturating_sub(1);
    for (ix, (cid, label)) in crumbs.into_iter().enumerate() {
        if ix > 0 {
            crumb_row = crumb_row.child(text("/").font(k.ty.small).color(k.c.text_faint));
        }
        if ix == last {
            crumb_row = crumb_row.child(text(label).font(k.ty.small_medium).color(k.c.text_base));
        } else {
            let target = if ix == 0 { None } else { Some(cid) };
            crumb_row = crumb_row.child(
                el().key(format!("crumb-{ix}")).child(
                    Button::new(label)
                        .variant(ButtonVariant::GhostMuted)
                        .control_size(ControlSize::Regular)
                        .on_press(move |app: &mut AppState| app.inspect_subagent(target.clone()))
                        .build(k),
                ),
            );
        }
    }

    let mut top = row()
        .key("sub-top-row")
        .w_full()
        .center_y()
        .gap(8.0)
        .child(crumb_row)
        .child(spacer())
        .child(
            Badge::new(if is_running { "Running" } else { "Idle" })
                .variant(if is_running {
                    BadgeVariant::Accent
                } else {
                    BadgeVariant::Subtle
                })
                .build(k),
        );

    if can_cancel && is_running {
        let cancel_id = sub_sid.to_string();
        top = top.child(
            Button::new("Cancel subagent")
                .variant(ButtonVariant::Danger)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState| app.cancel_subagent(cancel_id.clone()))
                .build(k),
        );
    }

    let mut header = col()
        .key("subagent-header")
        .w_full()
        .padding(10.0)
        .gap(4.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(top);
    if let Some(desc) = description.filter(|d| !d.trim().is_empty()) {
        header = header.child(text(desc).font(k.ty.small).color(k.c.text_muted));
    }

    let footer_back = parent_sub_id;
    let footer = row()
        .key("subagent-footer")
        .w_full()
        .padding(10.0)
        .center_y()
        .gap(8.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(
            text("Inspecting subagent transcript (read-only) — prompts send to the parent session.")
                .font(k.ty.small)
                .color(k.c.text_muted),
        )
        .child(spacer())
        .child(
            Button::new("Return to parent")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState| app.inspect_subagent(footer_back.clone()))
                .build(k),
        );

    (header, footer)
}

pub fn render_search_bar(s: &AppState, k: &Kit) -> Option<El> {
    let session = s.active_session();
    if !session.search_open {
        return None;
    }
    let total = total_match_count(&session.search_matches);
    let label = if session.search_input.text.trim().is_empty() {
        "Find in transcript".to_string()
    } else if total == 0 {
        "No matches".to_string()
    } else {
        format!(
            "{} / {} entries ({total} hits)",
            session.search_cursor + 1,
            session.search_matches.len()
        )
    };

    Some(
        row()
            .key("transcript-search-bar")
            .w_full()
            .padding(8.0)
            .center_y()
            .gap(8.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_muted)
            .child(
                el().key("search-input-box").grow(1.0).min_w(0.0).child(
                    TextInput::new(&session.search_input)
                        .width(None)
                        .placeholder("Search transcript…")
                        .on_edit(|app: &mut AppState| &mut app.active_session_mut().search_input)
                        .on_submit(|app: &mut AppState, _| {
                            app.active_session_mut().recompute_search();
                        })
                        .build(k),
                ),
            )
            .child(text(label).font(k.ty.small).color(k.c.text_muted))
            .child(
                Button::new("Find")
                    .variant(ButtonVariant::Outline)
                    .control_size(ControlSize::Regular)
                    .on_press(|app: &mut AppState| app.active_session_mut().recompute_search())
                    .build(k),
            )
            .child(
                IconButton::new(&icons::CLOSE)
                    .variant(IconButtonVariant::GhostMuted)
                    .label("Close search")
                    .on_press(|app: &mut AppState| {
                        app.active_session_mut().search_open = false;
                    })
                    .build(k),
            ),
    )
}

pub fn render_transcript(s: &AppState, k: &Kit) -> El {
    let session = s.active_session();
    let thread = session.viewed_thread();
    let scope = session.view_scope().to_string();
    let entries = thread.entries();
    let is_running = thread.is_running();

    if entries.is_empty() {
        return col()
            .key("transcript-empty")
            .w_full()
            .grow(1.0)
            .center()
            .gap(8.0)
            .padding(24.0)
            .child(
                text(if s.active_connection().is_connected() {
                    "Ready for your prompt"
                } else {
                    "AgentPool · ACP v2 on Rune"
                })
                .font(k.ty.body_medium)
                .color(k.c.text_base),
            )
            .child(
                text(if s.active_connection().is_connected() {
                    "Type a message below, use / for agent commands, or @ to attach workspace files."
                } else {
                    "Connect a saved ACP agent profile above or open Agents (Cmd/Ctrl+K) to browse the ACP Registry."
                })
                .font(k.ty.small)
                .color(k.c.text_muted),
            );
    }

    let mut list = col()
        .key("transcript-entries")
        .w_full()
        .gap(12.0)
        .px(16.0)
        .py(12.0);

    for (ix, entry) in entries.iter().enumerate() {
        let is_search_hit = session
            .search_matches
            .get(session.search_cursor)
            .is_some_and(|m| m.entry_ix == ix);

        let entry_el = match entry {
            ThreadEntry::User(user) => {
                let mut bubble = col()
                    .key(format!("entry-user-{ix}"))
                    .w_full()
                    .padding(12.0)
                    .gap(6.0)
                    .radius(k.radius.lg)
                    .fill(k.c.layer_02)
                    .border(
                        1.0,
                        if is_search_hit {
                            k.c.border_focus
                        } else {
                            k.c.border_muted
                        },
                    )
                    .child(
                        row()
                            .center_y()
                            .gap(6.0)
                            .child(
                                text("You")
                                    .font(k.ty.small_medium)
                                    .color(k.c.text_accent),
                            ),
                    )
                    .child(
                        text(user.content.as_arc_str().to_string())
                            .font(k.ty.body)
                            .color(k.c.text_base),
                    );

                if !user.attachments.is_empty() {
                    let mut chips = row().gap(6.0).wrap();
                    for (aix, path) in user.attachments.iter().enumerate() {
                        let label = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| path.display().to_string());
                        chips = chips.child(
                            el().key(format!("user-att-{ix}-{aix}")).child(
                                Badge::new(label)
                                    .variant(BadgeVariant::Subtle)
                                    .icon(&icons::FILE_DOCUMENT)
                                    .build(k),
                            ),
                        );
                    }
                    bubble = bubble.child(chips);
                }
                bubble
            }
            ThreadEntry::Assistant(msg) => {
                let mut container = col()
                    .key(format!("entry-asst-{ix}"))
                    .w_full()
                    .gap(8.0)
                    .padding(4.0);

                for (cix, chunk) in msg.chunks.iter().enumerate() {
                    match chunk {
                        AssistantChunk::Thought { content, .. } => {
                            let expanded =
                                session.entry_view_state.is_thinking_expanded(&scope, ix, cix);
                            let sc = scope.clone();
                            let thought_text = content.as_arc_str().to_string();
                            let coll = Collapsible::new("Thinking", expanded)
                                .ghost()
                                .on_toggle(move |app: &mut AppState| {
                                    app.active_session_mut()
                                        .entry_view_state
                                        .toggle_thinking_block(&sc, ix, cix);
                                })
                                .child(
                                    el().key(format!("thought-body-{ix}-{cix}"))
                                        .w_full()
                                        .padding(10.0)
                                        .radius(k.radius.md)
                                        .fill(k.c.layer_01)
                                        .border(1.0, k.c.border_muted)
                                        .child(
                                            text(thought_text)
                                                .font(k.ty.small)
                                                .color(k.c.text_muted),
                                        ),
                                )
                                .build(k);
                            container = container.child(
                                el().key(format!("chunk-thought-{ix}-{cix}"))
                                    .w_full()
                                    .child(coll),
                            );
                        }
                        AssistantChunk::Text { content, .. } => {
                            let md = Markdown::new(content.as_arc_str().as_ref())
                                .streaming(is_running && ix + 1 == entries.len())
                                .selectable(true)
                                .copy_source(true)
                                .build(k);
                            container = container.child(
                                el().key(format!("chunk-md-{ix}-{cix}"))
                                    .w_full()
                                    .child(md),
                            );
                        }
                        AssistantChunk::Image {
                            image_key,
                            mime_type,
                            decoded_bytes,
                            ..
                        } => {
                            if let Some(bytes) = decoded_bytes {
                                let img = s.image_cache.load(Arc::clone(bytes));
                                let dims_label = img
                                    .intrinsic_size()
                                    .map(|[w, h]| format!("{}×{} · {mime_type}", w as u32, h as u32))
                                    .unwrap_or_else(|| mime_type.clone());
                                let img_open = img.clone();
                                let img_btn = img.clone();
                                let bytes_save = Arc::clone(bytes);
                                let ext = match mime_type.as_str() {
                                    "image/jpeg" | "image/jpg" => "jpg",
                                    "image/webp" => "webp",
                                    "image/gif" => "gif",
                                    "image/svg+xml" => "svg",
                                    _ => "png",
                                };
                                let default_name = format!("agent-image-{image_key}.{ext}");

                                let thumb = el()
                                    .key(format!("img-thumb-{image_key}"))
                                    .w(360.0)
                                    .h(220.0)
                                    .radius(k.radius.md)
                                    .fill(k.c.bg_deep)
                                    .pixels_fit(img.pixels(), SurfaceFit::Fit)
                                    .on_press(move |app: &mut AppState| {
                                        app.open_lightbox(img_open.clone());
                                    });

                                let footer = row()
                                    .w_full()
                                    .center_y()
                                    .gap(6.0)
                                    .child(
                                        text(dims_label)
                                            .font(k.ty.small)
                                            .color(k.c.text_muted),
                                    )
                                    .child(spacer())
                                    .child(
                                        Button::new("Expand")
                                            .variant(ButtonVariant::GhostMuted)
                                            .control_size(ControlSize::Regular)
                                            .icon(&icons::EXPAND)
                                            .on_press(move |app: &mut AppState| {
                                                app.open_lightbox(img_btn.clone());
                                            })
                                            .build(k),
                                    )
                                    .child(
                                        Button::new("Save")
                                            .variant(ButtonVariant::GhostMuted)
                                            .control_size(ControlSize::Regular)
                                            .icon(&icons::DOWNLOAD)
                                            .on_press(move |_: &mut AppState, tx: &mut Tx| {
                                                let bytes = Arc::clone(&bytes_save);
                                                let opts = FileDialogOptions {
                                                    title: "Save image".into(),
                                                    file_name: Some(default_name.clone()),
                                                    ..Default::default()
                                                };
                                                tx.save_file(opts, move |app: &mut AppState, res, _| {
                                                    if let Ok(Some(path)) = res {
                                                        app.save_image_to_path(path, Arc::clone(&bytes));
                                                    }
                                                });
                                            })
                                            .build(k),
                                    );

                                container = container.child(
                                    col()
                                        .key(format!("chunk-img-{ix}-{cix}"))
                                        .w(376.0)
                                        .padding(8.0)
                                        .gap(6.0)
                                        .radius(k.radius.md)
                                        .fill(k.c.layer_01)
                                        .border(1.0, k.c.border_muted)
                                        .child(thumb)
                                        .child(footer),
                                );
                            } else {
                                container = container.child(
                                    Badge::new(format!("Invalid image ({mime_type})"))
                                        .variant(BadgeVariant::Warning)
                                        .icon(&icons::PHOTO)
                                        .build(k),
                                );
                            }
                        }
                    }
                }
                container
            }
            ThreadEntry::ToolCall(tc) => {
                let is_active_tc =
                    tc.status == "pending" || tc.status == "in_progress" || tc.status == "running";
                let expanded = session
                    .entry_view_state
                    .is_tool_call_expanded(&scope, &tc.id, is_active_tc);
                let status_variant = match tc.status.as_str() {
                    "completed" => BadgeVariant::Success,
                    "failed" | "error" => BadgeVariant::Danger,
                    "cancelled" => BadgeVariant::Warning,
                    _ => BadgeVariant::Accent,
                };

                let mut details = col().key(format!("tc-details-{ix}")).w_full().gap(8.0);

                // Locations
                if !tc.locations.is_empty() {
                    let mut loc_row = row().gap(6.0).wrap();
                    for (lix, loc) in tc.locations.iter().enumerate() {
                        let label = match loc.line {
                            Some(ln) => format!("{}:{ln}", loc.path.display()),
                            None => loc.path.display().to_string(),
                        };
                        let open_path = s.active_connection().active_session_cwd().join(&loc.path);
                        loc_row = loc_row.child(
                            el().key(format!("tc-loc-{ix}-{lix}")).child(
                                Button::new(label)
                                    .variant(ButtonVariant::GhostMuted)
                                    .control_size(ControlSize::Regular)
                                    .icon(&icons::OPEN_FILE)
                                    .on_press(move |app: &mut AppState| {
                                        app.open_file_in_viewer(open_path.clone());
                                    })
                                    .build(k),
                            ),
                        );
                    }
                    details = details.child(loc_row);
                }

                // Content blocks (Text, Diff, Terminal, Subagent, Resource)
                for (bix, block) in tc.blocks.iter().enumerate() {
                    match block {
                        ToolCallBlock::Text(t) => {
                            details = details.child(
                                el().key(format!("tc-txt-{ix}-{bix}"))
                                    .w_full()
                                    .padding(8.0)
                                    .radius(k.radius.sm)
                                    .fill(k.c.bg_deep)
                                    .child(text(t.clone()).font(k.ty.mono).color(k.c.text_base)),
                            );
                        }
                        ToolCallBlock::Diff { changed_files, .. } => {
                            let diff_key = format!("{}:{bix}", tc.id);
                            let diff_label = if *changed_files == 1 {
                                "1 file changed".to_string()
                            } else {
                                format!("{changed_files} files changed")
                            };
                            if session.diff_states.contains_key(&diff_key) {
                                let dk_get = diff_key.clone();
                                let dk_mut = diff_key.clone();
                                let mode_toggle = row()
                                    .key(format!("diff-hdr-{ix}-{bix}"))
                                    .w_full()
                                    .center_y()
                                    .gap(6.0)
                                    .child(
                                        text(diff_label)
                                            .font(k.ty.mono)
                                            .color(k.c.text_muted),
                                    )
                                    .child(spacer())
                                    .child(
                                        Button::new(if session.diff_mode == DiffMode::Split {
                                            "Unified"
                                        } else {
                                            "Split"
                                        })
                                        .variant(ButtonVariant::GhostMuted)
                                        .control_size(ControlSize::Regular)
                                        .icon(if session.diff_mode == DiffMode::Split {
                                            &icons::UNIFIED
                                        } else {
                                            &icons::SPLIT
                                        })
                                        .on_press(|app: &mut AppState| {
                                            let sess = app.active_session_mut();
                                            sess.diff_mode = match sess.diff_mode {
                                                DiffMode::Unified => DiffMode::Split,
                                                DiffMode::Split => DiffMode::Unified,
                                            };
                                            let m = sess.diff_mode;
                                            for (_, st) in sess.diff_states.values_mut() {
                                                st.set_mode(m);
                                            }
                                        })
                                        .build(k),
                                    );

                                let diff_view = DiffView::new(
                                    move |app: &AppState| {
                                        &app.active_session()
                                            .diff_states
                                            .get(&dk_get)
                                            .expect("diff state synced")
                                            .1
                                    },
                                    move |app: &mut AppState| {
                                        &mut app
                                            .active_session_mut()
                                            .diff_states
                                            .get_mut(&dk_mut)
                                            .expect("diff state synced")
                                            .1
                                    },
                                )
                                .key(format!("diff-view-{ix}-{bix}"))
                                .build(s, k);

                                details = details.child(
                                    col()
                                        .key(format!("tc-diff-wrap-{ix}-{bix}"))
                                        .w_full()
                                        .gap(4.0)
                                        .child(mode_toggle)
                                        .child(
                                            el().key(format!("tc-diff-box-{ix}-{bix}"))
                                                .w_full()
                                                .h(180.0)
                                                .radius(k.radius.sm)
                                                .border(1.0, k.c.border_muted)
                                                .child(diff_view),
                                        ),
                                );
                            }
                        }
                        ToolCallBlock::Terminal { terminal_id } => {
                            let term_text = thread
                                .terminal(terminal_id)
                                .map(|t| {
                                    let cmd = t
                                        .command
                                        .as_deref()
                                        .map(|c| format!("$ {c}\n"))
                                        .unwrap_or_default();
                                    let exit = t
                                        .exit_status
                                        .as_ref()
                                        .and_then(|e| e.exit_code)
                                        .map(|c| format!("\n[exit {c}]"))
                                        .unwrap_or_default();
                                    format!("{cmd}{}{exit}", t.buffer.plain_text().trim_end())
                                })
                                .unwrap_or_else(|| format!("Terminal `{terminal_id}`"));
                            details = details.child(
                                col()
                                    .key(format!("tc-term-{ix}-{bix}"))
                                    .w_full()
                                    .padding(10.0)
                                    .gap(4.0)
                                    .radius(k.radius.sm)
                                    .fill(k.c.bg_deep)
                                    .border(1.0, k.c.border_muted)
                                    .child(
                                        text(term_text)
                                            .font(k.ty.mono)
                                            .color(k.c.text_base),
                                    ),
                            );
                        }
                        ToolCallBlock::SubagentSession { session_id } => {
                            let sub_id = session_id.clone();
                            let label = thread
                                .find_thread(session_id)
                                .and_then(|sub| sub.title())
                                .unwrap_or(session_id.as_str())
                                .to_string();
                            details = details.child(
                                Button::new(format!("Inspect subagent: {label}"))
                                    .variant(ButtonVariant::Outline)
                                    .control_size(ControlSize::Regular)
                                    .icon(&icons::BRANCH)
                                    .on_press(move |app: &mut AppState| {
                                        app.inspect_subagent(Some(sub_id.clone()));
                                    })
                                    .build(k),
                            );
                        }
                    }
                }

                let tc_id = tc.id.clone();
                let sc = scope.clone();
                let default_open = is_active_tc;
                let coll = Collapsible::new(tc.title.clone(), expanded)
                    .trailing(Badge::new(tc.status.clone()).variant(status_variant).build(k))
                    .on_toggle(move |app: &mut AppState| {
                        app.active_session_mut()
                            .entry_view_state
                            .toggle_tool_call(&sc, &tc_id, default_open);
                    })
                    .child(details)
                    .build(k);

                el().key(format!("entry-tc-{ix}"))
                    .w_full()
                    .padding(8.0)
                    .radius(k.radius.md)
                    .fill(k.c.layer_01)
                    .border(
                        1.0,
                        if is_search_hit {
                            k.c.border_focus
                        } else {
                            k.c.border_muted
                        },
                    )
                    .child(coll)
            }
            ThreadEntry::Compaction(comp) => {
                let expanded = session
                    .entry_view_state
                    .is_compaction_expanded(&scope, &comp.id);
                let cid = comp.id.clone();
                let sc = scope.clone();
                let raw_summary = comp.summary.as_arc_str();
                let summary_text = if raw_summary.trim().is_empty() {
                    "Earlier turns compacted.".to_string()
                } else {
                    raw_summary.to_string()
                };
                el().key(format!("entry-comp-{ix}"))
                    .w_full()
                    .padding(8.0)
                    .radius(k.radius.md)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_muted)
                    .child(
                        Collapsible::new("Context compacted", expanded)
                            .on_toggle(move |app: &mut AppState| {
                                app.active_session_mut()
                                    .entry_view_state
                                    .toggle_compaction(&sc, &cid);
                            })
                            .child(
                                text(summary_text)
                                    .font(k.ty.small)
                                    .color(k.c.text_muted),
                            )
                            .build(k),
                    )
            }
            ThreadEntry::SessionMessage(sm) => el()
                .key(format!("entry-sm-{ix}"))
                .w_full()
                .child(
                    Callout::info()
                        .title(format!(
                            "Message from {}",
                            sm.sender_session_id.as_deref().unwrap_or("subagent")
                        ))
                        .description(sm.content.as_arc_str().to_string())
                        .build(k),
                ),
            ThreadEntry::Error(err) => el()
                .key(format!("entry-err-{ix}"))
                .w_full()
                .child(
                    Callout::danger()
                        .title("Error")
                        .description(err.content.as_arc_str().to_string())
                        .build(k),
                ),
            ThreadEntry::Notice(notice) => el()
                .key(format!("entry-notice-{ix}"))
                .w_full()
                .child(
                    Callout::neutral()
                        .description(notice.content.as_arc_str().to_string())
                        .build(k),
                ),
        };
        list = list.child(entry_el);
    }

    if is_running {
        list = list.child(
            row()
                .key("streaming-indicator")
                .center_y()
                .gap(8.0)
                .child(Spinner::new().size(14.0).build(k))
                .child(
                    text("Agent is working…")
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                ),
        );
    }

    col()
        .key("transcript-scroller")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom: true })
        .child(list)
}
