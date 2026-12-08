//! Building a tool-call policy.
//!
//! Every registered policy evaluates every tool call; decisions merge by rank
//! (`deny > ask > allow`), so one policy can never widen another. A policy also
//! receives the session's [`ExecutionContext`] — its workspace, id and sandbox
//! request — and never inspects another session.
//!
//! The gateway that runs the policies is part of the runtime, not of a policy:
//! an extension contributes a decision, not an execution path.

pub use harness_core::api::{
    ALLOW_ONCE, ALLOW_SESSION, ExecutionContext, PolicyAsk, PolicyDecision, PolicyDeny, REJECT,
    SandboxSpec, ToolPolicy, ToolRequest,
};
