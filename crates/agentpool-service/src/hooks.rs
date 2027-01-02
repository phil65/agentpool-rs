//! The tools for the user's hooks (`agentpool_core::hooks`).

use std::path::Path;
use std::time::SystemTime;

use agentpool_core::hooks::{self, HookConfig, Recent, Run, Trial, try_filters};
use anyhow::{Result, anyhow, bail};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use rmcp::schemars;
use serde::Deserialize;
use serde_json::{Value, json};

pub const HOOKS: &str = "hooks";
pub const SET_HOOK: &str = "set_hook";
pub const TRY_HOOK: &str = "try_hook";

/// So many messages are shown if the caller does not say.
const SHOWN: usize = 5;
/// No more messages are shown once there are so many bytes of them: one can be a whole file.
const SHOWN_BYTES: usize = 40_000;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct List {}

/// As in `hooks.json`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewHook {
    /// A name for it. A hook with the same `id` is replaced.
    id: String,
    /// jq filter on the input described above. The hook fires if the first output is neither
    /// `false` nor `null`. That output is `.match` for `set`, `run` and `program`.
    when: String,
    /// jq filter on the same input whose first output takes the place of `.message`, e.g.
    /// ".message | .params.prompt += [{type: \"text\", text: \"Answer briefly.\"}]".
    set: Option<String>,
    /// Shell command. It gets the input as JSON on stdin and runs in the session's folder.
    run: Option<String>,
    /// Name of a saved program in the user's scripts folder. Mutually exclusive with `run`.
    program: Option<String>,
    /// Hold the message until the command or program ends and follow its answer.
    /// Without this the message goes on at once and only `cancel` counts.
    #[serde(default)]
    wait: bool,
    /// Seconds before the command or program is stopped. Defaults to 60.
    timeout: Option<f64>,
    /// Keep it, but turned off.
    #[serde(default)]
    disabled: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Set {
    /// To add or replace.
    hook: Option<NewHook>,
    /// Instead: the `id` of a hook to remove.
    remove: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Try {
    /// As in a hook. "." fires for every message and shows the whole input.
    when: String,
    /// As in a hook: shows what it makes of the message.
    set: Option<String>,
    /// Show which saved program would run for each match, without running it.
    program: Option<String>,
    /// The input to try it on. What is left out is null.
    input: Option<Value>,
    /// Instead of `input`: the last messages of this agent (ID or name) since this server runs.
    pub agent: Option<String>,
    /// With `agent`: only those of this session.
    session: Option<String>,
    /// With `agent`: show so many of the messages it fires for, the last ones. 5 without.
    limit: Option<usize>,
}

pub fn tools() -> [Tool; 3] {
    let list = Tool::new(
        HOOKS,
        "The user's hooks on the messages between client and agents: what they are, what is wrong \
         with them, and what came of the last times they fired in this server. \
         Each hook can name a saved `program` or a shell command to `run`.",
        schema_for_type::<List>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true));
    let set = Tool::new(
        SET_HOOK,
        "Add, replace or remove a hook: a jq filter that sees every ACP v2 message between client \
         and agents, in both directions, and what happens when it fires. It is saved for the user \
         and counts from the next message on, for all agents, here and in the agentpool-rs app.\n\n\
         The filter's input: {\"from\": \"client\" | \"agent\", \"agent\": {id, name}, \"session\": \
         {id, cwd} | null, \"message\": the JSON-RPC message, \"request\": for a response, the \
         request it answers, \"tool\": for anything about a tool call, the whole call as known so \
         far, \"text\": when a turn ends, the agent's whole answer, else null}.\n\n\
         In the MCP server only, `program` runs a saved program from the user's scripts folder \
         with the whole input as `args` and reads its return value like the JSON of `run`.\n\n\
         With `wait`, the command answers with its exit code (0: go on, 2: deny, stderr is the \
         reason) or JSON on stdout: {\"decision\": \"allow\" | \"deny\", \"reason\"}, {\"message\": \
         the one to pass on instead}, {\"result\": the answer to a request}, {\"cancel\": true} to \
         end the turn.\n\n\
         Tool calls of an agent can only be stopped if it asks for permission \
         (`session/request_permission`). `try_hook` shows what a filter does. Examples: \
         https://phil65.github.io/agentpool-rs/hooks/",
        schema_for_type::<Set>(),
    )
    .with_annotations(
        ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(true),
    );
    let try_it = Tool::new(
        TRY_HOOK,
        "See what the filters of a hook do, on an `input` given here or on the last messages of an \
         `agent`. Keyring values are masked before the trial. Shows which `program` would run on each match. \
         Runs no program or command and changes nothing.",
        schema_for_type::<Try>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true));
    [list, set, try_it]
}

