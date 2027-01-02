//! One running agent: its connection, its sessions and the turns this server asks it for.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use agentpool_core::delegation::extract_turn_outcome;
use agentpool_core::secrets;
use agentpool_core::services::agent::{
    AgentEvent, AgentLaunchTarget, AgentProfile, AgentRequest, AgentSource, ConfigCategoryUi,
    ConfigOptionKindUi, ConfigOptionUi, ConfigOptionValueUi, ConnectionStatus, FieldPatch,
    HookSetup, Hub, McpServerConfig, Permits, QuotaPoolUi, SessionActivity,
    SessionCapabilitiesInfo, SessionSetupOptions, Start, Steered, ToolCallBlock, run_acp_worker,
};
use agentpool_core::thread::{AcpThread, ThreadEntry, ToolCallEntry};
use agentpool_core::workspace::HeadlessConnection;
use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::activity;
use crate::answers::{self, AnswerTool, is_the_tool};
use crate::antigravity;
use crate::events::{self, Events};
use crate::mcp_servers;
use crate::media::{self, Medium};
use crate::prompts::{Caller, start_of};
use crate::questions::{Question, Reply};
use crate::record::{PERMISSIONS_ALLOWED, Shared, Usage};
use crate::worktree::{Fresh, Origin, Report, Worktree};

/// Starting an agent can mean downloading it first.
const START_TIMEOUT: Duration = Duration::from_secs(180);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Without an answer in this time, the quota told before counts. Claude Code gives up after 5 s.
const QUOTA_TIMEOUT: Duration = Duration::from_secs(6);
/// How long an `idle` that came before the agent took the prompt has to stand to be its end.
const SETTLE_TIME: Duration = Duration::from_secs(2);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// If a client never shows an elicitation dialog, do not leave the prompt hanging forever.
const QUESTION_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Who answers an agent's questions: gets the question and returns the client's `ElicitResult`,
/// or `None` when nobody can be asked.
pub trait User: Sync {
    fn ask(&self, asker: &Asker, question: &Question)
    -> impl Future<Output = Option<Value>> + Send;
    /// A resolved prompt of an ask, before the agent starts. A pick may try several.
    fn prompt(&self, _agent: &str, _prompt: &Prompt, _parallel: bool) {}
    /// Wait for a place in the server-wide prompt queue before starting a turn.
    /// Returns `false` if the server is shutting down.
    fn admit(&self) -> impl Future<Output = bool> + Send {
        std::future::ready(true)
    }
    /// What the agent does right now.
    fn progress(&self, message: &str);
    /// What a script wants its starter to know before it ends. For others who wait for it, nothing.
    fn say(&self, _script: &str, _text: &str) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
    /// The session the prompt runs in, once it is open.
    fn session(&self, _session: &str) {}
    /// It waits for the prompts before it in that session.
    fn queued(&self, _session: &str) {}
    /// The agent has it in the turn that runs in that session.
    fn steered(&self, _session: &str) {}
}

/// What to do with a prompt for a session that works on another one, as in ACP's draft for
/// `session/prompt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Delivery {
    // No doc comments: the schema of the tool would get long.
    Steer,
    Queue,
}

/// The agent that asks something.
#[derive(Debug, Clone)]
pub struct Asker {
    /// As people know it.
    pub(crate) name: String,
    /// The ID of its profile.
    pub(crate) agent: String,
    pub(crate) session: String,
    /// Where it works and on what, for its user.
    pub(crate) works: String,
}

impl Asker {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn works(&self) -> &str {
        &self.works
    }
}

/// The `meta` of the agent's profile with that of the prompt laid over it: objects are merged,
/// any other value of the prompt replaces the profile's.
fn merged(
    profile: Option<&Map<String, Value>>,
    prompt: Option<&Map<String, Value>>,
) -> Option<Map<String, Value>> {
    fn lay(under: &mut Map<String, Value>, over: &Map<String, Value>) {
        for (key, value) in over {
            if let Value::Object(over) = value
                && let Some(Value::Object(under)) = under.get_mut(key)
            {
                lay(under, over);
                continue;
            }
            under.insert(key.clone(), value.clone());
        }
    }
    let mut meta = profile.or(prompt)?.clone();
    if let (Some(_), Some(prompt)) = (profile, prompt) {
        lay(&mut meta, prompt);
    }
    Some(meta)
}

/// Keep the names, never the resolved secrets, across agent restarts.
#[derive(Clone, Default)]
pub struct Setup {
    pub meta: Option<Map<String, Value>>,
    pub system_prompt: Option<String>,
    pub directories: Option<Vec<PathBuf>>,
    pub mcp_servers: Option<Vec<String>>,
}

impl Setup {
    fn field(&self) -> Option<&'static str> {
        if self.meta.is_some() {
            Some("meta")
        } else if self.system_prompt.is_some() {
            Some("system_prompt")
        } else if self.directories.is_some() {
            Some("directories")
        } else if self.mcp_servers.is_some() {
            Some("mcp_servers")
        } else {
            None
        }
    }
}

/// What a session was opened with, to open it the same way in another process of the agent.
#[derive(Clone, Default)]
struct Opened {
    cwd: PathBuf,
    setup: Setup,
    /// The options that were set, by ID, with the values they had after the last turn.
    options: Vec<(String, Value)>,
    /// The one it works in, if it was made for it. It is not there while nothing is changed.
    worktree: Option<Worktree>,
}

/// The sessions an agent was asked in. They outlive its process.
#[derive(Clone, Default)]
pub struct Sessions(Arc<Mutex<HashMap<String, Opened>>>);

impl Sessions {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Opened>> {
        self.0.lock().expect("sessions")
    }

    pub fn worktree(&self, session: &str) -> Option<Worktree> {
        self.lock().get(session)?.worktree.clone()
    }

    pub fn worktrees(&self) -> Vec<Worktree> {
        let sessions = self.lock();
        let worktrees = sessions.values().filter_map(|s| s.worktree.clone());
        worktrees.collect()
    }
}

#[derive(Clone)]
pub struct Fork {
    pub session: String,
    pub cursor: Option<String>,
}

/// One prompt for an agent.
pub struct Prompt {
    pub(crate) text: String,
    pub(crate) files: Vec<PathBuf>,
    pub(crate) cwd: PathBuf,
    /// Work in a new worktree of this instead of in `cwd`.
    pub(crate) worktree: Option<Origin>,
    /// Go on with this session instead of a new one.
    pub(crate) session: Option<String>,
    pub(crate) fork: Option<Fork>,
    pub(crate) title: Option<String>,
    /// Without it, a session that works already is an error.
    pub(crate) delivery: Option<Delivery>,
    /// Session options to set first, by ID or category (`model`, `mode`, `thought_level`).
    pub(crate) options: BTreeMap<String, Value>,
    pub(crate) setup: Setup,
    /// Have the answer handed in with this.
    pub(crate) tool: Option<Arc<AnswerTool>>,
    pub(crate) caller: Caller,
    pub(crate) record: Shared,
    /// If it comes from a client that looks at the session.
    pub(crate) viewed: Option<Viewed>,
}

/// What a prompt from somebody who looks at the session has besides.
pub struct Viewed {
    /// Its content, in place of the text and files.
    pub blocks: Vec<Value>,
    /// Gets the ID of its message once the agent has it, or `None` if the agent has not told that.
    pub taken: mpsc::UnboundedSender<Option<String>>,
}

impl Prompt {
    fn blocks(&self) -> Vec<Value> {
        let viewed = self.viewed.as_ref();
        viewed.map_or(Vec::new(), |viewed| viewed.blocks.clone())
    }
}

/// What came of a [`Prompt`].
#[derive(Debug)]
pub struct Answer {
    /// The ID of its profile.
    pub agent: String,
    pub session: String,
    pub text: String,
    /// What was handed in with the prompt's tool.
    pub data: Option<Value>,
    /// The pictures and sound in what it has said, and then those its tools have returned.
    pub media: Vec<Medium>,
    /// So many more its tools have returned before.
    pub media_left_out: usize,
    pub usage: Usage,
    /// How many permission requests were allowed as the user has set it.
    pub allowed: usize,
    /// Why the turn ended, unless it simply was done.
    pub stop_reason: Option<String>,
    pub failed: bool,
    pub worktree: Option<Report>,
    /// It is no answer: the prompt is in the turn that runs.
    pub steered: bool,
    pub title_error: Option<String>,
    /// The first words of what the user has added during the turn.
    pub added: Vec<String>,
}

impl Answer {
    /// Whether it is an error and nothing else.
    pub fn is_failure(&self) -> bool {
        self.failed && self.data.is_none()
    }

    /// All of it, for a program.
    pub fn describe(&self) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("agent".into(), json!(self.agent));
        fields.insert("session".into(), json!(self.session));
        if self.is_failure() {
            fields.insert("error".into(), json!(self.error()));
        } else if !self.steered {
            fields.insert("text".into(), json!(self.shown()));
        }
        if let Some(data) = &self.data {
            fields.insert("value".into(), data.clone());
        }
        fields.extend(self.more());
        fields
    }

    /// What a failed one says, if anything.
    pub fn error(&self) -> &str {
        let reason = self.stop_reason.as_deref().unwrap_or("it has failed");
        match self.text.as_str() {
            "" => reason.strip_prefix("error: ").unwrap_or(reason),
            text => text,
        }
    }

    /// The data as text, or what the agent has said.
    pub fn shown(&self) -> String {
        match &self.data {
            Some(data) => data.to_string(),
            None => self.text.clone(),
        }
    }

    /// What there is to say besides the answer and its session.
    pub fn more(&self) -> Map<String, Value> {
        let mut fields = Map::new();
        if let Some(error) = &self.title_error {
            fields.insert("title_error".into(), json!(error));
        }
        if self.steered {
            fields.insert("delivered".into(), json!("steered"));
        }
        if let Some(reason) = &self.stop_reason {
            fields.insert("stopped_early".into(), json!(reason));
        }
        if !self.added.is_empty() {
            fields.insert("user_added".into(), json!(self.added));
        }
        if !self.media.is_empty() {
            fields.insert(
                "media".into(),
                self.media.iter().map(Medium::describe).collect(),
            );
        }
        if self.media_left_out > 0 {
            fields.insert("media_left_out".into(), json!(self.media_left_out));
        }
        if let Some(usage) = self.usage.describe() {
            fields.insert("usage".into(), usage);
        }
        if self.allowed > 0 {
            fields.insert(PERMISSIONS_ALLOWED.into(), json!(self.allowed));
        }
        if let Some(worktree) = &self.worktree {
            fields.insert("worktree".into(), worktree.describe());
        }
        fields
    }
}

/// What an agent offers.
pub struct Offer {
    pub capabilities: SessionCapabilitiesInfo,
    pub options: Vec<ConfigOptionUi>,
    pub quota: Option<Vec<QuotaPoolUi>>,
    /// It is what the agent told before: it was not asked again, or did not answer.
    pub quota_is_old: bool,
}

pub struct Agent {
    profiles: PathBuf,
    profile: AgentProfile,
    state: Arc<Mutex<State>>,
    changed: Arc<watch::Sender<()>>,
    worker: Mutex<Option<smol::Task<()>>>,
    /// Whether the agent has to have a session to tell its quota, once that is known.
    quota_needs_session: tokio::sync::Mutex<Option<bool>>,
}

/// An agent somebody uses: while there is one of these, the agent is not idle.
#[derive(Clone)]
pub struct InUse(Arc<Agent>);

impl InUse {
    pub fn new(agent: &Arc<Agent>) -> Self {
        Self(Arc::clone(agent))
    }

