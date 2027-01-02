//! Only this worker promotes waiters. The list lock is never held while reading
//! files or running JavaScript. Dropping a Listed removes either kind of entry.

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use agentpool_core::services::agent::Lobby;
use agentpool_core::shared_server::SharedState;
use anyhow::{Context as _, Result, anyhow, ensure};
use futures_util::FutureExt as _;
use script_engine::saved::Decision;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{Entry, Listed, Prompts};
use crate::{agent::User, machine, mask, saved};

pub(crate) const DEFAULT: &str = include_str!("../queue.ts");

/// Re-check the queue while prompts wait, as `machine` (memory, load, pressure) changes.
const RECHECK_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WaitState {
    Queued(usize),
    Granted,
    ShutDown,
}

#[derive(Default)]
pub(super) enum Phase {
    /// Still checking steering or waiting for an earlier turn in its own session.
    #[default]
    Pending,
    /// Waiting in the server-wide prompt queue for a place.
    Waiting(watch::Sender<WaitState>),
    /// Admitted to run.
    Running,
}

pub(super) struct QueueError {
    /// `(name, source)` of the user program that caused this error, or `None` for a worker error.
    cause: Option<(String, String)>,
    message: String,
}

#[derive(Clone)]
struct CompiledProgram {
    name: String,
    source: String,
    decision: Arc<Decision>,
}

type ChoiceOutcome = (
    Option<CompiledProgram>,
    std::result::Result<Option<u64>, (Option<(String, String)>, String)>,
);

impl Entry {
    fn summary(&self, id: u64, app_waiting: bool) -> Value {
        let mut item = json!({
            "id": id,
            "agent": self.agent,
            "prompt": self.start,
            "cwd": self.cwd,
            "seconds": self.phase_since.elapsed().as_secs(),
        });
        let model = self
            .record
            .lock()
            .model
            .clone()
            .or_else(|| self.model.clone());
        if let Some(model) = model {
            item["model"] = json!(model);
        }
        if let Some(client) = &self.caller.client {
            item["client"] = json!(client);
        }
        if let Some(script) = &self.caller.script {
            item["script"] = json!(script);
        }
        if matches!(self.phase, Phase::Running) {
            item["waits_for_answer"] = json!(self.waiting.is_some() || app_waiting);
        }
        item
    }
}

impl<U: User> Listed<'_, U> {
    /// Wait for a place in the server-wide prompt queue before starting the turn.
    /// Returns `false` if the server is shutting down. Idempotent if already admitted.
    pub(crate) async fn admit_turn(&self) -> bool {
        let mut place = {
            let mut state = self.prompts.lock();
            if state.shutting_down {
                return false;
            }
            let Some(entry) = state.entries.get_mut(&self.id) else {
                return false;
            };
            if matches!(entry.phase, Phase::Running) {
                return true;
            }
            if entry.bypass {
                entry.phase = Phase::Running;
                entry.phase_since = Instant::now();
                state.generation += 1;
                return true;
            }
            if entry.session.is_none()
                && let Some(session) = &entry.requested_session
            {
                entry.session = Some(session.clone());
            }
            let (send, place) = watch::channel(WaitState::Queued(0));
            entry.phase = Phase::Waiting(send);
            entry.phase_since = Instant::now();
            state.generation += 1;
            place
        };
        self.prompts.changed.send_replace(());
        let mut reported = false;
        while place.changed().await.is_ok() {
            match *place.borrow_and_update() {
                WaitState::Queued(number) if number > 0 => {
                    self.user.progress(&format!("Queued, place {number}"));
                    reported = true;
                }
                WaitState::Queued(_) => {}
                WaitState::Granted => {
                    if reported {
                        self.user.progress("Starting");
                    }
                    return true;
                }
                WaitState::ShutDown => return false,
            }
        }
        if *place.borrow() == WaitState::Granted {
            if reported {
                self.user.progress("Starting");
            }
            return true;
        }
        false
    }
}

impl Prompts {
    pub(crate) fn start(folder: PathBuf, lobby: Arc<Lobby>) -> Arc<Self> {
        Self::start_with(Some(lobby), move |compiled, waiting, running| {
            choose(&folder, compiled, waiting, running)
        })
    }

