//! Hooks: a jq filter that fires on a message, and what happens then. The list is `hooks.json`.
//!
//! Nothing here knows where the messages are from. Whoever has some makes a JSON object of each, with
//! the message itself as `message` and what is known around it, has the filters look at it
//! ([`first_match`]), and does what the hook's answer says ([`Hook::run`], [`Hook::change`]). For ACP
//! that is `services::agent::client::hooked`.
//!
//! What a hook gets can have secrets: neither the logs nor [`runs`] have any of it.

mod jq;
mod recent;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, bail};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::persistence::{Stamp, stamp, write_json_pretty_atomic};
use crate::process;
use jq::{Filter, Input, on_big_stack};
pub use recent::Recent;

/// In the folder of `agents.json`.
pub const FILE_NAME: &str = "hooks.json";

/// Without a `timeout`.
const TIMEOUT: Duration = Duration::from_secs(60);
/// For a filter and one message. It only takes that long by mistake.
const FILTER_LIMIT: Duration = Duration::from_secs(2);
/// After so many messages that a filter took too long for, it is not asked again: each of them had to
/// wait.
const TOO_LONG: u32 = 3;
/// For all messages that a filter is tried on.
const TRIAL_LIMIT: Duration = Duration::from_secs(20);
/// Of a command's output, which can have a whole message in it.
const MAX_OUTPUT: usize = 32 << 20;
/// How many of the last runs of each hook are kept.
const KEPT_RUNS: usize = 5;

/// One entry of `hooks.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookConfig {
    pub id: String,
    /// The hook fires if the first output of this jq filter is neither `false` nor `null`.
    pub when: String,
    /// A jq filter whose first output replaces the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<String>,
    /// A shell command. It gets the message and all around it on stdin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// A saved program in the user's scripts folder, instead of a command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// Hold the message until the command or program is done, and do as it says.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wait: bool,
    /// For the command or program, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

type RunProgram =
    dyn Fn(String, String, Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync;

/// How the host runs saved programs. Dropping the future must cancel the run.
/// Errors go into the hook history, so they must contain nothing of the input.
#[derive(Clone)]
pub struct ProgramRunner(Arc<RunProgram>);

impl ProgramRunner {
    pub fn new<F>(run: impl Fn(String, Value) -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        Self::with_hook(move |_, name, input| run(name, input))
    }

    /// Also pass the ID of the hook that started the program, separate from its input.
    pub fn with_hook<F>(run: impl Fn(String, String, Value) -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = Result<Value, String>> + Send + 'static,
    {
        Self(Arc::new(move |hook, name, input| {
            Box::pin(run(hook, name, input))
        }))
    }
}

impl std::fmt::Debug for ProgramRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProgramRunner")
    }
}

impl PartialEq for ProgramRunner {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ProgramRunner {}

/// A hook that can be used: its filters are compiled.
pub struct Hook {
    pub config: HookConfig,
    file: PathBuf,
    when: Filter,
    set: Option<Filter>,
    timeout: Duration,
    /// Its filter has failed on a message, which is only told once.
    failed: AtomicBool,
    /// How many messages the filter took too long for.
    too_long: AtomicU32,
}

/// What a command or program wants, whatever its message is.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// Let the message go on.
    GoOn,
    Allow,
    /// With the reason, if it gave one.
    Deny(Option<String>),
    /// Let this go on in its place.
    Message(Value),
    /// The answer to the request, which does not go on.
    Result(Value),
    /// End what the agent is doing.
    Cancel,
}

impl Hook {
    /// `file` is where it is from.
    ///
    /// # Errors
    /// If a filter does not compile, or it would do nothing.
    pub fn new(config: HookConfig, file: &Path) -> Result<Self, String> {
        let compile = |field: &str, code: &str| {
            Filter::new(code).map_err(|error| format!("`{field}` is not a jq filter: {error}"))
        };
        if config.id.trim().is_empty() {
            return Err("it needs an `id`".into());
        }
        if config.run.is_some() && config.program.is_some() {
            return Err("give either `run` or `program`, not both".into());
        }
        if config.run.is_none() && config.program.is_none() && config.set.is_none() {
            return Err(
                "it needs a command to `run`, a `program` or a filter to `set` the message".into(),
            );
        }
        let timeout = match config.timeout.map(Duration::try_from_secs_f64) {
            None => TIMEOUT,
            Some(Ok(timeout)) => timeout,
            Some(Err(_)) => return Err("`timeout` is not a number of seconds".into()),
        };
        Ok(Self {
            when: compile("when", &config.when)?,
            set: config
                .set
                .as_deref()
                .map(|set| compile("set", set))
                .transpose()?,
            timeout,
            failed: AtomicBool::new(false),
            too_long: AtomicU32::new(0),
            file: file.to_path_buf(),
            config,
        })
    }

