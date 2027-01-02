//! Programs in JavaScript that run on the server, prompt its agents, wait and decide. They belong to
//! the server: a client starts one or waits for one, and can be gone meanwhile.

mod folder;
pub(crate) mod trace;

use std::collections::{BTreeMap, HashSet};
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use agentpool_core::hooks::ProgramRunner;
use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{DateTime, Local, SecondsFormat};
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{CallToolResult, ContentBlock, Tool};
use rmcp::schemars;
use script_engine::{Bindings, Cancellation, Event, LOG_LINE_BYTES, Log, Outcome, Prelude, cut};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

use crate::agent::{Asker, User};
use crate::agents::Agents;
use crate::events::{self, Queue};
use crate::prompts::{Caller, start_of};
use crate::questions::Question;

pub const RUN_SCRIPT: &str = "run_script";

/// More of a result is not shown; a script can get all of it.
const SHOWN_BYTES: usize = 40_000;
/// Each `say` can wake its reader, and all of them come with the result again.
const SAID_BYTES: usize = 4_000;
const SAID_MOST: usize = 100;
const SAID_SHOWN_BYTES: usize = 16_000;
/// Ended scripts are kept for a day, unless there are too many or their results get too large.
const KEPT_TIME: Duration = Duration::from_secs(24 * 60 * 60);
const KEPT_SCRIPTS: usize = 200;
const KEPT_BYTES: usize = 64 << 20;
/// Prompt programs and their children must not evict ordinary results.
const KEPT_PROMPT_SCRIPTS: usize = 20;
const KEPT_PROMPT_BYTES: usize = 8 << 20;
/// At server shutdown, allow for rmcp's two three-second grace periods before it kills a child.
const END_LIMIT: Duration = Duration::from_secs(8);

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunScript {
    /// A saved program from `scripts`. Give just one of name, code and id.
    name: Option<String>,
    /// An inline program.
    code: Option<String>,
    /// One object with the inputs and options of a saved program, or any JSON for inline code.
    args: Option<Value>,
    /// The folder agents work in if an `ask` has no `cwd`, as an absolute path; in the program as
    /// `cwd`. Without: your own.
    cwd: Option<PathBuf>,
    /// Instead of the above: a script that is there already, from `running_prompts`. Waits for its
    /// end and returns its result, and its agents can ask your user.
    id: Option<String>,
}

impl RunScript {
    /// Whether this call starts a new script rather than joining one by `id`.
    pub fn is_new(&self) -> bool {
        self.code.is_some() || self.name.is_some()
    }
}

pub(crate) fn tool() -> Tool {
    Tool::new(
        RUN_SCRIPT,
        include_str!("run_script.md").trim_end(),
        schema_for_type::<RunScript>(),
    )
}

/// The scripts of a server, oldest first.
#[derive(Default)]
pub(crate) struct Scripts {
    kept: Mutex<Kept>,
    folders: folder::Folders,
    prelude: OnceLock<Prelude>,
}

#[derive(Default)]
struct Kept {
    scripts: Vec<Arc<Script>>,
    /// The server ends: no more are started.
    is_over: bool,
}

impl Kept {
    /// Forget the oldest results that are too old or too much.
    fn tidy(&mut self) {
        let mut ordinary = (0, 0);
        let mut prompts = (0, 0);
        // The newest ones stay.
        let mut keep: Vec<bool> = Vec::new();
        for script in self.scripts.iter().rev() {
            let state = script.lock();
            keep.push(state.end.as_ref().is_none_or(|end| {
                let ((count, bytes), max_count, max_bytes) = if script.prompt_caller.is_some() {
                    (&mut prompts, KEPT_PROMPT_SCRIPTS, KEPT_PROMPT_BYTES)
                } else {
                    (&mut ordinary, KEPT_SCRIPTS, KEPT_BYTES)
                };
                *count += 1;
                *bytes += end.bytes;
                end.at.elapsed() < KEPT_TIME && *count <= max_count && *bytes <= max_bytes
            }));
        }
        let mut keep = keep.into_iter().rev();
        self.scripts.retain(|script| {
            if keep.next().unwrap_or(true) {
                return true;
            }
            // A trace reader may still hold the Script. Release its folders now,
            // with the potentially large deletion outside the scripts lock.
            let folders = std::mem::take(&mut script.lock().folders);
            if !folders.is_empty() {
                tokio::task::spawn_blocking(move || drop(folders));
            }
            false
        });
    }
}

impl Scripts {
    fn lock(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().expect("scripts")
    }

    // Boot modules run before host globals are installed, so include this host's tool names.
    fn prelude(&self) -> Prelude {
        self.prelude
            .get_or_init(|| {
                let names: Vec<_> = crate::agents::tools(&[], &[])
                    .into_iter()
                    .map(|t| t.name)
                    .collect();
                let source =
                    include_str!("scripts.js").replace("__toolNames", &json!(names).to_string());
                Prelude::compile("agentpool", &source).expect("scripts.js")
            })
            .clone()
    }

    fn add(&self, script: &Arc<Script>) -> Result<()> {
        let mut kept = self.lock();
        if kept.is_over {
            bail!("The server is ending.");
        }
        kept.tidy();
        kept.scripts.push(Arc::clone(script));
        Ok(())
    }

    pub fn find(&self, id: &str) -> Result<Arc<Script>> {
        let mut kept = self.lock();
        kept.tidy();
        let found = kept.scripts.iter().find(|script| script.id == id.trim());
        found.cloned().with_context(|| {
            format!(
                "There is no script `{id}`, see `running_prompts`. Results are kept for a day, \
                 and not after the server has ended."
            )
        })
    }

