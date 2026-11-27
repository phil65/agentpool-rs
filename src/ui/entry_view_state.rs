//! Per-entry UI state (expand/collapse, streaming thought auto-expand)
//! kept separate from [`crate::thread::AcpThread`].
//!
//! Modeled after Zed's `agent_ui::entry_view_state::EntryViewState`.

use std::collections::HashSet;

use crate::thread::{AcpThread, AssistantChunk, ThreadEntry};

/// Key identifying a thinking chunk by `(entry_index, chunk_index)`.
pub type ThinkingBlockKey = (usize, usize);

/// UI-only view state layered on top of an [`AcpThread`].
#[derive(Debug, Default)]
pub struct EntryViewState {
    expanded_tool_calls: HashSet<String>,
    collapsed_tool_calls: HashSet<String>,
    expanded_compactions: HashSet<String>,
    expanded_thinking_blocks: HashSet<ThinkingBlockKey>,
    auto_expanded_thinking_block: Option<ThinkingBlockKey>,
    user_toggled_thinking_blocks: HashSet<ThinkingBlockKey>,
}

impl EntryViewState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.expanded_tool_calls.clear();
        self.collapsed_tool_calls.clear();
        self.expanded_compactions.clear();
        self.expanded_thinking_blocks.clear();
        self.auto_expanded_thinking_block = None;
        self.user_toggled_thinking_blocks.clear();
    }

    pub fn is_tool_call_expanded(&self, tool_call_id: &str, default_open: bool) -> bool {
        if default_open {
            !self.collapsed_tool_calls.contains(tool_call_id)
        } else {
            self.expanded_tool_calls.contains(tool_call_id)
        }
    }

    pub fn toggle_tool_call(&mut self, tool_call_id: &str, default_open: bool) -> bool {
        if default_open {
            if self.collapsed_tool_calls.remove(tool_call_id) {
                true
            } else {
                self.collapsed_tool_calls.insert(tool_call_id.to_string());
                false
            }
        } else if self.expanded_tool_calls.remove(tool_call_id) {
            false
        } else {
            self.expanded_tool_calls.insert(tool_call_id.to_string());
            true
        }
    }

    pub fn is_compaction_expanded(&self, compaction_id: &str) -> bool {
        self.expanded_compactions.contains(compaction_id)
    }

    pub fn toggle_compaction(&mut self, compaction_id: &str) -> bool {
        if self.expanded_compactions.remove(compaction_id) {
            false
        } else {
            self.expanded_compactions.insert(compaction_id.to_string());
            true
        }
    }

    pub fn is_thinking_expanded(&self, key: ThinkingBlockKey) -> bool {
        self.expanded_thinking_blocks.contains(&key)
    }

    pub fn is_actively_streaming_thought(&self, key: ThinkingBlockKey) -> bool {
        self.auto_expanded_thinking_block == Some(key)
    }

    /// Manually toggle a thinking block and record that the user explicitly
    /// chose its state so auto-collapse won't override it.
    pub fn toggle_thinking_block(&mut self, key: ThinkingBlockKey) -> bool {
        self.user_toggled_thinking_blocks.insert(key);
        if self.expanded_thinking_blocks.remove(&key) {
            false
        } else {
            self.expanded_thinking_blocks.insert(key);
            true
        }
    }

    /// Automatically expand the currently streaming thought block and collapse
    /// the previously auto-expanded thought block once output moves past it
    /// (unless the user manually toggled it).
    ///
    /// Returns the entry indices whose rendered height may have changed so the
    /// caller can call `ListState::remeasure_items`.
    pub fn sync_auto_expand_thought(&mut self, thread: &AcpThread) -> Vec<usize> {
        let mut changed_entries = Vec::new();

        let active_thought = if thread.is_running() {
            let last_ix = thread.entries().len().checked_sub(1);
            last_ix.and_then(|entry_ix| match thread.entries().get(entry_ix) {
                Some(ThreadEntry::Assistant(msg)) => match msg.chunks.last() {
                    Some(AssistantChunk::Thought { .. }) => {
                        Some((entry_ix, msg.chunks.len() - 1))
                    }
                    _ => None,
                },
                _ => None,
            })
        } else {
            None
        };

        if active_thought != self.auto_expanded_thinking_block {
            // Collapse previously auto-expanded thought if the user didn't pin it.
            if let Some(prev) = self.auto_expanded_thinking_block.take()
                && !self.user_toggled_thinking_blocks.contains(&prev)
                && self.expanded_thinking_blocks.remove(&prev)
            {
                changed_entries.push(prev.0);
            }

            // Expand newly active streaming thought unless the user explicitly collapsed it.
            if let Some(next) = active_thought {
                self.auto_expanded_thinking_block = Some(next);
                if !self.user_toggled_thinking_blocks.contains(&next)
                    && self.expanded_thinking_blocks.insert(next)
                    && !changed_entries.contains(&next.0)
                {
                    changed_entries.push(next.0);
                }
            }
        }

        changed_entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent::AgentEvent;

    #[test]
    fn auto_expands_streaming_thought_and_collapses_when_text_arrives() {
        let mut thread = AcpThread::new();
        let mut view = EntryViewState::new();

        thread.push_user_message("hi", vec![]);
        thread.apply_event(&AgentEvent::AgentThoughtChunk {
            message_id: "t1".into(),
            text: "thinking...".into(),
        });

        let changed = view.sync_auto_expand_thought(&thread);
        assert_eq!(changed, vec![1]);
        assert!(view.is_thinking_expanded((1, 0)));

        // Once assistant text arrives, thought auto-collapses.
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "m1".into(),
            text: "answer".into(),
        });
        let changed = view.sync_auto_expand_thought(&thread);
        assert_eq!(changed, vec![1]);
        assert!(!view.is_thinking_expanded((1, 0)));
    }

    #[test]
    fn respects_user_manual_toggle_on_thinking_block() {
        let mut thread = AcpThread::new();
        let mut view = EntryViewState::new();

        thread.push_user_message("hi", vec![]);
        thread.apply_event(&AgentEvent::AgentThoughtChunk {
            message_id: "t1".into(),
            text: "thinking...".into(),
        });
        view.sync_auto_expand_thought(&thread);
        assert!(view.is_thinking_expanded((1, 0)));

        // User collapses then re-expands (pinning it open).
        assert!(!view.toggle_thinking_block((1, 0)));
        assert!(view.toggle_thinking_block((1, 0)));

        // When text arrives, auto-collapse must NOT close the user-pinned block.
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "m1".into(),
            text: "answer".into(),
        });
        view.sync_auto_expand_thought(&thread);
        assert!(view.is_thinking_expanded((1, 0)));
    }
}
