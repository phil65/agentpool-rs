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

use crate::thread::ToolCallEntry;

/// A parsed shell command, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellExplanation {
    /// The command as the agent sent it.
    pub command: String,
    /// One line: "find `*.py` files, search for `TODO`, first 5 lines".
    pub summary: String,
    /// The flow as an indented text tree (numbered steps, conditions, pipes).
    pub tree: String,
    /// Number of commands in the flow.
    pub step_count: usize,
    /// Commands shlens has an operation for (unknown ones, like `cargo test`, keep their argv).
    pub described_steps: usize,
    /// False while the command is incomplete (still streaming) or has unparsed parts.
    pub complete: bool,
    /// Files and folders read / written / deleted, resolved against the cwd when given.
    pub files_read: Vec<String>,
    pub files_written: Vec<String>,
    pub files_deleted: Vec<String>,
}

impl ShellExplanation {
    /// Whether the explanation says more than the command itself: a single unknown command
    /// (`cargo test`) summarises as its own words, which is no news next to the command.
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
        serde_json::Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        serde_json::Value::Array(items) => {
            let argv: Vec<&str> = items.iter().filter_map(|v| v.as_str()).collect();
            argv_to_command(&argv)
        }
        _ => None,
    }
}

/// `["bash", "-lc", "script"]` → `script`; any other argv → its words, quoted where needed.
fn argv_to_command(argv: &[&str]) -> Option<String> {
    if argv.is_empty() {
        return None;
    }
    if argv.len() == 3 {
        let shell = argv[0].rsplit('/').next().unwrap_or(argv[0]);
        if matches!(shell, "sh" | "bash" | "zsh" | "dash")
            && matches!(argv[1], "-c" | "-lc" | "-ic" | "-lic")
        {
            return Some(argv[2].to_string());
        }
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
        step_count: steps.len(),
        described_steps: steps.iter().filter(|step| step.op.is_some()).count(),
        complete: flow.complete,
        files_read: files.read,
        files_written: files.written,
        files_deleted: files.deleted,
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
        assert!(!explain("cargo test -p agentpool-core", None).is_informative());
        assert!(!explain("echo 'unterminated", None).complete);
    }
}
