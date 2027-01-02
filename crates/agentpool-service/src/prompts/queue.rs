//! Only this worker promotes waiters. The list lock is never held while reading
//! files or running JavaScript. Dropping a Listed removes either kind of entry.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, anyhow, ensure};
use script_engine::saved::Decision;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{Entry, Listed, Prompts};
use crate::{agent::User, machine, mask, saved};

pub(crate) const DEFAULT: &str = include_str!("../queue.ts");

/// Re-check the queue while prompts wait, as `machine` (memory, load, pressure) changes.
const RECHECK_INTERVAL: Duration = Duration::from_secs(2);
/// Read file bytes directly if modified within this window so rapid overwrites under coarse
/// filesystem timestamp ticks cannot hit a stale cache entry.
const RECENT_EDIT_WINDOW: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) enum Phase {
    /// Still checking steering or waiting for an earlier turn in its own session.
    #[default]
    Pending,
    /// Waiting in the server-wide prompt queue for a place.
    Waiting(watch::Sender<usize>),
    /// Admitted to run.
    Running,
}

impl Entry {
    fn summary(&self, id: u64) -> Value {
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
            item["waits_for_answer"] = json!(self.waiting.is_some());
        }
        item
    }
}

impl<U: User> Listed<'_, U> {
    /// Wait for a place in the server-wide prompt queue before starting the turn.
    /// Idempotent if already admitted; returns at once for bypassed prompts.
    pub(crate) async fn admit_turn(&self) {
        let mut place = {
            let mut state = self.prompts.lock();
            let Some(entry) = state.entries.get_mut(&self.id) else {
                return;
            };
            if matches!(entry.phase, Phase::Running) {
                return;
            }
            if entry.bypass {
                entry.phase = Phase::Running;
                entry.phase_since = Instant::now();
                return;
            }
            if entry.session.is_none()
                && let Some(session) = &entry.requested_session
            {
                entry.session = Some(session.clone());
            }
            let (send, place) = watch::channel(0);
            entry.phase = Phase::Waiting(send);
            entry.phase_since = Instant::now();
            place
        };
        self.prompts.changed.send_replace(());
        // Dropping the sender grants the place. Only report an actual wait.
        let mut reported = false;
        while place.changed().await.is_ok() {
            let number = *place.borrow_and_update();
            if number > 0 {
                self.user.progress(&format!("Queued, place {number}"));
                reported = true;
            }
        }
        if reported {
            self.user.progress("Starting");
        }
    }
}

impl Prompts {
    pub(crate) fn start(folder: PathBuf) -> Arc<Self> {
        let prompts = Arc::new(Self::default());
        let mut changed = prompts.changed.subscribe();
        let weak = Arc::downgrade(&prompts);
        tokio::spawn(async move {
            let mut cache = PolicyCache::new(folder);
            let mut waiting = false;
            loop {
                tokio::select! {
                    result = changed.changed() => if result.is_err() { break },
                    () = tokio::time::sleep(RECHECK_INTERVAL), if waiting => {}
                }
                let Some(prompts) = weak.upgrade() else {
                    break;
                };
                waiting = prompts.decide(&mut cache).await;
            }
        });
        prompts
    }