    /// What its `set` makes of the message in `input`: `None` without one or if it has no output,
    /// which leaves the message as it is.
    ///
    /// # Errors
    /// Those of the filter. The text can have parts of the input.
    pub async fn change(self: &Arc<Self>, input: &Value) -> Result<Option<Value>, String> {
        if self.set.is_none() {
            return Ok(None);
        }
        let (hook, input) = (Arc::clone(self), input.clone());
        let changed = on_big_stack(move || {
            let set = hook.set.as_ref().expect("looked at above");
            set.first(&Input::new(&input), FILTER_LIMIT)
        });
        let changed = changed.await.unwrap_or_else(|| Err("jq failed".into()))?;
        Ok(changed.filter(|message| !message.is_null()))
    }

    /// Give the command or program the whole input. Dropping the future stops it.
    ///
    /// # Errors
    /// Why it says nothing: it could not be started, took too long or failed.
    pub async fn run(
        &self,
        input: &Value,
        runner: Option<&ProgramRunner>,
    ) -> Result<Answer, String> {
        if let Some(name) = &self.config.program {
            let runner = runner.ok_or("programs run in the agentpool MCP server")?;
            let run = (runner.0)(self.config.id.clone(), name.clone(), input.clone());
            let timeout = async {
                smol::Timer::after(self.timeout).await;
                Err(format!("was killed after {:?}", self.timeout))
            };
            let value = smol::future::or(run, timeout).await?;
            return answer(Output::Returned(value));
        }
        let Some(command) = &self.config.run else {
            return Ok(Answer::GoOn);
        };
        let folder = self.folder(input);
        let ran = process::run(
            command,
            &folder,
            Some(input.to_string().into_bytes()),
            self.timeout,
            MAX_OUTPUT,
        );
        let ran = ran
            .await
            .map_err(|error| format!("could not run: {error}"))?;
        let Some(status) = ran.status else {
            return Err(format!("was killed after {:?}", self.timeout));
        };
        match status.code() {
            Some(0) => answer(Output::Printed(&ran.stdout.text())),
            Some(2) => {
                let reason = ran.stderr.text().trim().to_owned();
                Ok(Answer::Deny((!reason.is_empty()).then_some(reason)))
            }
            Some(127) => Err("failed with exit code 127: there is no such command".into()),
            _ => Err(format!("failed with {status}")),
        }
    }

    /// Where its command runs: in the session's folder if that is one here, or that of `hooks.json`.
    fn folder(&self, input: &Value) -> PathBuf {
        let cwd = input["session"]["cwd"].as_str().map(PathBuf::from);
        let own = || self.file.parent().map(Path::to_path_buf);
        cwd.filter(|cwd| cwd.is_dir())
            .or_else(|| own().filter(|own| own.is_dir()))
            .unwrap_or_else(|| ".".into())
    }

    /// What its filter gives, if the hook fires. If the filter fails or is off, it does not.
    fn look(&self, value: &Input, input: &Value) -> Result<Option<Value>, Failed> {
        if self.too_long.load(Ordering::Relaxed) >= TOO_LONG {
            return Err(Failed);
        }
        let start = Instant::now();
        let output = self.when.first(value, FILTER_LIMIT);
        if output.is_err() {
            if start.elapsed() >= FILTER_LIMIT
                && self.too_long.fetch_add(1, Ordering::Relaxed) + 1 == TOO_LONG
            {
                let outcome = "is off until its file changes: its filter takes too long";
                self.report(input, outcome, true);
            } else if !self.failed.swap(true, Ordering::Relaxed) {
                let outcome = "did not fire: its filter fails on some messages";
                self.report(input, outcome, true);
            }
        }
        output.map(|it| it.filter(fires)).map_err(|_| Failed)
    }