    /// The one that a client's task has started.
    pub fn of_task(&self, task: &str) -> Option<Arc<Script>> {
        let kept = self.lock();
        let of_task = |script: &&Arc<Script>| script.task.get().is_some_and(|it| it == task);
        kept.scripts.iter().find(of_task).cloned()
    }

    /// Those that run and those that have ended.
    pub fn describe(&self) -> Vec<Value> {
        let mut kept = self.lock();
        kept.tidy();
        kept.scripts
            .iter()
            .map(|script| script.describe())
            .collect()
    }

    /// Cancel all and wait until they have ended.
    pub async fn shut_down(&self) {
        let scripts = {
            let mut kept = self.lock();
            kept.is_over = true;
            kept.scripts.clone()
        };
        scripts.iter().for_each(|script| script.cancel());
        let ended = futures_util::future::join_all(scripts.iter().map(|script| script.ended()));
        let _ = tokio::time::timeout(END_LIMIT, ended).await;
    }
}

/// The transport runs on smol. Keep the server's Tokio context for starting scripts,
/// and only a weak reference back to the server that owns this connection.
pub(crate) fn hook_runner(agents: Weak<Agents>) -> ProgramRunner {
    let runtime = tokio::runtime::Handle::current();
    ProgramRunner::with_hook(move |hook, name, input| {
        let agents = agents.upgrade();
        let runtime = runtime.clone();
        async move {
            let agents = agents.ok_or("the server is ending")?;
            let folder = agents.script_folder();
            let cwd = input["session"]["cwd"].as_str().map(PathBuf::from);
            let fallback = agents.profiles_path().parent().map(PathBuf::from);
            let session = input["session"]["id"].as_str().map(str::to_owned);
            let loaded = runtime.spawn_blocking(move || {
                let (program, set) = crate::saved::hook(folder, &name)?;
                let cwd = cwd.filter(|path| path.is_dir()).or(fallback);
                let mut script = Script::new(program.source, None, cwd);
                script.name = Some(name);
                script.hook = Some(hook);
                script.session = session;
                Ok::<_, anyhow::Error>((script, program.code, set))
            });
            let (script, code, set) = loaded
                .await
                .map_err(|_| "could not load the program")?
                .map_err(|_| "could not load the program from the user's scripts folder")?;
            let script = {
                let _runtime = runtime.enter();
                start(&agents, script, input, Some((code, set)))
                    .map_err(|_| "could not start the program")?
            };
            let _guard = CancelOnDrop(&script);
            script.ended().await;
            // Thrown errors can include the message. Keep them out of the hook history.
            script
                .value()
                .map_err(|_| format!("program failed (script `{}`)", script.id))
        }
    })
}

/// A prompt program belongs to the ask, including while it waits on another script.
pub(crate) async fn on_prompt(
    agents: &Arc<Agents>,
    caller: &Caller,
    name: String,
    program: script_engine::saved::Program,
    args: Value,
    cwd: Option<PathBuf>,
) -> Result<Value> {
    let set = program.defaults()?;
    let mut script = Script::new(program.source, caller.client.clone(), cwd);
    script.name = Some(name);
    script.prompt_caller = Some(caller.clone());
    script.session = args["session"].as_str().map(str::to_owned);
    let script = start(agents, script, args, Some((program.code, set)))?;
    let _guard = CancelOnDrop(&script);
    script.ended().await;
    script.value()
}

/// A hook, ask or parent that stops waiting owns only the programs it started.
struct CancelOnDrop<'a>(&'a Script);

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if !self.0.is_over() {
            self.0.cancel();
        }
    }
}

/// The script a call is about, and whether the call has started it.
pub async fn open(
    agents: &Arc<Agents>,
    request: RunScript,
    client: Option<String>,
    folder: Option<PathBuf>,
    parent: Option<&Script>,
    nested: bool,
) -> Result<(Arc<Script>, bool)> {
    let RunScript {
        name,
        code,
        args,
        cwd,
        id,
    } = request;
    if let Some(ref id) = id
        && code.is_none()
        && name.is_none()
    {
        if args.is_some() || cwd.is_some() {
            bail!("`args` and `cwd` are for a new script: leave them out with an `id`.");
        }
        return Ok((agents.scripts().find(id)?, false));
    }
    if cwd.as_ref().is_some_and(|cwd| !cwd.is_absolute()) {
        bail!("`cwd` has to be an absolute path.");
    }
    let cwd = cwd.or(folder);
    let (code, args, set) = match (code, name.as_ref(), id.as_ref()) {
        (Some(code), None, None) => (code, args.unwrap_or_default(), None),
        (None, Some(name), None) => {
            // Named children of unattended programs follow the same lookup rule as their parent.
            let repo = if parent.is_some_and(Script::unattended) {
                None
            } else {
                cwd.clone()
            };
            let (program, input, set) =
                crate::saved::load(agents.script_folder(), repo, name.clone(), args).await?;
            (program.source, input, Some((program.code, set)))
        }
        _ => bail!(
            "Give either the `code` of a new script, a saved `name` from `scripts` or the `id` of one that is there."
        ),
    };
    let mut script = Script::new(code, client, cwd);
    script.parent = parent.map(|script| script.id.clone());
    script.hook = parent.and_then(|script| script.hook.clone());
    script.prompt_caller = parent.and_then(|script| script.prompt_caller.clone());
    script.nested = nested || parent.is_some_and(|script| script.nested);
    script.session = parent.and_then(|script| script.session.clone());
    script.name = name;
    Ok((start(agents, script, args, set)?, true))
}

