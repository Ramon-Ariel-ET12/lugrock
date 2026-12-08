//! Pipelines hooks the runtime calls at fixed points, mirroring Pi's
//! `prepareRequest`, `prepareNextTurn`, `finishTurn`, `beforeToolCall` and
//! `afterToolCall`.
//!
//! Every hook is optional. Hooks must not panic; a panicking hook is caught and
//! treated as a runtime error by the caller.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::api::content::Content;
use crate::api::content::ToolCall;
use crate::api::message::{AssistantMessage, Message, ToolResultMessage};
use crate::api::model::ModelId;
use crate::api::thinking::ThinkingLevel;
use crate::api::tools::ToolResult;
use crate::api::usage::Usage;

/// State handed to hooks that inspect a completed turn.
#[derive(Debug, Clone)]
pub struct TurnContext {
    /// 1-based turn index.
    pub turn_index: u32,
    /// The assistant message that completed the turn.
    pub message: Arc<AssistantMessage>,
    /// Tool results produced in the turn.
    pub tool_results: Vec<Arc<ToolResultMessage>>,
    /// Transcript after the turn's messages were appended.
    pub messages: Arc<Vec<Message>>,
}

/// What `finishTurn` decided about the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnDecision {
    /// Guarantee one more provider request.
    Continue,
    /// Stop after this turn, without polling queues.
    End,
}

/// Replacement request settings produced by `prepareRequest`/`prepareNextTurn`.
///
/// Transcript replacement is intentionally not offered: the transcript is owned
/// by the runtime, so a hook cannot desynchronise state and request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestAdjustment {
    /// Model for the next request.
    pub model: Option<ModelId>,
    /// Thinking level for the next request.
    pub thinking_level: Option<ThinkingLevel>,
    /// Output token cap for the next request.
    pub max_output_tokens: Option<u32>,
}

/// Called immediately before every provider request, including the first.
#[async_trait]
pub trait PrepareRequestHook: Send + Sync {
    /// Returns request adjustments, or `None` to keep the current settings.
    async fn prepare_request(
        &self,
        turn_index: u32,
        cancel: CancellationToken,
    ) -> Option<RequestAdjustment>;
}

/// Called after `turn_end` when the loop will continue.
#[async_trait]
pub trait PrepareNextTurnHook: Send + Sync {
    /// Returns request adjustments for the next turn.
    async fn prepare_next_turn(
        &self,
        turn: &TurnContext,
        cancel: CancellationToken,
    ) -> Option<RequestAdjustment>;
}

/// Called after the assistant message and its tool results, before `turn_end`.
#[async_trait]
pub trait FinishTurnHook: Send + Sync {
    /// Decides whether the run continues. `None` preserves normal scheduling.
    async fn finish_turn(
        &self,
        turn: &TurnContext,
        cancel: CancellationToken,
    ) -> Option<TurnDecision>;
}

/// Context passed to `beforeToolCall`, after argument validation.
#[derive(Clone)]
pub struct BeforeToolCallContext {
    /// The assistant message that requested the call.
    pub assistant_message: Arc<AssistantMessage>,
    /// The raw tool call.
    pub tool_call: ToolCall,
    /// Parsed arguments.
    pub args: Value,
    /// Transcript at preparation time.
    pub messages: Arc<Vec<Message>>,
    /// The interaction surface, so a policy hook can ask the user.
    ///
    /// `None` when the runtime has no interaction hub (a harness built without
    /// one, or a test constructing the context directly). A hook that needs an
    /// answer must treat `None` as "cannot ask" and fail closed.
    pub interactions: Option<Arc<dyn crate::api::interaction::InteractionHost>>,
}

impl std::fmt::Debug for BeforeToolCallContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BeforeToolCallContext")
            .field("tool_call", &self.tool_call)
            .field("args", &self.args)
            .field("interactions", &self.interactions.is_some())
            .finish_non_exhaustive()
    }
}

/// Decision returned by `beforeToolCall`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BeforeToolCallResult {
    /// Prevent execution and emit an error tool result.
    pub block: bool,
    /// Text shown in the blocked result.
    pub reason: Option<String>,
    /// Ask the run to stop after this batch (honoured only if every result agrees).
    pub terminate: bool,
}

impl BeforeToolCallResult {
    /// Blocks the call with a reason.
    #[must_use]
    pub fn blocked(reason: impl Into<String>) -> Self {
        Self {
            block: true,
            reason: Some(reason.into()),
            terminate: false,
        }
    }
}

/// Called after a tool executes, before `tool_execution_end`.
#[async_trait]
pub trait BeforeToolCallHook: Send + Sync {
    /// Returns a block decision, or `None` to let the call run.
    async fn before_tool_call(
        &self,
        context: &BeforeToolCallContext,
        cancel: CancellationToken,
    ) -> Option<BeforeToolCallResult>;
}

/// Context passed to `afterToolCall`.
#[derive(Debug, Clone)]
pub struct AfterToolCallContext {
    /// The assistant message that requested the call.
    pub assistant_message: Arc<AssistantMessage>,
    /// The raw tool call.
    pub tool_call: ToolCall,
    /// Parsed arguments.
    pub args: Value,
    /// Result before overrides.
    pub result: ToolResult,
    /// Whether the result is currently treated as an error.
    pub is_error: bool,
}

/// Field-by-field override returned by `afterToolCall`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AfterToolCallResult {
    /// Replaces the content array in full.
    pub content: Option<Vec<Content>>,
    /// Replaces the details payload; `Some(None)` clears it.
    pub details: Option<Option<Value>>,
    /// Replaces the error flag.
    pub is_error: Option<bool>,
    /// Replaces the early-termination hint.
    pub terminate: Option<bool>,
    /// Replaces the tool usage.
    pub usage: Option<Usage>,
}

/// Called after a tool executes, before its result is announced.
#[async_trait]
pub trait AfterToolCallHook: Send + Sync {
    /// Returns overrides, or `None` to keep the executed result.
    async fn after_tool_call(
        &self,
        context: &AfterToolCallContext,
        cancel: CancellationToken,
    ) -> Option<AfterToolCallResult>;
}

/// The set of hooks a harness runs. All fields default to absent.
#[derive(Clone, Default)]
pub struct AgentHooks {
    /// Before every provider request.
    pub prepare_request: Option<Arc<dyn PrepareRequestHook>>,
    /// Before every follow-up turn.
    pub prepare_next_turn: Option<Arc<dyn PrepareNextTurnHook>>,
    /// Before `turn_end`.
    pub finish_turn: Option<Arc<dyn FinishTurnHook>>,
    /// Before a tool executes.
    pub before_tool_call: Option<Arc<dyn BeforeToolCallHook>>,
    /// After a tool executes.
    pub after_tool_call: Option<Arc<dyn AfterToolCallHook>>,
}

impl std::fmt::Debug for AgentHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHooks")
            .field("prepare_request", &self.prepare_request.is_some())
            .field("prepare_next_turn", &self.prepare_next_turn.is_some())
            .field("finish_turn", &self.finish_turn.is_some())
            .field("before_tool_call", &self.before_tool_call.is_some())
            .field("after_tool_call", &self.after_tool_call.is_some())
            .finish()
    }
}
