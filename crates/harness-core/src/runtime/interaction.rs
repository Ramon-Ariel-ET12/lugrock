//! The runtime side of the interaction contract: pending requests, routing,
//! validation, cancellation and resolution.
//!
//! The hub is the only place a request exists while it waits. It owns four
//! invariants the rest of the runtime relies on:
//!
//! * one id per request, process-unique, so a response can never resolve another
//!   session's request;
//! * only the runtime validates an answer ([`InteractionRequest::validate_answer`]);
//!   a frontend that submits something impossible gets a rejection and the
//!   request stays pending;
//! * an id resolves once — a duplicate, stale or unknown answer is rejected, not
//!   applied;
//! * a request that stops waiting (dismissed, timed out, aborted, session gone)
//!   resolves as a cancellation. Nothing here can turn "no answer" into approval.
//!
//! The hub knows no interface: it emits [`crate::api::HarnessEvent::Interaction`] events on
//! the ordinary event bus and waits on a channel any frontend can answer.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::api::{
    CancellationReason, HarnessError, InteractionError, InteractionEvent, InteractionEventKind,
    InteractionId, InteractionKind, InteractionOutcome, InteractionRequest, InteractionResponse,
    PendingInteraction,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::events::bus::EventBus;

/// How many resolved ids stay memorable.
///
/// A response that arrives after the cutoff is rejected as unknown instead of
/// already-resolved; both are rejections, so a stale frontend can never resolve
/// something new by reusing an id.
const RESOLVED_HISTORY: usize = 64;

/// Ids are process-unique: two harnesses in one process cannot produce the same
/// request id, so answering session B with session A's id is an unknown request.
static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// What the attached frontends can present.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InteractionSupport {
    /// Ids of the attached frontends, in registration order.
    pub frontends: Vec<String>,
    /// Kinds at least one of them declared.
    pub kinds: BTreeSet<InteractionKind>,
}

impl InteractionSupport {
    /// Builds support from frontend ids and their declared kinds.
    #[must_use]
    pub fn new(frontends: Vec<String>, kinds: BTreeSet<InteractionKind>) -> Self {
        Self { frontends, kinds }
    }

    /// True when no frontend is attached at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frontends.is_empty()
    }

    /// True when some attached frontend can present `kind`.
    #[must_use]
    pub fn supports(&self, kind: InteractionKind) -> bool {
        self.kinds.contains(&kind)
    }

    /// The attached frontend ids, joined for an error message.
    #[must_use]
    pub fn frontend_list(&self) -> String {
        if self.frontends.is_empty() {
            "none".to_string()
        } else {
            self.frontends.join(", ")
        }
    }
}

/// One pending request and the channel its answer will travel on.
#[derive(Debug)]
struct Entry {
    pending: PendingInteraction,
    answer: oneshot::Sender<InteractionOutcome>,
}

#[derive(Debug, Default)]
struct HubState {
    pending: Vec<Entry>,
    resolved: VecDeque<(InteractionId, InteractionOutcome)>,
}

/// Pending interaction requests of one session.
#[derive(Debug)]
pub struct InteractionHub {
    session: Option<String>,
    bus: Arc<EventBus>,
    /// Fires when the harness shuts down.
    session_cancel: CancellationToken,
    state: Mutex<HubState>,
}

impl InteractionHub {
    /// Creates a hub for one session.
    #[must_use]
    pub fn new(
        session: Option<String>,
        bus: Arc<EventBus>,
        session_cancel: CancellationToken,
    ) -> Self {
        Self {
            session,
            bus,
            session_cancel,
            state: Mutex::new(HubState::default()),
        }
    }

    /// Session the hub belongs to, forwarded to every request it accepts.
    #[must_use]
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// Requests still waiting, in creation order.
    #[must_use]
    pub fn pending(&self) -> Vec<PendingInteraction> {
        self.lock()
            .pending
            .iter()
            .map(|entry| entry.pending.clone())
            .collect()
    }

