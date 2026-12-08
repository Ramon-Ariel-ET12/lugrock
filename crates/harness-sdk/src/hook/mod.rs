//! Pipeline hooks: `prepare_request`, `prepare_next_turn`, `finish_turn`,
//! `before_tool_call`, `after_tool_call`.
//!
//! Every hook is optional. A hook may block a call or adjust the request; it must
//! not panic, and the runtime contains one that does.

pub use harness_core::api::{
    AfterToolCallContext, AfterToolCallHook, AfterToolCallResult, AgentHooks,
    BeforeToolCallContext, BeforeToolCallHook, BeforeToolCallResult, FinishTurnHook,
    PrepareNextTurnHook, PrepareRequestHook, RequestAdjustment, TurnContext, TurnDecision,
};
