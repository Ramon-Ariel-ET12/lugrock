//! The event sink the loop writes to, and the tool executor.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Instant;

use crate::api::{
    AgentEvent, AgentHooks, AssistantMessage, BeforeToolCallResult, Message, SandboxSpec, Tool,
    ToolCall, ToolCallContext, ToolExecutionMode, ToolRequest, ToolResult, ToolResultMessage,
    ToolUpdateSink,
};
use async_trait::async_trait;
use futures::FutureExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::policies::gate::{GateOutcome, PolicyGate};

/// Where the loop publishes events. Implemented by the runtime and by test
/// harnesses that need to observe a loop without a full harness.
#[async_trait]
pub trait EmitSink: Send + Sync {
    /// Publishes one event.
    async fn emit(&self, event: AgentEvent);
}

/// A tool call that passed preparation and is ready to execute.
pub struct PreparedToolCall {
    /// The original call.
    pub tool_call: ToolCall,
    /// The tool that will run it.
    pub tool: Arc<dyn Tool>,
    /// Validated arguments.
    pub args: Value,
    /// The OS-level boundary the policy requires for this call, if any.
    pub sandbox: Option<SandboxSpec>,
}

impl std::fmt::Debug for PreparedToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedToolCall")
            .field("tool_call", &self.tool_call)
            .field("tool", &self.tool.descriptor().name)
            .field("args", &self.args)
            .field(
                "sandbox",
                &self.sandbox.as_ref().map(|spec| spec.label.as_str()),
            )
            .finish()
    }
}

/// A tool call after execution and post-processing.
#[derive(Debug)]
pub struct FinalizedToolCall {
    /// The original call.
    pub tool_call: ToolCall,
    /// Final result, after `afterToolCall` overrides.
    pub result: ToolResult,
    /// Whether the result is an error.
    pub is_error: bool,
    /// Execution duration; `None` when the tool did not run.
    pub duration_ms: Option<u64>,
}

/// Result of one assistant message's tool batch.
#[derive(Debug)]
pub struct ToolBatch {
    /// Result messages in assistant source order.
    pub messages: Vec<ToolResultMessage>,
    /// True when every result asked to terminate the run.
    pub terminate: bool,
}

/// Everything the executor needs from the active run.
pub struct ToolRunContext<'a> {
    /// Executable tools.
    pub tools: &'a [Arc<dyn Tool>],
    /// Hooks.
    pub hooks: &'a AgentHooks,
    /// Run cancellation.
    pub cancel: &'a CancellationToken,
    /// Event sink.
    pub emit: Arc<dyn EmitSink>,
    /// Assistant message that requested the calls.
    pub assistant: Arc<AssistantMessage>,
    /// Transcript at the time the batch starts.
    pub transcript: Arc<Vec<Message>>,
    /// The interaction surface, when the harness has one.
    pub interactions: Option<Arc<dyn crate::api::InteractionHost>>,
    /// The mandatory security gateway, when the harness has one.
    ///
    /// It is consulted for every call on this path, before the tool runs. The
    /// gateway being present is the normal case; its absence means the embedding
    /// built no policy gate at all.
    pub policy: Option<&'a PolicyGate>,
    /// The session's working directory, handed to every tool call.
    pub working_dir: &'a std::path::Path,
}

enum Preparation {
    Immediate(ToolResult),
    Prepared(PreparedToolCall),
}

/// Executes one assistant message's tool calls.
pub async fn execute_tool_calls(
    ctx: &ToolRunContext<'_>,
    calls: Vec<ToolCall>,
    mode: ToolExecutionMode,
) -> ToolBatch {
    let force_sequential = calls.iter().any(|call| {
        tool_named(ctx.tools, &call.name).and_then(|tool| tool.descriptor().execution_mode)
            == Some(ToolExecutionMode::Sequential)
    });
    if mode == ToolExecutionMode::Sequential || force_sequential {
        execute_sequential(ctx, calls).await
    } else {
        execute_parallel(ctx, calls).await
    }
}

