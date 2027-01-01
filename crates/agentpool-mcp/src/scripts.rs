//! Programs in JavaScript that run on the server, prompt its agents, wait and decide. They belong to
//! the server: a client starts one or waits for one, and can be gone meanwhile.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{DateTime, Local, SecondsFormat};
use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use psychoscript::{
    CompileOptions, CompiledModule, Diagnostic, DiagnosticKind, Extension, HostError, HostFunction,
    HostValue, Limits, Outcome, Program, ProgramOptions, Runtime,
};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{CallToolResult, ContentBlock, Tool};
use rmcp::schemars;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

use crate::agent::{Asker, User};
use crate::events::{self, Queue};
use crate::prompts::{Caller, start_of};
use crate::questions::Question;
use crate::server::Agents;

pub const RUN_SCRIPT: &str = "run_script";

/// More of a result is not shown; a script can get all of it.
const SHOWN_BYTES: usize = 40_000;
/// The last lines of a log are kept.
const LOG_BYTES: usize = 16_000;
const LOG_LINE_BYTES: usize = 4_000;
/// What a program may keep in memory, so that a mistake in one does not end the server, and what it
/// may return.
const HEAP_BYTES: u64 = 256 << 20;
const RESULT_BYTES: usize = 16 << 20;
/// Ended scripts are kept for a day, unless there are too many or their results get too large.
const KEPT_TIME: Duration = Duration::from_secs(24 * 60 * 60);
const KEPT_SCRIPTS: usize = 200;
const KEPT_BYTES: usize = 64 << 20;
/// At server shutdown, allow for rmcp's two three-second grace periods before it kills a child.
const END_LIMIT: Duration = Duration::from_secs(8);
/// So many failed calls are remembered with the place they were made at.
const FAILED_CALLS: usize = 100;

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

pub fn tool() -> Tool {
    Tool::new(
        RUN_SCRIPT,
        include_str!("run_script.md").trim_end(),
        schema_for_type::<RunScript>(),
    )
}

/// The scripts of a server, oldest first.
#[derive(Default)]
pub struct Scripts(Mutex<Kept>);

#[derive(Default)]
struct Kept {
    scripts: Vec<Arc<Script>>,
    /// The server ends: no more are started.
    is_over: bool,
}

impl Kept {
    /// Forget the oldest results that are too old or too much.
    fn tidy(&mut self) {
        let (mut count, mut bytes) = (0, 0);
        // The newest ones stay.
        let mut keep: Vec<bool> = Vec::new();
        for script in self.scripts.iter().rev() {
            let state = script.lock();
            keep.push(state.end.as_ref().is_none_or(|end| {
                count += 1;
                bytes += end.bytes;
                end.at.elapsed() < KEPT_TIME && count <= KEPT_SCRIPTS && bytes <= KEPT_BYTES
            }));
        }
        let mut keep = keep.into_iter().rev();
        self.scripts.retain(|_| keep.next().unwrap_or(true));
    }
}

impl Scripts {
    fn lock(&self) -> MutexGuard<'_, Kept> {
        self.0.lock().expect("scripts")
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

/// The script a call is about, and whether the call has started it.
pub async fn open(
    agents: &Arc<Agents>,
    request: RunScript,
    client: Option<String>,
    folder: Option<PathBuf>,
    parent: Option<String>,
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
            let (code, input, set) =
                crate::saved::load(agents.script_folder(), cwd.clone(), name.clone(), args).await?;
            (code, input, Some(set))
        }
        _ => bail!(
            "Give either the `code` of a new script, a saved `name` from `scripts` or the `id` of one that is there."
        ),
    };
    let mut script = Script::new(code, client, cwd);
    script.parent = parent;
    script.name = name;
    Ok((start(agents, script, args, set)?, true))
}