    /// Number of requests still waiting.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.lock().pending.len()
    }

    /// How a remembered request ended, for diagnostics and tests.
    #[must_use]
    pub fn resolved_outcome(&self, id: &InteractionId) -> Option<InteractionOutcome> {
        self.lock()
            .resolved
            .iter()
            .find(|(resolved, _)| resolved == id)
            .map(|(_, outcome)| outcome.clone())
    }

    /// Asks the user and waits for a validated answer.
    ///
    /// `support` is what the attached frontends declared: a request no frontend
    /// can present fails at once instead of waiting for an answer that cannot
    /// come. `cancel` is the caller's own cancellation (the run or the command
    /// that is waiting), so an abort cannot leave a request hanging.
    pub async fn request(
        &self,
        request: InteractionRequest,
        support: &InteractionSupport,
        cancel: &CancellationToken,
    ) -> Result<InteractionOutcome, HarnessError> {
        request.validate().map_err(HarnessError::Interaction)?;
        let kind = request.kind();
        if support.is_empty() {
            return Err(HarnessError::Interaction(InteractionError::NoFrontend {
                kind,
            }));
        }
        if !support.supports(kind) {
            return Err(HarnessError::Interaction(InteractionError::Unsupported {
                kind,
                frontends: support.frontend_list(),
            }));
        }

        let id = InteractionId::new(format!(
            "int-{}",
            NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let timeout_ms = request.timeout_ms;
        let pending = PendingInteraction {
            id: id.clone(),
            request,
            session: self.session.clone(),
            created_at: crate::api::now_millis(),
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.lock();
            state.pending.push(Entry {
                pending: pending.clone(),
                answer: tx,
            });
        }
        // A frontend that subscribes after this is announced still finds the
        // request in `pending()`; a frontend that is subscribed picks it up now.
        self.emit(InteractionEventKind::Requested, pending, None)
            .await;

        let outcome = tokio::select! {
            biased;
            received = rx => match received {
                Ok(outcome) => outcome,
                // The sender is only dropped when the hub is gone.
                Err(_) => InteractionOutcome::cancelled(CancellationReason::Closed),
            },
            () = cancel.cancelled() => {
                InteractionOutcome::cancelled(CancellationReason::Aborted)
            }
            () = self.session_cancel.cancelled() => {
                InteractionOutcome::cancelled(CancellationReason::ShuttingDown)
            }
            () = expire_after(timeout_ms) => {
                InteractionOutcome::cancelled(CancellationReason::TimedOut)
            }
        };

        // The answer path already removed and recorded the entry. Any other way
        // out of the wait left it pending: retire it here, emitting `resolved`
        // so every other frontend closes its copy of the request.
        if let Some(reason) = outcome.cancellation() {
            self.retire(&id, outcome.clone()).await;
            tracing::debug!(
                interaction = %id,
                kind = kind.as_str(),
                reason = reason.as_str(),
                "interaction did not resolve"
            );
        }
        Ok(outcome)
    }

    /// Validates and applies an answer from a frontend.
    pub async fn respond(&self, response: InteractionResponse) -> Result<(), HarnessError> {
        let InteractionResponse { id, answer } = response;
        // Read the request without removing it: an invalid answer must leave the
        // request pending so the user (or another frontend) can try again.
        let request = {
            let state = self.lock();
            let Some(entry) = state.pending.iter().find(|entry| entry.pending.id == id) else {
                drop(state);
                return Err(HarnessError::Interaction(self.resolution_error(&id)));
            };
            entry.pending.request.clone()
        };
        request
            .validate_answer(&answer)
            .map_err(HarnessError::Interaction)?;

        let entry = {
            let mut state = self.lock();
            match state
                .pending
                .iter()
                .position(|entry| entry.pending.id == id)
            {
                Some(index) => state.pending.remove(index),
                // Somebody else answered between validation and removal.
                None => {
                    return Err(HarnessError::Interaction(
                        InteractionError::AlreadyResolved { id },
                    ));
                }
            }
        };
        let pending = entry.pending.clone();
        let outcome = InteractionOutcome::responded(answer);
        self.record(&id, outcome.clone());
        // A receiver that went away (the requester was dropped) still counts as
        // resolved: recording the outcome is what makes a replay safe.
        let _ = entry.answer.send(outcome.clone());
        self.emit(InteractionEventKind::Resolved, pending, Some(outcome))
            .await;
        tracing::debug!(interaction = %id, "interaction answered");
        Ok(())
    }

    /// Stops waiting for a request because the user dismissed it, the frontend
    /// closed, or the runtime no longer needs it.
    ///
    /// Cancellation is always safe: it is reported as an
    /// [`InteractionOutcome::Cancelled`] and can never be read as approval.
    pub async fn cancel(
        &self,
        id: &InteractionId,
        reason: CancellationReason,
        detail: Option<String>,
    ) -> Result<(), HarnessError> {
        let entry = {
            let mut state = self.lock();
            let Some(index) = state
                .pending
                .iter()
                .position(|entry| &entry.pending.id == id)
            else {
                drop(state);
                return Err(HarnessError::Interaction(self.resolution_error(id)));
            };
            if reason == CancellationReason::User
                && !state.pending[index].pending.request.allow_cancel
            {
                return Err(HarnessError::Interaction(InteractionError::invalid_answer(
                    "this interaction cannot be cancelled",
                )));
            }
            state.pending.remove(index)
        };
        let pending = entry.pending.clone();
        let outcome = InteractionOutcome::Cancelled { reason, detail };
        self.record(id, outcome.clone());
        let _ = entry.answer.send(outcome.clone());
        self.emit(InteractionEventKind::Resolved, pending, Some(outcome))
            .await;
        Ok(())
    }

    /// Cancels every pending request, for a lifecycle boundary.
    ///
    /// Returns how many were retired.
    pub async fn cancel_all(&self, reason: CancellationReason, detail: Option<String>) -> usize {
        let ids = self
            .lock()
            .pending
            .iter()
            .map(|entry| entry.pending.id.clone())
            .collect::<Vec<_>>();
        let mut cancelled = 0;
        for id in ids {
            if self.cancel(&id, reason, detail.clone()).await.is_ok() {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Retires a request that stopped waiting for a reason other than an answer.
    async fn retire(&self, id: &InteractionId, outcome: InteractionOutcome) {
        let pending = {
            let mut state = self.lock();
            let Some(index) = state
                .pending
                .iter()
                .position(|entry| &entry.pending.id == id)
            else {
                // Already answered (or cancelled elsewhere): it is settled.
                return;
            };
            state.pending.remove(index).pending
        };
        self.record(id, outcome.clone());
        self.emit(InteractionEventKind::Resolved, pending, Some(outcome))
            .await;
    }

    fn record(&self, id: &InteractionId, outcome: InteractionOutcome) {
        let mut state = self.lock();
        state.resolved.push_back((id.clone(), outcome));
        while state.resolved.len() > RESOLVED_HISTORY {
            state.resolved.pop_front();
        }
    }

    /// Already-resolved or never-seen, for a response or cancellation.
    fn resolution_error(&self, id: &InteractionId) -> InteractionError {
        if self
            .lock()
            .resolved
            .iter()
            .any(|(resolved, _)| resolved == id)
        {
            InteractionError::AlreadyResolved { id: id.clone() }
        } else {
            InteractionError::Unknown { id: id.clone() }
        }
    }

    async fn emit(
        &self,
        kind: InteractionEventKind,
        pending: PendingInteraction,
        outcome: Option<InteractionOutcome>,
    ) {
        self.bus
            .emit(crate::api::HarnessEvent::Interaction(InteractionEvent {
                kind,
                pending,
                outcome,
            }))
            .await;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A future that never completes when there is no timeout.
async fn expire_after(timeout_ms: Option<u64>) {
    match timeout_ms {
        Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        None => std::future::pending().await,
    }
}
