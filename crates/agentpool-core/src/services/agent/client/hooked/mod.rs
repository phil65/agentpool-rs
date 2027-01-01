//! The user's [hooks](crate::hooks) on the messages between client and agent, in both directions.
//!
//! [`Hooked`] wraps a transport like [`V1Compat`](super::v1_compat::V1Compat), and goes around it: so
//! the hooks see ACP v2 only. [`Relay`] has the state and decides, without waiting for anything: what
//! takes time (filters, commands) is handed out as a future and comes back as a [`Step`].
//!
//! Messages wait in lanes, one for each direction of a session, so that they stay in order and a hook
//! holds up nothing else. What belongs to no session goes by itself.
//!
//! Permission requests that the hooks let pass may be answered here too, see [`permissions`].

mod permissions;
mod state;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_client_protocol::{
    Agent, Channel, Client, ConnectTo, ConnectionDriver, Error, ErrorCode, RawJsonRpcId,
    RawJsonRpcMessage, TransportFrame,
};
use futures_util::future::{AbortHandle, BoxFuture, abortable};
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt as _, StreamExt as _};
use serde_json::{Value, json};

use super::between::{Side, between};
use crate::hooks::{Answer, Hook, HookFile, ProgramRunner, Recent, first_match};
use crate::services::agent::messages::HookSetup;
pub use permissions::{Permit, Permits};
use permissions::{Started, Yes};
use state::State;

type Hooks = Arc<[Arc<Hook>]>;

/// A transport to an ACP v2 agent, with the user's hooks on all its messages.
pub(super) struct Hooked<T> {
    pub(super) transport: T,
    pub(super) hooks: Option<HookSetup>,
}

impl<T: ConnectTo<Client>> ConnectTo<Client> for Hooked<T> {
    async fn connect_to(self, client: impl ConnectTo<Agent>) -> Result<(), Error> {
        let (channel, driver) = ConnectTo::<Client>::into_channel_and_future(self);
        match driver {
            Some(driver) => smol::future::race(client.connect_to(channel), driver).await,
            None => client.connect_to(channel).await,
        }
    }

    fn into_channel_and_future(self) -> (Channel, Option<ConnectionDriver>) {
        match self.hooks {
            None => self.transport.into_channel_and_future(),
            Some(setup) => between(self.transport, |client, agent| {
                carry(client, agent, Relay::new(setup))
            }),
        }
    }
}

/// Carry the messages between both sides until both have closed.
async fn carry(client: Channel, agent: Channel, mut relay: Relay) {
    let (mut to_client, mut to_agent) = (Some(client.tx), Some(agent.tx));
    let (mut from_client, mut from_agent) = (client.rx.fuse(), agent.rx.fuse());
    let mut working = FuturesUnordered::new();
    while to_client.is_some() || to_agent.is_some() {
        futures_util::select_biased! {
            done = working.select_next_some() => relay.go_on(done),
            frame = from_client.next() => match frame {
                Some(frame) => relay.take(Side::Client, frame),
                None => relay.side_closed(Side::Client),
            },
            frame = from_agent.next() => match frame {
                Some(frame) => relay.take(Side::Agent, frame),
                None => relay.side_closed(Side::Agent),
            },
        }
        for (to, frame) in relay.outbox.drain(..) {
            let channel = match to {
                Side::Client => &to_client,
                Side::Agent => &to_agent,
            };
            if let Some(channel) = channel {
                // A side that is gone also closes its queue to us.
                let _ = channel.unbounded_send(frame);
            }
        }
        match relay.closed.take() {
            Some(Side::Client) => to_agent = None,
            Some(Side::Agent) => to_client = None,
            None => {}
        }
        working.extend(relay.work.drain(..));
    }
}

/// Messages that must stay in order.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Lane {
    /// Those of a session from one side.
    Session(Side, String),
    /// Notifications from one side that belong to no session.
    Rest(Side),
    /// A message that nothing has to wait for.
    Alone(u64),
}

/// A message on its way.
struct Item {
    from: Side,
    message: RawJsonRpcMessage,
    /// What the hooks get; `None` if they don't look at it.
    input: Option<Value>,
    hooks: Hooks,
    /// If it asks for a permission that may be given without the user.
    yes: Option<Yes>,
    /// It has already gone on: the hooks see it, but can't hold or change it.
    gone: bool,
    /// The turn it belongs to, which a hook can cancel.
    turn: Option<u64>,
}