    /// Open the session of `claimed` with its worktree and the tool of `prompt`, or else a new one.
    async fn enter(
        self,
        claimed: Option<RunningTurn>,
        mut prompt: Prompt,
    ) -> Result<(RunningTurn, Prompt)> {
        let Some(running) = claimed else {
            let running = self.open(&prompt).await?;
            self.set_defaults(&running.session, &prompt).await;
            return Ok((running, prompt));
        };
        let session = &running.session;
        self.check(session, &prompt)?;
        self.enter_worktree(session).await?;
        self.enter_with_tool(session, &mut prompt).await?;
        self.resume(session, &prompt).await?;
        Ok((running, prompt))
    }
}

impl std::ops::Deref for InUse {
    type Target = Arc<Agent>;

    fn deref(&self) -> &Arc<Agent> {
        &self.0
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.state.lock() {
            state.last_used = Instant::now();
        }
    }
}

/// Only one outstanding change per session. A delete also reserves it against new turns.
struct Edit {
    remove: bool,
    reply: oneshot::Sender<Result<Option<String>, String>>,
}

struct State {
    edits: HashMap<String, Edit>,
    conn: HeadlessConnection,
    /// The ID of its profile.
    agent: String,
    events: Arc<Events>,
    /// Whether an event has said that it runs, and not yet that it has ended.
    is_there: bool,
    last_used: Instant,
    known: Sessions,
    /// Who looks at them.
    hub: Hub,
    permits: Permits,
    /// Sessions that were opened again and may not have their options yet.
    unset: HashSet<String>,
    /// Sessions asked for, by request.
    created: HashMap<u64, Result<String, String>>,
    requests: u64,
    /// Sessions of earlier processes that were asked for.
    resumed: HashMap<String, Resume>,
    options: Loading,
    /// Sessions that were only opened to learn the quota, until the agent has closed them.
    closing: HashSet<String>,
    /// The tool that a session was opened with.
    tools: HashMap<String, Arc<AnswerTool>>,
    /// The turn running in a session.
    turns: HashMap<String, Turn>,
    activity: HashMap<String, activity::Progress>,
    /// Who waits for a session, in order.
    queues: HashMap<String, VecDeque<Queued>>,
    /// Prompts for running turns, by request.
    steers: HashMap<u64, Steer>,
    /// Sessions whose turn was cancelled before the agent had its prompt.
    doomed: HashSet<String>,
    /// Sessions that had subagents, which the core forgets when the agent ends.
    with_subagents: HashSet<String>,
    /// The last error of a session outside its turn, e.g. of an option that could not be set.
    errors: HashMap<String, String>,
    /// Why the agent can't be used any more.
    over: Option<String>,
}

enum Resume {
    Waiting(Box<Opened>),
    Open,
    Failed(String),
}

enum Loading {
    Waiting,
    Done,
    Failed(String),
}

/// A prompt for the turn that runs in a session. That turn is not over, and the session not free, until
/// the agent has said what came of it.
struct Steer {
    session: String,
    answer: Option<Result<Steered, String>>,
    /// Nobody waits for the answer.
    is_left: bool,
}

impl Steer {
    fn new(session: &str) -> Self {
        Self {
            session: session.to_owned(),
            answer: None,
            is_left: false,
        }
    }
}

/// Who has sent a [`Steer`]. Dropped, nobody asks for its answer any more.
struct Waiting<'a> {
    agent: &'a Agent,
    id: u64,
}

impl Waiting<'_> {
    async fn answer(self) -> Result<Result<Steered, String>> {
        let answer = |state: &mut State| state.steers.get(&self.id)?.answer.clone();
        self.agent.until(answer).await
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        // One without an answer still belongs to its turn.
        if let Ok(mut state) = self.agent.state.lock()
            && let Some(steer) = state.steers.get_mut(&self.id)
        {
            if steer.answer.is_some() {
                state.steers.remove(&self.id);
            } else {
                steer.is_left = true;
            }
        }
    }
}

#[derive(Default)]
struct Turn {
    /// Tells it from others of the session.
    number: u64,
    /// The prompt is on its way: nothing before is about it.
    sent: bool,
    /// The agent has taken the prompt.
    begun: bool,
    /// An `idle` that may not be the end, with its reason. The prompt's response and the session's
    /// updates come in any order, so one from before the prompt was taken is either the end of a very
    /// short turn or old news. After a prompt was brought into the turn the agent may go on with that.
    early_end: Option<Option<String>>,
    /// See there.
    may_go_on: bool,
    end: Option<Result<Option<String>, String>>,
    questions: VecDeque<Question>,
    /// What each event of it says: agent, session, folder and who has asked.
    about: Map<String, Value>,
    /// See [`Asker`].
    works: String,
    record: Shared,
    /// See [`Viewed`].
    taken: Option<mpsc::UnboundedSender<Option<String>>>,
    /// See [`Answer`].
    added: Vec<String>,
}

/// Tells the end of a prompt, also if nobody waits for it any more.
struct Ending {
    events: Arc<Events>,
    about: Map<String, Value>,
    record: Shared,
}

impl Ending {
    fn tell(mut self, answer: &Result<Answer>) {
        self.send(|| match answer {
            Ok(answer) => answer.describe(),
            Err(error) => Map::from_iter([("error".into(), json!(format!("{error:#}")))]),
        });
    }

    /// Once.
    fn send(&mut self, more: impl FnOnce() -> Map<String, Value>) {
        let mut about = std::mem::take(&mut self.about);
        if !about.is_empty() {
            self.events.send(events::TURN_ENDED, || {
                about.extend(self.record.lock().describe());
                about.extend(more());
                about
            });
        }
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        self.send(|| Map::from_iter([("stopped_early".into(), json!("cancelled"))]));
    }
}

/// `request` with its values from the keyring.
async fn with_secrets(mut request: AgentRequest) -> Result<AgentRequest> {
    if !secrets::has_secret_refs(&request) {
        return Ok(request);
    }
    let resolving = tokio::task::spawn_blocking(move || {
        let store = secrets::store();
        let mut missing = Vec::new();
        secrets::resolve_request(&mut request, |location| {
            let value = store.get(&location.account()).ok().flatten();
            if let Some(value) = &value {
                crate::mask::remember(value);
            }
            if let secrets::SecretLocation::Mcp { preset, key, .. } = location
                && value.as_deref().is_none_or(str::is_empty)
            {
                missing.push(format!("MCP server `{preset}` needs `{key}`."));
            }
            value
        });
        if !missing.is_empty() {
            bail!(
                "{} Ask the user to set the missing keys in the keyring.",
                missing.join(" ")
            );
        }
        Ok(request)
    });
    resolving.await?
}

/// How the agent of `profile` is started, with its secrets.
pub async fn launch_target(profile: &AgentProfile) -> Result<AgentLaunchTarget> {
    let request = AgentRequest::Connect {
        target: profile.to_launch_target()?,
        cwd: PathBuf::new(),
        setup: SessionSetupOptions {
            secret_refs: profile.secret_refs(),
            ..Default::default()
        },
    };
    match with_secrets(request).await? {
        AgentRequest::Connect { target, .. } => Ok(target),
        _ => unreachable!("built above"),
    }
}

impl Agent {
    /// Start the agent of `profile`. Returns at once; its answers wait until it is up.
    /// `known` are the sessions of its earlier processes.
    pub async fn start(
        profile: AgentProfile,
        cwd: &Path,
        known: Sessions,
        mut hooks: HookSetup,
        hub: Hub,
        events: Arc<Events>,
    ) -> Result<Self> {
        let permits = Permits::default();
        hooks.permits = Some(permits.clone());
        let target = profile.to_launch_target()?;
        hooks.target = Some(target.clone());
        let profiles = hooks.agents.clone();
        let request = AgentRequest::Connect {
            target,
            cwd: cwd.to_path_buf(),
            setup: SessionSetupOptions {
                defer_initial_session: true,
                secret_refs: profile.secret_refs(),
                hooks: Some(Box::new(hooks)),
                hub: Some(hub.clone()),
                ..Default::default()
            },
        };
        let request = with_secrets(request).await?;
        let AgentRequest::Connect { target, setup, .. } = request else {
            unreachable!("built above");
        };

        let (request_tx, request_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let worker = smol::spawn(run_acp_worker(request_rx, event_tx));
        let mut conn = HeadlessConnection::new(1, &profile.name, cwd.to_path_buf(), request_tx);
        conn.connect(target, setup);

        let state = Arc::new(Mutex::new(State {
            edits: HashMap::new(),
            conn,
            agent: profile.id.clone(),
            events,
            is_there: false,
            last_used: Instant::now(),
            known,
            hub,
            permits,
            unset: HashSet::new(),
            created: HashMap::new(),
            requests: 0,
            resumed: HashMap::new(),
            options: Loading::Waiting,
            closing: HashSet::new(),
            tools: HashMap::new(),
            turns: HashMap::new(),
            activity: HashMap::new(),
            queues: HashMap::new(),
            steers: HashMap::new(),
            doomed: HashSet::new(),
            with_subagents: HashSet::new(),
            errors: HashMap::new(),
            over: None,
        }));
        let changed = Arc::new(watch::Sender::new(()));
        // Weak: the worker (and with it the agent) ends when this `Agent` is dropped.
        let (weak_state, weak_changed) = (Arc::downgrade(&state), Arc::downgrade(&changed));
        tokio::spawn(async move {
            while let Ok(event) = event_rx.recv().await {
                let (Some(state), Some(changed)) = (weak_state.upgrade(), weak_changed.upgrade())
                else {
                    break;
                };
                state.lock().expect("agent state").apply(event);
                changed.send_replace(());
            }
        });
        Ok(Self {
            profiles,
            profile,
            state,
            changed,
            worker: Mutex::new(Some(worker)),
            quota_needs_session: tokio::sync::Mutex::default(),
        })
    }

    /// Say that it ends, and why.
    pub fn tell_end(&self, why: &str) {
        self.lock().tell_end(why);
    }

    /// Cancel what runs and end the agent, with everything it has started.
    pub async fn shut_down(&self, why: &str) {
        {
            let mut state = self.lock();
            state.tell_end(why);
            let turns: Vec<(String, Turn)> = state.turns.drain().collect();
            for (session, turn) in turns {
                turn.record.lock().ask();
                state.conn.send(AgentRequest::Cancel {
                    session_id: Some(session),
                });
            }
            state.conn.send(AgentRequest::Disconnect);
            state.conn.request_tx.close();
        }
        let worker = self.worker.lock().expect("agent worker").take();
        if let Some(worker) = worker {
            // Past the limit the worker is dropped, which kills a local agent.
            let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, worker).await;
        }
    }

    pub fn profile(&self) -> &AgentProfile {
        &self.profile
    }

    /// Whether the agent has ended, or needs a login before it can be used.
    pub fn is_over(&self) -> bool {
        self.lock().over.is_some()
    }

    /// Whether its process still runs.
    pub fn has_process(&self) -> bool {
        !matches!(self.lock().conn.status, ConnectionStatus::Disconnected)
    }

    pub fn unused_for(&self) -> Duration {
        self.lock().last_used.elapsed()
    }

    /// Whether the agent can be ended without anyone noticing.
    pub fn is_idle(&self) -> bool {
        let state = self.lock();
        if state.over.is_some() {
            return true;
        }
        let sessions = &state.conn.sessions;
        if !state.turns.is_empty() || sessions.values().any(AcpThread::is_running) {
            return false;
        }
        // Without a way to open them again, its sessions would be lost.
        let was_asked = |session: &String| sessions.contains_key(session);
        state.conn.capabilities.can_resume_session || !state.known.lock().keys().any(was_asked)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("agent state")
    }

