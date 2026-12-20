//! Right-hand collapsible inspector panel: Debug Log, Project Files, Git Changes, and File Viewer.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use agentpool_core::thread::{
    DebugDirection, DebugLogEntry, DebugLogFilter, DiffLineKind, GitFileStatus,
    git_workspace::ChangedFileDiff,
};
use rune::{El, GrowthSpec, ScrollSpec, Tx, col, el, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, CodeView, ControlSize, FileNode, IconButton,
    IconButtonVariant, Kit, SegmentedControl, TextInput, Tree, TreeItem,
};
use rune_theme_opencode::icons;

use crate::state::{AppState, InspectorTab};

fn active_inspector_version(s: &AppState, dark: bool) -> u64 {
    let mut h = DefaultHasher::new();
    dark.hash(&mut h);
    s.active_connection_id.hash(&mut h);
    std::mem::discriminant(&s.inspector_tab).hash(&mut h);

    let conn = s.active_connection();
    match s.inspector_tab {
        InspectorTab::Activity => {
            conn.active_session_id.hash(&mut h);
            let session = conn.active_session();
            session.viewed_subagent_id.hash(&mut h);
            session.thread.entries_revision().hash(&mut h);
            session.thread.subagents_revision().hash(&mut h);
        }
        InspectorTab::DebugLog => {
            conn.debug_log.revision().hash(&mut h);
            conn.debug_search.hash(&mut h);
        }
        InspectorTab::Files => {
            conn.active_session_cwd().hash(&mut h);
            conn.workspace_file_tree_rev.hash(&mut h);
            conn.files_search.hash(&mut h);
            conn.workspace_file_tree.visible_len().hash(&mut h);
            conn.workspace_file_tree.cursor().hash(&mut h);
            for i in 0..conn.workspace_file_tree.visible_len().min(128) {
                conn.workspace_file_tree.visible_id(i).hash(&mut h);
            }
        }
        InspectorTab::GitChanges => match &s.git_changes {
            None => 0u8.hash(&mut h),
            Some(snap) => {
                1u8.hash(&mut h);
                snap.branch.hash(&mut h);
                snap.files.len().hash(&mut h);
                for f in &snap.files {
                    f.rel_path.hash(&mut h);
                    std::mem::discriminant(&f.status).hash(&mut h);
                    f.additions.hash(&mut h);
                    f.deletions.hash(&mut h);
                    f.lines.len().hash(&mut h);
                }
            }
        },
        InspectorTab::FileViewer => match &s.file_viewer {
            None => 0u8.hash(&mut h),
            Some(v) => {
                1u8.hash(&mut h);
                v.path.hash(&mut h);
                v.language.hash(&mut h);
                v.loading.hash(&mut h);
                v.truncated.hash(&mut h);
                v.error.hash(&mut h);
                v.content.hash(&mut h);
                s.inspector_pane.width().to_bits().hash(&mut h);
            }
        },
    }
    h.finish().max(1)
}

pub fn render_inspector(s: &AppState, k: &Kit) -> El {
    let active = s.inspector_pane.is_open() || s.inspector_pane.is_resizing();
    if active {
        let ver = active_inspector_version(s, k.dark);
        s.inspector_frozen_version.set(ver);
        return rune::memo("inspector-panel", (ver, k.dark), || {
            render_inspector_inner(s, k)
        });
    }
    // `SplitView` keeps `inspector-pane` mounted at width 0 / opacity 0 while closed:
    // before first open, mount an empty shell; after closing, freeze the last open version so the
    // close spring glides out smoothly and hidden tokens/keystrokes do zero rebuild work.
    let frozen = s.inspector_frozen_version.get();
    if frozen == 0 {
        return rune::memo("inspector-panel", (0u64, k.dark), || {
            col()
                .key("inspector-panel")
                .w_full()
                .h_full()
                .fill(k.c.bg_base)
        });
    }
    rune::memo("inspector-panel", (frozen, k.dark), || {
        render_inspector_inner(s, k)
    })
}

