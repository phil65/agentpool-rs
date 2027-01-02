//! What a prompt has brought besides its text: what it has used, what was allowed for it, and the pictures
//! and sound. The prompt has it from the start, so that nobody has to ask the session, where other prompts run before and after.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use agentpool_core::services::agent::{
    AgentEvent, CostInfo, FieldPatch, Permit, TokenUsageBreakdown, format_tokens,
};
use agentpool_core::thread::{AcpThread, ThreadEntry, ToolCallEntry};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value, json};

use crate::media::{self, Unsaved};
use crate::prompts::start_of;

/// So much is held of what tools have returned, the last ones, and so many bytes together.
const HELD: usize = 10;
const HELD_BYTES: usize = 40_000_000;

/// The field that says so, wherever a prompt is described.
pub const PERMISSIONS_ALLOWED: &str = "permissions_allowed";

#[derive(Clone, Default)]
pub struct Shared(Arc<Mutex<Record>>);

impl Shared {
    /// Of a prompt that `asks` the user for permissions, whatever they have set for the agent.
    pub fn new(asks: bool) -> Self {
        let record = Record {
            asks,
            ..Record::default()
        };
        Self(Arc::new(Mutex::new(record)))
    }

    pub fn lock(&self) -> MutexGuard<'_, Record> {
        self.0.lock().expect("record of a prompt")
    }
}

#[derive(Default)]
pub struct Record {
    /// Where its entries begin in the session, once the agent gets it.
    start: Option<usize>,
    pub usage: Usage,
    /// Resolved for the trace even when the prompt fails or is cancelled.
    pub session: Option<String>,
    pub model: Option<String>,
    pub breakdown: TokenUsageBreakdown,
    /// See [`Shared::new`].
    asks: bool,
    /// Of each of its turns.
    permits: Vec<Arc<Permit>>,
    /// From tool calls, with their ID, the newest last.
    held: VecDeque<(String, Arc<[u8]>)>,
    /// How many of a tool call are no longer held.
    gone: BTreeMap<String, usize>,
}

/// The tool call in `entries`. Of a file that was only read, the caller can have the file.
fn find_call<'a>(entries: &'a [ThreadEntry], id: &str) -> Option<&'a ToolCallEntry> {
    let call = entries.iter().rev().find_map(|entry| match entry {
        ThreadEntry::ToolCall(call) if call.id == id => Some(call),
        _ => None,
    });
    call.filter(|call| call.kind.as_deref() != Some("read"))
}

impl Record {
    /// For its next turn.
    pub fn permit(&mut self) -> Arc<Permit> {
        let permit = Arc::new(Permit::new(self.asks));
        self.permits.push(Arc::clone(&permit));
        permit
    }

    pub fn asks(&self) -> bool {
        self.asks
    }

    /// From now on the user is asked.
    pub fn ask(&mut self) {
        self.asks = true;
        self.permits.iter().for_each(|permit| permit.ask());
    }

    /// How many permission requests were allowed as the user has set it, also of subagents.
    pub fn allowed(&self) -> usize {
        self.permits.iter().map(|permit| permit.allowed()).sum()
    }

    /// What there is to say while it runs. Nothing if there is nothing yet.
    pub fn describe(&self) -> Map<String, Value> {
        let usage = self.usage.describe().map(|usage| ("usage", usage));
        let allowed = self.allowed();
        let allowed = (allowed > 0).then(|| (PERMISSIONS_ALLOWED, json!(allowed)));
        let fields = usage.into_iter().chain(allowed);
        fields.map(|(name, value)| (name.into(), value)).collect()
    }

    /// Its first turn begins, or another one that belongs to it.
    pub fn begin(&mut self, thread: &AcpThread) {
        if self.start.is_none() {
            self.start = Some(thread.entries().len());
            if let Some(told) = thread.usage() {
                self.usage.context = known(&told.used);
                self.usage.context_size = known(&told.size);
                self.usage.session_cost = told.cost.as_ref().and_then(cost);
            }
        }
    }

