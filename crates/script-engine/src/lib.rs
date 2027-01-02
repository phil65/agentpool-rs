//! Run JavaScript or erasable TypeScript with the functions supplied for this run.
#![forbid(unsafe_code)]

pub mod saved;
mod visits;

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, anyhow};
use async_channel::{Receiver, Sender};
use futures_lite::future;
use psychoscript::{
    CompileOptions, Diagnostic, DiagnosticKind, HostError, HostFunction, HostValue, Limits,
    Program, ProgramOptions, Runtime,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

const HEAP_BYTES: u64 = 256 << 20;
const RESULT_BYTES: usize = 16 << 20;
const FAILED_CALLS: usize = 100;
const PROGRAM: &str = "<program>";
const CALLS: &str = "<host calls>";

/// A host can compile its helpers once and share the boot image between runs.
/// The helpers run before host functions are installed and return an object of globals.
#[derive(Clone, Default)]
pub struct Prelude {
    runtime: Runtime,
    name: String,
    calls: Arc<Mutex<Calls>>,
}

#[derive(Default)]
struct Calls {
    names: Vec<String>,
    probe: Option<String>,
    runtime: Runtime,
}

impl Prelude {
    pub fn compile(name: &str, source: &str) -> Result<Self> {
        let runtime = Runtime::make();
        let module = runtime
            .compile_module(source, name)
            .map_err(|error| anyhow!("{}", error.message_lossy()))?;
        Ok(Self {
            runtime: runtime.boot_modules([module]),
            name: name.to_owned(),
            calls: Arc::default(),
        })
    }

    // An async error may point only to its await, and the interpreter's call site can
    // be inside a helper. Capture the stack at the call without reserving a JS argument.
    // Share the wrappers and boot image for repeated runs with the same functions.
    fn with_calls(&self, names: Vec<String>, probe: Option<String>) -> Result<Runtime> {
        if names.is_empty() {
            return Ok(self.runtime.clone());
        }
        let mut calls = self.calls.lock().expect("host calls");
        if calls.names != names || calls.probe != probe {
            let mut source = String::new();
            let stack = if let Some(key) = &probe {
                source.push_str(&format!("const report = (s,i,p) => {key}report(s,i,p);"));
                source.push_str(include_str!("probes.js"));
                source.push_str(&format!("return {{{key}: probes,"));
                "capture(new Error().stack)"
            } else {
                source.push_str("return {");
                "new Error().stack"
            };
            let private = probe.as_deref().unwrap_or("__");
            for (index, name) in names.iter().enumerate() {
                let key = serde_json::to_string(name)?;
                source.push_str(&format!(
                    "[{key}]: (...args) => {private}host{index}({stack}, ...args),"
                ));
            }
            source.push('}');
            let module = self
                .runtime
                .compile_module(&source, CALLS)
                .map_err(|error| anyhow!("{}", error.message_lossy()))?;
            calls.runtime = self.runtime.clone().boot_modules([module]);
            calls.names = names;
            calls.probe = probe;
        }
        Ok(calls.runtime.clone())
    }
}

/// A control point that led to a host call. Columns count UTF-16 code units.
#[derive(Clone, Copy, Debug)]
pub struct Point<'a> {
    pub site: (u32, u32),
    pub visit: u64,
    pub parent: Option<u64>,
    pub step: &'a str,
}

