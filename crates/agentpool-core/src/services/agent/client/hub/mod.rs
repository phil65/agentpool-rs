//! One agent, several ACP clients: `docs/shared-sessions.md`.
//!
//! [`Hubbed`] wraps a transport, around the hooks and the translation of v1. The client behind it is the
//! **host**: its messages pass unchanged, and only it opens sessions. [`Hub::serve`] lets others look and
//! take part, the **viewers**. They get what a session has shown so far and all that comes, and its
//! questions, where the first answer counts. What they want done is handed to the host's program as a
//! [`Demand`]. A hub outlives the agent's processes, and what was shown stays readable.
//!
//! All is decided under one lock and only queued, never waited for: so a client gets an update either
//! in the replay or live, and a slow one holds up nobody.

mod lobby;
mod raw;
mod replay;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use agent_client_protocol::v2::schema::PromptRequest;
use agent_client_protocol::{
    Agent, Channel, Client, ConnectTo, ConnectionDriver, Error, ErrorCode, RawJsonRpcId,
    RawJsonRpcMessage, RawJsonRpcParams, RawJsonRpcRequest, RawJsonRpcResponse, TransportFrame,
};
use async_channel::{Receiver, Sender};
use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use serde_json::{Map, Value, json};

use super::between::between;
use super::generate_idempotency_key;
use crate::shared_server::{SharedSession, SharedState};
pub use lobby::Lobby;
use lobby::Watchers;
use replay::{Replay, Update, size};

/// What an agent's sessions may take together, and how many are kept. The oldest go first, but none that
/// runs or is looked at.
const MAX_BYTES: usize = 64_000_000;
const MAX_SESSIONS: usize = 100;

/// So many bytes may wait for a viewer that reads slowly: some of the longest replays. With more, it is
/// disconnected.
const MAX_WAITING: usize = 64_000_000;

/// So many prompts of a session are known again when they are sent once more.
const MAX_TAKEN: usize = 100;

/// Its messages for one side. Dropped, that is closed.
type Out = Box<dyn Fn(RawJsonRpcMessage) + Send>;

macro_rules! out {
    ($sender:expr) => {{
        let sender = $sender;
        // A side that is gone also closes its queue to us.
        let send = move |message| drop(sender.unbounded_send(TransportFrame::Single(message)));
        Box::new(send) as Out
    }};
}

/// What several clients share of one agent.
#[derive(Clone)]
pub struct Hub(Arc<Inner>);

struct Inner {
    agent: String,
    name: String,
    state: Mutex<State>,
    demands: Sender<Demand>,
}

/// Something a viewer wants done in a session.
pub struct Demand {
    /// The ID of its agent.
    pub agent: String,
    pub session: String,
    pub what: Wanted,
    /// Who wants it, by its name.
    pub client: String,
    hub: Hub,
    /// Its number among the [`Pending`] ones. A cancel has none.
    number: Option<u64>,
    /// How many prompts the session had before.
    prompts: usize,
    withdrawn: Receiver<Withdrawn>,
}

/// How a viewer has taken back a [`Demand`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Withdrawn {
    /// It has cancelled the request, or all that the session does for it.
    Cancelled,
    /// It has closed the session. What has begun goes on, but nothing new begins for it.
    Closed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Wanted {
    /// The content blocks of a prompt, steered into the turn if there is one.
    Prompt(Vec<Value>),
    Cancel,
    SetOption {
        id: String,
        value: Value,
    },
}

/// Who has begun a session, and with what.
#[derive(Debug, Clone, Default)]
pub struct Start {
    pub client: Option<String>,
    pub script: Option<String>,
    /// The first words of its prompt.
    pub title: String,
}

impl Demand {
    /// Ready when the viewer does not want it any more. It still gets an answer. One whose connection
    /// is lost has not said so.
    pub async fn withdrawn(&self) -> Withdrawn {
        match self.withdrawn.recv().await {
            Ok(how) => how,
            Err(_) => std::future::pending().await,
        }
    }

    /// It is done. For a prompt: the agent has it, with this ID of its message, if that is known.
    pub fn done(self, message: Option<String>) {
        self.hub.lock().demand_done(&self, message);
    }

    pub fn refuse(self, why: &str) {
        self.answer(Err(failed(why)));
    }

    /// It was not done, as it is [`Self::withdrawn`].
    pub fn drop_it(self) {
        self.answer(Err(Error::request_cancelled()));
    }

    fn answer(&self, answer: Result<Value, Error>) {
        self.hub.lock().answer_demand(self.number, answer);
    }
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Hub").field(&self.0.agent).finish()
    }
}

