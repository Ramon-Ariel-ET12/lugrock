//! Tool-call policy: the mandatory gateway every tool invocation passes, and the
//! session workspace it evaluates in.
//!
//! The contract — [`crate::api::ToolPolicy`], [`crate::api::PolicyDecision`],
//! [`crate::api::ExecutionContext`] — lives in the API module. [`gate`] owns the
//! runtime half: policy merge (strictest wins), the `ask` flow through the
//! interaction hub, and the session's private temporary workspace.

pub mod gate;

pub use self::gate::{GateOutcome, PolicyGate};
