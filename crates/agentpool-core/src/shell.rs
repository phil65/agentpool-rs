//! Shell commands of ACP `execute` tool calls, explained with [shlens].
//!
//! Agents send long chained commands (`cd x && rg -l foo | xargs sed -i …`). [`explain`] turns
//! one into a one-line summary for the tool call's row and an indented flow for a hover card.
//! shlens describes what runs; it never judges it. Parsing never fails: a command that is
//! still streaming in gives a partial flow ([`ShellExplanation::complete`] is false).
//!
//! [shlens]: https://github.com/phil65/shlens

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use crate::services::agent::{PendingPermission, ToolCallBlock};
use crate::thread::{AcpThread, ThreadEntry, ToolCallEntry};

/// A parsed shell command, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellExplanation {
    /// The command as the agent sent it.
    pub command: String,
    /// One line: "find `*.py` files, search for `TODO`, first 5 lines".
    pub summary: String,
    /// The flow as an indented text tree (numbered steps, conditions, pipes).
    pub tree: String,
    /// The same flow as a Mermaid diagram.
    pub mermaid: String,
    /// Number of commands in the flow.
    pub step_count: usize,
    /// Commands shlens has an operation for (unknown ones keep their argv).
    pub described_steps: usize,
    /// False while the command is incomplete (still streaming) or has unparsed parts.
    pub complete: bool,
    /// Files and folders read / written / deleted, resolved against the cwd when given.
    pub files_read: Vec<String>,
    pub files_written: Vec<String>,
    pub files_deleted: Vec<String>,
    /// Entries deleted inside a folder by a filter, described: "`*.png` files under
    /// /repo/out (modified more than 7 days ago)" (`find … -name … -delete`, `rm dir/*.log`).
    pub files_deleted_matching: Vec<String>,
}

impl ShellExplanation {
    /// Whether the explanation says more than the command itself: a single unknown command
    /// summarises as its own words, which is no news next to the command.
    pub fn is_informative(&self) -> bool {
        !self.summary.is_empty() && (self.described_steps > 0 || self.step_count > 1)
    }
}

/// The shell command of a tool call: the agent terminal's command, else `raw_input.command`
/// (a string, or an argv such as `["bash", "-lc", "…"]`), else a backticked title.
pub fn command_of(tc: &ToolCallEntry, terminal_command: Option<&str>) -> Option<String> {
    if let Some(cmd) = terminal_command.map(str::trim).filter(|c| !c.is_empty()) {
        return Some(cmd.to_string());
    }
    if let Some(cmd) = tc.raw_input.as_deref().and_then(command_from_raw_input) {
        return Some(cmd);
    }
    let title = tc.title.trim();
    let inner = title.strip_prefix('`')?.strip_suffix('`')?.trim();
    (!inner.is_empty()).then(|| inner.to_string())
}

fn command_from_raw_input(raw: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let cmd = value.get("command").or_else(|| value.get("cmd"))?;
    match cmd {
        serde_json::Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            Some(unwrap_shell_c(s).unwrap_or_else(|| s.to_string()))
        }
        serde_json::Value::Array(items) => {
            let argv: Vec<&str> = items.iter().filter_map(|v| v.as_str()).collect();
            argv_to_command(&argv)
        }
        _ => None,
    }
}

/// Whether `shell flag script` runs `script`: `bash -lc`, `/bin/zsh -c`, …
fn is_shell_c(shell: &str, flag: &str) -> bool {
    let shell = shell.rsplit('/').next().unwrap_or(shell);
    matches!(shell, "sh" | "bash" | "zsh" | "dash") && matches!(flag, "-c" | "-lc" | "-ic" | "-lic")
}

/// `/bin/zsh -lc 'cd src && npm test'` → `cd src && npm test`: the script of a command line
/// that only wraps it in a shell (codex-acp sends Codex's command this way). `None` unless the
/// rest after the flag is exactly one shell word.
fn unwrap_shell_c(command: &str) -> Option<String> {
    let (shell, rest) = command.split_once(char::is_whitespace)?;
    let (flag, rest) = rest.trim_start().split_once(char::is_whitespace)?;
    if !is_shell_c(shell, flag) {
        return None;
    }
    single_shell_word(rest.trim()).filter(|s| !s.trim().is_empty())
}

/// The value of `text` if it is one POSIX shell word (quoted parts and plain characters, no
/// unquoted blanks or operators), else `None`.
fn single_shell_word(text: &str) -> Option<String> {
    let mut word = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => loop {
                match chars.next()? {
                    '\'' => break,
                    c => word.push(c),
                }
            },
            '"' => loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => match chars.next()? {
                        c @ ('$' | '`' | '"' | '\\') => word.push(c),
                        '\n' => {}
                        c => {
                            word.push('\\');
                            word.push(c);
                        }
                    },
                    c => word.push(c),
                }
            },
            '\\' => word.push(chars.next()?),
            c if c.is_whitespace() || "|&;<>()".contains(c) => return None,
            c => word.push(c),
        }
    }
    Some(word)
}

