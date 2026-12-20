//! Non-session workspace tab renderers (`File`, `Media`, and `Diff`) mounted inside
//! `Dock` leaf panes alongside chat `Session` tabs.

use std::path::Path;
use std::sync::Arc;

use agentpool_core::file_preview::language_for_path;
use rune::{El, FileDialogOptions, Image, ScrollSpec, Tx, col, el, row, spacer, text};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, CodeView, ControlSize, IconButton,
    IconButtonVariant, ImageZoom, Kit, Preview, Spinner,
    diff::{DiffMode, DiffState, DiffView},
};
use rune_theme_opencode::icons;

use crate::state::{AppState, FileViewerState, PaneId};

/// Renders a workspace `File` tab: syntax-highlighted [`CodeView`] for code/text files, or an
/// inline rendered drawing via [`super::sketch`] for `.excalidraw` files.
pub fn render_file_tab(s: &AppState, pane_id: PaneId, tab_id: u64, path: &Path, k: &Kit) -> El {
    let viewer = s
        .file_previews
        .get(path)
        .or_else(|| s.file_viewer.as_ref().filter(|v| v.path == path));

    let is_excalidraw = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("excalidraw"));
    let language = viewer.map_or_else(|| language_for_path(path), |v| v.language);
    let badge_label = if is_excalidraw {
        "Excalidraw"
    } else {
        language
    };

    let cwd = s.active_connection().active_session_cwd();
    let display_path = path
        .strip_prefix(&cwd)
        .unwrap_or(path)
        .display()
        .to_string();

    let reload_path = path.to_path_buf();
    let copy_path = path.display().to_string();

    let mut header = row()
        .key(format!("file-tab-bar-p{pane_id}-t{tab_id}"))
        .w_full()
        .px(12.0)
        .py(6.0)
        .center_y()
        .gap(8.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .child(
            el().key(format!("file-tab-path-p{pane_id}-t{tab_id}"))
                .min_w(0.0)
                .shrink()
                .child(
                    text(display_path)
                        .font(k.ty.small_medium)
                        .color(k.c.text_base)
                        .truncate(),
                ),
        )
        .child(
            Badge::new(badge_label)
                .variant(BadgeVariant::Subtle)
                .build(k)
                .key(format!("file-tab-lang-p{pane_id}-t{tab_id}")),
        );

    if viewer.is_some_and(|v| v.truncated) {
        header = header.child(
            Badge::new("Truncated")
                .variant(BadgeVariant::Warning)
                .build(k)
                .key(format!("file-tab-trunc-p{pane_id}-t{tab_id}")),
        );
    }

    header = header
        .child(spacer())
        .child(
            IconButton::new(&icons::REFRESH)
                .variant(IconButtonVariant::GhostMuted)
                .help("Reload file")
                .on_press(move |app: &mut AppState| {
                    app.reload_file_preview(reload_path.clone());
                })
                .build(k)
                .key(format!("file-tab-reload-p{pane_id}-t{tab_id}")),
        )
        .child(
            IconButton::new(&icons::COPY)
                .variant(IconButtonVariant::GhostMuted)
                .help("Copy path")
                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                    tx.copy(copy_path.clone());
                    app.toast = Some("Copied file path".into());
                })
                .build(k)
                .key(format!("file-tab-copy-p{pane_id}-t{tab_id}")),
        );

    let pane_width = s
        .workspace
        .pane(pane_id)
        .map(|g| {
            if g.content_width > 1.0 {
                g.content_width
            } else if g.strip_width > 1.0 {
                g.strip_width
            } else {
                640.0
            }
        })
        .unwrap_or(640.0);

    let body_content =
        render_file_body(pane_id, tab_id, path, viewer, is_excalidraw, pane_width, k);

    let scroller = col()
        .key(format!("file-tab-scroll-p{pane_id}-t{tab_id}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .padding(12.0)
        .on_layout_tx(move |app: &mut AppState, [_, _, w, _], tx| {
            if let Some(group) = app.workspace.pane_mut(pane_id)
                && (group.content_width - w).abs() > 0.5
            {
                group.content_width = w;
                return;
            }
            tx.live_only();
        })
        .child(body_content);

    col()
        .key(format!("file-tab-p{pane_id}-t{tab_id}"))
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .fill(k.c.bg_base)
        .child(header)
        .child(scroller)
}

fn render_file_body(
    pane_id: PaneId,
    tab_id: u64,
    path: &Path,
    viewer: Option<&FileViewerState>,
    is_excalidraw: bool,
    pane_width: f32,
    k: &Kit,
) -> El {
    let Some(viewer) = viewer else {
        return row()
            .key(format!("file-tab-loading-p{pane_id}-t{tab_id}"))
            .w_full()
            .padding(16.0)
            .center_y()
            .gap(8.0)
            .child(Spinner::new().size(14.0).build(k))
            .child(text("Loading file…").font(k.ty.small).color(k.c.text_muted));
    };

    if viewer.loading {
        return row()
            .key(format!("file-tab-loading-p{pane_id}-t{tab_id}"))
            .w_full()
            .padding(16.0)
            .center_y()
            .gap(8.0)
            .child(Spinner::new().size(14.0).build(k))
            .child(text("Loading file…").font(k.ty.small).color(k.c.text_muted));
    }

    if let Some(err) = &viewer.error {
        return el()
            .key(format!("file-tab-error-p{pane_id}-t{tab_id}"))
            .w_full()
            .child(
                Callout::danger()
                    .title("Could not open file")
                    .description(err.clone())
                    .build(k),
            );
    }

    let content = viewer.content.clone().unwrap_or_default();

    if is_excalidraw
        && !viewer.truncated
        && let Ok(sketch) = super::sketch::sketch(&content, k.dark)
    {
        let avail_w = (pane_width - 36.0).max(160.0);
        let caption = format!(
            "{} elements · {}×{}",
            sketch.elements, sketch.size[0] as u32, sketch.size[1] as u32
        );
        return col()
            .key(format!("tab-sketch-wrap-p{pane_id}-t{tab_id}"))
            .w_full()
            .items_center()
            .gap(10.0)
            .child(
                el().key(format!("tab-sketch-frame-p{pane_id}-t{tab_id}"))
                    .padding(10.0)
                    .radius(k.radius.md)
                    .fill(k.c.bg_deep)
                    .border(1.0, k.c.border_muted)
                    .child(super::sketch::sketch_view(
                        &format!("tab-sketch-p{pane_id}-t{tab_id}"),
                        &sketch,
                        avail_w,
                        2400.0,
                    )),
            )
            .child(text(caption).font(k.ty.small).color(k.c.text_muted));
    }

    CodeView::shared(content)
        .key(format!(
            "file-tab-code-p{pane_id}-t{tab_id}:{}",
            path.display()
        ))
        .plain()
        .padding(8.0, 4.0)
        .language(viewer.language)
        .by_line(true)
        .build(k)
}

/// Renders an interactive zoomable/pannable `Media` tab with Fit / 100% / Zoom +/- / Save controls.
#[allow(clippy::too_many_arguments)]
pub fn render_media_tab(
    _s: &AppState,
    pane_id: PaneId,
    tab_id: u64,
    title: &str,
    image: &Image,
    bytes: Option<&Arc<[u8]>>,
    zoom: &ImageZoom,
    reduced_motion: bool,
    k: &Kit,
) -> El {
    let natural = image.intrinsic_size().unwrap_or([800.0, 600.0]);
    let dims = image
        .intrinsic_size()
        .map(|[w, h]| format!("{}×{}", w as u32, h as u32));
    let zoom_label = format!("{}%", zoom.level());

    let mut header = row()
        .key(format!("media-tab-bar-p{pane_id}-t{tab_id}"))
        .w_full()
        .px(12.0)
        .py(6.0)
        .center_y()
        .gap(8.0)
        .flex_wrap()
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .child(
            el().key(format!("media-tab-title-p{pane_id}-t{tab_id}"))
                .min_w(0.0)
                .shrink()
                .child(
                    text(title.to_string())
                        .font(k.ty.small_medium)
                        .color(k.c.text_base)
                        .truncate(),
                ),
        );

    if let Some(dims_str) = dims {
        header = header.child(
            Badge::new(dims_str)
                .variant(BadgeVariant::Subtle)
                .build(k)
                .key(format!("media-tab-dims-p{pane_id}-t{tab_id}")),
        );
    }

    let mut controls = row()
        .key(format!("media-tab-controls-p{pane_id}-t{tab_id}"))
        .center_y()
        .gap(4.0)
        .child(
            IconButton::new(&icons::MINUS)
                .variant(IconButtonVariant::GhostMuted)
                .disabled(!zoom.can_zoom_out())
                .help("Zoom out")
                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                    app.workspace.media_zoom_mut(pane_id, tab_id).zoom_out(tx);
                })
                .build(k)
                .key(format!("media-zoom-out-p{pane_id}-t{tab_id}")),
        )
        .child(
            text(zoom_label)
                .key(format!("media-zoom-pct-p{pane_id}-t{tab_id}"))
                .font(k.ty.mono)
                .color(k.c.text_muted),
        )
        .child(
            IconButton::new(&icons::PLUS)
                .variant(IconButtonVariant::GhostMuted)
                .disabled(!zoom.can_zoom_in())
                .help("Zoom in")
                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                    app.workspace.media_zoom_mut(pane_id, tab_id).zoom_in(tx);
                })
                .build(k)
                .key(format!("media-zoom-in-p{pane_id}-t{tab_id}")),
        )
        .child(
            Button::new("Fit")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                    app.workspace.media_zoom_mut(pane_id, tab_id).fit(tx);
                })
                .build(k)
                .key(format!("media-zoom-fit-p{pane_id}-t{tab_id}")),
        )
        .child(
            Button::new("100%")
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                    app.workspace
                        .media_zoom_mut(pane_id, tab_id)
                        .actual_size(tx);
                })
                .build(k)
                .key(format!("media-zoom-100-p{pane_id}-t{tab_id}")),
        );

    if let Some(raw_bytes) = bytes {
        let bytes_save = Arc::clone(raw_bytes);
        let default_name = title.to_string();
        controls = controls.child(
            Button::new("Save…")
                .variant(ButtonVariant::Outline)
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
                .build(k)
                .key(format!("media-save-p{pane_id}-t{tab_id}")),
        );
    }

    header = header.child(spacer()).child(controls);

    let surface = Preview::pane(
        move |app: &mut AppState| app.workspace.media_zoom_mut(pane_id, tab_id),
        natural,
        el().key(format!("media-tab-img-p{pane_id}-t{tab_id}"))
            .pixels(image.pixels()),
    )
    .key(format!("media-tab-surface-p{pane_id}-t{tab_id}"))
    .inset([16.0, 16.0, 16.0, 16.0])
    .radius(k.radius.md)
    .backdrop_fill(k.c.bg_deep)
    .label(title.to_string())
    .build_auto(zoom, k, reduced_motion);

    col()
        .key(format!("media-tab-p{pane_id}-t{tab_id}"))
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .fill(k.c.bg_base)
        .child(header)
        .child(surface)
}

