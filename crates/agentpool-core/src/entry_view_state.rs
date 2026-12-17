//! Per-entry UI state (expand/collapse, streaming thought auto-expand)
//! kept separate from [`crate::thread::AcpThread`].
//!
//! Modeled after Zed's `agent_ui::entry_view_state::EntryViewState`.

use std::collections::{HashMap, HashSet};

use crate::thread::{AcpThread, AssistantChunk, ThreadEntry};

/// Key identifying a thinking chunk by `(session_scope, entry_index, chunk_index)`.
pub type ThinkingBlockKey = (String, usize, usize);

/// UI-only view state layered on top of an [`AcpThread`].
///
/// All keys are scoped by the currently viewed thread scope (`""` for the root session,
/// or the inspected subagent `session_id`) so root and subagent transcripts never collide.
#[derive(Debug, Default)]
pub struct EntryViewState {
    expanded_tool_calls: HashSet<(String, String)>,
    collapsed_tool_calls: HashSet<(String, String)>,
    expanded_compactions: HashSet<(String, String)>,
    expanded_thinking_blocks: HashSet<ThinkingBlockKey>,
    auto_expanded_thinking_blocks: HashMap<String, (usize, usize)>,
    user_toggled_thinking_blocks: HashSet<ThinkingBlockKey>,
    revision: u64,
}

impl EntryViewState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn reset(&mut self) {
        self.expanded_tool_calls.clear();
        self.collapsed_tool_calls.clear();
        self.expanded_compactions.clear();
        self.expanded_thinking_blocks.clear();
        self.auto_expanded_thinking_blocks.clear();
        self.user_toggled_thinking_blocks.clear();
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn is_tool_call_expanded(
        &self,
        scope: &str,
        tool_call_id: &str,
        default_open: bool,
    ) -> bool {
        let key = (scope.to_string(), tool_call_id.to_string());
        if default_open {
            !self.collapsed_tool_calls.contains(&key)
        } else {
            self.expanded_tool_calls.contains(&key)
        }
    }

    pub fn toggle_tool_call(
        &mut self,
        scope: &str,
        tool_call_id: &str,
        default_open: bool,
    ) -> bool {
        let key = (scope.to_string(), tool_call_id.to_string());
        self.revision = self.revision.wrapping_add(1);
        if default_open {
            if self.collapsed_tool_calls.remove(&key) {
                true
            } else {
                self.collapsed_tool_calls.insert(key);
                false
            }
        } else if self.expanded_tool_calls.remove(&key) {
            false
        } else {
            self.expanded_tool_calls.insert(key);
            true
        }
    }

    pub fn is_compaction_expanded(&self, scope: &str, compaction_id: &str) -> bool {
        self.expanded_compactions
            .contains(&(scope.to_string(), compaction_id.to_string()))
    }

    pub fn toggle_compaction(&mut self, scope: &str, compaction_id: &str) -> bool {
        let key = (scope.to_string(), compaction_id.to_string());
        self.revision = self.revision.wrapping_add(1);
        if self.expanded_compactions.remove(&key) {
            false
        } else {
            self.expanded_compactions.insert(key);
            true
        }
    }

    pub fn is_thinking_expanded(&self, scope: &str, entry_ix: usize, chunk_ix: usize) -> bool {
        self.expanded_thinking_blocks
            .contains(&(scope.to_string(), entry_ix, chunk_ix))
    }

    pub fn is_actively_streaming_thought(
        &self,
        scope: &str,
        entry_ix: usize,
        chunk_ix: usize,
    ) -> bool {
        self.auto_expanded_thinking_blocks.get(scope).copied() == Some((entry_ix, chunk_ix))
    }

    /// Manually toggle a thinking block and record that the user explicitly
    /// chose its state so auto-collapse won't override it.
    pub fn toggle_thinking_block(&mut self, scope: &str, entry_ix: usize, chunk_ix: usize) -> bool {
        let key = (scope.to_string(), entry_ix, chunk_ix);
        self.revision = self.revision.wrapping_add(1);
        self.user_toggled_thinking_blocks.insert(key.clone());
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
    /// caller can call `MessageScrollerState::remeasure_items`.
    pub fn sync_auto_expand_thought(&mut self, scope: &str, thread: &AcpThread) -> Vec<usize> {
        let mut changed_entries = Vec::new();

        let active_thought = if thread.is_running() {
            let last_ix = thread.entries().len().checked_sub(1);
            last_ix.and_then(|entry_ix| match thread.entries().get(entry_ix) {
                Some(ThreadEntry::Assistant(msg)) => match msg.chunks.last() {
                    Some(AssistantChunk::Thought { .. }) => Some((entry_ix, msg.chunks.len() - 1)),
                    _ => None,
                },
                _ => None,
            })
        } else {
            None
        };

        let current_auto = self.auto_expanded_thinking_blocks.get(scope).copied();
        if active_thought != current_auto {
            // Collapse previously auto-expanded thought if the user didn't pin it.
            if let Some((prev_entry, prev_chunk)) = self.auto_expanded_thinking_blocks.remove(scope)
            {
                let prev_key = (scope.to_string(), prev_entry, prev_chunk);
                if !self.user_toggled_thinking_blocks.contains(&prev_key)
                    && self.expanded_thinking_blocks.remove(&prev_key)
                {
                    if !changed_entries.is_empty() {
                        self.revision = self.revision.wrapping_add(1);
                    }

                    changed_entries.push(prev_entry);
                }
            }

            // Expand newly active streaming thought unless the user explicitly collapsed it.
            if let Some((next_entry, next_chunk)) = active_thought {
                self.auto_expanded_thinking_blocks
                    .insert(scope.to_string(), (next_entry, next_chunk));
                let next_key = (scope.to_string(), next_entry, next_chunk);
                if !self.user_toggled_thinking_blocks.contains(&next_key)
                    && self.expanded_thinking_blocks.insert(next_key)
                    && !changed_entries.contains(&next_entry)
                {
                    if !changed_entries.is_empty() {
                        self.revision = self.revision.wrapping_add(1);
                    }

                    changed_entries.push(next_entry);
                }
            }
        }

        if !changed_entries.is_empty() {
            self.revision = self.revision.wrapping_add(1);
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

        let changed = view.sync_auto_expand_thought("root", &thread);
        assert_eq!(changed, vec![1]);
        assert!(view.is_thinking_expanded("root", 1, 0));
        assert!(!view.is_thinking_expanded("sub-1", 1, 0));

        // Once assistant text arrives, thought auto-collapses.
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "m1".into(),
            text: "answer".into(),
        });
        let changed = view.sync_auto_expand_thought("root", &thread);
        assert_eq!(changed, vec![1]);
        assert!(!view.is_thinking_expanded("root", 1, 0));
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
        view.sync_auto_expand_thought("root", &thread);
        assert!(view.is_thinking_expanded("root", 1, 0));

        // User collapses then re-expands (pinning it open).
        assert!(!view.toggle_thinking_block("root", 1, 0));
        assert!(view.toggle_thinking_block("root", 1, 0));

        // Subagent view with the same entry/chunk index remains completely independent.
        assert!(!view.is_thinking_expanded("sub-1", 1, 0));

        // When text arrives, auto-collapse must NOT close the user-pinned block.
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "m1".into(),
            text: "answer".into(),
        });
        view.sync_auto_expand_thought("root", &thread);
        assert!(view.is_thinking_expanded("root", 1, 0));
    }
}