    /// Wait until `ready` has a value, looking again after every event of the agent.
    async fn until<T>(&self, mut ready: impl FnMut(&mut State) -> Option<T>) -> Result<T> {
        let mut changed = self.changed.subscribe();
        loop {
            {
                let mut state = self.lock();
                if let Some(value) = ready(&mut state) {
                    return Ok(value);
                }
                if let Some(reason) = &state.over {
                    bail!("{}: {reason}", self.profile.name);
                }
            }
            changed.changed().await.context("the agent is gone")?;
        }
    }

    async fn within<T>(
        &self,
        limit: Duration,
        what: &str,
        ready: impl FnMut(&mut State) -> Option<T>,
    ) -> Result<T> {
        tokio::time::timeout(limit, self.until(ready))
            .await
            .map_err(|_| {
                anyhow!(
                    "{} did not {what} within {}s",
                    self.profile.name,
                    limit.as_secs()
                )
            })?
    }

    async fn connected(&self) -> Result<()> {
        self.within(START_TIMEOUT, "start", |state| {
            state.conn.is_connected().then_some(())
        })
        .await
    }

    pub fn has_thread(&self, session: &str) -> bool {
        self.lock().thread(session).is_some()
    }

    pub fn activity(&self, request: activity::Read) -> Result<String> {
        let mut state = self.lock();
        let session = &request.session;
        let turn = state.turns.get(session);
        let running = turn.is_some_and(|t| t.end.is_none()) && state.over.is_none();
        let mut question = turn.and_then(|t| t.questions.front()).cloned();
        if let Some(q) = &mut question
            && let Some(call) = state.call_of(session, q)
        {
            q.explain(call);
        }
        let question = question.map(|q| q.message(&self.profile.name));
        let State { conn, activity, .. } = &mut *state;
        let thread = conn
            .sessions
            .get(session)
            .ok_or_else(|| request.missing())?;
        let progress = activity.entry(session.clone()).or_default();
        progress.read(&request, thread, running, question)
    }

    /// The live connection for an untyped ACP message.
    pub async fn hub(&self) -> Result<Hub> {
        self.connected().await?;
        Ok(self.lock().hub.clone())
    }

    /// Its answer to `initialize`, once it has started. All it says there is about itself.
    pub fn description(&self) -> Option<Value> {
        self.lock().conn.description.clone()
    }

    /// The options of a session in `cwd` (models, modes, ...) and the account's quota, asked for
    /// afresh `with_quota`.
    pub async fn offer(self: &Arc<Self>, cwd: &Path, with_quota: bool) -> Result<Offer> {
        self.connected().await?;
        let (queries, has_quota) = {
            let mut state = self.lock();
            let queries = state.conn.capabilities.can_session_options;
            if queries {
                state.options = Loading::Waiting;
                state.conn.send(AgentRequest::QuerySessionOptions {
                    cwd: cwd.to_path_buf(),
                    additional_directories: Vec::new(),
                    session_id: None,
                });
            }
            (queries, state.conn.capabilities.can_quota)
        };
        let options = if queries {
            self.within(REQUEST_TIMEOUT, "tell its options", |state| {
                match &state.options {
                    Loading::Waiting => None,
                    Loading::Done => Some(Ok(state.conn.pre_session_options.clone())),
                    Loading::Failed(error) => Some(Err(anyhow!("{error}"))),
                }
            })
            .await??
        } else {
            // Without `session/options` the core has opened a first session, which tells them.
            self.lock().conn.active_thread().config_options().to_vec()
        };
        let told = if has_quota && with_quota {
            // In a task of its own: a session opened for it is closed also if nobody waits any more.
            let (agent, cwd) = (Arc::clone(self), cwd.to_path_buf());
            let asked = tokio::spawn(async move { agent.fresh_quota(&cwd).await });
            asked.await.ok().flatten()
        } else if with_quota && antigravity::is_it(&self.profile) {
            let told = antigravity::quota(&self.profile).await;
            if told.is_some() {
                self.lock().conn.quota.clone_from(&told);
            }
            told
        } else {
            None
        };
        let state = self.lock();
        let quota_is_old = told.is_none() && state.conn.quota.is_some();
        Ok(Offer {
            capabilities: state.conn.capabilities.clone(),
            options,
            quota: told.or_else(|| state.conn.quota.clone()),
            quota_is_old,
        })
    }

    /// The quota as it is now: what the agent uses elsewhere it may not tell by itself.
    ///
    /// Claude Code learns its quota through a session, and without one repeats what it knew. The
    /// session needs no prompt for it.
    async fn fresh_quota(&self, cwd: &Path) -> Option<Vec<QuotaPoolUi>> {
        // One after the other: they would open and close sessions for each other.
        let mut needs_session = self.quota_needs_session.lock().await;
        let has_session = {
            let state = self.lock();
            let mut sessions = state.conn.sessions.keys();
            sessions.any(|session| !state.closing.contains(session))
        };
        if has_session || *needs_session != Some(true) {
            let told = self.ask_quota().await?;
            if has_session || *needs_session == Some(false) || !told.is_empty() {
                return Some(told);
            }
        }
        let session = self.create(cwd, &Setup::default(), None, None).await.ok()?;
        let told = self.ask_quota().await;
        {
            let mut state = self.lock();
            state.closing.insert(session.clone());
            state.conn.send(AgentRequest::CloseSession {
                session_id: session,
            });
        }
        let told = told?;
        if needs_session.is_none() || !told.is_empty() {
            *needs_session = Some(!told.is_empty());
        }
        Some(told)
    }

    async fn ask_quota(&self) -> Option<Vec<QuotaPoolUi>> {
        let (reply, answer) = async_channel::bounded(1);
        self.lock().conn.send(AgentRequest::QueryQuota { reply });
        let told = tokio::time::timeout(QUOTA_TIMEOUT, answer.recv()).await;
        told.ok()?.ok()?.ok()
    }

    /// Whether something in `session` may have been changed by the agent: it has done more than to
    /// read, to think and to hand in its answer, or had a subagent.
    pub fn has_acted(&self, session: &str) -> bool {
        let state = self.lock();
        let entries = state.thread(session).map_or(&[][..], |t| t.entries());
        let changes = |call: &ToolCallEntry| {
            !matches!(call.kind.as_deref(), Some("read" | "search" | "think")) && !is_the_tool(call)
        };
        state.with_subagents.contains(session)
            || entries
                .iter()
                .any(|entry| matches!(entry, ThreadEntry::ToolCall(call) if changes(call)))
    }

    /// Both ACP requests address a session by ID, even when it is not open here.
    pub async fn set_session(
        &self,
        session: &str,
        title: Option<String>,
    ) -> Result<Option<String>> {
        self.connected().await?;
        let (reply, answer) = oneshot::channel();
        {
            let mut state = self.lock();
            let caps = &state.conn.capabilities;
            let remove = title.is_none();
            let session_id = session.to_owned();
            let request = if let Some(title) = title {
                if !caps.can_set_title {
                    bail!(
                        "{} can't set session titles. See `agent_info`.",
                        self.profile.name
                    );
                }
                AgentRequest::SetSessionTitle { session_id, title }
            } else {
                if !caps.can_delete_session {
                    bail!(
                        "{} can't delete sessions. See `agent_info`.",
                        self.profile.name
                    );
                }
                if state.busy(session) || state.queues.contains_key(session) {
                    bail!(
                        "Session `{session}` is busy. Wait for the prompt to end or use `cancel_prompt`."
                    );
                }
                AgentRequest::DeleteSession { session_id }
            };
            if state.edits.contains_key(session) {
                bail!("Session `{session}` is being changed. Wait for that to finish.");
            }
            state
                .edits
                .insert(session.to_owned(), Edit { remove, reply });
            state.conn.send(request);
        }
        tokio::time::timeout(REQUEST_TIMEOUT, answer).await
            .with_context(|| format!("No reply to the change of session `{session}`. Check the agent before retrying."))?
            .context("The agent ended before it answered.")?
            .map_err(anyhow::Error::msg)
    }

    async fn try_title(&self, session: &str, title: Option<String>) -> Option<String> {
        let title = title?;
        self.set_session(session, Some(title))
            .await
            .err()
            .map(|error| error.to_string())
    }

    /// Run `prompt` as one turn. Dropping the future cancels the turn; the session stays.
    pub async fn ask(self: &Arc<Self>, prompt: Prompt, user: &impl User) -> Result<Answer> {
        self.connected().await?;
        let bypassed = prompt.caller.nested || prompt.viewed.is_some();
        let claimed = match (&prompt.session, prompt.delivery) {
            (None, _) => {
                if !user.admit().await {
                    bail!("The server is ending.");
                }
                None
            }
            (Some(session), _) if prompt.viewed.is_some() => {
                // As ACP leaves it to the agent: what can't come into the turn waits for its end.
                if self.can_steer()
                    && let Ok(Some(answer)) = self.steer(session, &prompt, user).await
                {
                    return Ok(answer);
                }
                Some(self.queue(session, true, user).await?)
            }
            (Some(session), None) if bypassed => {
                // Bypassed prompts pass reservations that only wait for a place, while still
                // excluding real turns in the same session.
                let running = RunningTurn::claim_bypassed(self, session)?;
                if !user.admit().await {
                    bail!("The server is ending.");
                }
                Some(running)
            }
            (Some(session), None) => {
                // Reserve the session while waiting for a place, rejecting already-busy sessions
                // immediately. Bypassed prompts may pass this reservation until we are admitted.
                let place = Place::try_new_free(self, session)?;
                if !user.admit().await {
                    bail!("The server is ending.");
                }
                place.set_waiting_for_place(false);
                let running = self
                    .until(|state| {
                        (!state.busy(session)
                            && !state.has_real_waiter_ahead(session, place.number))
                        .then(|| RunningTurn::claim_in(state, self, session))
                    })
                    .await??;
                drop(place);
                Some(running)
            }
            (Some(session), Some(delivery)) => {
                if delivery == Delivery::Steer
                    && let Some(answer) = self.steer(session, &prompt, user).await?
                {
                    return Ok(answer);
                }
                Some(self.queue(session, bypassed, user).await?)
            }
        };
        // What opens and leaves a session runs to its end also if nobody waits for it any more:
        // the next prompt must not find it half done.
        let entering = tokio::spawn(InUse::new(self).enter(claimed, prompt));
        let (running, prompt) = entering.await??;
        prompt.record.lock().session = Some(running.session.clone());
        user.session(&running.session);
        let title_error = self.try_title(&running.session, prompt.title.clone()).await;
        let record = prompt.record.clone();
        let ending = self.lock().begin(&running.session, &prompt);
        let mut answer = self.run(&running.session, prompt, user).await;
        if let Ok(answer) = &mut answer {
            answer.title_error = title_error;
            let (media, left_out) = {
                let state = self.lock();
                let mut record = record.lock();
                answer.usage = record.usage.clone();
                answer.allowed = record.allowed();
                let thread = state.thread(&running.session);
                thread.map_or_else(Default::default, |thread| record.take_media(thread))
            };
            answer.media = media::save(media).await;
            answer.media_left_out = left_out;
        }
        let worktree = tokio::spawn(running.leave()).await.ok().flatten();
        let answer = match (answer, worktree) {
            (Ok(answer), worktree) => Ok(Answer { worktree, ..answer }),
            (Err(error), Some(worktree)) => Err(anyhow!("{error:#}\n{worktree}")),
            (Err(error), None) => Err(error),
        };
        ending.tell(&answer);
        answer
    }

