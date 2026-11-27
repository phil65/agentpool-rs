//! Follow-up message queue with steer-vs-queue semantics.
//!
//! Modeled after Zed's `agent_ui::conversation_view::message_queue`:
//! users can queue follow-up prompts while an agent turn is running, pause
//! auto-dispatch (for example after clicking Cancel), or "Send now" (steer)
//! which cancels the active turn and dispatches the chosen prompt once the
//! turn settles to idle.

use std::collections::VecDeque;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueueEntryId(usize);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedMessage {
    pub id: QueueEntryId,
    pub content: String,
    pub files: Vec<PathBuf>,
    pub skills: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessingState {
    AutoProcess,
    Paused,
}

#[derive(Debug, Clone)]
pub struct MessageQueue {
    entries: VecDeque<QueuedMessage>,
    /// A prompt waiting for an explicit steer/cancel to settle to idle before
    /// being dispatched, avoiding back-to-back Cancel+Prompt races.
    pending_steer: Option<QueuedMessage>,
    processing_state: ProcessingState,
    next_id: usize,
}

impl Default for MessageQueue {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            pending_steer: None,
            processing_state: ProcessingState::AutoProcess,
            next_id: 1,
        }
    }
}

impl MessageQueue {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.pending_steer.is_none()
    }

    pub fn len(&self) -> usize {
        self.entries.len() + usize::from(self.pending_steer.is_some())
    }

    pub fn iter(&self) -> impl Iterator<Item = &QueuedMessage> {
        self.pending_steer.iter().chain(self.entries.iter())
    }

    pub fn enqueue(
        &mut self,
        content: String,
        files: Vec<PathBuf>,
        skills: Vec<String>,
    ) -> QueueEntryId {
        let id = QueueEntryId(self.next_id);
        self.next_id += 1;
        self.entries.push_back(QueuedMessage {
            id,
            content,
            files,
            skills,
        });
        id
    }

    pub fn remove(&mut self, id: QueueEntryId) -> Option<QueuedMessage> {
        if self.pending_steer.as_ref().is_some_and(|m| m.id == id) {
            return self.pending_steer.take();
        }
        let pos = self.entries.iter().position(|e| e.id == id)?;
        self.entries.remove(pos)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.pending_steer = None;
        self.processing_state = ProcessingState::AutoProcess;
    }

    pub fn pause(&mut self) {
        self.processing_state = ProcessingState::Paused;
        // Put any pending steer back at the front so it isn't lost on pause.
        if let Some(msg) = self.pending_steer.take() {
            self.entries.push_front(msg);
        }
    }

    pub fn resume(&mut self) {
        self.processing_state = ProcessingState::AutoProcess;
    }

    pub fn is_paused(&self) -> bool {
        self.processing_state == ProcessingState::Paused
    }

    /// Clear any in-flight steer wait (e.g. on error or auth interruption),
    /// returning the message to the front of the queue.
    pub fn cancel_pending_steer(&mut self) {
        if let Some(msg) = self.pending_steer.take() {
            self.entries.push_front(msg);
        }
    }

    /// Request sending the front queued message immediately.
    ///
    /// - If `is_running` is `false`, pops and returns it immediately for dispatch.
    /// - If `is_running` is `true`, stages it in `pending_steer` and returns `None`;
    ///   the caller should issue `Cancel`, and the message will be returned by the
    ///   next [`Self::on_turn_idle`] call.
    pub fn request_send_front_now(&mut self, is_running: bool) -> Option<QueuedMessage> {
        if !is_running {
            return self
                .pending_steer
                .take()
                .or_else(|| self.entries.pop_front());
        }
        if self.pending_steer.is_none()
            && let Some(msg) = self.entries.pop_front()
        {
            self.pending_steer = Some(msg);
        }
        None
    }

    /// Called when the thread transitions to idle. Returns the next queued
    /// message if a pending steer or auto-processing should dispatch it.
    pub fn on_turn_idle(&mut self) -> Option<QueuedMessage> {
        if let Some(steered) = self.pending_steer.take() {
            return Some(steered);
        }
        match self.processing_state {
            ProcessingState::AutoProcess => self.entries.pop_front(),
            ProcessingState::Paused => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_auto_dispatch_on_idle() {
        let mut q = MessageQueue::default();
        q.enqueue("first".into(), vec![], vec![]);
        q.enqueue("second".into(), vec![], vec![]);
        assert_eq!(q.len(), 2);

        let next = q.on_turn_idle().expect("first should dispatch");
        assert_eq!(next.content, "first");
        let next = q.on_turn_idle().expect("second should dispatch");
        assert_eq!(next.content, "second");
        assert!(q.on_turn_idle().is_none());
    }

    #[test]
    fn steer_waits_for_cancel_idle_then_dispatches_once() {
        let mut q = MessageQueue::default();
        q.enqueue("urgent".into(), vec![], vec![]);
        q.enqueue("later".into(), vec![], vec![]);

        // While running, steering stages the front item until the cancel settles.
        assert!(q.request_send_front_now(true).is_none());
        assert_eq!(q.len(), 2);

        // Idle from the cancelled turn dispatches the steered item (even if paused).
        let steered = q.on_turn_idle().expect("should dispatch steered item");
        assert_eq!(steered.content, "urgent");
        assert_eq!(q.len(), 1);

        // Next idle dispatches "later".
        let next = q.on_turn_idle().expect("should dispatch later");
        assert_eq!(next.content, "later");
    }

    #[test]
    fn pause_prevents_auto_dispatch_and_preserves_order() {
        let mut q = MessageQueue::default();
        let id1 = q.enqueue("a".into(), vec![], vec![]);
        let id2 = q.enqueue("b".into(), vec![], vec![]);
        q.pause();
        assert!(q.is_paused());
        assert!(q.on_turn_idle().is_none());
        assert!(q.remove(id1).is_some());
        q.resume();
        assert!(!q.is_paused());
        let next = q.on_turn_idle().unwrap();
        assert_eq!(next.id, id2);
    }

    #[test]
    fn cancel_pending_steer_restores_front() {
        let mut q = MessageQueue::default();
        q.enqueue("urgent".into(), vec![], vec![]);
        q.enqueue("later".into(), vec![], vec![]);
        assert!(q.request_send_front_now(true).is_none());
        q.cancel_pending_steer();
        let items: Vec<&str> = q.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(items, vec!["urgent", "later"]);
    }
}
