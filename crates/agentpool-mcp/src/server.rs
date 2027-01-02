//! The MCP side: the tools and what they do with the agents.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use agentpool_core::hooks::{FILE_NAME, Recent};
use agentpool_core::services::agent::{
    AgentProfile, AgentProfileStore, AgentSource, ConfigCategoryUi, ConfigOptionKindUi,
    ConfigOptionUi, ConfigSelectOption, Demand, HookSetup, Lobby, PromptCapabilitiesInfo,
    QuotaMeterStatusUi, QuotaMeterUi, QuotaPoolStateUi, QuotaPoolUi, Wanted, Withdrawn,
};
use agentpool_core::shared_server::SharedState;
use anyhow::{Context as _, Result, anyhow, bail};
use model_scores::Scores;
use models_dev::{Catalog, Model};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::*;
use rmcp::service::{NotificationContext, Peer, RequestContext, RoleServer};
use rmcp::task_manager::{TaskContext, TaskExit, TaskManager, TaskOptions};
use rmcp::{ErrorData, ServerHandler, schemars};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc, watch};

use crate::acp;
use crate::activity;
use crate::agent::{
    Agent, Answer, Asker, Delivery, Fork, InUse, Offer, Prompt, Sessions, Setup, User, Viewed,
    category_name, find_option,
};
use crate::answers::{Answers, Schema};
use crate::decisions;
use crate::events::Events;
use crate::hooks::{self, HOOKS, SET_HOOK, TRY_HOOK};
use crate::mcp_servers;
use crate::media;
use crate::models::{self, Models};
use crate::past::{self, PAST_SESSIONS, Past};
use crate::pick::{self, Candidate, Criteria, Match, Offered, Pick, Reason};
use crate::prompts::{Caller, Prompts};
use crate::questions::Question;
use crate::record::Shared;
use crate::scripts::{self, RUN_SCRIPT, RunScript, Script, Scripts};
use crate::waits::{self, Waits};
use crate::worktree::{Origin, Worktree};

const AGENT_INFO: &str = "agent_info";
pub const ASK_AGENT: &str = "ask_agent";
const SET_SESSION: &str = "set_session";
const SET_ENABLED: &str = "set_agent_enabled";
const RUNNING_PROMPTS: &str = "running_prompts";
const CANCEL_PROMPT: &str = "cancel_prompt";

/// A result stays readable for a day after the call, and so does a question.
const TASK_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const TASK_POLL_MS: u64 = 1000;
/// A script may wait for longer. That is the most that 31 bits of milliseconds can hold, which is
/// what timers of clients can be.
const SCRIPT_TTL_MS: u64 = 24 * TASK_TTL_MS;
/// Some agents offer more than a thousand models: an option shows so many values at once.
pub(crate) const PAGE_SIZE: usize = 50;
/// Some descriptions are whole prompts.
const MAX_DESCRIPTION: usize = 200;
/// Up to so many models are shown with all their scores.
const FEW: usize = 10;
/// So many models are ranked if the caller does not say.
const BEST: usize = 5;

