//! Agents that only speak ACP v1, behind a client that only speaks v2.
//!
//! [`V1Compat`] wraps any transport. It adds v1's fields to `initialize` and looks at the answer:
//! with a v2 agent every later message passes unchanged, with a v1 agent [`Adapter`] translates.
//! The largest difference is the turn. In v1 the answer to `session/prompt` is its end, in v2 the
//! prompt is answered when accepted and updates of the session say when the turn runs and ends.

#[cfg(test)]
mod tests;
mod translate;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use agent_client_protocol::{
    Agent, Channel, Client, ConnectTo, ConnectionDriver, Error, ErrorCode, RawJsonRpcError,
    RawJsonRpcId, RawJsonRpcMessage, RawJsonRpcParams, RawJsonRpcResponse, TransportFrame,
};
use futures_util::StreamExt as _;
use serde_json::{Value, json};

use super::between::{Side, between};
use super::generate_idempotency_key;
use crate::services::agent::WireTap;
pub(super) use translate::cannot_resume;
use translate::{Abilities, Object, Options, field, object};

/// A transport to an agent of either version, seen by the client as one to a v2 agent.
pub(super) struct V1Compat<T>(pub(super) T, pub(super) Option<WireTap>);

impl<T: ConnectTo<Client>> ConnectTo<Client> for V1Compat<T> {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> Result<(), Error> {
        let (channel, driver) = ConnectTo::<Client>::into_channel_and_future(self);
        let driver = driver.expect("V1Compat has a driver");
        smol::future::race(client.connect_to(channel), driver).await
    }

    fn into_channel_and_future(self) -> (Channel, Option<ConnectionDriver>) {
        between(self.0, |client, agent| translate(client, agent, self.1))
    }
}

/// Carry the messages between both sides until both have closed.
async fn translate(client: Channel, agent: Channel, wire: Option<WireTap>) {
    let mut adapter = Adapter::new();
    let (mut to_client, mut to_agent) = (Some(client.tx), Some(agent.tx));
    let (mut from_client, mut from_agent) = (client.rx.fuse(), agent.rx.fuse());
    while to_client.is_some() || to_agent.is_some() {
        let (from, frame) = futures_util::select_biased! {
            frame = from_client.next() => (Side::Client, frame),
            frame = from_agent.next() => (Side::Agent, frame),
        };
        if from == Side::Agent
            && let (Some(wire), Some(frame)) = (&wire, &frame)
        {
            wire.observe(true, frame);
        }
        let messages = match frame {
            Some(TransportFrame::Single(message)) => adapter
                .handle(from, message)
                .into_iter()
                .map(|(to, message)| (to, TransportFrame::Single(message)))
                .collect(),
            Some(malformed) => vec![(from.other(), malformed)],
            None => {
                match from {
                    Side::Client => to_agent = None,
                    Side::Agent => to_client = None,
                }
                continue;
            }
        };
        for (to, frame) in messages {
            let channel = match to {
                Side::Client => &to_client,
                Side::Agent => &to_agent,
            };
            if let Some(channel) = channel {
                if to == Side::Agent
                    && let Some(wire) = &wire
                {
                    wire.observe(false, &frame);
                }
                // A side that is gone also closes its queue to us.
                let _ = channel.unbounded_send(frame);
            }
        }
    }
}

#[derive(PartialEq, Eq)]
enum Protocol {
    /// Before the answer to `initialize`.
    Unknown,
    V1,
    V2,
}

/// The state between a v2 client and a v1 agent. Both are only messages here.
struct Adapter {
    protocol: Protocol,
    abilities: Abilities,
    outbox: Vec<(Side, RawJsonRpcMessage)>,
    /// Requests to the agent whose answer needs work. All others are passed on as they are.
    pending: HashMap<RawJsonRpcId, Pending>,
    /// The agent's questions the user has not answered yet, and their session.
    questions: HashMap<RawJsonRpcId, Question>,
    /// Questions the adapter has answered itself. What the client still says is dropped.
    withdrawn: HashSet<RawJsonRpcId>,
    sessions: HashMap<String, Session>,
    /// Sessions made only to read their options. The client never hears of them.
    probes: HashSet<String>,
    /// The session a subagent's session belongs to.
    parents: HashMap<String, String>,
    /// Updates of sessions the client does not know yet.
    early: Vec<(String, Object)>,
    prefix: String,
    made_ids: u64,
}