fn start(
    agents: &Arc<Agents>,
    script: Script,
    args: Value,
    saved: Option<(String, Value)>,
) -> Result<Arc<Script>> {
    let script = Arc::new(script);
    script.lock().queue = Some(agents.events().listen());
    let mut bindings = script.bindings(agents);
    bindings.constants = vec![
        ("cwd".into(), json!(script.cwd)),
        ("script".into(), json!(script.id)),
    ];
    let code = if let Some((code, set)) = saved {
        bindings.constants.push(("set".into(), set));
        Arc::from(code)
    } else {
        Arc::clone(&script.code)
    };
    bindings.constants.push(("args".into(), args));
    let program = script_engine::prepare_with_visits(code, Arc::clone(&script.code), bindings)?;
    agents.scripts().add(&script)?;
    let runtime = tokio::runtime::Handle::current();
    let run = program.start(
        script.id.clone(),
        script.cancellation.clone(),
        move |execution| {
            // rmcp also spawns cleanup work when a pending host call is dropped on cancellation.
            let _runtime = runtime.enter();
            runtime.block_on(execution)
        },
    );
    let run = match run {
        Ok(run) => run,
        Err(error) => {
            script.end(How::Failed, Err("The script engine has crashed.".into()));
            return Err(error);
        }
    };
    // Close the script's connections before publishing its result, even if the thread panics.
    let owner = Arc::clone(&script);
    tokio::spawn(async move {
        let outcome = run.await;
        let servers = {
            let mut state = owner.lock();
            state.ending = true;
            if matches!(outcome, Outcome::Cancelled) {
                for prompt in std::mem::take(&mut state.prompts).into_values() {
                    prompt.task.abort();
                }
            }
            std::mem::take(&mut state.servers)
        };
        futures_util::future::join_all(servers.values().map(|server| server.close())).await;
        match outcome {
            Outcome::Finished(value) => owner.end(How::Finished, Ok(value)),
            Outcome::Failed(error) => owner.end(How::Failed, Err(error)),
            Outcome::Cancelled => {
                owner.end(How::Cancelled, Err("The script was cancelled.".into()))
            }
        }
    });
    Ok(script)
}

pub struct Script {
    id: String,
    parent: Option<String>,
    /// A hook or a program it started. No client answers its questions.
    hook: Option<String>,
    /// Inherited by children, so none of their asks can trigger prompt programs again.
    prompt_caller: Option<Caller>,
    /// True if started by a nested MCP client (one of our own agents); inherited by children.
    nested: bool,
    session: Option<String>,
    name: Option<String>,
    code: Arc<str>,
    client: Option<String>,
    cwd: Option<PathBuf>,
    since: DateTime<Local>,
    started: Instant,
    cancellation: Cancellation,
    /// The client's task that has started it.
    task: OnceLock<String>,
    state: Mutex<State>,
    /// For those who wait for its end or its questions.
    changed: watch::Sender<()>,
}

#[derive(Default)]
struct State {
    /// For the IDs of what is below.
    count: u64,
    waits: BTreeMap<u64, String>,
    /// The prompts that run, by what they wait as.
    prompts: BTreeMap<u64, Prompt>,
    questions: BTreeMap<u64, Open>,
    log: Log,
    trace: trace::Trace,
    folders: BTreeMap<PathBuf, Arc<folder::Folder>>,
    /// The last thing that happened.
    news: String,
    /// What it wants its starter to know.
    said: Vec<String>,
    /// Its events, as long as it runs.
    queue: Option<Arc<Queue>>,
    /// The prompts whose questions the program answers, until they have run.
    handlers: BTreeMap<u64, Handler>,
    /// Questions that the program has got.
    asked: BTreeMap<u64, (Question, oneshot::Sender<Option<Value>>)>,
    servers: BTreeMap<String, Arc<crate::mcp_client::Server>>,
    ending: bool,
    end: Option<End>,
}

struct Prompt {
    task: AbortHandle,
    /// The handler of its questions.
    handler: Option<u64>,
}

/// Brings the questions of a prompt to the program.
struct Handler {
    /// Until the prompt has it.
    sender: Option<mpsc::UnboundedSender<Value>>,
    /// While the program is not waiting for the next one.
    questions: Option<mpsc::UnboundedReceiver<Value>>,
}

/// A question that only a client can answer.
struct Open {
    asker: Asker,
    question: Question,
    answer: oneshot::Sender<Value>,
}

struct End {
    at: Instant,
    time: DateTime<Local>,
    how: How,
    result: Result<Value, String>,
    bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum How {
    Finished,
    Failed,
    Cancelled,
}

/// Something a script waits for, while it does.
struct Waits<'a> {
    script: &'a Script,
    id: u64,
}

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        self.script.lock().waits.remove(&self.id);
    }
}

/// A prompt of a script. Dropped before it is over, it is cancelled.
struct RunningPrompt<'a> {
    waits: Waits<'a>,
    label: String,
}

impl Drop for RunningPrompt<'_> {
    fn drop(&mut self) {
        let mut state = self.waits.script.lock();
        if let Some(prompt) = state.prompts.remove(&self.waits.id)
            && !prompt.task.is_finished()
        {
            prompt.task.abort();
            let line = format!("Still running at the end, so cancelled: {}", self.label);
            state.log.add(&line);
        }
    }
}

impl Script {
    fn new(code: String, client: Option<String>, cwd: Option<PathBuf>) -> Self {
        // Not a number: after a restart of the server it would be that of another script.
        let random = RandomState::new().build_hasher().finish();
        Self {
            id: format!("script-{:08x}", random >> 32),
            parent: None,
            hook: None,
            prompt_caller: None,
            nested: false,
            session: None,
            name: None,
            code: code.into(),
            client,
            cwd,
            since: Local::now(),
            started: Instant::now(),
            cancellation: Cancellation::default(),
            task: OnceLock::new(),
            state: Mutex::default(),
            changed: watch::Sender::new(()),
        }
    }