/// Fails every tool call of a message truncated by the output token limit.
///
/// Streamed arguments may parse and still be incomplete, so none of them are
/// safe to execute; each is reported as an error so the model can re-issue it.
pub async fn fail_truncated_tool_calls(
    ctx: &ToolRunContext<'_>,
    calls: Vec<ToolCall>,
) -> ToolBatch {
    let mut messages = Vec::new();
    let mut finalized = Vec::new();
    for call in calls {
        ctx.emit
            .emit(AgentEvent::ToolExecutionStart {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                args: call.arguments.clone(),
            })
            .await;
        let finalized_call = FinalizedToolCall {
            tool_call: call,
            result: ToolResult::error(
                "Tool call was not executed: the response hit the output token limit, so its \
                 arguments may be truncated. Re-issue the tool call with complete arguments.",
            ),
            is_error: true,
            duration_ms: None,
        };
        emit_tool_end(ctx.emit.as_ref(), &finalized_call).await;
        let message = tool_result_message(&finalized_call);
        emit_message(ctx.emit.as_ref(), Message::ToolResult(message.clone())).await;
        messages.push(message);
        finalized.push(finalized_call);
    }
    ToolBatch {
        messages,
        terminate: should_terminate(&finalized),
    }
}

async fn execute_sequential(ctx: &ToolRunContext<'_>, calls: Vec<ToolCall>) -> ToolBatch {
    let mut messages = Vec::new();
    let mut finalized = Vec::new();
    for call in calls {
        ctx.emit
            .emit(AgentEvent::ToolExecutionStart {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                args: call.arguments.clone(),
            })
            .await;
        let finalized_call = match prepare(ctx, &call).await {
            Preparation::Immediate(result) => FinalizedToolCall {
                tool_call: call,
                is_error: result.is_error,
                result,
                duration_ms: None,
            },
            Preparation::Prepared(prepared) => execute_prepared(ctx, prepared).await,
        };
        emit_tool_end(ctx.emit.as_ref(), &finalized_call).await;
        let message = tool_result_message(&finalized_call);
        emit_message(ctx.emit.as_ref(), Message::ToolResult(message.clone())).await;
        messages.push(message);
        finalized.push(finalized_call);
    }
    ToolBatch {
        messages,
        terminate: should_terminate(&finalized),
    }
}

async fn execute_parallel(ctx: &ToolRunContext<'_>, calls: Vec<ToolCall>) -> ToolBatch {
    let mut slots: Vec<Option<FinalizedToolCall>> = (0..calls.len()).map(|_| None).collect();
    let mut prepared_calls: Vec<(usize, PreparedToolCall)> = Vec::new();

    for (index, call) in calls.into_iter().enumerate() {
        ctx.emit
            .emit(AgentEvent::ToolExecutionStart {
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                args: call.arguments.clone(),
            })
            .await;
        match prepare(ctx, &call).await {
            Preparation::Immediate(result) => {
                let finalized = FinalizedToolCall {
                    tool_call: call,
                    is_error: result.is_error,
                    result,
                    duration_ms: None,
                };
                emit_tool_end(ctx.emit.as_ref(), &finalized).await;
                slots[index] = Some(finalized);
            }
            Preparation::Prepared(prepared) => prepared_calls.push((index, prepared)),
        }
    }

    let futures = prepared_calls
        .into_iter()
        .map(|(index, prepared)| async move {
            let finalized = if ctx.cancel.is_cancelled() {
                FinalizedToolCall {
                    tool_call: prepared.tool_call,
                    result: ToolResult::error("Operation aborted"),
                    is_error: true,
                    duration_ms: None,
                }
            } else {
                execute_prepared(ctx, prepared).await
            };
            // Completions are announced in completion order, as in Pi.
            emit_tool_end(ctx.emit.as_ref(), &finalized).await;
            (index, finalized)
        });

    for (index, finalized) in futures::future::join_all(futures).await {
        slots[index] = Some(finalized);
    }

    let ordered = slots.into_iter().flatten().collect::<Vec<_>>();
    let mut messages = Vec::new();
    for finalized in &ordered {
        let message = tool_result_message(finalized);
        emit_message(ctx.emit.as_ref(), Message::ToolResult(message.clone())).await;
        messages.push(message);
    }
    ToolBatch {
        messages,
        terminate: should_terminate(&ordered),
    }
}