enum Pending {
    Initialize {
        params: Object,
        retried: bool,
    },
    /// `session/new` or `session/fork`.
    Open {
        initial: Vec<Value>,
    },
    /// `session/resume` or `session/load`.
    Reopen {
        session: String,
        initial: Vec<Value>,
        replay: Replay,
    },
    /// An initial option on its way, for an agent that takes none with the session itself.
    Initial {
        opening: Opening,
        id: String,
        value: Value,
    },
    /// A session that is made to answer `session/options`.
    Probe {
        client: RawJsonRpcId,
    },
    SetOption {
        session: String,
        id: String,
        value: Value,
    },
    Prompt {
        session: String,
    },
    /// A prompt for the turn that runs.
    Steer {
        session: String,
        content: Option<Value>,
    },
    /// `session/close` or `session/delete`.
    Forget {
        session: String,
    },
    /// Cleaning up behind a probe.
    Ignore,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Replay {
    /// Nobody asked for the past.
    Unwanted,
    Full,
    /// The agent can go on with the session, but not show its past.
    Missing,
}

/// A session the agent has opened, before the client is told.
struct Opening {
    client: RawJsonRpcId,
    session: String,
    answer: Object,
    initial: VecDeque<Value>,
}

struct Question {
    session: String,
    refusal: Value,
}

#[derive(Default)]
struct Session {
    options: Options,
    /// The client is not told of the session yet.
    opening: bool,
    turn: Option<Turn>,
    /// The message each accepted prompt became, by the client's key for it. A prompt that comes
    /// again is that message, not a second one.
    accepted: HashMap<String, String>,
    /// Prompts for later: v1 knows only one at a time.
    waiting: VecDeque<(RawJsonRpcId, Object)>,
    /// Counts prompts, also those of a replay.
    turns: u64,
    /// The message without an ID that is being written: who speaks, and its ID in v2.
    speaking: Option<(String, String)>,
    /// By kind and the agent's ID: the turn it was last used in, and the ID in v2.
    names: HashMap<(String, String), (u64, String)>,
}

struct Turn {
    request: RawJsonRpcId,
    cancelled: bool,
    /// The agent has said or done something. Before that, a user message is our prompt again.
    begun: bool,
    /// The agent reports usage by itself.
    usage: bool,
    /// Tool calls that are not over yet, by their ID in v2.
    tools: BTreeSet<String>,
}

type Answer = Result<Value, Box<RawJsonRpcError>>;

impl Adapter {
    fn new() -> Self {
        Self {
            protocol: Protocol::Unknown,
            abilities: Abilities::default(),
            outbox: Vec::new(),
            pending: HashMap::new(),
            questions: HashMap::new(),
            withdrawn: HashSet::new(),
            sessions: HashMap::new(),
            probes: HashSet::new(),
            parents: HashMap::new(),
            early: Vec::new(),
            // Resumed sessions have IDs of an earlier connection.
            prefix: generate_idempotency_key().chars().take(12).collect(),
            made_ids: 0,
        }
    }

    /// Take a message from one side and return what goes to which side for it.
    fn handle(&mut self, from: Side, message: RawJsonRpcMessage) -> Vec<(Side, RawJsonRpcMessage)> {
        match (from, message) {
            (Side::Client, message) if self.protocol != Protocol::V1 => match message {
                RawJsonRpcMessage::Request(request)
                    if self.protocol == Protocol::Unknown && &*request.method == "initialize" =>
                {
                    self.initialize(request.id, params(request.params), false);
                }
                message => self.outbox.push((Side::Agent, message)),
            },
            (Side::Client, RawJsonRpcMessage::Request(request)) => {
                self.client_request(request.id, &request.method, params(request.params));
            }
            (Side::Client, RawJsonRpcMessage::Notification(notification)) => {
                self.client_notification(&notification.method, params(notification.params));
            }
            (Side::Client, RawJsonRpcMessage::Response(response)) => {
                let answered = response_id(&response);
                self.questions.remove(answered);
                if !self.withdrawn.remove(answered) {
                    self.outbox
                        .push((Side::Agent, RawJsonRpcMessage::Response(response)));
                }
            }
            (Side::Agent, RawJsonRpcMessage::Response(response)) => {
                match self.pending.remove(response_id(&response)) {
                    Some(pending) => self.agent_answer(pending, response),
                    None => self
                        .outbox
                        .push((Side::Client, RawJsonRpcMessage::Response(response))),
                }
            }
            (Side::Agent, message) if self.protocol != Protocol::V1 => {
                self.outbox.push((Side::Client, message));
            }
            (Side::Agent, RawJsonRpcMessage::Request(request)) => {
                self.agent_request(request.id, &request.method, params(request.params));
            }
            (Side::Agent, RawJsonRpcMessage::Notification(notification)) => {
                if &*notification.method == "session/update" {
                    self.agent_update(params(notification.params));
                } else {
                    self.outbox
                        .push((Side::Client, RawJsonRpcMessage::Notification(notification)));
                }
            }
        }
        std::mem::take(&mut self.outbox)
    }

    // Sending.

    fn request(&mut self, id: RawJsonRpcId, method: &str, params: Object) {
        let request = RawJsonRpcMessage::request(method.to_owned(), Value::Object(params), id);
        self.outbox
            .push((Side::Agent, request.expect("an object is valid params")));
    }

    /// A request the client knows nothing about.
    fn own_request(&mut self, method: &str, params: Object, pending: Pending) {
        let id = RawJsonRpcId::Str(self.make_id());
        self.pending.insert(id.clone(), pending);
        self.request(id, method, params);
    }

    fn notify(&mut self, to: Side, method: &str, params: Value) {
        let notification = RawJsonRpcMessage::notification(method.to_owned(), params);
        self.outbox
            .push((to, notification.expect("an object is valid params")));
    }

    fn answer(&mut self, to: Side, id: RawJsonRpcId, result: Value) {
        self.outbox
            .push((to, RawJsonRpcMessage::response(id, Ok(result))));
    }

    fn refuse(&mut self, to: Side, id: RawJsonRpcId, code: ErrorCode, message: impl Into<String>) {
        let error = Error::new(code, message);
        self.outbox
            .push((to, RawJsonRpcMessage::response(id, Err(error))));
    }

