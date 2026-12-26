//! Headless state for the ACP v2 sessions list (`session/list`, `session/resume`, `session/delete`).
//!
//! Pure Rust with zero GPUI dependency so session catalog semantics can be
//! unit-tested independently from the sidebar UI.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::services::agent::{FieldPatch, SessionSummary};

/// Catalog of persisted ACP v2 sessions for the active connection.
#[derive(Debug, Clone, Default)]
pub struct SessionListState {
    sessions: Vec<SessionSummary>,
    next_cursor: Option<String>,
    filter_cwd: bool,
    show_archived: bool,
    loading: bool,
    revision: u64,
}

impl SessionListState {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn sessions(&self) -> &[SessionSummary] {
        &self.sessions
    }

    pub fn next_cursor(&self) -> Option<&str> {
        self.next_cursor.as_deref()
    }

    pub fn has_more(&self) -> bool {
        self.next_cursor.is_some()
    }

    pub fn filter_cwd(&self) -> bool {
        self.filter_cwd
    }

    pub fn set_filter_cwd(&mut self, filter_cwd: bool) {
        self.filter_cwd = filter_cwd;
    }

    pub fn show_archived(&self) -> bool {
        self.show_archived
    }

    pub fn set_show_archived(&mut self, show_archived: bool) {
        self.show_archived = show_archived;
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn set_loading(&mut self, loading: bool) {
        if self.loading != loading {
            self.loading = loading;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub fn clear(&mut self) {
        self.sessions.clear();
        self.next_cursor = None;
        self.loading = false;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Replace or append sessions from an ACP v2 `session/list` response.
    pub fn apply_listed(
        &mut self,
        incoming: Vec<SessionSummary>,
        next_cursor: Option<String>,
        append: bool,
    ) {
        self.loading = false;
        self.next_cursor = next_cursor;
        if append {
            for item in incoming {
                if let Some(existing) = self
                    .sessions
                    .iter_mut()
                    .find(|s| s.session_id == item.session_id)
                {
                    *existing = item;
                } else {
                    self.sessions.push(item);
                }
            }
        } else {
            self.sessions = incoming;
        }
        self.revision = self.revision.wrapping_add(1);
    }

    /// Ensure the currently active session appears in the list (at the top if missing).
    pub fn ensure_present(&mut self, session_id: &str, cwd: &Path, title: Option<String>) {
        if let Some(existing) = self
            .sessions
            .iter_mut()
            .find(|s| s.session_id == session_id)
        {
            if let Some(t) = title
                && existing.title.as_deref() != Some(t.as_str())
            {
                existing.title = Some(t);
                self.revision = self.revision.wrapping_add(1);
            }
            return;
        }
        self.sessions.insert(
            0,
            SessionSummary {
                session_id: session_id.to_string(),
                cwd: cwd.to_path_buf(),
                additional_directories: Vec::new(),
                title,
                updated_at: Some(Utc::now().to_rfc3339()),
                archived: false,
            },
        );
        self.revision = self.revision.wrapping_add(1);
    }

    /// Patch title / updated_at from an ACP v2 `session_info_update` notification.
    pub fn apply_info_update(
        &mut self,
        session_id: &str,
        title: &FieldPatch<String>,
        updated_at: &FieldPatch<String>,
    ) -> bool {
        let Some(entry) = self
            .sessions
            .iter_mut()
            .find(|s| s.session_id == session_id)
        else {
            return false;
        };

        match title {
            FieldPatch::Set(t) => entry.title = Some(t.clone()),
            FieldPatch::Clear => entry.title = None,
            FieldPatch::Unchanged => {}
        }
        match updated_at {
            FieldPatch::Set(ts) => entry.updated_at = Some(ts.clone()),
            FieldPatch::Clear => entry.updated_at = None,
            FieldPatch::Unchanged => {}
        }
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// Update archive state for a session; removes it when archived and `show_archived` is false.
    pub fn set_archived(&mut self, session_id: &str, archived: bool) -> bool {
        if archived && !self.show_archived {
            return self.remove(session_id);
        }
        let Some(entry) = self
            .sessions
            .iter_mut()
            .find(|s| s.session_id == session_id)
        else {
            return false;
        };
        entry.archived = archived;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// Remove a deleted session from the list.
    pub fn remove(&mut self, session_id: &str) -> bool {
        let before = self.sessions.len();
        self.sessions.retain(|s| s.session_id != session_id);
        let removed = self.sessions.len() != before;
        if removed {
            self.revision = self.revision.wrapping_add(1);
        }
        removed
    }

    /// Find metadata for a session ID if present.
    #[allow(dead_code)]
    pub fn find(&self, session_id: &str) -> Option<&SessionSummary> {
        self.sessions.iter().find(|s| s.session_id == session_id)
    }
}

/// Format an RFC 3339 `updated_at` timestamp into a compact relative label.
pub fn format_relative_time(rfc3339: Option<&str>) -> Option<String> {
    let raw = rfc3339?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc);
    let secs = Utc::now().signed_duration_since(parsed).num_seconds();
    if secs < 60 {
        Some("just now".to_string())
    } else if secs < 3600 {
        Some(format!("{}m ago", secs / 60))
    } else if secs < 86_400 {
        Some(format!("{}h ago", secs / 3600))
    } else if secs < 86_400 * 7 {
        Some(format!("{}d ago", secs / 86_400))
    } else {
        Some(parsed.format("%b %d").to_string())
    }
}

/// Filter a session catalog by case-insensitive substring match against title, session ID, `cwd`,
/// or any reported ACP v2 `additional_directories`.
pub fn filter_sessions<'a>(sessions: &'a [SessionSummary], query: &str) -> Vec<&'a SessionSummary> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return sessions.iter().collect();
    }
    sessions
        .iter()
        .filter(|s| {
            s.display_title().to_lowercase().contains(&needle)
                || s.session_id.to_lowercase().contains(&needle)
                || s.cwd.to_string_lossy().to_lowercase().contains(&needle)
                || s.additional_directories
                    .iter()
                    .any(|d| d.to_string_lossy().to_lowercase().contains(&needle))
        })
        .collect()
}

/// One working-directory group of sessions for the sidebar.
#[derive(Debug, Clone)]
pub struct DirectorySessionGroup<'a> {
    /// Normalized primary `cwd` shared by every session in this group.
    pub cwd: PathBuf,
    /// Compact display label (automatically disambiguated when multiple directories share a basename).
    pub label: String,
    pub sessions: Vec<&'a SessionSummary>,
}

/// Normalize a directory path for grouping keys (collapses trailing slashes while keeping roots intact).
pub fn normalize_dir_key(path: &Path) -> PathBuf {
    let normalized: PathBuf = path.components().collect();
    if normalized.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        normalized
    }
}

