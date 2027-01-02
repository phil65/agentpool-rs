//! The prompts running now, of all clients: who asked, where, their queue places, and a way to cancel them.

mod queue;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use chrono::{DateTime, Local, SecondsFormat};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, watch};

pub(crate) use queue::DEFAULT as DEFAULT_QUEUE;
use queue::{Phase, QueueError};

use crate::agent::{Asker, Prompt, User};
use crate::questions::Question;
use crate::record::Shared;

/// So much of a prompt is shown.
const START: usize = 100;

pub struct Prompts {
    state: Mutex<State>,
    changed: watch::Sender<()>,
}

impl Default for Prompts {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            changed: watch::Sender::new(()),
        }
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    generation: u64,
    entries: BTreeMap<u64, Entry>,
    error: Option<QueueError>,
    shutting_down: bool,
}

/// Who has asked: a client, or a script of it.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Caller {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) client: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) script: Option<String>,
    /// The task of the client that waits for the answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) task: Option<String>,
    /// True when this prompt is needed by an already-running prompt (nested MCP client, hook,
    /// prompt program, or `onQuestion` handler) and must not wait in the queue.
    #[serde(skip)]
    pub(crate) nested: bool,
}

impl Caller {
    pub fn new(client: Option<String>, task: Option<String>) -> Self {
        Self {
            client,
            task,
            script: None,
            nested: false,
        }
    }

    pub fn with_nested(mut self, nested: bool) -> Self {
        self.nested = nested;
        self
    }
}

struct Entry {
    agent: String,
    /// `None` until it is open (or queued as a follow-up).
    session: Option<String>,
    /// Session supplied by the caller on a follow-up, if any.
    requested_session: Option<String>,
    /// Model requested via options or pick, if known before the turn starts.
    model: Option<String>,
    caller: Caller,
    cwd: PathBuf,
    record: Shared,
    since: DateTime<Local>,
    started: Instant,
    phase_since: Instant,
    waiting: Option<WaitingQuestion>,
    /// Whether it waits for earlier prompts in its own session.
    queued: bool,
    /// Server-wide prompt queue phase.
    phase: Phase,
    /// Skips the server-wide prompt queue (nested prompt or person typing in the app).
    bypass: bool,
    /// What was brought into its turn later, and when.
    steered: Vec<(DateTime<Local>, String)>,
    start: String,
    cancel: Arc<Notify>,
    /// Who has cancelled it, if not a client of the tools.
    cancelled_by: Option<String>,
}

impl Entry {
    fn is_queued(&self) -> bool {
        self.queued || matches!(self.phase, Phase::Waiting(_))
    }
}

struct WaitingQuestion {
    since: DateTime<Local>,
    started: Instant,
    about: Map<String, Value>,
}

