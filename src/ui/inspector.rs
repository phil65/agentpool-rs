//! Right-hand collapsible inspector panel: Debug Log, Project Files, Git Changes, and File Viewer.

use agentpool_core::thread::{DebugDirection, DebugLogFilter, DiffLineKind, GitFileStatus};
use rune::{El, ScrollSpec, col, el, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit,
    TextInput,
};
use rune_theme_opencode::icons;

use crate::state::{AppState, InspectorTab};

pub fn render_inspector(s: &AppState, k: &Kit) -> El {
    let tab_btn = |label: &'static str, tab: InspectorTab| {
        Button::new(label)
            .variant(if s.inspector_tab == tab {
                ButtonVariant::Contrast
            } else {
                ButtonVariant::GhostMuted
            })
            .control_size(ControlSize::Regular)
            .on_press(move |app: &mut AppState| {
                app.inspector_tab = tab;
                match tab {
                    InspectorTab::GitChanges => app.refresh_git_changes(),
                    InspectorTab::Files => app.scan_active_workspace(),
                    _ => {}
                }
            })
            .build(k)
    };

    let tabs = row()
        .key("inspector-tabs")
        .w_full()
        .px(8.0)
        .py(6.0)
        .center_y()
        .gap(4.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .child(tab_btn("Activity", InspectorTab::Activity))
        .child(tab_btn("Logs", InspectorTab::DebugLog))
        .child(tab_btn("Files", InspectorTab::Files))
        .child(tab_btn("Git", InspectorTab::GitChanges))
        .child(tab_btn("Viewer", InspectorTab::FileViewer))
        .child(spacer())
        .child(
            IconButton::new(&icons::CLOSE)
                .variant(IconButtonVariant::GhostMuted)
                .label("Close inspector")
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
    let entries: Vec<_> = conn
        .debug_log
        .entries()
        .iter()
        .filter(|e| filter.matches(e))
        .collect();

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

    let mut rows = col().key("debug-rows").w_full().gap(4.0).px(8.0).pb(8.0);
    for (ix, entry) in entries.iter().rev().take(200).enumerate() {
        let (dir_label, variant) = match entry.direction {
            DebugDirection::Incoming => ("IN", BadgeVariant::Accent),
            DebugDirection::Outgoing => ("OUT", BadgeVariant::Success),
            DebugDirection::System => ("SYS", BadgeVariant::Neutral),
            DebugDirection::Stderr => ("ERR", BadgeVariant::Danger),
        };
        rows = rows.child(
            row()
                .key(format!("dbg-{ix}"))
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
                ),
        );
    }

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

fn render_files_tab(s: &AppState, k: &Kit) -> El {
    let conn = s.active_connection();
    let cwd = conn.active_session_cwd();
    let mut rows = col().key("files-rows").w_full().gap(2.0).padding(8.0);

    rows = rows.child(
        row()
            .w_full()
            .center_y()
            .pb(6.0)
            .child(
                text(cwd.display().to_string())
                    .font(k.ty.small_medium)
                    .color(k.c.text_muted),
            )
            .child(spacer())
            .child(
                IconButton::new(&icons::REFRESH)
                    .variant(IconButtonVariant::GhostMuted)
                    .label("Refresh files")
                    .on_press(|app: &mut AppState| app.scan_active_workspace())
                    .build(k),
            ),
    );

    for (ix, rel) in conn.workspace_files.iter().take(200).enumerate() {
        let full_open = cwd.join(rel);
        let full_attach = cwd.join(rel);
        rows = rows.child(
            row()
                .key(format!("file-row-{ix}"))
                .w_full()
                .center_y()
                .gap(4.0)
                .child(
                    el().grow(1.0).min_w(0.0).child(
                        Button::new(rel.clone())
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Regular)
                            .icon(&icons::FILE_DOCUMENT)
                            .on_press(move |app: &mut AppState| {
                                app.open_file_in_viewer(full_open.clone());
                            })
                            .build(k),
                    ),
                )
                .child(
                    IconButton::new(&icons::PLUS_SMALL)
                        .variant(IconButtonVariant::GhostMuted)
                        .label("Attach to prompt")
                        .on_press(move |app: &mut AppState| {
                            let files = &mut app.active_session_mut().attached_files;
                            if !files.contains(&full_attach) {
                                files.push(full_attach.clone());
                            }
                        })
                        .build(k),
                ),
        );
    }

    col()
        .key("files-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .child(rows)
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
                    .label("Refresh git")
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
        for (ix, file) in snap.files.iter().enumerate() {
            let (badge_label, variant) = match file.status {
                GitFileStatus::Modified => ("M", BadgeVariant::Warning),
                GitFileStatus::Added | GitFileStatus::Untracked => ("A", BadgeVariant::Success),
                GitFileStatus::Deleted => ("D", BadgeVariant::Danger),
                GitFileStatus::Renamed => ("R", BadgeVariant::Accent),
            };
            let rel_str = file.rel_path.display().to_string();
            body = body.child(
                row()
                    .key(format!("git-file-{ix}"))
                    .w_full()
                    .center_y()
                    .gap(6.0)
                    .child(Badge::new(badge_label).variant(variant).build(k))
                    .child(text(rel_str).font(k.ty.mono).color(k.c.text_base))
                    .child(spacer())
                    .child(
                        text(format!("+{} -{}", file.additions, file.deletions))
                            .font(k.ty.mono)
                            .color(k.c.text_muted),
                    ),
            );
        }
        for (dix, fd) in snap.files.iter().take(6).enumerate() {
            let mut diff_box = col()
                .key(format!("git-diff-{dix}"))
                .w_full()
                .padding(6.0)
                .gap(2.0)
                .radius(k.radius.sm)
                .fill(k.c.bg_deep)
                .border(1.0, k.c.border_muted)
                .child(
                    text(fd.rel_path.display().to_string())
                        .font(k.ty.small_medium)
                        .color(k.c.text_muted),
                );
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
/// rest as text.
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
    text(body_text).font(k.ty.mono).color(k.c.text_base)
}