const INSTRUCTIONS: &str = "Ask other coding agents (other models, other vendors) for a review, \
    a second opinion or a piece of work. `agent_info` tells which there are, with their models, \
    modes and remaining quota; `ask_agent` gives one a prompt. Both take a `pick` instead of a \
    name: the best model by a score, with limits such as the quota left, or several of them with a \
    `count`. The agent sees only that prompt and the folder, nothing of this conversation. Each \
    answer names its session: pass it back to follow up in the same context. `past_sessions` searches \
    and queries all conversations that agents have had on this computer. With `set_hook` you can \
    react to all that goes on between client and agents, e.g. refuse a permission or run a command \
    when a turn ends. `run_script` runs a program that prompts agents, waits and decides without \
    you.";

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentInfo {
    /// Set `measures` alone to true for the names accepted by `pick.best`, `min` and `max`,
    /// plus `min_only`, without starting agents or asking for quota.
    #[serde(default)]
    measures: bool,
    /// Leave it out to see which agents there are. With it (ID or name): only this one, with the
    /// descriptions of its option values, what is known of its models (content they accept,
    /// context, API prices, benchmark scores, speed) and all it says of itself: version, logins,
    /// capabilities and extensions (`_meta`).
    agent: Option<String>,
    /// Match all words in a value's ID, name, description or accepted content, e.g. "gemini video".
    /// Each option says `of` how many. Lists of up to 10 values stay whole if none match.
    /// Also without `agent`, to see who has a model:
    /// agents where nothing is found are only named, as `no_match`. Up to 10 models of an agent are
    /// shown with all their scores, not only the main ones.
    search: Option<String>,
    /// Long lists come in pages, from 1. An agent with more values says its `next_page`, one asked
    /// past its last page how many `pages` it has.
    page: Option<usize>,
    /// Instead of the above: a short list of the best models of all agents, as `ask_agent` would
    /// pick them.
    pick: Option<Pick>,
    /// With `pick`: how many models, 5 without it.
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetEnabled {
    /// The agent's ID or name.
    agent: String,
    enabled: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetSession {
    /// The agent's ID or name.
    agent: String,
    /// Its session ID, also from `past_sessions`.
    session: String,
    title: Option<String>,
    #[serde(default)]
    remove: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunningPrompts {}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CancelPrompt {
    /// The agent's ID or name, with the `session`.
    agent: Option<String>,
    session: Option<String>,
    /// Instead of these: the ID of a script, to end it with all its prompts.
    script: Option<String>,
    /// Or just the ID of a wait from running_prompts.
    wait: Option<String>,
}

/// The option values a call asks for.
#[derive(Clone)]
struct Selection {
    words: Vec<String>,
    page: usize,
    /// With all that is known of each value: for one agent, or what was searched for.
    detailed: bool,
    /// Only for the details.
    catalog: Option<Arc<Catalog>>,
    scores: Option<Arc<Scores>>,
    /// What has to be said once about the values shown.
    notes: Arc<std::sync::Mutex<BTreeSet<&'static str>>>,
}

impl Selection {
    /// Whether the agent as a whole is asked for, not some values of it.
    fn is_all(&self) -> bool {
        self.words.is_empty() && self.page == 0
    }

    /// What the catalog knows of a value of `option`.
    fn model(&self, option: &ConfigOptionUi, choice: &ConfigSelectOption) -> Option<&Model> {
        let catalog = self.catalog.as_deref()?;
        let is_model = option.category == ConfigCategoryUi::Model;
        is_model.then(|| models::find(catalog, &choice.value, &choice.name))?
    }

    /// What a value of `option` can do; `all` that is known of it, or only the main things.
    fn abilities(
        &self,
        option: &ConfigOptionUi,
        choice: &ConfigSelectOption,
        all: bool,
    ) -> Option<Map<String, Value>> {
        let scores = self.scores.as_deref()?;
        if option.category != ConfigCategoryUi::Model {
            return None;
        }
        let mut notes = self.notes.lock().ok()?;
        models::abilities(scores, (&choice.value, &choice.name), all, &mut notes)
    }

    fn has(&self, choice: &ConfigSelectOption, model: Option<&Model>) -> bool {
        if self.words.is_empty() {
            return true;
        }
        let mut text = vec![choice.value.clone(), choice.name.clone()];
        text.extend(choice.description.clone());
        if let Some(model) = model {
            text.extend(models::accepts(model));
            text.extend(model.description.clone());
        }
        let text = text.join(" ").to_lowercase();
        self.words.iter().all(|word| text.contains(word))
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AskAgent {
    /// The agent's ID or name from `agent_info`. Either this or `pick`.
    agent: Option<String>,
    /// Have the agent and its model chosen by scores and quota. The answer says which it was: give
    /// that `agent` to follow up. `options` other than the model still apply. If it fails before it
    /// has changed anything, the next best agent is asked.
    pick: Option<Pick>,
    /// What to do, with everything the agent needs to know.
    prompt: String,
    /// The folder the agent works in, as an absolute path.
    cwd: PathBuf,
    /// Have the agent work in a new git worktree of the repository of `cwd`, at its `HEAD`. The
    /// answer has its folder, the commits and the diff. It stays for you to merge or remove, but
    /// is removed if nothing was changed. Follow-ups in the `session` go on in it.
    #[serde(default)]
    worktree: bool,
    /// Files to attach, as absolute paths or relative to `cwd`. Images, audio and short texts go
    /// into the prompt itself if the agent accepts them (`agent_info`), others as a link to the
    /// file, which the agent can open.
    #[serde(default)]
    files: Vec<PathBuf>,
    /// The session of an earlier answer of this agent, to go on in the same context.
    session: Option<String>,
    /// Set the session title, also on a follow-up. If it fails, the prompt still runs.
    title: Option<String>,
    /// Instead of `session`, its ID to start a new session with its history. The answer names
    /// the new session. Needs an `agent` with `fork` in `agent_info`. Files in `cwd` are shared.
    fork: Option<String>,
    /// With `fork`, an earlier cursor ID the agent has marked for forking in that open session.
    fork_cursor: Option<String>,
    /// For a `session` that still works on another prompt, whoever asked it: "steer" brings this
    /// one into the running turn, for a correction or news, and returns as soon as the agent has
    /// it; the answer comes with the prompt that runs. "queue" waits for the end of that turn and
    /// has a turn and an answer of its own. If nothing runs, both are an ordinary prompt. `options`,
    /// `schema`, `meta`, `system_prompt`, `directories`, `mcp_servers` and `worktree` can't come with "steer".
    delivery: Option<Delivery>,
    /// "ask" has the user asked for all that this prompt needs permission for, also where they have set
    /// `permissions` to "allow" for the agent (`agent_info`). Only they can do that, in `agents.json`.
    permissions: Option<OnlyAsk>,
    /// Session options to set first, e.g. {"model": "...", "mode": "..."}: IDs and values as in
    /// `agent_info`. Without: the agent's own defaults, or the session's current values.
    #[serde(default)]
    options: BTreeMap<String, Value>,
    /// Append text to the agent's own instructions. Only for a new session, a `fork` or a `session`
    /// this server hasn't opened before.
    system_prompt: Option<String>,
    /// Additional folders besides `cwd`, as absolute paths. Only on the first open here or a `fork`.
    directories: Option<Vec<PathBuf>>,
    /// Names from `mcp_servers` for the first open here or a `fork`. Save configs with `set_mcp_server`.
    mcp_servers: Option<Vec<String>>,
    /// Settings of the agent's own for a new session, sent as `_meta` of ACP's `session/new` or `session/fork`. An
    /// agent ignores what it doesn't know. Claude Code takes the options of its Agent SDK, e.g.
    /// {"claudeCode": {"options": {"disallowedTools": ["Bash"]}}}. Laid over the `meta` of the agent's profile, if
    /// `agent_info` shows one.
    meta: Option<Map<String, Value>>,
    /// Get the answer as data that matches this JSON Schema.
    schema: Option<Map<String, Value>>,
}

/// Keep the caller's JSON intact until the prompt programs have seen it. Without
/// programs, MCP can still report malformed arguments before it creates a task.
pub enum Ask {
    Ready(Box<AskAgent>),
    WithPrograms {
        args: Value,
        base: Option<PathBuf>,
        programs: Vec<(String, script_engine::saved::Program)>,
    },
}

impl Ask {
    pub fn new(
        args: Value,
        base: Option<&Path>,
        programs: Vec<(String, script_engine::saved::Program)>,
    ) -> serde_json::Result<Self> {
        if programs.is_empty() {
            return Ok(Self::Ready(Box::new(Self::parse(args, base)?)));
        }
        Ok(Self::WithPrograms {
            args,
            base: base.map(PathBuf::from),
            programs,
        })
    }

    // Only script callers have an implicit working directory.
    fn parse(mut args: Value, base: Option<&Path>) -> serde_json::Result<AskAgent> {
        if let Some(base) = base {
            match args.get("cwd") {
                None => args["cwd"] = json!(base),
                Some(Value::String(path)) => args["cwd"] = json!(base.join(path)),
                _ => {}
            }
        }
        serde_json::from_value(args)
    }

    async fn resolve(self, agents: &Arc<Agents>, caller: &Caller) -> Result<(AskAgent, String)> {
        let (mut args, base, programs) = match self {
            Self::Ready(request) => return Ok((*request, String::new())),
            Self::WithPrograms {
                args,
                base,
                programs,
            } => (args, base, programs),
        };
        let mut changes = Vec::new();
        let mut parsed = None;
        for (name, program) in programs {
            let context = || format!("Prompt program `{name}`");
            let mut shown = args.clone();
            crate::mask::value(&mut shown);
            let dir = shown["cwd"].as_str().map(PathBuf::from);
            let cwd = match (&base, dir) {
                (Some(base), Some(path)) => Some(base.join(path)),
                (Some(base), None) => Some(base.clone()),
                (None, path) => path,
            };
            let mut next =
                scripts::on_prompt(agents, caller, name.clone(), program, shown.clone(), cwd)
                    .await
                    .with_context(context)?;
            if next.is_null() {
                continue;
            }
            if !next.is_object() {
                bail!("Prompt program `{name}` must return an ask_agent request or nothing.");
            }
            crate::mask::restore(&args, &shown, &mut next);
            parsed = Some(Self::parse(next.clone(), base.as_deref()).with_context(context)?);
            let before = args.as_object().expect("ask object");
            let after = next.as_object().expect("returned object");
            let changed: BTreeSet<_> = before
                .keys()
                .chain(after.keys())
                .filter(|key| before.get(*key) != after.get(*key))
                .map(String::as_str)
                .collect();
            if !changed.is_empty() {
                let names = changed.into_iter().collect::<Vec<_>>().join(", ");
                changes.push(format!("changed by {name}: {names}"));
            }
            args = next;
        }
        let request = match parsed {
            Some(request) => request,
            None => Self::parse(args, base.as_deref()).context("ask")?,
        };
        Ok((request, changes.join("\n")))
    }
}

// To be stricter than the user's file is all a caller can do. The other way round, any model could give
// another agent free rein.
#[derive(Debug, Clone, Copy, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum OnlyAsk {
    Ask,
}

impl<'de> Deserialize<'de> for OnlyAsk {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        if Value::deserialize(from)? == "ask" {
            return Ok(Self::Ask);
        }
        Err(serde::de::Error::custom(
            "`permissions` can only be \"ask\" here. To have all allowed that an agent asks permission \
             for, the user sets `\"permissions\": \"allow\"` for it in `agents.json`.",
        ))
    }
}

/// The agents of a profile file, started when they are needed and ended when they are not used for
/// a while.
pub struct Agents {
    profiles: PathBuf,
    running: Mutex<HashMap<String, Arc<Agent>>>,
    /// By agent, whether it runs or not.
    sessions: std::sync::Mutex<HashMap<String, Sessions>>,
    /// The last messages, by agent as well.
    recent: std::sync::Mutex<HashMap<String, Recent>>,
    wire: std::sync::Mutex<HashMap<String, acp::Log>>,
    /// Who looks at the sessions and takes part in them.
    lobby: Lobby,
    prompts: Prompts,
    scripts: Scripts,
    waits: Waits,
    hook_runner: agentpool_core::hooks::ProgramRunner,
    events: Arc<Events>,
    answers: Answers,
    models: Models,
}

impl Agents {
    /// With an `idle` time of 0, agents run until the server ends.
    pub fn start(profiles: PathBuf, idle: Duration) -> Arc<Self> {
        let (lobby, demands) = Lobby::new();
        let agents = Arc::new_cyclic(|weak| Self {
            hook_runner: scripts::hook_runner(weak.clone()),
            profiles,
            lobby,
            running: Mutex::default(),
            sessions: std::sync::Mutex::default(),
            recent: std::sync::Mutex::default(),
            wire: std::sync::Mutex::default(),
            prompts: Prompts::default(),
            scripts: Scripts::default(),
            waits: Waits::default(),
            events: Arc::default(),
            answers: Answers::new(),
            models: Models::default(),
        });
        let weak = Arc::downgrade(&agents);
        tokio::spawn(async move {
            while let (Ok(demand), Some(agents)) = (demands.recv().await, weak.upgrade()) {
                tokio::spawn(async move { agents.fulfil(demand).await });
            }
        });
        tokio::task::spawn_blocking(media::tidy);
        if !idle.is_zero() {
            tokio::spawn(Self::end_idle(Arc::downgrade(&agents), idle));
        }
        agents
    }

    /// End agents that nobody has used for `idle`. Their sessions are opened again when asked for.
    async fn end_idle(agents: Weak<Self>, idle: Duration) {
        let pause = (idle / 4).clamp(Duration::from_millis(10), Duration::from_secs(30));
        loop {
            tokio::time::sleep(pause).await;
            let Some(agents) = agents.upgrade() else {
                return;
            };
            // Whoever wants an agent gets it under this lock: either it is counted here, or the
            // agent is gone from the map and another one is started.
            let mut running = agents.running.lock().await;
            let idle = running.extract_if(|_, agent| {
                Arc::strong_count(agent) == 1 && agent.unused_for() >= idle && agent.is_idle()
            });
            let idle: Vec<_> = idle.map(|(_, agent)| agent).collect();
            drop(running);
            shut_down(idle, "it was not used for a while").await;
        }
    }

    /// Read on every call: the file changes when the user adds an agent in the app.
    fn store(&self) -> AgentProfileStore {
        AgentProfileStore::load_from(self.profiles.clone())
    }

    /// Those that the user has not turned off.
    fn profiles(&self) -> Vec<AgentProfile> {
        self.store().enabled().cloned().collect()
    }

    fn find(&self, agent: &str) -> Result<AgentProfile> {
        self.with_id(&find_profile(&self.store(), agent)?.id)
    }

    /// Not by name: an agent that is gone must not be mistaken for one that is called like it.
    fn with_id(&self, id: &str) -> Result<AgentProfile> {
        let profile = self.store().find(id).cloned();
        let profile = profile.with_context(|| format!("There is no agent `{id}` any more."))?;
        if profile.disabled {
            bail!("`{}` is turned off, see `{SET_ENABLED}`.", profile.id);
        }
        Ok(profile)
    }

    /// Turn an agent on or off in the profile file. Off, it also ends here.
    async fn set_enabled(&self, request: SetEnabled) -> Result<String> {
        // Held while the file changes: two calls at once would undo each other's change, and an
        // agent must not start in between.
        let mut running = self.running.lock().await;
        let mut store = self.store();
        let AgentProfile { id, disabled, .. } = find_profile(&store, &request.agent)?;
        if disabled == request.enabled {
            store.set_disabled(&id, !request.enabled);
            store.save().context("could not save the agents")?;
        }
        if request.enabled {
            return Ok(format!("`{id}` is on."));
        }
        let agent = running.remove(&id);
        drop(running);
        if let Some(agent) = agent {
            agent.shut_down("it was turned off").await;
        }
        Ok(format!("`{id}` is off."))
    }

    /// The last messages of an agent, whether it runs or not.
    fn recent(&self, agent: &str) -> Recent {
        let mut recent = self.recent.lock().expect("last messages");
        recent.entry(agent.to_owned()).or_default().clone()
    }

    fn wire(&self, agent: &str) -> acp::Log {
        let mut logs = self.wire.lock().expect("ACP logs");
        logs.entry(agent.to_owned()).or_default().clone()
    }

    /// A read must neither start an agent nor renew its idle time.
    async fn activity(&self, request: activity::Read) -> Result<String> {
        let session = &request.session;
        let id = request
            .agent
            .as_deref()
            .map(|name| find_profile(&self.store(), name).map(|p| p.id))
            .transpose()?;
        let running = self.running.lock().await;
        let mut matches = running.iter().filter(|(name, agent)| {
            id.as_ref().is_none_or(|id| id == *name) && agent.has_thread(session)
        });
        let Some((_, agent)) = matches.next() else {
            return Err(request.missing());
        };
        if matches.next().is_some() {
            bail!("Several agents have a session `{session}`. Give the `agent` too.");
        }
        let agent = Arc::clone(agent);
        drop(running);
        agent.activity(request)
    }

    async fn set_session(&self, request: SetSession, cwd: Option<&Path>) -> Result<String> {
        let SetSession {
            agent,
            session,
            title,
            remove,
        } = request;
        if remove == title.is_some() {
            bail!("Give either `title` or `remove: true`.");
        }
        if session.trim().is_empty() {
            bail!("Give the session ID from `ask_agent` or `past_sessions`.");
        }
        let profile = self.find(&agent)?;
        let agent = self
            .running(profile, cwd.context("no working directory")?)
            .await?;
        let title = agent.set_session(&session, title).await?;
        Ok(match title {
            Some(title) => json!({"session":session, "title":title}),
            None => json!({"session":session, "removed":true}),
        }
        .to_string())
    }

    fn acp_log(&self, request: acp::Read) -> Result<String> {
        let profile = find_profile(&self.store(), &request.agent)?;
        self.wire(&profile.id).read(request)
    }

    async fn acp_send(&self, request: acp::SendMessage, cwd: Option<&Path>) -> Result<String> {
        let max_bytes = request.validate()?;
        let profile = self.find(&request.agent)?;
        let agent = self
            .running(profile, cwd.context("no working directory")?)
            .await?;
        request.send(agent.hub().await?, max_bytes).await
    }

    pub fn profiles_path(&self) -> &Path {
        &self.profiles
    }

    pub fn script_folder(&self) -> PathBuf {
        self.profiles.with_file_name("scripts")
    }

    fn hook_file(&self) -> PathBuf {
        self.profiles.with_file_name(FILE_NAME)
    }

    async fn try_hook(&self, request: hooks::Try) -> Result<String> {
        let agent = request.agent.as_deref();
        let agent = agent.map(|agent| find_profile(&self.store(), agent));
        let recent = agent.transpose()?.map(|agent| self.recent(&agent.id));
        hooks::try_hook(request, recent).await
    }

    /// The running agent of `profile`; started (again) if there is none or its profile changed.
    async fn running(&self, profile: AgentProfile, cwd: &Path) -> Result<InUse> {
        let mut running = self.running.lock().await;
        // It may have been turned off since `profile` was read.
        self.with_id(&profile.id)?;
        if let Some(agent) = running.get(&profile.id)
            && !agent.is_over()
        {
            let now = agent.profile();
            // That is read when it asks.
            let permissions = now.permissions;
            let wanted = AgentProfile {
                permissions,
                ..profile.clone()
            };
            if *now == wanted {
                return Ok(InUse::new(agent));
            }
        }
        let id = profile.id.clone();
        let sessions = {
            let mut sessions = self.sessions.lock().expect("sessions");
            sessions.entry(id.clone()).or_default().clone()
        };
        let mut hooks = HookSetup::new(&self.profiles, Some(&profile));
        hooks.recent = Some(self.recent(&id));
        hooks.runner = Some(self.hook_runner.clone());
        hooks.wire = Some(self.wire(&id).tap());
        let hub = self.lobby.hub(&id, &profile.name);
        let events = Arc::clone(&self.events);
        let agent = Agent::start(profile, cwd, sessions, hooks, hub, events).await?;
        let agent = Arc::new(agent);
        let in_use = InUse::new(&agent);
        if let Some(old) = running.insert(id, agent) {
            old.tell_end("its profile was changed");
        }
        Ok(in_use)
    }

    pub fn lobby(&self) -> &Lobby {
        &self.lobby
    }

    /// Do what somebody wants who looks at a session.
    async fn fulfil(&self, demand: Demand) {
        let (agent, session) = (demand.agent.clone(), demand.session.clone());
        match demand.what.clone() {
            Wanted::Cancel => {
                let is_listed = self
                    .prompts
                    .cancel(&agent, &session, Some(demand.client.clone()));
                if !is_listed && let Some(agent) = self.running.lock().await.get(&agent) {
                    agent.cancel(&session);
                }
            }
            Wanted::SetOption { id, value } => {
                let cwd = self.folder_of(&agent, &session);
                let set = async {
                    let agent = self.running(self.with_id(&agent)?, &cwd).await?;
                    agent.configure(&session, cwd.clone(), (id, value)).await
                };
                match set.await {
                    Ok(()) => demand.done(None),
                    Err(error) => demand.refuse(&format!("{error:#}")),
                }
            }
            Wanted::Prompt(blocks) => self.prompt_viewed(demand, blocks).await,
        }
    }

    /// A prompt from somebody who looks at the session. They see there what comes of it.
    async fn prompt_viewed(&self, demand: Demand, blocks: Vec<Value>) {
        let profile = match self.with_id(&demand.agent) {
            Ok(profile) => profile,
            Err(error) => return demand.refuse(&format!("{error:#}")),
        };
        let text = blocks.iter().filter_map(|block| block["text"].as_str());
        let (taken, mut has_taken) = mpsc::unbounded_channel();
        let prompt = Prompt {
            text: text.collect(),
            files: Vec::new(),
            cwd: self.folder_of(&demand.agent, &demand.session),
            worktree: None,
            session: Some(demand.session.clone()),
            title: None,
            fork: None,
            delivery: None,
            options: BTreeMap::new(),
            setup: Setup::default(),
            tool: None,
            caller: Caller {
                client: Some(demand.client.clone()),
                script: None,
                task: None,
            },
            record: Shared::default(),
            viewed: Some(Viewed { blocks, taken }),
        };
        let user = Looking::default();
        let asking = self.ask_one(profile, None, prompt, &user);
        tokio::pin!(asking);
        let withdrawn = async {
            if demand.withdrawn().await == Withdrawn::Closed {
                // Its turn goes on if it has begun.
                let _ = user.waits.subscribe().wait_for(|waits| *waits).await;
            }
        };
        tokio::select! {
            biased;
            // First: what it waits for may have been cancelled with it.
            () = withdrawn => return demand.drop_it(),
            Some(message) = has_taken.recv() => demand.done(message),
            (answer, _) = &mut asking => {
                return match answer {
                    Ok(answer) if !answer.is_failure() => demand.done(None),
                    Ok(answer) => demand.refuse(answer.error()),
                    Err(error) => demand.refuse(&format!("{error:#}")),
                };
            }
        }
        let _ = asking.await;
    }

    /// Where `session` works, or its repository while its worktree is not there.
    fn folder_of(&self, agent: &str, session: &str) -> PathBuf {
        let worktree = self.worktree(agent, session);
        let worktree = worktree.filter(|worktree| !worktree.exists());
        let hub = self.lobby.find(agent);
        match worktree {
            Some(worktree) => worktree.repository().to_owned(),
            None => hub.and_then(|hub| hub.cwd(session)).unwrap_or_default(),
        }
    }

    pub fn events(&self) -> &Events {
        &self.events
    }

    pub fn scripts(&self) -> &Scripts {
        &self.scripts
    }

    pub async fn past(&self, request: Past) -> Result<String> {
        past::query(request, &self.profiles).await
    }

    /// Cancel all scripts and turns and end all agents. Their unchanged worktrees go too.
    pub async fn shut_down(&self) {
        self.waits.shut_down();
        self.scripts.shut_down().await;
        let agents = std::mem::take(&mut *self.running.lock().await);
        shut_down(agents.into_values(), "the server has ended").await;
        let worktrees: Vec<_> = {
            let sessions = self.sessions.lock().expect("sessions");
            sessions.values().flat_map(Sessions::worktrees).collect()
        };
        let remove = move || worktrees.iter().for_each(Worktree::remove_unchanged);
        let _ = tokio::task::spawn_blocking(remove).await;
    }

    /// The one that `session` of `agent` works in.
    fn worktree(&self, agent: &str, session: &str) -> Option<Worktree> {
        let sessions = self.sessions.lock().expect("sessions");
        sessions.get(agent)?.worktree(session)
    }

    /// What is going on, of all clients.
    async fn overview(&self) -> Value {
        let running = self.running.lock().await;
        let mut agents: Vec<_> = running.iter().filter(|(_, a)| a.has_process()).collect();
        agents.sort_by_key(|(id, _)| *id);
        let agents: Vec<Value> = agents
            .into_iter()
            .map(|(id, agent)| {
                let mut about = json!({ "id": id });
                if Arc::strong_count(agent) == 1 {
                    about["idle_seconds"] = json!(agent.unused_for().as_secs());
                }
                about
            })
            .collect();
        let mut prompts = self.prompts.describe();
        let sessions = self.lobby.list();
        for waiting in sessions
            .iter()
            .filter(|it| it.state == SharedState::Waiting)
        {
            // Also if its own user can't answer, but others can.
            let of = |prompt: &&mut Value| {
                prompt["agent"] == waiting.agent
                    && prompt["session"] == waiting.session
                    && prompt.get("queued").is_none()
            };
            if let Some(prompt) = prompts.iter_mut().find(of) {
                prompt["waits_for_answer"] = json!(true);
            }
        }
        let mut overview = json!({ "prompts": prompts, "agents": agents });
        let waits = self.waits.describe();
        if !waits.is_empty() {
            overview["waits"] = json!(waits);
        }
        let scripts = self.scripts.describe();
        if !scripts.is_empty() {
            overview["scripts"] = json!(scripts);
        }
        overview
    }

    fn cancel_script(&self, script: &Script) {
        script.cancel();
        let id = Some(script.id());
        self.prompts.forbid(|by| by.script.as_deref() == id);
    }

    /// A client cancels its task, which ends soon.
    fn cancel_task(&self, task: &str) {
        self.prompts.forbid(|by| by.task.as_deref() == Some(task));
        if let Some(script) = self.scripts.of_task(task) {
            self.cancel_script(&script);
        }
    }

    fn cancel(&self, request: &CancelPrompt, client: Option<&str>) -> Result<String> {
        let (agent, session) = match (
            &request.agent,
            &request.session,
            &request.script,
            &request.wait,
        ) {
            (None, None, None, Some(id)) => {
                let wait = self.waits.find(id)?;
                if !wait.cancel(client) {
                    bail!("`{id}` has ended already.");
                }
                return Ok(format!("Cancelled `{id}`."));
            }
            (None, None, Some(script), None) => {
                let script = self.scripts.find(script)?;
                if script.is_over() {
                    bail!("`{}` has ended already.", script.id());
                }
                self.cancel_script(&script);
                return Ok(format!("Cancelled `{}`.", script.id()));
            }
            (Some(agent), Some(session), None, None) => (agent, session),
            _ => bail!("Give the `agent` and the `session` of a prompt, a `script` or a `wait`."),
        };
        // Its profile can be gone while it still works.
        let id = find_profile(&self.store(), agent).map_or_else(|_| agent.clone(), |p| p.id);
        if !self.prompts.cancel(&id, session, None) {
            bail!("No prompt runs in the session `{session}` of `{id}`, see `{RUNNING_PROMPTS}`.");
        }
        Ok(format!("Cancelled the prompt of `{id}` in `{session}`."))
    }

    /// What `profiles` offer in `cwd`, all asked at once, in the same order.
    async fn offers(
        &self,
        profiles: Vec<AgentProfile>,
        cwd: &Path,
        with_quota: bool,
    ) -> Result<Vec<Asked>> {
        let mut asking = tokio::task::JoinSet::new();
        let mut all: Vec<_> = profiles.iter().map(|_| None).collect();
        for (index, profile) in profiles.into_iter().enumerate() {
            let agent = self.running(profile.clone(), cwd).await;
            let cwd = cwd.to_path_buf();
            asking.spawn(async move {
                let (agent, offer) = match agent {
                    Ok(agent) => {
                        let offer = agent.offer(&cwd, with_quota).await;
                        (Some(agent), offer)
                    }
                    Err(error) => (None, Err(error)),
                };
                let asked = Asked {
                    profile,
                    agent,
                    offer,
                };
                (index, asked)
            });
        }
        while let Some(done) = asking.join_next().await {
            let (index, asked) = done?;
            all[index] = Some(asked);
        }
        Ok(all.into_iter().flatten().collect())
    }

    fn no_agents(&self) -> anyhow::Error {
        anyhow!(
            "No agents are set up and turned on in {}. Add them in the agentpool-rs app or in that file.",
            self.profiles.display()
        )
    }

    /// `cwd` is the client's folder.
    pub async fn list(&self, request: AgentInfo, cwd: Option<&Path>) -> Result<Value> {
        if request.measures {
            if request.agent.is_some()
                || request.search.is_some()
                || request.page.is_some()
                || request.pick.is_some()
                || request.limit.is_some()
            {
                bail!("Give `measures: true` alone.");
            }
            let scores = self
                .models
                .scores()
                .await
                .context("The model scores could not be loaded.")?;
            return Ok(json!({ "measures": pick::measures(&scores), "min_only": ["quota"] }));
        }
        let cwd = cwd.context("no working directory")?;
        if let Some(pick) = &request.pick {
            if request.agent.is_some() || request.search.is_some() || request.page.is_some() {
                bail!(
                    "`pick` stands for itself: leave out `agent` (`agents` in the pick does the \
                     same), `search` and `page`."
                );
            }
            let profiles = self.candidates(pick)?;
            let mut choice = self.choose(pick, profiles, cwd).await?;
            let mut limit = BEST;
            if let Some(count) = pick.count {
                choice.ranking = choice.picked(pick);
                limit = count.get();
            }
            return Ok(choice.describe(request.limit.unwrap_or(limit)));
        }
        if request.limit.is_some() {
            bail!("`limit` is only for a `pick`.");
        }
        let only = request.agent.as_deref();
        let search = request.search.unwrap_or_default().to_lowercase();
        let detailed = only.is_some() || !search.trim().is_empty();
        let store = self.store();
        let profiles = match only {
            Some(agent) => vec![self.find(agent)?],
            None => store.enabled().cloned().collect(),
        };
        let off: Vec<String> = if detailed {
            Vec::new()
        } else {
            let off = store.profiles().iter().filter(|p| p.disabled);
            off.map(|p| p.id.clone()).collect()
        };
        if profiles.is_empty() && off.is_empty() {
            return Err(self.no_agents());
        }
        let (catalog, scores) = if detailed {
            self.models.load().await
        } else {
            (None, None)
        };
        let selection = Selection {
            words: search.split_whitespace().map(str::to_owned).collect(),
            page: request.page.unwrap_or(1).saturating_sub(1),
            detailed,
            catalog,
            scores,
            notes: Arc::default(),
        };
        // A search or a further page shows no quota.
        let asked = self.offers(profiles, cwd, selection.is_all()).await?;
        // A search over all agents only names those where it finds nothing.
        let named = only.is_none() && !selection.words.is_empty();
        let nothing = |a: &Asked| {
            let options = a.offer.as_ref().map(|offer| offer.options.iter());
            named && options.is_ok_and(|mut options| options.all(|o| matching(o, &selection) == 0))
        };
        let (no_match, found): (Vec<&Asked>, Vec<&Asked>) = asked.iter().partition(|a| nothing(a));
        let agents: Vec<Value> = found
            .iter()
            .map(|a| describe_agent(a, &selection, only.is_some()))
            .collect();
        let mut list = json!({ "agents": agents });
        if !no_match.is_empty() {
            let ids: Vec<&str> = no_match.iter().map(|a| a.profile.id.as_str()).collect();
            list["no_match"] = json!(ids);
        }
        if !off.is_empty() {
            list["turned_off"] = json!(off);
        }
        if let Ok(notes) = selection.notes.lock()
            && !notes.is_empty()
        {
            list["about_models"] = json!(*notes);
        }
        Ok(list)
    }

    /// The agents a pick is about, in the order of the profile file.
    fn candidates(&self, pick: &Pick) -> Result<Vec<AgentProfile>> {
        let ids = |agents: &[String]| -> Result<BTreeSet<String>> {
            let found = agents.iter().map(|agent| Ok(self.find(agent)?.id));
            found.collect()
        };
        let (only, not) = (ids(&pick.agents)?, ids(&pick.not_agents)?);
        let mut profiles = self.profiles();
        if profiles.is_empty() {
            return Err(self.no_agents());
        }
        profiles.retain(|p| (only.is_empty() || only.contains(&p.id)) && !not.contains(&p.id));
        if profiles.is_empty() {
            bail!("`agents` and `not_agents` leave no agent.");
        }
        Ok(profiles)
    }

    /// Rank the models of `profiles`. An error if none is left, so there always is a best one.
    async fn choose(&self, pick: &Pick, profiles: Vec<AgentProfile>, cwd: &Path) -> Result<Choice> {
        let (catalog, scores) = self.models.load().await;
        let scores = scores.context(
            "The scores of the models could not be loaded, so nothing can be picked: name an `agent`.",
        )?;
        if catalog.is_none() && !pick.accepts.is_empty() {
            bail!("What the models accept could not be loaded: leave out `accepts`.");
        }
        let criteria = Criteria::new(pick, &scores)?;
        let asked = self.offers(profiles, cwd, criteria.needs_quota()).await?;
        let mut candidates = Vec::new();
        let mut unavailable = Vec::new();
        for asked in &asked {
            let offer = match &asked.offer {
                Ok(offer) => offer,
                Err(error) => {
                    let reason = Reason::Unavailable(format!("{error:#}"));
                    unavailable.push((asked.profile.id.clone(), reason));
                    continue;
                }
            };
            let models = match find_option(&offer.options, "model").map(|option| &option.kind) {
                Some(ConfigOptionKindUi::Select {
                    current_value,
                    options,
                }) => {
                    let offered = options.iter().map(|choice| {
                        let (value, name) = (&*choice.value, &*choice.name);
                        let known = catalog
                            .as_deref()
                            .and_then(|c| models::find(c, value, name));
                        Offered {
                            value,
                            name,
                            is_default: value == current_value,
                            scores: models::rated(&scores, value, name),
                            catalog_id: known
                                .map(|m| m.canonical_model_id.as_deref().unwrap_or(&m.id)),
                            price: known
                                .and_then(|m| m.cost.as_ref())
                                .map(|cost| cost.input.midpoint(cost.output)),
                            accepts: known.map(models::accepts),
                        }
                    });
                    offered.collect()
                }
                _ => Vec::new(),
            };
            candidates.push(Candidate {
                agent: &asked.profile.id,
                is_remote: is_remote(&asked.profile),
                prompt: &offer.capabilities.prompt,
                quota: offer.quota.as_deref().unwrap_or_default(),
                quota_is_old: offer.quota_is_old,
                models,
            });
        }
        let (ranking, mut left_out) = pick::rank(&criteria, &candidates);
        left_out.extend(unavailable);
        if ranking.is_empty() {
            let reasons = left_out
                .iter()
                .map(|(agent, why)| format!("\n{agent}: {why}"));
            bail!(
                "No model meets the `pick`, so nobody was asked.{}",
                reasons.collect::<String>()
            );
        }
        left_out.retain(|(_, reason)| reason.is_news());
        Ok(Choice {
            ranking,
            left_out,
            sources: BTreeSet::new(),
            asked,
            failed: Vec::new(),
        })
    }

    pub async fn ask(
        self: &Arc<Self>,
        request: Ask,
        caller: Caller,
        user: &impl User,
    ) -> Result<Asking> {
        let (request, changed) = request.resolve(self, &caller).await?;
        let result = self.send_ask(request, caller, user).await;
        if changed.is_empty() {
            return result;
        }
        let mut asking = result.with_context(|| changed.clone())?;
        asking.changed = changed;
        Ok(asking)
    }

    async fn send_ask(
        &self,
        mut request: AskAgent,
        caller: Caller,
        user: &impl User,
    ) -> Result<Asking> {
        if request.fork.is_some() && (request.session.is_some() || request.pick.is_some()) {
            bail!("Give `fork` with the source `agent` and leave out `session` and `pick`.");
        }
        if request.fork_cursor.is_some() && request.fork.is_none() {
            bail!("`fork_cursor` needs a session ID in `fork`.");
        }
        let mut profiles = match (&request.agent, &request.pick) {
            (Some(agent), None) => vec![self.find(agent)?],
            (None, Some(pick)) => {
                if request.session.is_some() {
                    bail!("A `session` belongs to one agent: give that `agent`, not a `pick`.");
                }
                if request.options.contains_key("model") {
                    bail!("The `pick` chooses the model: leave `model` out of the `options`.");
                }
                self.candidates(pick)?
            }
            (Some(_), Some(_)) => bail!(
                "Give either `agent` or `pick`. To pick a model of one agent, put it into the \
                 `agents` of the `pick`."
            ),
            (None, None) => bail!("Say who to ask: an `agent` by name, or a `pick`."),
        };
        if !request.cwd.is_absolute() {
            bail!("`cwd` has to be an absolute path.");
        }
        if request.delivery.is_some() && request.session.is_none() {
            bail!(
                "`delivery` is about a prompt for a `session`: name it, or leave `delivery` out."
            );
        }
        if request
            .system_prompt
            .as_ref()
            .is_some_and(|s| s.trim().is_empty())
        {
            bail!("Give text to append in `system_prompt` or leave it out.");
        }
        if let Some(paths) = &request.directories
            && let Some(path) = paths.iter().find(|p| !p.is_absolute())
        {
            bail!(
                "Give absolute paths in `directories`. `{}` is relative.",
                path.display()
            );
        }
        let is_for_a_turn = request.worktree
            || request.system_prompt.is_some()
            || request.directories.is_some()
            || request.mcp_servers.is_some()
            || request.meta.is_some()
            || request.schema.is_some()
            || !request.options.is_empty();
        if request.delivery == Some(Delivery::Steer) && is_for_a_turn {
            bail!(
                "With `delivery: \"steer\"` the prompt gets no turn of its own: leave out `options`, \
                 `schema`, `meta`, `system_prompt`, `directories`, `mcp_servers` and `worktree`, or use \"queue\"."
            );
        }
        let own = request.session.as_ref();
        let own = own.and_then(|session| self.worktree(&profiles.first()?.id, session));
        if !profiles.iter().all(is_remote) && !request.cwd.is_dir() {
            // A worktree can be gone for the moment, but an agent may need a folder to start in.
            let Some(own) = &own else {
                bail!("`cwd` is no folder: {}", request.cwd.display());
            };
            request.cwd = own.repository().to_owned();
        }
        let schema = request.schema.map(Schema::new).transpose()?;
        let schema = schema.map(Arc::new);
        let mut worktree = None;
        if request.worktree {
            profiles.retain(|profile| !is_remote(profile));
            if profiles.is_empty() {
                bail!("A remote agent can't work in a `worktree` of this machine.");
            }
            if request.session.is_none() {
                let cwd = request.cwd.clone();
                let origin = tokio::task::spawn_blocking(move || Origin::of(&cwd)).await??;
                worktree = Some(origin);
            } else if own.is_none() {
                bail!(
                    "A session stays in its folder, and this one has no worktree of its own: \
                     leave `worktree` out, or start a new session."
                );
            }
        }
        let mut files = request.files;
        for file in &mut files {
            // An absolute path stays as it is.
            *file = request.cwd.join(&*file);
            if !file.is_file() {
                bail!("There is no file `{}` to attach.", file.display());
            }
        }
        let mut choice = None;
        let mut orders = Vec::new();
        if let Some(pick) = &request.pick {
            let mut made = self.choose(pick, profiles, &request.cwd).await?;
            let mut agents = made.take_agents(pick);
            for found in made.picked(pick) {
                // The option has an ID of the agent's own, which the caller can name too.
                let id = made.model_option(&found.agent);
                if let Some(id) = id.filter(|id| request.options.contains_key(*id)) {
                    bail!("The `pick` chooses the model: leave `{id}` out of the `options`.");
                }
                let agent = agents.get(&found.agent).cloned();
                let agent = agent.context("the picked agent is gone")?;
                orders.push(Order {
                    profile: agent.profile().clone(),
                    agent: Some(agent),
                    found: Some(found),
                });
            }
            agents.clear();
            let picked = orders.iter().filter_map(|order| order.found.as_ref());
            let picked: Vec<String> = picked.map(Match::to_string).collect();
            user.progress(&format!("Picked {}", picked.join(", ")));
            choice = Some(made);
        } else {
            let profile = profiles.into_iter().next().context("no agent")?;
            orders.push(Order {
                profile,
                agent: None,
                found: None,
            });
        }

        let count = request.pick.as_ref().and_then(|pick| pick.count);
        let is_one_of_many = orders.len() > 1;
        let task = Task {
            text: request.prompt,
            files,
            cwd: request.cwd,
            worktree,
            session: request.session,
            title: request.title,
            fork: request.fork.map(|session| Fork {
                session,
                cursor: request.fork_cursor,
            }),
            delivery: request.delivery,
            asks: request.permissions.is_some(),
            options: request.options,
            setup: Setup {
                meta: request.meta,
                system_prompt: request.system_prompt,
                directories: request.directories,
                mcp_servers: request.mcp_servers,
            },
            schema,
            caller,
        };
        let mut asking = Vec::new();
        for order in orders {
            let prompt = task.prompt(order.found.as_ref(), &self.answers).await?;
            asking.push(self.attempt(order, prompt, user, is_one_of_many));
        }
        let mut attempts = futures_util::future::join_all(asking).await;
        if let Some(choice) = choice.as_mut().filter(|_| count.is_none()) {
            for (profile, found) in choice.others(&task.options) {
                let Some(failed) = attempts.pop_if(|attempt| attempt.can_be_made_up_for) else {
                    break;
                };
                let failed = failed.describe();
                user.progress(&format!("{failed}. Now asking {found}"));
                choice.failed.push(failed);
                let prompt = task.prompt(Some(&found), &self.answers).await?;
                let order = Order {
                    profile,
                    agent: None,
                    found: Some(found),
                };
                attempts.push(self.attempt(order, prompt, user, false).await);
            }
        }
        if let Some(choice) = &mut choice {
            choice.sources = sources(attempts.iter().filter_map(|a| a.found.as_ref()));
        }
        let answers = attempts.into_iter();
        Ok(Asking {
            changed: String::new(),
            answers: answers.map(|a| (a.found, a.answer)).collect(),
            choice,
            count,
        })
    }

    async fn attempt(
        &self,
        order: Order,
        prompt: Prompt,
        user: &impl User,
        is_one_of_many: bool,
    ) -> Attempt {
        user.prompt(&order.profile.id, &prompt, is_one_of_many);
        let one = One {
            user,
            name: order.found.as_ref().filter(|_| is_one_of_many),
        };
        let asking = self.ask_one(order.profile, order.agent, prompt, &one);
        let (answer, trace) = asking.await;
        let has_failed = answer.as_ref().map_or(true, Answer::is_failure);
        Attempt {
            can_be_made_up_for: has_failed && !trace.is_final,
            found: order.found,
            answer,
            trace,
        }
    }

    /// `agent` is that of `profile`, if it is needed already.
    async fn ask_one(
        &self,
        profile: AgentProfile,
        agent: Option<InUse>,
        prompt: Prompt,
        user: &impl User,
    ) -> (Result<Answer>, Trace) {
        let id = profile.id.clone();
        let is_apart = prompt.worktree.is_some();
        let prompts = &self.prompts;
        let user = prompts.add(id.clone(), &prompt, user);
        let asking = async {
            let agent = match agent {
                Some(agent) => agent,
                None => match self.running(profile, &prompt.cwd).await {
                    Ok(agent) => agent,
                    Err(error) => return (Err(error), Trace::default()),
                },
            };
            let answer = agent.ask(prompt, &user).await;
            let session = user.session();
            let has_acted = session.as_ref().is_some_and(|s| agent.has_acted(s));
            let worktree = session.as_ref().and_then(|s| self.worktree(&id, s));
            let trace = Trace {
                is_final: has_acted && !is_apart,
                worktree: worktree.filter(Worktree::exists),
                session,
            };
            (answer, trace)
        };
        tokio::select! {
            biased;
            by = user.cancelled() => {
                let session = user.session().unwrap_or_default();
                let worktree = self.worktree(&id, &session);
                let worktree = worktree.map_or(String::new(), |worktree| {
                    let folder = worktree.folder().display();
                    format!("\nworktree: {folder} (removed if nothing was changed)")
                });
                let how = match by {
                    Some(client) => format!("by the user, in {client}"),
                    None => format!("with `{CANCEL_PROMPT}`"),
                };
                let error = anyhow!(
                    "The prompt was cancelled {how}. Its session `{session}` can \
                     still be asked.{worktree}"
                );
                let trace = Trace {
                    is_final: true,
                    ..Trace::default()
                };
                (Err(error), trace)
            }
            answer = asking => answer,
        }
    }
}

/// An agent to ask.
struct Order {
    profile: AgentProfile,
    /// It runs already.
    agent: Option<InUse>,
    /// If it was picked.
    found: Option<Match>,
}

/// What every agent that is asked gets.
struct Task {
    text: String,
    files: Vec<PathBuf>,
    cwd: PathBuf,
    worktree: Option<Origin>,
    session: Option<String>,
    title: Option<String>,
    fork: Option<Fork>,
    delivery: Option<Delivery>,
    asks: bool,
    options: BTreeMap<String, Value>,
    setup: Setup,
    schema: Option<Arc<Schema>>,
    caller: Caller,
}

impl Task {
    async fn prompt(&self, found: Option<&Match>, answers: &Answers) -> Result<Prompt> {
        let mut options = self.options.clone();
        if let Some(found) = found {
            options.insert("model".into(), json!(found.model));
        }
        Ok(Prompt {
            text: self.text.clone(),
            files: self.files.clone(),
            cwd: self.cwd.clone(),
            worktree: self.worktree.clone(),
            session: self.session.clone(),
            title: self.title.clone(),
            fork: self.fork.clone(),
            delivery: self.delivery,
            options,
            setup: self.setup.clone(),
            tool: match &self.schema {
                Some(schema) => Some(answers.tool(Arc::clone(schema)).await?),
                None => None,
            },
            caller: self.caller.clone(),
            record: Shared::new(self.asks),
            viewed: None,
        })
    }
}

/// What is left of a prompt besides its answer.
#[derive(Default)]
struct Trace {
    /// Somebody has to look at what was done before another agent can get the prompt: it was
    /// cancelled, or the agent may have changed something outside of a worktree of its own.
    is_final: bool,
    session: Option<String>,
    /// Its worktree, if that was not removed.
    worktree: Option<Worktree>,
}

/// What came of an [`Order`].
struct Attempt {
    found: Option<Match>,
    answer: Result<Answer>,
    /// It has failed, and another agent can get the prompt as if nothing had been.
    can_be_made_up_for: bool,
    trace: Trace,
}

impl Attempt {
    /// Who has failed, and why, in a line.
    fn describe(&self) -> String {
        let found = self.found.as_ref().map(Match::to_string);
        let found = found.unwrap_or_default();
        let error = match &self.answer {
            Ok(answer) => answer.error().to_owned(),
            Err(error) => format!("{error:#}"),
        };
        let session = self.trace.session.as_ref();
        let session = session.map_or(String::new(), |session| format!(", session {session}"));
        let worktree = self.trace.worktree.as_ref().map(Worktree::folder);
        let worktree = worktree.map_or(String::new(), |folder| {
            format!(", its worktree is {}", folder.display())
        });
        format!("{found}: {}{session}{worktree}", pick::short(&error))
    }
}

/// The user of one of several prompts at once.
struct One<'a, U> {
    user: &'a U,
    name: Option<&'a Match>,
}

impl<U: User> User for One<'_, U> {
    async fn ask(&self, asker: &Asker, question: &Question) -> Option<Value> {
        let mut asker = asker.clone();
        if let Some(found) = self.name {
            asker.name.push_str(&format!(" ({})", found.model));
        }
        self.user.ask(&asker, question).await
    }

    fn progress(&self, message: &str) {
        match self.name {
            Some(Match { agent, model, .. }) => {
                self.user.progress(&format!("{agent} ({model}): {message}"));
            }
            None => self.user.progress(message),
        }
    }
}

async fn shut_down(agents: impl IntoIterator<Item = Arc<Agent>>, why: &'static str) {
    let mut ending = tokio::task::JoinSet::new();
    for agent in agents {
        ending.spawn(async move { agent.shut_down(why).await });
    }
    while ending.join_next().await.is_some() {}
}

/// By ID, or else by name, also if it is turned off. Of two with the same name, the one that is
/// on.
fn find_profile(store: &AgentProfileStore, agent: &str) -> Result<AgentProfile> {
    let wanted = agent.trim();
    let mut profiles = store.enabled().chain(store.profiles());
    let found = store
        .find(wanted)
        .or_else(|| profiles.find(|profile| profile.name.eq_ignore_ascii_case(wanted)));
    found.cloned().ok_or_else(|| {
        let known: Vec<&str> = store.profiles().iter().map(|p| p.id.as_str()).collect();
        anyhow!("There is no agent `{wanted}`. Known: {}", known.join(", "))
    })
}

/// The schema of a tool with the IDs there are as the values of its agents. Names are understood
/// as well, but one spelling is enough to choose from.
fn with_agents<T: schemars::JsonSchema + 'static>(ids: &[String]) -> Arc<JsonObject> {
    let mut schema = Value::Object((*schema_for_type::<T>()).clone());
    let pick = "/properties/pick/properties";
    for place in [
        "/properties/agent".to_owned(),
        format!("{pick}/agents/items"),
        format!("{pick}/not_agents/items"),
    ] {
        let Some(Value::Object(agent)) = schema.pointer_mut(&place) else {
            continue;
        };
        let can_be_null = agent["type"].is_array();
        let values = ids.iter().cloned().map(Value::from);
        let null = can_be_null.then_some(Value::Null);
        agent.insert("enum".to_owned(), values.chain(null).collect());
    }
    match schema {
        Value::Object(schema) => Arc::new(schema),
        _ => unreachable!("it was made of an object"),
    }
}