impl Item {
    fn session(&self) -> Option<String> {
        let session = self.input.as_ref()?["session"]["id"].as_str();
        session.map(str::to_owned)
    }

    fn request(&self) -> Option<(&RawJsonRpcId, &str)> {
        match &self.message {
            RawJsonRpcMessage::Request(request) => Some((&request.id, &request.method)),
            _ => None,
        }
    }

    /// Whether it is refused if its turn is cancelled, as nobody waits for more: a question of the
    /// agent, or a prompt.
    fn ends_with_turn(&self) -> bool {
        let request = self.request();
        request.is_some_and(|(_, method)| self.from == Side::Agent || method == "session/prompt")
    }
}

/// The hooks look at one message, others wait behind it.
struct Busy {
    item: Item,
    session: Option<String>,
    /// Whether a command holds it.
    held: Arc<AtomicBool>,
    abort: AbortHandle,
    waiting: VecDeque<Item>,
}

/// What came of the hooks looking at a message.
enum Step {
    /// This one fired and need not be waited for. The next ones are still to look at the message,
    /// which may be changed.
    Beside {
        index: usize,
        input: Value,
        changed: Option<RawJsonRpcMessage>,
        yes: Option<Yes>,
    },
    /// The permission is given, as the user has set it.
    Allow(Yes),
    /// The message goes on, changed or as it was.
    Pass(Option<RawJsonRpcMessage>),
    /// The answer to the request, which does not go on.
    Answer(Result<Value, Error>),
    /// End what the agent is doing.
    Cancel,
}

/// A command that nobody waits for.
struct Aside {
    hook: Arc<Hook>,
    input: Value,
    session: Option<String>,
    turn: Option<u64>,
}

/// Where such commands wait for each other: those of a hook run one after the other in a session.
type AsideKey = (String, Option<String>);

/// Something that took time.
enum Done {
    Step(Lane, Box<Step>),
    Aside(AsideKey, Option<String>, Option<u64>, bool),
    /// It was ended, and what it was for is settled.
    Ended,
}

struct Relay {
    hooks: HookFile,
    recent: Option<Recent>,
    runner: Option<ProgramRunner>,
    state: State,
    /// `None` for an agent without a profile.
    started: Option<Arc<Started>>,
    lanes: HashMap<Lane, Busy>,
    /// What waits behind the command that runs.
    asides: HashMap<AsideKey, VecDeque<Aside>>,
    count: u64,
    outbox: Vec<(Side, TransportFrame)>,
    /// This side has no more messages.
    closed: Option<Side>,
    work: Vec<BoxFuture<'static, Done>>,
}

impl Relay {
    fn new(setup: HookSetup) -> Self {
        let agent = json!({ "id": setup.agent_id, "name": setup.agent_name });
        let agents = setup.agents;
        let started = setup.agent_id.zip(setup.target);
        let started = started.map(|(id, target)| Started { agents, id, target });
        Self {
            hooks: HookFile::new(setup.file),
            recent: setup.recent,
            runner: setup.runner,
            state: State::new(agent, setup.permits),
            started: started.map(Arc::new),
            lanes: HashMap::new(),
            asides: HashMap::new(),
            count: 0,
            outbox: Vec::new(),
            closed: None,
            work: Vec::new(),
        }
    }

    fn take(&mut self, from: Side, frame: TransportFrame) {
        match frame {
            TransportFrame::Single(message) => self.message(from, message),
            malformed => self.outbox.push((from.other(), malformed)),
        }
    }

    fn message(&mut self, from: Side, message: RawJsonRpcMessage) {
        let hooks = Arc::clone(self.hooks.hooks());
        let about = self.state.about(from, &message);
        let is_wanted = !hooks.is_empty() || self.recent.is_some();
        let input = self.state.arrived(from, &message, &about, is_wanted);
        if let (Some(recent), Some(input)) = (&self.recent, &input) {
            recent.add(input, chunk_of(input));
        }
        let session = about.session.as_deref();
        let turn = session.and_then(|session| self.state.turn_of(session, &message));
        let mut item = Item {
            from,
            message,
            input: input.filter(|_| !hooks.is_empty()),
            yes: None,
            hooks,
            gone: false,
            turn,
        };
        item.yes = self.yes_to(&item);
        // These two can't wait: they are about what may be held here.
        if let RawJsonRpcMessage::Notification(notification) = &item.message {
            match &*notification.method {
                "session/cancel" if from == Side::Client => {
                    self.outbox.push(frame(Side::Agent, item.message.clone()));
                    if let Some(session) = &about.session {
                        self.end_holds(session);
                    }
                    item.gone = true;
                }
                "$/cancel_request" => {
                    if !self.withdraw(from, about.cancels.as_ref()) {
                        self.outbox.push(frame(from.other(), item.message.clone()));
                    }
                    item.gone = true;
                }
                _ => {}
            }
        }
        let is_notification = matches!(item.message, RawJsonRpcMessage::Notification(_));
        let lane = match about.session {
            Some(session) if !item.gone => Lane::Session(from, session),
            None if is_notification && !item.gone => Lane::Rest(from),
            _ => {
                self.count += 1;
                Lane::Alone(self.count)
            }
        };
        match self.lanes.get_mut(&lane) {
            Some(busy) => busy.waiting.push_back(item),
            None => self.start(lane, item, VecDeque::new()),
        }
    }