    fn start_with<F>(lobby: Option<Arc<Lobby>>, decider: F) -> Arc<Self>
    where
        F: Fn(Option<CompiledProgram>, Vec<Value>, Vec<Value>) -> ChoiceOutcome
            + Send
            + Sync
            + 'static,
    {
        let prompts = Arc::new(Self::default());
        let mut changed = prompts.changed.subscribe();
        let weak = Arc::downgrade(&prompts);
        let decider = Arc::new(decider);
        tokio::spawn(async move {
            let mut compiled: Option<CompiledProgram> = None;
            let mut waiting = false;
            loop {
                tokio::select! {
                    result = changed.changed() => if result.is_err() { break },
                    () = tokio::time::sleep(RECHECK_INTERVAL), if waiting => {}
                }
                let Some(prompts) = weak.upgrade() else {
                    break;
                };
                match AssertUnwindSafe(prompts.decide(lobby.as_deref(), &decider, &mut compiled))
                    .catch_unwind()
                    .await
                {
                    Ok(still_waiting) => waiting = still_waiting,
                    Err(_) => {
                        prompts.fail_open(None, "Queue worker panicked.".into());
                        waiting = false;
                    }
                }
            }
        });
        prompts
    }

    async fn decide<F>(
        &self,
        lobby: Option<&Lobby>,
        decider: &Arc<F>,
        compiled: &mut Option<CompiledProgram>,
    ) -> bool
    where
        F: Fn(Option<CompiledProgram>, Vec<Value>, Vec<Value>) -> ChoiceOutcome
            + Send
            + Sync
            + 'static,
    {
        loop {
            let app_waiting: HashSet<(String, String)> = lobby
                .map(|lobby| {
                    lobby
                        .list()
                        .into_iter()
                        .filter(|s| s.state == SharedState::Waiting)
                        .map(|s| (s.agent, s.session))
                        .collect()
                })
                .unwrap_or_default();
            let (generation, waiting, running) = {
                let state = self.lock();
                if state.shutting_down
                    || !state
                        .entries
                        .values()
                        .any(|e| matches!(e.phase, Phase::Waiting(_)))
                {
                    return false;
                }
                let mut waiting = Vec::new();
                let mut running = Vec::new();
                for (&id, entry) in &state.entries {
                    match entry.phase {
                        Phase::Waiting(_) => waiting.push(entry.summary(id, false)),
                        Phase::Running => {
                            let in_app = entry.session.as_ref().is_some_and(|session| {
                                app_waiting.contains(&(entry.agent.clone(), session.clone()))
                            });
                            running.push(entry.summary(id, in_app));
                        }
                        Phase::Pending => {}
                    }
                }
                (state.generation, waiting, running)
            };
            let prev = compiled.clone();
            let decider_call = Arc::clone(decider);
            let outcome =
                tokio::task::spawn_blocking(move || decider_call(prev, waiting, running)).await;
            let result = match outcome {
                Ok((next_compiled, result)) => {
                    *compiled = next_compiled;
                    result
                }
                Err(error) => Err((None, format!("Queue worker failed: {error}"))),
            };
            let mut state = self.lock();
            if state.shutting_down {
                return false;
            }
            match result {
                Ok(choice) => {
                    if state.generation != generation {
                        // Lists changed while the program ran; ask again on the current state.
                        continue;
                    }
                    state.error = None;
                    match choice {
                        Some(id) => {
                            if let Some(entry) = state.entries.get_mut(&id)
                                && let Phase::Waiting(sender) =
                                    std::mem::replace(&mut entry.phase, Phase::Running)
                            {
                                let _ = sender.send(WaitState::Granted);
                                entry.phase_since = Instant::now();
                                state.generation += 1;
                            }
                        }
                        None => {
                            let mut place = 0;
                            for entry in state.entries.values() {
                                if let Phase::Waiting(sender) = &entry.phase {
                                    place += 1;
                                    sender.send_if_modified(|old| {
                                        let next = WaitState::Queued(place);
                                        let different = *old != next;
                                        *old = next;
                                        different
                                    });
                                }
                            }
                            return place > 0;
                        }
                    }
                }
                Err((cause, message)) => {
                    drop(state);
                    self.fail_open(cause, message);
                    return false;
                }
            }
        }
    }

    fn fail_open(&self, cause: Option<(String, String)>, mut message: String) {
        mask::text(&mut message);
        let mut state = self.lock();
        state.error = Some(QueueError { cause, message });
        let mut released = false;
        for entry in state.entries.values_mut() {
            // Those that still wait for their session come here later.
            if let Phase::Waiting(sender) = &entry.phase {
                let _ = sender.send(WaitState::Granted);
                entry.phase = Phase::Running;
                entry.phase_since = Instant::now();
                released = true;
            }
        }
        if released {
            state.generation += 1;
        }
    }