fn render_inspector_inner(s: &AppState, k: &Kit) -> El {
    const TAB_ORDER: [InspectorTab; 5] = [
        InspectorTab::Activity,
        InspectorTab::DebugLog,
        InspectorTab::Files,
        InspectorTab::GitChanges,
        InspectorTab::FileViewer,
    ];
    let selected = TAB_ORDER.iter().position(|&t| t == s.inspector_tab);
    let seg = SegmentedControl::new(&["Activity", "Logs", "Files", "Git", "Viewer"], selected)
        .as_tabs()
        .width(None)
        .on_pick(|app: &mut AppState, ix: usize, _: &mut Tx| {
            let Some(&tab) = TAB_ORDER.get(ix) else {
                return;
            };
            app.inspector_tab = tab;
            match tab {
                InspectorTab::GitChanges => app.refresh_git_changes(),
                InspectorTab::Files => app.scan_active_workspace(),
                _ => {}
            }
        })
        .build(k);

    let tabs = row()
        .key("inspector-tabs")
        .w_full()
        .px(8.0)
        .py(6.0)
        .center_y()
        .gap(6.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .child(el().grow(1.0).min_w(0.0).child(seg))
        .child(
            IconButton::new(&icons::CLOSE)
                .variant(IconButtonVariant::GhostMuted)
                .help("Close inspector")
                .on_press(|app: &mut AppState| app.inspector_pane.set_open(false))
                .build(k),
        );

    let body = match s.inspector_tab {
        InspectorTab::Activity => crate::ui::activity::render_activity_tab(s, k),
        InspectorTab::DebugLog => render_debug_log(s, k),
        InspectorTab::Files => render_files_tab(s, k),
        InspectorTab::GitChanges => render_git_tab(s, k),
        InspectorTab::FileViewer => render_file_viewer_tab(s, k),
    };

    col()
        .key("inspector-panel")
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .child(tabs)
        .child(body)
}

fn render_debug_log(s: &AppState, k: &Kit) -> El {
    let conn = s.active_connection();
    let filter = DebugLogFilter::new(None, &conn.debug_search.text);
    // Newest-first filtered snapshot, built lazily per visible row via `virtual_rows`.
    let entries: Arc<[DebugLogEntry]> = conn
        .debug_log
        .entries()
        .iter()
        .rev()
        .filter(|e| filter.matches(e))
        .cloned()
        .collect::<Vec<_>>()
        .into();
    let entry_count = entries.len();
    let mut ver_hash = DefaultHasher::new();
    s.active_connection_id.hash(&mut ver_hash);
    conn.debug_log.revision().hash(&mut ver_hash);
    conn.debug_search.text.hash(&mut ver_hash);
    k.dark.hash(&mut ver_hash);
    let rows_version = ver_hash.finish();

    let controls = row()
        .key("debug-controls")
        .w_full()
        .padding(8.0)
        .center_y()
        .gap(6.0)
        .child(
            el().key("debug-search-wrap").grow(1.0).min_w(0.0).child(
                TextInput::new(&conn.debug_search)
                    .width(None)
                    .placeholder("Filter ACP events…")
                    .on_edit(|app: &mut AppState| &mut app.active_connection_mut().debug_search)
                    .build(k),
            ),
        )
        .child(
            Button::new("Clear")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .on_press(|app: &mut AppState| app.active_connection_mut().debug_log.clear())
                .build(k),
        );

    let keys_entries = Arc::clone(&entries);
    let rows_entries = Arc::clone(&entries);
    let kit = k.clone();
    let rows = col()
        .key("debug-rows")
        .w_full()
        .gap(4.0)
        .px(8.0)
        .pb(8.0)
        .growth(GrowthSpec::default())
        .virtual_rows(
            entry_count,
            24.0,
            move |_: &AppState, ix| format!("dbg-{}", keys_entries[ix].seq).into(),
            move |_: &AppState, ix| render_debug_log_row(&rows_entries[ix], &kit),
        )
        .virtual_rows_version(rows_version);

    col()
        .key("debug-tab")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(controls)
        .child(
            col()
                .key("debug-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(rows),
        )
}

fn render_debug_log_row(entry: &DebugLogEntry, k: &Kit) -> El {
    let (dir_label, variant) = match entry.direction {
        DebugDirection::Incoming => ("IN", BadgeVariant::Accent),
        DebugDirection::Outgoing => ("OUT", BadgeVariant::Success),
        DebugDirection::System => ("SYS", BadgeVariant::Neutral),
        DebugDirection::Stderr => ("ERR", BadgeVariant::Danger),
    };
    row()
        .key(format!("dbg-{}", entry.seq))
        .w_full()
        .center_y()
        .gap(6.0)
        .child(Badge::new(dir_label).variant(variant).build(k))
        .child(
            text(entry.kind.clone())
                .font(k.ty.mono)
                .color(k.c.text_base),
        )
        .child(
            text(entry.summary.clone())
                .font(k.ty.small)
                .color(k.c.text_muted),
        )
}

fn render_files_tab(s: &AppState, k: &Kit) -> El {
    let conn = s.active_connection();
    let cwd = conn.active_session_cwd();
    let filter_query = conn.files_search.text.trim().to_string();

    let header = col()
        .key("files-header")
        .w_full()
        .px(8.0)
        .pt(8.0)
        .pb(6.0)
        .gap(6.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(4.0)
                .child(
                    text(cwd.display().to_string())
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted)
                        .truncate(),
                )
                .child(spacer())
                .child(
                    IconButton::new(&icons::REFRESH)
                        .variant(IconButtonVariant::GhostMuted)
                        .help("Refresh files")
                        .on_press(|app: &mut AppState| app.scan_active_workspace())
                        .build(k),
                ),
        )
        .child(
            TextInput::new(&conn.files_search)
                .width(None)
                .placeholder("Filter files…")
                .on_edit(|app: &mut AppState| &mut app.active_connection_mut().files_search)
                .on_change(|app: &mut AppState, _: &mut Tx| {
                    app.active_connection_mut().apply_files_filter();
                })
                .build(k),
        );

    let cwd_for_row = cwd.clone();
    let cwd_for_open = cwd;
    let kit_for_row = k.clone();
    let tree = Tree::new(
        |app: &AppState| &app.active_connection().workspace_file_tree,
        |app: &mut AppState| &mut app.active_connection_mut().workspace_file_tree,
        FileNode::label,
    )
    .name("Project files")
    .open_on_click(true)
    .scroll_bar(true)
    .row(move |node, tree_row| {
        let mut item = TreeItem::file(node, tree_row);
        if !filter_query.is_empty() {
            item = item.highlight(filter_query.clone());
        }
        if !node.dir {
            let full_tab = cwd_for_row.join(&node.path);
            let full_split = full_tab.clone();
            let full_attach = full_tab.clone();
            let file_key = node.path.replace('/', "_");
            item = item.trailing(
                row()
                    .center_y()
                    .gap(2.0)
                    .child(
                        IconButton::new(&icons::OPEN_FILE)
                            .variant(IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .help("Open in tab")
                            .on_press(move |app: &mut AppState| {
                                app.open_file_in_tab(full_tab.clone(), false);
                            })
                            .build(&kit_for_row)
                            .key(format!("file-tree-open-tab-{file_key}")),
                    )
                    .child(
                        IconButton::new(&icons::LAYOUT_RIGHT)
                            .variant(IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .help("Open in split")
                            .on_press(move |app: &mut AppState| {
                                app.open_file_in_tab(full_split.clone(), true);
                            })
                            .build(&kit_for_row)
                            .key(format!("file-tree-open-split-{file_key}")),
                    )
                    .child(
                        IconButton::new(&icons::PLUS_SMALL)
                            .variant(IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .help("Attach to prompt")
                            .on_press(move |app: &mut AppState| {
                                let files = &mut app.active_session_mut().attached_files;
                                if !files.contains(&full_attach) {
                                    files.push(full_attach.clone());
                                }
                            })
                            .build(&kit_for_row)
                            .key(format!("file-tree-attach-{file_key}")),
                    ),
            );
        }
        item
    })
    .on_open(move |app: &mut AppState, id: &str, _: &mut Tx| {
        app.open_file_in_tab(cwd_for_open.join(id), true);
    })
    .build(s, k)
    .grow(1.0)
    .min_h(0.0);

    col()
        .key("files-tab")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(header)
        .child(tree)
}

fn unified_patch_from_git_file(file: &ChangedFileDiff) -> String {
    let rel = file.rel_path.display();
    let mut patch = String::new();
    patch.push_str(&format!("diff --git a/{rel} b/{rel}\n"));
    match file.status {
        GitFileStatus::Added | GitFileStatus::Untracked => {
            patch.push_str("--- /dev/null\n");
            patch.push_str(&format!("+++ b/{rel}\n"));
        }
        GitFileStatus::Deleted => {
            patch.push_str(&format!("--- a/{rel}\n"));
            patch.push_str("+++ /dev/null\n");
        }
        GitFileStatus::Modified | GitFileStatus::Renamed => {
            patch.push_str(&format!("--- a/{rel}\n"));
            patch.push_str(&format!("+++ b/{rel}\n"));
        }
    }
    for line in &file.lines {
        patch.push_str(&line.text);
        patch.push('\n');
    }
    patch
}

fn render_git_tab(s: &AppState, k: &Kit) -> El {
    let mut body = col().key("git-body").w_full().gap(8.0).padding(8.0);
    body = body.child(
        row()
            .w_full()
            .center_y()
            .child(
                text(
                    s.git_changes
                        .as_ref()
                        .and_then(|g| g.branch.clone())
                        .map(|b| format!("Branch: {b}"))
                        .unwrap_or_else(|| "Git Changes".into()),
                )
                .font(k.ty.small_medium)
                .color(k.c.text_base),
            )
            .child(spacer())
            .child(
                IconButton::new(&icons::REFRESH)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Refresh git")
                    .on_press(|app: &mut AppState| app.refresh_git_changes())
                    .build(k),
            ),
    );

    if let Some(snap) = &s.git_changes {
        if snap.files.is_empty() {
            body = body.child(
                text("Working tree clean")
                    .font(k.ty.small)
                    .color(k.c.text_muted),
            );
        }
        let git_cwd = s.active_connection().cwd.clone();
        for (ix, file) in snap.files.iter().enumerate() {
            let (badge_label, variant) = match file.status {
                GitFileStatus::Modified => ("M", BadgeVariant::Warning),
                GitFileStatus::Added | GitFileStatus::Untracked => ("A", BadgeVariant::Success),
                GitFileStatus::Deleted => ("D", BadgeVariant::Danger),
                GitFileStatus::Renamed => ("R", BadgeVariant::Accent),
            };
            let rel_str = file.rel_path.display().to_string();
            let diff_title = format!("Diff · {rel_str}");
            let diff_patch = unified_patch_from_git_file(file);
            let has_diff_lines = !file.lines.is_empty();
            let full_file_path = git_cwd.join(&file.rel_path);
            let can_open_file = !matches!(file.status, GitFileStatus::Deleted);
            let mut file_row = row()
                .key(format!("git-file-{ix}"))
                .w_full()
                .center_y()
                .gap(6.0)
                .child(Badge::new(badge_label).variant(variant).build(k))
                .child(
                    el().min_w(0.0).shrink().child(
                        text(rel_str)
                            .font(k.ty.mono)
                            .color(k.c.text_base)
                            .truncate(),
                    ),
                )
                .child(spacer())
                .child(
                    text(format!("+{} -{}", file.additions, file.deletions))
                        .font(k.ty.mono)
                        .color(k.c.text_muted),
                );
            if can_open_file {
                file_row = file_row.child(
                    IconButton::new(&icons::FILE_DOCUMENT)
                        .variant(IconButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .help("Open file in tab")
                        .on_press(move |app: &mut AppState| {
                            app.open_file_in_tab(full_file_path.clone(), false);
                        })
                        .build(k)
                        .key(format!("git-file-open-file-{ix}")),
                );
            }
            if has_diff_lines {
                let diff_title_split = diff_title.clone();
                let diff_patch_split = diff_patch.clone();
                file_row = file_row
                    .child(
                        IconButton::new(&icons::OPEN_FILE)
                            .variant(IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .help("Open diff in tab")
                            .on_press(move |app: &mut AppState| {
                                app.open_diff_in_tab(diff_title.clone(), diff_patch.clone(), false);
                            })
                            .build(k)
                            .key(format!("git-file-open-diff-{ix}")),
                    )
                    .child(
                        IconButton::new(&icons::LAYOUT_RIGHT)
                            .variant(IconButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .help("Open diff in split")
                            .on_press(move |app: &mut AppState| {
                                app.open_diff_in_tab(
                                    diff_title_split.clone(),
                                    diff_patch_split.clone(),
                                    true,
                                );
                            })
                            .build(k)
                            .key(format!("git-file-open-diff-split-{ix}")),
                    );
            }
            body = body.child(file_row);
        }
        for (dix, fd) in snap.files.iter().take(6).enumerate() {
            let rel_title = fd.rel_path.display().to_string();
            let card_diff_title = format!("Diff · {rel_title}");
            let card_diff_patch = unified_patch_from_git_file(fd);
            let mut card_hdr = row()
                .key(format!("git-diff-hdr-{dix}"))
                .w_full()
                .center_y()
                .gap(6.0)
                .child(
                    el().min_w(0.0).shrink().child(
                        text(rel_title)
                            .font(k.ty.small_medium)
                            .color(k.c.text_muted)
                            .truncate(),
                    ),
                )
                .child(spacer());
            if !fd.lines.is_empty() {
                let split_title = card_diff_title.clone();
                let split_patch = card_diff_patch.clone();
                card_hdr = card_hdr
                    .child(
                        Button::new("Tab")
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .icon(&icons::OPEN_FILE)
                            .on_press(move |app: &mut AppState| {
                                app.open_diff_in_tab(
                                    card_diff_title.clone(),
                                    card_diff_patch.clone(),
                                    false,
                                );
                            })
                            .build(k)
                            .key(format!("git-diff-open-tab-{dix}")),
                    )
                    .child(
                        Button::new("Split")
                            .variant(ButtonVariant::GhostMuted)
                            .control_size(ControlSize::Small)
                            .icon(&icons::LAYOUT_RIGHT)
                            .on_press(move |app: &mut AppState| {
                                app.open_diff_in_tab(
                                    split_title.clone(),
                                    split_patch.clone(),
                                    true,
                                );
                            })
                            .build(k)
                            .key(format!("git-diff-open-split-{dix}")),
                    );
            }
            let mut diff_box = col()
                .key(format!("git-diff-{dix}"))
                .w_full()
                .padding(6.0)
                .gap(2.0)
                .radius(k.radius.sm)
                .fill(k.c.bg_deep)
                .border(1.0, k.c.border_muted)
                .child(card_hdr);
            for (lix, line) in fd.lines.iter().take(40).enumerate() {
                let color = match line.kind {
                    DiffLineKind::Added => k.c.success.fg,
                    DiffLineKind::Removed => k.c.danger.fg,
                    DiffLineKind::Hunk => k.c.text_accent,
                    DiffLineKind::Context | DiffLineKind::Meta => k.c.text_muted,
                };
                diff_box = diff_box.child(
                    el().key(format!("gdl-{dix}-{lix}"))
                        .child(text(line.text.clone()).font(k.ty.mono).color(color)),
                );
            }
            body = body.child(diff_box);
        }
    } else {
        body = body.child(
            text("Click refresh to inspect git changes")
                .font(k.ty.small)
                .color(k.c.text_muted),
        );
    }

    col()
        .key("git-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(body)
}

fn render_file_viewer_tab(s: &AppState, k: &Kit) -> El {
    let Some(viewer) = &s.file_viewer else {
        return col()
            .key("viewer-empty")
            .w_full()
            .grow(1.0)
            .center()
            .padding(16.0)
            .child(
                text("Click any file path to preview it here.")
                    .font(k.ty.small)
                    .color(k.c.text_muted),
            );
    };

    let mut header = row()
        .key("viewer-header")
        .w_full()
        .padding(8.0)
        .center_y()
        .gap(6.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .child(
            text(
                viewer
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_string(),
            )
            .font(k.ty.small_medium)
            .color(k.c.text_base),
        )
        .child(
            Badge::new(viewer.language)
                .variant(BadgeVariant::Subtle)
                .build(k),
        );
    if viewer.truncated {
        header = header.child(
            Badge::new("Truncated")
                .variant(BadgeVariant::Warning)
                .build(k),
        );
    }

    let body_text = if viewer.loading {
        "Loading file…".to_string()
    } else if let Some(err) = &viewer.error {
        err.clone()
    } else {
        viewer.content.clone().unwrap_or_default()
    };

    col()
        .key("viewer-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(header)
        .child(
            col()
                .key("viewer-scroll")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .padding(10.0)
                .child(viewer_content(s, k, viewer, body_text)),
        )
}

/// A file's content in the viewer: `.excalidraw` drawings drawn (fitted to the panel), the
/// rest in a syntax-highlighted [`CodeView`] with line numbers.
fn viewer_content(
    s: &AppState,
    k: &Kit,
    viewer: &crate::state::FileViewerState,
    body_text: String,
) -> El {
    let drawing = viewer
        .path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("excalidraw"))
        && !viewer.loading
        && !viewer.truncated
        && viewer.error.is_none();
    if drawing && let Ok(sketch) = crate::ui::sketch::sketch(&body_text, k.dark) {
        let width = (s.inspector_pane.width() - 24.0).max(120.0);
        return crate::ui::sketch::sketch_view("viewer-sketch", &sketch, width, 2000.0);
    }
    if viewer.loading || viewer.error.is_some() {
        return text(body_text).font(k.ty.mono).color(k.c.text_muted);
    }
    CodeView::shared(body_text)
        .key(format!("viewer-code:{}", viewer.path.display()))
        .plain()
        .padding(4.0, 2.0)
        .language(viewer.language)
        .by_line(true)
        .build(k)
}
