//! The event bus and its ordering guarantees.
//!
//! Event *types* are part of the contract ([`crate::api::AgentEvent`],
//! [`crate::api::HarnessEvent`]); [`bus`] is the runtime that publishes them:
//! one total order, awaited delivery to each subscriber, a bounded journal for a
//! late frontend, and cleanup of dropped subscribers.

pub mod bus;

pub use self::bus::EventBus;
pub use crate::api::Subscription;
