//! GPUI-free project directory listing and read-only Git status / diff loader
//! powering the docked right-hand **Files** and **Changes** workspace panels.
//!
//! All `git` invocations pass explicit argument vectors directly to `Command::new("git")`
//! (never through a shell) and bound file reads & rendered diff lines so huge
//! generated files never stall the UI.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Maximum diff lines retained per changed file (remaining lines are summarized).
pub const MAX_DIFF_LINES_PER_FILE: usize = 1_500;
/// Maximum byte size read when synthesizing a preview diff for an untracked file.
pub const MAX_UNTRACKED_DIFF_BYTES: usize = 512 * 1024;
/// Maximum entries returned for a single directory expansion.
const MAX_DIR_ENTRIES: usize = 2_000;
/// Directory/file names always omitted from the project Files tree.
const SKIPPED_NAMES: [&str; 2] = [".git", ".DS_Store"];

/// Git working-tree status for a single file (or propagated to a parent folder).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitFileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
}

impl GitFileStatus {
    pub fn letter(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Untracked => "U",
        }
    }

    /// Priority when bubbling child statuses up to a parent directory.
    fn priority(self) -> u8 {
        match self {
            Self::Deleted => 5,
            Self::Modified => 4,
            Self::Renamed => 3,
            Self::Added => 2,
            Self::Untracked => 1,
        }
    }
}

/// Snapshot of Git status relative to the active workspace `cwd`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitStatusSnapshot {
    pub is_git_repo: bool,
    pub branch: Option<String>,
    /// File statuses keyed by path relative to `cwd`.
    pub file_status: HashMap<PathBuf, GitFileStatus>,
    /// Propagated statuses for ancestor directories keyed by path relative to `cwd`.
    pub dir_status: HashMap<PathBuf, GitFileStatus>,
}

impl GitStatusSnapshot {
    pub fn status_for(&self, rel_path: &Path) -> Option<GitFileStatus> {
        self.file_status
            .get(rel_path)
            .or_else(|| self.dir_status.get(rel_path))
            .copied()
    }
}

/// Classification of one line inside a unified diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Hunk,
    Context,
    Added,
    Removed,
    Meta,
}

/// One rendered line in a [`ChangedFileDiff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

/// Read-only diff entry for one changed or untracked file in the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFileDiff {
    pub rel_path: PathBuf,
    pub abs_path: PathBuf,
    pub status: GitFileStatus,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<DiffLine>,
    pub truncated: bool,
    pub is_binary: bool,
}

/// Snapshot of all working-tree changes against `HEAD` for the active workspace `cwd`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitChangesSnapshot {
    pub is_git_repo: bool,
    pub branch: Option<String>,
    pub files: Vec<ChangedFileDiff>,
    pub total_additions: usize,
    pub total_deletions: usize,
}

/// One entry in a lazily-expanded project directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryItem {
    pub name: String,
    pub rel_path: PathBuf,
    pub abs_path: PathBuf,
    pub is_dir: bool,
}

/// Read one directory level under `root/rel_dir`, sorting directories first then
/// case-insensitively by file name.
pub fn read_directory_entries(root: &Path, rel_dir: &Path) -> Vec<DirEntryItem> {
    let target = if rel_dir.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_dir)
    };
    let Ok(read_dir) = std::fs::read_dir(&target) else {
        return Vec::new();
    };

    let mut items = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if SKIPPED_NAMES.contains(&name.as_str()) {
            continue;
        }
        let abs_path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let rel_path = if rel_dir.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel_dir.join(&name)
        };
        items.push(DirEntryItem {
            name,
            rel_path,
            abs_path,
            is_dir,
        });
        if items.len() >= MAX_DIR_ENTRIES {
            break;
        }
    }

    items.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.name.cmp(&b.name))
    });
    items
}

const STATUS_ARGS: &[&str] = &[
    "-c",
    "core.quotepath=off",
    "status",
    "--porcelain=v1",
    "-uall",
    "--",
    ".",
];

