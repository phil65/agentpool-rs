//! Read-only syntax-highlighted file viewer sheet backed by `gpui-kit`'s `Editor`.

use std::io::Read as _;
use std::path::PathBuf;

use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, IntoElement, ParentElement as _, Render,
    Styled as _, Window,
    base::input::Position,
    component::{
        ActiveTheme as _, Sizable as _, WindowExt as _,
        alert::Alert,
        button::*,
        h_flex,
        input::{Editor, EditorState},
        label::Label,
        spinner::Spinner,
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

enum FileViewerState {
    Loading,
    Loaded {
        editor_state: Entity<EditorState>,
        truncated: bool,
    },
    Error(String),
}

struct FileViewerView {
    full_path_str: String,
    state: FileViewerState,
}

impl FileViewerView {
    fn new(
        path: PathBuf,
        line: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let full_path_str = path.display().to_string();
        let lang = language_for_path(&path);
        let bg = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let load_result = bg.spawn(async move { load_file_preview(&path) }).await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.state = match load_result {
                    Ok((text, truncated)) => {
                        let is_markdown = lang == "markdown";
                        let editor_state = cx.new(|cx| {
                            let mut state = EditorState::new(window, cx)
                                .language(lang)
                                .line_number(true)
                                .soft_wrap(is_markdown);
                            state.set_value(&text, window, cx);
                            if let Some(target_line) = line {
                                let row = target_line.saturating_sub(1);
                                state.set_cursor_position(Position::new(row, 0), window, cx);
                            }
                            state
                        });
                        FileViewerState::Loaded {
                            editor_state,
                            truncated,
                        }
                    }
                    Err(err) => FileViewerState::Error(err),
                };
                cx.notify();
            });
        })
        .detach();

        Self {
            full_path_str,
            state: FileViewerState::Loading,
        }
    }
}

impl Render for FileViewerView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut content = div().flex().flex_col().gap_2().size_full();

        content = content.child(
            Label::new(self.full_path_str.clone())
                .id("file-viewer-path")
                .text_xs()
                .text_color(cx.theme().muted_foreground),
        );

        match &self.state {
            FileViewerState::Loading => {
                content = content.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .py_4()
                        .child(Spinner::new().small())
                        .child(
                            Label::new("Loading file preview...")
                                .id("file-viewer-loading")
                                .text_xs()
                                .text_color(cx.theme().muted_foreground),
                        ),
                );
            }
            FileViewerState::Error(err) => {
                content = content.child(Alert::error("file-viewer-err", err.clone()));
            }
            FileViewerState::Loaded {
                editor_state,
                truncated,
            } => {
                if *truncated {
                    content = content.child(
                        Label::new("Preview truncated to 512 KB.")
                            .id("file-viewer-truncated")
                            .text_xs()
                            .text_color(cx.theme().muted_foreground),
                    );
                }
                content = content.child(
                    div()
                        .flex_grow(1.0)
                        .min_h_0()
                        .w_full()
                        .child(Editor::new(editor_state).readonly(true).h_full()),
                );
            }
        }

        content
    }
}

/// Open a read-only `Editor` sheet for a file path (optionally jumping to a 1-based line).
pub(crate) fn open_file_viewer_sheet(
    path: PathBuf,
    line: Option<u32>,
    window: &mut Window,
    cx: &mut Context<ChatAI>,
) {
    open_file_viewer_sheet_with_title(path, None, line, window, cx);
}

/// Open a read-only `Editor` sheet with an optional custom sheet title (e.g. `Skill: foo — SKILL.md`).
pub(crate) fn open_file_viewer_sheet_with_title(
    path: PathBuf,
    title_override: Option<String>,
    line: Option<u32>,
    window: &mut Window,
    cx: &mut Context<ChatAI>,
) {
    let display_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.display().to_string());
    let title = match title_override {
        Some(custom) => custom,
        None => match line {
            Some(l) => format!("{display_name}:{l}"),
            None => display_name,
        },
    };
    let full_path_str = path.display().to_string();

    let viewer = cx.new(|cx| FileViewerView::new(path, line, window, cx));

    window.open_sheet(cx, move |sheet, _window, _cx| {
        let path_for_copy = full_path_str.clone();
        sheet
            .title(title.clone())
            .size(px(640.))
            .child(viewer.clone())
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
    load_file_preview_with_limit(path, MAX_PREVIEW_BYTES)
}

fn load_file_preview_with_limit(
    path: &std::path::Path,
    max_bytes: usize,
) -> Result<(String, bool), String> {
    let file = std::fs::File::open(path)
        .map_err(|err| format!("Unable to read `{}`: {err}", path.display()))?;
    let cap = (max_bytes as u64).saturating_add(1);
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    file.take(cap)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Unable to read `{}`: {err}", path.display()))?;
    let truncated = bytes.len() > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok((text, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_file_preview_bounds_reads_and_reports_truncation() {
        let dir = std::env::temp_dir().join(format!(
            "chatai-file-viewer-preview-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Exact limit: not truncated
        let exact_path = dir.join("exact.txt");
        let exact_data = vec![b'a'; 128];
        std::fs::write(&exact_path, &exact_data).unwrap();
        let (text, truncated) = load_file_preview_with_limit(&exact_path, 128).unwrap();
        assert!(!truncated);
        assert_eq!(text.len(), 128);

        // One byte over limit: truncated cleanly to limit
        let over_path = dir.join("over.txt");
        let over_data = vec![b'b'; 129];
        std::fs::write(&over_path, &over_data).unwrap();
        let (text, truncated) = load_file_preview_with_limit(&over_path, 128).unwrap();
        assert!(truncated);
        assert_eq!(text.len(), 128);
        assert!(text.bytes().all(|b| b == b'b'));

        // Larger than default MAX_PREVIEW_BYTES (512 KiB): only reads 512 KiB
        let big_path = dir.join("big.log");
        let big_data = vec![b'x'; MAX_PREVIEW_BYTES + 4096];
        std::fs::write(&big_path, &big_data).unwrap();
        let (text, truncated) = load_file_preview(&big_path).unwrap();
        assert!(truncated);
        assert_eq!(text.len(), MAX_PREVIEW_BYTES);

        // Missing file returns descriptive error
        let missing = dir.join("missing.rs");
        let err = load_file_preview(&missing).unwrap_err();
        assert!(err.contains("Unable to read"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