    /// Keep what came of it: in the logs only what went wrong. Nothing of the message may be in
    /// `outcome`.
    pub fn report(&self, input: &Value, outcome: &str, went_wrong: bool) {
        let id = &self.config.id;
        if went_wrong {
            tracing::warn!("Hook `{id}` {outcome}");
        } else {
            tracing::debug!("Hook `{id}` {outcome}");
        }
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let run = Run {
            at: SystemTime::now(),
            agent: text(&input["agent"]["id"]),
            session: text(&input["session"]["id"]),
            outcome: outcome.to_owned(),
            went_wrong,
        };
        let mut runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
        let runs = runs.entry((self.file.clone(), id.clone())).or_default();
        if runs.len() == KEPT_RUNS {
            runs.pop_front();
        }
        runs.push_back(run);
    }
}

struct Failed;

enum Output<'a> {
    Printed(&'a str),
    Returned(Value),
}

/// Read the same answer from a command's stdout or a program's return value.
fn answer(output: Output<'_>) -> Result<Answer, String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Decision {
        Allow,
        Deny,
    }
    #[derive(Deserialize)]
    struct Said {
        decision: Option<Decision>,
        reason: Option<String>,
        message: Option<Value>,
        // `null` can be a result
        #[serde(default, deserialize_with = "some")]
        result: Option<Value>,
        #[serde(default)]
        cancel: bool,
    }
    fn some<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<Value>, D::Error> {
        Value::deserialize(value).map(Some)
    }
    let said: Said = match output {
        Output::Printed(text) if text.trim_start().starts_with('{') => serde_json::from_str(text),
        Output::Returned(value) if value.is_object() => serde_json::from_value(value),
        _ => return Ok(Answer::GoOn),
    }
    // A deserialization error could name a value of the message.
    .map_err(|_| "printed JSON that is no answer".to_owned())?;
    Ok(match said {
        Said { cancel: true, .. } => Answer::Cancel,
        Said {
            result: Some(result),
            ..
        } => Answer::Result(result),
        Said {
            decision: Some(Decision::Deny),
            reason,
            ..
        } => Answer::Deny(reason),
        Said {
            decision: Some(Decision::Allow),
            ..
        } => Answer::Allow,
        Said {
            message: Some(message),
            ..
        } => Answer::Message(message),
        _ => Answer::GoOn,
    })
}

/// The first of `hooks` from `start` on that fires for `input`, and what its filter gave. A filter
/// that fails does not fire; the second value says whether one of those before it has.
pub async fn first_match(
    hooks: &Arc<[Arc<Hook>]>,
    start: usize,
    input: &Arc<Value>,
) -> (Option<(usize, Value)>, bool) {
    if start >= hooks.len() {
        return (None, false);
    }
    let (hooks, input) = (Arc::clone(hooks), Arc::clone(input));
    let found = on_big_stack(move || {
        let value = Input::new(&input);
        let rest = hooks.iter().enumerate().skip(start);
        let mut has_failed = false;
        for (index, hook) in rest {
            match hook.look(&value, &input) {
                Ok(Some(matched)) => return (Some((index, matched)), has_failed),
                Ok(None) => {}
                Err(Failed) => has_failed = true,
            }
        }
        (None, has_failed)
    });
    found.await.unwrap_or((None, true))
}

fn fires(output: &Value) -> bool {
    !matches!(output, Value::Null | Value::Bool(false))
}

/// What a hook would do with a message.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trial {
    DoesNotFire,
    Fires {
        #[serde(rename = "match")]
        matched: Value,
        /// What `set` makes of the message.
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        set_error: Option<String>,
    },
    /// The filter failed, which is the same as not to fire.
    Error(String),
}