/// Whether a session's primary `cwd` or any of its `additional_directories` matches `cwd`.
pub fn session_matches_cwd(session: &SessionSummary, cwd: &Path) -> bool {
    let target = normalize_dir_key(cwd);
    normalize_dir_key(&session.cwd) == target
        || session
            .additional_directories
            .iter()
            .any(|dir| normalize_dir_key(dir) == target)
}

/// Group sessions by their primary ACP v2 `cwd`, preserving first-seen directory order and
/// disambiguating duplicate folder basenames (e.g. `oss/app` vs. `work/app`).
pub fn group_sessions_by_directory<'a>(
    sessions: &[&'a SessionSummary],
) -> Vec<DirectorySessionGroup<'a>> {
    let mut order: Vec<PathBuf> = Vec::new();
    let mut by_dir: HashMap<PathBuf, Vec<&'a SessionSummary>> = HashMap::new();

    for &session in sessions {
        let key = normalize_dir_key(&session.cwd);
        if !by_dir.contains_key(&key) {
            order.push(key.clone());
        }
        by_dir.entry(key).or_default().push(session);
    }

    let labels = disambiguate_dir_labels(&order);
    order
        .into_iter()
        .zip(labels)
        .map(|(cwd, label)| {
            let group_sessions = by_dir.remove(&cwd).unwrap_or_default();
            DirectorySessionGroup {
                cwd,
                label,
                sessions: group_sessions,
            }
        })
        .collect()
}

fn dir_normal_components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

fn label_with_depth(path: &Path, parts: &[String], depth: usize) -> String {
    if parts.is_empty() {
        return path.display().to_string();
    }
    if depth >= parts.len() {
        return path.display().to_string();
    }
    let start = parts.len() - depth;
    parts[start..].join("/")
}

