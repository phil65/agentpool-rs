//! Headless state for the ACP v2 sessions list (`session/list`, `session/resume`, `session/delete`).
//!
//! Pure Rust with zero GPUI dependency so session catalog semantics can be
//! unit-tested independently from the sidebar UI.

use std::path::Path;

use chrono::{DateTime, Utc};

use crate::services::agent::{FieldPatch, SessionSummary};

/// Catalog of persisted ACP v2 sessions for the active connection.
#[derive(Debug, Clone)]
pub struct SessionListState {
    sessions: Vec<SessionSummary>,
    next_cursor: Option<String>,
    filter_cwd: bool,
    show_archived: bool,
    loading: bool,
}

impl Default for SessionListState {
    fn default() -> Self {
        Self {
            sessions: Vec::new(),
            next_cursor: None,
            filter_cwd: true,
            show_archived: false,
            loading: false,
        }
    }
}

impl SessionListState {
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
        self.loading = loading;
    }

    pub fn clear(&mut self) {
        self.sessions.clear();
        self.next_cursor = None;
        self.loading = false;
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
    }

    /// Ensure the currently active session appears in the list (at the top if missing).
    pub fn ensure_present(&mut self, session_id: &str, cwd: &Path, title: Option<String>) {
        if let Some(existing) = self
            .sessions
            .iter_mut()
            .find(|s| s.session_id == session_id)
        {
            if let Some(t) = title {
                existing.title = Some(t);
            }
            return;
        }
        self.sessions.insert(
            0,
            SessionSummary {
                session_id: session_id.to_string(),
                cwd: cwd.to_path_buf(),
                title,
                updated_at: Some(Utc::now().to_rfc3339()),
                archived: false,
            },
        );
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
        true
    }

    /// Remove a deleted session from the list.
    pub fn remove(&mut self, session_id: &str) -> bool {
        let before = self.sessions.len();
        self.sessions.retain(|s| s.session_id != session_id);
        self.sessions.len() != before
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

/// Filter a session catalog by case-insensitive substring match against title, session ID, or `cwd`.
pub fn filter_sessions<'a>(sessions: &'a [SessionSummary], query: &str) -> Vec<&'a SessionSummary> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return sessions.iter().collect();
    }
    sessions
        .iter()
        .filter(|s| {
            s.display_title().to_ascii_lowercase().contains(&needle)
                || s.session_id.to_ascii_lowercase().contains(&needle)
                || s.cwd.to_string_lossy().to_ascii_lowercase().contains(&needle)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn summary(id: &str, title: Option<&str>) -> SessionSummary {
        SessionSummary {
            session_id: id.to_string(),
            cwd: PathBuf::from("/workspace"),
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
            vec![
                summary("s2", Some("Renamed")),
                summary("s3", Some("Third")),
            ],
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
    fn filter_sessions_matches_title_id_and_cwd_case_insensitively() {
        let sessions = vec![
            summary("sess-auth-1", Some("Refactor OAuth login")),
            summary("sess-ui-2", Some("Fix dark theme")),
        ];
        assert_eq!(filter_sessions(&sessions, "").len(), 2);
        assert_eq!(filter_sessions(&sessions, "OAUTH").len(), 1);
        assert_eq!(filter_sessions(&sessions, "sess-ui").len(), 1);
        assert_eq!(filter_sessions(&sessions, "WORKSPACE").len(), 2);
        assert!(filter_sessions(&sessions, "nonexistent").is_empty());
    }
}