/// Those of `file`, with what is wrong and how they went.
pub fn list(file: &Path) -> Result<String> {
    let entries = hooks::read(file)?.into_iter().map(|entry| {
        let mut about = json!({ "hook": entry.written });
        if let Err(error) = entry.hook {
            about["not_used"] = json!(error);
        }
        let runs = hooks::runs(file, &entry.id);
        if !runs.is_empty() {
            about["last_runs"] = runs.iter().map(describe_run).collect();
        }
        about
    });
    let entries: Vec<Value> = entries.collect();
    Ok(json!({ "file": file, "hooks": entries }).to_string())
}

fn describe_run(run: &Run) -> Value {
    let ago = SystemTime::now().duration_since(run.at).unwrap_or_default();
    let mut about = json!({ "seconds_ago": ago.as_secs(), "outcome": run.outcome });
    if let Some(agent) = &run.agent {
        about["agent"] = json!(agent);
    }
    if let Some(session) = &run.session {
        about["session"] = json!(session);
    }
    about
}

pub fn set(file: &Path, request: Set) -> Result<String> {
    match (request.hook, request.remove) {
        (Some(hook), None) => {
            let NewHook {
                id,
                when,
                set,
                run,
                program,
                wait,
                timeout,
                disabled,
            } = hook;
            let config = HookConfig {
                id,
                when,
                set,
                run,
                program,
                wait,
                timeout,
                disabled,
            };
            let done = match hooks::save(file, &config)? {
                true => "Replaced",
                false => "Added",
            };
            Ok(format!("{done} the hook `{}`.", config.id))
        }
        (None, Some(id)) => {
            if !hooks::remove(file, &id)? {
                bail!("There is no hook `{id}`, see `{HOOKS}`.");
            }
            Ok(format!("Removed the hook `{id}`."))
        }
        _ => bail!("Give either a `hook` or the `id` of one to `remove`."),
    }
}

/// `recent` are the last messages of the agent asked for.
pub async fn try_hook(request: Try, recent: Option<Recent>) -> Result<String> {
    let describe = |trial: &Trial| {
        let mut shown = json!(trial);
        if let Some(program) = &request.program
            && let Some(fires) = shown.get_mut("fires")
        {
            fires["program"] = json!(program);
        }
        shown
    };
    let inputs = match (request.input, recent) {
        (Some(input), None) => {
            if request.session.is_some() || request.limit.is_some() {
                bail!("`session` and `limit` are only for the messages of an `agent`.");
            }
            let trials = try_filters(request.when, request.set, vec![whole(input)?]).await;
            let trial = trials.map_err(|error| anyhow!(error))?.pop();
            return Ok(json!(trial.as_ref().map(describe)).to_string());
        }
        (None, Some(recent)) => {
            // Run the caller's jq on a masked copy. Live hooks still get the real message.
            let mut messages = recent.messages(request.session.as_deref());
            messages.iter_mut().for_each(crate::mask::value);
            messages
        }
        _ => bail!("Give either an `input` or an `agent`, whose last messages it is tried on."),
    };
    let seen = inputs.len();
    let trials = try_filters(request.when, request.set, inputs).await;
    let trials = trials.map_err(|error| anyhow!(error))?;
    let count = |is_it: fn(&Trial) -> bool| trials.iter().filter(|it| is_it(it)).count();
    let fired = count(|trial| matches!(trial, Trial::Fires { .. }));
    let failed = count(|trial| matches!(trial, Trial::Error(_)));
    let mut result = json!({ "messages": seen, "fires_for": fired });
    if failed > 0 {
        let mut errors = trials.iter().filter_map(|trial| match trial {
            Trial::Error(error) => Some(error),
            _ => None,
        });
        result["fails_for"] = json!(failed);
        result["last_error"] = json!(errors.next_back());
    }
    let mut size = 0;
    let shown = trials
        .iter()
        .rev()
        .filter(|trial| matches!(trial, Trial::Fires { .. }));
    let shown = shown.take(request.limit.unwrap_or(SHOWN)).map(|trial| {
        // Without the word "fires" around each
        describe(trial)["fires"].take()
    });
    let mut shown: Vec<Value> = shown
        .take_while(|trial| {
            size += trial.to_string().len();
            size <= SHOWN_BYTES
        })
        .collect();
    shown.reverse();
    if shown.is_empty() && fired > 0 && request.limit != Some(0) {
        result["note"] = json!("The last one is too long to show: pick a part of it with `when`.");
    }
    if !shown.is_empty() {
        result["last"] = json!(shown);
    }
    Ok(result.to_string())
}

/// With all fields that a hook gets, so that a filter finds them.
fn whole(input: Value) -> Result<Value> {
    let Value::Object(given) = input else {
        bail!("`input` has to be an object with the `message`.");
    };
    if !given.contains_key("message") {
        bail!("`input` needs the `message`, a JSON-RPC message. The rest can be left out.");
    }
    let mut input = json!({
        "from": null, "agent": null, "session": null, "message": null, "request": null,
        "tool": null, "text": null,
    });
    for (field, value) in given {
        if input.get(&field).is_none() {
            bail!("A hook gets no `{field}`.");
        }
        input[field] = value;
    }
    Ok(input)
}