    fn unattended(&self) -> bool {
        self.hook.is_some() || self.prompt_caller.is_some()
    }

    /// True while an `onQuestion` handler is currently deciding an unanswered agent question.
    fn is_answering_question(&self) -> bool {
        !self.lock().asked.is_empty()
    }

    pub fn set_task(&self, task: String) {
        let _ = self.task.set(task);
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("script")
    }

    /// What the program can reach.
    fn bindings(self: &Arc<Self>, agents: &Arc<Agents>) -> Bindings {
        let script = Arc::clone(self);
        let mut bindings = Bindings::traced(move |event| match event {
            Event::CallFailed(message) => script.tell(&format!("Error: {message}")),
            Event::Warning(line) => script.log(line),
            call => script.trace(call),
        });
        bindings.prelude = agents.scripts().prelude();
        let mut at_once = |name, work: AtOnce| {
            let (script, agents) = (Arc::clone(self), Arc::clone(agents));
            bindings.function(name, move |args| work(&agents, &script, args));
        };
        at_once("__show", |_, _, _| Ok(Value::Null));
        at_once("__log", Self::write);
        at_once("__open", Self::open);
        at_once("__answer", Self::answer);
        at_once("__stop", Self::stop);
        at_once("__take", Self::take);
        at_once("__emit", Self::emit);
        at_once("__say", Self::say);

        let mut function = |name, work: Function| {
            let (script, agents) = (Arc::clone(self), Arc::clone(agents));
            bindings.async_function(name, move |args| {
                masked(work(Arc::clone(&agents), Arc::clone(&script), args))
            });
        };
        function("__question", Self::question);
        function("__next", Self::next);
        function("__mcp", Self::mcp);
        function("__agents", Self::agents);
        function("__sessions", Self::sessions);
        function("__result", Self::result);
        function("__sleep", Self::sleep);
        function("__folder", Self::folder);
        function("__keep", Self::keep);
        function("__restore", Self::restore);

        let mut tracked = |name, work: Tracked| {
            let (script, agents) = (Arc::clone(self), Arc::clone(agents));
            bindings.async_function_with_id(name, move |id, args| {
                masked(work(Arc::clone(&agents), Arc::clone(&script), id, args))
            });
        };
        tracked("__tool", Self::tool);
        tracked("__ask", Self::ask);
        bindings
    }

    fn write(_: &Agents, script: &Self, args: Vec<Value>) -> Result<Value> {
        let [line] = arguments(args);
        script.log(line.as_str().unwrap_or_default());
        Ok(Value::Null)
    }

    /// Make a handler for the questions of a prompt.
    fn open(_: &Agents, script: &Self, _: Vec<Value>) -> Result<Value> {
        let (sender, questions) = mpsc::unbounded_channel();
        let handler = Handler {
            sender: Some(sender),
            questions: Some(questions),
        };
        let mut state = script.lock();
        state.count += 1;
        let id = state.count;
        state.handlers.insert(id, handler);
        Ok(json!(id))
    }

