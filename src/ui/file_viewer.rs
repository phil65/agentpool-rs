//! Language detection and bounded file preview loader for the docked read-only
//! syntax-highlighted [`crate::ui::panels::FileViewerPanel`].

use std::io::Read as _;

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

pub(crate) fn load_file_preview(path: &std::path::Path) -> Result<(String, bool), String> {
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
        let exact = dir.join("exact.txt");
        std::fs::write(&exact, vec![b'a'; 64]).unwrap();
        let (text, truncated) = load_file_preview_with_limit(&exact, 64).unwrap();
        assert_eq!(text.len(), 64);
        assert!(!truncated);

        // Over limit: truncated to exact max_bytes without reading full file
        let large = dir.join("large.txt");
        std::fs::write(&large, vec![b'b'; 200]).unwrap();
        let (text, truncated) = load_file_preview_with_limit(&large, 64).unwrap();
        assert_eq!(text.len(), 64);
        assert!(truncated);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
