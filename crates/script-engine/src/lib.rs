//! Run JavaScript or erasable TypeScript with the functions supplied for this run.
#![forbid(unsafe_code)]

pub mod saved;

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use async_channel::{Receiver, Sender};
use futures_lite::future;
use psychoscript::{
    CompileOptions, Diagnostic, DiagnosticKind, HostError, HostFunction, HostValue, Limits,
    Program, ProgramOptions, Runtime,
};
use serde_json::Value;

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
    fn with_calls(&self, names: Vec<String>) -> Result<Runtime> {
        if names.is_empty() {
            return Ok(self.runtime.clone());
        }
        let mut calls = self.calls.lock().expect("host calls");
        if calls.names != names {
            let mut source = String::from("return {");
            for (index, name) in names.iter().enumerate() {
                let key = serde_json::to_string(name)?;
                source.push_str(&format!(
                    "[{key}]: (...args) => __async{index}(new Error().stack, ...args),"
                ));
            }
            source.push('}');
            let module = self
                .runtime
                .compile_module(&source, CALLS)
                .map_err(|error| anyhow!("{}", error.message_lossy()))?;
            calls.runtime = self.runtime.clone().boot_modules([module]);
            calls.names = names;
        }
        Ok(calls.runtime.clone())
    }
}

/// Reported as they happen, including errors the program may catch.
pub enum Event<'a> {
    CallFailed(&'a str),
    Warning(&'a str),
}

/// The host registers its functions directly. Each closure sees only JSON and its own host state.
pub struct Bindings {
    pub prelude: Prelude,
    pub constants: Vec<(String, Value)>,
    functions: Vec<(String, HostFunction)>,
    async_names: Vec<String>,
    diagnostics: Arc<Diagnostics>,
}

impl Bindings {
    pub fn new(notify: impl Fn(Event<'_>) + Send + Sync + 'static) -> Self {
        Self {
            prelude: Prelude::default(),
            constants: Vec::new(),
            functions: Vec::new(),
            async_names: Vec::new(),
            diagnostics: Arc::new(Diagnostics {
                notify: Box::new(notify),
                failed: Mutex::default(),
            }),
        }
    }

    pub fn function(
        &mut self,
        name: &str,
        call: impl Fn(Vec<Value>) -> Result<Value> + Send + Sync + 'static,
    ) {
        let function = HostFunction::new(move |args, _| {
            let args = args.iter().map(|arg| arg.to_json().unwrap_or_default());
            call(args.collect())
                .map(|value| HostValue::from_json(&value))
                .map_err(|error| HostError::located("Error", format!("{error:#}")))
        });
        self.functions.push((name.to_owned(), function));
    }

    /// The callback gets all JavaScript arguments. The engine records the call site for errors.
    pub fn async_function<F>(
        &mut self,
        name: &str,
        call: impl Fn(Vec<Value>) -> F + Send + Sync + 'static,
    ) where
        F: Future<Output = Result<Value>> + Send + 'static,
    {
        let diagnostics = Arc::clone(&self.diagnostics);
        let function = HostFunction::new_async(move |args, _| {
            let mut args = args.iter().map(|arg| arg.to_json().unwrap_or_default());
            let at = args.next().unwrap_or_default();
            let work = call(args.collect());
            let diagnostics = Arc::clone(&diagnostics);
            async move {
                match work.await {
                    Ok(value) => Ok(HostValue::from_json(&value)),
                    Err(error) => {
                        let message = format!("{error:#}");
                        diagnostics.failed(&message, at.as_str().unwrap_or_default());
                        Err(HostError::located("Error", message))
                    }
                }
            }
        });
        let index = self.async_names.len();
        self.async_names.push(name.to_owned());
        self.functions.push((format!("__async{index}"), function));
    }
}

/// Compile before the host announces the run or starts any work.
pub fn prepare(code: Arc<str>, bindings: Bindings) -> Result<Prepared> {
    let Bindings {
        prelude,
        constants,
        functions,
        async_names,
        diagnostics,
    } = bindings;
    let limits = Limits {
        max_heap_bytes: Some(HEAP_BYTES),
        max_result_bytes: Some(RESULT_BYTES),
        ..Limits::default()
    };
    let runtime = prelude
        .with_calls(async_names)?
        .globals(move |_| functions.clone())
        .limits(limits);
    let source = Source {
        code,
        prelude: prelude.name,
        diagnostics,
    };
    let options = CompileOptions::new().typescript(true);
    let compiled = runtime
        .compile_with(&source.code, &options)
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
    notify: Box<dyn Fn(Event<'_>) + Send + Sync>,
    failed: Mutex<VecDeque<(String, String)>>,
}

struct Source {
    code: Arc<str>,
    prelude: String,
    diagnostics: Arc<Diagnostics>,
}

impl Diagnostics {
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
