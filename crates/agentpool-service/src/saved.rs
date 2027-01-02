//! The `scripts` tool and where the server looks for saved programs.
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::{Context as _, Result, bail, ensure};
use regex::Regex;
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use script_engine::saved::{self, File, Program, inspect, read, read_source, required};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) const LIST: &str = "scripts";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct List {
    /// Absolute folder to look in for .agents/scripts. Without it, your current folder.
    cwd: Option<PathBuf>,
}

pub(crate) fn tool() -> Tool {
    Tool::new(
        LIST,
        "List saved programs with paths, input fields, required names, options, defaults, declared results and triggers (`on`). \
         Only user programs run automatically: `on: \"prompt\"` before each `ask_agent` (in name order), and the first `on: \"queue\"` \
         (in name order) to decide which waiting prompt starts next. Also shows the active `queue` policy, any error, and the default \
         queue program source to copy. For `run_script`, files in .agents/scripts in `cwd` win over the user's scripts. \
         Read a program before running it in an unfamiliar repo.",
        schema_for_type::<List>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true))
}

fn check_triggers(program: &Program) -> Result<()> {
    let mut has_prompt = false;
    let mut has_queue = false;
    for name in &program.on {
        match name.as_str() {
            "prompt" => has_prompt = true,
            "queue" => has_queue = true,
            _ => bail!("Unknown `meta.on` trigger `{name}`. Use `prompt` or `queue`."),
        }
    }
    ensure!(
        !(has_prompt && has_queue),
        "A program cannot use both `prompt` and `queue` in `meta.on`."
    );
    Ok(())
}

/// Heuristic for a file with a syntax/parse error that was intended as a queue program.
fn looks_like_queue(name: &str, source: &str) -> bool {
    if name == "queue" {
        return true;
    }
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(r#"\bon\s*:\s*(\[\s*)?["']queue["']"#).expect("queue trigger regex")
    });
    pattern.is_match(source)
}

/// Take a snapshot before starting the ask. Read declarations only, without compiling
/// unrelated scripts or consulting the request's working directory.
pub async fn prompts(user: PathBuf) -> Result<Vec<(String, Program)>> {
    tokio::task::spawn_blocking(move || {
        let mut programs = Vec::new();
        for (name, file) in files(user, None)? {
            // Files without readable declarations have their errors in `scripts`.
            if let Ok(program) = read(&file.path)
                && program.on.iter().any(|trigger| trigger == "prompt")
            {
                check_triggers(&program).with_context(|| format!("Prompt program `{name}`"))?;
                programs.push((name, program));
            }
        }
        Ok(programs)
    })
    .await?
}

/// The active user queue program (first in name order), or `None` to use the built-in default.
/// Only reads the user's own `scripts/` folder. Errors on a broken or unreadable queue file so
/// the caller can fail open and surface the error.
pub(crate) fn queue(user: PathBuf) -> Result<Option<(String, PathBuf, String)>> {
    for (name, file) in files(user, None)? {
        let source = match std::fs::read_to_string(&file.path) {
            Ok(source) => source,
            Err(error) => {
                if name == "queue" || name.contains("queue") {
                    return Err(anyhow::Error::new(error)
                        .context(format!("Queue program `{name}` ({})", file.path.display())));
                }
                continue;
            }
        };
        match read_source(source.clone()) {
            Ok(program) => {
                if program.on.iter().any(|trigger| trigger == "queue") {
                    check_triggers(&program).with_context(|| format!("Queue program `{name}`"))?;
                    return Ok(Some((name, file.path, source)));
                }
            }
            Err(error) => {
                if looks_like_queue(&name, &source) {
                    return Err(error.context(format!("Queue program `{name}`")));
                }
            }
        }
    }
    Ok(None)
}

/// Summary of user queue programs for the `scripts` tool listing.
struct QueueSummary {
    active: Option<String>,
    ignored: Vec<String>,
    static_error: Option<String>,
}

fn inspect_user_queues(user: PathBuf) -> Result<QueueSummary> {
    let mut active: Option<String> = None;
    let mut ignored = Vec::new();
    let mut static_error = None;
    for (name, file) in files(user, None)? {
        let source = match std::fs::read_to_string(&file.path) {
            Ok(source) => source,
            Err(error) => {
                if active.is_none()
                    && static_error.is_none()
                    && (name == "queue" || name.contains("queue"))
                {
                    active = Some(name.clone());
                    static_error = Some(format!(
                        "Queue program `{name}` ({}): {error}",
                        file.path.display()
                    ));
                }
                continue;
            }
        };
        match inspect(&file.path) {
            Ok(program) if program.on.iter().any(|trigger| trigger == "queue") => {
                if let Err(error) = check_triggers(&program) {
                    if active.is_none() && static_error.is_none() {
                        active = Some(name.clone());
                        static_error = Some(format!("Queue program `{name}`: {error:#}"));
                    }
                    continue;
                }
                if active.is_none() {
                    active = Some(name);
                } else {
                    ignored.push(name);
                }
            }
            Ok(_) => {}
            Err(error) => {
                if active.is_none() && static_error.is_none() && looks_like_queue(&name, &source) {
                    active = Some(name.clone());
                    static_error = Some(format!("Queue program `{name}`: {error:#}"));
                }
            }
        }
    }
    Ok(QueueSummary {
        active,
        ignored,
        static_error,
    })
}