fn is_remote(profile: &AgentProfile) -> bool {
    matches!(profile.source, AgentSource::Remote { .. })
}

/// An agent and what it answered.
struct Asked {
    profile: AgentProfile,
    /// `None` if it could not be started.
    agent: Option<InUse>,
    offer: Result<Offer>,
}

/// What came of a [`Pick`].
struct Choice {
    /// Best first, never empty.
    ranking: Vec<Match>,
    /// The agents the caller may want to know about.
    left_out: Vec<(String, Reason)>,
    sources: BTreeSet<&'static str>,
    asked: Vec<Asked>,
    /// Who was asked before the one that has answered, and why that was nothing.
    failed: Vec<String>,
}

impl Choice {
    /// Those to ask, never empty.
    fn picked(&self, pick: &Pick) -> Vec<Match> {
        let count = pick.count.map_or(1, NonZeroUsize::get);
        pick::best_of(&self.ranking, count, pick.same_vendor)
    }

    /// The picked agents. The others are free again: they may end while these work.
    fn take_agents(&mut self, pick: &Pick) -> HashMap<String, InUse> {
        let picked = self.picked(pick);
        let agents = self.asked.iter_mut().filter_map(|asked| {
            let agent = asked.agent.take()?;
            let id = &asked.profile.id;
            let is_picked = picked.iter().any(|found| found.agent == *id);
            is_picked.then(|| (id.clone(), agent))
        });
        agents.collect()
    }