/// `["bash", "-lc", "script"]` → `script`; any other argv → its words, quoted where needed.
fn argv_to_command(argv: &[&str]) -> Option<String> {
    if argv.is_empty() {
        return None;
    }
    if argv.len() == 3 && is_shell_c(argv[0], argv[1]) {
        return Some(argv[2].to_string());
    }
    Some(
        argv.iter()
            .map(|word| shell_quote(word))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// `text` with its control, text direction and invisible characters as escapes: they could make a
/// command or path look like another one.
#[must_use]
pub fn show_hidden_chars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let hidden = (c.is_control() && !matches!(c, '\n' | '\t'))
            || matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}'
                | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}'
                | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}');
        if hidden {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// The shell command a permission request is about, with the directory it runs in: the
/// request's own command (ACP command subject, local `run_command`), else the command of the
/// `execute` tool call it names, looked up in `thread` and its subagents.
pub fn permission_command(
    perm: &PendingPermission,
    thread: &AcpThread,
) -> Option<(String, Option<String>)> {
    if let Some(cmd) = &perm.command {
        return Some((
            cmd.command.clone(),
            cmd.cwd.as_ref().map(|p| p.display().to_string()),
        ));
    }
    let id = perm.tool_call_id.as_deref()?;
    let (owner, tc) = find_tool_call(thread, id)?;
    if tc.kind.as_deref() != Some("execute") {
        return None;
    }
    let terminal_command = tc.blocks.iter().find_map(|b| match b {
        ToolCallBlock::Terminal { terminal_id } => {
            owner.terminal(terminal_id).and_then(|t| t.command.clone())
        }
        _ => None,
    });
    let cwd = owner.cwd().map(|p| p.display().to_string());
    command_of(tc, terminal_command.as_deref()).map(|c| (c, cwd))
}

/// A tool call by id in `thread` or any of its (nested) subagent threads, with the thread
/// that owns it.
fn find_tool_call<'a>(
    thread: &'a AcpThread,
    id: &str,
) -> Option<(&'a AcpThread, &'a ToolCallEntry)> {
    let own = thread.entries().iter().find_map(|e| match e {
        ThreadEntry::ToolCall(tc) if tc.id == id => Some(tc),
        _ => None,
    });
    if let Some(tc) = own {
        return Some((thread, tc));
    }
    thread
        .subagents()
        .values()
        .find_map(|sub| find_tool_call(sub, id))
}

const CACHE_CAP: usize = 512;

type CacheKey = (String, Option<String>);
static CACHE: LazyLock<Mutex<HashMap<CacheKey, Arc<ShellExplanation>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Parse `command` (paths resolved against `cwd`), cached by command text so re-rendering a
/// transcript, or a tool call whose input is still streaming, parses each version once.
pub fn explain(command: &str, cwd: Option<&str>) -> Arc<ShellExplanation> {
    let key = (command.to_string(), cwd.map(str::to_string));
    if let Some(hit) = CACHE.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return hit;
    }
    let explanation = Arc::new(parse(command, cwd));
    if let Ok(mut cache) = CACHE.lock() {
        if cache.len() >= CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, Arc::clone(&explanation));
    }
    explanation
}