    fn can_steer(&self) -> bool {
        self.lock().conn.capabilities.steering.is_some()
    }

    /// Set an option of `session` for somebody who looks at it, whether it is open or not.
    pub async fn configure(
        self: &Arc<Self>,
        session: &str,
        cwd: PathBuf,
        option: (String, Value),
    ) -> Result<()> {
        self.connected().await?;
        let (key, value) = option.clone();
        let Ok(claimed) = RunningTurn::claim(self, session) else {
            // The agent decides what that means for the turn.
            return self.set_option(session, &key, &value).await;
        };
        let prompt = Prompt {
            text: String::new(),
            files: Vec::new(),
            cwd,
            worktree: None,
            session: Some(session.to_owned()),
            fork: None,
            title: None,
            delivery: None,
            options: BTreeMap::from([option]),
            setup: Setup::default(),
            tool: None,
            caller: Caller::default(),
            record: Shared::default(),
            viewed: None,
        };
        let entering = tokio::spawn(InUse::new(self).enter(Some(claimed), prompt));
        let (running, prompt) = entering.await??;
        let done = match self.set_again(session, &prompt.options).await {
            Ok(()) => self.set_option(session, &key, &value).await,
            error => error,
        };
        tokio::spawn(running.leave()).await?;
        done
    }

    /// Cancel what `session` does although nobody has asked for it here.
    pub fn cancel(&self, session: &str) {
        self.lock().conn.send(AgentRequest::Cancel {
            session_id: Some(session.to_owned()),
        });
    }

    /// Wait until all prompts before this one are done in `session`, then wait for a place in
    /// the server-wide prompt queue before claiming the turn. Bypassed prompts skip reservations
    /// that are only waiting for a place, while still waiting for real turns.
    async fn queue(
        self: &Arc<Self>,
        session: &str,
        bypassed: bool,
        user: &impl User,
    ) -> Result<RunningTurn> {
        // Until it has its place, whoever does not need one may pass: also if it still waits for
        // another that waits for a place.
        let place = Place::new(self, session, !bypassed);
        let wait_for_session = {
            let state = self.lock();
            state.busy(session)
                || if bypassed {
                    state.has_real_waiter_ahead(session, place.number)
                } else {
                    state.has_any_waiter_ahead(session, place.number)
                }
        };
        if wait_for_session {
            user.queued(session);
            self.until(|state| {
                let ahead = if bypassed {
                    state.has_real_waiter_ahead(session, place.number)
                } else {
                    state.has_any_waiter_ahead(session, place.number)
                };
                (!state.busy(session) && !ahead).then_some(())
            })
            .await?;
        }
        if !user.admit().await {
            bail!("The server is ending.");
        }
        place.set_waiting_for_place(false);
        let running = self
            .until(|state| {
                (!state.busy(session) && !state.has_real_waiter_ahead(session, place.number))
                    .then(|| RunningTurn::claim_in(state, self, session))
            })
            .await??;
        drop(place);
        user.session(session);
        Ok(running)
    }

    /// Bring `prompt` into the turn that runs in `session`. `None` if there is none any more: it
    /// needs a turn of its own then.
    async fn steer(
        self: &Arc<Self>,
        session: &str,
        prompt: &Prompt,
        user: &impl User,
    ) -> Result<Option<Answer>> {
        let sent = self.until(|state| {
            let can_steer = state.conn.capabilities.steering.is_some();
            let Some(turn) = state.turns.get_mut(session) else {
                return Some(Ok(None));
            };
            if !can_steer {
                return Some(Err(anyhow!(
                    "{} takes no prompts into a running turn. Use `delivery: \"queue\"`, or cancel \
                     the turn and go on in the session.",
                    self.profile.name
                )));
            }
            // Its prompt may be on its way still, or it is just ending.
            if !turn.begun || turn.early_end.is_some() || turn.end.is_some() {
                return None;
            }
            // If the turn has ended when it arrives, the agent can begin a new one with it. That is ours too.
            turn.may_go_on = true;
            // Before the agent has it. Also if it does not take it: that does no harm.
            if prompt.record.lock().asks() {
                turn.record.lock().ask();
            }
            let turn = turn.number;
            let id = state.next_request();
            let (text, files) = (prompt.text.clone(), prompt.files.clone());
            state.steers.insert(id, Steer::new(session));
            state.conn.steer(session, id, text, files, prompt.blocks());
            Some(Ok(Some((Waiting { agent: self, id }, turn))))
        });
        let Some((waiting, turn)) = sent.await?? else {
            return Ok(None);
        };
        match waiting.answer().await? {
            Ok(Steered::Injected) => {}
            Ok(Steered::NoTurn) => {
                let over = self.until(|state| {
                    let turn = state.turns.get(session).filter(|t| t.number == turn);
                    let runs = turn.is_some_and(|t| t.end.is_none() && t.early_end.is_none());
                    (!runs).then_some(())
                });
                // To wait for its turn instead could be for ever: what the agent waits for may be
                // an answer of who steers it.
                let Ok(over) = tokio::time::timeout(SETTLE_TIME, over).await else {
                    bail!(
                        "{} takes no prompt at this point of its turn, for example as it waits for an \
                         answer to a question. Try it again later, or use `delivery: \"queue\"`.",
                        self.profile.name
                    );
                };
                over?;
                return Ok(None);
            }
            Err(error) => bail!("{}: {error}", self.profile.name),
        }
        if let Some(viewed) = &prompt.viewed {
            let _ = viewed.taken.send(None);
            if let Some(turn) = self.lock().turns.get_mut(session) {
                turn.added.push(start_of(&prompt.text));
            }
        }
        {
            let state = self.lock();
            let mut record = prompt.record.lock();
            record.session = Some(session.to_owned());
            record.model = state.model(session);
        }
        user.steered(session);
        Ok(Some(Answer {
            agent: self.profile.id.clone(),
            session: session.to_owned(),
            text:
                "The agent has it in the turn that runs. What it says to it comes with the answer \
                   of the prompt that has begun the turn."
                    .into(),
            data: None,
            media: Vec::new(),
            media_left_out: 0,
            usage: Usage::default(),
            allowed: 0,
            stop_reason: None,
            failed: false,
            worktree: None,
            steered: true,
            title_error: self.try_title(session, prompt.title.clone()).await,
            added: Vec::new(),
        }))
    }

    /// Have the agent say what came of all prompts for the turn of `session`, unless that goes on.
    async fn settle_steers(&self, session: &str) {
        let answered = self.within(REQUEST_TIMEOUT, "take the prompt", |state| {
            let mut turn = state.turns.get(session).into_iter();
            let goes_on = turn.any(|turn| turn.early_end.is_none());
            (goes_on || !state.is_steered(session)).then_some(())
        });
        if answered.await.is_err() {
            self.lock()
                .drop_steers(session, "The agent has not taken it.");
        }
    }

    /// A new session for `prompt`, and its turn.
    async fn open(self: &Arc<Self>, prompt: &Prompt) -> Result<RunningTurn> {
        let mut cwd = prompt.cwd.clone();
        let mut worktree = None;
        if let Some(origin) = prompt.worktree.clone() {
            let fresh = tokio::task::spawn_blocking(|| origin.worktree()).await??;
            cwd = fresh.cwd();
            worktree = Some(fresh);
        }
        let tool = prompt.tool.as_ref();
        let session = self
            .create(&cwd, &prompt.setup, tool, prompt.fork.as_ref())
            .await?;
        let running = RunningTurn::claim(self, &session)?;
        let opened = Opened {
            cwd,
            setup: prompt.setup.clone(),
            options: Vec::new(),
            worktree: worktree.map(Fresh::keep),
        };
        self.lock().known.lock().insert(session, opened);
        Ok(running)
    }

    /// Whether `prompt` can go on in `session` at all, before anything is done for it.
    fn check(&self, session: &str, prompt: &Prompt) -> Result<()> {
        self.servers(prompt.tool.as_ref())?;
        let state = self.lock();
        if matches!(state.resumed.get(session), Some(Resume::Waiting(_))) {
            bail!("`{session}` is still being opened.");
        }
        // One that only lost its process is open for the caller.
        let is_open = state.thread(session).is_some() || state.known.lock().contains_key(session);
        if is_open && let Some(field) = prompt.setup.field() {
            bail!(
                "`{field}` only counts when a session is opened. This server already knows `{session}`. \
                 Leave it out or use `fork` to give the new session a different setup."
            );
        }
        Ok(())
    }

    /// Make the worktree of `session` anew if it is not there any more.
    async fn enter_worktree(&self, session: &str) -> Result<()> {
        let worktree = self.lock().known.worktree(session);
        let Some(worktree) = worktree.filter(|worktree| !worktree.exists()) else {
            return Ok(());
        };
        // Somebody else has removed it: the agent may still be in the old folder.
        if !self.close(session).await {
            bail!(
                "The worktree of `{session}` is gone, and {} can't open the session again.",
                self.profile.name
            );
        }
        let worktree = tokio::task::spawn_blocking(|| worktree.again()).await??;
        if let Some(opened) = self.lock().known.lock().get_mut(session) {
            opened.worktree = Some(worktree);
        }
        Ok(())
    }

    /// See that `session` has the tool of `prompt`, or one for the same schema. An agent only gets
    /// tools when it opens a session: one that is open is closed first.
    async fn enter_with_tool(&self, session: &str, prompt: &mut Prompt) -> Result<()> {
        let Some(wanted) = &prompt.tool else {
            return Ok(());
        };
        let has = self.lock().tools.get(session).cloned();
        if let Some(tool) = has.filter(|tool| tool.has_schema_of(wanted)) {
            prompt.tool = Some(tool);
        } else if !self.close(session).await {
            bail!(
                "{} can't open a session again, so it can only get a `schema` with the first prompt \
                 of a session.",
                self.profile.name
            );
        }
        Ok(())
    }

    /// What was done in the worktree of `session`, if it has one. If that is nothing, it is removed
    /// until the session goes on: the session is closed first, as the agent's processes are in it.
    async fn leave_worktree(&self, session: &str) -> Option<Report> {
        let worktree = self.lock().known.worktree(session)?;
        if !worktree.exists() {
            return None;
        }
        let read = worktree.clone();
        let mut report = tokio::task::spawn_blocking(move || read.report())
            .await
            .ok()?;
        if report.is_unchanged() && self.close(session).await {
            let removed = tokio::task::spawn_blocking(move || worktree.remove()).await;
            if matches!(removed, Ok(Ok(()))) {
                report.removed();
            }
        }
        Some(report)
    }

    /// Close `session` so that it can be opened again. `false` if the agent can't do that.
    async fn close(&self, session: &str) -> bool {
        {
            let state = self.lock();
            if state.over.is_some() || state.thread(session).is_none() {
                return true;
            }
            if !state.conn.capabilities.can_resume_session {
                return false;
            }
            state.keep_values(session);
            state.conn.send(AgentRequest::CloseSession {
                session_id: session.to_owned(),
            });
        }
        let closed = self.within(REQUEST_TIMEOUT, "close the session", |state| {
            state.thread(session).is_none().then_some(())
        });
        closed.await.is_ok() || self.is_over()
    }

    async fn set_defaults(&self, session: &str, prompt: &Prompt) {
        for (key, value) in &self.profile.default_config_options {
            // The app saved them for this agent: one that is gone is no reason to stop.
            if !prompt.options.contains_key(key) {
                let _ = self.set_option(session, key, value).await;
            }
        }
    }