    /// Those of the prompt, not of what still runs of an earlier one.
    fn entries<'a>(&self, thread: &'a AcpThread) -> &'a [ThreadEntry] {
        let start = self.start.unwrap_or(usize::MAX);
        thread.entries().get(start..).unwrap_or_default()
    }

    /// Follow the session (not its subagents) while the prompt runs there.
    pub fn follow(&mut self, event: &AgentEvent, thread: &AcpThread) {
        match event {
            AgentEvent::UsageUpdated {
                used,
                size,
                cost: new,
                ..
            } => {
                patch(&mut self.usage.context, used, known);
                patch(&mut self.usage.context_size, size, known);
                patch(&mut self.usage.session_cost, new, cost);
            }
            AgentEvent::TokenUsage(new) => {
                self.breakdown.accumulate(new);
                self.usage.tokens = known(&self.breakdown.total_tokens);
            }
            // Its content is replaced.
            AgentEvent::ToolCallUpdate {
                id,
                blocks: FieldPatch::Set(_) | FieldPatch::Clear,
                ..
            } => {
                self.held.retain(|(call, _)| call != id);
                self.gone.remove(id);
            }
            AgentEvent::ToolCallMedia { id, data }
                if find_call(self.entries(thread), id).is_some() =>
            {
                let data = data.iter().filter_map(|data| BASE64.decode(data).ok());
                data.for_each(|bytes| self.hold(id, bytes.into()));
            }
            _ => {}
        }
    }

    fn hold(&mut self, call: &str, bytes: Arc<[u8]>) {
        self.held.retain(|(_, held)| *held != bytes);
        self.held.push_back((call.to_owned(), bytes));
        let size =
            |held: &VecDeque<(_, Arc<[u8]>)>| held.iter().map(|(_, b)| b.len()).sum::<usize>();
        while self.held.len() > HELD || size(&self.held) > HELD_BYTES {
            if let Some((call, _)) = self.held.pop_front() {
                *self.gone.entry(call).or_default() += 1;
            }
        }
    }

    /// At its end, what the agent has shown in its answer, then what else its tools have returned, and how
    /// much of that is left out. Only now it is known what a call was, and whether it was allowed.
    pub fn take_media(&mut self, thread: &AcpThread) -> (Vec<Unsaved>, usize) {
        let entries = self.entries(thread);
        let returned = |id| find_call(entries, id).filter(|call| call.status == "completed");
        let mut media = media::of(entries);
        let held = std::mem::take(&mut self.held);
        for (id, bytes) in &held {
            if let Some(call) = returned(id)
                && media.iter().all(|(other, _)| other != bytes)
            {
                let title = start_of(&call.title.replace(char::is_control, " "));
                media.push((Arc::clone(bytes), Some(title)));
            }
        }
        let gone = self.gone.iter().filter(|(id, _)| returned(id).is_some());
        (media, gone.map(|(_, count)| count).sum())
    }
}

/// What was used, as far as the agent has told it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    /// Tokens in the context of the session, and how many it can have.
    context: Option<u64>,
    context_size: Option<u64>,
    /// By the prompt, of all calls of the model together.
    tokens: Option<u64>,
    /// Of the session, with its currency. Agents tell it at the end of a turn.
    session_cost: Option<(f64, String)>,
}

/// Antigravity tells a 0 before the first prompt, and the core has one for what was not told.
fn known(tokens: &u64) -> Option<u64> {
    (*tokens > 0).then_some(*tokens)
}

/// Sums of prices are full of rounding errors.
fn cost(cost: &CostInfo) -> Option<(f64, String)> {
    let amount = (cost.amount * 1e6).round() / 1e6;
    Some((amount, cost.currency.clone()))
}

fn patch<T, U>(field: &mut Option<U>, new: &FieldPatch<T>, told: impl Fn(&T) -> Option<U>) {
    match new {
        FieldPatch::Set(new) => *field = told(new),
        FieldPatch::Clear => *field = None,
        FieldPatch::Unchanged => {}
    }
}

impl Usage {
    /// `None` if the agent tells nothing.
    pub fn describe(&self) -> Option<Value> {
        let mut fields = Map::new();
        for (name, tokens) in [
            ("context", self.context),
            ("context_size", self.context_size),
            ("tokens", self.tokens),
        ] {
            if let Some(tokens) = tokens {
                fields.insert(name.into(), json!(tokens));
            }
        }
        if let Some((amount, currency)) = &self.session_cost {
            fields.insert("session_cost".into(), json!(amount));
            fields.insert("currency".into(), json!(currency));
        }
        (!fields.is_empty()).then_some(Value::Object(fields))
    }
}