    fn forward_error(&mut self, id: RawJsonRpcId, error: Box<RawJsonRpcError>) {
        let response = RawJsonRpcResponse::Error { id, error };
        self.outbox
            .push((Side::Client, RawJsonRpcMessage::Response(response)));
    }

    /// Tell the client of an update that is v2 already.
    fn update(&mut self, session: &str, update: impl Into<Value>) {
        let params = json!({ "sessionId": session, "update": update.into() });
        self.notify(Side::Client, "session/update", params);
    }

    fn make_id(&mut self) -> String {
        self.made_ids += 1;
        format!("{}-{}", self.prefix, self.made_ids)
    }

    fn session(&mut self, id: &str) -> &mut Session {
        self.sessions.entry(id.to_owned()).or_default()
    }

    // From the client.

    fn initialize(&mut self, id: RawJsonRpcId, params: Object, retried: bool) {
        let mut sent = params.clone();
        if !retried {
            translate::add_v1_client_info(&mut sent);
        }
        self.pending
            .insert(id.clone(), Pending::Initialize { params, retried });
        self.request(id, "initialize", sent);
    }

    fn client_request(&mut self, id: RawJsonRpcId, method: &str, mut params: Object) {
        let session = text(&params, "sessionId");
        let supported = match method {
            "session/list" => self.abilities.session("list"),
            "session/delete" => self.abilities.session("delete"),
            "session/fork" => self.abilities.session("fork"),
            "session/archive" | "session/unarchive" => self.abilities.session("archive"),
            "session/status" => self.abilities.session("status"),
            "session/set_title" => self.abilities.session("title"),
            "auth/status" => self.abilities.auth("status"),
            "auth/logout" => self.abilities.auth("logout"),
            "quota/status" => self.abilities.agent("quota"),
            _ if method.starts_with("providers/") => self.abilities.agent("providers"),
            "session/rewind" | "tool_call/cancel" | "terminal/cancel" => false,
            _ => true,
        };
        if !supported {
            let message = format!("This agent speaks ACP v1 and does not offer {method}");
            return self.refuse(Side::Client, id, ErrorCode::METHOD_NOT_FOUND, message);
        }
        match method {
            "session/new" | "session/fork" => {
                let initial = translate::session_params(&mut params, &self.abilities);
                self.pending.insert(id.clone(), Pending::Open { initial });
                self.request(id, method, params);
            }
            "session/resume" => self.reopen(id, session, params),
            "session/options" => self.options(id, params),
            "session/set_config_option" => {
                let option = text(&params, "configId");
                let value = params.get("value").cloned().unwrap_or_default();
                let pending = Pending::SetOption {
                    session: session.clone(),
                    id: option,
                    value,
                };
                self.pending.insert(id.clone(), pending);
                self.set_option(id, &session, &Value::Object(params));
            }
            "session/prompt" => self.prompt(id, session, params),
            super::STEERING_METHOD => {
                let content = params.get("prompt").cloned();
                self.pending
                    .insert(id.clone(), Pending::Steer { session, content });
                self.request(id, method, params);
            }
            "session/close" => self.close(id, session, params),
            "session/delete" => {
                let pending = Pending::Forget { session };
                self.pending.insert(id.clone(), pending);
                self.request(id, method, params);
            }
            "auth/login" => self.request(id, "authenticate", params),
            "auth/logout" => self.request(id, "logout", params),
            _ => self.request(id, method, params),
        }
    }

    fn client_notification(&mut self, method: &str, params: Object) {
        match method {
            "session/cancel" => self.cancel(&text(&params, "sessionId")),
            "$/cancel_request" => {
                let request = params.get("requestId").cloned().unwrap_or_default();
                let Ok(request) = serde_json::from_value(request) else {
                    return;
                };
                self.cancel_request(request);
            }
            _ => self.notify(Side::Agent, method, Value::Object(params)),
        }
    }

    fn cancel_request(&mut self, mut request: RawJsonRpcId) {
        for session in self.sessions.values_mut() {
            let waiting = session.waiting.iter().position(|(id, _)| *id == request);
            if let Some(waiting) = waiting {
                session.waiting.remove(waiting);
                return self.refuse_cancelled(request);
            }
        }
        match self.pending.get(&request) {
            // To the client this request is over. The turn has `session/cancel`.
            Some(Pending::Prompt { .. }) => return,
            Some(_) => {}
            None => {
                let ours = self.pending.iter().find(|(_, pending)| match pending {
                    Pending::Probe { client } => *client == request,
                    Pending::Initial { opening, .. } => opening.client == request,
                    _ => false,
                });
                if let Some((ours, _)) = ours {
                    request = ours.clone();
                }
            }
        }
        self.notify(
            Side::Agent,
            "$/cancel_request",
            json!({ "requestId": request }),
        );
    }

    fn refuse_cancelled(&mut self, id: RawJsonRpcId) {
        self.refuse(
            Side::Client,
            id,
            ErrorCode::REQUEST_CANCELLED,
            "Cancelled before it was the prompt's turn",
        );
    }