    /// The best model of each agent that comes after the first. What stops an agent, such as a
    /// login or its limits, mostly stops all of its models.
    fn others(&self, options: &BTreeMap<String, Value>) -> Vec<(AgentProfile, Match)> {
        let mut seen = BTreeSet::new();
        let best = self.ranking.iter();
        let best = best.filter(|found| seen.insert(found.agent.as_str()));
        let others = best.skip(1).filter_map(|found| {
            // The caller has set the model by the name that this agent has for it.
            let is_set = |id: &str| options.contains_key(id);
            if self.model_option(&found.agent).is_some_and(is_set) {
                return None;
            }
            let mut asked = self.asked.iter();
            let asked = asked.find(|asked| asked.profile.id == found.agent)?;
            Some((asked.profile.clone(), found.clone()))
        });
        others.collect()
    }

    /// What `agent` calls its option for the model.
    fn model_option(&self, agent: &str) -> Option<&str> {
        let asked = self.asked.iter().find(|asked| asked.profile.id == agent)?;
        let offer = asked.offer.as_ref().ok()?;
        Some(&find_option(&offer.options, "model")?.id)
    }

    /// The best `limit` of them.
    fn describe(&self, limit: usize) -> Value {
        let limit = limit.clamp(1, PAGE_SIZE);
        let models: Vec<Value> = self
            .ranking
            .iter()
            .take(limit)
            .map(describe_match)
            .collect();
        let more = self.ranking.len() - models.len();
        let mut list = json!({ "models": models });
        if more > 0 {
            list["more"] = json!(more);
        }
        if !self.left_out.is_empty() {
            let left_out = self.left_out.iter();
            let left_out = left_out.map(|(agent, why)| (agent.clone(), json!(why.to_string())));
            list["left_out"] = Value::Object(left_out.collect());
        }
        list["sources"] = json!(sources(self.ranking.iter().take(limit)));
        list
    }
}