/// `git diff` in the form [`parse_unified_diff_by_file`] reads, whatever the user has configured.
const DIFF_ARGS: &[&str] = &[
    "-c",
    "core.quotepath=off",
    "-c",
    "diff.relative=false",
    "diff",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

fn run_git(cwd: &Path, args: &[&str]) -> Option<(bool, Vec<u8>)> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((output.status.success(), output.stdout))
}

fn resolve_git_repo_root(cwd: &Path) -> Option<PathBuf> {
    let (ok, stdout) = run_git(cwd, &["rev-parse", "--show-toplevel"])?;
    if !ok {
        return None;
    }
    let text = String::from_utf8_lossy(&stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(PathBuf::from(text))
    }
}

fn resolve_git_branch(cwd: &Path) -> Option<String> {
    let (ok, stdout) = run_git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if !ok {
        return None;
    }
    let branch = String::from_utf8_lossy(&stdout).trim().to_string();
    (!branch.is_empty()).then_some(branch)
}

/// Compute the path prefix from `repo_root` to `cwd` so git repo-relative paths can be
/// converted cleanly into `cwd`-relative paths.
fn cwd_prefix_in_repo(repo_root: &Path, cwd: &Path) -> PathBuf {
    let canon_root = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let canon_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    canon_cwd
        .strip_prefix(&canon_root)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn strip_repo_prefix(repo_rel: &Path, prefix: &Path) -> Option<PathBuf> {
    if prefix.as_os_str().is_empty() {
        Some(repo_rel.to_path_buf())
    } else {
        repo_rel.strip_prefix(prefix).ok().map(Path::to_path_buf)
    }
}

/// Unquote a C-escaped git path if wrapped in `"..."`, otherwise return verbatim.
fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_string();
    };
    let mut out = Vec::with_capacity(inner.len());
    let mut bytes = inner.bytes().peekable();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        match bytes.next() {
            Some(b'a') => out.push(0x07),
            Some(b'b') => out.push(0x08),
            Some(b't') => out.push(b'\t'),
            Some(b'n') => out.push(b'\n'),
            Some(b'v') => out.push(0x0b),
            Some(b'f') => out.push(0x0c),
            Some(b'r') => out.push(b'\r'),
            // One byte in octal; a non-ASCII character is several of them.
            Some(first @ b'0'..=b'7') => {
                let mut value = first - b'0';
                for _ in 0..2 {
                    if let Some(digit) = bytes.next_if(|b| (b'0'..=b'7').contains(b)) {
                        value = value.wrapping_mul(8).wrapping_add(digit - b'0');
                    }
                }
                out.push(value);
            }
            Some(other) => out.push(other),
            None => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The new path in the rest of a `diff --git a/<old> b/<new>` line, either path maybe quoted.
fn diff_header_path(rest: &str) -> Option<PathBuf> {
    let path = if let Some(start) = rest.rfind(" \"b/") {
        unquote_git_path(&rest[start..]).split_off(2)
    } else {
        unquote_git_path(rest.rsplit_once(" b/")?.1)
    };
    Some(PathBuf::from(path))
}

/// Parse `git status --porcelain=v1 -uall` output into `(repo_rel_path, GitFileStatus)`.
pub fn parse_porcelain_status(output: &str) -> Vec<(PathBuf, GitFileStatus)> {
    let mut entries = Vec::new();
    for line in output.lines() {
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let path_part = &line[3..];
        let status = match (x, y) {
            ('?', '?') => GitFileStatus::Untracked,
            ('!', '!') => continue,
            ('R', _) | (_, 'R') => GitFileStatus::Renamed,
            ('D', _) | (_, 'D') => GitFileStatus::Deleted,
            ('A', _) => GitFileStatus::Added,
            ('M', _) | (_, 'M') | ('T', _) | (_, 'T') | ('U', _) | (_, 'U') => {
                GitFileStatus::Modified
            }
            _ => continue,
        };
        let raw_path = if status == GitFileStatus::Renamed
            && let Some((_, new_part)) = path_part.split_once(" -> ")
        {
            new_part
        } else {
            path_part
        };
        let clean = unquote_git_path(raw_path);
        if !clean.is_empty() {
            entries.push((PathBuf::from(clean), status));
        }
    }
    entries
}

/// Build a [`GitStatusSnapshot`] from parsed `(cwd_rel_path, status)` pairs, propagating
/// highest-priority status up every parent directory.
pub fn build_git_status_snapshot(
    is_git_repo: bool,
    branch: Option<String>,
    entries: Vec<(PathBuf, GitFileStatus)>,
) -> GitStatusSnapshot {
    let mut file_status = HashMap::with_capacity(entries.len());
    let mut dir_status: HashMap<PathBuf, GitFileStatus> = HashMap::new();

    for (rel_path, status) in entries {
        file_status.insert(rel_path.clone(), status);
        let mut cursor = rel_path.parent();
        while let Some(parent) = cursor {
            if parent.as_os_str().is_empty() {
                break;
            }
            dir_status
                .entry(parent.to_path_buf())
                .and_modify(|existing| {
                    if status.priority() > existing.priority() {
                        *existing = status;
                    }
                })
                .or_insert(status);
            cursor = parent.parent();
        }
    }

    GitStatusSnapshot {
        is_git_repo,
        branch,
        file_status,
        dir_status,
    }
}

/// Load working-tree Git status for `cwd` (safe to run on a background thread).
pub fn load_git_status(cwd: &Path) -> GitStatusSnapshot {
    let Some(repo_root) = resolve_git_repo_root(cwd) else {
        return GitStatusSnapshot::default();
    };
    let branch = resolve_git_branch(cwd);
    let prefix = cwd_prefix_in_repo(&repo_root, cwd);

    let entries = run_git(cwd, STATUS_ARGS)
        .filter(|(ok, _)| *ok)
        .map(|(_, out)| {
            let text = String::from_utf8_lossy(&out);
            parse_porcelain_status(&text)
                .into_iter()
                .filter_map(|(repo_rel, st)| {
                    strip_repo_prefix(&repo_rel, &prefix).map(|rel| (rel, st))
                })
                .collect()
        })
        .unwrap_or_default();

    build_git_status_snapshot(true, branch, entries)
}

/// Parsed per-file diff block from `git diff --no-color`.
#[derive(Debug, Default)]
struct ParsedUnifiedFile {
    additions: usize,
    deletions: usize,
    lines: Vec<DiffLine>,
    truncated: bool,
    is_binary: bool,
}

/// Parse unified `git diff --no-color` output into a map keyed by repo-relative path.
fn parse_unified_diff_by_file(
    diff_text: &str,
    max_lines_per_file: usize,
) -> HashMap<PathBuf, ParsedUnifiedFile> {
    let mut map: HashMap<PathBuf, ParsedUnifiedFile> = HashMap::new();
    let mut current_path: Option<PathBuf> = None;
    let mut in_hunk = false;

    for raw_line in diff_text.lines() {
        if let Some(rest) = raw_line.strip_prefix("diff --git ") {
            in_hunk = false;
            current_path = diff_header_path(rest);
            if let Some(path) = &current_path {
                map.entry(path.clone()).or_default();
            }
            continue;
        }

        let Some(path) = current_path.as_ref() else {
            continue;
        };
        let entry = map.entry(path.clone()).or_default();

        if raw_line.starts_with("Binary files ") || raw_line == "GIT binary patch" {
            entry.is_binary = true;
            if entry.lines.len() < max_lines_per_file {
                entry.lines.push(DiffLine {
                    kind: DiffLineKind::Meta,
                    text: raw_line.to_string(),
                });
            }
            continue;
        }

        // Skip redundant file metadata headers (`index ...`, `--- a/...`, `+++ b/...`, mode lines).
        if raw_line.starts_with("index ")
            || (!in_hunk && (raw_line.starts_with("--- ") || raw_line.starts_with("+++ ")))
            || raw_line.starts_with("new file mode ")
            || raw_line.starts_with("deleted file mode ")
            || raw_line.starts_with("old mode ")
            || raw_line.starts_with("new mode ")
            || raw_line.starts_with("similarity index ")
            || raw_line.starts_with("rename from ")
            || raw_line.starts_with("rename to ")
        {
            continue;
        }

        let kind = if raw_line.starts_with("@@ ") {
            in_hunk = true;
            DiffLineKind::Hunk
        } else if raw_line.starts_with('+') {
            entry.additions += 1;
            DiffLineKind::Added
        } else if raw_line.starts_with('-') {
            entry.deletions += 1;
            DiffLineKind::Removed
        } else if raw_line.starts_with('\\') {
            DiffLineKind::Meta
        } else {
            DiffLineKind::Context
        };

        if entry.lines.len() < max_lines_per_file {
            entry.lines.push(DiffLine {
                kind,
                text: raw_line.to_string(),
            });
        } else {
            entry.truncated = true;
        }
    }

    map
}

/// Build a synthetic `+` diff for an untracked workspace file with strict size & line caps.
fn synthesize_untracked_diff(
    abs_path: &Path,
    max_bytes: usize,
    max_lines: usize,
) -> ParsedUnifiedFile {
    let Ok(meta) = std::fs::metadata(abs_path) else {
        return ParsedUnifiedFile::default();
    };
    if !meta.is_file() {
        return ParsedUnifiedFile::default();
    }
    if meta.len() > max_bytes as u64 {
        return ParsedUnifiedFile {
            lines: vec![DiffLine {
                kind: DiffLineKind::Meta,
                text: format!(
                    "Untracked file is too large to preview inline ({} KiB).",
                    meta.len() / 1024
                ),
            }],
            truncated: true,
            ..Default::default()
        };
    }
    let Ok(file) = std::fs::File::open(abs_path) else {
        return ParsedUnifiedFile::default();
    };
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    if file
        .take((max_bytes as u64) + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return ParsedUnifiedFile::default();
    }
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return ParsedUnifiedFile {
            is_binary: true,
            lines: vec![DiffLine {
                kind: DiffLineKind::Meta,
                text: "Binary untracked file".into(),
            }],
            ..Default::default()
        };
    }

    let text = String::from_utf8_lossy(&bytes);
    let mut out = ParsedUnifiedFile::default();
    for line in text.lines() {
        out.additions += 1;
        if out.lines.len() < max_lines {
            out.lines.push(DiffLine {
                kind: DiffLineKind::Added,
                text: format!("+{line}"),
            });
        } else {
            out.truncated = true;
        }
    }
    out
}