fn start(
    agents: &Arc<Agents>,
    script: Script,
    args: Value,
    set: Option<Value>,
) -> Result<Arc<Script>> {
    let script = Arc::new(script);
    script.lock().queue = Some(agents.events().listen());
    let runtime = script.runtime(agents);
    let options = CompileOptions::new().typescript(true);
    let compiled = runtime.compile_with(&script.code, &options);
    let compiled = compiled.map_err(|error| anyhow!("{}", script.explain(&error)))?;
    let mut bindings = vec![("cwd", json!(script.cwd)), ("script", json!(script.id))];
    if let Some(set) = set {
        bindings.push(("set", set));
    }
    bindings.push(("args", args));
    let options = ProgramOptions::new().typescript(true).bindings(bindings);
    let program = runtime.program(&compiled, &options);
    agents.scripts().add(&script)?;
    run(program, &script)?;
    Ok(script)
}

/// See to the end of `script`, on a thread of its own: most of what a program computes the engine does
/// elsewhere, but one step of it can take very long (a match of a regular expression), and nothing can
/// stop that.
fn run(program: Program, script: &Arc<Script>) -> Result<()> {
    let runtime = tokio::runtime::Handle::current();
    let thread = std::thread::Builder::new().name(script.id.clone());
    // Keep cancellation independent of the engine thread. One task closes the
    // script's connections before publishing its result, even if the thread panics.
    let (send, receive) = oneshot::channel();
    let owner = Arc::clone(script);
    tokio::spawn(async move {
        let mut cancelled = owner.cancelled.subscribe();
        let outcome = tokio::select! {
            biased;
            _ = cancelled.wait_for(|cancelled| *cancelled) => Ok(None),
            result = receive => result,
        };
        let servers = {
            let mut state = owner.lock();
            state.ending = true;
            if matches!(outcome, Ok(None)) {
                for prompt in std::mem::take(&mut state.prompts).into_values() {
                    prompt.task.abort();
                }
            }
            std::mem::take(&mut state.servers)
        };
        futures_util::future::join_all(servers.values().map(|server| server.close())).await;
        match outcome {
            Ok(Some((how, result))) => owner.end(how, result),
            Ok(None) => owner.end(How::Cancelled, Err("The script was cancelled.".into())),
            Err(_) => owner.end(How::Failed, Err("The script engine has crashed.".into())),
        }
    });
    let script = Arc::clone(script);
    thread.spawn(move || {
        let _runtime = runtime.enter();
        let outcome = runtime.block_on(async {
            let mut cancelled = script.cancelled.subscribe();
            tokio::select! {
                biased;
                _ = cancelled.wait_for(|cancelled| *cancelled) => None,
                outcome = program.run_async() => outcome.ok(),
            }
        });
        let _ = send.send(outcome.map(|outcome| script.outcome(&outcome)));
    })?;
    Ok(())
}

/// The functions that are written in JavaScript themselves.
struct Prelude;

impl Extension for Prelude {
    fn boot_modules(&self) -> Vec<CompiledModule> {
        static MODULE: LazyLock<CompiledModule> = LazyLock::new(|| {
            // The boot module runs before host globals are installed.
            let names: Vec<_> = crate::server::tools(&[], &[])
                .into_iter()
                .map(|t| t.name)
                .collect();
            let source =
                include_str!("scripts.js").replace("__toolNames", &json!(names).to_string());
            let module = Runtime::make().compile_module(&source, PRELUDE);
            module.expect("scripts.js")
        });
        vec![MODULE.clone()]
    }
}

/// What stack traces call the prelude and the program.
const PRELUDE: &str = "agentpool";
const PROGRAM: &str = "<program>";