    async fn decide(&self, cache: &mut PolicyCache) -> bool {
        loop {
            let (waiting, running) = {
                let state = self.lock();
                if !state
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
                        Phase::Waiting(_) => waiting.push(entry.summary(id)),
                        Phase::Running => running.push(entry.summary(id)),
                        Phase::Pending => {}
                    }
                }
                (waiting, running)
            };
            let owned_cache = std::mem::take(cache);
            let chosen = tokio::task::spawn_blocking(move || {
                let mut cache = owned_cache;
                let result = cache.choose(waiting, running);
                (cache, result)
            })
            .await;
            let result = match chosen {
                Ok((returned_cache, result)) => {
                    *cache = returned_cache;
                    result
                }
                Err(error) => Err(anyhow!("Queue worker failed: {error}")),
            };
            let mut state = self.lock();
            match result {
                Ok(Some(id)) => {
                    state.error = None;
                    if let Some(entry) = state.entries.get_mut(&id)
                        && matches!(entry.phase, Phase::Waiting(_))
                    {
                        entry.phase = Phase::Running;
                        entry.phase_since = Instant::now();
                    }
                }
                Ok(None) => {
                    state.error = None;
                    let mut place = 0;
                    for entry in state.entries.values() {
                        if let Phase::Waiting(sender) = &entry.phase {
                            place += 1;
                            sender.send_if_modified(|old| {
                                let different = *old != place;
                                *old = place;
                                different
                            });
                        }
                    }
                    return place > 0;
                }
                Err(error) => {
                    let mut message = format!("{error:#}");
                    mask::text(&mut message);
                    state.error = Some(message);
                    for entry in state.entries.values_mut() {
                        if matches!(entry.phase, Phase::Waiting(_)) {
                            entry.phase = Phase::Running;
                            entry.phase_since = Instant::now();
                        }
                    }
                    return false;
                }
            }
        }
    }

    pub(crate) fn queue_error(&self) -> Option<String> {
        self.lock().error.clone()
    }

    /// Release all waiting prompts and cancel running ones on server shutdown.
    pub(crate) fn shut_down(&self) {
        let mut state = self.lock();
        for entry in state.entries.values_mut() {
            entry.record.lock().ask();
            entry.cancel.notify_one();
            if matches!(entry.phase, Phase::Waiting(_)) {
                entry.phase = Phase::Pending;
            }
        }
        drop(state);
        self.changed.send_replace(());
    }
}

#[derive(Default)]
struct PolicyCache {
    folder: PathBuf,
    initialized: bool,
    snapshot: Vec<FileStamp>,
    policy: CachedPolicy,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    name: OsString,
    len: u64,
    modified: Option<SystemTime>,
    bytes: Option<Vec<u8>>,
}

#[derive(Default)]
enum CachedPolicy {
    #[default]
    Default,
    Custom {
        name: String,
        decision: Decision,
    },
    Broken(String),
}

impl PolicyCache {
    fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            initialized: false,
            snapshot: Vec::new(),
            policy: CachedPolicy::Default,
        }
    }

    fn scan_stamps(&self) -> Result<Vec<FileStamp>> {
        let entries = match std::fs::read_dir(&self.folder) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            result => result.with_context(|| format!("Cannot list {}", self.folder.display()))?,
        };
        let mut stamps = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let Some("ts" | "js") = path.extension().and_then(|s| s.to_str()) else {
                continue;
            };
            let meta = match entry.metadata() {
                Ok(meta) if meta.is_file() => meta,
                Ok(_) => continue,
                Err(_) => {
                    stamps.push(FileStamp {
                        name: entry.file_name(),
                        len: 0,
                        modified: None,
                        bytes: None,
                    });
                    continue;
                }
            };
            let modified = meta.modified().ok();
            let recent = modified
                .and_then(|t| t.elapsed().ok())
                .is_none_or(|age| age < RECENT_EDIT_WINDOW);
            let bytes = if recent {
                std::fs::read(&path).ok()
            } else {
                None
            };
            stamps.push(FileStamp {
                name: entry.file_name(),
                len: meta.len(),
                modified,
                bytes,
            });
        }
        stamps.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(stamps)
    }

    fn refresh(&mut self) -> Result<()> {
        let stamps = self.scan_stamps()?;
        if self.initialized && stamps == self.snapshot {
            return Ok(());
        }
        self.policy = match saved::queue(self.folder.clone()) {
            Ok(None) => CachedPolicy::Default,
            Ok(Some((name, _path, source))) => {
                match Decision::compile(source).with_context(|| format!("Queue program `{name}`")) {
                    Ok(decision) => CachedPolicy::Custom { name, decision },
                    Err(error) => CachedPolicy::Broken(format!("{error:#}")),
                }
            }
            Err(error) => CachedPolicy::Broken(format!("{error:#}")),
        };
        self.snapshot = stamps;
        self.initialized = true;
        Ok(())
    }

    fn choose(&mut self, waiting: Vec<Value>, running: Vec<Value>) -> Result<Option<u64>> {
        self.refresh()?;
        let (name, decision) = match &self.policy {
            CachedPolicy::Default => ("default", default_decision()?),
            CachedPolicy::Custom { name, decision } => (name.as_str(), decision),
            CachedPolicy::Broken(message) => return Err(anyhow!("{message}")),
        };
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
}