/// What an answer says about it, besides who was picked.
impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let left_out = self.left_out.iter();
        let left_out: Vec<String> = left_out.map(|(a, why)| format!("{a} ({why})")).collect();
        let left_out = (!left_out.is_empty()).then(|| format!("left out: {}", left_out.join(", ")));
        let sources = self.sources.iter().map(|source| (*source).to_owned());
        let failed = self
            .failed
            .iter()
            .map(|why| format!("failed before: {why}"));
        let lines: Vec<String> = failed.chain(left_out).chain(sources).collect();
        f.write_str(&lines.join("\n"))
    }
}

fn sources<'a>(matches: impl Iterator<Item = &'a Match>) -> BTreeSet<&'static str> {
    matches
        .flat_map(|found| &found.values)
        .map(|(measure, _)| models::source(&measure.kind))
        .collect()
}

fn describe_match(found: &Match) -> Value {
    let mut entry = Map::new();
    add_pick(&mut entry, found);
    if found.is_remote {
        entry.insert("remote".into(), json!(true));
    }
    if says_more(&found.name, &found.model) {
        entry.insert("name".into(), json!(found.name));
    }
    entry.insert("vendor".into(), json!(found.vendor));
    Value::Object(entry)
}

/// The same model and measures in the list, a script answer and a structured tool answer.
fn add_pick(fields: &mut Map<String, Value>, found: &Match) {
    fields.insert("agent".into(), json!(found.agent));
    fields.insert("model".into(), json!(found.model));
    let values = found.values.iter();
    let mut values: Map<_, _> = values
        .map(|(measure, value)| {
            let name = &measure.name;
            (name.clone(), models::number(pick::rounded(name, *value)))
        })
        .collect();
    if let Some(quota) = found.reported_quota() {
        values.insert("quota".into(), models::number(quota.floor()));
        if found.quota_is_old {
            fields.insert("quota_is_old".into(), json!(true));
        }
    }
    fields.insert("values".into(), Value::Object(values));
}