impl std::fmt::Display for Usage {
    /// Nothing if the agent tells nothing.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();
        match (self.context, self.context_size) {
            (Some(used), Some(size)) => {
                let percent = (used as f64 / size as f64 * 100.0).round();
                let (used, size) = (format_tokens(used), format_tokens(size));
                parts.push(format!("context {used} of {size} ({percent} %)"));
            }
            (Some(used), None) => parts.push(format!("context {}", format_tokens(used))),
            _ => {}
        }
        if let Some(tokens) = self.tokens {
            parts.push(format!("{} tokens by this prompt", format_tokens(tokens)));
        }
        if let Some((amount, currency)) = &self.session_cost {
            parts.push(format!("session cost {amount} {currency}"));
        }
        f.write_str(&parts.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use agentpool_core::services::agent::ToolCallBlock;

    use super::*;

    /// A session and the prompt in it.
    struct Session(AcpThread, Record);

    impl Session {
        fn new() -> Self {
            let mut session = Self(AcpThread::new(), Record::default());
            session.1.begin(&session.0);
            session
        }

        fn tell(&mut self, event: &AgentEvent) {
            self.1.follow(event, &self.0);
            self.0.apply_event(event);
        }

        /// `media` replaces what the call had, if there is any said of it.
        fn call(&mut self, id: &str, kind: Option<&str>, status: &str, media: Option<&[&[u8]]>) {
            let kind = kind.map_or(FieldPatch::Unchanged, |kind| FieldPatch::Set(kind.into()));
            self.tell(&AgentEvent::ToolCallUpdate {
                id: id.into(),
                title: FieldPatch::Set(format!("The\n{id}")),
                name: None,
                kind,
                status: FieldPatch::Set(status.into()),
                blocks: match media {
                    None => FieldPatch::Unchanged,
                    Some([]) => FieldPatch::Clear,
                    Some(_) => FieldPatch::Set(vec![ToolCallBlock::Text("[image]".into())]),
                },
                locations: FieldPatch::Unchanged,
                raw_input: FieldPatch::Unchanged,
                raw_output: FieldPatch::Unchanged,
                cancellable: FieldPatch::Unchanged,
            });
            if let Some(media @ [_, ..]) = media {
                let data = media.iter().map(|bytes| BASE64.encode(bytes)).collect();
                let id = id.into();
                self.tell(&AgentEvent::ToolCallMedia { id, data });
            }
        }

        /// The first byte of each and what it is from, and how many are left out.
        fn found(&mut self) -> (Vec<(u8, String)>, usize) {
            let (media, left_out) = self.1.take_media(&self.0);
            let media = media.into_iter();
            let media = media.map(|(bytes, from)| (bytes[0], from.unwrap_or_default()));
            (media.collect(), left_out)
        }
    }

    #[test]
    fn what_a_tool_call_is_at_the_end_counts() {
        let mut session = Session::new();
        session.call("good", None, "running", Some(&[&[1]]));
        session.call("good", Some("other"), "completed", None);
        session.call("read", None, "running", Some(&[&[2]]));
        session.call("read", Some("read"), "completed", None);
        session.call("denied", None, "pending", Some(&[&[3]]));
        session.call("denied", None, "failed", None);
        session.call("emptied", None, "running", Some(&[&[4]]));
        session.call("emptied", None, "completed", Some(&[]));
        session.call("replaced", None, "running", Some(&[&[5]]));
        session.call("replaced", None, "completed", Some(&[&[6]]));
        let expected = vec![(1, "The good".into()), (6, "The replaced".into())];
        assert_eq!(session.found(), (expected, 0));
    }

    #[test]
    fn a_call_of_an_earlier_prompt_does_not_count() {
        let mut session = Session::new();
        session.call("old", None, "running", None);
        session.1 = Record::default();
        session.1.begin(&session.0);
        session.call("new", None, "completed", Some(&[&[1]]));
        session.call("old", None, "completed", Some(&[&[2]]));
        assert_eq!(session.found(), (vec![(1, "The new".into())], 0));
    }

    #[test]
    fn the_oldest_are_left_out() {
        let mut session = Session::new();
        let all: Vec<[u8; 1]> = (0..12).map(|number| [number]).collect();
        let all: Vec<&[u8]> = all.iter().map(|bytes| &bytes[..]).collect();
        // Told twice, as agents do.
        session.call("many", None, "running", Some(&all));
        session.call("many", None, "completed", Some(&all));
        let (media, left_out) = session.found();
        assert_eq!((media.len(), media[0].0, left_out), (10, 2, 2));

        // One that was pushed out counts again.
        let mut session = Session::new();
        session.call("many", None, "completed", Some(&all));
        session.call("again", None, "completed", Some(&[&[0]]));
        assert_eq!(session.found().0.last(), Some(&(0, "The again".into())));

        let mut session = Session::new();
        for number in 0..3 {
            let bytes = vec![number; 15_000_000];
            session.call(&number.to_string(), None, "completed", Some(&[&bytes]));
        }
        let (media, left_out) = session.found();
        assert_eq!((media.len(), media[0].0, left_out), (2, 1, 1));
    }

    #[test]
    fn the_tokens_of_all_turns_of_a_prompt_are_summed() {
        let mut session = Session::new();
        for total_tokens in [1200, 300] {
            session.1.begin(&session.0);
            session.tell(&AgentEvent::TokenUsage(TokenUsageBreakdown {
                total_tokens,
                ..Default::default()
            }));
        }
        assert_eq!(session.1.usage.tokens, Some(1500));
    }
}
