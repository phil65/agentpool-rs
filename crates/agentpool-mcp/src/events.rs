//! What happens on this server, for the scripts that wait for it: an event has a name and data, so
//! that it could go out as an MCP event as it is.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use serde_json::{Map, Value, json};
use tokio::sync::watch;

pub const TURN_ENDED: &str = "turn_ended";
pub const QUESTION: &str = "question";
pub const TOOL_CALL_ENDED: &str = "tool_call_ended";
pub const AGENT_STARTED: &str = "agent_started";
pub const AGENT_ENDED: &str = "agent_ended";
pub const WAIT_ENDED: &str = "wait_ended";

/// The names only the server itself sends.
pub const OWN: [&str; 6] = [
    WAIT_ENDED,
    TURN_ENDED,
    QUESTION,
    TOOL_CALL_ENDED,
    AGENT_STARTED,
    AGENT_ENDED,
];

/// So much waits for a script at most; then the oldest go.
const MAX_EVENTS: usize = 1000;
pub const MAX_BYTES: usize = 8_000_000;
/// A longer text in the data of an event is cut, so that one file an agent reads does not push
/// everything else out.
const MAX_TEXT: usize = 100_000;

/// Everybody who listens.
#[derive(Default)]
pub struct Events(Mutex<Vec<Weak<Queue>>>);

impl Events {
    pub fn listen(&self) -> Arc<Queue> {
        let queue = Arc::new(Queue::default());
        let mut queues = self.0.lock().expect("listeners");
        queues.retain(|queue| queue.strong_count() > 0);
        queues.push(Arc::downgrade(&queue));
        queue
    }

    /// Send an event, whose data is only made if somebody listens.
    pub fn send(&self, name: &str, data: impl FnOnce() -> Map<String, Value>) {
        let queues: Vec<_> = {
            let queues = self.0.lock().expect("listeners");
            queues.iter().filter_map(Weak::upgrade).collect()
        };
        if queues.is_empty() {
            return;
        }
        let mut event = json!({ "name": name });
        if let Some(event) = event.as_object_mut() {
            event.extend(data());
        }
        cut_texts(&mut event);
        let bytes = event.to_string().len();
        let event = Arc::new(event);
        for queue in queues {
            queue.add(&event, bytes);
        }
    }
}

fn cut_texts(value: &mut Value) {
    match value {
        Value::String(text) if text.len() > MAX_TEXT => {
            let all = text.len();
            text.truncate(text.floor_char_boundary(MAX_TEXT));
            text.push_str(&format!("\n[cut off here: {all} bytes in all]"));
        }
        Value::Array(items) => items.iter_mut().for_each(cut_texts),
        Value::Object(fields) => fields.values_mut().for_each(cut_texts),
        _ => {}
    }
}

/// The events one script has not taken yet, oldest first.
#[derive(Default)]
pub struct Queue {
    waiting: Mutex<Waiting>,
    added: watch::Sender<()>,
}

#[derive(Default)]
struct Waiting {
    events: VecDeque<Numbered>,
    bytes: usize,
    sent: u64,
    lost: usize,
}

struct Numbered {
    /// From 1.
    number: u64,
    event: Arc<Value>,
    bytes: usize,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().expect("events")
    }

    fn add(&self, event: &Arc<Value>, bytes: usize) {
        let mut waiting = self.lock();
        waiting.sent += 1;
        waiting.bytes += bytes;
        let number = waiting.sent;
        waiting.events.push_back(Numbered {
            number,
            event: Arc::clone(event),
            bytes,
        });
        while waiting.events.len() > MAX_EVENTS
            || (waiting.bytes > MAX_BYTES && waiting.events.len() > 1)
        {
            let Some(oldest) = waiting.events.pop_front() else {
                break;
            };
            waiting.bytes -= oldest.bytes;
            waiting.lost += 1;
        }
        drop(waiting);
        self.added.send_replace(());
    }

    /// The first one after the number `after` with one of `names`, once there is one. It stays until
    /// it is taken: others may wait for it, or for one that comes before.
    pub async fn next(&self, names: &[String], after: u64) -> (u64, Arc<Value>) {
        let mut added = self.added.subscribe();
        loop {
            let found = self.lock().events.iter().find_map(|numbered| {
                let name = numbered.event["name"].as_str().unwrap_or_default();
                let fits = numbered.number > after
                    && (names.is_empty() || names.iter().any(|wanted| wanted == name));
                fits.then(|| (numbered.number, Arc::clone(&numbered.event)))
            });
            if let Some(found) = found {
                return found;
            }
            // The sender is ours.
            let _ = added.changed().await;
        }
    }

    /// Whether it was still there.
    pub fn take(&self, number: u64) -> bool {
        let mut waiting = self.lock();
        let found = waiting.events.iter().position(|n| n.number == number);
        let taken = found.and_then(|index| waiting.events.remove(index));
        waiting.bytes -= taken.as_ref().map_or(0, |taken| taken.bytes);
        taken.is_some()
    }

    /// How many were lost since this was last asked.
    pub fn lost(&self) -> usize {
        std::mem::take(&mut self.lock().lost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(value: &Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn events_wait_in_order_until_they_are_taken() {
        let events = Events::default();
        events.send("before", || panic!("nobody listens"));
        let (one, other) = (events.listen(), events.listen());
        for number in 1..=3 {
            let name = if number == 2 { "b" } else { "a" };
            events.send(name, || data(&json!({ "n": number })));
        }
        let names = ["a".to_owned()];
        let (first, event) = one.next(&names, 0).await;
        assert_eq!(*event, json!({ "name": "a", "n": 1 }));
        assert!(one.take(first));
        assert!(!one.take(first));
        // What was passed over is still there, and so is everything for the other one.
        assert_eq!(one.next(&names, 0).await.1["n"], 3);
        assert_eq!(one.next(&[], 0).await.1["n"], 2);
        assert_eq!(other.next(&[], 0).await.1["n"], 1);
    }

    #[tokio::test]
    async fn the_oldest_go_when_there_are_too_many() {
        let events = Events::default();
        let queue = events.listen();
        for number in 0..MAX_EVENTS + 5 {
            events.send("a", || data(&json!({ "n": number })));
        }
        assert_eq!(queue.next(&[], 0).await.1["n"], 5);
        assert_eq!((queue.lost(), queue.lost()), (5, 0));
        let text = "ä".repeat(MAX_TEXT);
        for _ in 0..100 {
            events.send("big", || data(&json!({ "text": [text] })));
        }
        assert!(queue.lock().bytes <= MAX_BYTES);
        let big = queue.next(&["big".to_owned()], 0).await.1;
        let shown = big["text"][0].as_str().unwrap();
        assert!(shown.ends_with("[cut off here: 200000 bytes in all]"));
    }
}