fn parse(command: &str, cwd: Option<&str>) -> ShellExplanation {
    let flow = shlens::parse_with(command, cwd);
    let steps = flow.steps();
    let files = flow.files();
    ShellExplanation {
        command: command.to_string(),
        summary: flow.summary(),
        tree: flow.render(),
        mermaid: flow.mermaid(),
        step_count: steps.len(),
        described_steps: steps.iter().filter(|step| step.op.is_some()).count(),
        complete: flow.complete,
        files_read: files.read,
        files_written: files.written,
        files_deleted: files.deleted,
        files_deleted_matching: files
            .deleted_matching
            .iter()
            .map(|m| m.describe())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_call(title: &str, raw_input: Option<&str>) -> ToolCallEntry {
        ToolCallEntry::new(
            "tc-1".into(),
            title.into(),
            Some("execute".into()),
            "completed".into(),
            Vec::new(),
            Vec::new(),
            raw_input.map(str::to_string),
            None,
            false,
        )
    }

    #[test]
    fn command_prefers_terminal_then_raw_input_then_title() {
        let tc = tool_call(
            "`ls -la`",
            Some(r#"{"command": "rg foo src", "description": "x"}"#),
        );
        assert_eq!(
            command_of(&tc, Some("cargo test")).as_deref(),
            Some("cargo test")
        );
        assert_eq!(command_of(&tc, None).as_deref(), Some("rg foo src"));
        let tc = tool_call("`ls -la`", None);
        assert_eq!(command_of(&tc, None).as_deref(), Some("ls -la"));
        let tc = tool_call("Run tests", None);
        assert_eq!(command_of(&tc, None), None);
    }

    #[test]
    fn argv_commands_unwrap_shell_c_and_quote_words() {
        let tc = tool_call("x", Some(r#"{"command": ["bash", "-lc", "cd src && ls"]}"#));
        assert_eq!(command_of(&tc, None).as_deref(), Some("cd src && ls"));
        let tc = tool_call(
            "x",
            Some(r#"{"command": ["grep", "-rn", "two words", "src"]}"#),
        );
        assert_eq!(
            command_of(&tc, None).as_deref(),
            Some("grep -rn 'two words' src")
        );
    }

    #[test]
    fn string_commands_unwrap_a_shell_c_wrapper() {
        // codex-acp sends Codex's command line verbatim when it has several parsed actions.
        let tc = tool_call(
            "x",
            Some(r#"{"command": "/bin/zsh -lc 'cd src && npm test'", "cwd": "/w"}"#),
        );
        assert_eq!(command_of(&tc, None).as_deref(), Some("cd src && npm test"));
        let tc = tool_call(
            "x",
            Some(r#"{"command": "bash -c \"echo \\\"hi\\\" && ls\""}"#),
        );
        assert_eq!(command_of(&tc, None).as_deref(), Some(r#"echo "hi" && ls"#));
        let tc = tool_call("x", Some(r#"{"command": "sh -c 'it'\\''s' "}"#));
        assert_eq!(command_of(&tc, None).as_deref(), Some("it's"));
        // More than the wrapper, another flag, or unbalanced quotes: left as sent.
        for cmd in [
            "bash -lc 'make' && echo done",
            "bash -x script.sh",
            "bash -lc 'unterminated",
            "zsh -lc ''",
        ] {
            let raw = serde_json::json!({ "command": cmd }).to_string();
            let tc = tool_call("x", Some(&raw));
            assert_eq!(command_of(&tc, None).as_deref(), Some(cmd), "{cmd}");
        }
    }

    #[test]
    fn explain_summarises_and_caches() {
        let cmd = "find . -name '*.py' | xargs grep -l TODO | head -5";
        let a = explain(cmd, None);
        assert_eq!(
            a.summary,
            "find `*.py` files, search for `TODO`, first 5 lines"
        );
        assert_eq!(a.step_count, 3);
        assert!(a.complete);
        assert!(a.is_informative());
        assert!(a.tree.contains("TODO"));
        let b = explain(cmd, None);
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn unknown_commands_are_not_informative_and_partial_input_is_incomplete() {
        assert!(!explain("frobnicate --flag arg", None).is_informative());
        assert!(!explain("echo 'unterminated", None).complete);
    }

    fn permission(tool_call_id: Option<&str>, command: Option<&str>) -> PendingPermission {
        PendingPermission {
            request_id: 1,
            title: "Run".into(),
            description: None,
            options: Vec::new(),
            tool_call_id: tool_call_id.map(str::to_string),
            command: command.map(|c| crate::services::agent::PermissionCommand {
                command: c.to_string(),
                cwd: Some("/repo".into()),
            }),
        }
    }

    #[test]
    fn a_command_waiting_for_approval_shows_its_hidden_characters() {
        let plain = "printf 'a\tb' &&\n  ls ä 🙂";
        assert_eq!(super::show_hidden_chars(plain), plain);
        assert_eq!(
            super::show_hidden_chars("ls\r\u{202e}x\u{200b}\u{1b} l\u{ad}s\u{3164}"),
            r"ls\u{d}\u{202e}x\u{200b}\u{1b} l\u{ad}s\u{3164}"
        );
    }

    #[test]
    fn permission_command_prefers_the_request_then_its_tool_call() {
        use crate::services::agent::{AgentEvent, FieldPatch};
        let mut thread = AcpThread::new();
        let update = |id: &str, kind: &str, raw: &str| AgentEvent::ToolCallUpdate {
            id: id.into(),
            title: FieldPatch::Set("Bash".into()),
            name: None,
            kind: FieldPatch::Set(kind.into()),
            status: FieldPatch::Set("pending".into()),
            blocks: FieldPatch::Unchanged,
            locations: FieldPatch::Unchanged,
            raw_input: FieldPatch::Set(raw.into()),
            raw_output: FieldPatch::Unchanged,
            cancellable: FieldPatch::Unchanged,
        };
        thread.apply_event(&update(
            "tc-sh",
            "execute",
            r#"{"command": "rm -rf build && make"}"#,
        ));
        thread.apply_event(&update("tc-read", "read", r#"{"path": "x"}"#));

        let explicit = permission(Some("tc-sh"), Some("ls -la"));
        assert_eq!(
            permission_command(&explicit, &thread),
            Some(("ls -la".to_string(), Some("/repo".to_string())))
        );
        let via_tool_call = permission(Some("tc-sh"), None);
        assert_eq!(
            permission_command(&via_tool_call, &thread)
                .map(|(c, _)| c)
                .as_deref(),
            Some("rm -rf build && make")
        );
        // Not a shell tool call, or unknown id: nothing to explain.
        assert_eq!(
            permission_command(&permission(Some("tc-read"), None), &thread),
            None
        );
        assert_eq!(
            permission_command(&permission(Some("nope"), None), &thread),
            None
        );
    }
}