    /// The answer to `item` if it can be allowed as things are now, all but what the file of the agents says.
    fn yes_to(&mut self, item: &Item) -> Option<Yes> {
        let is_same = Arc::ptr_eq(self.hooks.hooks(), &item.hooks) && self.hooks.is_whole();
        let is_agents = is_same && item.from == Side::Agent;
        is_agents.then(|| Yes::to(&item.message, &self.state, self.started.as_ref()))?
    }

    /// Have the hooks look at `item` and see what is allowed, or let it pass if there is neither, and then the
    /// next ones.
    fn start(&mut self, lane: Lane, mut item: Item, mut waiting: VecDeque<Item>) {
        while item.input.is_none() && item.yes.is_none() {
            self.pass(item);
            match waiting.pop_front() {
                Some(next) => item = next,
                None => return,
            }
        }
        let session = item.session();
        let input = item.input.take().unwrap_or_default();
        let yes = item.yes.take();
        let held = Arc::new(AtomicBool::new(false));
        let abort = self.look(&lane, &item, Look::new(input, yes), &held);
        let busy = Busy {
            item,
            session,
            held,
            abort,
            waiting,
        };
        self.lanes.insert(lane, busy);
    }

    fn look(
        &mut self,
        lane: &Lane,
        item: &Item,
        look: Look,
        held: &Arc<AtomicBool>,
    ) -> AbortHandle {
        let (hooks, held, lane) = (Arc::clone(&item.hooks), Arc::clone(held), lane.clone());
        let (looking, abort) = abortable(look.run(hooks, held, item.gone, self.runner.clone()));
        let done =
            looking.map(|step| step.map_or(Done::Ended, |step| Done::Step(lane, Box::new(step))));
        self.work.push(done.boxed());
        abort
    }

    fn go_on(&mut self, done: Done) {
        match done {
            Done::Ended => {}
            Done::Aside(key, session, turn, cancel) => {
                if cancel && let Some(session) = session {
                    self.cancel_turn(&session, turn);
                }
                let next = self
                    .asides
                    .get_mut(&key)
                    .and_then(|waiting| waiting.pop_front());
                match next {
                    Some(aside) => self.run_aside(key, aside),
                    None => drop(self.asides.remove(&key)),
                }
            }
            Done::Step(lane, step) => self.step(lane, *step),
        }
    }

    fn step(&mut self, lane: Lane, step: Step) {
        let Some(mut busy) = self.lanes.remove(&lane) else {
            return;
        };
        match step {
            Step::Beside {
                index,
                input,
                changed,
                yes,
            } => {
                let aside = Aside {
                    hook: Arc::clone(&busy.item.hooks[index]),
                    input: input.clone(),
                    session: busy.session.clone(),
                    turn: busy.item.turn,
                };
                let key = (aside.hook.config.id.clone(), aside.session.clone());
                match self.asides.get_mut(&key) {
                    Some(waiting) => waiting.push_back(aside),
                    None => {
                        self.asides.insert(key.clone(), VecDeque::new());
                        self.run_aside(key, aside);
                    }
                }
                let next = Look {
                    start: index + 1,
                    input: without_match(input),
                    changed,
                    yes,
                };
                busy.abort = self.look(&lane, &busy.item, next, &busy.held);
                self.lanes.insert(lane, busy);
                return;
            }
            Step::Pass(changed) => {
                if let Some(changed) = changed {
                    busy.item.message = changed;
                }
                self.pass(busy.item);
            }
            Step::Allow(yes) => match self.yes_to(&busy.item).and_then(|now| now.give(&yes)) {
                Some(result) => {
                    // The client learns of the tool call what the question would have told.
                    let known = call_of(&busy.item.message);
                    self.outbox.extend(known.map(|it| frame(Side::Client, it)));
                    self.answer(&busy.item, Ok(result));
                }
                None => self.pass(busy.item),
            },
            Step::Answer(result) => self.answer(&busy.item, result),
            Step::Cancel => {
                let session = busy.session.as_deref();
                if session.is_some_and(|session| self.cancel_turn(session, busy.item.turn)) {
                    busy.waiting = self.refuse_waiting(busy.waiting);
                }
                self.settle(busy.item);
            }
        }
        if let Some(next) = busy.waiting.pop_front() {
            self.start(lane, next, busy.waiting);
        }
    }