/// Load full read-only Git changes (`git diff HEAD` + untracked files) for `cwd`.
pub fn load_git_changes(cwd: &Path) -> GitChangesSnapshot {
    let Some(repo_root) = resolve_git_repo_root(cwd) else {
        return GitChangesSnapshot::default();
    };
    let branch = resolve_git_branch(cwd);
    let prefix = cwd_prefix_in_repo(&repo_root, cwd);

    let status_entries: Vec<(PathBuf, GitFileStatus)> = run_git(cwd, STATUS_ARGS)
        .filter(|(ok, _)| *ok)
        .map(|(_, out)| {
            let text = String::from_utf8_lossy(&out);
            parse_porcelain_status(&text)
                .into_iter()
                .filter_map(|(repo_rel, st)| {
                    strip_repo_prefix(&repo_rel, &prefix).map(|rel| (rel, st))
                })
                .collect()
        })
        .unwrap_or_default();

    let run_diff = |extra: &[&str]| run_git(cwd, &[DIFF_ARGS, extra, &["--", "."]].concat());
    // Try `git diff HEAD -- .`; fall back to staged + unstaged for unborn repos.
    let diff_text = match run_diff(&["HEAD"]) {
        Some((true, bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
        _ => {
            let mut combined = String::new();
            if let Some((true, staged)) = run_diff(&["--cached"]) {
                combined.push_str(&String::from_utf8_lossy(&staged));
            }
            if let Some((true, unstaged)) = run_diff(&[]) {
                combined.push_str(&String::from_utf8_lossy(&unstaged));
            }
            combined
        }
    };

    let mut diff_map = parse_unified_diff_by_file(&diff_text, MAX_DIFF_LINES_PER_FILE);
    let mut files = Vec::with_capacity(status_entries.len());
    let mut total_additions = 0usize;
    let mut total_deletions = 0usize;

    for (rel_path, status) in status_entries {
        let abs_path = cwd.join(&rel_path);
        let repo_rel = if prefix.as_os_str().is_empty() {
            rel_path.clone()
        } else {
            prefix.join(&rel_path)
        };
        let parsed = if status == GitFileStatus::Untracked {
            synthesize_untracked_diff(&abs_path, MAX_UNTRACKED_DIFF_BYTES, MAX_DIFF_LINES_PER_FILE)
        } else {
            diff_map.remove(&repo_rel).unwrap_or_default()
        };
        total_additions += parsed.additions;
        total_deletions += parsed.deletions;
        files.push(ChangedFileDiff {
            rel_path,
            abs_path,
            status,
            additions: parsed.additions,
            deletions: parsed.deletions,
            lines: parsed.lines,
            truncated: parsed.truncated,
            is_binary: parsed.is_binary,
        });
    }

    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    GitChangesSnapshot {
        is_git_repo: true,
        branch,
        files,
        total_additions,
        total_deletions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_parser_and_ancestor_dir_status_propagation() {
        let raw = concat!(
            " M src/ui/panels.rs\n",
            "A  src/new_file.rs\n",
            "D  old/removed.rs\n",
            "R  old_name.rs -> renamed/new_name.rs\n",
            "?? notes/todo.md\n",
            "!! target/ignored.o\n",
        );
        let entries = parse_porcelain_status(raw);
        let snap = build_git_status_snapshot(true, Some("main".into()), entries);

        assert_eq!(
            snap.status_for(Path::new("src/ui/panels.rs")),
            Some(GitFileStatus::Modified)
        );
        assert_eq!(
            snap.status_for(Path::new("src/ui")),
            Some(GitFileStatus::Modified)
        );
        // `src` contains Modified and Added -> higher priority Modified wins
        assert_eq!(
            snap.status_for(Path::new("src")),
            Some(GitFileStatus::Modified)
        );
        assert_eq!(
            snap.status_for(Path::new("old")),
            Some(GitFileStatus::Deleted)
        );
        assert_eq!(
            snap.status_for(Path::new("renamed/new_name.rs")),
            Some(GitFileStatus::Renamed)
        );
        assert_eq!(
            snap.status_for(Path::new("notes")),
            Some(GitFileStatus::Untracked)
        );
        assert_eq!(snap.status_for(Path::new("target/ignored.o")), None);
    }

    #[test]
    fn unified_diff_parser_counts_lines_and_respects_cap() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 fn a() {}
-fn old() {}
+fn new_one() {}
+fn new_two() {}
";
        let parsed = parse_unified_diff_by_file(diff, 3);
        let file = parsed.get(Path::new("src/lib.rs")).expect("file parsed");
        assert_eq!(file.additions, 2);
        assert_eq!(file.deletions, 1);
        assert_eq!(file.lines.len(), 3);
        assert!(file.truncated);
        assert_eq!(file.lines[0].kind, DiffLineKind::Hunk);
    }

    #[test]
    fn real_git_repo_loads_status_diffs_and_sorted_directory_entries() {
        let dir = std::env::temp_dir().join(format!(
            "agentpool-git-workspace-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        std::fs::write(dir.join("README.md"), "# Demo\n").unwrap();

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("git runs");
            assert!(status.success(), "git {args:?} failed");
        };

        git(&["init", "-b", "main"]);
        git(&["add", "."]);
        git(&["commit", "-m", "initial"]);

        // Modify tracked file, add untracked text file, add untracked binary file
        std::fs::write(dir.join("src/lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "hello\nworld\n").unwrap();
        std::fs::write(dir.join("bin.dat"), b"\x00\x01\x02\x03").unwrap();

        let status = load_git_status(&dir);
        assert!(status.is_git_repo);
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(
            status.status_for(Path::new("src/lib.rs")),
            Some(GitFileStatus::Modified)
        );
        assert_eq!(
            status.status_for(Path::new("src")),
            Some(GitFileStatus::Modified)
        );
        assert_eq!(
            status.status_for(Path::new("notes.txt")),
            Some(GitFileStatus::Untracked)
        );

        let changes = load_git_changes(&dir);
        assert!(changes.is_git_repo);
        assert_eq!(changes.files.len(), 3);
        let lib = changes
            .files
            .iter()
            .find(|f| f.rel_path == Path::new("src/lib.rs"))
            .unwrap();
        assert_eq!(lib.status, GitFileStatus::Modified);
        assert_eq!(lib.additions, 1);
        assert_eq!(lib.deletions, 1);

        let notes = changes
            .files
            .iter()
            .find(|f| f.rel_path == Path::new("notes.txt"))
            .unwrap();
        assert_eq!(notes.status, GitFileStatus::Untracked);
        assert_eq!(notes.additions, 2);
        assert!(!notes.is_binary);

        let bin = changes
            .files
            .iter()
            .find(|f| f.rel_path == Path::new("bin.dat"))
            .unwrap();
        assert!(bin.is_binary);

        // Directory entries sort folders before files and skip .git
        let root_entries = read_directory_entries(&dir, Path::new(""));
        assert!(root_entries[0].is_dir);
        assert_eq!(root_entries[0].name, "src");
        assert!(!root_entries.iter().any(|e| e.name == ".git"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unified_diff_parser_reads_quoted_names_and_comment_lines() {
        let diff = r#"diff --git "a/q\"\303\234.sql" "b/q\"\303\234.sql"
index 1111111..2222222 100644
--- "a/q\"\303\234.sql"
+++ "b/q\"\303\234.sql"
@@ -1,2 +1,2 @@
--- old comment
+++ counter
 SELECT 1;
"#;
        let parsed = parse_unified_diff_by_file(diff, 10);
        let file = parsed.get(Path::new("q\"Ü.sql")).expect("file parsed");
        assert_eq!((file.additions, file.deletions), (1, 1));
        let lines: Vec<&str> = file.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            lines,
            [
                "@@ -1,2 +1,2 @@",
                "--- old comment",
                "+++ counter",
                " SELECT 1;"
            ]
        );
        assert_eq!(
            unquote_git_path(r#""\303\234\t\001\\b/x""#),
            "Ü\t\u{1}\\b/x"
        );
    }

    #[test]
    fn git_changes_do_not_depend_on_the_users_git_config() {
        let dir =
            std::env::temp_dir().join(format!("agentpool-git-config-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("git runs");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-b", "main"]);
        std::fs::write(sub.join("Übersicht.md"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "initial"]);
        std::fs::write(sub.join("Übersicht.md"), "two\n").unwrap();

        for config in [
            "core.quotepath=true",
            "diff.noprefix=true",
            "diff.mnemonicPrefix=true",
            "diff.relative=true",
            "diff.external=no-such-diff-tool",
        ] {
            let (key, value) = config.split_once('=').unwrap();
            git(&["config", key, value]);
            let changes = load_git_changes(&sub);
            let files: Vec<_> = changes
                .files
                .iter()
                .map(|f| (f.rel_path.as_path(), f.additions, f.deletions))
                .collect();
            assert_eq!(files, [(Path::new("Übersicht.md"), 1, 1)], "{config}");
            let status = load_git_status(&sub);
            assert_eq!(
                status.status_for(Path::new("Übersicht.md")),
                Some(GitFileStatus::Modified),
                "{config}"
            );
            git(&["config", "--unset", key]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