    /// Current queue error, if the program that caused it is still the active queue program.
    /// If the file was changed or removed, clears the stale error immediately.
    pub(crate) fn queue_error(&self, folder: &Path) -> Option<String> {
        let (cause, message) = {
            let state = self.lock();
            let err = state.error.as_ref()?;
            (err.cause.clone(), err.message.clone())
        };
        let Some((err_name, err_source)) = cause else {
            return Some(message);
        };
        let still_same = matches!(
            saved::queue(folder.to_path_buf()),
            Ok(Some((name, program))) if name == err_name && program.source == err_source
        );
        if still_same {
            return Some(message);
        }
        let mut state = self.lock();
        if state
            .error
            .as_ref()
            .and_then(|err| err.cause.as_ref())
            .is_some_and(|(n, s)| n == &err_name && s == &err_source)
        {
            state.error = None;
        }
        None
    }

    /// Reject all current and future waiters and cancel running prompts on server shutdown.
    pub(crate) fn shut_down(&self) {
        let mut state = self.lock();
        state.shutting_down = true;
        for entry in state.entries.values_mut() {
            entry.record.lock().ask();
            entry.cancel.notify_one();
            if let Phase::Waiting(sender) = std::mem::replace(&mut entry.phase, Phase::Pending) {
                let _ = sender.send(WaitState::ShutDown);
            }
        }
        drop(state);
        self.changed.send_replace(());
    }
}

fn choose(
    folder: &Path,
    mut cached: Option<CompiledProgram>,
    waiting: Vec<Value>,
    running: Vec<Value>,
) -> ChoiceOutcome {
    let found = match saved::queue(folder.to_path_buf()) {
        Ok(found) => found,
        Err(error) => return (cached, Err((None, format!("{error:#}")))),
    };
    let (name, cause, decision): (String, Option<(String, String)>, Arc<Decision>) = match found {
        Some((name, program)) => {
            let cause = Some((name.clone(), program.source.clone()));
            let decision = match &cached {
                Some(prev) if prev.name == name && prev.source == program.source => {
                    Arc::clone(&prev.decision)
                }
                _ => match Decision::compile(program.source.clone())
                    .with_context(|| format!("Queue program `{name}`"))
                {
                    Ok(decision) => {
                        let decision = Arc::new(decision);
                        cached = Some(CompiledProgram {
                            name: name.clone(),
                            source: program.source,
                            decision: Arc::clone(&decision),
                        });
                        decision
                    }
                    Err(error) => return (None, Err((cause, format!("{error:#}")))),
                },
            };
            (name, cause, decision)
        }
        None => {
            cached = None;
            match default_decision() {
                Ok(decision) => ("default".into(), None, decision),
                Err(error) => return (None, Err((None, format!("{error:#}")))),
            }
        }
    };
    let result = run_decision(&name, &decision, &waiting, &running)
        .map_err(|error| (cause, format!("{error:#}")));
    (cached, result)
}

fn run_decision(
    name: &str,
    decision: &Decision,
    waiting: &[Value],
    running: &[Value],
) -> Result<Option<u64>> {
    let mut input = json!({
        "waiting": waiting,
        "running": running,
        "machine": machine::snapshot(),
    });
    mask::value(&mut input);
    let answer = decision
        .run(input)
        .with_context(|| format!("Queue program `{name}`"))?;
    if answer.is_null() {
        return Ok(None);
    }
    let id = answer
        .get("id")
        .and_then(Value::as_u64)
        .or_else(|| answer.as_u64());
    ensure!(
        id.is_some_and(|id| waiting.iter().any(|entry| entry["id"].as_u64() == Some(id))),
        "Queue program `{name}` must return a waiting prompt, its id or nothing."
    );
    Ok(id)
}

