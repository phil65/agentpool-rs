//! Only this worker promotes waiters. The list lock is never held while reading
//! files or running JavaScript. Dropping a Listed removes either kind of entry.
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use script_engine::saved::Decision;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{Entry, Listed, Prompts};
use crate::{agent::User, machine, mask, saved};

pub(crate) const DEFAULT: &str = include_str!("../queue.ts");

#[derive(Default)]
pub(super) enum Phase {
    /// Still checking steering or waiting for the session's own turn.
    #[default]
    Pending,
    Waiting(watch::Sender<usize>),
    Running,
}

impl Entry {
    fn summary(&self, id: u64) -> Value {
        let mut item = json!({
            "id": id, "agent": self.agent, "prompt": self.start, "cwd": self.cwd,
            "seconds": self.started.elapsed().as_secs(),
        });
        for (key, value) in [("model", &self.model), ("client", &self.caller.client), ("script", &self.caller.script)] {
            if let Some(value) = value {
                item[key] = json!(value);
            }
        }
        if matches!(self.phase, Phase::Running) {
            item["waits_for_answer"] = json!(self.waiting.is_some());
        }
        item
    }
}

impl<U: User> Listed<'_, U> {
    pub(crate) async fn admit(&self) {
        let (send, mut place) = watch::channel(0);
        self.change(|entry| {
            entry.phase = if entry.bypass { Phase::Running } else { Phase::Waiting(send) };
        });
        self.prompts.changed.send_replace(());
        // Dropping the sender grants the place. Only report an actual wait.
        let mut reported = false;
        while place.changed().await.is_ok() {
            let number = *place.borrow_and_update();
            self.user.progress(&format!("Queued, place {number}"));
            reported = true;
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
            let mut waiting = false;
            loop {
                tokio::select! {
                    result = changed.changed() => if result.is_err() { break },
                    () = tokio::time::sleep(Duration::from_secs(3)), if waiting => {}
                }
                let Some(prompts) = weak.upgrade() else { break };
                waiting = prompts.decide(folder.clone()).await;
            }
        });
        prompts
    }

    async fn decide(&self, folder: PathBuf) -> bool {
        let (mut waiting, mut running) = (Vec::new(), Vec::new());
        {
            let state = self.lock();
            if !state.entries.values().any(|e| matches!(e.phase, Phase::Waiting(_))) {
                return false;
            }
            for (&id, entry) in &state.entries {
                match entry.phase {
                    Phase::Waiting(_) => waiting.push(entry.summary(id)),
                    Phase::Running => running.push(entry.summary(id)),
                    Phase::Pending => {}
                }
            }
        }
        let result = tokio::task::spawn_blocking(move || choose(folder, waiting, running))
            .await.context("Queue worker failed").and_then(|result| result);
        let mut state = self.lock();
        state.error = result.as_ref().err().map(|error| format!("{error:#}"));
        match result {
            Ok(Some(id)) => {
                if let Some(entry) = state.entries.get_mut(&id) {
                    entry.phase = Phase::Running;
                }
                self.changed.send_replace(());
            }
            Ok(None) => {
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
            Err(_) => {
                for entry in state.entries.values_mut() {
                    if matches!(entry.phase, Phase::Waiting(_)) {
                        entry.phase = Phase::Running;
                    }
                }
            }
        }
        false
    }

    pub(crate) fn queue_error(&self) -> Option<String> {
        self.lock().error.clone()
    }
}

fn choose(folder: PathBuf, waiting: Vec<Value>, running: Vec<Value>) -> Result<Option<u64>> {
    static DEFAULT_PROGRAM: OnceLock<Decision> = OnceLock::new();
    let policy = saved::queue(folder)?;
    let custom;
    let (name, decision) = if let Some((name, program)) = policy.first() {
        custom = Decision::compile(program.source.clone()).with_context(|| format!("Queue program `{name}`"))?;
        (name.as_str(), &custom)
    } else {
        if DEFAULT_PROGRAM.get().is_none() {
            let _ = DEFAULT_PROGRAM.set(Decision::compile(DEFAULT.to_owned())?);
        }
        ("default", DEFAULT_PROGRAM.get().unwrap())
    };
    let mut input = json!({"waiting":waiting, "running":running, "machine":machine::snapshot()});
    mask::value(&mut input);
    let answer = decision.run(input).with_context(|| format!("Queue program `{name}`"))?;
    if answer.is_null() {
        return Ok(None);
    }
    let id = answer["id"].as_u64().or_else(|| answer.as_u64());
    ensure!(id.is_some() && waiting.iter().any(|entry| entry["id"].as_u64() == id),
        "Queue program `{name}` must return a waiting prompt, its id or nothing.");
    Ok(id)
}