impl Prompts {
    /// List a prompt for `agent`, whose questions go to `user`.
    pub fn add<'a, U>(&'a self, agent: String, prompt: &Prompt, user: &'a U) -> Listed<'a, U> {
        let cancel = Arc::new(Notify::new());
        let now = Instant::now();
        let model = prompt
            .options
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let entry = Entry {
            agent,
            session: None,
            requested_session: prompt.session.clone(),
            model,
            caller: prompt.caller.clone(),
            cwd: prompt.cwd.clone(),
            record: prompt.record.clone(),
            since: Local::now(),
            started: now,
            phase_since: now,
            waiting: None,
            queued: false,
            phase: Phase::Pending,
            bypass: prompt.caller.nested || prompt.viewed.is_some(),
            steered: Vec::new(),
            start: start_of(&prompt.text),
            cancel: Arc::clone(&cancel),
            cancelled_by: None,
        };
        let mut state = self.lock();
        state.next_id += 1;
        let id = state.next_id;
        state.entries.insert(id, entry);
        Listed {
            prompts: self,
            id,
            cancel,
            user,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("running prompts")
    }

    /// Oldest first.
    pub fn describe(&self) -> Vec<Value> {
        let state = self.lock();
        let mut place = 0usize;
        let entries = state.entries.iter().map(|(&id, entry)| {
            let mut about = json!({
                "id": id,
                "agent": entry.agent,
                "cwd": entry.cwd,
                "since": entry.since.to_rfc3339_opts(SecondsFormat::Secs, false),
                "seconds": entry.started.elapsed().as_secs(),
                "prompt": entry.start,
            });
            if let Some(session) = &entry.session {
                about["session"] = json!(session);
            }
            if let Some(client) = &entry.caller.client {
                about["client"] = json!(client);
            }
            if let Some(script) = &entry.caller.script {
                about["script"] = json!(script);
            }
            for (name, value) in entry.record.lock().describe() {
                about[name] = value;
            }
            if let Some(waiting) = &entry.waiting {
                about["waits_for_answer"] = json!(true);
                let mut question = waiting.about.clone();
                question.insert(
                    "since".into(),
                    json!(waiting.since.to_rfc3339_opts(SecondsFormat::Secs, false)),
                );
                question.insert("seconds".into(), json!(waiting.started.elapsed().as_secs()));
                about["question"] = Value::Object(question);
            }
            if matches!(entry.phase, Phase::Waiting(_)) {
                place += 1;
                about["queued"] = json!(true);
                about["place"] = json!(place);
            } else if entry.queued {
                about["queued"] = json!(true);
            }
            if !entry.steered.is_empty() {
                let steered = entry.steered.iter().map(|(at, start)| {
                    let at = at.to_rfc3339_opts(SecondsFormat::Secs, false);
                    json!({ "at": at, "prompt": start })
                });
                about["steered"] = steered.collect();
            }
            about
        });
        entries.collect()
    }

    /// Nothing more is allowed for the prompts of these callers. That is said before they are cancelled, which takes
    /// a moment.
    pub fn forbid(&self, is_one: impl Fn(&Caller) -> bool) {
        let state = self.lock();
        let prompts = state.entries.values().filter(|entry| is_one(&entry.caller));
        prompts.for_each(|entry| entry.record.lock().ask());
    }

    /// Cancel the one that runs, or else the first that waits. Whether there was one. `by` whom, if it
    /// was a user who looks at the session.
    pub fn cancel(&self, agent: &str, session: &str, by: Option<String>) -> bool {
        let mut state = self.lock();
        let entries = state.entries.values_mut();
        let found = entries
            .filter(|entry| entry.agent == agent && entry.session.as_deref() == Some(session))
            .min_by_key(|entry| entry.is_queued());
        let Some(entry) = found else {
            return false;
        };
        entry.record.lock().ask();
        entry.cancelled_by = by;
        entry.cancel.notify_one();
        true
    }

    /// Cancel a specific prompt by its ID from [`Self::describe`].
    pub fn cancel_id(&self, id: u64, by: Option<String>) -> bool {
        let mut state = self.lock();
        let Some(entry) = state.entries.get_mut(&id) else {
            return false;
        };
        entry.record.lock().ask();
        entry.cancelled_by = by;
        entry.cancel.notify_one();
        true
    }
}

/// Mask known keyring secrets first so shortening or joining whitespace cannot split a secret
/// and leak part of it.
pub fn start_of(prompt: &str) -> String {
    let mut masked = prompt.to_owned();
    crate::mask::text(&mut masked);
    let words: Vec<&str> = masked.split_whitespace().collect();
    let line = words.join(" ");
    let mut start: String = line.chars().take(START).collect();
    if start.len() < line.len() {
        start.push('…');
    }
    start
}

/// A running or queued prompt and its user. Dropped, it is no longer listed and frees its place.
pub struct Listed<'a, U> {
    prompts: &'a Prompts,
    id: u64,
    cancel: Arc<Notify>,
    user: &'a U,
}

impl<U> Listed<'_, U> {
    /// Returns when somebody cancels it: who, as in [`Prompts::cancel`].
    pub async fn cancelled(&self) -> Option<String> {
        self.cancel.notified().await;
        self.prompts
            .lock()
            .entries
            .get(&self.id)?
            .cancelled_by
            .clone()
    }

    pub fn session(&self) -> Option<String> {
        self.prompts.lock().entries.get(&self.id)?.session.clone()
    }

    fn change(&self, change: impl FnOnce(&mut Entry)) {
        let mut state = self.prompts.lock();
        if let Some(entry) = state.entries.get_mut(&self.id) {
            change(entry);
            if !matches!(entry.phase, Phase::Pending) {
                state.generation += 1;
            }
        }
    }
}

impl<U> Drop for Listed<'_, U> {
    fn drop(&mut self) {
        let notify = if let Ok(mut state) = self.prompts.state.lock() {
            if state
                .entries
                .remove(&self.id)
                .is_some_and(|entry| !matches!(entry.phase, Phase::Pending))
            {
                state.generation += 1;
                true
            } else {
                false
            }
        } else {
            false
        };
        if notify {
            self.prompts.changed.send_replace(());
        }
    }
}

/// Marks a prompt as waiting, also when the agent takes its question back.
struct Waiting<'a, 'b, U>(&'a Listed<'b, U>);

impl<U> Drop for Waiting<'_, '_, U> {
    fn drop(&mut self) {
        self.0.change(|entry| entry.waiting = None);
    }
}

