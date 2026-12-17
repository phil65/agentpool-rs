//! Real ACP v2 traffic of claude-agent-acp, codex-acp and agentpool (`tests/fixtures/acp`, see
//! its README) replayed through the client's own conversion and routing
//! ([`route_session_update`], [`permission_request_events`]) into an [`AcpThread`], then
//! projected into transcript rows ([`project_rows`]) with each shell command
//! ([`shell::command_of`], [`shell::permission_command`]).
//!
//! The expected strings are snapshots: one line per row, tool calls as
//! `[category/state] "title"` (`$ command` for shell calls), activity rows with their label.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

use agent_client_protocol::v2::schema::{RequestPermissionRequest, UpdateSessionNotification};

use super::{SessionRouting, permission_request_events, route_session_update};
use crate::services::agent::ToolCallBlock;
use crate::shell;
use crate::thread::rows::{ToolCategory, ToolState, TranscriptRow, project_rows};
use crate::thread::{AcpThread, ThreadEntry, ToolCallEntry};

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/acp")
}

/// A thread fed with recorded traffic the way the client feeds it.
struct Replay {
    thread: AcpThread,
    routing: Mutex<SessionRouting>,
    root: Option<String>,
    next_request_id: u64,
}

impl Replay {
    fn new() -> Self {
        Self {
            thread: AcpThread::new(),
            routing: Mutex::new(SessionRouting::default()),
            root: None,
            next_request_id: 1,
        }
    }

    /// Replay `files` (relative to the fixture dir) in order, as one session. With
    /// `tools_only`, only tool call, terminal and permission traffic is replayed (to chain
    /// several single-tool scenarios into one turn without repeating their messages).
    fn files(files: &[&str], tools_only: bool) -> Self {
        let mut replay = Self::new();
        for file in files {
            replay.file(file, tools_only, usize::MAX);
        }
        replay
    }

    /// The first `lines` lines of `file`: the thread as it looks mid-turn.
    fn prefix(file: &str, lines: usize) -> Self {
        let mut replay = Self::new();
        replay.file(file, false, lines);
        replay
    }

    fn file(&mut self, file: &str, tools_only: bool, max_lines: usize) {
        let path = fixture_dir().join(file);
        let text =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for (n, line) in text.lines().take(max_lines).enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let record: serde_json::Value =
                serde_json::from_str(line).unwrap_or_else(|e| panic!("{file}:{}: {e}", n + 1));
            let payload = record["payload"].clone();
            match (record["kind"].as_str(), record["method"].as_str()) {
                (Some("notification"), Some("session/update")) => {
                    let kind = payload["update"]["sessionUpdate"].as_str().unwrap_or("");
                    if tools_only
                        && !matches!(
                            kind,
                            "tool_call_update"
                                | "tool_call_content_chunk"
                                | "terminal_update"
                                | "terminal_output_chunk"
                        )
                    {
                        continue;
                    }
                    let notification: UpdateSessionNotification = serde_json::from_value(payload)
                        .unwrap_or_else(|e| panic!("{file}:{}: {e}", n + 1));
                    self.ensure_root(&notification.session_id.0);
                    let thread = &mut self.thread;
                    route_session_update(&self.routing, notification, &mut |ev| {
                        thread.apply_event(&ev);
                    });
                }
                (Some("request"), Some("session/request_permission")) => {
                    let request: RequestPermissionRequest = serde_json::from_value(payload)
                        .unwrap_or_else(|e| panic!("{file}:{}: {e}", n + 1));
                    self.ensure_root(&request.session_id.0);
                    let target = self.routing.lock().unwrap().resolve(&request.session_id.0);
                    let id = self.next_request_id;
                    self.next_request_id += 1;
                    for ev in permission_request_events(request, id, target.as_ref()) {
                        self.thread.apply_event(&ev);
                    }
                }
                _ => {}
            }
        }
    }

    /// The first session heard of is the root (the one the client opened).
    fn ensure_root(&mut self, sid: &str) {
        if self.root.is_none() {
            self.routing.lock().unwrap().add_root(sid);
            self.thread.set_session_id(Some(sid.to_string()));
            self.root = Some(sid.to_string());
        }
    }

    /// Rows of the root thread and every subagent thread, plus the permission prompts.
    fn snapshot(&self) -> String {
        let mut out = String::new();
        render_thread(&mut out, &self.thread, "");
        for perm in self.thread.pending_permissions() {
            let command = shell::permission_command(perm, &self.thread).map_or(
                "-".to_string(),
                |(c, cwd)| match cwd {
                    Some(cwd) => format!("$ {c} (in {cwd})"),
                    None => format!("$ {c}"),
                },
            );
            writeln!(
                out,
                "permission {:?} tool_call={} -> {command}",
                perm.title,
                perm.tool_call_id.as_deref().unwrap_or("-"),
            )
            .unwrap();
        }
        out
    }
}

