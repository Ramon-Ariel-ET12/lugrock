//! Ordered, back-pressured event dispatch with a replay journal.

use std::collections::VecDeque;
use std::sync::Mutex;

use harness_api::{EventEnvelope, HarnessEvent, Subscription};
use tokio::sync::mpsc;

/// Fan-out bus for harness events.
///
/// Delivery rules, which the runtime relies on:
/// * one total order: emission is serialised by an async lock, sequence numbers
///   are assigned under the state lock;
/// * per subscriber the order is the emit order, because the emitter awaits
///   each send before moving on;
/// * backpressure never drops an event: channels are bounded and `send` awaits;
/// * a subscriber that dropped its receiver is removed on the next emit;
/// * the journal lets a late subscriber replay lifecycle events that happened
///   before it existed.
#[derive(Debug)]
pub struct EventBus {
    inner: Mutex<BusInner>,
    emit_lock: tokio::sync::Mutex<()>,
    journal_capacity: usize,
}

#[derive(Debug)]
struct BusInner {
    next_subscriber_id: u64,
    next_seq: u64,
    subscribers: Vec<Subscriber>,
    journal: VecDeque<EventEnvelope>,
}

#[derive(Debug)]
struct Subscriber {
    id: u64,
    tx: mpsc::Sender<EventEnvelope>,
}

impl EventBus {
    /// Creates a bus. `journal_capacity` bounds the replay buffer.
    #[must_use]
    pub fn new(journal_capacity: usize) -> Self {
        Self {
            inner: Mutex::new(BusInner {
                next_subscriber_id: 0,
                next_seq: 0,
                subscribers: Vec::new(),
                journal: VecDeque::new(),
            }),
            emit_lock: tokio::sync::Mutex::new(()),
            journal_capacity: journal_capacity.max(1),
        }
    }

    /// Subscribes to future events only.
    #[must_use]
    pub fn subscribe(&self, capacity: usize) -> Subscription {
        let mut inner = self.lock();
        let id = inner.next_subscriber_id;
        inner.next_subscriber_id += 1;
        let (tx, rx) = mpsc::channel(capacity.max(1));
        inner.subscribers.push(Subscriber { id, tx });
        Subscription::new(id, rx)
    }

    /// Subscribes and replays the journal first, atomically with registration.
    ///
    /// The replay is written into the channel before the subscriber can receive
    /// anything live, so a frontend starting after extension initialization
    /// still observes `Discovered`…`Active` in order.
    #[must_use]
    pub fn subscribe_with_replay(&self, capacity: usize) -> Subscription {
        let mut inner = self.lock();
        let id = inner.next_subscriber_id;
        inner.next_subscriber_id += 1;
        let replay: Vec<EventEnvelope> = inner.journal.iter().cloned().collect();
        let (tx, rx) = mpsc::channel(capacity.max(1) + replay.len());
        for envelope in replay {
            // Capacity was sized for the replay, so this cannot fail.
            let _ = tx.try_send(envelope);
        }
        inner.subscribers.push(Subscriber { id, tx });
        Subscription::new(id, rx)
    }

    /// Emits one event to every subscriber, awaiting delivery in order.
    pub async fn emit(&self, event: HarnessEvent) {
        let _serialised = self.emit_lock.lock().await;
        let (envelope, senders) = {
            let mut inner = self.lock();
            inner.next_seq += 1;
            let envelope = EventEnvelope {
                seq: inner.next_seq,
                event,
            };
            inner.journal.push_back(envelope.clone());
            while inner.journal.len() > self.journal_capacity {
                inner.journal.pop_front();
            }
            let senders = inner
                .subscribers
                .iter()
                .map(|subscriber| (subscriber.id, subscriber.tx.clone()))
                .collect::<Vec<_>>();
            (envelope, senders)
        };

        let mut gone = Vec::new();
        for (id, tx) in senders {
            if tx.send(envelope.clone()).await.is_err() {
                gone.push(id);
            }
        }
        if !gone.is_empty() {
            self.lock().subscribers.retain(|s| !gone.contains(&s.id));
        }
    }

    /// Number of live subscribers.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.lock().subscribers.len()
    }

    /// A copy of the replay journal.
    #[must_use]
    pub fn journal(&self) -> Vec<EventEnvelope> {
        self.lock().journal.iter().cloned().collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BusInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{AgentEvent, RunId};

    fn agent_start(run: &str) -> HarnessEvent {
        HarnessEvent::Agent(AgentEvent::AgentStart {
            run_id: RunId::new(run),
        })
    }

    #[tokio::test]
    async fn subscribers_receive_in_order_with_sequence_numbers() {
        let bus = EventBus::new(16);
        let mut first = bus.subscribe(16);
        let mut second = bus.subscribe(16);
        bus.emit(agent_start("a")).await;
        bus.emit(agent_start("b")).await;

        for subscription in [&mut first, &mut second] {
            let one = subscription.recv().await.expect("event");
            let two = subscription.recv().await.expect("event");
            assert_eq!((one.seq, two.seq), (1, 2));
        }
    }

    #[tokio::test]
    async fn replay_delivers_journal_to_late_subscriber() {
        let bus = EventBus::new(16);
        bus.emit(agent_start("a")).await;
        bus.emit(agent_start("b")).await;
        let mut late = bus.subscribe_with_replay(4);
        assert_eq!(late.recv().await.expect("replay").seq, 1);
        assert_eq!(late.recv().await.expect("replay").seq, 2);
        bus.emit(agent_start("c")).await;
        assert_eq!(late.recv().await.expect("live").seq, 3);
    }

    #[tokio::test]
    async fn dropped_subscriber_is_removed() {
        let bus = EventBus::new(4);
        let subscription = bus.subscribe(4);
        assert_eq!(bus.subscriber_count(), 1);
        drop(subscription);
        bus.emit(agent_start("a")).await;
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn journal_is_bounded() {
        let bus = EventBus::new(2);
        for index in 0..5 {
            bus.emit(agent_start(&format!("run-{index}"))).await;
        }
        let journal = bus.journal();
        assert_eq!(journal.len(), 2);
        assert_eq!(journal[0].seq, 4);
        assert_eq!(journal[1].seq, 5);
    }
}