fn disambiguate_dir_labels(dirs: &[PathBuf]) -> Vec<String> {
    let all_parts: Vec<Vec<String>> = dirs.iter().map(|p| dir_normal_components(p)).collect();
    let mut depths = vec![1usize; dirs.len()];

    loop {
        let labels: Vec<String> = dirs
            .iter()
            .enumerate()
            .map(|(i, p)| label_with_depth(p, &all_parts[i], depths[i]))
            .collect();

        let mut counts: HashMap<&str, usize> = HashMap::with_capacity(labels.len());
        for lbl in &labels {
            *counts.entry(lbl.as_str()).or_insert(0) += 1;
        }

        let mut advanced = false;
        for (i, lbl) in labels.iter().enumerate() {
            if counts.get(lbl.as_str()).copied().unwrap_or(0) > 1 && depths[i] < all_parts[i].len()
            {
                depths[i] += 1;
                advanced = true;
            }
        }
        if !advanced {
            return labels;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn summary(id: &str, title: Option<&str>) -> SessionSummary {
        summary_in(id, "/workspace", title)
    }

    fn summary_in(id: &str, cwd: &str, title: Option<&str>) -> SessionSummary {
        SessionSummary {
            session_id: id.to_string(),
            cwd: PathBuf::from(cwd),
            additional_directories: Vec::new(),
            title: title.map(str::to_string),
            updated_at: None,
            archived: false,
        }
    }

    #[test]
    fn lists_paginates_patches_and_removes_sessions() {
        let mut list = SessionListState::default();
        list.apply_listed(
            vec![summary("s1", Some("First")), summary("s2", None)],
            Some("cursor-1".into()),
            false,
        );
        assert_eq!(list.sessions().len(), 2);
        assert!(list.has_more());

        // Paginated append deduplicates existing IDs and adds new ones.
        list.apply_listed(
            vec![summary("s2", Some("Renamed")), summary("s3", Some("Third"))],
            None,
            true,
        );
        assert_eq!(list.sessions().len(), 3);
        assert!(!list.has_more());
        assert_eq!(list.find("s2").unwrap().display_title(), "Renamed");

        // Live session_info_update patches title.
        assert!(list.apply_info_update(
            "s1",
            &FieldPatch::Set("Updated First".into()),
            &FieldPatch::Unchanged
        ));
        assert_eq!(list.find("s1").unwrap().display_title(), "Updated First");

        // Removing a session deletes it cleanly.
        assert!(list.remove("s2"));
        assert_eq!(list.sessions().len(), 2);
        assert!(list.find("s2").is_none());
    }

    #[test]
    fn handles_archiving_and_unarchiving_with_show_archived_filter() {
        let mut list = SessionListState::default();
        assert!(!list.show_archived());
        list.apply_listed(
            vec![summary("s1", Some("First")), summary("s2", Some("Second"))],
            None,
            false,
        );

        // When show_archived is false, archiving hides the session from the list.
        assert!(list.set_archived("s1", true));
        assert!(list.find("s1").is_none());
        assert_eq!(list.sessions().len(), 1);

        // When show_archived is true, archiving retains the session and flips its flag.
        list.set_show_archived(true);
        assert!(list.show_archived());
        assert!(list.set_archived("s2", true));
        assert!(list.find("s2").unwrap().archived);

        // Unarchiving clears the flag in place.
        assert!(list.set_archived("s2", false));
        assert!(!list.find("s2").unwrap().archived);
    }

    #[test]
    fn filter_sessions_matches_title_id_cwd_and_additional_directories() {
        let mut s1 = summary_in("sess-auth-1", "/work/backend", Some("Refactor OAuth login"));
        s1.additional_directories = vec![PathBuf::from("/work/shared-proto")];
        let s2 = summary_in("sess-ui-2", "/work/frontend", Some("Fix dark theme"));
        let sessions = vec![s1, s2];

        assert_eq!(filter_sessions(&sessions, "").len(), 2);
        assert_eq!(filter_sessions(&sessions, "OAUTH").len(), 1);
        assert_eq!(filter_sessions(&sessions, "sess-ui").len(), 1);
        assert_eq!(filter_sessions(&sessions, "FRONTEND").len(), 1);
        assert_eq!(filter_sessions(&sessions, "shared-proto").len(), 1);
        assert!(filter_sessions(&sessions, "nonexistent").is_empty());

        let sessions = [summary_in("s3", "/work/BÜRO", Some("Übersicht"))];
        for query in ["übersicht", "ÜBERSICHT", "büro"] {
            assert_eq!(filter_sessions(&sessions, query).len(), 1, "{query}");
        }
    }

    #[test]
    fn groups_sessions_by_directory_preserving_order_and_disambiguating_collisions() {
        let sessions = [
            summary_in("s1", "/home/dev/oss/app", Some("OSS first")),
            summary_in("s2", "/home/dev/docs", Some("Docs")),
            summary_in("s3", "/home/dev/oss/app/", Some("OSS trailing slash")),
            summary_in("s4", "/home/dev/work/app", Some("Work app")),
        ];
        let refs: Vec<&SessionSummary> = sessions.iter().collect();
        let groups = group_sessions_by_directory(&refs);

        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].cwd, PathBuf::from("/home/dev/oss/app"));
        assert_eq!(groups[0].label, "oss/app");
        assert_eq!(groups[0].sessions.len(), 2);
        assert_eq!(groups[0].sessions[0].session_id, "s1");
        assert_eq!(groups[0].sessions[1].session_id, "s3");

        assert_eq!(groups[1].cwd, PathBuf::from("/home/dev/docs"));
        assert_eq!(groups[1].label, "docs");
        assert_eq!(groups[1].sessions.len(), 1);

        assert_eq!(groups[2].cwd, PathBuf::from("/home/dev/work/app"));
        assert_eq!(groups[2].label, "work/app");
        assert_eq!(groups[2].sessions.len(), 1);
    }
}