fn render_thread(out: &mut String, thread: &AcpThread, indent: &str) {
    let entries = thread.entries();
    for row in project_rows(entries) {
        match &row {
            TranscriptRow::Entry { key, entry_ix } => {
                writeln!(
                    out,
                    "{indent}{key}: {}",
                    entry_line(thread, &entries[*entry_ix])
                )
                .unwrap();
            }
            TranscriptRow::Activity(group) => {
                let label = if group.detail.is_empty() {
                    group.verb.to_string()
                } else {
                    format!("{} {}", group.verb, group.detail)
                };
                let mut flags = String::new();
                if group.running > 0 {
                    write!(flags, " running={}", group.running).unwrap();
                }
                if group.failed > 0 {
                    write!(flags, " failed={}", group.failed).unwrap();
                }
                writeln!(out, "{indent}{}: {label:?}{flags}", group.key).unwrap();
                for entry in &entries[group.first_ix..=group.last_ix] {
                    writeln!(out, "{indent}  {}", entry_line(thread, entry)).unwrap();
                }
            }
        }
    }
    let mut subagents: Vec<_> = thread.subagents().iter().collect();
    subagents.sort_by(|a, b| a.0.cmp(b.0));
    for (sid, sub) in subagents {
        writeln!(out, "{indent}subagent {sid}:").unwrap();
        render_thread(out, sub, &format!("{indent}  "));
    }
}

fn entry_line(thread: &AcpThread, entry: &ThreadEntry) -> String {
    match entry {
        ThreadEntry::ToolCall(tc) => tool_line(thread, tc),
        ThreadEntry::User(_) => "user".into(),
        ThreadEntry::Assistant(_) => "assistant".into(),
        ThreadEntry::SessionMessage(m) => format!(
            "session message {} -> {} {:?}",
            m.sender_session_id.as_deref().unwrap_or("?"),
            m.recipient_session_id.as_deref().unwrap_or("?"),
            crate::thread::rows::MessageRole::of(thread, m),
        ),
        ThreadEntry::Compaction(_) => "compaction".into(),
        ThreadEntry::Notice(n) => format!("notice {:?}", n.content.as_str()),
        ThreadEntry::Error(_) => "error".into(),
    }
}

/// `[category/state] "title"`, then `$ command` for a shell call (as the transcript shows it).
fn tool_line(thread: &AcpThread, tc: &ToolCallEntry) -> String {
    let category = ToolCategory::of(tc);
    let mut line = format!(
        "[{category:?}/{:?}] {:?}",
        ToolState::of(tc),
        tc.title.as_str()
    );
    if category == ToolCategory::Execute {
        let terminal_command = tc.blocks.iter().find_map(|b| match b {
            ToolCallBlock::Terminal { terminal_id } => {
                thread.terminal(terminal_id).and_then(|t| t.command.clone())
            }
            _ => None,
        });
        match shell::command_of(tc, terminal_command.as_deref()) {
            Some(cmd) => write!(line, " $ {cmd}").unwrap(),
            None => line.push_str(" (no command)"),
        }
    }
    line
}