    /// v1 shows a session's past with `session/load`, and goes on without it with
    /// `session/resume`. An agent may have both, one or none.
    fn reopen(&mut self, id: RawJsonRpcId, session: String, mut params: Object) {
        let replay = params.remove("replayFrom").filter(|from| !from.is_null());
        if let Some(from) = &replay
            && from["type"] != "start"
        {
            let message = "This agent speaks ACP v1 and can only repeat a session from its start";
            return self.refuse(Side::Client, id, ErrorCode::INVALID_PARAMS, message);
        }
        let load = self.abilities.agent("loadSession");
        let resume = self.abilities.session("resume");
        let (method, replay) = match (replay.is_some(), load, resume) {
            (true, true, _) => ("session/load", Replay::Full),
            (true, false, true) => ("session/resume", Replay::Missing),
            (false, _, true) => ("session/resume", Replay::Unwanted),
            // It repeats the past all the same, which then stays here.
            (false, true, false) => ("session/load", Replay::Unwanted),
            (_, false, false) => {
                let message = "This agent speaks ACP v1 and cannot open earlier sessions";
                return self.refuse(Side::Client, id, ErrorCode::METHOD_NOT_FOUND, message);
            }
        };
        // Made to read its options and not deleted, a session is one like all others from here on.
        self.probes.remove(&session);
        let initial = translate::session_params(&mut params, &self.abilities);
        self.pending.insert(
            id.clone(),
            Pending::Reopen {
                session,
                initial,
                replay,
            },
        );
        self.request(id, method, params);
    }

    /// v1 lists options only for a session. Without the method, a session is made for them, which
    /// needs no model, and closed and deleted again as far as the agent can do that.
    fn options(&mut self, id: RawJsonRpcId, mut params: Object) {
        if self.abilities.session("options") {
            self.pending
                .insert(id.clone(), Pending::Probe { client: id.clone() });
            return self.request(id, "session/options", params);
        }
        let session = params.remove("sessionId").filter(|id| !id.is_null());
        if let Some(session) = session {
            let known = session.as_str().and_then(|id| self.sessions.get(id));
            return match known {
                Some(known) => {
                    let options = known.options.to_value();
                    self.answer(Side::Client, id, json!({ "configOptions": options }));
                }
                None => {
                    let message =
                        "This agent speaks ACP v1 and lists no options of closed sessions";
                    self.refuse(Side::Client, id, ErrorCode::INVALID_PARAMS, message);
                }
            };
        }
        params.insert("mcpServers".into(), json!([]));
        self.own_request("session/new", params, Pending::Probe { client: id });
    }

    /// Send a v2 `session/set_config_option` in the way this agent knows the option.
    fn set_option(&mut self, request: RawJsonRpcId, session: &str, entry: &Value) {
        let id = entry["configId"].as_str().unwrap_or_default();
        match self.session(session).options.picker(id) {
            Some(picker) => {
                let params = json!({ "sessionId": session, picker.param: entry["value"] });
                self.request(request, picker.method, object(params));
            }
            None => {
                let mut params = object(translate::option_value(entry));
                params.insert("sessionId".into(), json!(session));
                self.request(request, "session/set_config_option", params);
            }
        }
    }

    fn prompt(&mut self, id: RawJsonRpcId, session: String, params: Object) {
        let blocks = params.get("prompt").and_then(Value::as_array);
        let unknown = blocks.into_iter().flatten().find_map(|block| {
            let known = ["text", "image", "audio", "resource", "resource_link"];
            let kind = block["type"].as_str().unwrap_or_default();
            (!known.contains(&kind)).then(|| kind.to_owned())
        });
        if let Some(kind) = unknown {
            let message = format!("This agent speaks ACP v1, whose prompts have no `{kind}`");
            return self.refuse(Side::Client, id, ErrorCode::INVALID_PARAMS, message);
        }
        let key = text(&params, "idempotencyKey");
        let state = self.session(&session);
        if let Some(message) = state.accepted.get(&key) {
            let answer = json!({ "messageId": message });
            self.answer(Side::Client, id, answer);
        } else if state.turn.is_some() {
            state.waiting.push_back((id, params));
        } else {
            self.start_turn(id, session, params);
        }
    }

    fn start_turn(&mut self, id: RawJsonRpcId, session: String, mut params: Object) {
        let message = self.make_id();
        let key = params.remove("idempotencyKey");
        let state = self.session(&session);
        if let Some(Value::String(key)) = key {
            state.accepted.insert(key, message.clone());
        }
        state.turns += 1;
        state.speaking = None;
        state.turn = Some(Turn {
            request: id.clone(),
            cancelled: false,
            begun: false,
            usage: false,
            tools: BTreeSet::new(),
        });
        self.answer(Side::Client, id.clone(), json!({ "messageId": message }));
        self.update(
            &session,
            json!({
                "sessionUpdate": "user_message",
                "messageId": message,
                "content": params.get("prompt"),
            }),
        );
        self.update(
            &session,
            json!({ "sessionUpdate": "state_update", "state": "running" }),
        );
        self.pending.insert(id.clone(), Pending::Prompt { session });
        self.request(id, "session/prompt", params);
    }