    fn run_aside(&mut self, key: AsideKey, aside: Aside) {
        let Aside {
            hook,
            input,
            session,
            turn,
        } = aside;
        let runner = self.runner.clone();
        let run = async move {
            let answer = hook.run(&input, runner.as_ref()).await;
            let (outcome, went_wrong) = match &answer {
                Ok(Answer::Cancel) => ("cancelled the turn", false),
                Ok(_) => ("ran", false),
                Err(error) => (error.as_str(), true),
            };
            hook.report(&input, outcome, went_wrong);
            Done::Aside(key, session, turn, matches!(answer, Ok(Answer::Cancel)))
        };
        self.work.push(run.boxed());
    }

    /// Let a message go on to the other side.
    fn pass(&mut self, item: Item) {
        if item.gone {
            return;
        }
        self.state.passed(item.from, &item.message);
        self.outbox.push(frame(item.from.other(), item.message));
    }

    /// Answer a request in place of the other side.
    fn answer(&mut self, item: &Item, result: Result<Value, Error>) {
        if let Some((id, _)) = item.request() {
            let response = RawJsonRpcMessage::response(id.clone(), result);
            self.outbox.push(frame(item.from, response));
        }
    }

    /// Settle a message that a hook held when its turn was cancelled.
    fn settle(&mut self, item: Item) {
        if !item.ends_with_turn() {
            return self.pass(item);
        }
        let is_permission = item
            .request()
            .is_some_and(|(_, method)| method == "session/request_permission");
        let refused = match is_permission {
            true => Ok(json!({ "outcome": { "outcome": "cancelled" } })),
            false => Err(Error::request_cancelled()),
        };
        self.answer(&item, refused);
    }

    /// Refuse those of `waiting` that end with the turn, and return the others.
    fn refuse_waiting(&mut self, waiting: VecDeque<Item>) -> VecDeque<Item> {
        let (refused, others): (VecDeque<_>, _) =
            waiting.into_iter().partition(Item::ends_with_turn);
        for item in refused {
            self.settle(item);
        }
        others
    }

    /// Cancel `turn` of a session for a hook, unless it is over. Says whether it did. If no turn is
    /// known, the agent may still work, and to cancel nothing does no harm.
    fn cancel_turn(&mut self, session: &str, turn: Option<u64>) -> bool {
        if self.state.turn(session) != turn {
            return false;
        }
        let params = json!({ "sessionId": session });
        let cancel = RawJsonRpcMessage::notification("session/cancel".into(), params);
        let cancel = cancel.expect("an object is valid params");
        self.outbox.push(frame(Side::Agent, cancel));
        self.end_holds(session);
        true
    }

    /// The turn of a session is cancelled: end the hooks that hold it, and settle what they held.
    fn end_holds(&mut self, session: &str) {
        self.state.cancelled(session);
        for from in [Side::Client, Side::Agent] {
            let lane = Lane::Session(from, session.to_owned());
            let Some(mut busy) = self.lanes.remove(&lane) else {
                continue;
            };
            let mut waiting = self.refuse_waiting(std::mem::take(&mut busy.waiting));
            // The hooks may only be looking at it: then nothing holds it.
            if !busy.item.ends_with_turn() && !busy.held.load(Ordering::Relaxed) {
                busy.waiting = waiting;
                self.lanes.insert(lane, busy);
                continue;
            }
            busy.abort.abort();
            self.settle(busy.item);
            if let Some(next) = waiting.pop_front() {
                self.start(lane, next, waiting);
            }
        }
    }

