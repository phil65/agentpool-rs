//! The `scripts` tool and where the server looks for saved programs.
use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result, bail, ensure};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use script_engine::saved::{self, File, Program, inspect, read, required};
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
         Only user programs with `on: [\"prompt\"]` run automatically before each `ask_agent`, in name order. \
         For `run_script`, files in .agents/scripts in `cwd` win over the user's scripts. \
         Read a program before running it in an unfamiliar repo.",
        schema_for_type::<List>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true))
}

fn check_triggers(program: &Program) -> Result<()> {
    for name in &program.on {
        ensure!(
            name == "prompt",
            "Unknown `meta.on` trigger `{name}`. Use `prompt`."
        );
    }
    Ok(())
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

// Resolve from directory entries only. A caller's name never becomes a path.
fn files(user: PathBuf, cwd: Option<PathBuf>) -> Result<BTreeMap<String, File<'static>>> {
    let mut folders = vec![("user", user)];
    if let Some(cwd) = cwd {
        ensure!(cwd.is_absolute(), "Give an absolute path for `cwd`.");
        folders.push(("repo", cwd.join(".agents/scripts")));
    }
    saved::files(folders)
}

pub(crate) async fn list(user: PathBuf, cwd: Option<PathBuf>, request: List) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let mut programs = Vec::new();
        for (name, file) in files(user, request.cwd.or(cwd))? {
            let mut item = json!({"name":name,"folder":file.folder,"path":file.path});
            match inspect(&file.path) {
                Ok(program) => {
                    item["on"] = json!(program.on);
                    if let Err(error) = check_triggers(&program) {
                        item["error"] = json!(error.to_string());
                    } else if file.folder == "repo" && !program.on.is_empty() {
                        item["note"] =
                            json!("Repository programs do not run automatically on prompts.");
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
        Ok(json!({"scripts":programs}).to_string())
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