    fn end_turn(&mut self, session: &str, request: &RawJsonRpcId, answer: Answer) {
        let Some(state) = self.sessions.get_mut(session) else {
            return; // Closed meanwhile.
        };
        let Some(turn) = state.turn.take_if(|turn| turn.request == *request) else {
            return;
        };
        state.speaking = None;
        self.withdraw(&HashSet::from([session.to_owned()]));

        let mut idle = object(json!({ "sessionUpdate": "state_update", "state": "idle" }));
        let mut usage = None;
        let stopped = match &answer {
            Ok(result) => {
                usage = translate::usage(result).filter(|_| !turn.usage);
                let reason = field(result, "stopReason").cloned();
                let reason = reason.unwrap_or_else(|| json!("end_turn"));
                let cancelled = reason == "cancelled";
                idle.insert("stopReason".into(), reason);
                cancelled
            }
            // Some agents end a cancelled turn with an error.
            Err(_) if turn.cancelled => {
                idle.insert("stopReason".into(), json!("cancelled"));
                true
            }
            Err(error) => {
                let message = translate::error_message(&error.message, error.data.value());
                idle.insert("stopReason".into(), json!("error"));
                idle.insert(
                    "error".into(),
                    json!({ "code": error.code, "message": message }),
                );
                true
            }
        };
        if stopped {
            for tool in turn.tools {
                let update = json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": tool, "status": "cancelled",
                });
                self.update(session, update);
            }
        }
        if let Some(usage) = usage {
            let update = json!({ "sessionUpdate": "token_usage", "usage": usage });
            self.update(session, update);
        }
        self.update(session, idle);