/// Renders a full-height unified/split `Diff` tab with mode toggle and patch copy action.
pub fn render_diff_tab(
    s: &AppState,
    pane_id: PaneId,
    tab_id: u64,
    title: &str,
    patch: &str,
    diff_state: &DiffState,
    k: &Kit,
) -> El {
    let split = diff_state.mode() == DiffMode::Split;
    let file_count = diff_state.files().len();
    let count_label = if file_count == 1 {
        "1 file".to_string()
    } else {
        format!("{file_count} files")
    };
    let patch_copy = patch.to_string();

    let header = row()
        .key(format!("diff-tab-bar-p{pane_id}-t{tab_id}"))
        .w_full()
        .px(12.0)
        .py(6.0)
        .center_y()
        .gap(8.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .child(
            el().key(format!("diff-tab-title-p{pane_id}-t{tab_id}"))
                .min_w(0.0)
                .shrink()
                .child(
                    text(title.to_string())
                        .font(k.ty.small_medium)
                        .color(k.c.text_base)
                        .truncate(),
                ),
        )
        .child(
            Badge::new(count_label)
                .variant(BadgeVariant::Subtle)
                .build(k)
                .key(format!("diff-tab-count-p{pane_id}-t{tab_id}")),
        )
        .child(spacer())
        .child(
            Button::new(if split { "Unified" } else { "Split" })
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Regular)
                .icon(if split {
                    &icons::UNIFIED
                } else {
                    &icons::SPLIT
                })
                .on_press(move |app: &mut AppState| {
                    let st = app.workspace.diff_state_mut(pane_id, tab_id);
                    let next = match st.mode() {
                        DiffMode::Unified => DiffMode::Split,
                        DiffMode::Split => DiffMode::Unified,
                    };
                    st.set_mode(next);
                })
                .build(k)
                .key(format!("diff-tab-mode-p{pane_id}-t{tab_id}")),
        )
        .child(
            IconButton::new(&icons::COPY)
                .variant(IconButtonVariant::GhostMuted)
                .help("Copy patch")
                .on_press(move |app: &mut AppState, tx: &mut Tx| {
                    tx.copy(patch_copy.clone());
                    app.toast = Some("Copied diff patch".into());
                })
                .build(k)
                .key(format!("diff-tab-copy-p{pane_id}-t{tab_id}")),
        );

    let body = if diff_state.files().is_empty() {
        col()
            .key(format!("diff-tab-fallback-p{pane_id}-t{tab_id}"))
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::default())
            .padding(12.0)
            .child(if patch.trim().is_empty() {
                text("No diff hunks to display.")
                    .font(k.ty.small)
                    .color(k.c.text_muted)
            } else {
                CodeView::shared(patch.to_string())
                    .key(format!("diff-tab-raw-p{pane_id}-t{tab_id}"))
                    .plain()
                    .padding(8.0, 4.0)
                    .language("diff")
                    .by_line(true)
                    .build(k)
            })
    } else {
        let view = DiffView::new(
            move |app: &AppState| app.workspace.diff_state(pane_id, tab_id),
            move |app: &mut AppState| app.workspace.diff_state_mut(pane_id, tab_id),
        )
        .key(format!("diff-tab-view-p{pane_id}-t{tab_id}"))
        .build(s, k);

        el().key(format!("diff-tab-body-p{pane_id}-t{tab_id}"))
            .w_full()
            .grow(1.0)
            .min_w(0.0)
            .min_h(0.0)
            .child(view)
    };

    col()
        .key(format!("diff-tab-p{pane_id}-t{tab_id}"))
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .fill(k.c.bg_base)
        .child(header)
        .child(body)
}