fn default_decision() -> Result<Arc<Decision>> {
    static DEFAULT_PROGRAM: OnceLock<Result<Arc<Decision>, String>> = OnceLock::new();
    DEFAULT_PROGRAM
        .get_or_init(|| {
            Decision::compile(DEFAULT.to_owned())
                .map(Arc::new)
                .map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map(Arc::clone)
        .map_err(|e| anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::agent::{Asker, Prompt};
    use crate::prompts::Caller;
    use crate::questions::Question;
    use crate::record::Shared;

    struct Noop;
    impl User for Noop {
        async fn ask(&self, _: &Asker, _: &Question) -> Option<Value> {
            None
        }
        fn progress(&self, _: &str) {}
    }

    fn blank_prompt() -> Prompt {
        Prompt {
            text: "hello".into(),
            files: Vec::new(),
            cwd: PathBuf::from("/tmp"),
            worktree: None,
            session: None,
            title: None,
            fork: None,
            delivery: None,
            options: BTreeMap::new(),
            setup: Default::default(),
            tool: None,
            caller: Caller::default(),
            record: Shared::default(),
            viewed: None,
        }
    }

    #[test]
    fn default_handles_missing_machine_fields_and_low_memory() {
        let decision = default_decision().unwrap();
        let waiting = json!([
            {"id": 1, "agent": "fake", "prompt": "a", "cwd": "/tmp", "seconds": 0},
            {"id": 2, "agent": "fake", "prompt": "b", "cwd": "/tmp", "seconds": 0},
        ]);
        let out = decision
            .run(json!({"waiting": waiting, "running": [], "machine": {}}))
            .unwrap();
        assert_eq!(out["id"], 1);

        let low = json!({"memory": {"total": 1000, "available": 50}});
        let out = decision
            .run(json!({"waiting": waiting, "running": [], "machine": low}))
            .unwrap();
        assert_eq!(out["id"], 1);

        let running = json!([{"id": 1, "agent": "fake", "prompt": "a", "cwd": "/tmp", "seconds": 1, "waits_for_answer": false}]);
        let out = decision
            .run(json!({"waiting": waiting, "running": running, "machine": low}))
            .unwrap();
        assert!(out.is_null(), "{out}");
    }

    #[tokio::test]
    async fn worker_panic_releases_waiters_and_keeps_working() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_in = Arc::clone(&calls);
        let prompts = Prompts::start_with(None, move |compiled, waiting, _running| {
            if calls_in.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("simulated worker panic");
            }
            let first = waiting.first().and_then(|w| w["id"].as_u64());
            (compiled, Ok(first))
        });

        // First waiter hits the panic and must be released (fail open) with the error recorded.
        let p = blank_prompt();
        {
            let listed = prompts.add("fake".into(), &p, &Noop);
            let admitted = tokio::time::timeout(Duration::from_secs(2), listed.admit_turn())
                .await
                .expect("waiter hung after worker panic");
            assert!(admitted);
        }
        assert!(
            prompts
                .queue_error(Path::new("/nonexistent"))
                .is_some_and(|e| e.contains("Queue worker failed")),
            "expected worker panic error"
        );

        // Second waiter must still be served by the surviving worker and clear the error.
        let listed = prompts.add("fake".into(), &p, &Noop);
        let admitted = tokio::time::timeout(Duration::from_secs(2), listed.admit_turn())
            .await
            .expect("worker stopped after panic");
        assert!(admitted);
        assert!(prompts.queue_error(Path::new("/nonexistent")).is_none());
    }

    #[tokio::test]
    async fn shut_down_rejects_current_and_future_waiters() {
        let prompts =
            Prompts::start_with(None, |compiled, _waiting, _running| (compiled, Ok(None)));
        let p = blank_prompt();

        let p_ref = Arc::clone(&prompts);
        let waiter = tokio::spawn(async move {
            let p = blank_prompt();
            let listed = p_ref.add("fake".into(), &p, &Noop);
            listed.admit_turn().await
        });
        // Wait until the waiter is queued.
        for _ in 0..50 {
            if prompts
                .describe()
                .first()
                .is_some_and(|e| e["queued"] == true)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        prompts.shut_down();
        let granted = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter hung on shutdown")
            .unwrap();
        assert!(!granted, "shutdown must not look like a granted place");

        // Any future waiter after shutdown returns false immediately without waiting.
        let listed = prompts.add("fake".into(), &p, &Noop);
        let later = tokio::time::timeout(Duration::from_secs(1), listed.admit_turn())
            .await
            .expect("post-shutdown waiter hung");
        assert!(!later);
    }

    #[tokio::test]
    async fn measure_queue_overhead_with_ten_scripts() {
        let dir = tempfile::tempdir().unwrap();
        let scripts = dir.path().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        for i in 0..9 {
            std::fs::write(
                scripts.join(format!("helper-{i}.ts")),
                format!(
                    "export const meta = {{ about: 'Helper {i}' }}\nexport default function(args) {{ return args }}\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(scripts.join("queue.ts"), DEFAULT).unwrap();

        let (lobby, _demands) = Lobby::new();
        let prompts = Prompts::start(scripts, Arc::new(lobby));
        let prompt = blank_prompt();

        // Warm up compilation once.
        {
            let listed = prompts.add("fake".into(), &prompt, &Noop);
            assert!(listed.admit_turn().await);
        }

        let n = 100u32;
        let t0 = Instant::now();
        for _ in 0..n {
            let listed = prompts.add("fake".into(), &prompt, &Noop);
            assert!(listed.admit_turn().await);
        }
        let elapsed = t0.elapsed();
        eprintln!(
            "uncontended admit_turn with 10 scripts in folder: {:?} total for {n}, {:?}/prompt",
            elapsed,
            elapsed / n
        );
    }
}
