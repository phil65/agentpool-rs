//! GPUI-free case-insensitive search index over [`AcpThread`] transcript entries.

use crate::services::agent::ToolCallBlock;
use crate::thread::{AcpThread, AssistantChunk, ThreadEntry};

/// A matching transcript entry and the number of query hits within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptSearchMatch {
    pub entry_ix: usize,
    pub count: usize,
}

/// Search all entries in `thread` for case-insensitive occurrences of `query`.
///
/// Returns matching entries in chronological order; empty/whitespace-only queries return empty.
pub fn search_thread_entries(thread: &AcpThread, query: &str) -> Vec<TranscriptSearchMatch> {
    let mut matches = Vec::new();
    update_search_matches(thread, query, None, &mut matches);
    matches
}

/// Bring `matches` of `query` up to date with the entries changed since the entries revision `since`
/// ([`AcpThread::entries_revision`]); `None` searches all of them.
pub fn update_search_matches(
    thread: &AcpThread,
    query: &str,
    since: Option<u64>,
    matches: &mut Vec<TranscriptSearchMatch>,
) {
    let needle = query.trim().to_lowercase();
    let changed = |ix: usize| since.is_none_or(|since| thread.entry_revision(ix) > since);
    matches.retain(|m| m.entry_ix < thread.entries().len() && !changed(m.entry_ix));
    if needle.is_empty() {
        return;
    }
    let unchanged = matches.len();
    for (entry_ix, entry) in thread.entries().iter().enumerate() {
        if changed(entry_ix) {
            let count = count_entry_matches(thread, entry, &needle);
            if count > 0 {
                matches.push(TranscriptSearchMatch { entry_ix, count });
            }
        }
    }
    if unchanged > 0 {
        matches.sort_unstable_by_key(|m| m.entry_ix);
    }
}

/// Total occurrence count summed across all matching entries.
pub fn total_match_count(matches: &[TranscriptSearchMatch]) -> usize {
    matches.iter().map(|m| m.count).sum()
}

fn count_entry_matches(thread: &AcpThread, entry: &ThreadEntry, needle_lower: &str) -> usize {
    match entry {
        ThreadEntry::User(user) => {
            let mut n = count_ci(&user.content, needle_lower);
            for path in &user.attachments {
                n += count_ci(&path.display().to_string(), needle_lower);
            }
            n
        }
        ThreadEntry::Assistant(assistant) => assistant
            .chunks
            .iter()
            .map(|chunk| match chunk {
                AssistantChunk::Text { content, .. } | AssistantChunk::Thought { content, .. } => {
                    count_ci(content, needle_lower)
                }
                AssistantChunk::Image { mime_type, .. }
                | AssistantChunk::Audio { mime_type, .. } => count_ci(mime_type, needle_lower),
            })
            .sum(),
        ThreadEntry::ToolCall(tc) => {
            let mut n = count_ci(&tc.title, needle_lower);
            if let Some(kind) = tc.kind.as_deref() {
                n += count_ci(kind, needle_lower);
            }
            for loc in &tc.locations {
                n += count_ci(&loc.path.display().to_string(), needle_lower);
            }
            for block in &tc.blocks {
                n += match block {
                    ToolCallBlock::Text(text) => count_ci(text, needle_lower),
                    ToolCallBlock::Diff {
                        patch: Some(patch), ..
                    } => count_ci(patch, needle_lower),
                    ToolCallBlock::Diff { patch: None, .. } => 0,
                    ToolCallBlock::Terminal { terminal_id } => {
                        if let Some(term) = thread.terminal(terminal_id) {
                            let cmd_hits = term
                                .command
                                .as_deref()
                                .map_or(0, |cmd| count_ci(cmd, needle_lower));
                            cmd_hits + count_ci(&term.buffer.plain_text(), needle_lower)
                        } else {
                            count_ci(terminal_id, needle_lower)
                        }
                    }
                    ToolCallBlock::SubagentSession { session_id } => {
                        count_ci(session_id, needle_lower)
                    }
                };
            }
            if let Some(raw_in) = tc.raw_input.as_deref() {
                n += count_ci(raw_in, needle_lower);
            }
            if let Some(raw_out) = tc.raw_output.as_deref() {
                n += count_ci(raw_out, needle_lower);
            }
            n
        }
        ThreadEntry::SessionMessage(sm) => count_ci(&sm.content, needle_lower),
        ThreadEntry::Compaction(c) => {
            let mut n = count_ci(&c.summary, needle_lower);
            if let Some(err) = c.error.as_deref() {
                n += count_ci(err, needle_lower);
            }
            n
        }
        ThreadEntry::Notice(notice) => count_ci(&notice.content, needle_lower),
        ThreadEntry::Error(err) => count_ci(&err.content, needle_lower),
    }
}