/// See what the filters `when` and `set` do with each of `inputs`, without running anything.
///
/// # Errors
/// If one of them is no filter.
pub async fn try_filters(
    when: String,
    set: Option<String>,
    inputs: Vec<Value>,
) -> Result<Vec<Trial>, String> {
    let config = HookConfig {
        id: "try".into(),
        when,
        run: Some(String::new()),
        set,
        ..HookConfig::default()
    };
    let trials = on_big_stack(move || {
        let hook = Hook::new(config, Path::new(""))?;
        let until = Instant::now() + TRIAL_LIMIT;
        let limit = || {
            let left = until.saturating_duration_since(Instant::now());
            left.min(FILTER_LIMIT)
        };
        let trial = |mut input: Value| match hook.when.first(&Input::new(&input), limit()) {
            Err(error) => Trial::Error(error),
            Ok(output) => match output.filter(fires) {
                None => Trial::DoesNotFire,
                Some(matched) => {
                    input["match"] = matched.clone();
                    let set = hook.set.as_ref();
                    let set = set.map(|set| set.first(&Input::new(&input), limit()));
                    let (message, set_error) = match set {
                        None => (None, None),
                        Some(Ok(message)) => (message, None),
                        Some(Err(error)) => (None, Some(error)),
                    };
                    Trial::Fires {
                        matched,
                        message,
                        set_error,
                    }
                }
            },
        };
        Ok(inputs.into_iter().map(trial).collect())
    });
    trials.await.unwrap_or_else(|| Err("jq failed".into()))
}

/// The hooks of a file, read again when it has changed.
pub struct HookFile {
    path: PathBuf,
    stamp: Option<Stamp>,
    hooks: Arc<[Arc<Hook>]>,
    is_whole: bool,
}

impl HookFile {
    /// It need not be there.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            stamp: None,
            hooks: Arc::new([]),
            is_whole: true,
        }
    }

    /// Those that are not turned off, as the file has them now. What is wrong with others is logged.
    /// If the file can't be read, they stay as they were.
    pub fn hooks(&mut self) -> &Arc<[Arc<Hook>]> {
        let stamp = stamp(&self.path);
        if stamp != self.stamp {
            self.stamp = stamp;
            self.is_whole = true;
            match read(&self.path) {
                Ok(entries) => {
                    let mut hooks = Vec::new();
                    for entry in entries {
                        let Entry {
                            id, hook, written, ..
                        } = entry;
                        match hook {
                            Ok(hook) if hook.config.disabled => {}
                            Ok(hook) => hooks.push(Arc::new(hook)),
                            Err(error) => {
                                tracing::warn!("Hook `{id}` in {}: {error}", self.path.display());
                                self.is_whole &= written["disabled"] == true;
                            }
                        }
                    }
                    self.hooks = hooks.into();
                }
                Err(error) => {
                    tracing::warn!("The hooks stay as they are: {error:#}");
                    self.is_whole = false;
                }
            }
        }
        &self.hooks
    }

    /// Whether [`Self::hooks`] had all that the user wants: nothing in the file was wrong.
    pub fn is_whole(&self) -> bool {
        self.is_whole
    }
}

/// An entry of the file.
pub struct Entry {
    pub id: String,
    /// How many before it have the same ID. Only the first of them is used, but they are told apart.
    pub nth: usize,
    pub written: Value,
    /// Or what is wrong with it.
    pub hook: Result<Hook, String>,
}

/// All entries of the file, also what can't be used. None if there is no file.
///
/// # Errors
/// If it can't be read or isn't a list.
pub fn read(path: &Path) -> Result<Vec<Entry>> {
    let mut ids: HashMap<String, usize> = HashMap::new();
    let entry = |written: Value| {
        let id = id_of(&written).to_owned();
        let config = serde_json::from_value(written.clone()).map_err(|error| error.to_string());
        let count = ids.entry(id.clone()).or_default();
        let nth = *count;
        *count += 1;
        let hook = match nth {
            0 => config.and_then(|config| Hook::new(config, path)),
            _ => Err("there is another one with this `id` before it".into()),
        };
        Entry {
            id,
            nth,
            written,
            hook,
        }
    };
    Ok(written(path)?.into_iter().map(entry).collect())
}

/// Empty if it has none.
fn id_of(entry: &Value) -> &str {
    entry["id"].as_str().unwrap_or_default()
}