    /// The next question for the handler, with the number to answer it, or null after the last one.
    fn question(_: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [id] = arguments(args);
            let id = number(&id);
            let questions = {
                let mut state = script.lock();
                let handler = state.handlers.get_mut(&id);
                handler.and_then(|handler| handler.questions.take())
            };
            let mut questions = questions.context("no such handler")?;
            let next = questions.recv().await;
            let mut state = script.lock();
            if next.is_none() {
                state.handlers.remove(&id);
            } else if let Some(handler) = state.handlers.get_mut(&id) {
                handler.questions = Some(questions);
            }
            Ok(next.unwrap_or_default())
        })
    }

    /// What the program answers to a question, or null.
    fn answer(_: &Agents, script: &Self, args: Vec<Value>) -> Result<Value> {
        let [key, answer] = arguments(args);
        script.reply(number(&key), &answer)?;
        Ok(Value::Null)
    }

    fn reply(&self, key: u64, answer: &Value) -> Result<()> {
        let question = self.lock().asked.get(&key).map(|(asked, _)| asked.clone());
        // The agent can have taken it back.
        let Some(question) = question else {
            return Ok(());
        };
        // After a wrong answer it stays open until its prompt is stopped, so that no client gets it.
        let result = (!answer.is_null()).then(|| question.result_of(answer));
        let result = result.transpose()?;
        let asked = self.lock().asked.remove(&key);
        if let Some((_, reply)) = asked {
            let _ = reply.send(result);
        }
        Ok(())
    }

    /// End a prompt whose handler has failed.
    fn stop(_: &Agents, script: &Self, args: Vec<Value>) -> Result<Value> {
        let [id] = arguments(args);
        let id = Some(number(&id));
        let state = script.lock();
        let mut prompts = state.prompts.values();
        if let Some(prompt) = prompts.find(|prompt| prompt.handler == id) {
            prompt.task.abort();
        }
        Ok(Value::Null)
    }

    /// The next event after a number, with its own number, or null after the time.
    fn next(_: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [names, last, time] = arguments(args);
            let names: Vec<String> = serde_json::from_value(names)
                .context("`event` takes the name of an event or a list of them")?;
            let time = match &time {
                Value::Null => None,
                time => Some(milliseconds(time)?),
            };
            let queue = script.lock().queue.clone();
            let queue = queue.context("The script has ended.")?;
            let what = if names.is_empty() {
                "any event".to_owned()
            } else {
                format!("event {}", names.join(" | "))
            };
            let _waits = script.waits(what);
            let next = queue.next(&names, number(&last));
            let next = match time {
                None => Some(next.await),
                Some(time) => tokio::time::timeout(time, next).await.ok(),
            };
            let lost = queue.lost();
            if lost > 0 {
                let line = "older events were dropped: there were too many since the last `event`";
                script.log(&format!("{lost} {line}"));
            }
            Ok(next.map_or(Value::Null, |(number, event)| json!([number, event])))
        })
    }

    /// Whether the event was still there.
    fn take(_: &Agents, script: &Self, args: Vec<Value>) -> Result<Value> {
        let [event] = arguments(args);
        let queue = script.lock().queue.clone();
        Ok(json!(queue.is_some_and(|queue| queue.take(number(&event)))))
    }

    /// For whoever waits for the script that a client has started, also from one it has run.
    fn say(agents: &Agents, script: &Self, args: Vec<Value>) -> Result<Value> {
        let [text] = arguments(args);
        let mut text = text.as_str().unwrap_or_default().trim().to_owned();
        if text.is_empty() {
            bail!("Nothing to say. Give `say` a text.");
        }
        if text.len() > SAID_BYTES {
            bail!(
                "`say` is for a few sentences: {} bytes, {SAID_BYTES} are the most. Return the \
                 rest, or `show` it.",
                text.len()
            );
        }
        crate::mask::text(&mut text);
        let mut first = None;
        let mut parent = script.parent.clone();
        while let Some(found) = parent.and_then(|id| agents.scripts().find(&id).ok()) {
            parent = found.parent.clone();
            first = Some(found);
        }
        let to = first.as_deref().unwrap_or(script);
        {
            let mut state = to.lock();
            if state.said.len() >= SAID_MOST {
                bail!("`say` was used {SAID_MOST} times, which is the most. Return the rest.");
            }
            state.said.push(text.clone());
        }
        to.tell(&text);
        Ok(Value::Null)
    }

    fn emit(agents: &Agents, script: &Self, args: Vec<Value>) -> Result<Value> {
        let [name, data] = arguments(args);
        let name = name.as_str().filter(|name| !name.is_empty());
        let name = name.context("`emit` takes the name of an event and its data.")?;
        if events::OWN.contains(&name) {
            bail!("Only the server sends `{name}`: take another name.");
        }
        let bytes = data.to_string().len();
        if bytes > events::MAX_BYTES {
            let most = events::MAX_BYTES / 1_000_000;
            bail!("The data of `{name}` is too large: {bytes} bytes, {most} MB are the most.");
        }
        agents.events().send(name, || {
            Map::from_iter([("script".into(), json!(script.id)), ("data".into(), data)])
        });
        Ok(Value::Null)
    }

    fn sleep(_: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [time] = arguments(args);
            let time = milliseconds(&time)?;
            let _waits = script.waits(format!("sleep({})", time.as_millis()));
            tokio::time::sleep(time).await;
            Ok(Value::Null)
        })
    }

    fn folder(agents: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Options {
            from: Option<PathBuf>,
        }
        Box::pin(async move {
            let [request] = arguments(args);
            let Options { mut from } = serde_json::from_value(request).context("folder")?;
            if let (Some(base), Some(path)) = (&script.cwd, &mut from) {
                *path = base.join(&*path);
            }
            let _waiting = script.waits("folder()".into());
            let folder = tokio::task::spawn_blocking(move || {
                agents.scripts().folders.create(from.as_deref())
            })
            .await??;
            let path = folder.path.clone();
            script.lock().folders.insert(path.clone(), Arc::new(folder));
            Ok(json!({"path": path}))
        })
    }

    fn own_folder(&self, path: Value) -> Result<Arc<folder::Folder>> {
        let path: PathBuf = serde_json::from_value(path)?;
        self.lock()
            .folders
            .get(&path)
            .cloned()
            .context("unknown run folder")
    }

    fn keep(_: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [path] = arguments(args);
            let folder = script.own_folder(path)?;
            let _waiting = script.waits("keep()".into());
            let id = tokio::task::spawn_blocking(move || folder.keep()).await??;
            Ok(Value::String(id))
        })
    }

    fn restore(_: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [path, id] = arguments(args);
            let folder = script.own_folder(path)?;
            let id = id.as_str().context("restore needs a state ID")?.to_owned();
            let _waiting = script.waits("restore()".into());
            tokio::task::spawn_blocking(move || folder.restore(&id)).await??;
            Ok(Value::Null)
        })
    }

    fn agents(agents: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [request] = arguments(args);
            let request = serde_json::from_value(request).context("agents")?;
            let _waits = script.waits("agents()".into());
            agents.list(request, script.cwd.as_deref()).await
        })
    }

    fn sessions(agents: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [request] = arguments(args);
            let request = serde_json::from_value(request).context("sessions")?;
            let _waits = script.waits("sessions()".into());
            let found: String = agents.past(request).await?;
            Ok(serde_json::from_str(&found)?)
        })
    }

    fn result(agents: Arc<Agents>, _: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [id] = arguments(args);
            let id = id.as_str().context("`result` takes the ID of a script.")?;
            agents.scripts().find(id)?.value()
        })
    }

    fn mcp(agents: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [name, tool, args] = arguments(args);
            let name = name
                .as_str()
                .context("Give mcp a name from `mcp_servers`.")?;
            let server = {
                let mut state = script.lock();
                if state.ending {
                    bail!("The script is ending.")
                }
                state.servers.entry(name.to_owned()).or_default().clone()
            };
            let _waiting = script.waits(format!(
                "mcp({name}) {}",
                tool.as_str().unwrap_or("list tools")
            ));
            server
                .invoke(
                    agents.profiles_path(),
                    script.cwd.as_deref(),
                    name,
                    tool,
                    args,
                )
                .await
        })
    }

    fn tool(agents: Arc<Agents>, script: Arc<Self>, call: u64, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [name, request, keep_value] = arguments(args);
            let name = name.as_str().context("Give a tool name.")?;
            let _waits = script.waits(format!("tools.{name}()"));
            let text = match name {
                crate::agents::ASK_AGENT => {
                    let answer = script.prompt(agents, call, request, None).await?;
                    let result = crate::agents::answer_result(Ok(answer));
                    let Some(ContentBlock::Text(first)) = result.content.into_iter().next() else {
                        bail!("The agent returned no text.");
                    };
                    if result.is_error == Some(true) {
                        bail!("{}", first.text);
                    }
                    first.text
                }
                RUN_SCRIPT => {
                    let value = script
                        .child(&agents, call, serde_json::from_value(request)?)
                        .await?;
                    if keep_value == true {
                        return Ok(value);
                    }
                    let Value::String(text) = value else {
                        return Ok(value);
                    };
                    text
                }
                _ => {
                    let Value::Object(args) = request else {
                        bail!("Give tools.{name} an object.")
                    };
                    agents
                        .invoke(
                            name,
                            Some(args),
                            script.cwd.as_deref(),
                            script.client.as_deref(),
                        )
                        .await
                        .map_err(|e| anyhow!("{}", e.message))??
                }
            };
            Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
        })
    }

    async fn child(&self, agents: &Arc<Agents>, call: u64, request: RunScript) -> Result<Value> {
        let (child, started) = open(
            agents,
            request,
            self.client.clone(),
            self.cwd.clone(),
            Some(self),
            self.nested || self.is_answering_question(),
        )
        .await?;
        if started {
            self.lock().trace.child(call, child.id());
        }
        let _guard = started.then(|| CancelOnDrop(&child));
        if self.unattended() {
            // An unattended script waiting by ID must not answer another script's questions.
            child.ended().await;
        } else {
            child
                .follow(&ScriptUser {
                    script: self,
                    call,
                    program: None,
                })
                .await;
        }
        child.value()
    }

    fn ask(agents: Arc<Agents>, script: Arc<Self>, call: u64, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [request, handler] = arguments(args);
            script
                .prompt(agents, call, request, handler.as_u64())
                .await?
                .describe()
        })
    }

    /// The program has a `handler` for the questions, or else they go to a client.
    async fn prompt(
        self: &Arc<Self>,
        agents: Arc<Agents>,
        call: u64,
        request: Value,
        handler: Option<u64>,
    ) -> Result<crate::agents::Asking> {
        // Dropped with the prompt, or here, it ends the handler.
        let program = handler.and_then(|id| self.lock().handlers.get_mut(&id)?.sender.take());
        let fields = request
            .as_object()
            .context("`ask` takes an object, such as {agent, prompt}.")?;
        let agent = fields.get("agent").and_then(Value::as_str);
        let agent = agent.unwrap_or("a picked agent").to_owned();
        let prompt = fields.get("prompt").and_then(Value::as_str);
        let label = format!("{agent}, \"{}\"", start_of(prompt.unwrap_or_default()));
        let programs = if self.prompt_caller.is_some() {
            Vec::new()
        } else {
            crate::saved::prompts(agents.script_folder()).await?
        };
        let request =
            crate::agents::Ask::new(request, self.cwd.as_deref(), programs).context("ask")?;

        // In a task of its own: it goes on while the program computes, and can be stopped then.
        let script = Arc::clone(self);
        let asking = tokio::spawn(async move {
            let caller = Caller {
                client: script.client.clone(),
                script: Some(script.id.clone()),
                task: None,
                nested: script.nested || script.unattended() || script.is_answering_question(),
            };
            let user = ScriptUser {
                script: &script,
                call,
                program,
            };
            agents.ask(request, caller, &user).await
        });
        let running = RunningPrompt {
            waits: self.waits(format!("answer of {label}")),
            label,
        };
        let id = running.waits.id;
        let prompt = Prompt {
            task: asking.abort_handle(),
            handler,
        };
        self.lock().prompts.insert(id, prompt);
        let answer = asking.await;
        self.lock().prompts.remove(&id);
        answer.unwrap_or_else(|_| bail!("The prompt was cancelled."))
    }

    fn waits(&self, what: String) -> Waits<'_> {
        let mut state = self.lock();
        state.count += 1;
        let id = state.count;
        state.waits.insert(id, what);
        Waits { script: self, id }
    }

    fn log(&self, line: &str) {
        self.lock().log.add(line);
        self.tell(line);
    }

    /// Say what happens to whoever waits for it.
    fn tell(&self, news: &str) {
        self.lock().news = cut(news, LOG_LINE_BYTES);
        self.changed.send_replace(());
    }

    /// End it and its prompts.
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    fn end(&self, how: How, result: Result<Value, String>) {
        let mut state = self.lock();
        if state.end.is_some() {
            return;
        }
        let bytes = match &result {
            Ok(value) => value.to_string().len(),
            Err(error) => error.len(),
        };
        state.trace.finish();
        let said: usize = state.said.iter().map(String::len).sum();
        let bytes = bytes + self.code.len() + state.trace.bytes() + said;
        state.end = Some(End {
            at: Instant::now(),
            time: Local::now(),
            how,
            result,
            bytes,
        });
        state.questions.clear();
        state.queue = None;
        drop(state);
        self.changed.send_replace(());
    }

    pub(crate) fn is_over(&self) -> bool {
        self.lock().end.is_some()
    }

    async fn ended(&self) {
        self.until(|state| state.end.is_some()).await;
    }

    async fn until(&self, is_so: impl Fn(&State) -> bool) {
        let mut changed = self.changed.subscribe();
        while !is_so(&self.lock()) {
            // The sender is ours.
            let _ = changed.changed().await;
        }
    }

    /// Wait for its end. Meanwhile `client` is asked what its agents want to know: several clients
    /// can wait, and the first answer counts.
    pub async fn follow(&self, client: &impl User) {
        let mut changed = self.changed.subscribe();
        let mut asked = HashSet::new();
        let mut asking = FuturesUnordered::new();
        let mut told = String::new();
        let mut heard = 0;
        loop {
            let (news, said, new) = {
                let state = self.lock();
                if state.end.is_some() {
                    return;
                }
                let new = state
                    .questions
                    .iter()
                    .filter(|(id, _)| !asked.contains(*id));
                let new = new.map(|(id, open)| (*id, open.asker.clone(), open.question.clone()));
                let new = new.collect::<Vec<_>>();
                (state.news.clone(), state.said[heard..].to_vec(), new)
            };
            for text in said {
                heard += 1;
                client.say(&self.id, &text).await;
            }
            if news != told {
                client.progress(&news);
                told = news;
            }
            for (id, asker, question) in new {
                asked.insert(id);
                asking.push(async move {
                    let answer = tokio::select! {
                        answer = client.ask(&asker, &question) => answer,
                        () = self.until(|state| !state.questions.contains_key(&id)) => None,
                    };
                    (id, answer)
                });
            }
            tokio::select! {
                // The sender is ours.
                _ = changed.changed() => {}
                Some((id, answer)) = asking.next() => {
                    // Without one, this client can't answer it, but another might.
                    let Some(answer) = answer else {
                        continue;
                    };
                    let open = self.lock().questions.remove(&id);
                    if let Some(open) = open {
                        let _ = open.answer.send(answer);
                    }
                    self.changed.send_replace(());
                }
            }
        }
    }

    /// What it has returned, for another script.
    fn value(&self) -> Result<Value> {
        let state = self.lock();
        match &state.end {
            None => bail!("`{}` still runs.", self.id),
            Some(End { result, .. }) => result.clone().map_err(|error| anyhow!(error)),
        }
    }

    /// For the client that has waited for its end.
    pub fn report(&self) -> CallToolResult {
        let state = self.lock();
        let Some(end) = &state.end else {
            return CallToolResult::error(vec![ContentBlock::text("It still runs.")]);
        };
        let text = match &end.result {
            Ok(Value::String(text)) => text.clone(),
            Ok(value) => value.to_string(),
            Err(error) => error.clone(),
        };
        let mut about = format!("script: {}", self.id);
        if text.len() > SHOWN_BYTES {
            about.push_str(&format!(
                "\nThe result is cut. All of it is there for a day: get what you need of it with a \
                 script such as `const all = await result(\"{}\"); return …`.",
                self.id
            ));
        }
        // A client doesn't tell whether its model got them in time.
        if !state.said.is_empty() {
            about.push_str(&format!("\nsaid while it ran:\n{}", last_of(&state.said)));
        }
        let log = state.log.text();
        if !log.is_empty() {
            about.push_str(&format!("\nlog:\n{log}"));
        }
        let content = [cut(&text, SHOWN_BYTES), about].map(ContentBlock::text);
        match end.result {
            Ok(_) => CallToolResult::success(content.to_vec()),
            Err(_) => CallToolResult::error(content.to_vec()),
        }
    }

    fn describe(&self) -> Value {
        let state = self.lock();
        let time = |time: &DateTime<Local>| time.to_rfc3339_opts(SecondsFormat::Secs, false);
        let mut about = json!({
            "id": self.id,
            "state": state.status(),
            "since": time(&self.since),
            "code": start_of(&self.code),
        });
        if let Some(name) = &self.name {
            about["name"] = json!(name);
        }
        if self.prompt_caller.is_some() {
            about["origin"] = self.origin();
        }
        if let Some(parent) = &self.parent {
            about["parent"] = json!(parent);
        }
        if let Some(client) = &self.client {
            about["client"] = json!(client);
        }
        if let Some(cwd) = &self.cwd {
            about["cwd"] = json!(cwd);
        }
        if let Some(end) = &state.end {
            about["ended"] = json!(time(&end.time));
            if let Err(error) = &end.result {
                about["error"] = json!(cut(error, 500));
            }
            return about;
        }
        let servers: Vec<_> = state
            .servers
            .iter()
            .filter(|(_, server)| server.started())
            .map(|(name, _)| name)
            .collect();
        if !servers.is_empty() {
            about["mcp_servers"] = json!(servers);
        }
        about["seconds"] = json!(self.started.elapsed().as_secs());
        about["waits_for"] = state.waits.values().cloned().collect();
        let questions = state.questions.values();
        let questions: Vec<Value> = questions
            .map(|open| cut(&open.question.message(&open.asker.name), 500).into())
            .collect();
        if !questions.is_empty() {
            about["open_questions"] = json!(questions);
        }
        if let Some(line) = state.log.last() {
            about["last_log"] = json!(cut(line, 500));
        }
        about
    }
}