fn describe_agent(asked: &Asked, selection: &Selection, one_agent: bool) -> Value {
    let profile = &asked.profile;
    let mut entry = json!({ "id": profile.id, "name": profile.name });
    if is_remote(profile) {
        // It works on its own machine: a folder of this one means nothing there.
        entry["remote"] = json!(true);
    }
    if selection.is_all() {
        entry["permissions"] = json!(profile.permissions);
    }
    if let Some(meta) = &profile.meta {
        // Every session of this agent gets it: a caller should know what it asks.
        entry["meta"] = json!(meta);
    }
    // Also of an agent that is not logged in.
    let description = asked.agent.as_ref().and_then(|agent| agent.description());
    if let Some(Value::Object(mut description)) = description
        && one_agent
    {
        // It is v2's form in any case, not what the agent speaks.
        description.remove("protocolVersion");
        entry["initialize"] = Value::Object(description);
    }
    match &asked.offer {
        Ok(offer) => {
            let caps = &offer.capabilities;
            entry["fork"] = json!(caps.can_fork_session);
            entry["title"] = json!(caps.can_set_title);
            entry["delete"] = json!(caps.can_delete_session);
            entry["system_prompt"] = json!(caps.can_system_prompt);
            entry["directories"] = json!(caps.can_additional_directories);
            entry["mcp_servers"] = json!({
                "stdio": caps.can_mcp_stdio && !is_remote(profile),
                "http": caps.can_mcp_http,
                "acp": caps.can_mcp_acp,
            });
            entry["accepts"] = accepts(&caps.prompt);
            let delivery: &[_] = if caps.steering.is_some() {
                &["steer", "queue"]
            } else {
                &["queue"]
            };
            entry["delivery"] = json!(delivery);
            let options = offer.options.iter();
            let options: Vec<Value> = options.filter_map(|o| describe(o, selection)).collect();
            if options.iter().any(|o| o.get("more_values").is_some()) {
                entry["next_page"] = json!(selection.page + 2);
            }
            if options.is_empty() && selection.page > 0 {
                // Asked past the end, which must not look like an agent without options.
                let longest = offer.options.iter().map(|o| matching(o, selection)).max();
                entry["pages"] = json!(longest.unwrap_or(0).div_ceil(PAGE_SIZE).max(1));
            }
            entry["options"] = json!(options);
            if let Some(quota) = offer.quota.as_ref().filter(|_| selection.is_all()) {
                entry["quota"] = quota.iter().map(describe_quota).collect();
                if offer.quota_is_old {
                    entry["quota_is_old"] = json!(true);
                }
            }
        }
        Err(error) => entry["unavailable"] = json!(format!("{error:#}")),
    }
    entry
}

/// The kinds of content the agent takes in a prompt. It says so for itself, not for each model.
fn accepts(prompt: &PromptCapabilitiesInfo) -> Value {
    let kinds = [
        ("text", true),
        ("image", prompt.image),
        ("audio", prompt.audio),
    ];
    kinds
        .iter()
        .filter(|(_, taken)| *taken)
        .map(|(kind, _)| *kind)
        .collect()
}

/// How many values of `option` the search leaves.
fn matching(option: &ConfigOptionUi, selection: &Selection) -> usize {
    let ConfigOptionKindUi::Select { options, .. } = &option.kind else {
        return 0;
    };
    let found = options.iter();
    let found = found.filter(|o| selection.has(o, selection.model(option, o)));
    found.count()
}

fn describe(option: &ConfigOptionUi, selection: &Selection) -> Option<Value> {
    let mut entry = json!({ "id": option.id });
    if says_more(&option.name, &option.id) {
        entry["name"] = json!(option.name);
    }
    if let Some(category) = category_name(option.category)
        && category != option.id
    {
        entry["category"] = json!(category);
    }
    match &option.kind {
        ConfigOptionKindUi::Boolean { current_value } => {
            if !selection.is_all() {
                return None;
            }
            entry["default"] = json!(current_value);
        }
        ConfigOptionKindUi::Select {
            current_value,
            options,
        } => {
            entry["default"] = json!(current_value);
            let choices = options.iter().map(|o| (o, selection.model(option, o)));
            let mut found: Vec<_> = choices
                .clone()
                .filter(|(choice, model)| selection.has(choice, *model))
                .collect();
            // Keep modes and effort levels visible when looking for a model.
            if found.is_empty() && options.len() <= FEW {
                found.extend(choices);
            }
            let start = selection.page.saturating_mul(PAGE_SIZE);
            let page = found.iter().skip(start).take(PAGE_SIZE);
            let few = page.len() <= FEW;
            let page: Vec<Value> = page
                .map(|(choice, model)| {
                    let abilities = selection.abilities(option, choice, few);
                    describe_choice(choice, *model, abilities, selection.detailed)
                })
                .collect();
            // A further page has only the lists that go on.
            if page.is_empty() && selection.page > 0 {
                return None;
            }
            let more = found.len().saturating_sub(start + page.len());
            entry["values"] = json!(page);
            if more > 0 {
                entry["more_values"] = json!(more);
            }
            if !selection.words.is_empty() {
                // So that a search that finds nothing does not look like an option without values.
                entry["of"] = json!(options.len());
            }
        }
    }
    Some(entry)
}

/// Only the value itself, if there is no more to say.
fn describe_choice(
    choice: &ConfigSelectOption,
    model: Option<&Model>,
    abilities: Option<Map<String, Value>>,
    detailed: bool,
) -> Value {
    let mut entry = json!({ "value": choice.value });
    if says_more(&choice.name, &choice.value) {
        entry["name"] = json!(choice.name);
    }
    let known = model.and_then(|model| model.description.as_ref());
    let description = choice.description.as_ref().or(known);
    if let Some(description) = description.filter(|_| detailed) {
        let mut short: String = description.chars().take(MAX_DESCRIPTION).collect();
        if short.len() < description.len() {
            short.push('…');
        }
        entry["description"] = json!(short);
    }
    if let Some(entry) = entry.as_object_mut() {
        if let Some(Value::Object(about)) = model.map(models::describe) {
            entry.extend(about);
        }
        entry.extend(abilities.unwrap_or_default());
    }
    if entry.as_object().is_some_and(|entry| entry.len() == 1) {
        return json!(choice.value);
    }
    entry
}

/// Whether a name tells more than the ID it belongs to: "Read-only" is only `read-only` again.
fn says_more(name: &str, id: &str) -> bool {
    let letters = |text: &str| -> String {
        let letters = text.chars().filter(|c| c.is_alphanumeric());
        letters.flat_map(char::to_lowercase).collect()
    };
    letters(name) != letters(id)
}

fn describe_quota(pool: &QuotaPoolUi) -> Value {
    let state = pool.state.map(|state| match state {
        QuotaPoolStateUi::Available => "available",
        QuotaPoolStateUi::Exhausted => "exhausted",
        QuotaPoolStateUi::Unavailable => "unavailable",
    });
    let meters: Vec<Value> = pool.meters.iter().map(describe_meter).collect();
    without_nulls(json!({
        "id": pool.id, "label": pool.label, "state": state, "meters": meters,
    }))
}

fn describe_meter(meter: &QuotaMeterUi) -> Value {
    let status = meter.status.map(|status| match status {
        QuotaMeterStatusUi::Ok => "ok",
        QuotaMeterStatusUi::Warning => "warning",
        QuotaMeterStatusUi::Exceeded => "exceeded",
    });
    without_nulls(json!({
        "id": meter.id, "label": meter.label, "window": meter.window, "status": status,
        "used_percent": meter.used_percent, "used": meter.used, "limit": meter.limit,
        "remaining": meter.remaining, "unit": meter.unit, "resets_at": meter.resets_at,
    }))
}

fn without_nulls(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, field| !field.is_null());
    }
    value
}

/// The client's user, and what they can be asked.
struct Client {
    way: Way,
    /// `None` if the client can't ask anything.
    can: Option<ElicitationCapability>,
    /// Questions so far.
    asked: AtomicU64,
}

/// How a question gets to the user, depending on how the tool runs.
enum Way {
    /// In a background task: the question becomes the task's state.
    Task(TaskContext),
    /// During a normal call: a request to the client (which MCP 2026-07-28 has no more).
    Call(Peer<RoleServer>),
}

impl Client {
    fn new(can: Option<ElicitationCapability>, way: Way) -> Self {
        let asked = AtomicU64::new(0);
        Self { way, can, asked }
    }

    fn in_call(context: &RequestContext<RoleServer>) -> Self {
        let capabilities = context.client_capabilities().unwrap_or_default();
        Self::new(capabilities.elicitation, Way::Call(context.peer.clone()))
    }

    /// If the client supports tasks.
    fn in_task(
        context: &RequestContext<RoleServer>,
    ) -> Option<impl FnOnce(&TaskContext) -> Self + use<>> {
        let capabilities = context.client_capabilities().unwrap_or_default();
        let has_tasks = capabilities.supports_tasks();
        has_tasks.then_some(move |task: &TaskContext| {
            Self::new(capabilities.elicitation, Way::Task(task.clone()))
        })
    }
}

impl User for Client {
    async fn ask(&self, asker: &Asker, question: &Question) -> Option<Value> {
        let can = self.can.as_ref()?;
        let can_answer = if question.is_link() {
            can.supports_url()
        } else {
            can.supports_form()
        };
        if !can_answer {
            return None;
        }
        let mut params = question.params(&asker.name);
        let message = question.message(&asker.name);
        params["message"] = json!(format!("{message}\n\n{}", asker.works));
        crate::mask::value(&mut params);
        match &self.way {
            Way::Task(task) => {
                let request = json!({ "method": "elicitation/create", "params": params });
                let request: InputRequest = serde_json::from_value(request).ok()?;
                // The question's own ID is only one for its agent.
                let number = self.asked.fetch_add(1, Ordering::Relaxed) + 1;
                let key = format!("question-{number}");
                task.request_input(key, request).await.ok()
            }
            Way::Call(peer) => {
                let params: ElicitRequestParams = serde_json::from_value(params).ok()?;
                let result = peer.create_elicitation(params).await.ok()?;
                serde_json::to_value(result).ok()
            }
        }
    }

    fn progress(&self, message: &str) {
        if let Way::Task(task) = &self.way {
            let mut message = message.to_owned();
            crate::mask::text(&mut message);
            task.set_status_message(message);
        }
    }
}