pub struct Script {
    id: String,
    parent: Option<String>,
    name: Option<String>,
    code: String,
    client: Option<String>,
    cwd: Option<PathBuf>,
    since: DateTime<Local>,
    started: Instant,
    cancelled: watch::Sender<bool>,
    /// The client's task that has started it.
    pub task: OnceLock<String>,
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
    /// The last thing that happened.
    news: String,
    /// Its events, as long as it runs.
    queue: Option<Arc<Queue>>,
    /// The prompts whose questions the program answers, until they have run.
    handlers: BTreeMap<u64, Handler>,
    /// Questions that the program has got.
    asked: BTreeMap<u64, (Question, oneshot::Sender<Option<Value>>)>,
    /// Messages of errors, and where in the program the call was.
    failed: VecDeque<(String, String)>,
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

#[derive(Default)]
struct Log {
    lines: VecDeque<String>,
    bytes: usize,
    left_out: usize,
}

impl Log {
    fn add(&mut self, line: &str) {
        let line = cut(line, LOG_LINE_BYTES);
        self.bytes += line.len();
        self.lines.push_back(line);
        while self.bytes > LOG_BYTES {
            let Some(oldest) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= oldest.len();
            self.left_out += 1;
        }
    }

    fn text(&self) -> String {
        let mut lines: Vec<String> = self.lines.iter().cloned().collect();
        if self.left_out > 0 {
            lines.insert(0, format!("[{} earlier lines are left out]", self.left_out));
        }
        lines.join("\n")
    }
}

fn cut(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.to_owned();
    }
    let start = &text[..text.floor_char_boundary(bytes)];
    format!("{start}\n[cut off here: {} bytes in all]", text.len())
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
            name: None,
            code,
            client,
            cwd,
            since: Local::now(),
            started: Instant::now(),
            cancelled: watch::Sender::new(false),
            task: OnceLock::new(),
            state: Mutex::default(),
            changed: watch::Sender::new(()),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("script")
    }

    /// What the program can reach.
    fn runtime(self: &Arc<Self>, agents: &Arc<Agents>) -> Runtime {
        let limits = Limits {
            max_heap_bytes: Some(HEAP_BYTES),
            max_result_bytes: Some(RESULT_BYTES),
            ..Limits::default()
        };
        let (script, agents) = (Arc::clone(self), Arc::clone(agents));
        let globals = move |_: &_| {
            let at_once = |work| HostValue::from(script.function_at_once(&agents, work));
            let function = |work| HostValue::from(script.function(Arc::clone(&agents), work));
            [
                ("__log", at_once(Self::write)),
                ("__open", at_once(Self::open)),
                ("__answer", at_once(Self::answer)),
                ("__stop", at_once(Self::stop)),
                ("__take", at_once(Self::take)),
                ("__emit", at_once(Self::emit)),
                ("__question", function(Self::question)),
                ("__next", function(Self::next)),
                ("__mcp", function(Self::mcp)),
                ("__tool", function(Self::tool)),
                ("__ask", function(Self::ask)),
                ("__agents", function(Self::agents)),
                ("__sessions", function(Self::sessions)),
                ("__result", function(Self::result)),
                ("__sleep", function(Self::sleep)),
            ]
        };
        Runtime::make()
            .extension(Prelude)
            .globals(globals)
            .limits(limits)
    }

    /// An asynchronous function of the server. Its first argument, where it was called, is taken off.
    fn function(self: &Arc<Self>, agents: Arc<Agents>, work: Function) -> HostFunction {
        let script = Arc::clone(self);
        HostFunction::new_async(move |args, _| {
            let mut args = args.iter().map(|arg| arg.to_json().unwrap_or_default());
            let at = args.next().unwrap_or_default();
            let work = work(Arc::clone(&agents), Arc::clone(&script), args.collect());
            let script = Arc::clone(&script);
            async move {
                match work.await {
                    Ok(mut value) => {
                        // Before a script can filter or transform an answer, question or event.
                        crate::mask::value(&mut value);
                        Ok(HostValue::from_json(&value))
                    }
                    Err(error) => {
                        let mut message = format!("{error:#}");
                        crate::mask::text(&mut message);
                        script.failed(&message, at.as_str().unwrap_or_default());
                        Err(HostError::located("Error", message))
                    }
                }
            }
        })
    }

    /// One the program does not wait for, called where it runs.
    fn function_at_once(self: &Arc<Self>, agents: &Arc<Agents>, work: AtOnce) -> HostFunction {
        let (script, agents) = (Arc::clone(self), Arc::clone(agents));
        HostFunction::new(move |args, _| {
            let args = args.iter().map(|arg| arg.to_json().unwrap_or_default());
            let done = work(&agents, &script, args.collect());
            done.map(|value| HostValue::from_json(&value))
                .map_err(|error| HostError::located("Error", format!("{error:#}")))
        })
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

    fn tool(agents: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [name, request, keep_value] = arguments(args);
            let name = name.as_str().context("Give a tool name.")?;
            let _waits = script.waits(format!("tools.{name}()"));
            let text = match name {
                crate::server::ASK_AGENT => {
                    let answer = script.prompt(agents, request, None).await?;
                    let result = crate::server::answer_result(Ok(answer));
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
                        .child(&agents, serde_json::from_value(request)?)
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
                        .invoke(name, Some(args), script.cwd.as_deref())
                        .await
                        .map_err(|e| anyhow!("{}", e.message))??
                }
            };
            Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
        })
    }

    async fn child(&self, agents: &Arc<Agents>, request: RunScript) -> Result<Value> {
        let (child, started) = open(
            agents,
            request,
            self.client.clone(),
            self.cwd.clone(),
            Some(self.id.clone()),
        )
        .await?;
        // A parent that stops waiting owns only the programs it started.
        struct Guard<'a>(&'a Script);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if !self.0.is_over() {
                    self.0.cancel();
                }
            }
        }
        let _guard = started.then(|| Guard(&child));
        child
            .follow(&ScriptUser {
                script: self,
                program: None,
            })
            .await;
        child.value()
    }

    fn ask(agents: Arc<Agents>, script: Arc<Self>, args: Vec<Value>) -> Work {
        Box::pin(async move {
            let [request, handler] = arguments(args);
            script
                .prompt(agents, request, handler.as_u64())
                .await?
                .describe()
        })
    }

    /// The program has a `handler` for the questions, or else they go to a client.
    async fn prompt(
        self: &Arc<Self>,
        agents: Arc<Agents>,
        mut request: Value,
        handler: Option<u64>,
    ) -> Result<crate::server::Asking> {
        // Dropped with the prompt, or here, it ends the handler.
        let program = handler.and_then(|id| self.lock().handlers.get_mut(&id)?.sender.take());
        let fields = request.as_object_mut();
        let fields = fields.context("`ask` takes an object, such as {agent, prompt}.")?;
        if let Some(own) = &self.cwd {
            let cwd = fields.get("cwd").and_then(Value::as_str);
            let cwd = cwd.map_or_else(|| own.clone(), |cwd| own.join(cwd));
            fields.insert("cwd".into(), json!(cwd));
        }
        let agent = fields.get("agent").and_then(Value::as_str);
        let agent = agent.unwrap_or("a picked agent").to_owned();
        let prompt = fields.get("prompt").and_then(Value::as_str);
        let label = format!("{agent}, \"{}\"", start_of(prompt.unwrap_or_default()));
        let request = serde_json::from_value(request).context("ask")?;

        // In a task of its own: it goes on while the program computes, and can be stopped then.
        let script = Arc::clone(self);
        let asking = tokio::spawn(async move {
            let caller = Caller {
                client: script.client.clone(),
                script: Some(script.id.clone()),
                task: None,
            };
            let user = ScriptUser {
                script: &script,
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

    /// Remember where the call was that failed with `message`.
    fn failed(&self, message: &str, stack: &str) {
        let frame = stack.lines().find(|line| line.contains(PROGRAM));
        let frame = frame.unwrap_or_default().to_owned();
        let mut state = self.lock();
        if state.failed.len() == FAILED_CALLS {
            state.failed.pop_front();
        }
        state.failed.push_back((message.to_owned(), frame));
        drop(state);
        self.tell(&format!("Error: {message}"));
    }

    /// An error with the line of the program it is about.
    fn explain(&self, error: &Diagnostic) -> String {
        match &error.kind {
            DiagnosticKind::ResultLimitExceeded => {
                return format!("The result is over {} MB: return less.", RESULT_BYTES >> 20);
            }
            DiagnosticKind::MemoryLimitExceeded => {
                return format!(
                    "The program has used over {} MB of memory.",
                    HEAP_BYTES >> 20
                );
            }
            _ => {}
        }
        let message = error.message_lossy();
        let is_ours = |line: &&str| {
            let line = line.trim_start();
            line.starts_with("at ") && line.contains(&format!("{PRELUDE}:"))
        };
        let lines = message.lines().filter(|line| !is_ours(line));
        let mut message = lines.collect::<Vec<_>>().join("\n");
        if !message.contains(PROGRAM) {
            // The error of a promise only knows where it was awaited.
            let state = self.lock();
            let mut failed = state.failed.iter().rev();
            if let Some((_, frame)) = failed.find(|(text, _)| message.contains(text.as_str())) {
                message.push_str(&format!("\n{frame}"));
            }
        }
        // A syntax error shows its line itself.
        let line = message
            .split_once(&format!("{PROGRAM}:"))
            .and_then(|(_, at)| {
                let number: String = at.chars().take_while(char::is_ascii_digit).collect();
                let line = self
                    .code
                    .lines()
                    .nth(number.parse::<usize>().ok()?.checked_sub(1)?)?;
                Some(format!("\n\n> {number} | {}", cut(line, 200)))
            });
        if let Some(line) = line.filter(|_| !message.contains("\n> ")) {
            message.push_str(&line);
        }
        message.trim_end().to_owned()
    }

    /// End it and its prompts.
    pub fn cancel(&self) {
        self.cancelled.send_replace(true);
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

    pub fn is_over(&self) -> bool {
        self.lock().end.is_some()
    }

    fn outcome(&self, outcome: &Outcome) -> (How, Result<Value, String>) {
        for warning in &outcome.warnings {
            self.log(&self.explain(warning));
        }
        match outcome.json() {
            Ok(value) => (How::Finished, Ok(value)),
            Err(error) => (How::Failed, Err(self.explain(&error))),
        }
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
        loop {
            let (news, new) = {
                let state = self.lock();
                if state.end.is_some() {
                    return;
                }
                let new = state
                    .questions
                    .iter()
                    .filter(|(id, _)| !asked.contains(*id));
                let new = new.map(|(id, open)| (*id, open.asker.clone(), open.question.clone()));
                (state.news.clone(), new.collect::<Vec<_>>())
            };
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
        let how = state.end.as_ref().map(|end| end.how);
        let time = |time: &DateTime<Local>| time.to_rfc3339_opts(SecondsFormat::Secs, false);
        let mut about = json!({
            "id": self.id,
            "state": match how {
                None => "running",
                Some(How::Finished) => "finished",
                Some(How::Failed) => "failed",
                Some(How::Cancelled) => "cancelled",
            },
            "since": time(&self.since),
            "code": start_of(&self.code),
        });
        if let Some(name) = &self.name {
            about["name"] = json!(name);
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
        if let Some(line) = state.log.lines.back() {
            about["last_log"] = json!(cut(line, 500));
        }
        about
    }
}

type Work = Pin<Box<dyn Future<Output = Result<Value>> + Send>>;
type AtOnce = fn(&Agents, &Script, Vec<Value>) -> Result<Value>;
type Function = fn(Arc<Agents>, Arc<Script>, Vec<Value>) -> Work;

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
    /// Stays open until the program or a client answers it: nobody else says yes or no.
    async fn ask(&self, asker: &Asker, question: &Question) -> Option<Value> {
        if let Some(answer) = self.ask_program(asker, question).await {
            return Some(answer);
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