fn snapshot(files: &[&str]) -> String {
    Replay::files(files, false).snapshot()
}

#[track_caller]
fn assert_snapshot(actual: &str, expected: &str) {
    let expected = expected.strip_prefix('\n').unwrap_or(expected);
    assert!(
        actual.trim_end() == expected.trim_end(),
        "snapshot mismatch\n--- expected\n{expected}--- actual\n{actual}"
    );
}

// ---------------------------------------------------------------------------------------
// Snapshots, one per fixture

#[test]
fn claude_bash_foreground() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/bash-foreground.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_bash: [Execute/Completed] "ls -la" $ ls -la
entry-asst-2: assistant
permission "ls -la" tool_call=toolu_bash -> $ ls -la
"#,
    );
}

#[test]
fn claude_bash_error() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/bash-error.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_bash: [Execute/Failed] "false" $ false
"#,
    );
}

#[test]
fn claude_bash_background() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/bash-background.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_bg: [Execute/Completed] "sleep 100" $ sleep 100
"#,
    );
}

#[test]
fn claude_read() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/read.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_read: [Read/Completed] "Read a.ts"
"#,
    );
}

#[test]
fn claude_write_new() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/write-new.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_write: [Edit/Completed] "Write new.ts"
permission "Write new.ts" tool_call=toolu_write -> -
"#,
    );
}

#[test]
fn claude_edit_with_permission() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/edit-with-permission.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_edit: [Edit/Completed] "Edit src/app.ts"
permission "Edit src/app.ts" tool_call=toolu_edit -> -
"#,
    );
}

#[test]
fn claude_grep_and_glob() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/grep-and-glob.jsonl"]),
        r#"
entry-user-0: user
activity-toolu_grep: "Searched twice"
  [Search/Completed] "grep -n \"value\" src"
  [Search/Completed] "Find **/*.ts"
"#,
    );
}

#[test]
fn claude_web_fetch_and_search() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/web-fetch-and-search.jsonl"]),
        r#"
entry-user-0: user
activity-toolu_fetch: "Fetched 1 page and searched once"
  [Fetch/Completed] "Fetch https://example.com"
  [Search/Completed] "Search \"acp protocol\""
permission "Fetch https://example.com" tool_call=toolu_fetch -> -
"#,
    );
}

#[test]
fn claude_mcp_tool() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/mcp-tool.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_mcp: [Other/Completed] "docs: search"
permission "docs: search" tool_call=toolu_mcp -> -
"#,
    );
}

#[test]
fn claude_notebook_edit() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/notebook-edit.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_nb: [Other/Completed] "NotebookEdit"
permission "NotebookEdit" tool_call=toolu_nb -> -
"#,
    );
}

#[test]
fn claude_skill() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/skill.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_skill: [Other/Completed] "Load skill: commits"
"#,
    );
}

#[test]
fn claude_exit_plan_approve() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/exit-plan-approve.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_plan: [SwitchMode/Completed] "Exited Plan Mode"
permission "Ready to code?" tool_call=toolu_plan -> -
"#,
    );
}

#[test]
fn claude_tool_progress() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/tool-progress.jsonl"]),
        r#"
entry-user-0: user
entry-tc-toolu_slow: [Execute/Completed] "make" $ make
"#,
    );
}

#[test]
fn claude_todo_write() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/todo-write.jsonl"]),
        r#"
entry-user-0: user
"#,
    );
}

#[test]
fn claude_subagent_native_sessions() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/subagent-native-sessions.jsonl"]),
        r#"
entry-user-0: user
entry-sm-1: session message <session> -> agent_n Delegated { subagent: "agent_n" }
subagent agent_n:
  entry-sm-0: session message <session> -> agent_n Task { from: Some("<session>") }
  entry-asst-1: assistant
  activity-toolu_native_grep: "Searched once and ran 1 command" failed=1
    [Search/Completed] "grep \"TODO\" /src"
    [Execute/Failed] "make" $ make