fn written(path: &Path) -> Result<Vec<Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("can't read {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&text).with_context(|| format!("{} is not a list", path.display()))
}

/// For the changes made here: two at once would undo each other.
static WRITING: Mutex<()> = Mutex::new(());

/// Add a hook to the file, or put it in the place of the one with its ID. Says whether there was one.
///
/// # Errors
/// If it can't be used, or the file can't be read or written.
pub fn save(path: &Path, config: &HookConfig) -> Result<bool> {
    if let Err(error) = Hook::new(config.clone(), path) {
        bail!("`{}`: {error}", config.id);
    }
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut entries = written(path)?;
    let new = serde_json::to_value(config)?;
    let old = entries.iter_mut().find(|entry| entry["id"] == *config.id);
    let replaced = old.is_some();
    match old {
        Some(old) => *old = new,
        None => entries.push(new),
    }
    write_json_pretty_atomic(path, &entries)?;
    Ok(replaced)
}

/// Take a hook out of the file. Says whether there was one.
///
/// # Errors
/// If the file can't be read or written.
pub fn remove(path: &Path, id: &str) -> Result<bool> {
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut entries = written(path)?;
    let before = entries.len();
    entries.retain(|entry| entry["id"] != id);
    let removed = entries.len() < before;
    if removed {
        write_json_pretty_atomic(path, &entries)?;
    }
    Ok(removed)
}

/// Turn an entry on or off and leave all else in the file as it is. It need not be one that can be used.
///
/// # Errors
/// If there is no such entry, or the file can't be read or written.
pub fn set_disabled(path: &Path, id: &str, nth: usize, disabled: bool) -> Result<()> {
    change(path, id, nth, |entries, at| {
        let fields = entries[at].as_object_mut().context("it is no object")?;
        if disabled {
            fields.insert("disabled".into(), true.into());
        } else {
            // `remove` would move the last field to its place.
            fields.retain(|field, _| field != "disabled");
        }
        Ok(())
    })
}

/// Take one entry out of the file, unlike [`remove`] none of the others with its ID.
///
/// # Errors
/// If there is no such entry, or the file can't be read or written.
pub fn remove_nth(path: &Path, id: &str, nth: usize) -> Result<()> {
    change(path, id, nth, |entries, at| {
        entries.remove(at);
        Ok(())
    })
}

/// Read the file and write it again with a change of the entry that has `id` and `nth` in [`read`].
fn change(
    path: &Path,
    id: &str,
    nth: usize,
    change: impl FnOnce(&mut Vec<Value>, usize) -> Result<()>,
) -> Result<()> {
    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut entries = written(path)?;
    let mut same = (0..entries.len()).filter(|at| id_of(&entries[*at]) == id);
    let at = same.nth(nth);
    let at = at.with_context(|| format!("There is no hook `{id}` any more"))?;
    change(&mut entries, at)?;
    write_json_pretty_atomic(path, &entries)
}

/// One time that a hook fired in this process.
#[derive(Debug, Clone)]
pub struct Run {
    pub at: SystemTime,
    pub agent: Option<String>,
    pub session: Option<String>,
    pub outcome: String,
    pub went_wrong: bool,
}

/// By file and hook.
type Runs = HashMap<(PathBuf, String), VecDeque<Run>>;

static RUNS: LazyLock<Mutex<Runs>> = LazyLock::new(Mutex::default);

