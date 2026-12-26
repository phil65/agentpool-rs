//! GPUI-free workspace file scanner and `@file` mention autocomplete matcher.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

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
/// Walks **breadth-first** so shallow/top-level files are indexed first when `max_files` is
/// reached on very large repositories. Honors `.gitignore` (also outside a git repository),
/// `.ignore` and global git excludes, and skips common VCS/build/cache directories and hidden
/// directories (except `.github`) while keeping hidden files (`.gitignore`, `.env.example`).
pub fn scan_workspace_files(root: &Path, max_files: usize) -> Vec<String> {
    let mut results = Vec::new();
    if max_files == 0 || !root.is_dir() {
        return results;
    }

    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    queue.push_back(root.to_path_buf());

    while let Some(dir) = queue.pop_front() {
        let walker = ignore::WalkBuilder::new(&dir)
            .max_depth(Some(1))
            .hidden(false)
            .require_git(false)
            .parents(true)
            .follow_links(false)
            .sort_by_file_name(|a, b| a.cmp(b))
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let Some(name) = entry.file_name().to_str() else {
                    return false;
                };
                let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
                if name.starts_with('.') && name != ".github" {
                    // Hidden directories are skipped; hidden files (`.gitignore`, `.env.example`)
                    // stay mentionable.
                    return !is_dir;
                }
                !(is_dir && IGNORED_DIRS.contains(&name))
            })
            .build();

        let mut child_dirs: Vec<PathBuf> = Vec::new();
        for entry in walker.flatten() {
            if entry.depth() == 0 {
                continue;
            }
            let Some(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                child_dirs.push(entry.into_path());
                continue;
            }
            if !ft.is_file() {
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
        if results.len() >= max_files {
            break;
        }
        queue.extend(child_dirs);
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
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return files.iter().take(limit).map(String::as_str).collect();
    }

    let mut ranked: Vec<(u8, usize, &str)> = Vec::new();
    for path in files {
        let lower = path.to_lowercase();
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

        let files = ["src/main.rs".to_string(), "docs/Übersicht.md".to_string()];
        for query in ["über", "ÜBER", "DOCS/ü"] {
            assert_eq!(
                match_workspace_files(&files, query, 8),
                ["docs/Übersicht.md"]
            );
        }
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

    #[test]
    fn scan_workspace_files_is_breadth_first_and_honors_parent_gitignore() {
        let root =
            std::env::temp_dir().join(format!("agentpool-rs-file-bfs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // Alphabetically early deep tree (`a_deep/...`) vs shallow files (`z_root.txt`, `src/lib.rs`).
        std::fs::create_dir_all(root.join("a_deep/l1/l2")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        for i in 0..10 {
            std::fs::write(root.join(format!("a_deep/l1/l2/f{i}.txt")), "").unwrap();
        }
        std::fs::write(root.join("z_root.txt"), "").unwrap();
        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        std::fs::write(root.join("src/ignored.log"), "").unwrap();
        std::fs::write(root.join("src/secret.txt"), "").unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\n/src/secret.txt\n").unwrap();

        // With cap = 3, BFS indexes root-level `.gitignore` and `z_root.txt` plus depth-1
        // `src/lib.rs` before descending into `a_deep/l1/l2/*` (whereas DFS would fill the cap
        // with `a_deep/l1/l2/f*.txt`).
        let capped = scan_workspace_files(&root, 3);
        assert_eq!(capped, vec![".gitignore", "src/lib.rs", "z_root.txt"]);

        // Parent `.gitignore` rules (glob + anchored) are honored inside subdirectories.
        let all = scan_workspace_files(&root, 100);
        assert!(!all.iter().any(|p| p.ends_with("ignored.log")), "{all:?}");
        assert!(!all.iter().any(|p| p.ends_with("secret.txt")), "{all:?}");
        assert!(all.contains(&"src/lib.rs".to_string()));
        assert!(all.contains(&"a_deep/l1/l2/f0.txt".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }
}
