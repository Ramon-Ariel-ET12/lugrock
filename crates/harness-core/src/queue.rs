//! Steering and follow-up queues, matching Pi's `PendingMessageQueue`.

use std::collections::VecDeque;

use harness_api::{Message, QueueMode};

/// A queue of user messages drained at fixed points of the loop.
#[derive(Debug, Clone)]
pub struct PendingQueue {
    messages: VecDeque<Message>,
    mode: QueueMode,
}

impl PendingQueue {
    /// Creates an empty queue with the given drain mode.
    #[must_use]
    pub fn new(mode: QueueMode) -> Self {
        Self {
            messages: VecDeque::new(),
            mode,
        }
    }

    /// Appends a message.
    pub fn enqueue(&mut self, message: Message) {
        self.messages.push_back(message);
    }

    /// True when the queue is not empty.
    #[must_use]
    pub fn has_items(&self) -> bool {
        !self.messages.is_empty()
    }

    /// Number of queued messages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// True when nothing is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// The messages the next drain would return, without consuming them.
    #[must_use]
    pub fn peek(&self) -> Vec<Message> {
        match self.mode {
            QueueMode::All => self.messages.iter().cloned().collect(),
            QueueMode::OneAtATime => self.messages.iter().take(1).cloned().collect(),
        }
    }

    /// Removes and returns the messages selected by the current mode.
    pub fn drain(&mut self) -> Vec<Message> {
        let drained = self.peek();
        for _ in 0..drained.len() {
            self.messages.pop_front();
        }
        drained
    }

    /// Drops every queued message.
    pub fn clear(&mut self) {
        self.messages.clear();
    }

    /// Current drain mode.
    #[must_use]
    pub fn mode(&self) -> QueueMode {
        self.mode
    }

    /// Replaces the drain mode.
    pub fn set_mode(&mut self, mode: QueueMode) {
        self.mode = mode;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_mode_drains_everything() {
        let mut queue = PendingQueue::new(QueueMode::All);
        queue.enqueue(Message::user_text("a"));
        queue.enqueue(Message::user_text("b"));
        assert_eq!(queue.peek().len(), 2);
        assert_eq!(queue.drain().len(), 2);
        assert!(queue.is_empty());
    }

    #[test]
    fn one_at_a_time_drains_the_oldest() {
        let mut queue = PendingQueue::new(QueueMode::OneAtATime);
        queue.enqueue(Message::user_text("a"));
        queue.enqueue(Message::user_text("b"));
        let first = queue.drain();
        assert_eq!(first.len(), 1);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.peek().len(), 1);
    }

    #[test]
    fn peek_does_not_consume() {
        let mut queue = PendingQueue::new(QueueMode::All);
        queue.enqueue(Message::user_text("a"));
        assert_eq!(queue.peek().len(), 1);
        assert_eq!(queue.len(), 1);
        queue.clear();
        assert!(queue.is_empty());
    }
}
