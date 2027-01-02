//! ACP debugging tools. Hook trials coalesce chunks and see messages before hooks edit them.
//! This log sees the agent's side of both the hooks and the translation of ACP v1.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentpool_core::services::agent::{Hub, WireTap};
use anyhow::{Result, anyhow, bail};
use rmcp::handler::server::common::schema_for_type;
use rmcp::model::{Tool, ToolAnnotations};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

pub const LOG: &str = "acp_log";
const KEEP: usize = 4 << 20;
const COUNT: usize = 4096;

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Direction {
    Client,
    Agent,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Read {
    /// Agent ID or name. Reading starts no agent.
    pub agent: String,
    /// Only messages of this session.
    session: Option<String>,
    /// Exact ACP method, including replies to it.
    method: Option<String>,
    /// Who sent the message.
    from: Option<Direction>,
    /// Only numbers above this one. Pass back the last call's latest to poll.
    since: Option<u64>,
    /// Only numbers below this one. Use the first number shown to page back.
    before: Option<u64>,
    /// Maximum bytes of JSON to return, 512 to 200000. Default 40000.
    max_bytes: Option<usize>,
}

pub fn log_tool() -> Tool {
    Tool::new(
        LOG,
        "Read the ACP JSON-RPC messages exchanged with an agent, newest last. Includes hook edits \
         on the way out and the original messages on the way in, in the agent's ACP version. \
         Keyring values are masked. Other secrets may be visible. This server keeps up to 4096 messages or 4 MiB per agent in memory \
         until it exits. A message too large to keep or show has only its size. Use `before` for \
         older messages and `since` for new ones.",
        schema_for_type::<Read>(),
    )
    .with_annotations(ToolAnnotations::new().read_only(true))
}

fn budget(bytes: Option<usize>) -> Result<usize> {
    let bytes = bytes.unwrap_or(40_000);
    if !(512..=200_000).contains(&bytes) {
        bail!("`max_bytes` must be between 512 and 200000.");
    }
    Ok(bytes)
}

#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<History>>);

#[derive(Default)]
struct History {
    connection: u64,
    latest: u64,
    bytes: usize,
    messages: VecDeque<Entry>,
}

struct Entry {
    number: u64,
    from: Direction,
    // A request awaiting a reply. IDs may repeat on another connection or in the other direction.
    request: Option<(u64, Value)>,
    method: Option<Arc<str>>,
    session: Option<Arc<str>>,
    opened: Option<Arc<str>>,
    bytes: usize,
    json: Option<Box<RawValue>>,
}

#[derive(Serialize)]
struct Page<'a> {
    latest: u64,
    lost: u64,
    more: bool,
    messages: Vec<Row<'a>>,
}

#[derive(Serialize)]
struct Row<'a> {
    number: u64,
    from: Direction,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    omitted_bytes: Option<usize>,
}

impl Log {
    pub fn tap(&self) -> WireTap {
        let connection = {
            let mut history = self.0.lock().expect("ACP history");
            history.connection += 1;
            history.connection
        };
        let log = self.clone();
        WireTap::new(move |incoming, message| {
            let from = if incoming {
                Direction::Agent
            } else {
                Direction::Client
            };
            let Ok(json) = crate::mask::raw(&message) else {
                return;
            };
            let mut history = log.0.lock().expect("ACP history");
            history.add(connection, from, message, json);
        })
    }

    pub fn read(&self, query: Read) -> Result<String> {
        // Leave room for the envelope, including the two sequence numbers.
        let mut left = budget(query.max_bytes)? - 128;
        let history = self.0.lock().expect("ACP history");
        let mut rows = Vec::new();
        let mut more = false;
        for entry in history.messages.iter().rev() {
            if query.since.is_some_and(|n| entry.number <= n) {
                break;
            }
            if query.before.is_some_and(|n| entry.number >= n)
                || query.from.is_some_and(|from| entry.from != from)
                || query.method.is_some() && query.method.as_deref() != entry.method.as_deref()
                || query.session.is_some()
                    && query.session.as_deref() != entry.session.as_deref()
                    && query.session.as_deref() != entry.opened.as_deref()
            {
                continue;
            }
            // At most 80 bytes for a row's fields and comma, besides the message.
            let fits = entry.bytes + 80 <= left;
            if !fits && !rows.is_empty() {
                more = true;
                break;
            }
            let message = entry.json.as_deref().filter(|_| fits);
            let omitted_bytes = message.is_none().then_some(entry.bytes);
            rows.push(Row {
                number: entry.number,
                from: entry.from,
                message,
                omitted_bytes,
            });
            left -= 80 + message.map_or(0, |json| json.get().len());
        }
        rows.reverse();
        Ok(serde_json::to_string(&Page {
            latest: history.latest,
            lost: history.latest - history.messages.len() as u64,
            more,
            messages: rows,
        })?)
    }
}