type Work = Pin<Box<dyn Future<Output = Result<Value>> + Send>>;
type AtOnce = fn(&Agents, &Script, Vec<Value>) -> Result<Value>;
type Tracked = fn(Arc<Agents>, Arc<Script>, u64, Vec<Value>) -> Work;
type Function = fn(Arc<Agents>, Arc<Script>, Vec<Value>) -> Work;

/// Mask before a script can filter or transform an answer, question or event.
async fn masked(work: Work) -> Result<Value> {
    match work.await {
        Ok(mut value) => {
            crate::mask::value(&mut value);
            Ok(value)
        }
        Err(error) => {
            let mut message = format!("{error:#}");
            crate::mask::text(&mut message);
            Err(anyhow!(message))
        }
    }
}

/// The last words, as those are the ones its reader may not have got before.
fn last_of(said: &[String]) -> String {
    let mut bytes = 0;
    let fit = said.iter().rev().take_while(|text| {
        bytes += text.len() + 1;
        bytes <= SAID_SHOWN_BYTES
    });
    let left_out = said.len() - fit.count();
    let text = said[left_out..].join("\n");
    if left_out == 0 {
        return text;
    }
    format!("[{left_out} earlier ones are left out]\n{text}")
}

/// What a program has given, or null.
fn arguments<const N: usize>(args: Vec<Value>) -> [Value; N] {
    let mut args = args.into_iter();
    std::array::from_fn(|_| args.next().unwrap_or_default())
}