    /// `from` does not want an answer to its request any more. If that is still here, it is refused,
    /// and the other side never hears of it. Says whether it was.
    fn withdraw(&mut self, from: Side, id: Option<&RawJsonRpcId>) -> bool {
        let Some(id) = id else {
            return false;
        };
        let is_it =
            |item: &Item| item.from == from && item.request().is_some_and(|(it, _)| it == id);
        let lane = self
            .lanes
            .iter()
            .find(|(_, busy)| is_it(&busy.item) || busy.waiting.iter().any(is_it));
        let Some(lane) = lane.map(|(lane, _)| lane.clone()) else {
            return false;
        };
        let mut busy = self.lanes.remove(&lane).expect("found above");
        let refused = Err(Error::request_cancelled());
        if is_it(&busy.item) {
            busy.abort.abort();
            self.answer(&busy.item, refused);
            if let Some(next) = busy.waiting.pop_front() {
                self.start(lane, next, busy.waiting);
            }
        } else {
            let at = busy.waiting.iter().position(is_it);
            if let Some(item) = at.and_then(|at| busy.waiting.remove(at)) {
                self.answer(&item, refused);
            }
            self.lanes.insert(lane, busy);
        }
        true
    }

    /// No more comes from this side, and its last messages must not be lost: what is still here goes
    /// on as it is. But not its requests, as nobody is there for the answers.
    fn side_closed(&mut self, from: Side) {
        let lanes = self.lanes.extract_if(|_, busy| busy.item.from == from);
        for (_, busy) in lanes.collect::<Vec<_>>() {
            busy.abort.abort();
            for item in std::iter::once(busy.item).chain(busy.waiting) {
                if item.request().is_none() {
                    self.pass(item);
                }
            }
        }
        self.closed = Some(from);
    }
}

fn frame(to: Side, message: RawJsonRpcMessage) -> (Side, TransportFrame) {
    (to, TransportFrame::Single(message))
}

/// What the message in `input` is one of many chunks of.
fn chunk_of(input: &Value) -> Option<String> {
    let update = &input["message"]["params"]["update"];
    let kind = update["sessionUpdate"].as_str()?;
    let ids = [&update["messageId"], &update["toolCallId"]];
    kind.ends_with("_chunk")
        .then(|| format!("{kind} {} {}", ids[0], ids[1]))
}

/// Where the hooks are with a message.
struct Look {
    /// The next hook.
    start: usize,
    input: Value,
    changed: Option<RawJsonRpcMessage>,
    /// Gone once a hook has failed: it could have been the one to refuse.
    yes: Option<Yes>,
}

impl Look {
    fn new(input: Value, yes: Option<Yes>) -> Self {
        Self {
            start: 0,
            input,
            changed: None,
            yes,
        }
    }

    /// Have the hooks look at the message one after the other, until one ends that or need not be
    /// waited for.
    async fn run(
        self,
        hooks: Hooks,
        held: Arc<AtomicBool>,
        gone: bool,
        runner: Option<ProgramRunner>,
    ) -> Step {
        let Self {
            mut start,
            input,
            mut changed,
            mut yes,
        } = self;
        let mut input = Arc::new(input);
        loop {
            let (found, has_failed) = first_match(&hooks, start, &input).await;
            yes = yes.filter(|_| !has_failed);
            let Some((index, matched)) = found else {
                break;
            };
            start = index + 1;
            let hook = &hooks[index];
            let mut with_match = Arc::unwrap_or_clone(input);
            with_match["match"] = matched;

            if !gone && hook.config.set.is_some() {
                let (outcome, went_wrong) = match hook.change(&with_match).await {
                    Ok(Some(new)) => replace(&mut with_match, &mut changed, new),
                    Ok(None) => ("left the message as it was", false),
                    Err(_) => ("did not change the message: its `set` failed", true),
                };
                hook.report(&with_match, outcome, went_wrong);
                yes = yes.filter(|_| !went_wrong);
            }
            if hook.config.run.is_some() || hook.config.program.is_some() {
                if gone || !hook.config.wait {
                    return Step::Beside {
                        index,
                        input: with_match,
                        changed,
                        yes,
                    };
                }
                held.store(true, Ordering::Relaxed);
                let answer = hook.run(&with_match, runner.as_ref()).await;
                held.store(false, Ordering::Relaxed);
                let lets_go_on = matches!(answer, Ok(Answer::GoOn | Answer::Allow));
                yes = yes.filter(|_| lets_go_on);
                let end = follow(hook, answer, &mut with_match, &mut changed);
                if let Some(end) = end {
                    return end;
                }
            }
            input = Arc::new(without_match(with_match));
        }
        // One that was changed is not the one that was looked at.
        if let Some(yes) = yes.filter(|_| changed.is_none())
            && yes.is_allowed().await
        {
            return Step::Allow(yes);
        }
        Step::Pass(changed)
    }
}