impl<U: User> User for Listed<'_, U> {
    async fn ask(&self, asker: &Asker, question: &Question) -> Option<Value> {
        let waiting = WaitingQuestion {
            since: Local::now(),
            started: Instant::now(),
            about: question.describe(),
        };
        self.change(|entry| entry.waiting = Some(waiting));
        let _waiting = Waiting(self);
        self.user.ask(asker, question).await
    }

    async fn admit(&self) -> bool {
        self.admit_turn().await
    }

    fn progress(&self, message: &str) {
        self.user.progress(message);
    }

    fn session(&self, session: &str) {
        self.change(|entry| {
            entry.session = Some(session.to_owned());
            entry.queued = false;
        });
        self.user.session(session);
    }

    fn queued(&self, session: &str) {
        self.change(|entry| {
            entry.session = Some(session.to_owned());
            entry.queued = true;
        });
        self.user.queued(session);
    }

    fn steered(&self, session: &str) {
        let mut state = self.prompts.lock();
        let Some((agent, start)) = state
            .entries
            .get(&self.id)
            .map(|own| (own.agent.clone(), own.start.clone()))
        else {
            return;
        };
        let mut others = state
            .entries
            .iter_mut()
            .filter(|&(&id, ref entry)| id != self.id && !entry.is_queued())
            .map(|(_, entry)| entry);
        let of_turn =
            others.find(|entry| entry.agent == agent && entry.session.as_deref() == Some(session));
        if let Some(entry) = of_turn {
            entry.steered.push((Local::now(), start));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nobody;

    impl User for Nobody {
        async fn ask(&self, _asker: &Asker, _question: &Question) -> Option<Value> {
            None
        }

        fn progress(&self, _message: &str) {}
    }

    #[test]
    fn start_of_masks_before_shortening_and_joining_whitespace() {
        let secret = "secret-line1\nsecret-line2-tail";
        crate::mask::remember(secret);
        let padded = format!("{} {secret}", "a".repeat(90));
        let snippet = start_of(&padded);
        assert!(!snippet.contains("secret-line"), "{snippet}");
        assert!(snippet.contains("[keyring]"), "{snippet}");
    }

    #[test]
    fn a_cancel_that_is_accepted_forbids_all_at_once() {
        let prompts = Prompts::default();
        let run = |task: &str| {
            let prompt = Prompt {
                text: String::new(),
                files: Vec::new(),
                cwd: PathBuf::new(),
                worktree: None,
                session: None,
                title: None,
                fork: None,
                delivery: None,
                options: BTreeMap::new(),
                setup: Default::default(),
                tool: None,
                caller: Caller {
                    task: Some(task.into()),
                    ..Caller::default()
                },
                record: Shared::default(),
                viewed: None,
            };
            let permit = prompt.record.lock().permit();
            let listed = prompts.add("fake".into(), &prompt, &Nobody);
            User::session(&listed, task);
            (permit, listed)
        };
        let (one, two, three) = (run("one"), run("two"), run("three"));
        assert!(prompts.cancel("fake", "one", None));
        prompts.forbid(|by| by.task.as_deref() == Some("two"));
        assert_eq!(
            [&one, &two, &three].map(|(permit, _)| permit.asks()),
            [true, true, false]
        );
    }

    #[tokio::test]
    async fn waiting_prompt_describes_question_options_and_since() {
        use agentpool_core::services::agent::{PendingPermission, PermissionOptionUi};

        struct Check<'a>(&'a Prompts);
        impl User for Check<'_> {
            async fn ask(&self, _asker: &Asker, _question: &Question) -> Option<Value> {
                let described = self.0.describe();
                let entry = &described[0];
                assert_eq!(entry["waits_for_answer"], json!(true));
                let question = &entry["question"];
                assert_eq!(question["kind"], json!("permission"));
                assert_eq!(question["message"], json!("Edit file?"));
                assert_eq!(
                    question["options"],
                    json!([
                        { "id": "allow", "name": "Allow once", "allows": true },
                        { "id": "deny", "name": "Deny", "allows": false }
                    ])
                );
                assert!(question["since"].as_str().unwrap().len() >= 20);
                assert!(question["seconds"].is_u64());
                None
            }

            fn progress(&self, _message: &str) {}
        }

        let prompts = Prompts::default();
        let prompt = Prompt {
            text: "edit".into(),
            files: Vec::new(),
            cwd: PathBuf::new(),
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
        let checker = Check(&prompts);
        let listed = prompts.add("fake".into(), &prompt, &checker);
        let asker = Asker {
            name: "Fake".into(),
            agent: "fake".into(),
            session: "s-1".into(),
            works: String::new(),
        };
        let question = Question::Permission(
            PendingPermission {
                request_id: 7,
                tool_call_id: None,
                title: "Edit file?".into(),
                description: None,
                command: None,
                options: vec![
                    PermissionOptionUi {
                        option_id: "allow".into(),
                        name: "Allow once".into(),
                        is_allow: true,
                        allows_once: true,
                        refuses_once: false,
                    },
                    PermissionOptionUi {
                        option_id: "deny".into(),
                        name: "Deny".into(),
                        is_allow: false,
                        allows_once: false,
                        refuses_once: true,
                    },
                ],
            }
            .into(),
        );
        listed.ask(&asker, &question).await;
        let after = prompts.describe();
        assert_eq!(after[0].get("waits_for_answer"), None);
        assert_eq!(after[0].get("question"), None);
    }
}