/// Reported as they happen, including errors the program may catch.
pub enum Event<'a> {
    Source {
        source_hash: &'a str,
    },
    Visit {
        point: Point<'a>,
        function: Option<&'a str>,
        via: &'a str,
        args: Option<&'a [Value]>,
    },
    Branch(Point<'a>),
    Round(Point<'a>),
    Catch(Point<'a>),
    CallStarted {
        id: u64,
        name: &'a str,
        /// One-based line and column of the nearest program frame, when present.
        site: Option<(u32, u32)>,
        args: &'a [Value],
        visit: Option<u64>,
        parent: Option<u64>,
        step: Option<&'a str>,
    },
    CallEnded {
        id: u64,
        result: Result<&'a Value, &'a str>,
    },
    CallFailed(&'a str),
    Warning(&'a str),
}

/// The host registers its functions directly. Each closure sees only JSON and its own host state.
pub struct Bindings {
    pub prelude: Prelude,
    pub constants: Vec<(String, Value)>,
    functions: Vec<(String, HostFunction)>,
    wrapped: Vec<String>,
    diagnostics: Arc<Diagnostics>,
}

impl Bindings {
    pub fn new(notify: impl Fn(Event<'_>) + Send + Sync + 'static) -> Self {
        Self::with_events(notify, false)
    }

    /// Also report each call. Ordinary bindings skip stack capture for synchronous
    /// calls and only inspect async stacks on errors.
    pub fn traced(notify: impl Fn(Event<'_>) + Send + Sync + 'static) -> Self {
        Self::with_events(notify, true)
    }

    fn with_events(notify: impl Fn(Event<'_>) + Send + Sync + 'static, tracing: bool) -> Self {
        Self {
            prelude: Prelude::default(),
            constants: Vec::new(),
            functions: Vec::new(),
            wrapped: Vec::new(),
            diagnostics: Arc::new(Diagnostics {
                notify: Box::new(notify),
                tracing,
                steps: OnceLock::new(),
                next: AtomicU64::new(1),
                failed: Mutex::default(),
            }),
        }
    }

    fn wrap(&mut self, name: &str, function: HostFunction) {
        let index = self.wrapped.len();
        self.wrapped.push(name.to_owned());
        self.functions.push((format!("__host{index}"), function));
    }

    pub fn function(
        &mut self,
        name: &str,
        call: impl Fn(Vec<Value>) -> Result<Value> + Send + Sync + 'static,
    ) {
        let diagnostics = Arc::clone(&self.diagnostics);
        let label = name.to_owned();
        let function = HostFunction::new(move |args, _| {
            let mut args = args.iter().map(|arg| arg.to_json().unwrap_or_default());
            if !diagnostics.tracing {
                return call(args.collect())
                    .map(|value| HostValue::from_json(&value))
                    .map_err(|error| HostError::located("Error", format!("{error:#}")));
            }
            let at = args.next().unwrap_or_default();
            let args = args.collect::<Vec<_>>();
            let pending = diagnostics.start(&label, at, &args);
            pending.finish(call(args))
        });
        if self.diagnostics.tracing {
            self.wrap(name, function);
        } else {
            self.functions.push((name.to_owned(), function));
        }
    }

    /// The callback gets all JavaScript arguments. The engine records the call site for errors.
    pub fn async_function<F>(
        &mut self,
        name: &str,
        call: impl Fn(Vec<Value>) -> F + Send + Sync + 'static,
    ) where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        self.async_function_with_id(name, move |_, args| call(args));
    }

    /// As above, with the event ID for attaching host-specific details across awaits.
    pub fn async_function_with_id<F>(
        &mut self,
        name: &str,
        call: impl Fn(u64, Vec<Value>) -> F + Send + Sync + 'static,
    ) where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        let diagnostics = Arc::clone(&self.diagnostics);
        let label = name.to_owned();
        let function = HostFunction::new_async(move |args, _| {
            let mut args = args.iter().map(|arg| arg.to_json().unwrap_or_default());
            let at = args.next().unwrap_or_default();
            let args = args.collect::<Vec<_>>();
            let pending = diagnostics.start(&label, at, &args);
            let work = call(pending.id, args);
            async move { pending.finish(work.await) }
        });
        self.wrap(name, function);
    }
}

/// Compile before the host announces the run or starts any work.
pub fn prepare(code: Arc<str>, bindings: Bindings) -> Result<Prepared> {
    compile(code, None, bindings)
}

/// Opt in to visits with traced bindings. Pass the original source twice for
/// inline code, or a saved program's executable `code` and unmodified `source`.
pub fn prepare_with_visits(
    code: Arc<str>,
    source: Arc<str>,
    bindings: Bindings,
) -> Result<Prepared> {
    compile(code, Some(source), bindings)
}

fn compile(code: Arc<str>, written: Option<Arc<str>>, bindings: Bindings) -> Result<Prepared> {
    let Bindings {
        prelude,
        constants,
        mut functions,
        wrapped,
        diagnostics,
    } = bindings;
    let limits = Limits {
        max_heap_bytes: Some(HEAP_BYTES),
        max_result_bytes: Some(RESULT_BYTES),
        ..Limits::default()
    };
    let source = Source {
        code: written.clone().unwrap_or_else(|| Arc::clone(&code)),
        prelude: prelude.name.clone(),
        diagnostics,
    };
    let mut options = CompileOptions::new().typescript(true);
    let mut probe = None;
    let mut executable = Arc::clone(&code);
    if let Some(text) = written.filter(|_| source.diagnostics.tracing) {
        let mut hash = String::with_capacity(64);
        for byte in Sha256::digest(text.as_bytes()) {
            use std::fmt::Write as _;
            let _ = write!(hash, "{byte:02x}");
        }
        (source.diagnostics.notify)(Event::Source { source_hash: &hash });
        let mut reserved = wrapped.clone();
        reserved.extend(constants.iter().map(|(key, _)| key.clone()));
        if !wrapped.is_empty()
            && code.len() <= psychoscript::DEFAULT_MAX_SOURCE_BYTES
            && let Ok(Some(rewrite)) = prelude
                .runtime
                .with_compile_stack(&code, true, || visits::rewrite(&code, &text, &reserved))
        {
            options = options.positions(rewrite.positions);
            // The raw host functions accept the wrapper's private tuple.
            // Keep them out of reach under the same fresh prefix.
            for (index, (name, _)) in functions.iter_mut().enumerate() {
                *name = format!("{}host{index}", rewrite.probe);
            }
            let diagnostics = Arc::clone(&source.diagnostics);
            functions.push((
                format!("{}report", rewrite.probe),
                HostFunction::new(move |args, _| {
                    let tuple = args
                        .iter()
                        .map(|arg| arg.to_json().unwrap_or_default())
                        .collect::<Vec<_>>();
                    if let Some(steps) = diagnostics.steps.get() {
                        visits::report(&tuple, steps, &*diagnostics.notify);
                    }
                    HostValue::Undefined
                }),
            ));
            probe = Some(rewrite.probe);
            executable = rewrite.code.into();
            let _ = source.diagnostics.steps.set(rewrite.steps);
        }
    }
    let runtime = prelude
        .with_calls(wrapped, probe)?
        .globals(move |_| functions.clone())
        .limits(limits);
    let compiled = runtime
        .compile_with(&executable, &options)
        .or_else(|error| {
            // Parser excerpts quote the compiled buffer verbatim. Retry
            // untouched for unsupported syntax or a compiler limit.
            if executable != code {
                runtime.compile_with(&code, &CompileOptions::new().typescript(true))
            } else {
                Err(error)
            }
        })
        .map_err(|error| anyhow!("{}", source.explain(&error)))?;
    let options = ProgramOptions::new().typescript(true).bindings(constants);
    Ok(Prepared {
        program: runtime.program(&compiled, &options),
        source,
    })
}

/// Closing the channel wakes both the interpreter and the caller waiting for the result.
/// Either can be first, even if a single interpreter step blocks the thread indefinitely.
#[derive(Clone)]
pub struct Cancellation {
    send: Sender<()>,
    receive: Receiver<()>,
}

impl Default for Cancellation {
    fn default() -> Self {
        let (send, receive) = async_channel::bounded(1);
        Self { send, receive }
    }
}

impl Cancellation {
    pub fn cancel(&self) {
        self.send.close();
    }

    async fn cancelled(&self) -> Outcome {
        let _ = self.receive.recv().await;
        Outcome::Cancelled
    }
}

#[derive(Debug)]
pub enum Outcome {
    Finished(Value),
    Failed(String),
    Cancelled,
}

/// Created and driven on the script thread, including the drop of outstanding host work.
pub type Execution = Pin<Box<dyn Future<Output = Outcome>>>;

pub struct Prepared {
    program: Program,
    source: Source,
}

impl Prepared {
    /// Start on a dedicated thread. The host supplies its executor (e.g. `futures_lite::future::block_on`)
    /// so even cancellation and cleanup run in its context. Dropping the waiter does not cancel the run.
    pub fn start(
        self,
        name: String,
        cancel: Cancellation,
        block_on: impl FnOnce(Execution) -> Outcome + Send + 'static,
    ) -> Result<impl Future<Output = Outcome>> {
        let (send, receive) = async_channel::bounded(1);
        let stop = cancel.clone();
        std::thread::Builder::new().name(name).spawn(move || {
            let outcome = block_on(Box::pin(async move {
                future::or(stop.cancelled(), self.run()).await
            }));
            let _ = send.try_send(outcome);
        })?;
        Ok(async move {
            future::or(cancel.cancelled(), async {
                receive
                    .recv()
                    .await
                    .unwrap_or_else(|_| Outcome::Failed("The script engine has crashed.".into()))
            })
            .await
        })
    }

    async fn run(self) -> Outcome {
        let Ok(outcome) = self.program.run_async().await else {
            return Outcome::Cancelled;
        };
        for warning in &outcome.warnings {
            (self.source.diagnostics.notify)(Event::Warning(&self.source.explain(warning)));
        }
        match outcome.json() {
            Ok(value) => Outcome::Finished(value),
            Err(error) => Outcome::Failed(self.source.explain(&error)),
        }
    }
}

struct Diagnostics {
    tracing: bool,
    steps: OnceLock<Vec<visits::Step>>,
    next: AtomicU64,
    notify: Box<dyn Fn(Event<'_>) + Send + Sync>,
    failed: Mutex<VecDeque<(String, String)>>,
}

struct Source {
    code: Arc<str>,
    prelude: String,
    diagnostics: Arc<Diagnostics>,
}

struct Pending {
    id: u64,
    stack: Value,
    diagnostics: Arc<Diagnostics>,
    open: bool,
}

impl Pending {
    fn end(&mut self, result: Result<&Value, &str>) {
        if self.open {
            self.open = false;
            (self.diagnostics.notify)(Event::CallEnded {
                id: self.id,
                result,
            });
        }
    }

    fn finish(mut self, result: Result<Value>) -> Result<HostValue, HostValue> {
        match result {
            Ok(value) => {
                self.end(Ok(&value));
                Ok(HostValue::from_json(&value))
            }
            Err(error) => {
                let message = format!("{error:#}");
                self.end(Err(&message));
                self.diagnostics
                    .failed(&message, self.stack.as_str().unwrap_or_default());
                Err(HostError::located("Error", message))
            }
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.end(Err("The call was cancelled."));
    }
}

fn site(stack: &str) -> Option<(u32, u32)> {
    let (_, position) = stack.split_once("<program>:")?;
    let (line, column) = position.split_once(':')?;
    let end = column
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(column.len());
    Some((line.parse().ok()?, column[..end].parse().ok()?))
}

impl Diagnostics {
    fn start(self: &Arc<Self>, name: &str, mut stack: Value, args: &[Value]) -> Pending {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        if self.tracing {
            let point = self
                .steps
                .get()
                .and_then(|steps| visits::capture(&mut stack, steps));
            (self.notify)(Event::CallStarted {
                visit: point.map(|p| p.visit),
                parent: point.and_then(|p| p.parent),
                step: point.map(|p| p.step),
                id,
                name,
                site: stack.as_str().and_then(site),
                args,
            });
        }
        Pending {
            id,
            stack,
            diagnostics: Arc::clone(self),
            open: self.tracing,
        }
    }

    /// Remember where the call was that failed with `message`.
    fn failed(&self, message: &str, stack: &str) {
        let frame = stack.lines().find(|line| line.contains(PROGRAM));
        let frame = frame.unwrap_or_default().to_owned();
        let mut failed = self.failed.lock().expect("failed calls");
        if failed.len() == FAILED_CALLS {
            failed.pop_front();
        }
        failed.push_back((message.to_owned(), frame));
        drop(failed);
        (self.notify)(Event::CallFailed(message));
    }
}

impl Source {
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
        let prelude = format!("{}:", self.prelude);
        let is_ours = |line: &&str| {
            let line = line.trim_start();
            line.starts_with("at ")
                && (line.contains(CALLS) || (!self.prelude.is_empty() && line.contains(&prelude)))
        };
        let lines = message.lines().filter(|line| !is_ours(line));
        let mut message = lines.collect::<Vec<_>>().join("\n");
        if !message.contains(PROGRAM) {
            // The error of a promise only knows where it was awaited.
            let calls = self.diagnostics.failed.lock().expect("failed calls");
            let mut failed = calls.iter().rev();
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
}

/// The last lines of a log are kept.
const LOG_BYTES: usize = 16_000;
pub const LOG_LINE_BYTES: usize = 4_000;
#[derive(Default)]
pub struct Log {
    lines: VecDeque<String>,
    bytes: usize,
    left_out: usize,
}

impl Log {
    pub fn last(&self) -> Option<&str> {
        self.lines.back().map(String::as_str)
    }

    pub fn add(&mut self, line: &str) {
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

    pub fn text(&self) -> String {
        let mut lines: Vec<String> = self.lines.iter().cloned().collect();
        if self.left_out > 0 {
            lines.insert(0, format!("[{} earlier lines are left out]", self.left_out));
        }
        lines.join("\n")
    }
}

pub fn cut(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.to_owned();
    }
    let start = &text[..text.floor_char_boundary(bytes)];
    format!("{start}\n[cut off here: {} bytes in all]", text.len())
}
