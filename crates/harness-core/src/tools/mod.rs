//! Tool execution: the one path every model-requested call goes through.
//!
//! The contract — [`crate::api::Tool`], [`crate::api::ToolDescriptor`],
//! [`crate::api::ToolResult`] — lives in the API module. [`execution`] owns the
//! runtime half: argument validation, the `before_tool_call` hook, the mandatory
//! [`crate::policies::PolicyGate`], sequential and parallel batches, panic
//! containment, and the result message the transcript receives.

pub mod execution;

pub use self::execution::{
    EmitSink, FinalizedToolCall, PreparedToolCall, ToolBatch, ToolRunContext, emit_message,
    execute_tool_calls, fail_truncated_tool_calls, tool_result_message,
};