/// One of our own that a program gives back.
fn number(value: &Value) -> u64 {
    value.as_f64().unwrap_or_default() as u64
}

/// A time as programs give it.
fn milliseconds(value: &Value) -> Result<Duration> {
    let number = value
        .as_f64()
        .context("The time has to be a number of milliseconds.")?;
    // One that is too long for a `Duration` is as good as for ever.
    Ok(Duration::try_from_secs_f64(number.max(0.0) / 1000.0).unwrap_or(Duration::MAX))
}

/// Whom the agents of a script ask.
struct ScriptUser<'a> {
    call: u64,
    script: &'a Script,
    program: Option<mpsc::UnboundedSender<Value>>,
}

impl ScriptUser<'_> {
    /// What the program answers, if it wants to.
    async fn ask_program(&self, asker: &Asker, question: &Question) -> Option<Value> {
        let program = self.program.as_ref()?;
        let mut about = question.describe();
        about.insert("agent".into(), json!(asker.agent));
        about.insert("session".into(), json!(asker.session));
        let (reply, answer) = oneshot::channel();
        let asked = {
            let mut state = self.script.lock();
            state.count += 1;
            let id = state.count;
            state.asked.insert(id, (question.clone(), reply));
            Asked {
                script: self.script,
                id,
            }
        };
        let _waits = self.script.waits("onQuestion".into());
        program.send(json!([asked.id, about])).ok()?;
        answer.await.ok()?
    }
}