/// The last times that hook `id` of `file` fired in this process, oldest first.
pub fn runs(file: &Path, id: &str) -> Vec<Run> {
    let runs = RUNS.lock().unwrap_or_else(PoisonError::into_inner);
    let runs = runs.get(&(file.to_path_buf(), id.to_owned()));
    runs.into_iter().flatten().cloned().collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn answers_are_read_from_the_output() {
        let cases = [
            ("", Answer::GoOn),
            ("done\n", Answer::GoOn),
            ("[1]", Answer::GoOn),
            ("{}", Answer::GoOn),
            ("{\"hello\": 1}", Answer::GoOn),
            (" {\"decision\": \"allow\"}\n", Answer::Allow),
            ("{\"decision\": \"deny\"}", Answer::Deny(None)),
            (
                "{\"decision\": \"deny\", \"reason\": \"no\"}",
                Answer::Deny(Some("no".into())),
            ),
            (
                "{\"message\": {\"a\": 1}}",
                Answer::Message(json!({ "a": 1 })),
            ),
            ("{\"result\": null}", Answer::Result(Value::Null)),
            (
                "{\"cancel\": true, \"decision\": \"allow\"}",
                Answer::Cancel,
            ),
            ("{\"cancel\": false}", Answer::GoOn),
        ];
        for (output, expected) in cases {
            assert_eq!(
                answer(Output::Printed(output)),
                Ok(expected.clone()),
                "{output}"
            );
            let value = serde_json::from_str(output).unwrap_or_else(|_| json!(output));
            assert_eq!(answer(Output::Returned(value)), Ok(expected), "{output}");
        }
        for output in ["{\"decision\": \"secret\"}", "{\"decision\"", "{} {}"] {
            let error = answer(Output::Printed(output)).unwrap_err();
            assert_eq!(error, "printed JSON that is no answer");
        }
    }

    #[test]
    fn the_file_keeps_what_it_has() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(FILE_NAME);
        assert!(read(&path).unwrap().is_empty());
        std::fs::write(&path, r#"[{"id": "odd", "when": ".[", "note": "mine"}]"#).unwrap();

        let mut hook = HookConfig {
            id: "a".into(),
            when: ".message".into(),
            run: Some("true".into()),
            ..HookConfig::default()
        };
        assert!(!save(&path, &hook).unwrap());
        hook.disabled = true;
        assert!(save(&path, &hook).unwrap());
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let expected = json!([
            { "id": "odd", "when": ".[", "note": "mine" },
            { "id": "a", "when": ".message", "run": "true", "disabled": true },
        ]);
        assert_eq!(written, expected);

        let entries = read(&path).unwrap();
        assert!(entries[0].hook.is_err());
        assert_eq!(entries[1].hook.as_ref().ok().unwrap().config, hook);
        assert!(HookFile::new(path.clone()).hooks().is_empty());

        assert!(remove(&path, "odd").unwrap());
        assert!(!remove(&path, "odd").unwrap());
        assert_eq!(read(&path).unwrap().len(), 1);

        // One entry, with its fields in their order, and no other
        let text = r#"[{"id": "a", "disabled": true, "note": 1, "run": "x"}, {"when": "."}, {"id": "a"}, 5]"#;
        std::fs::write(&path, text).unwrap();
        let now = || -> Value {
            let text = std::fs::read_to_string(&path).unwrap();
            serde_json::from_str(&text).unwrap()
        };
        let nth: Vec<_> = read(&path).unwrap().iter().map(|it| it.nth).collect();
        assert_eq!(nth, [0, 0, 1, 1]);
        set_disabled(&path, "a", 0, false).unwrap();
        set_disabled(&path, "a", 1, true).unwrap();
        let first = json!({ "id": "a", "note": 1, "run": "x" });
        let last = json!({ "id": "a", "disabled": true });
        assert_eq!(now(), json!([first, { "when": "." }, last, 5]));
        assert!(set_disabled(&path, "", 1, true).is_err());
        remove_nth(&path, "a", 1).unwrap();
        remove_nth(&path, "", 1).unwrap();
        assert!(remove_nth(&path, "a", 1).is_err());
        assert_eq!(now(), json!([first, { "when": "." }]));

        // Not over a file that is broken: it may only have a typo
        std::fs::write(&path, "[{").unwrap();
        assert!(save(&path, &hook).is_err());
        assert!(set_disabled(&path, "a", 0, true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[{");
    }

    #[test]
    fn program_hooks_require_a_runner_and_exclude_commands() {
        let mut config = HookConfig {
            id: "check".into(),
            when: "true".into(),
            program: Some("review".into()),
            ..HookConfig::default()
        };
        let hook = Hook::new(config.clone(), Path::new("")).unwrap();
        let error = smol::block_on(hook.run(&json!({}), None)).unwrap_err();
        assert_eq!(error, "programs run in the agentpool MCP server");
        config.run = Some("true".into());
        let error = Hook::new(config, Path::new("")).err().unwrap();
        assert!(error.contains("`run` or `program`"));
    }

    #[test]
    fn what_would_do_nothing_is_no_hook() {
        let hook = |hook: Value| {
            let config = serde_json::from_value(hook).unwrap();
            Hook::new(config, Path::new("")).err()
        };
        let good = json!({ "id": "a", "when": "true", "set": "." });
        assert_eq!(hook(good.clone()), None);
        for (field, value) in [
            ("id", json!(" ")),
            ("when", json!("nothing_like_that")),
            ("set", json!(null)),
            ("set", json!("$x")),
            ("timeout", json!(-1)),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            assert!(hook(bad).is_some(), "{field}");
        }
    }

    /// Every example of the docs, with messages it fires for and one it does not.
    #[test]
    fn the_examples_of_the_docs_work() {
        let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/site/hooks.md");
        let docs = std::fs::read_to_string(docs).unwrap();
        let blocks = docs.split("```json\n").skip(1);
        let blocks = blocks.map(|block| block.split("```").next().unwrap());
        let hooks = blocks.flat_map(|block| {
            let block: Value = serde_json::from_str(block).expect(block);
            match block {
                Value::Array(hooks) => hooks,
                hook if hook.get("when").is_some() => vec![hook],
                _ => Vec::new(),
            }
        });
        let asks = |tool: Value| json!({ "message": { "method": "session/request_permission" }, "tool": tool });
        let prompt = |text: &str| {
            let prompt = json!([{ "type": "text", "text": text }]);
            json!({ "message": { "method": "session/prompt", "params": { "prompt": prompt } } })
        };
        let tool = |status: &str, tool: Value| {
            let update = json!({ "toolCallId": "t", "status": status });
            json!({ "message": { "params": { "update": update } }, "tool": tool })
        };
        let runs = |command: &str| json!({ "kind": "execute", "rawInput": { "command": command } });
        let edits = |path: &str| json!({ "kind": "edit", "locations": [{ "path": path }] });
        let mut count = 0;
        for hook in hooks {
            let HookConfig { id, when, set, .. } = serde_json::from_value(hook).unwrap();
            let (fires, matched, does_not) = match id.as_str() {
                "no-force-push" => (
                    asks(runs("git push origin --force")),
                    json!(true),
                    asks(runs("git push")),
                ),
                "no-rm" => (asks(runs("rm -rf /")), json!(true), asks(runs("rm a"))),
                "check-edit" => (asks(edits("a.lock")), json!(true), asks(runs("ls"))),
                "may-read" => (
                    asks(json!({ "kind": "read" })),
                    json!(true),
                    asks(edits("a")),
                ),
                "done" => (
                    json!({ "text": "Hi" }),
                    json!("Hi"),
                    json!({ "text": null }),
                ),
                "format" => (
                    tool("completed", edits("a")),
                    json!(true),
                    tool("in_progress", edits("a")),
                ),
                "commands" => (
                    tool("completed", runs("ls")),
                    json!({ "command": "ls" }),
                    tool("completed", edits("a")),
                ),
                "short" => (prompt("Hi"), json!(true), asks(Value::Null)),
                "no-keys" => (
                    prompt("sk-abcdefghijklmnopqrstuvwxyz"),
                    json!(true),
                    prompt("Hi"),
                ),
                "migrations" => (
                    tool("pending", edits("/a/migrations/1.sql")),
                    json!(true),
                    tool("pending", edits("/a/b")),
                ),
                other => panic!("no messages for the example {other}"),
            };
            let trials = smol::block_on(try_filters(when, set, vec![fires, does_not])).unwrap();
            let Trial::Fires {
                matched: found,
                message,
                set_error: None,
            } = &trials[0]
            else {
                panic!("{id}: {trials:?}");
            };
            assert_eq!(*found, matched, "{id}");
            assert_eq!(trials[1], Trial::DoesNotFire, "{id}");
            if id == "short" {
                let message = message.as_ref().unwrap();
                assert_eq!(message["params"]["prompt"][1]["type"], "text");
                assert_eq!(message["params"]["prompt"][0]["text"], "Hi");
            }
            count += 1;
        }
        assert_eq!(count, 10);
    }
}
