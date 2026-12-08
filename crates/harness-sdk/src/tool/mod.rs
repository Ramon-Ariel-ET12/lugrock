//! Building a tool the model can call.
//!
//! A tool's identity is its name. The runtime validates the arguments, consults
//! every registered policy before execution, and returns the result to the
//! model; a tool only executes. The same [`Tool`] contract is used by the
//! composition layer's own tools and by an extension's.

pub use harness_core::api::{
    Content, QueueMode, Tool, ToolCallContext, ToolDeclaration, ToolDescriptor, ToolExecutionMode,
    ToolResult, ToolUpdateSink, Usage,
};
