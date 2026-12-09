//! GPUI-free workspace file scanner and `@file` mention autocomplete matcher.

use std::path::Path;

/// Maximum files indexed per workspace root for `@file` autocomplete.
pub const MAX_WORKSPACE_FILES: usize = 5_000;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".next",
    ".nuxt",
    ".turbo",
    ".cache",
    "dist",
    "build",
    "out",
    ".idea",
    ".vscode",
];

/// Scan `root` into a sorted list of relative forward-slash file paths, bounding total files
/// to `max_files`.
///
/// Honors `.gitignore` (also outside a git repository), `.ignore` and the global git
/// excludes, and additionally skips common VCS/build/cache directories and hidden entries
/// (except `.github`), so large untracked build output does not use up the cap.
pub fn scan_workspace_files(root: &Path, max_files: usize) -> Vec<String> {
    let mut results = Vec::new();
    if max_files == 0 {
        return results;
    }
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|entry| {
            let Some(name) = entry.file_name().to_str() else {
                return false;
            };
            if entry.depth() == 0 {
                return true;
            }
            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            if name.starts_with('.') && name != ".github" {
                // Hidden directories are skipped; hidden files (`.gitignore`, `.env.example`)
                // stay mentionable.
                return !is_dir;
            }
            !(is_dir && IGNORED_DIRS.contains(&name))
        })
        .build();

    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let rel_str = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if rel_str.is_empty() {
            continue;
        }
        results.push(rel_str);
        if results.len() >= max_files {
            break;
        }
    }

    results.sort();
    results
}

/// Detect an active `@query` file-mention token at the end of `text`.
///
/// Returns `Some((at_byte_index, query_without_at))` when `text` ends with `@...`
/// preceded by start-of-string or whitespace (so email addresses like `a@b.com` do not trigger).
pub fn extract_at_file_query(text: &str) -> Option<(usize, &str)> {
    let at_pos = text.rfind('@')?;
    if at_pos > 0 {
        let prev_char = text[..at_pos].chars().next_back()?;
        if !prev_char.is_whitespace() {
            return None;
        }
    }
    let query = &text[at_pos + 1..];
    if query.chars().any(char::is_whitespace) {
        return None;
    }
    Some((at_pos, query))
}

/// Remove the `@query` token starting at `at_byte_pos` (and a trailing/leading duplicate space).
pub fn strip_at_file_query(text: &str, at_byte_pos: usize) -> String {
    let prefix = text.get(..at_byte_pos).unwrap_or("");
    prefix.trim_end_matches(' ').to_string()
}

/// Rank and return up to `limit` matching relative paths for `query`.
///
/// Ranking order:
/// 1. Basename starts with query
/// 2. Full relative path starts with query
/// 3. Basename contains query
/// 4. Full relative path contains query
pub fn match_workspace_files<'a>(files: &'a [String], query: &str, limit: usize) -> Vec<&'a str> {
    if limit == 0 {
        return Vec::new();
    }
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return files.iter().take(limit).map(String::as_str).collect();
    }

    let mut ranked: Vec<(u8, usize, &str)> = Vec::new();
    for path in files {
        let lower = path.to_ascii_lowercase();
        let basename = lower.rsplit('/').next().unwrap_or(lower.as_str());
        let rank = if basename.starts_with(&needle) {
            Some(0)
        } else if lower.starts_with(&needle) {
            Some(1)
        } else if basename.contains(&needle) {
            Some(2)
        } else if lower.contains(&needle) {
            Some(3)
        } else {
            None
        };
        if let Some(tier) = rank {
            ranked.push((tier, path.len(), path.as_str()));
        }
    }

    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });
    ranked.into_iter().take(limit).map(|(_, _, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_at_file_query_detects_token_and_ignores_emails_and_completed_words() {
        assert_eq!(extract_at_file_query("@"), Some((0, "")));
        assert_eq!(extract_at_file_query("@src/main"), Some((0, "src/main")));
        assert_eq!(
            extract_at_file_query("please check @Cargo.toml"),
            Some((13, "Cargo.toml"))
        );
        assert_eq!(extract_at_file_query("email me at dev@example.com"), None);
        assert_eq!(extract_at_file_query("@src/main.rs done"), None);
        assert_eq!(extract_at_file_query("no mention here"), None);
    }

    #[test]
    fn match_workspace_files_ranks_basename_prefix_first() {
        let files = vec![
            "docs/main-guide.md".to_string(),
            "src/chat/mod.rs".to_string(),
            "src/main.rs".to_string(),
            "src/services/domain.rs".to_string(),
        ];
        assert_eq!(
            match_workspace_files(&files, "main", 8),
            vec![
                "src/main.rs",
                "docs/main-guide.md",
                "src/services/domain.rs",
            ]
        );
        assert_eq!(strip_at_file_query("inspect @src/main", 8), "inspect");
    }

    #[test]
    fn scan_workspace_files_skips_ignored_dirs_and_respects_cap() {
        let root = std::env::temp_dir().join(format!(
            "agentpool-rs-file-scan-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "").unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join("target/debug/bin"), "").unwrap();
        std::fs::write(root.join(".git/objects/abc"), "").unwrap();

        let files = scan_workspace_files(&root, 100);
        assert_eq!(files, vec!["Cargo.toml", "src/main.rs"]);

        let capped = scan_workspace_files(&root, 1);
        assert_eq!(capped.len(), 1);

        // `.gitignore` is honored (no git repository needed), hidden files are kept.
        std::fs::create_dir_all(root.join("data/raw")).unwrap();
        std::fs::write(root.join("data/raw/huge.csv"), "").unwrap();
        std::fs::write(root.join("debug.log"), "").unwrap();
        std::fs::write(root.join(".gitignore"), "data/\n*.log\n").unwrap();
        let files = scan_workspace_files(&root, 100);
        assert_eq!(files, vec![".gitignore", "Cargo.toml", "src/main.rs"]);

        let _ = std::fs::remove_dir_all(&root);
    }
}