async fn prepare(ctx: &ToolRunContext<'_>, call: &ToolCall) -> Preparation {
    if ctx.cancel.is_cancelled() {
        return Preparation::Immediate(ToolResult::error("Operation aborted"));
    }
    let Some(tool) = tool_named(ctx.tools, &call.name) else {
        return Preparation::Immediate(ToolResult::error(format!("Tool {} not found", call.name)));
    };
    if let Some(error) = &call.arguments_error {
        return Preparation::Immediate(ToolResult::error(format!(
            "Invalid tool arguments for {}: {error}",
            call.name
        )));
    }
    if !call.arguments.is_object() {
        return Preparation::Immediate(ToolResult::error(format!(
            "Invalid tool arguments for {}: expected a JSON object",
            call.name
        )));
    }

    if let Some(hook) = &ctx.hooks.before_tool_call {
        let hook_context = crate::api::BeforeToolCallContext {
            assistant_message: ctx.assistant.clone(),
            tool_call: call.clone(),
            args: call.arguments.clone(),
            messages: ctx.transcript.clone(),
            interactions: ctx.interactions.clone(),
        };
        // A hook is extension code like a tool: a panic must become a refused call,
        // not a dead run. The tool never runs either way.
        let decision = match std::panic::AssertUnwindSafe(
            hook.before_tool_call(&hook_context, ctx.cancel.clone()),
        )
        .catch_unwind()
        .await
        {
            Ok(decision) => decision,
            Err(panic) => {
                let detail = panic_message(panic.as_ref());
                return Preparation::Immediate(ToolResult::error(format!(
                    "the before-tool-call hook panicked: {detail}; the tool was not run"
                )));
            }
        };
        if ctx.cancel.is_cancelled() {
            return Preparation::Immediate(ToolResult::error("Operation aborted"));
        }
        if let Some(BeforeToolCallResult {
            block: true,
            reason,
            terminate,
        }) = decision
        {
            let mut result = ToolResult::error(
                reason.unwrap_or_else(|| "Tool execution was blocked".to_string()),
            );
            result.terminate = terminate;
            return Preparation::Immediate(result);
        }
    }

    // The security gateway runs after the hooks and before anything executes.
    // A hook may block; it can never approve past the gateway.
    let sandbox = if let Some(gate) = ctx.policy {
        let request = ToolRequest::new(call.name.clone(), call.arguments.clone());
        match gate
            .check(&request, ctx.interactions.as_ref(), ctx.cancel)
            .await
        {
            GateOutcome::Allow { sandbox, .. } => sandbox,
            GateOutcome::Block { message, .. } => {
                return Preparation::Immediate(ToolResult::error(message));
            }
        }
    } else {
        None
    };
    if ctx.cancel.is_cancelled() {
        return Preparation::Immediate(ToolResult::error("Operation aborted"));
    }

    Preparation::Prepared(PreparedToolCall {
        tool_call: call.clone(),
        tool,
        args: call.arguments.clone(),
        sandbox,
    })
}