/// For the prompts of those who look at a session: they are asked there.
#[derive(Default)]
struct Looking {
    /// Whether the prompt waits for the turns before it.
    waits: watch::Sender<bool>,
}

impl User for Looking {
    async fn ask(&self, _asker: &Asker, _question: &Question) -> Option<Value> {
        None
    }

    fn progress(&self, _message: &str) {}

    fn session(&self, _session: &str) {
        self.waits.send_replace(false);
    }

    fn queued(&self, _session: &str) {
        self.waits.send_replace(true);
    }
}

fn text_result(result: Result<String>) -> CallToolResult {
    crate::mask::result(match result {
        Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
        Err(error) => CallToolResult::error(vec![ContentBlock::text(format!("{error:#}"))]),
    })
}

/// What came of an `ask_agent`.
pub struct Asking {
    changed: String,
    /// With who was picked for it, best first.
    answers: Vec<(Option<Match>, Result<Answer>)>,
    choice: Option<Choice>,
    /// So many were wanted. Without it, there is one answer.
    count: Option<NonZeroUsize>,
}

impl Asking {
    /// What there is to say about several answers together.
    fn about_all(&self, count: NonZeroUsize) -> String {
        let asked = self.answers.len();
        let fewer = (asked < count.get()).then(|| {
            format!("{asked} instead of {count}: there are no more that meet the `pick`.")
        });
        let choice = self.choice.as_ref().map(Choice::to_string);
        let about: Vec<String> = fewer.into_iter().chain(choice).collect();
        about.join("\n")
    }

    /// Who else has failed before the last one, each on a line of its own.
    fn failed(&self) -> String {
        let choice = self.choice.iter();
        let failed = choice.flat_map(|choice| &choice.failed);
        failed
            .map(|why| format!("\nfailed before: {why}"))
            .collect()
    }

    /// For a script: the answer, or all `answers` if there was a count. An error if there is none.
    pub fn describe(mut self) -> Result<Value> {
        let changes = std::mem::take(&mut self.changed);
        let result = self.describe_answers();
        if changes.is_empty() {
            return result;
        }
        let mut answer = result.with_context(|| changes.clone())?;
        answer["changed"] = Value::String(changes);
        Ok(answer)
    }

    fn describe_answers(mut self) -> Result<Value> {
        let Some(count) = self.count else {
            let failed = self.failed();
            let (found, answer) = self.answers.pop().context("nobody was asked")?;
            let answer = answer.map_err(|error| anyhow!("{error:#}{failed}"))?;
            if answer.is_failure() {
                let worktree = answer.worktree.as_ref();
                let worktree = worktree.map_or(String::new(), |worktree| format!("\n{worktree}"));
                let (error, session) = (answer.error(), &answer.session);
                bail!("{error}\nsession: {session}{worktree}{failed}");
            }
            let mut fields = answer.describe();
            if let Some(found) = found {
                let choice = self.choice.as_ref().map(Choice::to_string);
                let picked = format!("{found}\n{}", choice.unwrap_or_default());
                fields.insert("picked".into(), json!(picked.trim_end()));
                add_pick(&mut fields, &found);
            }
            return Ok(Value::Object(fields));
        };
        let answers = self.answers.iter().map(|(found, answer)| {
            let mut fields = match answer {
                Ok(answer) => answer.describe(),
                Err(error) => Map::from_iter([("error".into(), json!(format!("{error:#}")))]),
            };
            if let Some(found) = found {
                add_pick(&mut fields, found);
            }
            fields
        });
        let answers: Vec<_> = answers.collect();
        if answers.iter().all(|answer| answer.contains_key("error")) {
            let errors = answers.iter().map(|answer| {
                let text = |key: &str| answer.get(key).and_then(Value::as_str).unwrap_or_default();
                format!("\n{}: {}", text("agent"), text("error"))
            });
            bail!("All have failed:{}", errors.collect::<String>());
        }
        Ok(json!({ "answers": answers, "about": self.about_all(count) }))
    }
}

pub fn answer_result(asking: Result<Asking>) -> CallToolResult {
    let asking = match asking {
        Ok(asking) => asking,
        Err(error) => return failure(format!("{error:#}")),
    };
    let changed = &asking.changed;
    let suffix = if changed.is_empty() {
        String::new()
    } else {
        format!("\n{changed}")
    };
    if let Some(count) = asking.count {
        return several(&asking.answers, asking.about_all(count) + &suffix);
    }
    let failed = asking.failed();
    let choice = asking.choice.map(|choice| choice.to_string());
    let Some((found, answer)) = asking.answers.into_iter().next() else {
        return failure("nobody was asked".into());
    };
    let picked = found.as_ref().map(Match::to_string);
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => {
            let picked = picked.map_or(String::new(), |picked| format!("Picked {picked}: "));
            return failure(format!("{picked}{error:#}{failed}{suffix}"));
        }
    };
    let picked = picked.map(|picked| {
        let picked = format!("picked: {picked}\n{}", choice.unwrap_or_default());
        picked.trim_end().to_owned()
    });
    let (files, shown) = media::show(&answer.media, &mut { media::MAX_ALL });
    let about = about(&answer, picked.as_deref()) + &files + &suffix;
    let mut content = vec![ContentBlock::text(about)];
    let said = answer.shown();
    if !said.is_empty() || answer.media.is_empty() {
        content.insert(0, ContentBlock::text(said));
    }
    content.extend(shown);
    if answer.is_failure() {
        return CallToolResult::error(content);
    }
    // Some clients show only the fields to their model, others only the text.
    let mut result = CallToolResult::success(content);
    if let Some(data) = &answer.data {
        let mut fields = fields(&answer, "answer", data);
        if !changed.is_empty() {
            fields.insert("changed".into(), json!(changed));
        }
        if let Some(picked) = picked {
            fields.insert("picked".into(), json!(picked));
        }
        if let Some(found) = &found {
            add_pick(&mut fields, found);
        }
        result.structured_content = Some(Value::Object(fields));
    }
    result
}

/// All answers in the order of the ranking, and what there is to say about them together. Only an
/// error if there is no answer at all.
fn several(answers: &[(Option<Match>, Result<Answer>)], together: String) -> CallToolResult {
    let mut content = Vec::new();
    let mut all_fields = Vec::new();
    let (mut has_answer, mut has_data) = (false, false);
    let mut left = media::MAX_ALL;
    for (index, (found, answer)) in answers.iter().enumerate() {
        let picked = found.as_ref().map(Match::to_string).unwrap_or_default();
        let is_answer = matches!(answer, Ok(answer) if !answer.is_failure());
        has_answer |= is_answer;
        let (about, text, shown) = match answer {
            Ok(answer) => {
                let (files, shown) = media::show(&answer.media, &mut left);
                (about(answer, None) + &files, answer.shown(), shown)
            }
            Err(error) => (String::new(), format!("{error:#}"), Vec::new()),
        };
        let mut fields = match answer {
            Ok(answer) if let Some(data) = &answer.data => {
                has_data = true;
                fields(answer, "answer", data)
            }
            Ok(answer) => fields(answer, "error", &json!(text)),
            Err(_) => Map::from_iter([("error".into(), json!(text))]),
        };
        if let Some(found) = found {
            add_pick(&mut fields, found);
        }
        all_fields.push(fields);
        let failed = if is_answer { "" } else { " failed" };
        let block = format!("{}. {picked}{failed}\n{about}", index + 1);
        let text = format!("{}\n\n{text}", block.trim_end());
        content.push(ContentBlock::text(text.trim_end()));
        content.extend(shown);
    }
    if !together.is_empty() {
        content.push(ContentBlock::text(together.clone()));
    }
    if !has_answer {
        return CallToolResult::error(content);
    }
    let mut result = CallToolResult::success(content);
    if has_data {
        result.structured_content = Some(json!({ "answers": all_fields, "about": together }));
    }
    result
}

fn failure(error: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(error)])
}

/// What there is to say besides the answer.
fn about(answer: &Answer, picked: Option<&str>) -> String {
    let mut about = format!("session: {}", answer.session);
    if let Some(picked) = picked {
        about.push_str(&format!("\n{picked}"));
    }
    if let Some(error) = &answer.title_error {
        about.push_str(&format!("\ntitle not set: {error}"));
    }
    if answer.steered {
        about.push_str("\ndelivered: steered");
    }
    if let Some(reason) = &answer.stop_reason {
        about.push_str(&format!("\nstopped early: {reason}"));
    }
    let used = answer.usage.to_string();
    if !used.is_empty() {
        about.push_str(&format!("\nused: {used}"));
    }
    if answer.allowed > 0 {
        about.push_str(&format!(
            "\npermissions allowed: {} (by the agent's setting, nobody was asked)",
            answer.allowed
        ));
    }
    if answer.media_left_out > 0 {
        about.push_str(&format!(
            "\nmedia left out: {} that tools have returned earlier",
            answer.media_left_out
        ));
    }
    for added in &answer.added {
        about.push_str(&format!("\nthe user has added: {added}"));
    }
    if let Some(worktree) = &answer.worktree {
        about.push_str(&format!("\n{worktree}"));
    }
    about
}

/// An answer after a schema, or what else `name` says of it, with the same as [`about`].
fn fields(answer: &Answer, name: &str, value: &Value) -> Map<String, Value> {
    let mut fields = answer.more();
    fields.insert(name.into(), value.clone());
    fields.insert("session".into(), json!(answer.session));
    fields
}

/// The server of one client. The agents can be there for others too.
#[derive(Clone)]
pub struct Server {
    agents: Arc<Agents>,
    tasks: TaskManager,
    cwd: Option<PathBuf>,
    /// The scripts that calls without a task wait for, which they have started.
    waiting: Arc<std::sync::Mutex<HashMap<RequestId, Arc<Script>>>>,
}