/// Do as the command of a hook says, if that is for this message. Returns what ends it here.
fn follow(
    hook: &Hook,
    answer: Result<Answer, String>,
    input: &mut Value,
    changed: &mut Option<RawJsonRpcMessage>,
) -> Option<Step> {
    const GO_ON: &str = "let the message go on";
    let message = &input["message"];
    let is_request = message.get("id").is_some() && message.get("method").is_some();
    let (outcome, went_wrong, end) = match answer {
        Err(error) => {
            hook.report(input, &error, true);
            return None;
        }
        Ok(Answer::GoOn) => (GO_ON, false, None),
        Ok(Answer::Cancel) => ("cancelled the turn", false, Some(Step::Cancel)),
        Ok(Answer::Message(new)) => {
            let (outcome, went_wrong) = replace(input, changed, new);
            (outcome, went_wrong, None)
        }
        Ok(Answer::Allow) => match choose(message, "allow_once") {
            Some(chosen) => ("allowed it", false, Some(Step::Answer(Ok(chosen)))),
            None => (GO_ON, false, None),
        },
        Ok(Answer::Deny(_) | Answer::Result(_)) if !is_request => {
            ("can't answer: the message is not a request", true, None)
        }
        Ok(Answer::Result(result)) => {
            let answer = Step::Answer(Ok(result));
            ("answered the request", false, Some(answer))
        }
        Ok(Answer::Deny(reason)) => {
            let answer = Step::Answer(deny(message, &hook.config.id, reason));
            ("denied it", false, Some(answer))
        }
    };
    hook.report(input, outcome, went_wrong);
    end
}

/// Put `new` in the place of the message in `input`, if it is one of the same kind. It keeps the ID:
/// the other side knows the request by that. Says how it went, and whether that is wrong.
fn replace(
    input: &mut Value,
    changed: &mut Option<RawJsonRpcMessage>,
    mut new: Value,
) -> (&'static str, bool) {
    let old = &input["message"];
    let same_kind = new.is_object() && old.get("method").is_some() == new.get("method").is_some();
    if same_kind && let Some(fields) = new.as_object_mut() {
        fields.insert("jsonrpc".into(), "2.0".into());
        match old.get("id") {
            Some(id) => fields.insert("id".into(), id.clone()),
            None => fields.remove("id"),
        };
        if let Ok(message) = serde_json::from_value(new.clone()) {
            input["message"] = new;
            *changed = Some(message);
            return ("changed the message", false);
        }
    }
    ("did not change the message: it gave another kind", true)
}

fn without_match(mut input: Value) -> Value {
    if let Some(input) = input.as_object_mut() {
        input.remove("match");
    }
    input
}

/// The answer to a permission request with the option of this kind, if `message` is one and has it.
fn choose(message: &Value, kind: &str) -> Option<Value> {
    if message["method"] != "session/request_permission" {
        return None;
    }
    let options = message["params"]["options"].as_array()?;
    let option = options.iter().find(|option| option["kind"] == kind)?;
    Some(json!({ "outcome": { "outcome": "selected", "optionId": option["optionId"] } }))
}

/// The tool call that a permission request is about, as an update of it.
fn call_of(message: &RawJsonRpcMessage) -> Option<RawJsonRpcMessage> {
    let params = state::params(message)?;
    let mut call = params.get("subject")?["toolCall"].clone();
    call.as_object_mut()?
        .insert("sessionUpdate".into(), "tool_call_update".into());
    let params = json!({ "sessionId": params.get("sessionId"), "update": call });
    RawJsonRpcMessage::notification("session/update".into(), params).ok()
}

/// The answer that refuses a request.
fn deny(message: &Value, hook: &str, reason: Option<String>) -> Result<Value, Error> {
    if message["method"] == "session/request_permission" {
        let refused = || json!({ "outcome": { "outcome": "cancelled" } });
        return Ok(choose(message, "reject_once").unwrap_or_else(refused));
    }
    let reason = reason.map_or(String::new(), |reason| format!(": {reason}"));
    let message = format!("Refused by the hook `{hook}`{reason}");
    Err(Error::new(ErrorCode::INVALID_REQUEST, message))
}