    /// Set the options for `prompt` in `session`, which is open and claimed, and get its answer.
    async fn run(&self, session: &str, prompt: Prompt, user: &impl User) -> Result<Answer> {
        self.set_again(session, &prompt.options).await?;
        // The model first: which modes and levels there are can depend on it.
        let mut options: Vec<_> = prompt.options.iter().collect();
        options.sort_by_key(|(key, _)| key.as_str() != "model");
        for (key, value) in options {
            self.set_option(session, key, value).await?;
        }
        let Some(tool) = prompt.tool else {
            let Prompt { text, files, .. } = prompt;
            return self.turn(session, text, files, prompt.viewed, user).await;
        };
        let waiting = tool.wait();
        let text = format!("{}\n\n{}", prompt.text, answers::REQUEST);
        let mut answer = self.turn(session, text, prompt.files, None, user).await?;
        if !waiting.is_answered() && !answer.failed && answer.stop_reason.is_none() {
            let text = std::mem::take(&mut answer.text);
            let reminder = answers::REMINDER.to_owned();
            let added = std::mem::take(&mut answer.added);
            answer = self.turn(session, reminder, Vec::new(), None, user).await?;
            answer.added.splice(..0, added);
            answer.text = format!("{text}\n\n{}", answer.text).trim().to_owned();
        }
        match waiting.end() {
            Ok(data) => answer.data = Some(data),
            // Why the turn failed is said already.
            Err(_) if answer.failed => {}
            Err(problem) => {
                let problem = problem.map_or(String::new(), |problem| {
                    format!(" What it tried last did not match:\n{problem}\n")
                });
                answer.failed = true;
                answer.text = format!(
                    "The agent handed in no answer for the `schema`.{problem} It said:\n{}",
                    answer.text
                );
            }
        }
        Ok(answer)
    }

    /// One turn in `session`, which is open and claimed.
    async fn turn(
        &self,
        session: &str,
        text: String,
        files: Vec<PathBuf>,
        viewed: Option<Viewed>,
        user: &impl User,
    ) -> Result<Answer> {
        let (blocks, taken) = viewed.map(|it| (it.blocks, it.taken)).unzip();
        let before = {
            let mut state = self.lock();
            let before = state.thread(session).map_or(0, |t| t.entries().len());
            let number = state.next_request();
            if let (Some(turn), Some(thread)) = (state.turns.get(session), state.thread(session)) {
                let mut record = turn.record.lock();
                record.begin(thread);
                record.model = state.model(session);
                state.permits.give(session, record.permit());
            }
            // Without what is left of the one before.
            if let Some(turn) = state.turns.get_mut(session) {
                *turn = Turn {
                    number,
                    sent: true,
                    about: std::mem::take(&mut turn.about),
                    works: std::mem::take(&mut turn.works),
                    record: turn.record.clone(),
                    taken,
                    ..Turn::default()
                };
            }
            match blocks {
                Some(blocks) => state.conn.prompt_blocks(session, &text, blocks),
                None => {
                    let session = Some(session.to_owned());
                    state.conn.prompt(session, text, files, Vec::new());
                }
            }
            before
        };
        self.follow(session, before, user).await
    }

    /// The end of the turn that runs in `session`, whose entries begin at `before`.
    async fn follow(&self, session: &str, before: usize, user: &impl User) -> Result<Answer> {
        let mut doing = String::new();
        let added;
        let end = loop {
            let step = self
                .until(|state| {
                    let turn = state.turns.get_mut(session)?;
                    if let Some(end) = turn.end.clone() {
                        return Some(Step::End(end));
                    }
                    if turn.begun && turn.early_end.is_some() {
                        return Some(Step::Settle);
                    }
                    if let Some(question) = turn.questions.front() {
                        let mut question = question.clone();
                        let call = state.call_of(session, &question);
                        // Only while the answer is waited for.
                        let tool = state.tools.get(session).filter(|tool| tool.is_open());
                        if let Some(yes) = tool.and_then(|_| question.yes_to_answer(call?)) {
                            return Some(Step::Answer(question.id(), yes));
                        }
                        if let Some(call) = call {
                            question.explain(call);
                        }
                        return Some(Step::Question(question));
                    }
                    state
                        .last_tool_call(session, before)
                        .filter(|title| *title != doing)
                        .map(|title| Step::Doing(title.to_owned()))
                })
                .await?;
            match step {
                Step::End(end) => break end,
                Step::Settle => {
                    self.settle_steers(session).await;
                    let goes_on = self.until(|state| {
                        let turn = state.turns.get(session)?;
                        (turn.early_end.is_none() || turn.end.is_some()).then_some(())
                    });
                    if let Ok(gone) = tokio::time::timeout(SETTLE_TIME, goes_on).await {
                        gone?;
                    } else if let Some(turn) = self.lock().turns.get_mut(session)
                        && let Some(reason) = turn.early_end.take()
                    {
                        turn.end = Some(Ok(reason));
                    }
                }
                Step::Doing(title) => {
                    user.progress(&title);
                    doing = title;
                }
                Step::Question(question) => self.answer(session, &question, user).await?,
                Step::Answer(question, reply) => self.lock().reply(session, question, reply),
            }
        };
        let ((text, _, error), says_nothing) = {
            let mut state = self.lock();
            let turn = state.turns.get_mut(session);
            added = turn.map(|turn| std::mem::take(&mut turn.added));
            let entries = state.thread(session).map_or(&[][..], |t| t.entries());
            let outcome = extract_turn_outcome(entries, before, None);
            let media = media::of(entries.get(before..).unwrap_or_default());
            let says_nothing = outcome.0.is_empty() && media.is_empty();
            (outcome, says_nothing)
        };

        let (stop_reason, rejected) = match end {
            Ok(reason) => (reason.filter(|reason| reason != "end_turn"), None),
            Err(error) => (None, Some(error)),
        };
        let failed = rejected.is_some()
            || (says_nothing && error.is_some())
            || stop_reason.as_ref().is_some_and(|r| r.starts_with("error"));
        Ok(Answer {
            agent: self.profile.id.clone(),
            session: session.to_owned(),
            data: None,
            // From the record, once the prompt is done.
            media: Vec::new(),
            media_left_out: 0,
            usage: Usage::default(),
            allowed: 0,
            text: match rejected.or(error) {
                Some(error) if failed && text.is_empty() => error,
                Some(error) if failed => format!("{text}\n\n{error}"),
                _ => text,
            },
            stop_reason,
            failed,
            worktree: None,
            steered: false,
            title_error: None,
            added: added.unwrap_or_default(),
        })
    }

    async fn create(
        &self,
        cwd: &Path,
        wanted: &Setup,
        tool: Option<&Arc<AnswerTool>>,
        fork: Option<&Fork>,
    ) -> Result<String> {
        let setup = self.setup(wanted, tool)?;
        let request = self.lock().next_request();
        let message = if let Some(fork) = fork {
            let state = self.lock();
            if !state.conn.capabilities.can_fork_session {
                bail!(
                    "{} can't fork sessions. See `fork` in `agent_info`.",
                    self.profile.name
                );
            }
            if let Some(id) = &fork.cursor {
                let cursor = state
                    .thread(&fork.session)
                    .and_then(|thread| thread.cursor(id));
                if !cursor.is_some_and(|c| c.capabilities.can_fork) {
                    bail!(
                        "Session `{}` has no known fork point `{id}`. Leave out `fork_cursor` to fork at the end.",
                        fork.session
                    );
                }
            }
            AgentRequest::DelegatedFork {
                session_id: fork.session.clone(),
                cursor_id: fork.cursor.clone(),
                cwd: cwd.to_owned(),
                setup,
                delegation_id: request,
            }
        } else {
            AgentRequest::NewSession {
                cwd: Some(cwd.to_owned()),
                setup,
                delegation_id: Some(request),
            }
        };
        let message = with_secrets(message).await?;
        self.lock().conn.send(message);
        let created = self.within(REQUEST_TIMEOUT, "open a session", |state| {
            state.created.remove(&request)
        });
        let session = created
            .await?
            .map_err(|error| anyhow!("{}: {error}", self.profile.name))?;
        self.keep_tool(&session, tool);
        Ok(session)
    }

    fn setup(&self, wanted: &Setup, tool: Option<&Arc<AnswerTool>>) -> Result<SessionSetupOptions> {
        let caps = self.lock().conn.capabilities.clone();
        let agent = &self.profile.name;
        if wanted.system_prompt.is_some() && !caps.can_system_prompt {
            bail!("{agent} can't append a system prompt. See `system_prompt` in `agent_info`.");
        }
        if wanted.directories.is_some() && !caps.can_additional_directories {
            bail!("{agent} can't take additional directories. See `directories` in `agent_info`.");
        }
        let mut setup = SessionSetupOptions {
            meta: merged(self.profile.meta.as_ref(), wanted.meta.as_ref()).map(Box::new),
            system_prompt: wanted.system_prompt.clone(),
            additional_directories: wanted.directories.clone().unwrap_or_default(),
            mcp_servers: self.servers(tool)?,
            ..Default::default()
        };
        if let Some(names) = &wanted.mcp_servers {
            let remote = matches!(self.profile.source, AgentSource::Remote { .. });
            mcp_servers::attach(&self.profiles, names, agent, remote, &caps, &mut setup)?;
        }
        Ok(setup)
    }

    /// The MCP server to open a session with, for `tool`.
    fn servers(&self, tool: Option<&Arc<AnswerTool>>) -> Result<Vec<McpServerConfig>> {
        let Some(tool) = tool else {
            return Ok(Vec::new());
        };
        let is_remote = matches!(self.profile.source, AgentSource::Remote { .. });
        let state = self.lock();
        let capabilities = &state.conn.capabilities;
        // One that the agent starts ends with the session. A remote agent can't start ours.
        let can_start = capabilities.can_mcp_stdio && !is_remote;
        if !can_start && !capabilities.can_mcp_acp {
            bail!(
                "{} takes no MCP server from here, which it needs for a `schema`.",
                self.profile.name
            );
        }
        Ok(vec![tool.server(!can_start)])
    }

    fn keep_tool(&self, session: &str, tool: Option<&Arc<AnswerTool>>) {
        if let Some(tool) = tool {
            let mut state = self.lock();
            state.tools.insert(session.to_owned(), Arc::clone(tool));
        }
    }

    /// Open `session` again if this process has not got it open already.
    async fn resume(&self, session: &str, prompt: &Prompt) -> Result<()> {
        let opened = {
            let state = self.lock();
            let is_open = match state.resumed.get(session) {
                Some(resume) => matches!(resume, Resume::Open),
                None => state.thread(session).is_some(),
            };
            if is_open {
                return Ok(());
            }
            let known = state.known.lock().get(session).cloned();
            known.unwrap_or_else(|| Opened {
                cwd: prompt.cwd.clone(),
                setup: prompt.setup.clone(),
                ..Default::default()
            })
        };
        let request = with_secrets(AgentRequest::ResumeSession {
            session_id: session.to_owned(),
            cwd: opened.cwd.clone(),
            title: None,
            cursor: None,
            setup: self.setup(&opened.setup, prompt.tool.as_ref())?,
        })
        .await?;
        {
            let mut state = self.lock();
            state
                .resumed
                .insert(session.to_owned(), Resume::Waiting(Box::new(opened)));
            state.conn.send(request);
        }
        self.within(
            REQUEST_TIMEOUT,
            "open the session again",
            |state| match state.resumed.get(session)? {
                Resume::Waiting(_) => None,
                Resume::Open => Some(Ok(())),
                Resume::Failed(error) => Some(Err(anyhow!("{error}"))),
            },
        )
        .await??;
        self.keep_tool(session, prompt.tool.as_ref());
        Ok(())
    }

