//! The list of the sessions of all agents, as a small ACP agent that knows nothing else.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use agent_client_protocol::{Channel, Error, RawJsonRpcMessage, TransportFrame};
use async_channel::{Receiver, Sender};
use futures_util::StreamExt as _;
use serde_json::{Value, json};

use super::{Demand, Hub};
use crate::shared_server::SharedSession;

/// How long a change may take to be told, so that a question that is answered at once is none.
const PAUSE: Duration = Duration::from_millis(100);

/// Who wants to know when the list changes.
#[derive(Clone, Default)]
pub(super) struct Watchers(Arc<Mutex<Vec<Sender<()>>>>);

impl Watchers {
    pub(super) fn changed(&self) {
        let mut watchers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // One that is full will look anyway.
        watchers.retain(|watcher| !matches!(watcher.try_send(()), Err(error) if error.is_closed()));
    }

    pub(super) fn are_there(&self) -> bool {
        let watchers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        watchers.iter().any(|watcher| !watcher.is_closed())
    }

    fn add(&self) -> Receiver<()> {
        let (watcher, changes) = async_channel::bounded(1);
        let mut watchers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        watchers.push(watcher);
        changes
    }
}

/// The hubs of all agents of a server.
pub struct Lobby {
    hubs: Mutex<BTreeMap<String, Hub>>,
    pub(super) watchers: Watchers,
    demands: Sender<Demand>,
}

impl Lobby {
    /// With what viewers want done, which somebody has to do.
    pub fn new() -> (Self, Receiver<Demand>) {
        let (demands, wanted) = async_channel::unbounded();
        let lobby = Self {
            hubs: Mutex::default(),
            watchers: Watchers::default(),
            demands,
        };
        (lobby, wanted)
    }

    /// The hub of an agent, whether it runs or not.
    pub fn hub(&self, agent: &str, name: &str) -> Hub {
        let mut hubs = self.hubs.lock().unwrap_or_else(PoisonError::into_inner);
        let hub = hubs
            .entry(agent.to_owned())
            .or_insert_with(|| Hub::new(agent, name, self.watchers.clone(), self.demands.clone()));
        hub.clone()
    }

    /// If the agent was started before.
    pub fn find(&self, agent: &str) -> Option<Hub> {
        let hubs = self.hubs.lock().unwrap_or_else(PoisonError::into_inner);
        hubs.get(agent).cloned()
    }

    fn hubs(&self) -> Vec<Hub> {
        let hubs = self.hubs.lock().unwrap_or_else(PoisonError::into_inner);
        hubs.values().cloned().collect()
    }

    /// All sessions, the last used first.
    pub fn list(&self) -> Vec<SharedSession> {
        let mut sessions: Vec<_> = self.hubs().iter().flat_map(Hub::list).collect();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        sessions
    }

    /// Tell the client at the other end of `client` the sessions, and what changes, until it is gone.
    pub async fn serve(&self, client: Channel) {
        struct Watching<'a>(&'a Lobby);
        impl Drop for Watching<'_> {
            fn drop(&mut self) {
                if !self.0.watchers.are_there() {
                    for hub in self.0.hubs() {
                        hub.lock().refuse_what_is_alone();
                    }
                }
            }
        }
        // Dropped after `changes`.
        let _watching = Watching(self);
        let changes = self.watchers.add();
        let send = |message| drop(client.tx.unbounded_send(TransportFrame::Single(message)));
        let (mut frames, mut changes) = (client.rx.fuse(), Box::pin(changes).fuse());
        let mut told: HashMap<(String, String), SharedSession> = HashMap::new();
        loop {
            let frame = futures_util::select_biased! {
                frame = frames.next() => frame,
                change = changes.next() => {
                    if change.is_none() {
                        return;
                    }
                    smol::Timer::after(PAUSE).await;
                    let mut before = std::mem::take(&mut told);
                    for session in self.list() {
                        let id = (session.agent.clone(), session.session.clone());
                        if before.remove(&id).as_ref() != Some(&session) {
                            send(update(&session));
                        }
                        told.insert(id, session);
                    }
                    // A viewer refreshes its list on session/update, also when the
                    // last session disappeared and no other entry changed.
                    for (_, removed) in before {
                        let params = json!({"sessionId": removed.session,
                            "update": {"sessionUpdate":"session_info_update"}});
                        send(RawJsonRpcMessage::notification("session/update".into(), params)
                            .expect("an object is valid params"));
                    }
                    continue;
                }
            };
            match frame {
                Some(TransportFrame::Single(RawJsonRpcMessage::Request(request))) => {
                    let answer = match &*request.method {
                        "initialize" => Ok(json!({
                            "protocolVersion": 2,
                            "info": { "name": "agentpool-mcp", "version": env!("CARGO_PKG_VERSION") },
                            "capabilities": { "session": {} },
                        })),
                        "session/list" => {
                            let sessions = self.list();
                            let infos: Vec<Value> =
                                sessions.iter().map(SharedSession::info).collect();
                            let ids = sessions.into_iter().map(|session| {
                                ((session.agent.clone(), session.session.clone()), session)
                            });
                            told = ids.collect();
                            Ok(json!({ "sessions": infos }))
                        }
                        _ => Err(Error::method_not_found()),
                    };
                    send(RawJsonRpcMessage::response(request.id, answer));
                }
                Some(_) => {}
                None => return,
            }
        }
    }
}

fn update(session: &SharedSession) -> RawJsonRpcMessage {
    let mut update = session.info();
    if let Some(update) = update.as_object_mut() {
        update.remove("sessionId");
        update.remove("cwd");
        update.insert("sessionUpdate".into(), json!("session_info_update"));
    }
    let params = json!({ "sessionId": session.session, "update": update });
    RawJsonRpcMessage::notification("session/update".into(), params)
        .expect("an object is valid params")
}