/// A question, as long as it is open.
struct Asked<'a> {
    script: &'a Script,
    id: u64,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        let mut state = self.script.lock();
        state.questions.remove(&self.id);
        state.asked.remove(&self.id);
        drop(state);
        self.script.changed.send_replace(());
    }
}

impl User for ScriptUser<'_> {
    fn prompt(&self, agent: &str, prompt: &crate::agent::Prompt, parallel: bool) {
        self.script
            .lock()
            .trace
            .prompt(self.call, agent, prompt, parallel);
    }

    /// Stays open until the program or a client answers it: nobody else says yes or no.
    async fn ask(&self, asker: &Asker, question: &Question) -> Option<Value> {
        if let Some(answer) = self.ask_program(asker, question).await {
            return Some(answer);
        }
        // An unattended program has no client to fall back on.
        if self.script.unattended() {
            return Some(json!({"action": "cancel"}));
        }
        let (answer, answered) = oneshot::channel();
        let id = {
            let mut state = self.script.lock();
            state.count += 1;
            let open = Open {
                asker: asker.clone(),
                question: question.clone(),
                answer,
            };
            let id = state.count;
            state.questions.insert(id, open);
            id
        };
        let _asked = Asked {
            script: self.script,
            id,
        };
        self.script.tell(&question.message(&asker.name));
        answered.await.ok()
    }

    fn progress(&self, message: &str) {
        self.script.tell(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Can't answer the first agent, and takes a moment for the others.
    struct Half;

    impl User for Half {
        async fn ask(&self, asker: &Asker, _: &Question) -> Option<Value> {
            if asker.agent == "first" {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            Some(json!({ "action": "decline" }))
        }

        fn progress(&self, _: &str) {}
    }

    #[tokio::test]
    async fn a_client_answers_one_question_if_it_cannot_answer_another() {
        let script = Script::new(String::new(), None, None);
        let ask = |agent: &str| {
            let (answer, answered) = oneshot::channel();
            let asker = Asker {
                name: agent.into(),
                agent: agent.into(),
                session: "s".into(),
                works: String::new(),
            };
            let question = crate::questions::tests::permission();
            let mut state = script.lock();
            state.count += 1;
            let id = state.count;
            let open = Open {
                asker,
                question,
                answer,
            };
            state.questions.insert(id, open);
            answered
        };
        let (_first, second) = (ask("first"), ask("second"));
        let limit = Duration::from_secs(5);
        let answer = tokio::select! {
            () = script.follow(&Half) => panic!("it has not ended"),
            answer = tokio::time::timeout(limit, second) => answer,
        };
        assert_eq!(answer.unwrap().unwrap()["action"], "decline");
        assert_eq!(script.lock().questions.len(), 1);
    }

    #[test]
    fn a_wrong_answer_leaves_the_question_to_the_program() {
        let script = Script::new(String::new(), None, None);
        let (reply, mut answer) = oneshot::channel();
        let question = crate::questions::tests::permission();
        script.lock().asked.insert(1, (question, reply));
        assert!(script.reply(1, &json!("maybe")).is_err());
        assert_eq!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        script.reply(1, &json!(true)).unwrap();
        assert_eq!(answer.try_recv().unwrap().unwrap()["action"], "accept");
    }
}