fn count_ci(haystack: &str, needle_lower: &str) -> usize {
    if haystack.is_empty() || needle_lower.is_empty() {
        return 0;
    }
    // Fast ASCII path avoids allocating a lowercase copy for the common case.
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return 0;
        }
        let mut count = 0;
        let mut i = 0;
        let last = h.len() - n.len();
        while i <= last {
            if h[i..i + n.len()].eq_ignore_ascii_case(n) {
                count += 1;
                i += n.len();
            } else {
                i += 1;
            }
        }
        return count;
    }

    haystack.to_lowercase().matches(needle_lower).count()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::services::agent::{AgentEvent, FieldPatch};

    #[test]
    fn searches_messages_thoughts_diffs_and_terminals_case_insensitively() {
        let mut thread = AcpThread::new();
        thread.push_user_message(
            "Check Cargo.toml dependencies",
            vec![PathBuf::from("Cargo.toml")],
        );
        thread.apply_event(&AgentEvent::AgentThoughtChunk {
            message_id: "t-1".into(),
            text: "Inspecting cargo workspace".into(),
        });
        thread.apply_event(&AgentEvent::AgentMessageChunk {
            message_id: "m-1".into(),
            text: "All clear with no warnings.".into(),
        });
        thread.apply_event(&AgentEvent::ToolCallUpdate {
            id: "tc-1".into(),
            title: FieldPatch::Set("Run tests".into()),
            name: None,
            kind: FieldPatch::Set("execute".into()),
            status: FieldPatch::Set("completed".into()),
            blocks: FieldPatch::Set(vec![ToolCallBlock::Terminal {
                terminal_id: "term-1".into(),
            }]),
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Unchanged,
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });
        thread.apply_event(&AgentEvent::TerminalUpdated {
            terminal_id: "term-1".into(),
            command: FieldPatch::Set("cargo test".into()),
            cwd: FieldPatch::Unchanged,
            output: FieldPatch::Set(b"Running cargo unit tests\n".to_vec()),
            exit_status: FieldPatch::Unchanged,
            size: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        });

        let matches = search_thread_entries(&thread, "CARGO");
        assert_eq!(
            matches,
            vec![
                TranscriptSearchMatch {
                    entry_ix: 0,
                    count: 2
                },
                TranscriptSearchMatch {
                    entry_ix: 1,
                    count: 1
                },
                TranscriptSearchMatch {
                    entry_ix: 2,
                    count: 2
                },
            ]
        );
        assert_eq!(total_match_count(&matches), 5);
        assert!(search_thread_entries(&thread, "   ").is_empty());
        assert!(search_thread_entries(&thread, "nonexistent-needle").is_empty());
    }

    #[test]
    fn search_ignores_the_case_of_non_ascii_letters() {
        let mut thread = AcpThread::new();
        thread.push_user_message("Siehe Übersicht im Ordner", vec![]);
        for query in ["Übersicht", "übersicht", "ÜBERSICHT", "SIEHE"] {
            assert_eq!(search_thread_entries(&thread, query).len(), 1, "{query}");
        }
    }
    #[test]
    fn matches_follow_the_changes_of_the_thread() {
        let say = |id: &str, text: &str| AgentEvent::AgentMessageChunk {
            message_id: id.into(),
            text: text.into(),
        };
        let mut thread = AcpThread::new();
        thread.push_user_message("needle", vec![]);
        thread.apply_event(&say("m-1", "nothing"));
        thread.apply_event(&AgentEvent::Notice("a needle".into()));
        let mut matches = search_thread_entries(&thread, "needle");
        let mut seen = thread.entries_revision();
        let mut check = |thread: &AcpThread, entries: &[usize]| {
            update_search_matches(thread, "needle", Some(seen), &mut matches);
            seen = thread.entries_revision();
            assert_eq!(matches, search_thread_entries(thread, "needle"));
            let found: Vec<usize> = matches.iter().map(|m| m.entry_ix).collect();
            assert_eq!(found, entries);
        };
        check(&thread, &[0, 2]);
        thread.apply_event(&AgentEvent::AgentMessagePatch {
            message_id: "m-1".into(),
            content: FieldPatch::Set("Needles, needles".into()),
        });
        check(&thread, &[0, 1, 2]);
        thread.apply_event(&say("m-2", "a needle more"));
        check(&thread, &[0, 1, 2, 3]);
        thread.apply_event(&AgentEvent::SessionResuming {
            session_id: "s".into(),
            title: None,
        });
        check(&thread, &[]);
    }
}
