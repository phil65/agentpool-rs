//! Read-only syntax-highlighted file viewer sheet backed by `gpui-kit`'s `Editor`.

use std::path::PathBuf;

use gpui_kit::{
    AppContext as _, ClipboardItem, Context, ParentElement as _, Styled as _, Window,
    base::input::Position,
    component::{
        ActiveTheme as _, Sizable as _, WindowExt as _,
        alert::Alert,
        button::*,
        h_flex,
        input::{Editor, EditorState},
        label::Label,
    },
    div, px,
};

use crate::chat::ChatAI;

const MAX_PREVIEW_BYTES: usize = 512 * 1024;

/// Map common file extensions to `gpui-kit` / `syntect` language names.
pub(crate) fn language_for_path(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("rs") => "rust",
        Some("py") => "python",
        Some("ts") => "typescript",
        Some("tsx") => "tsx",
        Some("js" | "mjs" | "cjs") => "javascript",
        Some("jsx") => "jsx",
        Some("json") => "json",
        Some("toml") => "toml",
        Some("yaml" | "yml") => "yaml",
        Some("md" | "markdown") => "markdown",
        Some("sh" | "bash" | "zsh") => "bash",
        Some("go") => "go",
        Some("c" | "h") => "c",
        Some("cc" | "cpp" | "cxx" | "hpp") => "cpp",
        Some("html" | "htm") => "html",
        Some("css") => "css",
        Some("sql") => "sql",
        Some("xml" | "svg") => "xml",
        _ => "text",
    }
}

/// Open a read-only `Editor` sheet for a file path (optionally jumping to a 1-based line).
pub(crate) fn open_file_viewer_sheet(
    path: PathBuf,
    line: Option<u32>,
    window: &mut Window,
    cx: &mut Context<ChatAI>,
) {
    let display_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.display().to_string());
    let title = match line {
        Some(l) => format!("{display_name}:{l}"),
        None => display_name,
    };
    let full_path_str = path.display().to_string();
    let lang = language_for_path(&path);

    let load_result = load_file_preview(&path);

    let editor_state = load_result.as_ref().ok().map(|(text, _truncated)| {
        let text = text.clone();
        cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language(lang)
                .line_number(true)
                .soft_wrap(false);
            state.set_value(&text, window, cx);
            if let Some(target_line) = line {
                let row = target_line.saturating_sub(1);
                state.set_cursor_position(Position::new(row, 0), window, cx);
            }
            state
        })
    });

    let load_error = load_result.as_ref().err().cloned();
    let was_truncated = load_result.as_ref().ok().is_some_and(|(_, t)| *t);

    window.open_sheet(cx, move |sheet, _window, cx| {
        let path_for_copy = full_path_str.clone();
        let mut content = div().flex().flex_col().gap_2().size_full();

        content = content.child(
            Label::new(full_path_str.clone())
                .id("file-viewer-path")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        );

        if was_truncated {
            content = content.child(
                Label::new("Preview truncated to 512 KB.")
                    .id("file-viewer-truncated")
                    .text_xs()
                    .text_color(cx.theme().muted_foreground),
            );
        }

        if let Some(err) = &load_error {
            content = content.child(Alert::error("file-viewer-err", err.clone()));
        } else if let Some(state) = &editor_state {
            content = content.child(
                div()
                    .flex_grow(1.0)
                    .min_h_0()
                    .w_full()
                    .child(Editor::new(state).readonly(true).h_full()),
            );
        }

        sheet
            .title(title.clone())
            .size(px(640.))
            .child(content)
            .footer(
                h_flex().justify_end().gap_2().child(
                    Button::new("file-viewer-copy-path")
                        .small()
                        .outline()
                        .cursor_pointer()
                        .label("Copy path")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(path_for_copy.clone()));
                        }),
                ),
            )
    });
}

fn load_file_preview(path: &std::path::Path) -> Result<(String, bool), String> {
    let bytes = std::fs::read(path)
        .map_err(|err| format!("Unable to read `{}`: {err}", path.display()))?;
    let truncated = bytes.len() > MAX_PREVIEW_BYTES;
    let slice = if truncated {
        &bytes[..MAX_PREVIEW_BYTES]
    } else {
        &bytes
    };
    let text = String::from_utf8_lossy(slice).into_owned();
    Ok((text, truncated))
}