permission "make" tool_call=toolu_native_bash -> $ make
"#,
    );
}

#[test]
fn claude_subagent_nested() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/subagent-nested.jsonl"]),
        r#"
entry-user-0: user
entry-sm-1: session message <session> -> agent_outer Delegated { subagent: "agent_outer" }
entry-sm-2: session message agent_outer -> <session> Reply { subagent: "agent_outer" }
subagent agent_outer:
  entry-sm-0: session message <session> -> agent_outer Task { from: Some("<session>") }
  entry-sm-1: session message agent_outer -> agent_inner Delegated { subagent: "agent_inner" }
  entry-sm-2: session message agent_inner -> agent_outer Reply { subagent: "agent_inner" }
  entry-asst-3: assistant
  subagent agent_inner:
    entry-sm-0: session message agent_outer -> agent_inner Task { from: Some("agent_outer") }
    entry-tc-toolu_grandchild_read: [Read/Completed] "Read /spec.md"
"#,
    );
}

#[test]
fn claude_subagent_task_legacy() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/subagent-task-legacy.jsonl"]),
        r#"
entry-user-0: user
entry-sm-1: session message <session> -> agent_1 Delegated { subagent: "agent_1" }
entry-sm-2: session message agent_1 -> <session> Reply { subagent: "agent_1" }
subagent agent_1:
  entry-sm-0: session message <session> -> agent_1 Task { from: Some("<session>") }
  entry-asst-1: assistant
  activity-toolu_sub_read: "Read 1 file, ran 1 command and edited 1 file"
    [Read/Completed] "Read /x.ts"
    [Execute/Completed] "rg parser" $ rg parser
    [Edit/Completed] "Edit x.ts"
  entry-asst-5: assistant
permission "rg parser" tool_call=toolu_sub_bash -> $ rg parser
permission "Edit x.ts" tool_call=toolu_sub_edit -> -
"#,
    );
}

#[test]
fn claude_session_load_replay() {
    assert_snapshot(
        &snapshot(&["claude-agent-acp/session-load-replay.jsonl"]),
        r#"
entry-user-0: user
entry-asst-1: assistant
activity-toolu_r_bash: "Ran 1 command, edited 1 file and thought"
  [Execute/Completed] "ls" $ ls
  [Edit/Completed] "Edit src/app.ts"
  [Think/Completed] "Explore"
entry-asst-5: assistant
entry-notice-6: notice "Some subagent history is not available: The history of 1 subagent of this session could not be restored."
"#,
    );
}

#[test]
fn codex_terminal_streamed() {
    assert_snapshot(
        &snapshot(&["codex-acp/terminal-streamed.jsonl"]),
        r#"
entry-tc-item-shell: [Execute/Completed] "npm test" $ npm test
"#,
    );
}

#[test]
fn codex_terminal_snapshot() {
    assert_snapshot(
        &snapshot(&["codex-acp/terminal-snapshot.jsonl"]),
        r#"
entry-tc-item-shell: [Execute/Completed] "npm test" $ npm test
"#,
    );
}

#[test]
fn codex_terminal_failed() {
    assert_snapshot(
        &snapshot(&["codex-acp/terminal-failed.jsonl"]),
        r#"
entry-tc-item-shell: [Execute/Failed] "npm test" $ npm test
"#,
    );
}

#[test]
fn codex_terminal_no_terminal() {
    assert_snapshot(
        &snapshot(&["codex-acp/terminal-no-terminal.jsonl"]),
        r#"
entry-tc-item-read: [Read/Completed] "Read file '/workspace/src/a.ts'"
"#,
    );
}

#[test]
fn codex_diff_edit() {
    assert_snapshot(
        &snapshot(&["codex-acp/diff-edit.jsonl"]),
        r#"
entry-tc-item-edit: [Edit/Completed] "Editing files"
"#,
    );
}