        while self.session(session).turn.is_none()
            && let Some((id, params)) = self.session(session).waiting.pop_front()
        {
            self.prompt(id, session.to_owned(), params);
        }
    }

    fn cancel(&mut self, session: &str) {
        if let Some(state) = self.sessions.get_mut(session) {
            for (id, _) in std::mem::take(&mut state.waiting) {
                self.refuse_cancelled(id);
            }
        }
        let state = self.sessions.get_mut(session);
        match state.and_then(|state| state.turn.as_mut()) {
            Some(turn) => turn.cancelled = true,
            // A subagent's turn is not known here. For any other session there is none, and an
            // agent could take the message for the next prompt.
            None if self.parents.contains_key(session) => {}
            None => return,
        }
        // In v1 the client answers these itself, and the agent may wait for that.
        let mut cancelled = HashSet::from([session.to_owned()]);
        while let Some((child, _)) = self
            .parents
            .iter()
            .find(|(child, parent)| cancelled.contains(*parent) && !cancelled.contains(*child))
        {
            cancelled.insert(child.clone());
        }
        let params = json!({ "sessionId": session });
        self.notify(Side::Agent, "session/cancel", params);
        self.withdraw(&cancelled);
    }

    /// Answer the open questions of these sessions with "cancelled" and tell the client.
    fn withdraw(&mut self, sessions: &HashSet<String>) {
        let open = self
            .questions
            .extract_if(|_, question| sessions.contains(&question.session));
        for (id, question) in open.collect::<Vec<_>>() {
            let params = json!({ "requestId": id });
            self.answer(Side::Agent, id.clone(), question.refusal);
            self.notify(Side::Client, "$/cancel_request", params);
            self.withdrawn.insert(id);
        }
    }

    fn close(&mut self, id: RawJsonRpcId, session: String, params: Object) {
        if self.abilities.session("close") {
            self.pending.insert(id.clone(), Pending::Forget { session });
            return self.request(id, "session/close", params);
        }
        self.cancel(&session);
        self.forget(&session);
        self.answer(Side::Client, id, json!({}));
    }

    fn forget(&mut self, session: &str) {
        self.withdraw(&HashSet::from([session.to_owned()]));
        let state = self.sessions.remove(session);
        for (id, _) in state.into_iter().flat_map(|state| state.waiting) {
            self.refuse_cancelled(id);
        }
    }

    // From the agent.

    fn agent_answer(&mut self, pending: Pending, response: RawJsonRpcResponse) {
        let (id, answer) = match response {
            RawJsonRpcResponse::Result { id, result } => (id, Ok(result)),
            RawJsonRpcResponse::Error { id, error } => (id, Err(error)),
        };
        match (pending, answer) {
            (Pending::Initialize { params, retried }, answer) => {
                self.initialized(id, params, retried, answer);
            }
            (Pending::Prompt { session }, answer) => self.end_turn(&session, &id, answer),
            (Pending::Ignore, _) => {}
            (Pending::Steer { session, content }, Ok(result)) => {
                // v2 repeats each prompt that it has taken.
                if field(&result, "outcome").is_some_and(|outcome| outcome == "injected") {
                    let message = self.make_id();
                    let update = json!({
                        "sessionUpdate": "user_message", "messageId": message, "content": content,
                    });
                    self.update(&session, update);
                }
                self.answer(Side::Client, id, result);
            }
            (Pending::Open { initial }, Ok(result)) => {
                let Some(session) = field(&result, "sessionId").and_then(Value::as_str) else {
                    let message = "The agent opened a session without saying its ID";
                    return self.refuse(Side::Client, id, ErrorCode::INTERNAL_ERROR, message);
                };
                let session = session.to_owned();
                // An ID can come back, for example from a session that was a probe.
                self.probes.remove(&session);
                self.sessions.remove(&session);
                self.session(&session).opening = true;
                // The answer has the options as they are now.
                self.early
                    .retain(|(of, update)| *of != session || !sets_options(update));
                let answer = object(json!({ "sessionId": session }));
                self.opened(id, session, answer, &result, initial);
            }
            (
                Pending::Reopen {
                    session,
                    initial,
                    replay,
                },
                Ok(result),
            ) => {
                self.reopened(&session, replay);
                self.opened(id, session, Object::new(), &result, initial);
            }
            (
                Pending::Initial {
                    mut opening,
                    id,
                    value,
                },
                answer,
            ) => {
                // Like in v2, an initial value the agent does not take is ignored.
                if let Ok(result) = answer {
                    self.option_was_set(&opening.session, &id, &value, &result);
                }
                opening.initial.pop_front();
                self.advance(opening);
            }
            (Pending::Probe { client }, Ok(result)) => self.probed(id, client, &result),
            (Pending::Probe { client }, Err(error)) => {
                self.forward_error(client, error);
                self.release_early();
            }
            (
                Pending::SetOption {
                    session,
                    id: option,
                    value,
                },
                Ok(result),
            ) => {
                self.option_was_set(&session, &option, &value, &result);
                let options = self.session(&session).options.to_value();
                self.answer(Side::Client, id, json!({ "configOptions": options }));
            }
            (Pending::Forget { session }, Ok(result)) => {
                self.forget(&session);
                self.answer(Side::Client, id, result);
            }
            (
                Pending::Open { .. }
                | Pending::Reopen { .. }
                | Pending::Steer { .. }
                | Pending::SetOption { .. }
                | Pending::Forget { .. },
                Err(error),
            ) => {
                self.forward_error(id, error);
                self.release_early();
            }
        }
    }

    fn initialized(&mut self, id: RawJsonRpcId, params: Object, retried: bool, answer: Answer) {
        let result = match answer {
            // A strict v2 agent may refuse v1's fields.
            Err(error) if !retried && matches!(error.code, -32602 | -32600) => {
                return self.initialize(id, params, true);
            }
            Err(error) => return self.forward_error(id, error),
            Ok(result) => result,
        };
        if translate::is_v1(&result) {
            self.protocol = Protocol::V1;
            let (abilities, result) = translate::initialize_result(&result);
            self.abilities = abilities;
            self.answer(Side::Client, id, result);
        } else {
            self.protocol = Protocol::V2;
            self.answer(Side::Client, id, result);
        }
    }

    /// The end of a replay and the state of the session, which v2 says before the answer.
    fn reopened(&mut self, session: &str, replay: Replay) {
        if replay == Replay::Missing {
            let notice = json!({
                "sessionUpdate": "notice",
                "severity": "warning",
                "title": "Earlier messages are not shown",
                "description": "The agent goes on with this session, but cannot repeat it.",
            });
            self.update(session, notice);
        }
        if replay != Replay::Unwanted {
            self.update(session, json!({ "sessionUpdate": "replay_complete" }));
        }
        let state = self.session(session);
        state.speaking = None;
        let now = if state.turn.is_some() {
            "running"
        } else {
            "idle"
        };
        let update = json!({ "sessionUpdate": "state_update", "state": now });
        self.update(session, update);
    }

    fn opened(
        &mut self,
        client: RawJsonRpcId,
        session: String,
        mut answer: Object,
        result: &Value,
        initial: Vec<Value>,
    ) {
        self.session(&session).options = Options::read(result);
        if let Some(commands) = field(result, "availableCommands") {
            let commands = translate::commands(Some(commands));
            answer.insert("availableCommands".into(), commands);
        }
        if let Some(meta) = field(result, "_meta") {
            answer.insert("_meta".into(), meta.clone());
        }
        self.advance(Opening {
            client,
            session,
            answer,
            initial: initial.into(),
        });
    }

    /// Set the next initial option, or tell the client of the session.
    fn advance(&mut self, mut opening: Opening) {
        let takes_options = self.abilities.session("options");
        while let Some(entry) = opening.initial.front().cloned() {
            let id = entry["configId"].as_str().unwrap_or_default().to_owned();
            let value = entry["value"].clone();
            let options = &self.session(&opening.session).options;
            let missing = !takes_options || options.picker(&id).is_some();
            if missing && options.would_change(&id, &value) {
                let request = RawJsonRpcId::Str(self.make_id());
                self.set_option(request.clone(), &opening.session, &entry);
                let pending = Pending::Initial { opening, id, value };
                self.pending.insert(request, pending);
                return;
            }
            opening.initial.pop_front();
        }

        let Opening {
            client,
            session,
            mut answer,
            ..
        } = opening;
        let state = self.session(&session);
        state.opening = false;
        answer.insert("configOptions".into(), state.options.to_value());
        self.answer(Side::Client, client, Value::Object(answer));
        self.release_early();
    }

    fn option_was_set(&mut self, session: &str, id: &str, value: &Value, result: &Value) {
        let options = &mut self.session(session).options;
        match field(result, "configOptions") {
            Some(listed) if options.picker(id).is_none() => options.replace(Some(listed)),
            _ => options.set(id, value),
        }
    }

    fn probed(&mut self, request: RawJsonRpcId, client: RawJsonRpcId, result: &Value) {
        let options = Options::read(result).to_value();
        self.answer(
            Side::Client,
            client.clone(),
            json!({ "configOptions": options }),
        );
        let session = field(result, "sessionId").and_then(Value::as_str);
        // The agent's own `session/options` makes none.
        if let Some(session) = session.filter(|_| request != client) {
            self.probes.insert(session.to_owned());
            for name in ["close", "delete"] {
                if self.abilities.session(name) {
                    let params = object(json!({ "sessionId": session }));
                    self.own_request(&format!("session/{name}"), params, Pending::Ignore);
                }
            }
        }
        self.release_early();
    }

    fn agent_request(&mut self, id: RawJsonRpcId, method: &str, mut params: Object) {
        let mut session = text(&params, "sessionId");
        let refusal = match method {
            "session/request_permission" => json!({ "outcome": { "outcome": "cancelled" } }),
            "elicitation/create" => json!({ "action": "cancel" }),
            _ if method.starts_with("fs/") || method.starts_with("terminal/") => {
                let message = format!("This client does not offer {method}");
                return self.refuse(Side::Agent, id, ErrorCode::METHOD_NOT_FOUND, message);
            }
            _ => {
                let request =
                    RawJsonRpcMessage::request(method.to_owned(), Value::Object(params), id);
                let request = request.expect("an object is valid params");
                return self.outbox.push((Side::Client, request));
            }
        };

        // A question can belong to a request instead of a session.
        let mut probe = self.probes.contains(&session);
        let of_request = params
            .get("requestId")
            .and_then(|id| serde_json::from_value(id.clone()).ok());
        match of_request.and_then(|id| self.pending.get(&id)) {
            Some(Pending::Prompt { session: prompted }) => {
                session.clone_from(prompted);
                params.remove("requestId");
                params.insert("sessionId".into(), json!(session));
            }
            Some(Pending::Initial { opening, .. }) => {
                params.insert("requestId".into(), json!(opening.client));
            }
            Some(Pending::Probe { client }) if json!(client) != params["requestId"] => probe = true,
            _ => {}
        }
        if probe || self.is_cancelled(&session) {
            return self.answer(Side::Agent, id, refusal);
        }

        if method == "session/request_permission" {
            let mut call = object(params.remove("toolCall").unwrap_or_default());
            self.name_tool_call(&session, &mut call, false);
            translate::tool_call(&mut call);
            let tool = text(&call, "toolCallId");
            if !params.get("title").is_some_and(Value::is_string) {
                let title = call.get("title").cloned();
                let title = title.unwrap_or_else(|| json!("Permission required"));
                params.insert("title".into(), title);
            }
            params.insert(
                "subject".into(),
                json!({ "type": "tool_call", "toolCall": call }),
            );
            // Not every agent announces the call before it asks.
            let turn = self.session(&session).turn.as_mut();
            if let (Some(turn), false) = (turn, tool.is_empty()) {
                turn.tools.insert(tool);
            }
        } else {
            self.name_tool_call(&session, &mut params, false);
        }
        if !session.is_empty() {
            let question = Question { session, refusal };
            self.questions.insert(id.clone(), question);
        }
        let request = RawJsonRpcMessage::request(method.to_owned(), Value::Object(params), id);
        self.outbox
            .push((Side::Client, request.expect("an object is valid params")));
    }

    /// Whether the session's turn, or the one a subagent works for, is cancelled.
    fn is_cancelled(&self, session: &str) -> bool {
        let mut seen = HashSet::new();
        let mut next = Some(session);
        while let Some(session) = next.filter(|session| seen.insert(*session)) {
            let turn = self.sessions.get(session).and_then(|s| s.turn.as_ref());
            if turn.is_some_and(|turn| turn.cancelled) {
                return true;
            }
            next = self.parents.get(session).map(String::as_str);
        }
        false
    }

    fn agent_update(&mut self, mut params: Object) {
        let session = text(&params, "sessionId");
        let update = object(params.remove("update").unwrap_or_default());
        if self.probes.contains(&session) {
            return;
        }
        let reopening = self.pending.values().find_map(|pending| match pending {
            Pending::Reopen {
                session: of,
                replay,
                ..
            } if *of == session => Some(*replay),
            _ => None,
        });
        let running = self
            .sessions
            .get(&session)
            .is_some_and(|state| state.turn.is_some());
        if reopening == Some(Replay::Unwanted) && !running && is_past(&update) {
            return;
        }
        match self.sessions.get(&session) {
            // The answer that is still to come has the options.
            Some(state) if state.opening && sets_options(&update) => {
                self.take_options(&session, &update);
            }
            Some(state) if state.opening => self.early.push((session, update)),
            None if reopening.is_none() && self.is_opening() => self.early.push((session, update)),
            _ => self.translate_update(&session, update),
        }
    }

    /// Whether a session is being made whose ID is not known yet.
    fn is_opening(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::Open { .. } | Pending::Probe { .. }))
    }

    /// Pass on the updates that came before the client knew their session.
    fn release_early(&mut self) {
        for (session, update) in std::mem::take(&mut self.early) {
            self.agent_update(object(json!({ "sessionId": session, "update": update })));
        }
    }

    /// Whether the options are among those the session has, after taking them.
    fn take_options(&mut self, session: &str, update: &Object) -> bool {
        let update = Value::Object(update.clone());
        let options = &mut self.session(session).options;
        match field(&update, "currentModeId") {
            Some(mode) => options.set_mode(mode),
            None => {
                options.replace(field(&update, "configOptions"));
                true
            }
        }
    }

    fn translate_update(&mut self, session: &str, mut update: Object) {
        let kind = text(&update, "sessionUpdate");
        match kind.as_str() {
            "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
                let user = kind == "user_message_chunk";
                match &mut self.session(session).turn {
                    // The client has this message from us.
                    Some(turn) if user && !turn.begun => return,
                    Some(turn) => turn.begun = true,
                    None => {}
                }
                let id = self.name_message(session, &kind, &text(&update, "messageId"));
                update.insert("messageId".into(), json!(id));
            }
            "tool_call" | "tool_call_update" => {
                let new = self.name_tool_call(session, &mut update, kind == "tool_call");
                if new && kind == "tool_call" && !update.contains_key("status") {
                    update.insert("status".into(), json!("pending"));
                }
                translate::tool_call(&mut update);
                update.insert("sessionUpdate".into(), json!("tool_call_update"));
                let id = text(&update, "toolCallId");
                let state = self.session(session);
                state.speaking = None;
                if let Some(turn) = &mut state.turn {
                    turn.begun = true;
                    match update.get("status").and_then(Value::as_str) {
                        Some("completed" | "failed" | "cancelled") => {
                            turn.tools.remove(&id);
                        }
                        Some(_) => {
                            turn.tools.insert(id);
                        }
                        None => {}
                    }
                }
            }
            "plan" => {
                let entries = update.get("entries").cloned();
                let mut plan = object(json!({
                    "type": "items", "planId": "plan", "entries": entries.unwrap_or(json!([])),
                }));
                if let Some(meta) = update.get("_meta") {
                    plan.insert("_meta".into(), meta.clone());
                }
                update = object(json!({ "sessionUpdate": "plan_update", "plan": plan }));
            }
            "current_mode_update" | "config_option_update" => {
                if !self.take_options(session, &update) {
                    tracing::debug!(session, "ACP v1 agent switched to a mode it never listed");
                    return;
                }
                let options = self.session(session).options.to_value();
                update = object(json!({
                    "sessionUpdate": "config_option_update", "configOptions": options,
                }));
            }
            "available_commands_update" => {
                let commands = translate::commands(update.get("availableCommands"));
                update.insert("availableCommands".into(), commands);
            }
            "token_usage" => {
                if let Some(turn) = &mut self.session(session).turn {
                    turn.usage = true;
                }
            }
            "subagent_update" => {
                let child = text(&update, "sessionId");
                self.parents.insert(child, session.to_owned());
            }
            // The others are the same in both.
            _ => {}
        }
        self.update(session, update);
    }

    /// The v2 ID of the message a chunk belongs to.
    fn name_message(&mut self, session: &str, kind: &str, id: &str) -> String {
        let made = self.make_id();
        let state = self.session(session);
        // Only a replay has user messages that are not our prompts.
        let prompts = kind == "user_message_chunk" && state.turn.is_none();
        if id.is_empty() {
            match &state.speaking {
                Some((speaker, id)) if speaker == kind => return id.clone(),
                _ => {}
            }
            state.turns += u64::from(prompts);
            state.speaking = Some((kind.to_owned(), made.clone()));
            return made;
        }
        let same = state.speaking.as_ref().is_some_and(|(speaker, name)| {
            let name_of = state.names.get(&(kind.to_owned(), id.to_owned()));
            speaker == kind && name_of.is_some_and(|(_, known)| known == name)
        });
        if !same {
            state.turns += u64::from(prompts);
        }
        let name = state.name(kind, id, true, made).0;
        state.speaking = Some((kind.to_owned(), name.clone()));
        name
    }

    /// Give a tool call its v2 ID. True if this turn has not seen it before.
    fn name_tool_call(&mut self, session: &str, call: &mut Object, starts: bool) -> bool {
        let id = text(call, "toolCallId");
        if id.is_empty() {
            return false;
        }
        let made = self.make_id();
        let (name, new) = self.session(session).name("tool_call", &id, starts, made);
        call.insert("toolCallId".into(), json!(name));
        new
    }
}

