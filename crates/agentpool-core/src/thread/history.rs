//! GPUI-free prompt history navigation (`Up` / `Down` in the composer).

const MAX_HISTORY_ENTRIES: usize = 200;

/// Per-session submitted prompt history with draft-preserving Up/Down navigation.
#[derive(Debug, Default, Clone)]
pub struct PromptHistory {
    entries: Vec<String>,
    /// Current index into `entries` while browsing (`None` = not browsing).
    cursor: Option<usize>,
    /// Draft text stashed when the user enters history browsing.
    stashed_draft: String,
}

impl PromptHistory {
    /// Record a submitted prompt (ignoring whitespace-only prompts and consecutive duplicates)
    /// and exit history browsing mode.
    pub fn push(&mut self, prompt: &str) {
        self.reset_cursor();
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.entries.last().map(String::as_str) == Some(trimmed) {
            return;
        }
        self.entries.push(trimmed.to_string());
        if self.entries.len() > MAX_HISTORY_ENTRIES {
            let excess = self.entries.len() - MAX_HISTORY_ENTRIES;
            self.entries.drain(..excess);
        }
    }

    /// Whether the user is currently stepping through history entries.
    #[cfg(test)]
    pub fn is_browsing(&self) -> bool {
        self.cursor.is_some()
    }

    /// Exit history browsing mode (e.g. when the user types manually).
    pub fn reset_cursor(&mut self) {
        self.cursor = None;
        self.stashed_draft.clear();
    }

    /// Step backward (`Up` arrow). Only enters browsing if already browsing or `current_text` is empty.
    pub fn prev(&mut self, current_text: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        match self.cursor {
            None => {
                if !current_text.trim().is_empty() {
                    return None;
                }
                self.stashed_draft = current_text.to_string();
                let ix = self.entries.len() - 1;
                self.cursor = Some(ix);
                self.entries.get(ix).cloned()
            }
            Some(0) => self.entries.first().cloned(),
            Some(ix) => {
                let next_ix = ix - 1;
                self.cursor = Some(next_ix);
                self.entries.get(next_ix).cloned()
            }
        }
    }

    /// Step forward (`Down` arrow). Returns `None` when not browsing.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<String> {
        let ix = self.cursor?;
        if ix + 1 < self.entries.len() {
            let next_ix = ix + 1;
            self.cursor = Some(next_ix);
            self.entries.get(next_ix).cloned()
        } else {
            self.cursor = None;
            Some(std::mem::take(&mut self.stashed_draft))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigates_up_and_down_and_deduplicates_consecutive_entries() {
        let mut hist = PromptHistory::default();
        hist.push("first prompt");
        hist.push("first prompt");
        hist.push("   ");
        hist.push("second prompt");

        // Non-empty draft does not hijack Up arrow
        assert_eq!(hist.prev("typing something"), None);
        assert!(!hist.is_browsing());

        // Empty composer enters history from newest to oldest
        assert_eq!(hist.prev(""), Some("second prompt".into()));
        assert!(hist.is_browsing());
        assert_eq!(hist.prev("second prompt"), Some("first prompt".into()));
        // Clamps at oldest entry
        assert_eq!(hist.prev("first prompt"), Some("first prompt".into()));

        // Stepping forward restores entries then original draft
        assert_eq!(hist.next(), Some("second prompt".into()));
        assert_eq!(hist.next(), Some(String::new()));
        assert!(!hist.is_browsing());
        assert_eq!(hist.next(), None);
    }
}