#[test]
fn codex_diff_multi() {
    assert_snapshot(
        &snapshot(&["codex-acp/diff-multi.jsonl"]),
        r#"
entry-tc-item-multi: [Edit/Completed] "Editing files"
"#,
    );
}

#[test]
fn codex_diff_move() {
    assert_snapshot(
        &snapshot(&["codex-acp/diff-move.jsonl"]),
        r#"
entry-tc-item-move: [Edit/Completed] "Editing files"
"#,
    );
}

#[test]
fn codex_tool_call_upsert() {
    assert_snapshot(
        &snapshot(&["codex-acp/tool-calls-and-messages-tool-call-upsert.jsonl"]),
        r#"
activity-item-read: "Read 1 file and used 1 tool"
  [Read/Completed] "Read file '/workspace/src/a.ts'"
  [Other/Completed] "team-docs: search__issues"
"#,
    );
}

#[test]
fn codex_permissions_command() {
    assert_snapshot(
        &snapshot(&["codex-acp/permissions-command-allowed.jsonl"]),
        r#"
entry-tc-cmd-item-1: [Execute/Running] "ls -la" $ ls -la
permission "Run command?" tool_call=cmd-item-1 -> $ ls -la
"#,
    );
}

#[test]
fn codex_permissions_file_change() {
    assert_snapshot(
        &snapshot(&["codex-acp/permissions-file-change-allowed.jsonl"]),
        r#"
entry-tc-edit-item-1: [Edit/Running] "Edit files"
permission "Make edits?" tool_call=edit-item-1 -> -
"#,
    );
}

#[test]
fn codex_delegation() {
    assert_snapshot(
        &snapshot(&["codex-acp/live-core-delegation.jsonl"]),
        r#"
entry-sm-0: session message thread-1 -> thread-1:subagent:worker Sent { to: Some("thread-1:subagent:worker") }
entry-tc-send: [Subagent/Completed] "sendInput"
entry-sm-2: session message thread-1 -> thread-1:subagent:worker Sent { to: Some("thread-1:subagent:worker") }
entry-tc-wait: [Subagent/Completed] "wait"
entry-tc-failed-send: [Subagent/Failed] "sendInput"
subagent thread-1:subagent:worker:
  entry-sm-0: session message thread-1 -> thread-1:subagent:worker Task { from: Some("thread-1") }
  entry-asst-1: assistant
  entry-sm-2: session message thread-1:subagent:worker -> thread-1 Sent { to: Some("thread-1") }
  entry-tc-reply: [Subagent/Completed] "sendMessage"
  entry-sm-4: session message thread-1 -> thread-1:subagent:worker Task { from: Some("thread-1") }
"#,
    );
}

#[test]
fn codex_turn() {
    assert_snapshot(
        &snapshot(&["codex-acp/turn-explore-edit-run.jsonl"]),
        r#"
entry-user-0: user
activity-item-read: "Read 1 file, searched once, edited 1 file, ran 1 command and 1 more"
  [Read/Completed] "Read file '/workspace/src/a.ts'"
  [Search/Completed] "Search for 'TODO' in src"
  [List/Completed] "List files in 'src'"
  [Edit/Completed] "Editing files"
  [Execute/Completed] "cd src && npm test -- --run | tail -5" $ cd src && npm test -- --run | tail -5
entry-asst-6: assistant
"#,
    );
}

#[test]
fn agentpool_turn() {
    assert_snapshot(
        &snapshot(&["agentpool/turn-explore-edit-run.jsonl"]),
        r#"
entry-user-0: user
activity-call_0_0: "Listed 1 folder, searched once, edited 1 file, ran 1 command and 1 more"
  [List/Completed] "Listed: /workspace/src"
  [Read/Completed] "Read: /workspace/src/lib.rs"
  [Search/Completed] "Found 1 matches"
  [Edit/Completed] "Editing: /workspace/src/lib.rs"
  [Execute/Completed] "Running: cd src && grep -c fn lib.rs | head -1" $ cd src && grep -c fn lib.rs | head -1
entry-asst-6: assistant
permission "Running: cd src && grep -c fn lib.rs | head -1" tool_call=call_3_0 -> $ cd src && grep -c fn lib.rs | head -1
"#,
    );
}