impl Session {
    /// The v2 ID for one of the agent's. Some agents count from the start again in each turn, but
    /// in v2 the same ID is the same message or tool call.
    fn name(&mut self, kind: &str, id: &str, starts: bool, made: String) -> (String, bool) {
        let turn = self.turns;
        let key = (kind.to_owned(), id.to_owned());
        match self.names.get_mut(&key) {
            Some((of, name)) if *of == turn || !starts => (name.clone(), false),
            Some(known) => {
                *known = (turn, made.clone());
                (made, true)
            }
            None => {
                self.names.insert(key, (turn, id.to_owned()));
                (id.to_owned(), true)
            }
        }
    }
}

fn response_id(response: &RawJsonRpcResponse) -> &RawJsonRpcId {
    match response {
        RawJsonRpcResponse::Result { id, .. } | RawJsonRpcResponse::Error { id, .. } => id,
    }
}

fn params(params: Option<RawJsonRpcParams>) -> Object {
    object(params.map(RawJsonRpcParams::into_value).unwrap_or_default())
}

/// A text field, or an empty text.
fn text(object: &Object, name: &str) -> String {
    let text = object.get(name).and_then(Value::as_str);
    text.unwrap_or_default().to_owned()
}

/// Whether an update tells what was said or done, not how the session is now.
fn is_past(update: &Object) -> bool {
    matches!(
        update.get("sessionUpdate").and_then(Value::as_str),
        Some(
            "user_message_chunk"
                | "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call"
                | "tool_call_update"
                | "plan"
        )
    )
}

fn sets_options(update: &Object) -> bool {
    matches!(
        update.get("sessionUpdate").and_then(Value::as_str),
        Some("current_mode_update" | "config_option_update")
    )
}