    /// Set the options that `session` had in an earlier process, or else a restriction such as a
    /// read-only mode would be gone. What `wanted` sets is taken from there.
    async fn set_again(&self, session: &str, wanted: &BTreeMap<String, Value>) -> Result<()> {
        // The model first: which options and values there are can depend on it.
        let (mut set, model) = {
            let state = self.lock();
            if !state.unset.contains(session) {
                return Ok(());
            }
            let model = state.option_id(session, "model");
            let known = state.known.lock();
            let set = known.get(session).map_or(Vec::new(), |s| s.options.clone());
            (set, model)
        };
        set.sort_by_key(|(id, _)| Some(id) != model.as_ref());
        for (id, value) in set {
            let (is_there, instead) = {
                let state = self.lock();
                let mut wanted = wanted.iter();
                let instead = wanted.find(|(key, _)| {
                    **key == id || state.option_id(session, key).as_ref() == Some(&id)
                });
                let is_there = state.option_id(session, &id).is_some();
                (is_there, instead.map(|(_, value)| value))
            };
            // The model the caller changes to does not have it.
            if !is_there && instead.is_none() && wanted.contains_key("model") {
                continue;
            }
            let value = instead.unwrap_or(&value);
            let done = self.set_option(session, &id, value).await;
            done.with_context(|| {
                format!("`{session}` was opened again, but not all its options could be set")
            })?;
        }
        self.lock().unset.remove(session);
        Ok(())
    }

    /// Set a session option and wait until the agent has confirmed it. A turn must not run with
    /// another model or mode than the caller asked for, so everything else is an error.
    async fn set_option(&self, session: &str, key: &str, wanted: &Value) -> Result<()> {
        let id = {
            let mut state = self.lock();
            let options = state
                .thread(session)
                .map(|thread| thread.config_options().to_vec())
                .unwrap_or_default();
            let option = find_option(&options, key).with_context(|| {
                let known: Vec<&str> = options.iter().map(|option| option.id.as_str()).collect();
                format!(
                    "{} has no session option `{key}` (it has: {})",
                    self.profile.name,
                    known.join(", ")
                )
            })?;
            let value = option_value(option, wanted)?;
            if is_set(option, wanted) {
                state.keep_option(session, &option.id, wanted);
                return Ok(());
            }
            state.errors.remove(session);
            state.conn.send(AgentRequest::SetConfigOption {
                session_id: Some(session.to_owned()),
                config_id: option.id.clone(),
                value,
            });
            option.id.clone()
        };
        self.within(REQUEST_TIMEOUT, "set the option", |state| {
            if let Some(error) = state.errors.remove(session) {
                return Some(Err(anyhow!("{key}: {error}")));
            }
            let option = find_option(state.thread(session)?.config_options(), &id)?;
            if !is_set(option, wanted) {
                return None;
            }
            state.keep_option(session, &id, wanted);
            Some(Ok(()))
        })
        .await?
    }

    /// Have `user` answer `question`, unless the agent takes it back, ends the turn meanwhile, or
    /// the client fails to answer within [`QUESTION_TIMEOUT`].
    async fn answer(&self, session: &str, question: &Question, user: &impl User) -> Result<()> {
        self.answer_within(session, question, user, QUESTION_TIMEOUT)
            .await
    }

    async fn answer_within(
        &self,
        session: &str,
        question: &Question,
        user: &impl User,
        timeout: Duration,
    ) -> Result<()> {
        let withdrawn = self.until(|state| {
            let turn = state.turns.get(session)?;
            let is_over = turn.end.is_some() || (turn.begun && turn.early_end.is_some());
            let open = !is_over && turn.questions.iter().any(|q| q.id() == question.id());
            (!open).then_some(())
        });
        let works = self
            .lock()
            .turns
            .get(session)
            .map(|turn| turn.works.clone());
        let asker = Asker {
            name: self.profile.name.clone(),
            agent: self.profile.id.clone(),
            session: session.to_owned(),
            works: works.unwrap_or_default(),
        };
        {
            let state = self.lock();
            let about = state.turns.get(session).map(|turn| turn.about.clone());
            state.events.send(events::QUESTION, || {
                let mut about = about.unwrap_or_default();
                about.extend(question.describe());
                about
            });
        }
        let result = tokio::select! {
            biased;
            withdrawn = withdrawn => return withdrawn,
            result = tokio::time::timeout(timeout, user.ask(&asker, question)) => result,
        };
        let mut state = self.lock();
        match result {
            Ok(Some(result)) => state.reply(session, question.id(), question.reply(&result)),
            // It stays with those who look at the session, or is refused if nobody does.
            Ok(None) => state.leave_open(session, question.id()),
            Err(_) => {
                state.reply(session, question.id(), question.cancelled());
                return Err(unanswered_error(&asker.name, session, question, timeout));
            }
        }
        Ok(())
    }
}

enum Step {
    Settle,
    End(Result<Option<String>, String>),
    Question(Question),
    /// To a question that the user is not asked.
    Answer(u64, Reply),
    Doing(String),
}

fn is_busy(session: &str) -> String {
    format!(
        "Session `{session}` is still busy with another prompt. Say what to do with yours: \
         `delivery: \"steer\"` brings it into the running turn, \"queue\" has it wait for the end."
    )
}

struct Queued {
    number: u64,
    /// It has no place in the server's prompt queue yet.
    waiting_for_place: bool,
}

/// A place in the queue of a session. Dropped, it is free.
struct Place {
    agent: InUse,
    session: String,
    number: u64,
}

impl Place {
    fn new(agent: &Arc<Agent>, session: &str, waiting_for_place: bool) -> Self {
        let mut state = agent.lock();
        let number = state.next_request();
        let queue = state.queues.entry(session.to_owned()).or_default();
        queue.push_back(Queued {
            number,
            waiting_for_place,
        });
        Self {
            agent: InUse::new(agent),
            session: session.to_owned(),
            number,
        }
    }

    /// Reserve `session` only if no turn or queued prompt already holds it.
    fn try_new_free(agent: &Arc<Agent>, session: &str) -> Result<Self> {
        let mut state = agent.lock();
        if state.edits.get(session).is_some_and(|edit| edit.remove) {
            bail!("Session `{session}` is being deleted.");
        }
        if state.queues.contains_key(session) || state.busy(session) {
            bail!(is_busy(session));
        }
        let number = state.next_request();
        state
            .queues
            .entry(session.to_owned())
            .or_default()
            .push_back(Queued {
                number,
                waiting_for_place: true,
            });
        Ok(Self {
            agent: InUse::new(agent),
            session: session.to_owned(),
            number,
        })
    }

    fn set_waiting_for_place(&self, waiting: bool) {
        if let Ok(mut state) = self.agent.state.lock()
            && let Some(queue) = state.queues.get_mut(&self.session)
            && let Some(entry) = queue.iter_mut().find(|entry| entry.number == self.number)
        {
            entry.waiting_for_place = waiting;
        }
        self.agent.changed.send_replace(());
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Ok(mut state) = self.agent.state.lock()
            && let Some(queue) = state.queues.get_mut(&self.session)
        {
            queue.retain(|entry| entry.number != self.number);
            if queue.is_empty() {
                state.queues.remove(&self.session);
            }
        }
        self.agent.changed.send_replace(());
    }
}

/// The one turn a session can run. Dropped before it is left, it cancels the turn, and leaves the
/// session's worktree once the agent has stopped.
struct RunningTurn {
    agent: InUse,
    session: String,
    is_left: bool,
}

impl RunningTurn {
    fn claim(agent: &Arc<Agent>, session: &str) -> Result<Self> {
        let mut state = agent.lock();
        if state.queues.contains_key(session) {
            bail!(is_busy(session));
        }
        Self::claim_in(&mut state, agent, session)
    }

    /// Claim `session` for a bypassed prompt, passing reservations that only wait for a place.
    fn claim_bypassed(agent: &Arc<Agent>, session: &str) -> Result<Self> {
        let mut state = agent.lock();
        if state
            .queues
            .get(session)
            .is_some_and(|queue| queue.iter().any(|entry| !entry.waiting_for_place))
        {
            bail!(is_busy(session));
        }
        Self::claim_in(&mut state, agent, session)
    }

    fn claim_in(state: &mut State, agent: &Arc<Agent>, session: &str) -> Result<Self> {
        if state.edits.get(session).is_some_and(|edit| edit.remove) {
            bail!("Session `{session}` is being deleted.");
        }
        if state.busy(session) {
            bail!(is_busy(session));
        }
        Ok(Self::new(state, agent, session, Turn::default()))
    }

    fn new(state: &mut State, agent: &Arc<Agent>, session: &str, turn: Turn) -> Self {
        state.turns.insert(session.to_owned(), turn);
        Self {
            agent: InUse::new(agent),
            session: session.to_owned(),
            is_left: false,
        }
    }

    /// The end of the turn, with what was done in the session's worktree.
    async fn leave(mut self) -> Option<Report> {
        self.is_left = true;
        self.agent.leave_worktree(&self.session).await
    }

    /// Cancel it if it still runs. The session is free for another one.
    fn give_back(&self) {
        let Ok(mut state) = self.agent.state.lock() else {
            return;
        };
        let Some(turn) = state.turns.remove(&self.session) else {
            return;
        };
        turn.record.lock().ask();
        for question in &turn.questions {
            state.respond(question.id(), question.cancelled());
        }
        state.permits.take(&self.session);
        state.keep_values(&self.session);
        if turn.sent && turn.end.is_none() {
            if !turn.begun {
                // This `cancel` can overtake the prompt: another one follows when it has arrived.
                state.doomed.insert(self.session.clone());
            }
            state.conn.send(AgentRequest::Cancel {
                session_id: Some(self.session.clone()),
            });
        }
    }
}

impl Drop for RunningTurn {
    fn drop(&mut self) {
        self.give_back();
        // Somebody may wait for the session.
        self.agent.changed.send_replace(());
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (agent, session) = (self.agent.clone(), self.session.clone());
        if self.agent.lock().is_steered(&session) {
            let (agent, session) = (agent.clone(), session.clone());
            runtime.spawn(async move { agent.settle_steers(&session).await });
        }
        if self.is_left || self.agent.lock().known.worktree(&session).is_none() {
            return;
        }
        runtime.spawn(async move {
            // The agent needs a moment to stop.
            let running = agent.within(REQUEST_TIMEOUT, "stop", |state| {
                RunningTurn::claim_in(state, &agent, &session).ok()
            });
            if let Ok(running) = running.await {
                running.leave().await;
            } else if agent.is_over() {
                agent.leave_worktree(&session).await;
            }
        });
    }
}

impl Turn {
    /// Follow the turn's own session (not its subagents) after the prompt was sent.
    fn follow(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::PromptRejected { error, .. } => self.end = Some(Err(error.clone())),
            // The agent repeats the prompt to say that it is in the session now.
            AgentEvent::PromptAccepted { .. }
            | AgentEvent::UserMessageChunk { .. }
            | AgentEvent::UserMessagePatch { .. } => self.begun = true,
            AgentEvent::SessionState(SessionActivity::Idle { stop_reason }) => {
                if self.begun && !self.may_go_on {
                    self.end = Some(Ok(stop_reason.clone()));
                } else {
                    self.early_end = Some(stop_reason.clone());
                }
            }
            AgentEvent::SessionState(_)
            | AgentEvent::AgentMessageChunk { .. }
            | AgentEvent::AgentMessagePatch { .. }
            | AgentEvent::AgentThoughtChunk { .. }
            | AgentEvent::ToolCallUpdate { .. } => self.early_end = None,
            _ => {}
        }
    }
}