/// Single-tool claude-agent-acp scenarios chained into one turn, as a real turn interleaves
/// them: reads, searches and shell calls fold into one activity row.
#[test]
fn claude_scenarios_as_one_turn() {
    let replay = Replay::files(
        &[
            "claude-agent-acp/read.jsonl",
            "claude-agent-acp/grep-and-glob.jsonl",
            "claude-agent-acp/bash-foreground.jsonl",
            "claude-agent-acp/web-fetch-and-search.jsonl",
            "claude-agent-acp/edit-with-permission.jsonl",
        ],
        true,
    );
    assert_snapshot(
        &replay.snapshot(),
        r#"
activity-toolu_read: "Searched 3 times, ran 1 command, fetched 1 page, edited 1 file and 1 more"
  [Read/Completed] "Read a.ts"
  [Search/Completed] "grep -n \"value\" src"
  [Search/Completed] "Find **/*.ts"
  [Execute/Completed] "ls -la" $ ls -la
  [Fetch/Completed] "Fetch https://example.com"
  [Search/Completed] "Search \"acp protocol\""
  [Edit/Completed] "Edit src/app.ts"
permission "ls -la" tool_call=toolu_bash -> $ ls -la
permission "Fetch https://example.com" tool_call=toolu_fetch -> -
permission "Edit src/app.ts" tool_call=toolu_edit -> -
"#,
    );
}

/// While Claude Code streams a Bash call's input, the first update has no command yet: the
/// title is the placeholder "Terminal" and there is nothing for `command_of` to show.
#[test]
fn claude_bash_before_its_command_streams_in() {
    let replay = Replay::prefix("claude-agent-acp/bash-foreground.jsonl", 8);
    assert_snapshot(
        &replay.snapshot(),
        r#"
entry-user-0: user
entry-tc-toolu_bash: [Execute/Running] "Terminal" (no command)
"#,
    );
    // One update later the terminal has its command.
    let replay = Replay::prefix("claude-agent-acp/bash-foreground.jsonl", 9);
    assert!(
        replay
            .snapshot()
            .contains(r#"[Execute/Running] "Terminal" $ ls -la"#)
    );
}

/// agentpool sends a tool's first update from its name (`grep` infers kind `other`, title
/// "Searching: …") and the tool's own start (kind `search`) right after.
#[test]
fn agentpool_grep_starts_as_other() {
    let replay = Replay::prefix("agentpool/turn-explore-edit-run.jsonl", 17);
    let snapshot = replay.snapshot();
    assert!(
        snapshot.contains(r#"[Other/Running] "Searching: fn answer""#),
        "{snapshot}"
    );
}

/// Without its terminal (the terminal command is what the transcript prefers), a codex-acp
/// shell call still shows the script, not Codex's `/bin/zsh -lc '…'` wrapper.
#[test]
fn codex_raw_input_command_unwraps_the_shell() {
    for (file, id, expected) in [
        (
            "codex-acp/terminal-snapshot.jsonl",
            "item-shell",
            "npm test",
        ),
        (
            "codex-acp/turn-explore-edit-run.jsonl",
            "item-shell",
            "cd src && npm test -- --run | tail -5",
        ),
    ] {
        let replay = Replay::files(&[file], false);
        let tc = replay
            .thread
            .entries()
            .iter()
            .find_map(|e| match e {
                ThreadEntry::ToolCall(tc) if tc.id == id => Some(tc),
                _ => None,
            })
            .unwrap();
        assert!(tc.raw_input.as_deref().unwrap().contains("/bin/zsh -lc"));
        assert_eq!(shell::command_of(tc, None).as_deref(), Some(expected));
    }
}