impl Server {
    pub fn new(agents: Arc<Agents>, cwd: Option<PathBuf>) -> Self {
        Self {
            agents,
            tasks: TaskManager::new(),
            cwd,
            waiting: Arc::default(),
        }
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, HashMap<RequestId, Arc<Script>>> {
        self.waiting.lock().expect("waiting calls")
    }

    /// The client is gone: cancel its turns. Its scripts go on.
    pub fn leave(&self) {
        self.tasks.shutdown();
    }
}

fn arguments<T: serde::de::DeserializeOwned>(
    arguments: Option<JsonObject>,
) -> Result<T, ErrorData> {
    serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
        .map_err(|error| ErrorData::invalid_params(error.to_string(), None))
}

pub fn tools(all: &[String], on: &[String]) -> Vec<Tool> {
    let list = Tool::new(
            AGENT_INFO,
            "List agents or give an `agent` for details. See what content each takes, whether it can \
             `fork`, set a `title` or `delete` a session, and which `system_prompt`, `directories`, `mcp_servers` and `delivery` settings it \
             supports. Shows `permissions`, session options such as models and modes, their defaults \
             and possible values, and quota where known. With `pick`, lists the best models and the \
             `values` that counted, or all with `pick.all_values`. Use `measures: true` alone for measure names without starting agents.",
            with_agents::<AgentInfo>(on),
        )
        .with_annotations(ToolAnnotations::new().read_only(true));
    let ask = Tool::new(
        ASK_AGENT,
        "Give an agent a prompt and get its answer and session ID. Name the `agent`, or have \
             it chosen with `pick`, which needs no `agent_info` first. Runs in the background \
             if the client supports tasks. Pictures and sound in the answer come after its text, \
             up to 3.5 MB each and 8 MB in all; each is also in a file, kept for a week, whose path \
             the answer has. Of those that tools have returned (screenshots, generated pictures) it only \
             names the files, of the last 10. Where the agent tells it, the answer also says how full the context of \
             the session is and what was used. The agent can change files in `cwd` as far as its \
             mode allows; what it needs permission for goes to the user, unless they have set that \
             agent's `permissions` to \"allow\". The answer says then how many were allowed.",
        with_agents::<AskAgent>(on),
    );
    let set_session = Tool::new(
        SET_SESSION,
        "Rename or delete a session at the agent. Give `title` or `remove: true`. \
         Before deleting, wait for the prompt to end or use `cancel_prompt`. See `agent_info` for support.",
        with_agents::<SetSession>(on),
    ).with_annotations(ToolAnnotations::new().read_only(false).destructive(true));
    let set_enabled = Tool::new(
        SET_ENABLED,
        "Turn an agent on or off when the user asks for it. Off, it ends with what it is doing, \
             also for other clients of this server, and is not offered any more until it is turned \
             on again. This is saved in the user's agents, so it also counts in other clients and, \
             after a restart, in the agentpool-rs app.",
        with_agents::<SetEnabled>(all),
    )
    .with_annotations(
        ToolAnnotations::new()
            .read_only(false)
            .destructive(true)
            .idempotent(true),
    );
    let running = Tool::new(
            RUNNING_PROMPTS,
            "The prompts that agents work on right now, with the client they came from, and the \
             agents that have a process. One with `waits_for_answer` waits for its user, and its \
             `question` says what is asked, with the options and since when; one that is \
             `queued` for others in its session; `steered` is what came into the turn later. `usage` is \
             there if the agent tells it: `context` of `context_size` tokens in the session, `tokens` \
             used by the prompt so far, and the `session_cost` as of its last turn. `permissions_allowed` \
             counts what was allowed without asking the user, as they have set it for the agent. Also the \
             scripts of `run_script`: those that run, with their `mcp_servers` and what they wait for, \
             and those that ended in the last day. `waits` lists server waits and their deadlines.",
            schema_for_type::<RunningPrompts>(),
        )
        .with_annotations(ToolAnnotations::new().read_only(true));
    let cancel = Tool::new(
        CANCEL_PROMPT,
        "Cancel one of the `running_prompts`, whoever asked it, or a script or wait. What the agent has \
             done so far stays, and so does the session. Of several in a session that is the one \
             that runs, and the next in the queue begins. To correct an agent, rather steer it: \
             `ask_agent` with `delivery`.",
        schema_for_type::<CancelPrompt>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(false).destructive(true));
    let script = scripts::tool();
    let mut tools = vec![list, ask, script, running, cancel, set_enabled, set_session];
    tools.push(waits::tool());
    tools.push(decisions::tool());
    tools.push(decisions::list_tool());
    tools.push(crate::saved::tool());
    tools.push(scripts::trace::tool());
    tools.push(past::tool());
    tools.extend(hooks::tools());
    tools.extend(mcp_servers::tools());
    tools.push(activity::tool());
    tools.push(acp::log_tool());
    tools.push(acp::send_tool());
    tools
}

impl Agents {
    /// Tools with a single text result. Keep invalid MCP parameters separate from tool failures.
    pub async fn invoke(
        &self,
        name: &str,
        args: Option<JsonObject>,
        cwd: Option<&Path>,
        client: Option<&str>,
    ) -> Result<Result<String>, ErrorData> {
        Ok(match name {
            scripts::trace::NAME => self.scripts().trace(arguments(args)?).await,
            crate::saved::LIST => {
                crate::saved::list(
                    self.script_folder(),
                    cwd.map(Path::to_owned),
                    arguments(args)?,
                )
                .await
            }
            decisions::LIST => decisions::list(arguments(args)?).await,
            decisions::NAME => decisions::decide(arguments(args)?, cwd.map(Path::to_owned)).await,
            AGENT_INFO => self
                .list(arguments(args)?, cwd)
                .await
                .map(|v| v.to_string()),
            SET_SESSION => self.set_session(arguments(args)?, cwd).await,
            SET_ENABLED => self.set_enabled(arguments(args)?).await,
            RUNNING_PROMPTS => {
                let RunningPrompts {} = arguments(args)?;
                Ok(self.overview().await.to_string())
            }
            CANCEL_PROMPT => self.cancel(&arguments(args)?, client),
            // Scripts can await the full result without a client call deadline.
            waits::NAME => match self.waits.open(arguments(args)?, client, cwd, &self.events) {
                Ok(wait) => wait.result().await,
                Err(error) => Err(error),
            },
            mcp_servers::LIST => {
                mcp_servers::list(self.profiles.clone(), arguments(args)?, cwd).await
            }
            mcp_servers::SET => mcp_servers::set(self.profiles.clone(), arguments(args)?).await,
            activity::NAME => self.activity(arguments(args)?).await,
            acp::SEND => self.acp_send(arguments(args)?, cwd).await,
            acp::LOG => self.acp_log(arguments(args)?),
            HOOKS => {
                let hooks::List {} = arguments(args)?;
                hooks::list(&self.hook_file())
            }
            SET_HOOK => hooks::set(&self.hook_file(), arguments(args)?),
            TRY_HOOK => self.try_hook(arguments(args)?).await,
            PAST_SESSIONS => self.past(arguments(args)?).await,
            other => {
                return Err(ErrorData::invalid_params(
                    format!("unknown tool: {other}"),
                    None,
                ));
            }
        })
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_tasks()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new(
                "agentpool-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let store = self.agents.store();
        let all: Vec<String> = store.profiles().iter().map(|p| p.id.clone()).collect();
        let on: Vec<String> = store.enabled().map(|p| p.id.clone()).collect();
        let tools = tools(&all, &on);
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        match request.name.as_ref() {
            ASK_AGENT => {
                let programs = match crate::saved::prompts(self.agents.script_folder()).await {
                    Ok(programs) => programs,
                    Err(error) => return Ok(text_result(Err(error)).into()),
                };
                let args = Value::Object(request.arguments.unwrap_or_default());
                let ask = Ask::new(args, None, programs)
                    .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
                if let Ask::Ready(request) = &ask
                    && let Some(agent) = &request.agent
                    && let Err(error) = self.agents.find(agent)
                {
                    return Ok(text_result(Err(error)).into());
                }
                let mut caller = Caller {
                    client: context.client_info().map(|client| client.name),
                    ..Caller::default()
                };
                let Some(client) = Client::in_task(&context) else {
                    let client = Client::in_call(&context);
                    return tokio::select! {
                        biased;
                        () = context.ct.cancelled() => {
                            Err(ErrorData::internal_error("cancelled", None))
                        }
                        answer = self.agents.ask(ask, caller, &client) => {
                            Ok(crate::mask::result(answer_result(answer)).into())
                        }
                    };
                };
                let agents = Arc::clone(&self.agents);
                let mut options = TaskOptions::new().with_ttl_ms(TASK_TTL_MS);
                options.poll_interval_ms = Some(TASK_POLL_MS);
                let task = self.tasks.spawn(options, move |task| {
                    Box::pin(async move {
                        let client = client(&task);
                        caller.task = Some(task.task_id().to_owned());
                        // Cancelling also ends the open question, which is no answer to it.
                        tokio::select! {
                            biased;
                            () = task.cancelled() => Err(TaskExit::Cancelled),
                            answer = agents.ask(ask, caller, &client) => Ok(crate::mask::result(answer_result(answer))),
                        }
                    })
                });
                Ok(CallToolResponse::Task(CreateTaskResult::new(task)))
            }
            waits::NAME => {
                let client = context.client_info().map(|client| client.name);
                let wait = self.agents.waits.open(
                    arguments(request.arguments)?,
                    client.as_deref(),
                    self.cwd.as_deref(),
                    &self.agents.events,
                );
                let wait = match wait {
                    Ok(wait) => wait,
                    Err(error) => return Ok(text_result(Err(error)).into()),
                };
                if Client::in_task(&context).is_none() {
                    return tokio::select! {
                        () = context.ct.cancelled() => Err(ErrorData::internal_error("cancelled", None)),
                        answer = wait.in_call(waits::CALL_LIMIT) => Ok(text_result(answer).into()),
                    };
                }
                let mut options = TaskOptions::new()
                    .with_ttl_ms(SCRIPT_TTL_MS)
                    .with_status_message(wait.id.clone());
                options.poll_interval_ms = Some(TASK_POLL_MS);
                let task = self.tasks.spawn(options, move |task| {
                    Box::pin(async move {
                        tokio::select! {
                            biased;
                            // Only cancel_prompt stops the server wait. Any call may detach.
                            () = task.cancelled() => Err(TaskExit::Cancelled),
                            answer = wait.result() => Ok(text_result(answer)),
                        }
                    })
                });
                Ok(CallToolResponse::Task(CreateTaskResult::new(task)))
            }
            RUN_SCRIPT => {
                let request: RunScript = arguments(request.arguments)?;
                let name = context.client_info().map(|client| client.name);
                let opened =
                    scripts::open(&self.agents, request, name, self.cwd.clone(), None).await;
                let (script, is_new) = match opened {
                    Ok(opened) => opened,
                    Err(error) => return Ok(text_result(Err(error)).into()),
                };
                let Some(client) = Client::in_task(&context) else {
                    if is_new {
                        self.waiting()
                            .insert(context.id.clone(), Arc::clone(&script));
                    }
                    let client = Client::in_call(&context);
                    return tokio::select! {
                        biased;
                        // Also if the client is gone: only `on_cancelled` ends the script.
                        () = context.ct.cancelled() => {
                            Err(ErrorData::internal_error("cancelled", None))
                        }
                        () = script.follow(&client) => {
                            self.waiting().remove(&context.id);
                            Ok(crate::mask::result(script.report()).into())
                        }
                    };
                };
                let mut options = TaskOptions::new()
                    .with_ttl_ms(SCRIPT_TTL_MS)
                    .with_status_message(script.id());
                options.poll_interval_ms = Some(TASK_POLL_MS);
                let started = is_new.then(|| Arc::clone(&script));
                let task = self.tasks.spawn(options, move |task| {
                    Box::pin(async move {
                        let client = client(&task);
                        tokio::select! {
                            biased;
                            () = task.cancelled() => {
                                // Not if the client is gone.
                                if is_new && task.is_cancel_requested() {
                                    script.cancel();
                                }
                                Err(TaskExit::Cancelled)
                            }
                            () = script.follow(&client) => Ok(crate::mask::result(script.report())),
                        }
                    })
                });
                if let Some(script) = started {
                    let _ = script.task.set(task.task_id.clone());
                }
                Ok(CallToolResponse::Task(CreateTaskResult::new(task)))
            }
            name => {
                let client = context.client_info().map(|client| client.name);
                let result = self.agents.invoke(
                    name,
                    request.arguments,
                    self.cwd.as_deref(),
                    client.as_deref(),
                );
                tokio::select! {
                    biased;
                    () = context.ct.cancelled() => Err(ErrorData::internal_error("cancelled", None)),
                    result = result => Ok(text_result(result?).into()),
                }
            }
        }
    }

    async fn on_cancelled(
        &self,
        notification: CancelledNotificationParam,
        _context: NotificationContext<RoleServer>,
    ) {
        let script = notification.request_id;
        let script = script.and_then(|id| self.waiting().remove(&id));
        if let Some(script) = script {
            script.cancel();
        }
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, ErrorData> {
        Ok(GetTaskResult::new(self.tasks.get_task(&request.task_id)?))
    }

    async fn update_task(
        &self,
        request: UpdateTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.tasks
            .update_task(&request.task_id, request.input_responses)
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.agents.cancel_task(&request.task_id);
        self.tasks.cancel_task(&request.task_id)
    }
}