struct EndingCall {
    session: String,
    subagent: Option<String>,
    id: String,
}

/// All that a tool call of `thread` has done.
pub(crate) fn describe_call(thread: &AcpThread, call: &ToolCallEntry) -> Map<String, Value> {
    let mut about = Map::from_iter([
        ("call".into(), json!(call.id)),
        ("title".into(), json!(call.title)),
        ("status".into(), json!(call.status)),
    ]);
    if let Some(kind) = &call.kind {
        about.insert("kind".into(), json!(kind));
    }
    for (name, raw) in [("input", &call.raw_input), ("output", &call.raw_output)] {
        if let Some(raw) = raw {
            let value = serde_json::from_str(raw).unwrap_or_else(|_| json!(raw));
            about.insert(name.into(), value);
        }
    }
    let (mut texts, mut diffs) = (Vec::new(), Vec::new());
    for block in &call.blocks {
        match block {
            ToolCallBlock::Text(text) => texts.push(text.clone()),
            ToolCallBlock::Diff { patch, .. } => diffs.extend(patch.clone()),
            ToolCallBlock::Terminal { terminal_id } => {
                let terminal = thread.terminal(terminal_id);
                texts.extend(terminal.map(|terminal| terminal.buffer.plain_text()));
            }
            ToolCallBlock::SubagentSession { .. } => {}
        }
    }
    for (name, parts) in [("text", texts), ("diff", diffs)] {
        if !parts.is_empty() {
            about.insert(name.into(), json!(parts.join("\n")));
        }
    }
    if !call.locations.is_empty() {
        let files = call.locations.iter().map(|location| &location.path);
        about.insert("files".into(), json!(files.collect::<Vec<_>>()));
    }
    about
}

/// A tool call of `thread` or of a subagent under it.
fn find_call<'a>(thread: &'a AcpThread, id: &str) -> Option<&'a ToolCallEntry> {
    let own = thread.entries().iter().rev().find_map(|entry| match entry {
        ThreadEntry::ToolCall(call) if call.id == id => Some(call),
        _ => None,
    });
    own.or_else(|| {
        let mut subagents = thread.subagents().values();
        subagents.find_map(|subagent| find_call(subagent, id))
    })
}

impl State {
    fn busy(&self, session: &str) -> bool {
        self.thread(session).is_some_and(|t| t.is_running())
            || self.is_steered(session)
            || self.turns.contains_key(session)
            || self.doomed.contains(session)
    }

    fn has_any_waiter_ahead(&self, session: &str, number: u64) -> bool {
        self.queues
            .get(session)
            .is_some_and(|queue| queue.front().is_some_and(|entry| entry.number != number))
    }

    fn has_real_waiter_ahead(&self, session: &str, number: u64) -> bool {
        self.queues.get(session).is_some_and(|queue| {
            queue
                .iter()
                .take_while(|entry| entry.number != number)
                .any(|entry| !entry.waiting_for_place)
        })
    }

    fn thread(&self, session: &str) -> Option<&AcpThread> {
        self.conn.sessions.get(session)
    }

    fn next_request(&mut self) -> u64 {
        self.requests += 1;
        self.requests
    }

    fn model(&self, session: &str) -> Option<String> {
        let option = find_option(self.thread(session)?.config_options(), "model")?;
        current_value(option).as_str().map(str::to_owned)
    }

    /// The ID of the option that `key` means in `session`.
    fn option_id(&self, session: &str, key: &str) -> Option<String> {
        let option = find_option(self.thread(session)?.config_options(), key)?;
        Some(option.id.clone())
    }

    /// Remember an option that was set.
    fn keep_option(&self, session: &str, id: &str, value: &Value) {
        if let Some(opened) = self.known.lock().get_mut(session) {
            opened.options.retain(|(known, _)| known != id);
            opened.options.push((id.to_owned(), value.clone()));
        }
    }

    /// Remember the options that were set as they are now: another model can have changed the
    /// level, or the agent its mode.
    fn keep_values(&self, session: &str) {
        let (Some(thread), None) = (self.thread(session), &self.over) else {
            return;
        };
        if self.unset.contains(session) {
            return;
        }
        if let Some(opened) = self.known.lock().get_mut(session) {
            let options = thread.config_options();
            opened.options.retain_mut(|(id, value)| {
                let option = options.iter().find(|option| option.id == *id);
                option.is_some_and(|option| {
                    *value = current_value(option);
                    true
                })
            });
        }
    }

    fn last_tool_call(&self, session: &str, since: usize) -> Option<&str> {
        let entries = self.conn.sessions.get(session)?.entries().get(since..)?;
        entries.iter().rev().find_map(|entry| match entry {
            ThreadEntry::ToolCall(call) => Some(call.title.as_str()),
            _ => None,
        })
    }

    /// The tool call a permission is about.
    fn call_of(&self, session: &str, question: &Question) -> Option<&ToolCallEntry> {
        let Question::Permission(permission) = question else {
            return None;
        };
        let id = permission.tool_call_id.as_deref()?;
        find_call(self.conn.sessions.get(session)?, id)
    }

    /// Answer a question of the turn in `session`.
    fn reply(&mut self, session: &str, question: u64, reply: Reply) {
        if let Some(turn) = self.turns.get_mut(session) {
            turn.questions.retain(|open| open.id() != question);
        }
        self.respond(question, reply);
    }

    /// Leave a question to others: nobody can be asked here.
    fn leave_open(&mut self, session: &str, question: u64) {
        if let Some(turn) = self.turns.get_mut(session) {
            turn.questions.retain(|open| open.id() != question);
        }
        self.conn.cannot_answer(question);
    }

    fn respond(&mut self, id: u64, reply: Reply) {
        match reply {
            Reply::Permission(decision) => self.conn.respond_permission(id, decision),
            Reply::Elicitation(decision) => self.conn.respond_elicitation(id, decision),
        }
    }

    /// The turn of `prompt` in `session` begins.
    fn begin(&mut self, session: &str, prompt: &Prompt) -> Ending {
        let known = self.known.lock();
        let cwd = known.get(session).map_or(&prompt.cwd, |opened| &opened.cwd);
        let mut about = Map::from_iter([
            ("agent".into(), json!(self.agent)),
            ("session".into(), json!(session)),
            ("cwd".into(), json!(cwd)),
        ]);
        let works = format!("In {}, for: {}", cwd.display(), start_of(&prompt.text));
        drop(known);
        let Caller { client, script, .. } = &prompt.caller;
        let start = Start {
            client: client.clone(),
            script: script.clone(),
            title: start_of(&prompt.text),
        };
        self.hub.started(session, start);
        let before = self.thread(session).map_or(0, |t| t.entries().len());
        self.activity
            .entry(session.to_owned())
            .or_default()
            .begin(before);
        for (name, value) in [("client", client), ("script", script)] {
            if let Some(value) = value {
                about.insert(name.into(), json!(value));
            }
        }
        if let Some(turn) = self.turns.get_mut(session) {
            turn.about = about.clone();
            turn.works = works;
            turn.record = prompt.record.clone();
        }
        Ending {
            events: Arc::clone(&self.events),
            about,
            record: prompt.record.clone(),
        }
    }

    fn tell_end(&mut self, why: &str) {
        if std::mem::take(&mut self.is_there) {
            self.events.send(events::AGENT_ENDED, || {
                Map::from_iter([
                    ("agent".into(), json!(self.agent)),
                    ("reason".into(), json!(why)),
                ])
            });
        }
    }

    /// The tool call that `event` ends, with the subagent that made it.
    fn ending_call(&self, event: &AgentEvent) -> Option<EndingCall> {
        let AgentEvent::SessionEvent { session_id, event } = event else {
            return None;
        };
        let thread = self.thread(session_id)?;
        // What comes outside a turn is history, told when a session is opened again.
        self.turns.get(session_id).filter(|turn| turn.sent)?;
        let (mut subagent, mut inner) = (None, &**event);
        while let AgentEvent::SubagentEvent { session_id, event } = inner {
            (subagent, inner) = (Some(session_id.clone()), event);
        }
        let AgentEvent::ToolCallUpdate { id, status, .. } = inner else {
            return None;
        };
        if !matches!(status, FieldPatch::Set(status) if ToolCallEntry::is_terminal_status(status)) {
            return None;
        }
        let of = subagent
            .as_ref()
            .map_or(Some(thread), |id| thread.find_thread(id));
        let before = of.and_then(|thread| thread.tool_call(id));
        let is_new = before.is_none_or(|call| !ToolCallEntry::is_terminal_status(&call.status));
        is_new.then(|| EndingCall {
            session: session_id.clone(),
            subagent,
            id: id.clone(),
        })
    }

    fn tell_call(&self, ending: EndingCall) {
        let EndingCall {
            session,
            subagent,
            id,
        } = ending;
        let thread = self.thread(&session);
        let thread = thread.and_then(|thread| match &subagent {
            Some(id) => thread.find_thread(id),
            None => Some(thread),
        });
        let (Some(thread), Some(turn)) = (thread, self.turns.get(&session)) else {
            return;
        };
        let Some(call) = thread.tool_call(&id).filter(|call| !is_the_tool(call)) else {
            return;
        };
        self.events.send(events::TOOL_CALL_ENDED, || {
            let mut about = turn.about.clone();
            if let Some(subagent) = subagent {
                about.insert("subagent".into(), json!(subagent));
            }
            about.extend(describe_call(thread, call));
            about
        });
    }