impl History {
    fn add(&mut self, connection: u64, from: Direction, message: Value, json: Box<RawValue>) {
        self.latest += 1;
        let bytes = json.get().len();
        let json = (bytes <= KEEP).then_some(json);
        // Keep no unbounded strings from an oversized message, even in the index.
        let field = |value: &Value| value.as_str().filter(|s| s.len() <= 4096).map(Arc::from);
        let mut entry = Entry {
            number: self.latest,
            from,
            request: None,
            method: field(&message["method"]),
            session: field(&message["params"]["sessionId"]),
            opened: field(&message["result"]["sessionId"]),
            bytes,
            json,
        };
        if let Some(id) = message
            .get("id")
            .filter(|id| id.as_str().is_none_or(|s| s.len() <= 4096))
        {
            let key = (connection, id.clone());
            if entry.method.is_some() {
                entry.request = Some(key);
            } else if let Some(request) = self
                .messages
                .iter_mut()
                .rev()
                .find(|it| it.from != from && it.request.as_ref() == Some(&key))
            {
                request.request = None;
                entry.method.clone_from(&request.method);
                entry.session.clone_from(&request.session);
                request.opened.clone_from(&entry.opened);
            }
        }
        self.bytes += entry.json.as_deref().map_or(0, |j| j.get().len());
        self.messages.push_back(entry);
        while self.bytes > KEEP || self.messages.len() > COUNT {
            if let Some(old) = self.messages.pop_front() {
                self.bytes -= old.json.as_deref().map_or(0, |j| j.get().len());
            }
        }
    }
}

pub const SEND: &str = "acp_send";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendMessage {
    /// Agent ID or name. Starts it if needed.
    pub agent: String,
    /// ACP v2 method, including extensions.
    method: String,
    /// The method's params, an object or array. Leave out for none.
    params: Option<Value>,
    /// Send without an ID and return as soon as queued, with no response or notifications.
    #[serde(default)]
    notification: bool,
    /// Maximum bytes of JSON to return, 512 to 200000. Default 40000.
    max_bytes: Option<usize>,
}

pub fn send_tool() -> Tool {
    Tool::new(
        SEND,
        "Only for debugging and trying unstable or extension methods. For normal work use `ask_agent`. \
         Send an ACP v2 request and get its JSON-RPC response and this agent's notifications up to \
         that reply, including other sessions. Keyring values are masked. Waits up to 60 seconds. A prompt can be answered \
         before the turn ends. See `acp_log` for later messages. Raw calls can change files and \
         sessions. They don't register sessions for follow-up or prompts for `running_prompts` or \
         `cancel_prompt`. Hooks and permission handlers still run. A raw prompt has no caller to \
         ask and no automatic permission grant of its own. Unanswered questions are refused unless \
         a viewer can answer. Avoid sessions in use.",
        schema_for_type::<SendMessage>(),
    ).with_annotations(ToolAnnotations::new().read_only(false).destructive(true))
}

#[derive(Default, Serialize)]
struct Exchange {
    response: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    omitted_response_bytes: Option<usize>,
    notifications: Vec<Box<RawValue>>,
    omitted_notifications: usize,
    #[serde(skip)]
    used: usize,
}

impl SendMessage {
    pub fn validate(&self) -> Result<usize> {
        if self.method.trim().is_empty() {
            bail!("Give the ACP `method`, for example `session/options`.");
        }
        if let Some(params) = &self.params
            && !params.is_object()
            && !params.is_array()
        {
            bail!("`params` must be an object or an array.");
        }
        budget(self.max_bytes)
    }

    pub async fn send(self, hub: Hub, max_bytes: usize) -> Result<String> {
        // Keep a prefix, making room for the reply once its size is known.
        let available = max_bytes - 128;
        let params = self.params.unwrap_or_default();
        let exchange = Arc::new(Mutex::new(Exchange::default()));
        let copy = Arc::clone(&exchange);
        let call = hub.raw(self.method, params, self.notification, move |message| {
            let mut out = copy.lock().expect("ACP notifications");
            if out.omitted_notifications == 0
                && let Ok(json) = crate::mask::raw(message)
                && out.used + json.get().len() < available
            {
                out.used += json.get().len() + 1;
                out.notifications.push(json);
            } else {
                out.omitted_notifications += 1;
            }
        });
        let response = tokio::time::timeout(Duration::from_secs(60), call)
            .await
            .map_err(|_| {
                anyhow!(
                    "No ACP reply in 60 seconds. The agent may still be working. See `acp_log`."
                )
            })??;
        let mut out = exchange.lock().expect("ACP notifications");
        if !self.notification {
            let response = crate::mask::raw(&response)?;
            let bytes = response.get().len();
            if bytes > available {
                out.omitted_response_bytes = Some(bytes);
            } else {
                out.response = Some(response);
                while out.used + bytes > available
                    && let Some(item) = out.notifications.pop()
                {
                    out.used -= item.get().len() + 1;
                    out.omitted_notifications += 1;
                }
            }
        }
        Ok(serde_json::to_string(&*out)?)
    }
}