async fn execute_prepared(
    ctx: &ToolRunContext<'_>,
    prepared: PreparedToolCall,
) -> FinalizedToolCall {
    let started = Instant::now();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ToolResult>();
    let sink = ToolUpdateSink::new(Arc::new(move |result: ToolResult| {
        let _ = tx.send(result);
    }));

    // Updates are published live, and their delivery is awaited before the
    // `tool_execution_end` of this call, matching Pi.
    let forwarder = {
        let emit = ctx.emit.clone();
        let tool_call_id = prepared.tool_call.id.clone();
        let tool_name = prepared.tool_call.name.clone();
        let args = prepared.args.clone();
        tokio::spawn(async move {
            while let Some(partial) = rx.recv().await {
                emit.emit(AgentEvent::ToolExecutionUpdate {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    args: args.clone(),
                    partial: Arc::new(partial),
                })
                .await;
            }
        })
    };

    let call_context = ToolCallContext {
        tool_call_id: prepared.tool_call.id.clone(),
        args: prepared.args.clone(),
        cancel: ctx.cancel.clone(),
        on_update: sink,
        interactions: ctx.interactions.clone(),
        sandbox: prepared.sandbox.clone(),
        working_dir: ctx.working_dir.to_path_buf(),
    };
    let executed = AssertUnwindSafe(prepared.tool.execute(call_context))
        .catch_unwind()
        .await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).ok();

    let (mut result, mut is_error) = match executed {
        Ok(result) => {
            let is_error = result.is_error;
            (result, is_error)
        }
        Err(panic) => {
            let detail = panic_message(panic.as_ref());
            (
                ToolResult::error(format!(
                    "Tool {} panicked: {detail}",
                    prepared.tool_call.name
                )),
                true,
            )
        }
    };
    // Dropping the sink ends the forwarder; await it so no update can arrive
    // after this call's `tool_execution_end`.
    let _ = forwarder.await;

    // An aborted run always reports an error result, whatever the tool said.
    if ctx.cancel.is_cancelled() && !is_error {
        result = ToolResult::error("Operation aborted");
        is_error = true;
    }

    if let Some(hook) = &ctx.hooks.after_tool_call {
        let hook_context = crate::api::AfterToolCallContext {
            assistant_message: ctx.assistant.clone(),
            tool_call: prepared.tool_call.clone(),
            args: prepared.args.clone(),
            result: result.clone(),
            is_error,
        };
        // The result already exists; a panicking hook loses its chance to rewrite
        // it rather than failing the call.
        let overrides = match std::panic::AssertUnwindSafe(
            hook.after_tool_call(&hook_context, ctx.cancel.clone()),
        )
        .catch_unwind()
        .await
        {
            Ok(overrides) => overrides,
            Err(panic) => {
                let detail = panic_message(panic.as_ref());
                tracing::warn!(panic = %detail, "the after-tool-call hook panicked");
                None
            }
        };
        if let Some(overrides) = overrides {
            if let Some(content) = overrides.content {
                result.content = content;
                result.details = None;
            }
            if let Some(details) = overrides.details {
                result.details = details;
            }
            if let Some(usage) = overrides.usage {
                result.usage = Some(usage);
            }
            if let Some(terminate) = overrides.terminate {
                result.terminate = terminate;
            }
            if let Some(is_error_override) = overrides.is_error {
                is_error = is_error_override;
            }
        }
    }

    FinalizedToolCall {
        tool_call: prepared.tool_call,
        result,
        is_error,
        duration_ms,
    }
}

fn tool_named(tools: &[Arc<dyn Tool>], name: &str) -> Option<Arc<dyn Tool>> {
    tools
        .iter()
        .find(|tool| tool.descriptor().name == name)
        .cloned()
}

/// A batch terminates only when it produced results and every one asked for it.
fn should_terminate(finalized: &[FinalizedToolCall]) -> bool {
    !finalized.is_empty() && finalized.iter().all(|call| call.result.terminate)
}

async fn emit_tool_end(sink: &dyn EmitSink, finalized: &FinalizedToolCall) {
    sink.emit(AgentEvent::ToolExecutionEnd {
        tool_call_id: finalized.tool_call.id.clone(),
        tool_name: finalized.tool_call.name.clone(),
        result: Arc::new(finalized.result.clone()),
        is_error: finalized.is_error,
        duration_ms: finalized.duration_ms,
    })
    .await;
}

/// Emits `message_start` and `message_end` for a non-streamed message.
pub async fn emit_message(sink: &dyn EmitSink, message: Message) {
    let message = Arc::new(message);
    sink.emit(AgentEvent::MessageStart {
        message: message.clone(),
    })
    .await;
    sink.emit(AgentEvent::MessageEnd { message }).await;
}

/// Builds the transcript message of a finalized tool call.
#[must_use]
pub fn tool_result_message(finalized: &FinalizedToolCall) -> ToolResultMessage {
    ToolResultMessage {
        tool_call_id: finalized.tool_call.id.clone(),
        tool_name: finalized.tool_call.name.clone(),
        content: finalized.result.content.clone(),
        details: finalized.result.details.clone(),
        usage: finalized.result.usage,
        is_error: finalized.is_error,
        duration_ms: finalized.duration_ms,
        timestamp: crate::api::now_millis(),
    }
}

/// Human-readable text of a caught panic, for a result the caller can report.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}