impl PartialEq for Hub {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Hub {}

impl Hub {
    fn new(agent: &str, name: &str, watchers: Watchers, demands: Sender<Demand>) -> Self {
        Self(Arc::new(Inner {
            agent: agent.to_owned(),
            name: name.to_owned(),
            state: Mutex::new(State::new(watchers)),
            demands,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The host has given `session` a prompt. From the first on, it is in the list.
    pub fn started(&self, session: &str, start: Start) {
        let mut state = self.lock();
        if let Some(session) = state.sessions.get_mut(session) {
            session.start.get_or_insert(start);
            session.updated = Utc::now();
            state.make_room();
            state.watchers.changed();
        }
    }

    pub fn cwd(&self, session: &str) -> Option<PathBuf> {
        Some(self.lock().sessions.get(session)?.cwd.clone())
    }

    /// Those with a prompt.
    fn list(&self) -> Vec<SharedSession> {
        self.list_in(&self.lock())
    }

    fn list_in(&self, state: &State) -> Vec<SharedSession> {
        let sessions = state.sessions.iter().filter_map(|(id, session)| {
            let start = session.start.as_ref()?;
            Some(SharedSession {
                agent: self.0.agent.clone(),
                agent_name: self.0.name.clone(),
                session: id.clone(),
                cwd: session.cwd.clone(),
                title: session.title.clone().unwrap_or(start.title.clone()),
                updated_at: session.updated,
                client: start.client.clone(),
                script: start.script.clone(),
                state: state.state_of(id, session),
            })
        });
        sessions.collect()
    }

    /// Have the client at the other end of `client` look at the sessions and take part in them, until it
    /// is gone. Dropped, the client is out too.
    pub async fn serve(&self, mut client: Channel) {
        struct Joined<'a>(&'a Hub, u64);
        impl Drop for Joined<'_> {
            fn drop(&mut self) {
                self.0.lock().leave(self.1);
            }
        }
        let (full, is_full) = async_channel::bounded::<()>(1);
        let sender = client.tx.clone();
        // What waits: the size of each message, and of all.
        let waiting = RefCell::new((VecDeque::new(), 0));
        let send = move |message: RawJsonRpcMessage| {
            let (sizes, all) = &mut *waiting.borrow_mut();
            while sizes.len() > sender.len() {
                *all -= sizes.pop_front().unwrap_or(0);
            }
            if *all > MAX_WAITING {
                let _ = full.try_send(());
                return;
            }
            let size = size_of(&message);
            sizes.push_back(size);
            *all += size;
            drop(sender.unbounded_send(TransportFrame::Single(message)));
        };
        let viewer = self.lock().join(Box::new(send));
        let joined = Joined(self, viewer);
        let mut is_full = Box::pin(is_full);
        loop {
            let frame = futures_util::select_biased! {
                _ = is_full.next() => return,
                frame = client.rx.next() => frame,
            };
            match frame {
                Some(TransportFrame::Single(message)) => self.viewer_says(joined.1, message),
                Some(_) => {}
                None => return,
            }
        }
    }

    fn viewer_says(&self, viewer: u64, message: RawJsonRpcMessage) {
        let mut state = self.lock();
        match message {
            RawJsonRpcMessage::Request(request) => {
                let result = self.viewer_asks(&mut state, viewer, &request);
                if let Some(result) = result.transpose() {
                    let has_opened = &*request.method == "session/resume" && result.is_ok();
                    state.answer_viewer(viewer, &request.id, result);
                    if has_opened {
                        let session = text(object(&request.params), "sessionId");
                        state.ask_newcomer(viewer, session);
                    }
                }
            }
            RawJsonRpcMessage::Response(response) => {
                let asked = state
                    .asks
                    .iter()
                    .find(|(_, ask)| ask.open.get(&viewer) == Some(response.id()));
                if let Some(ask) = asked.map(|(ask, _)| ask.clone()) {
                    state.answered(&ask, viewer, response);
                }
            }
            RawJsonRpcMessage::Notification(notification) => {
                let params = object(&notification.params);
                match &*notification.method {
                    "session/cancel" => {
                        let id = text(params, "sessionId");
                        let Some(root) = state.attached(viewer, id) else {
                            return;
                        };
                        if root == id {
                            state.take_back_prompts(viewer, id, Withdrawn::Cancelled);
                            self.demand(&mut state, id, Wanted::Cancel, viewer, None);
                        } else if let Some(link) = state.link_of(&root) {
                            // Only this subagent.
                            (link.to_agent)(notification.into());
                        }
                    }
                    "$/cancel_request" => state.take_back(viewer, params.get("requestId")),
                    _ => {}
                }
            }
        }
    }

    /// The answer to a viewer's request, or `None` if it comes later.
    fn viewer_asks(
        &self,
        state: &mut State,
        viewer: u64,
        request: &RawJsonRpcRequest,
    ) -> Result<Option<Value>, Error> {
        let params = object(&request.params);
        let id = text(params, "sessionId");
        match &*request.method {
            "initialize" => return state.initialize(viewer, params).map(Some),
            "session/list" => {
                let sessions = self.list_in(state);
                let infos: Vec<Value> = sessions.iter().map(SharedSession::info).collect();
                return Ok(Some(json!({ "sessions": infos })));
            }
            "session/resume" => return state.attach(viewer, id, params).map(Some),
            "session/close" => {
                state.take_back_prompts(viewer, id, Withdrawn::Closed);
                state.detach(viewer, id);
                return Ok(Some(json!({})));
            }
            _ => {}
        }
        let mut key = None;
        let wanted = match &*request.method {
            "session/prompt" => {
                let read: PromptRequest = serde_json::from_value(json!(params))
                    .map_err(|error| invalid(&error.to_string()))?;
                if read.prompt.is_empty() {
                    return Err(invalid("no prompt"));
                }
                key = read.idempotency_key.map(|key| key.to_string());
                let prompt = params.get("prompt").and_then(Value::as_array);
                Some(Wanted::Prompt(prompt.cloned().unwrap_or_default()))
            }
            "session/set_config_option" => Some(Wanted::SetOption {
                id: text(params, "configId").to_owned(),
                value: params.get("value").cloned().unwrap_or_default(),
            }),
            "tool_call/cancel" | "terminal/cancel" => None,
            _ => return Err(Error::method_not_found()),
        };
        let root = state
            .attached(viewer, id)
            .ok_or_else(|| invalid("This session is not open on this connection."))?;
        if let Some(key) = &key
            && let Some(known) = state.sent_again(viewer, &request.id, &root, key)
        {
            return Ok(known);
        }
        match wanted {
            Some(wanted) => {
                self.demand(state, &root, wanted, viewer, Some((&request.id, key)));
            }
            None => state.forward(viewer, &root, request)?,
        }
        Ok(None)
    }

    /// `request` is that of `viewer`, with the key of a prompt.
    fn demand(
        &self,
        state: &mut State,
        session: &str,
        what: Wanted,
        viewer: u64,
        request: Option<(&RawJsonRpcId, Option<String>)>,
    ) {
        let (withdraw, withdrawn) = async_channel::bounded(1);
        let number = request.map(|(id, key)| {
            let number = state.next();
            let pending = Pending {
                session: session.to_owned(),
                is_prompt: matches!(what, Wanted::Prompt(_)),
                key,
                requests: vec![(viewer, id.clone())],
                withdraw,
            };
            state.demands.insert(number, pending);
            number
        });
        let known = state.sessions.get(session);
        let known_viewer = state.viewers.get(&viewer);
        let demand = Demand {
            agent: self.0.agent.clone(),
            session: session.to_owned(),
            what,
            client: known_viewer.map_or(String::new(), |viewer| viewer.name.clone()),
            hub: self.clone(),
            number,
            prompts: known.map_or(0, |session| session.replay.prompts()),
            withdrawn,
        };
        if self.0.demands.try_send(demand).is_err() {
            state.answer_demand(number, Err(failed("The server is ending.")));
        }
    }
}

/// A transport to an ACP v2 agent, shared through a hub.
pub(super) struct Hubbed<T> {
    pub(super) transport: T,
    pub(super) hub: Option<Hub>,
}

impl<T: ConnectTo<Client>> ConnectTo<Client> for Hubbed<T> {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> Result<(), Error> {
        let (channel, driver) = ConnectTo::<Client>::into_channel_and_future(self);
        match driver {
            Some(driver) => smol::future::race(client.connect_to(channel), driver).await,
            None => client.connect_to(channel).await,
        }
    }

    fn into_channel_and_future(self) -> (Channel, Option<ConnectionDriver>) {
        match self.hub {
            None => self.transport.into_channel_and_future(),
            Some(hub) => between(self.transport, |host, agent| carry(hub, host, agent)),
        }
    }
}

/// Carry the messages between host and agent until both have closed.
async fn carry(hub: Hub, host: Channel, agent: Channel) {
    struct Linked(Hub, u64);
    impl Drop for Linked {
        fn drop(&mut self) {
            self.0.lock().unlink(self.1);
        }
    }
    let link = Link {
        to_host: out!(host.tx),
        to_agent: out!(agent.tx),
    };
    let link = hub.lock().link(link);
    let linked = Linked(hub, link);
    let (hub, link) = (&linked.0, linked.1);
    let (mut from_host, mut from_agent) = (host.rx.fuse(), agent.rx.fuse());
    let mut open = 2;
    while open > 0 {
        let (is_host, frame) = futures_util::select_biased! {
            frame = from_host.next() => (true, frame),
            frame = from_agent.next() => (false, frame),
        };
        let mut state = hub.lock();
        match frame {
            Some(TransportFrame::Single(message)) if is_host => state.host_says(link, message),
            Some(TransportFrame::Single(message)) => state.agent_says(link, message),
            // Nobody could make sense of it.
            Some(_) => {}
            None => {
                open -= 1;
                if let Some(link) = state.links.get_mut(&link) {
                    let side = if is_host {
                        &mut link.to_agent
                    } else {
                        &mut link.to_host
                    };
                    *side = Box::new(drop);
                }
            }
        }
    }
}

/// The host and one process of the agent.
struct Link {
    to_host: Out,
    to_agent: Out,
}

struct Viewer {
    to: Out,
    name: String,
    can_fill_forms: bool,
    can_open_links: bool,
}

/// A [`Demand`] that is not answered yet.
struct Pending {
    session: String,
    is_prompt: bool,
    /// The `idempotencyKey` of a prompt.
    key: Option<String>,
    /// Who gets the answer: the viewer and its request, and again each time that a prompt was sent once
    /// more, as after a lost connection.
    requests: Vec<(u64, RawJsonRpcId)>,
    withdraw: Sender<Withdrawn>,
}

struct Session {
    cwd: PathBuf,
    title: Option<String>,
    start: Option<Start>,
    /// The process that has it open.
    link: Option<u64>,
    /// The host opens it again: what the agent repeats is here already.
    is_repeated: bool,
    /// The host's last prompt, which a question can belong to.
    prompt: Option<RawJsonRpcId>,
    config_options: Value,
    commands: Value,
    /// Its last `state_update`.
    state: Update,
    updated: DateTime<Utc>,
    replay: Replay,
    viewers: BTreeSet<u64>,
    /// Prompts of viewers that the agent has and has not repeated yet.
    unheard: Vec<Unheard>,
    /// The last prompts of viewers that had an `idempotencyKey`: that, and the answer.
    taken: VecDeque<(String, Value)>,
}

struct Unheard {
    demand: Option<u64>,
    text: String,
}

/// A question of the agent, by its process and ID.
type AskId = (u64, RawJsonRpcId);

struct Ask {
    /// Its own session, or that of the subagent that asks. Empty if it is not known.
    session: String,
    request: RawJsonRpcRequest,
    /// Who can still answer, with the ID it has there.
    open: BTreeMap<u64, RawJsonRpcId>,
}

/// Among those who are asked.
const HOST: u64 = 0;

struct State {
    watchers: Watchers,
    /// The agent's answer to `initialize`.
    about: Option<Value>,
    links: HashMap<u64, Link>,
    viewers: HashMap<u64, Viewer>,
    /// For all kinds of numbers and IDs made here.
    count: u64,
    /// Those of the host that have no answer yet, as far as that is of interest.
    requests: HashMap<AskId, (Arc<str>, Map<String, Value>)>,
    /// Those of viewers that the agent answers, with who gets that.
    forwarded: HashMap<RawJsonRpcId, (u64, u64, RawJsonRpcId)>,
    raw: HashMap<AskId, raw::PendingRaw>,
    demands: HashMap<u64, Pending>,
    asks: HashMap<AskId, Ask>,
    /// Questions that the host still answers though they are settled.
    settled: HashSet<AskId>,
    sessions: HashMap<String, Session>,
    /// The sessions of subagents, with the one that each belongs to.
    parents: HashMap<String, String>,
}

impl State {
    fn new(watchers: Watchers) -> Self {
        Self {
            watchers,
            about: None,
            links: HashMap::new(),
            viewers: HashMap::new(),
            count: HOST,
            requests: HashMap::new(),
            forwarded: HashMap::new(),
            raw: HashMap::new(),
            demands: HashMap::new(),
            asks: HashMap::new(),
            settled: HashSet::new(),
            sessions: HashMap::new(),
            parents: HashMap::new(),
        }
    }

    fn next(&mut self) -> u64 {
        self.count += 1;
        self.count
    }

    fn root<'a>(&'a self, mut session: &'a str) -> &'a str {
        while let Some(parent) = self.parents.get(session) {
            session = parent;
        }
        session
    }

    fn link_of(&self, session: &str) -> Option<&Link> {
        self.links.get(&self.sessions.get(session)?.link?)
    }

    fn state_of(&self, id: &str, session: &Session) -> SharedState {
        if self.asks.values().any(|ask| ask.session == id) {
            SharedState::Waiting
        } else if session.is_running() {
            SharedState::Running
        } else {
            SharedState::Idle
        }
    }

    // The host and the agent.

    fn link(&mut self, link: Link) -> u64 {
        let number = self.next();
        self.links.insert(number, link);
        number
    }

    /// The process has ended.
    fn unlink(&mut self, link: u64) {
        self.links.remove(&link);
        self.raw.retain(|(of, _), _| *of != link);
        self.requests.retain(|(of, _), _| *of != link);
        self.settled.retain(|(of, _)| *of != link);
        let asks = self.asks.keys().filter(|(of, _)| *of == link);
        for ask in asks.cloned().collect::<Vec<_>>() {
            self.withdraw(&ask);
        }
        let forwarded = self.forwarded.extract_if(|_, (_, of, _)| *of == link);
        for (viewer, _, id) in forwarded.map(|(_, to)| to).collect::<Vec<_>>() {
            let gone = failed("The agent has ended.");
            self.answer_viewer(viewer, &id, Err(gone));
        }
        let sessions = self.sessions.iter().filter(|(_, it)| it.link == Some(link));
        for id in sessions.map(|(id, _)| id.clone()).collect::<Vec<_>>() {
            self.close(&id, "The agent has ended.");
        }
    }

    /// `id` is not open in the agent any more.
    fn close(&mut self, id: &str, why: &str) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        session.link = None;
        session.is_repeated = false;
        if session.is_running() {
            let end = json!({
                "sessionUpdate": "state_update", "state": "idle", "stopReason": "error",
                "error": { "code": -32603, "message": why },
            });
            self.new_state(id, end.as_object().cloned().unwrap_or_default());
        }
        // Opened to learn something, and never used.
        if self
            .sessions
            .get(id)
            .is_some_and(|session| session.start.is_none())
        {
            self.sessions.remove(id);
        }
    }

    fn host_says(&mut self, link: u64, message: RawJsonRpcMessage) {
        match &message {
            RawJsonRpcMessage::Request(request) => {
                self.host_asks(link, request);
            }
            RawJsonRpcMessage::Response(response) => {
                let ask = (link, response.id().clone());
                if self.settled.remove(&ask) {
                    return;
                }
                if self.asks.contains_key(&ask) {
                    return self.answered(&ask, HOST, response.clone());
                }
            }
            RawJsonRpcMessage::Notification(notification) => {
                if &*notification.method == "session/cancel" {
                    let id = text(object(&notification.params), "sessionId").to_owned();
                    self.end_asks(link, &id);
                }
            }
        }
        if let Some(link) = self.links.get(&link) {
            (link.to_agent)(message);
        }
    }

    fn host_asks(&mut self, link: u64, request: &RawJsonRpcRequest) {
        let params = object(&request.params);
        let id = text(params, "sessionId").to_owned();
        match &*request.method {
            "initialize"
            | "session/new"
            | "session/fork"
            | "session/set_config_option"
            | "session/set_title"
            | "session/delete"
            | "session/close" => {}
            "session/resume" => {
                let session = self
                    .sessions
                    .entry(id)
                    .or_insert_with(|| Session::new(params));
                session.link = Some(link);
                let is_wanted = params.get("replayFrom").is_some_and(|from| !from.is_null());
                session.is_repeated = is_wanted && !session.replay.is_empty();
            }
            "session/prompt" => {
                if let Some(session) = self.sessions.get_mut(&id) {
                    session.prompt = Some(request.id.clone());
                }
                return;
            }
            _ => return,
        }
        let key = (link, request.id.clone());
        let mut about = Map::new();
        for field in ["sessionId", "cwd"] {
            if let Some(value) = params.get(field) {
                about.insert(field.into(), value.clone());
            }
        }
        self.requests
            .insert(key, (Arc::clone(&request.method), about));
    }

    fn agent_says(&mut self, link: u64, message: RawJsonRpcMessage) {
        if !self.raw.is_empty() && self.observe_raw(link, &message) {
            return;
        }
        match &message {
            RawJsonRpcMessage::Response(response) => {
                if let Some((viewer, _, id)) = self.forwarded.remove(response.id()) {
                    return self.pass_answer(viewer, id, response.clone());
                }
                // Its viewer is gone.
                if matches!(response.id(), RawJsonRpcId::Str(id) if id.starts_with(OWN)) {
                    return;
                }
                let request = self.requests.remove(&(link, response.id().clone()));
                if let Some((method, params)) = request {
                    self.host_learns(link, &method, &params, response);
                }
            }
            RawJsonRpcMessage::Request(request) => match &*request.method {
                "session/request_permission" | "elicitation/create" => {
                    return self.ask(link, request);
                }
                _ => {}
            },
            RawJsonRpcMessage::Notification(notification) => {
                let params = object(&notification.params);
                match &*notification.method {
                    "session/update" => self.update(link, params),
                    "elicitation/complete" => {
                        for viewer in self.viewers.values() {
                            (viewer.to)(message.clone());
                        }
                    }
                    "$/cancel_request" => {
                        let id = params.get("requestId").cloned().unwrap_or_default();
                        let id = serde_json::from_value(id).unwrap_or(RawJsonRpcId::Null);
                        let ask = (link, id);
                        if self.asks.contains_key(&ask) {
                            self.withdraw(&ask);
                            let refused = Err(Error::request_cancelled());
                            self.answer_agent(
                                &ask,
                                RawJsonRpcMessage::response(ask.1.clone(), refused),
                            );
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
        self.pass_to_host(link, message);
    }

    fn pass_to_host(&self, link: u64, message: RawJsonRpcMessage) {
        if let Some(link) = self.links.get(&link) {
            (link.to_host)(message);
        }
    }

    /// The agent has answered a request of the host.
    fn host_learns(
        &mut self,
        link: u64,
        method: &str,
        params: &Map<String, Value>,
        response: &RawJsonRpcResponse,
    ) {
        let result = match response {
            RawJsonRpcResponse::Result { result, .. } => Some(result),
            RawJsonRpcResponse::Error { .. } => None,
        };
        let id = text(params, "sessionId");
        match (method, result) {
            ("initialize", Some(result)) => self.about = Some(result.clone()),
            ("session/new" | "session/fork", Some(result)) => {
                let Some(id) = result["sessionId"].as_str() else {
                    return;
                };
                let mut session = Session::new(params);
                session.link = Some(link);
                session.learn(result);
                self.sessions.insert(id.to_owned(), session);
            }
            ("session/resume", result) => {
                let Some(session) = self.sessions.get_mut(id) else {
                    return;
                };
                session.is_repeated = false;
                match result {
                    Some(result) => {
                        session.learn(result);
                        self.tell_options(id);
                    }
                    None => self.close(id, "The agent could not open the session again."),
                }
            }
            ("session/set_config_option", Some(result)) => {
                if let Some(session) = self.sessions.get_mut(id) {
                    session.learn(result);
                    self.tell_options(id);
                }
            }
            ("session/set_title", Some(result)) => {
                if let Some(session) = self.sessions.get_mut(id)
                    && let Some(title) = result["title"].as_str()
                    && session.title.as_deref() != Some(title)
                {
                    session.title = Some(title.to_owned());
                    let update = Map::from_iter([
                        ("sessionUpdate".into(), json!("session_info_update")),
                        ("title".into(), json!(title)),
                    ]);
                    session.replay.add(id, &update);
                    self.show(id, id, &update);
                    self.watchers.changed();
                }
            }
            ("session/delete", Some(_)) => {
                self.sessions.remove(id);
                self.parents.retain(|_, parent| parent != id);
                self.watchers.changed();
            }
            ("session/close", Some(_)) => self.close(id, "The session was closed."),
            _ => {}
        }
    }

    // What a session shows.

    fn update(&mut self, link: u64, params: &Map<String, Value>) {
        let id = text(params, "sessionId");
        let Some(Value::Object(update)) = params.get("update") else {
            return;
        };
        let kind = text(update, "sessionUpdate");
        let child = text(update, "sessionId");
        // Neither known already nor one that this one itself belongs to: that would be a circle.
        if kind == "subagent_update"
            && !child.is_empty()
            && !self.parents.contains_key(child)
            && self.root(id) != child
        {
            self.parents.insert(child.to_owned(), id.to_owned());
        }
        let root = self.root(id).to_owned();
        let Some(session) = self.sessions.get_mut(&root) else {
            return;
        };
        if session.link != Some(link) {
            return;
        }
        let is_own = root == id;
        if session.is_repeated {
            // What follows is new.
            session.is_repeated = !(is_own && kind == "replay_complete");
            return;
        }
        match kind {
            "state_update" if is_own => return self.new_state(&root, update.clone()),
            "replay_complete" => return,
            // Not part of the history.
            "notice" => return self.show(&root, id, update),
            "config_option_update" if is_own => {
                session.config_options = update.get("configOptions").cloned().unwrap_or_default();
                return self.show(&root, id, update);
            }
            "available_commands_update" if is_own => {
                session.commands = update.get("availableCommands").cloned().unwrap_or_default();
                return self.show(&root, id, update);
            }
            "session_info_update" if is_own => {
                if let Some(title) = update.get("title") {
                    session.title = title.as_str().map(str::to_owned);
                    self.watchers.changed();
                }
            }
            _ => {}
        }
        session.updated = Utc::now();
        session.replay.add(id, update);
        self.show(&root, id, update);
        if is_own && ["user_message", "user_message_chunk"].contains(&kind) {
            self.heard(&root, text(update, "messageId"), update);
        }
    }

    /// Send an update of `id`, a session or its subagent, to all who look at `root`.
    fn show(&self, root: &str, id: &str, update: &Update) {
        let Some(session) = self.sessions.get(root) else {
            return;
        };
        let viewers = session.viewers.iter();
        for viewer in viewers.filter_map(|viewer| self.viewers.get(viewer)) {
            (viewer.to)(update_of(id, update));
        }
    }

    fn new_state(&mut self, id: &str, state: Update) {
        self.show(id, id, &state);
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        session.state = state;
        session.updated = Utc::now();
        if !session.is_running() {
            // The agent does not repeat these.
            for prompt in std::mem::take(&mut session.unheard) {
                let made = json!({ "messageId": generate_idempotency_key() });
                self.answer_demand(prompt.demand, Ok(made));
            }
            self.make_room();
        }
        self.watchers.changed();
    }

    fn tell_options(&self, id: &str) {
        if let Some(session) = self.sessions.get(id) {
            let update = json!({
                "sessionUpdate": "config_option_update", "configOptions": session.config_options,
            });
            self.show(id, id, update.as_object().unwrap_or(&Map::new()));
        }
    }

    fn make_room(&mut self) {
        loop {
            let bytes: usize = self.sessions.values().map(|it| it.replay.bytes()).sum();
            let listed = self.sessions.values().filter(|it| it.start.is_some());
            if bytes <= MAX_BYTES && listed.count() <= MAX_SESSIONS {
                return;
            }
            let unused = self.sessions.iter().filter(|(_, session)| {
                !session.is_running() && session.viewers.is_empty() && session.start.is_some()
            });
            let oldest = unused.min_by_key(|(_, session)| session.updated);
            let Some(oldest) = oldest.map(|(id, _)| id.clone()) else {
                return;
            };
            if let Some(session) = self.sessions.get_mut(&oldest)
                && session.link.is_some()
            {
                // The host can go on with it: only what was shown goes, and it from the list.
                session.start = None;
                session.replay = Replay::default();
                continue;
            }
            self.sessions.remove(&oldest);
            self.parents.retain(|_, parent| *parent != oldest);
        }
    }

    // Questions of the agent.

    fn ask(&mut self, link: u64, request: &RawJsonRpcRequest) {
        let params = object(&request.params);
        let session = match text(params, "sessionId") {
            "" => {
                // It belongs to a request of the host.
                let of: Option<RawJsonRpcId> = params
                    .get("requestId")
                    .and_then(|id| serde_json::from_value(id.clone()).ok());
                let mut sessions = self.sessions.iter();
                let asked = sessions.find(|(_, it)| {
                    it.link == Some(link) && it.prompt.is_some() && it.prompt == of
                });
                asked.map(|(id, _)| id.clone()).unwrap_or_default()
            }
            id => self.root(id).to_owned(),
        };
        // Who joins later must know of the tool call what a client learns of it here.
        let subject = params.get("subject").map(|subject| &subject["toolCall"]);
        if let Some(Value::Object(call)) = subject
            && let Some(session) = self.sessions.get_mut(&session)
        {
            let mut call = call.clone();
            call.insert("sessionUpdate".into(), json!("tool_call_update"));
            session.replay.add(text(params, "sessionId"), &call);
        }
        let ask = (link, request.id.clone());
        let asked = Ask {
            session: session.clone(),
            request: request.clone(),
            open: BTreeMap::from([(HOST, request.id.clone())]),
        };
        self.asks.insert(ask.clone(), asked);
        let viewers = self
            .sessions
            .get(&session)
            .map(|session| session.viewers.clone());
        for viewer in viewers.unwrap_or_default() {
            self.ask_viewer(&ask, viewer);
        }
        self.watchers.changed();
        self.pass_to_host(link, request.clone().into());
    }

    fn ask_viewer(&mut self, ask: &AskId, viewer: u64) {
        let id = RawJsonRpcId::Str(format!("{OWN}{}", self.next()));
        let (Some(asked), Some(to)) = (self.asks.get_mut(ask), self.viewers.get(&viewer)) else {
            return;
        };
        let mut request = asked.request.clone();
        if &*request.method == "elicitation/create"
            && let Some(RawJsonRpcParams::Object(params)) = &mut request.params
        {
            let can = match text(params, "mode") {
                "url" => to.can_open_links,
                _ => to.can_fill_forms,
            };
            if !can {
                return;
            }
            // A viewer does not know the host's requests.
            if params.remove("requestId").is_some() {
                params.insert("sessionId".into(), json!(asked.session));
            }
        }
        if let std::collections::btree_map::Entry::Vacant(open) = asked.open.entry(viewer) {
            open.insert(id.clone());
            request.id = id;
            (to.to)(request.into());
        }
    }

    /// `who`, the host or a viewer, has answered.
    fn answered(&mut self, ask: &AskId, who: u64, mut response: RawJsonRpcResponse) {
        if matches!(response, RawJsonRpcResponse::Error { .. }) {
            // It could not. That is no answer as long as somebody else can.
            if let Some(asked) = self.asks.get_mut(ask) {
                asked.open.remove(&who);
            }
            return self.refuse_if_alone(ask);
        }
        if let Some(asked) = self.asks.get_mut(ask) {
            asked.open.remove(&who);
        }
        self.withdraw(ask);
        if let RawJsonRpcResponse::Result { id, .. } = &mut response {
            *id = ask.1.clone();
        }
        self.answer_agent(ask, response.into());
    }

    /// Settle a question that nobody is left to answer.
    fn refuse_if_alone(&mut self, ask: &AskId) {
        let is_open = |ask: &Ask| {
            let session = self.sessions.get(&ask.session);
            let is_listed = session.is_some_and(|session| session.start.is_some());
            let is_seen = is_listed && self.watchers.are_there();
            !ask.open.is_empty() || is_seen
        };
        if let Some(asked) = self.asks.get(ask).filter(|ask| !is_open(ask)) {
            let refusal = RawJsonRpcMessage::response(ask.1.clone(), Ok(refusal(&asked.request)));
            self.withdraw(ask);
            self.answer_agent(ask, refusal);
        }
    }

    /// The host cancels what `session` does, and with it all questions. Its own answer to one, which can be
    /// that it leaves it to others, may still be on its way.
    fn end_asks(&mut self, link: u64, session: &str) {
        let asks = self.asks.iter();
        let asks = asks.filter(|((of, _), ask)| *of == link && ask.session == session);
        for ask in asks.map(|(ask, _)| ask.clone()).collect::<Vec<_>>() {
            let method = self
                .asks
                .get(&ask)
                .map(|ask| Arc::clone(&ask.request.method));
            let end = match method.as_deref() {
                Some("elicitation/create") => json!({ "action": "cancel" }),
                _ => json!({ "outcome": { "outcome": "cancelled" } }),
            };
            self.withdraw(&ask);
            self.answer_agent(&ask, RawJsonRpcMessage::response(ask.1.clone(), Ok(end)));
        }
    }

    fn refuse_what_is_alone(&mut self) {
        for ask in self.asks.keys().cloned().collect::<Vec<_>>() {
            self.refuse_if_alone(&ask);
        }
    }

    /// Nobody is to answer `ask` any more.
    fn withdraw(&mut self, ask: &AskId) {
        let Some(asked) = self.asks.remove(ask) else {
            return;
        };
        for (who, id) in asked.open {
            let params = json!({ "requestId": id });
            let cancel = RawJsonRpcMessage::notification("$/cancel_request".into(), params);
            let cancel = cancel.expect("an object is valid params");
            if who == HOST {
                self.settled.insert(ask.clone());
                self.pass_to_host(ask.0, cancel);
            } else if let Some(viewer) = self.viewers.get(&who) {
                (viewer.to)(cancel);
            }
        }
        self.watchers.changed();
    }

    fn answer_agent(&self, ask: &AskId, answer: RawJsonRpcMessage) {
        if let Some(link) = self.links.get(&ask.0) {
            (link.to_agent)(answer);
        }
    }

    // Viewers.

    fn join(&mut self, to: Out) -> u64 {
        let number = self.next();
        let viewer = Viewer {
            to,
            name: String::new(),
            can_fill_forms: false,
            can_open_links: false,
        };
        self.viewers.insert(number, viewer);
        number
    }

    /// What it has asked for goes on, but nobody hears of it.
    fn leave(&mut self, viewer: u64) {
        self.viewers.remove(&viewer);
        self.forwarded.retain(|_, (of, _, _)| *of != viewer);
        for id in self.sessions.keys().cloned().collect::<Vec<_>>() {
            self.detach(viewer, &id);
        }
    }

    /// The answer to `initialize`: the agent's own, with what a viewer can do.
    fn initialize(&mut self, viewer: u64, params: &Map<String, Value>) -> Result<Value, Error> {
        let about = self
            .about
            .as_ref()
            .ok_or_else(|| failed("This agent has not been started yet."))?;
        let prompt = &about["capabilities"]["session"]["prompt"];
        let mut answer = json!({
            "protocolVersion": about["protocolVersion"],
            "info": about["info"],
            "capabilities": { "session": {} },
        });
        if !prompt.is_null() {
            answer["capabilities"]["session"]["prompt"] = prompt.clone();
        }
        if let Some(viewer) = self.viewers.get_mut(&viewer) {
            let can = params.get("capabilities").map(|can| &can["elicitation"]);
            let can = can.unwrap_or(&Value::Null);
            let info = params.get("info").and_then(|info| info["name"].as_str());
            viewer.name = info.unwrap_or_default().to_owned();
            viewer.can_fill_forms = !can["form"].is_null();
            viewer.can_open_links = !can["url"].is_null();
        }
        Ok(answer)
    }

    /// The session that `id`, or its subagent `id`, is, if `viewer` looks at it.
    fn attached(&self, viewer: u64, id: &str) -> Option<String> {
        let root = self.root(id);
        let is_attached = self.sessions.get(root)?.viewers.contains(&viewer);
        is_attached.then(|| root.to_owned())
    }

    fn attach(
        &mut self,
        viewer: u64,
        id: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, Error> {
        let session = self.sessions.get_mut(id);
        let session = session
            .ok_or_else(|| Error::new(-32002, format!("There is no session `{id}` here.")))?;
        let Some(to) = self.viewers.get(&viewer) else {
            return Err(Error::internal_error());
        };
        let send = |of: &str, update: &Update| (to.to)(update_of(of, update));
        match params.get("replayFrom").map(|from| &from["type"]) {
            None | Some(Value::Null) => {}
            Some(from) if from == "start" => {
                for (of, update) in session.replay.updates() {
                    send(of, update);
                }
                let end = Map::from_iter([("sessionUpdate".into(), json!("replay_complete"))]);
                send(id, &end);
            }
            Some(_) => return Err(invalid("unknown `replayFrom`")),
        }
        send(id, &session.state);
        session.viewers.insert(viewer);
        let answer = json!({
            "configOptions": list(&session.config_options),
            "availableCommands": list(&session.commands),
        });
        Ok(answer)
    }

    /// Ask `viewer`, who has just come to `session`, what is still open there.
    fn ask_newcomer(&mut self, viewer: u64, session: &str) {
        let asks = self.asks.iter().filter(|(_, ask)| ask.session == session);
        for ask in asks.map(|(ask, _)| ask.clone()).collect::<Vec<_>>() {
            self.ask_viewer(&ask, viewer);
        }
    }

    fn detach(&mut self, viewer: u64, id: &str) {
        let Some(session) = self.sessions.get_mut(id) else {
            return;
        };
        if !session.viewers.remove(&viewer) {
            return;
        }
        let asks = self.asks.iter_mut().filter(|(_, ask)| ask.session == id);
        let mut left = Vec::new();
        for (key, ask) in asks {
            if let Some(id) = ask.open.remove(&viewer) {
                left.push((key.clone(), id));
            }
        }
        for (ask, id) in left {
            if let Some(viewer) = self.viewers.get(&viewer) {
                let params = json!({ "requestId": id });
                let cancel = RawJsonRpcMessage::notification("$/cancel_request".into(), params);
                (viewer.to)(cancel.expect("an object is valid params"));
            }
            self.refuse_if_alone(&ask);
        }
    }

    /// Pass a request about something in `session` on to the agent.
    fn forward(
        &mut self,
        viewer: u64,
        session: &str,
        request: &RawJsonRpcRequest,
    ) -> Result<(), Error> {
        let id = RawJsonRpcId::Str(format!("{OWN}{}", self.next()));
        let link = self.sessions.get(session).and_then(|session| session.link);
        let link = link.and_then(|link| Some((link, self.links.get(&link)?)));
        let Some((number, link)) = link else {
            return Err(failed("The agent has ended."));
        };
        let mut forwarded = request.clone();
        forwarded.id = id.clone();
        (link.to_agent)(forwarded.into());
        self.forwarded
            .insert(id, (viewer, number, request.id.clone()));
        Ok(())
    }

    fn take_back(&mut self, viewer: u64, id: Option<&Value>) {
        let id = id.and_then(|id| serde_json::from_value::<RawJsonRpcId>(id.clone()).ok());
        let Some(request) = id.map(|id| (viewer, id)) else {
            return;
        };
        let mut demands = self.demands.values();
        if let Some(demand) = demands.find(|it| it.requests.contains(&request)) {
            let _ = demand.withdraw.try_send(Withdrawn::Cancelled);
        }
    }

    /// Those that `viewer` has for `session` and the agent does not have yet.
    fn take_back_prompts(&self, viewer: u64, session: &str, how: Withdrawn) {
        for demand in self.demands.values() {
            let is_own = demand.requests.iter().any(|(of, _)| *of == viewer);
            if is_own && demand.is_prompt && demand.session == session {
                let _ = demand.withdraw.try_send(how);
            }
        }
    }

    /// What to say to a prompt with a `key` that was sent before: its answer, or `None` if that is still
    /// to come.
    ///
    /// It does not go to the agent again. That would only answer it, and a turn that never begins would be
    /// waited for.
    fn sent_again(
        &mut self,
        viewer: u64,
        request: &RawJsonRpcId,
        session: &str,
        key: &str,
    ) -> Option<Option<Value>> {
        let taken = &self.sessions.get(session)?.taken;
        if let Some((_, answer)) = taken.iter().find(|(known, _)| known == key) {
            return Some(Some(answer.clone()));
        }
        let mut demands = self.demands.values_mut();
        let demand = demands.find(|it| it.session == session && it.key.as_deref() == Some(key))?;
        demand.requests.push((viewer, request.clone()));
        Some(None)
    }

    fn answer_demand(&mut self, number: Option<u64>, answer: Result<Value, Error>) {
        let Some(demand) = number.and_then(|number| self.demands.remove(&number)) else {
            return;
        };
        if let (Some(key), Ok(answer)) = (demand.key, &answer)
            && let Some(session) = self.sessions.get_mut(&demand.session)
        {
            session.taken.push_back((key, answer.clone()));
            if session.taken.len() > MAX_TAKEN {
                session.taken.pop_front();
            }
        }
        for (viewer, request) in demand.requests {
            self.answer_viewer(viewer, &request, answer.clone());
        }
    }

    fn answer_viewer(&self, viewer: u64, request: &RawJsonRpcId, answer: Result<Value, Error>) {
        if let Some(viewer) = self.viewers.get(&viewer) {
            (viewer.to)(RawJsonRpcMessage::response(request.clone(), answer));
        }
    }

    fn pass_answer(&self, viewer: u64, to: RawJsonRpcId, mut answer: RawJsonRpcResponse) {
        match &mut answer {
            RawJsonRpcResponse::Result { id, .. } | RawJsonRpcResponse::Error { id, .. } => {
                *id = to
            }
        }
        if let Some(viewer) = self.viewers.get(&viewer) {
            (viewer.to)(answer.into());
        }
    }

    fn demand_done(&mut self, demand: &Demand, message: Option<String>) {
        let session = self.sessions.get_mut(&demand.session);
        let answer = match (&demand.what, message, session) {
            (Wanted::Cancel, ..) | (_, _, None) => return,
            (Wanted::SetOption { .. }, _, Some(session)) => {
                json!({ "configOptions": list(&session.config_options) })
            }
            (Wanted::Prompt(_), Some(message), _) => json!({ "messageId": message }),
            // ACP wants the ID that the message has in the session, which is not known before the agent
            // repeats it there.
            (Wanted::Prompt(prompt), None, Some(session)) => {
                let text = text_of(prompt);
                match session.replay.prompt_after(demand.prompts, &text) {
                    Some(message) => json!({ "messageId": message }),
                    None => {
                        let demand = demand.number;
                        session.unheard.push(Unheard { demand, text });
                        return;
                    }
                }
            }
        };
        self.answer_demand(demand.number, Ok(answer));
    }

    /// The agent has repeated a prompt.
    fn heard(&mut self, session: &str, message: &str, update: &Update) {
        let Some(session) = self.sessions.get_mut(session) else {
            return;
        };
        let content = match update.get("content") {
            Some(Value::Array(blocks)) => text_of(blocks),
            Some(block) => text_of(std::slice::from_ref(block)),
            None => String::new(),
        };
        let at = session
            .unheard
            .iter()
            .position(|prompt| prompt.text.starts_with(&content));
        if let Some(at) = at {
            let prompt = session.unheard.remove(at);
            let answer = json!({ "messageId": message });
            self.answer_demand(prompt.demand, Ok(answer));
        }
    }
}

/// What the IDs made here begin with.
const OWN: &str = "hub-";

impl Session {
    /// One that a request with `params` opens.
    fn new(params: &Map<String, Value>) -> Self {
        let state = json!({ "sessionUpdate": "state_update", "state": "idle" });
        Self {
            cwd: text(params, "cwd").into(),
            title: None,
            start: None,
            link: None,
            is_repeated: false,
            prompt: None,
            config_options: Value::Null,
            commands: Value::Null,
            state: state.as_object().cloned().unwrap_or_default(),
            updated: Utc::now(),
            replay: Replay::default(),
            viewers: BTreeSet::new(),
            unheard: Vec::new(),
            taken: VecDeque::new(),
        }
    }

    fn is_running(&self) -> bool {
        text(&self.state, "state") != "idle"
    }

    /// Take over what an answer says of the options and commands.
    fn learn(&mut self, result: &Value) {
        for (known, field) in [
            (&mut self.config_options, "configOptions"),
            (&mut self.commands, "availableCommands"),
        ] {
            if let Some(value) = result.get(field) {
                *known = value.clone();
            }
        }
    }
}

/// About as many bytes as it takes.
fn size_of(message: &RawJsonRpcMessage) -> usize {
    let content = match message {
        RawJsonRpcMessage::Request(request) => object(&request.params),
        RawJsonRpcMessage::Notification(notification) => object(&notification.params),
        RawJsonRpcMessage::Response(RawJsonRpcResponse::Result { result, .. }) => {
            return size(result);
        }
        RawJsonRpcMessage::Response(_) => return 100,
    };
    content.values().map(size).sum()
}

fn failed(why: &str) -> Error {
    Error::new(ErrorCode::INTERNAL_ERROR, why)
}

fn invalid(why: &str) -> Error {
    Error::new(ErrorCode::INVALID_PARAMS, why)
}

fn update_of(session: &str, update: &Update) -> RawJsonRpcMessage {
    let params = json!({ "sessionId": session, "update": update });
    RawJsonRpcMessage::notification("session/update".into(), params)
        .expect("an object is valid params")
}

/// No, once: not a lasting rule, and never an option whose meaning is not known.
fn refusal(request: &RawJsonRpcRequest) -> Value {
    if &*request.method == "elicitation/create" {
        return json!({ "action": "decline" });
    }
    let options = object(&request.params)
        .get("options")
        .and_then(Value::as_array);
    let no = options.and_then(|options| {
        let mut options = options.iter();
        options.find(|option| option["kind"] == "reject_once")
    });
    match no {
        Some(no) => json!({ "outcome": { "outcome": "selected", "optionId": no["optionId"] } }),
        None => json!({ "outcome": { "outcome": "cancelled" } }),
    }
}

fn text_of(blocks: &[Value]) -> String {
    let texts = blocks.iter().filter_map(|block| block["text"].as_str());
    texts.collect()
}

fn list(value: &Value) -> Value {
    if value.is_array() {
        value.clone()
    } else {
        json!([])
    }
}

fn text<'a>(fields: &'a Map<String, Value>, key: &str) -> &'a str {
    fields.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn object(params: &Option<RawJsonRpcParams>) -> &Map<String, Value> {
    static NONE: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);
    match params {
        Some(RawJsonRpcParams::Object(params)) => params,
        _ => &NONE,
    }
}