    fn apply(&mut self, event: AgentEvent) {
        let mut unasked = None;
        let ending_call = self.ending_call(&event);
        match &event {
            AgentEvent::SessionCreated {
                session_id,
                delegation_id: Some(request),
                ..
            } => {
                self.created.insert(*request, Ok(session_id.clone()));
            }
            AgentEvent::DelegatedSessionFailed {
                delegation_id,
                error,
            } => {
                self.created.insert(*delegation_id, Err(error.clone()));
            }
            AgentEvent::SessionOptionsLoaded {
                session_id: None, ..
            } => self.options = Loading::Done,
            AgentEvent::SessionResumed { session_id, .. } => {
                let before = self.resumed.insert(session_id.clone(), Resume::Open);
                if let Some(Resume::Waiting(opened)) = before {
                    self.known.lock().insert(session_id.clone(), *opened);
                    self.unset.insert(session_id.clone());
                }
            }
            AgentEvent::SessionInfoUpdated {
                session_id,
                title: FieldPatch::Set(title),
                ..
            } => {
                if self.edits.get(session_id).is_some_and(|edit| !edit.remove)
                    && let Some(edit) = self.edits.remove(session_id)
                {
                    let _ = edit.reply.send(Ok(Some(title.clone())));
                }
                // A rename can target an inactive session or one never opened here.
                if let Some(thread) = self.conn.sessions.get_mut(session_id) {
                    thread.apply_event(&event);
                }
                return;
            }
            AgentEvent::SessionDeleted { session_id } => {
                self.known.lock().remove(session_id);
                self.resumed.remove(session_id);
                self.unset.remove(session_id);
                self.errors.remove(session_id);
                self.with_subagents.remove(session_id);
                self.activity.remove(session_id);
                self.tools.remove(session_id);
                self.closing.remove(session_id);
                if let Some(edit) = self.edits.remove(session_id) {
                    let _ = edit.reply.send(Ok(None));
                }
            }
            // One that could not be opened is closed too, before the error tells why.
            AgentEvent::SessionClosed { session_id } => {
                self.activity.remove(session_id);
                self.closing.remove(session_id);
                self.tools.remove(session_id);
                if let Some(turn) = self.turns.get_mut(session_id).filter(|turn| turn.sent) {
                    let closed = || Err("The session was closed.".into());
                    turn.end.get_or_insert_with(closed);
                }
                if matches!(self.resumed.get(session_id), Some(Resume::Open)) {
                    self.resumed.remove(session_id);
                }
                self.drop_steers(session_id, "The session was closed.");
            }
            // An edit failure belongs to its caller, not the active thread.
            AgentEvent::Error(error) if self.fail_edit(error) => return,
            AgentEvent::Error(error) => self.note_error(error),
            AgentEvent::SteerAnswered { id, result } => self.answer_steer(*id, result.clone()),
            // Not about a session, or about one the core does not know: whose turn it belongs to
            // is only clear if there is just one.
            AgentEvent::PermissionRequested(_) | AgentEvent::ElicitationRequested(_) => {
                let mut sessions = self.turns.keys();
                let session = match (sessions.next(), sessions.next()) {
                    (Some(session), None) => session.clone(),
                    _ => String::new(),
                };
                unasked = self.note(&session, &event);
            }
            AgentEvent::PermissionCancelled { request_id }
            | AgentEvent::ElicitationCancelled { request_id } => {
                for turn in self.turns.values_mut() {
                    turn.questions.retain(|open| open.id() != *request_id);
                }
            }
            AgentEvent::SessionEvent { session_id, event } => {
                if matches!(
                    **event,
                    AgentEvent::SubagentEvent { .. } | AgentEvent::SubagentUpdated { .. }
                ) {
                    self.with_subagents.insert(session_id.clone());
                }
                unasked = self.note(session_id, event);
            }
            _ => {}
        }
        let over = match &event {
            AgentEvent::Disconnected { reason } => Some(reason.clone()),
            AgentEvent::AuthRequired { .. } => Some(None),
            _ => None,
        };
        self.conn.apply_event(event);
        if let Some(call) = ending_call {
            self.tell_call(call);
        }
        if !self.is_there && self.over.is_none() && self.conn.is_connected() {
            self.is_there = true;
            self.events.send(events::AGENT_STARTED, || {
                Map::from_iter([("agent".into(), json!(self.agent))])
            });
        }
        if let Some(question) = unasked {
            self.conn.cannot_answer(question.id());
        }
        if let Some(reason) = over {
            let why = self.why_over(reason);
            self.tell_end(&why);
            self.edits.clear();
            self.over = Some(why);
        }
    }

    /// Whether the agent has a prompt for the turn of `session` and has not said what came of it.
    fn is_steered(&self, session: &str) -> bool {
        let mut steers = self.steers.values();
        steers.any(|steer| steer.session == session && steer.answer.is_none())
    }

    fn answer_steer(&mut self, id: u64, answer: Result<Steered, String>) {
        let Some(steer) = self.steers.get_mut(&id) else {
            return;
        };
        if answer == Ok(Steered::Injected) && !self.turns.contains_key(&steer.session) {
            // That turn was cancelled, and so is what the agent makes of this one.
            self.conn.send(AgentRequest::Cancel {
                session_id: Some(steer.session.clone()),
            });
        }
        steer.answer = Some(answer);
        if steer.is_left {
            self.steers.remove(&id);
        }
    }

    /// There will be no answers any more.
    fn drop_steers(&mut self, session: &str, why: &str) {
        let open = |(id, steer): (&u64, &Steer)| {
            (steer.session == session && steer.answer.is_none()).then_some(*id)
        };
        for id in self.steers.iter().filter_map(open).collect::<Vec<_>>() {
            self.answer_steer(id, Err(why.to_owned()));
        }
    }

    /// The core tells failed requests as text that names what was asked for.
    fn fail_edit(&mut self, error: &str) -> bool {
        let mut failed = self.edits.extract_if(|session, edit| {
            let action = if edit.remove { "delete" } else { "rename" };
            error.starts_with(&format!("Failed to {action} session `{session}`:"))
        });
        let Some((_, edit)) = failed.next() else {
            return false;
        };
        let _ = edit.reply.send(Err(error.to_owned()));
        true
    }

    fn note_error(&mut self, error: &str) {
        if matches!(self.options, Loading::Waiting) && error.contains("session options") {
            self.options = Loading::Failed(error.to_owned());
        }
        for (session, resume) in &mut self.resumed {
            if matches!(resume, Resume::Waiting(_)) && error.contains(&format!("`{session}`")) {
                *resume = Resume::Failed(error.to_owned());
            }
        }
    }

    /// Follow the turn of `session`. Returns a question nobody waits for.
    fn note(&mut self, session: &str, event: &AgentEvent) -> Option<Question> {
        let turn = self.turns.get_mut(session);
        // A subagent's questions are the turn's too; the rest of what it does is its own.
        let mut inner = event;
        while let AgentEvent::SubagentEvent { event, .. } = inner {
            inner = event;
        }
        let question = match inner {
            AgentEvent::PermissionRequested(request) => {
                Question::Permission(request.clone().into())
            }
            AgentEvent::ElicitationRequested(request) => Question::Elicitation(request.clone()),
            AgentEvent::PermissionCancelled { request_id }
            | AgentEvent::ElicitationCancelled { request_id } => {
                if let Some(turn) = turn {
                    turn.questions.retain(|open| open.id() != *request_id);
                }
                return None;
            }
            _ => {
                if let Some(turn) = turn.filter(|turn| turn.sent) {
                    turn.follow(event);
                    if let AgentEvent::TokenUsage(usage) = event
                        && let Some(progress) = self.activity.get_mut(session)
                    {
                        progress.add(usage);
                    }
                    if let Some(thread) = self.conn.sessions.get(session) {
                        turn.record.lock().follow(event, thread);
                    }
                }
                match event {
                    AgentEvent::PromptAccepted { message_id }
                        if let Some(turn) = self.turns.get_mut(session)
                            && let Some(taken) = turn.taken.take() =>
                    {
                        let _ = taken.send(Some(message_id.clone()));
                    }
                    AgentEvent::Error(error) => {
                        self.errors.insert(session.to_owned(), error.clone());
                    }
                    AgentEvent::PromptAccepted { .. } if self.doomed.remove(session) => {
                        self.conn.send(AgentRequest::Cancel {
                            session_id: Some(session.to_owned()),
                        });
                    }
                    AgentEvent::PromptRejected { .. } => {
                        self.doomed.remove(session);
                    }
                    _ => {}
                }
                return None;
            }
        };
        match turn {
            Some(turn) => {
                turn.questions.push_back(question);
                turn.early_end = None;
                None
            }
            None => Some(question),
        }
    }

    fn why_over(&self, reason: Option<String>) -> String {
        if let ConnectionStatus::AuthRequired {
            methods, message, ..
        } = &self.conn.status
        {
            let methods: Vec<&str> = methods.iter().map(|m| m.name.as_str()).collect();
            return format!(
                "it needs a login first{}. Log in with the agent's own command or in the \
                 agentpool-rs app ({}).",
                message
                    .as_ref()
                    .map(|m| format!(" ({m})"))
                    .unwrap_or_default(),
                methods.join(", ")
            );
        }
        let mut text = reason
            .or_else(|| self.conn.last_error.clone())
            .unwrap_or_else(|| "it has ended".into());
        let stderr: Vec<&str> = self
            .conn
            .stderr_tail
            .iter()
            .rev()
            .take(5)
            .map(String::as_str)
            .collect();
        for line in stderr.into_iter().rev() {
            text.push_str(&format!("\n{line}"));
        }
        text
    }
}

/// The name of an option's category, as callers can use it.
pub fn category_name(category: ConfigCategoryUi) -> Option<&'static str> {
    match category {
        ConfigCategoryUi::Mode => Some("mode"),
        ConfigCategoryUi::Model => Some("model"),
        ConfigCategoryUi::ThoughtLevel => Some("thought_level"),
        ConfigCategoryUi::Speed => Some("speed"),
        ConfigCategoryUi::ModelConfig | ConfigCategoryUi::Other => None,
    }
}

pub fn find_option<'a>(options: &'a [ConfigOptionUi], key: &str) -> Option<&'a ConfigOptionUi> {
    options.iter().find(|option| option.id == key).or_else(|| {
        options
            .iter()
            .find(|option| category_name(option.category) == Some(key))
    })
}

fn option_value(option: &ConfigOptionUi, wanted: &Value) -> Result<ConfigOptionValueUi> {
    match (&option.kind, wanted) {
        (ConfigOptionKindUi::Boolean { .. }, Value::Bool(value)) => {
            Ok(ConfigOptionValueUi::Boolean(*value))
        }
        (ConfigOptionKindUi::Boolean { .. }, _) => bail!("`{}` is true or false", option.id),
        (ConfigOptionKindUi::Select { options, .. }, wanted) => {
            match options.iter().find(|choice| wanted == &choice.value) {
                Some(choice) => Ok(ConfigOptionValueUi::Id(choice.value.clone())),
                None => {
                    let known: Vec<&str> = options.iter().map(|c| c.value.as_str()).collect();
                    bail!(
                        "`{}` can't be {wanted}; it can be: {}",
                        option.id,
                        known.join(", ")
                    )
                }
            }
        }
    }
}

fn is_set(option: &ConfigOptionUi, wanted: &Value) -> bool {
    match &option.kind {
        ConfigOptionKindUi::Select { current_value, .. } => wanted == current_value,
        ConfigOptionKindUi::Boolean { current_value } => wanted == &Value::Bool(*current_value),
    }
}

fn current_value(option: &ConfigOptionUi) -> Value {
    match &option.kind {
        ConfigOptionKindUi::Select { current_value, .. } => Value::from(current_value.as_str()),
        ConfigOptionKindUi::Boolean { current_value } => Value::Bool(*current_value),
    }
}

fn format_wait(wait: Duration) -> String {
    let secs = wait.as_secs();
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

fn unanswered_error(
    agent: &str,
    session: &str,
    question: &Question,
    wait: Duration,
) -> anyhow::Error {
    anyhow!(
        "No answer after {} (the client may not have shown the dialog). \
         Question: {}. Session `{session}` stays and can be asked again.",
        format_wait(wait),
        question.message(agent),
    )
}

#[cfg(test)]
mod question_timeout_tests {
    use super::*;
    use agentpool_core::services::agent::{PendingPermission, PermissionOptionUi};

    #[test]
    fn unanswered_error_names_wait_question_and_session() {
        let question = Question::Permission(
            PendingPermission {
                request_id: 1,
                tool_call_id: None,
                title: "Edit foo.rs?".into(),
                description: None,
                command: None,
                options: vec![PermissionOptionUi {
                    option_id: "allow".into(),
                    name: "Allow once".into(),
                    is_allow: true,
                    allows_once: true,
                    refuses_once: false,
                }],
            }
            .into(),
        );
        let err = unanswered_error("Gemini", "session-42", &question, QUESTION_TIMEOUT);
        let msg = err.to_string();
        assert!(msg.contains("10 min"), "{msg}");
        assert!(
            msg.contains("Gemini asks for permission: Edit foo.rs?"),
            "{msg}"
        );
        assert!(msg.contains("session-42"), "{msg}");
        assert!(msg.contains("can be asked again"), "{msg}");
    }
}