fn default_decision() -> Result<&'static Decision> {
    static DEFAULT_PROGRAM: OnceLock<Result<Decision, String>> = OnceLock::new();
    DEFAULT_PROGRAM
        .get_or_init(|| Decision::compile(DEFAULT.to_owned()).map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_handles_missing_machine_fields_and_low_memory() {
        let decision = default_decision().unwrap();
        let waiting = json!([
            {"id": 1, "agent": "fake", "prompt": "a", "cwd": "/tmp", "seconds": 0},
            {"id": 2, "agent": "fake", "prompt": "b", "cwd": "/tmp", "seconds": 0},
        ]);
        // Missing memory entirely
        let out = decision
            .run(json!({"waiting": waiting, "running": [], "machine": {}}))
            .unwrap();
        assert_eq!(out["id"], 1);

        // Low memory with nothing running: still starts 1
        let low = json!({"memory": {"total": 1000, "available": 50}});
        let out = decision
            .run(json!({"waiting": waiting, "running": [], "machine": low}))
            .unwrap();
        assert_eq!(out["id"], 1);

        // Low memory with 1 running: holds back
        let running = json!([{"id": 1, "agent": "fake", "prompt": "a", "cwd": "/tmp", "seconds": 1, "waits_for_answer": false}]);
        let out = decision
            .run(json!({"waiting": waiting, "running": running, "machine": low}))
            .unwrap();
        assert!(out.is_null(), "{out}");
    }

    #[tokio::test]
    async fn measure_queue_overhead_uncontended() {
        use crate::agent::{Asker, Prompt};
        use crate::prompts::Caller;
        use crate::questions::Question;
        use crate::record::Shared;
        use std::collections::BTreeMap;

        struct Noop;
        impl User for Noop {
            async fn ask(&self, _: &Asker, _: &Question) -> Option<Value> {
                None
            }
            fn progress(&self, _: &str) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let prompts = Prompts::start(dir.path().join("scripts"));
        let prompt = Prompt {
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
        };

        // Warm up default compilation once.
        {
            let listed = prompts.add("fake".into(), &prompt, &Noop);
            listed.admit_turn().await;
        }

        let n = 100u32;
        let t0 = Instant::now();
        for _ in 0..n {
            let listed = prompts.add("fake".into(), &prompt, &Noop);
            listed.admit_turn().await;
        }
        let elapsed = t0.elapsed();
        let per_call = elapsed / n;
        eprintln!(
            "uncontended admit_turn (default program, cached): {:?} total for {n}, {:?}/prompt",
            elapsed, per_call
        );

        // Also measure direct Decision::run + machine::snapshot
        let decision = default_decision().unwrap();
        let t1 = Instant::now();
        for _ in 0..n {
            let input = json!({
                "waiting": [{"id": 1, "agent": "fake", "prompt": "hello", "cwd": "/tmp", "seconds": 0}],
                "running": [],
                "machine": machine::snapshot(),
            });
            let out = decision.run(input).unwrap();
            assert_eq!(out["id"], 1);
        }
        let d_elapsed = t1.elapsed();
        eprintln!(
            "direct Decision::run + machine::snapshot: {:?} total for {n}, {:?}/call",
            d_elapsed,
            d_elapsed / n
        );
    }
}