// Resolve from directory entries only. A caller's name never becomes a path.
fn files(user: PathBuf, cwd: Option<PathBuf>) -> Result<BTreeMap<String, File<'static>>> {
    let mut folders = vec![("user", user)];
    if let Some(cwd) = cwd {
        ensure!(cwd.is_absolute(), "Give an absolute path for `cwd`.");
        folders.push(("repo", cwd.join(".agents/scripts")));
    }
    saved::files(folders)
}

pub(crate) async fn list(
    user: PathBuf,
    cwd: Option<PathBuf>,
    request: List,
    queue_error: Option<String>,
) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let queue_summary = inspect_user_queues(user.clone());
        let (active_queue, ignored_queues, static_error) = match queue_summary {
            Ok(summary) => (summary.active, summary.ignored, summary.static_error),
            Err(error) => (None, Vec::new(), Some(format!("{error:#}"))),
        };
        let mut programs = Vec::new();
        for (name, file) in files(user, request.cwd.or(cwd))? {
            let mut item = json!({"name":name,"folder":file.folder,"path":file.path});
            match inspect(&file.path) {
                Ok(program) => {
                    item["on"] = json!(program.on);
                    if let Err(error) = check_triggers(&program) {
                        item["error"] = json!(error.to_string());
                    } else if file.folder == "repo" && !program.on.is_empty() {
                        item["note"] = json!("Repository programs do not run automatically.");
                    } else if file.folder == "user"
                        && program.on.iter().any(|trigger| trigger == "queue")
                        && let Some(active) = &active_queue
                        && active != &name
                    {
                        item["note"] = json!(format!(
                            "Ignored: queue program `{active}` takes precedence (first in name order)."
                        ));
                    }
                    item["about"] = json!(program.about);
                    if let Some(input) = program.input {
                        item["required"] = input
                            .iter()
                            .filter(|(_, field)| required(field))
                            .map(|(name, _)| json!(name))
                            .collect();
                        item["input"] = Value::Object(input);
                    }
                    item["options"] = Value::Object(program.options);
                    if let Some(gives) = program.gives {
                        item["gives"] = Value::Object(gives);
                    }
                }
                Err(error) => item["error"] = json!(format!("{error:#}")),
            }
            programs.push(item);
        }
        let mut queue = json!({
            "program": active_queue.as_deref().unwrap_or("default"),
            "default": crate::prompts::DEFAULT_QUEUE,
        });
        if !ignored_queues.is_empty() {
            queue["ignored"] = json!(ignored_queues);
        }
        let effective_error = static_error.or_else(|| {
            // Only show a runtime error if a user queue program is still present (or if default failed).
            if active_queue.is_some() {
                queue_error
            } else {
                None
            }
        });
        if let Some(error) = effective_error {
            queue["error"] = json!(error);
        }
        Ok(json!({"scripts": programs, "queue": queue}).to_string())
    })
    .await?
}

pub(crate) async fn load(
    user: PathBuf,
    cwd: Option<PathBuf>,
    name: String,
    args: Option<Value>,
) -> Result<(Program, Value, Value)> {
    tokio::task::spawn_blocking(move || {
        let program = named(user, cwd, &name)?;
        let Value::Object(args) = args.unwrap_or_else(|| json!({})) else {
            bail!("Give `args` as one object with the inputs and options from `scripts`.");
        };
        let (input, set) = program.arguments(args)?;
        Ok((program, input, set))
    })
    .await?
}

fn named(user: PathBuf, cwd: Option<PathBuf>, name: &str) -> Result<Program> {
    let files = files(user, cwd)?;
    let file = files.get(name).with_context(|| {
        format!("No saved program `{name}`. Use `scripts` to see the names in this folder.")
    })?;
    let program =
        read(&file.path).with_context(|| format!("Cannot open {}", file.path.display()))?;
    check_triggers(&program)?;
    Ok(program)
}

/// A repository cannot supply a user's hook. Its input already has its own format.
pub(crate) fn hook(user: PathBuf, name: &str) -> Result<(Program, Value)> {
    let program = named(user, None, name)?;
    let set = program.defaults()?;
    Ok((program, set))
}
