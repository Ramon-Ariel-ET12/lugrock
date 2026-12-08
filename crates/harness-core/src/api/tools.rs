//! Tool contract and the two user-message queue modes.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::api::content::Content;
use crate::api::usage::Usage;

/// How tool calls from one assistant message are executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionMode {
    /// One call at a time, in assistant source order.
    Sequential,
    /// Preflight in order, execute concurrently, report results in source order.
    #[default]
    Parallel,
}

/// How many queued user messages one drain point injects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueMode {
    /// Drain every queued message.
    All,
    /// Drain only the oldest queued message.
    #[default]
    OneAtATime,
}

/// A tool declaration as it reaches the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDeclaration {
    /// Tool name the model calls.
    pub name: String,
    /// Description shown to the model.
    pub description: String,
    /// JSON Schema of the arguments object.
    pub parameters: Value,
}

/// Public description of an executable tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    /// Tool name.
    pub name: String,
    /// Human-readable label for interfaces.
    pub label: String,
    /// Description shown to the model.
    pub description: String,
    /// JSON Schema of the arguments object.
    pub parameters: Value,
    /// Per-tool execution mode override.
    pub execution_mode: Option<ToolExecutionMode>,
}

impl ToolDescriptor {
    /// The model-facing declaration for this tool.
    #[must_use]
    pub fn declaration(&self) -> ToolDeclaration {
        ToolDeclaration {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }
}

/// Result of one tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    /// Content returned to the model.
    pub content: Vec<Content>,
    /// Structured details for interfaces and logs; never sent to the model.
    pub details: Option<Value>,
    /// Report failure without panicking; the model sees an error result.
    pub is_error: bool,
    /// Hint that the run should stop after this batch, honoured only when every
    /// result in the batch asks for it.
    pub terminate: bool,
    /// Usage of the tool itself, if it called a model.
    pub usage: Option<Usage>,
}

impl ToolResult {
    /// A successful text result.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![Content::text(text)],
            details: None,
            is_error: false,
            terminate: false,
            usage: None,
        }
    }

    /// A failed result, reported to the model as an error.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![Content::text(message)],
            details: None,
            is_error: true,
            terminate: false,
            usage: None,
        }
    }

    /// The concatenated text content, for interfaces and tests.
    #[must_use]
    pub fn text_content(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            match block {
                Content::Text(t) => {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&t.text);
                }
                Content::Image(_) => {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str("[image]");
                }
                Content::Thinking(_) | Content::ToolCall(_) => {}
            }
        }
        out
    }
}

/// Sink a running tool uses to publish partial results.
#[derive(Clone, Default)]
pub struct ToolUpdateSink(Option<Arc<dyn Fn(ToolResult) + Send + Sync>>);

impl ToolUpdateSink {
    /// Creates a sink from a callback.
    #[must_use]
    pub fn new(callback: Arc<dyn Fn(ToolResult) + Send + Sync>) -> Self {
        Self(Some(callback))
    }

    /// A sink that discards updates.
    #[must_use]
    pub fn noop() -> Self {
        Self(None)
    }

    /// Publishes a partial result. Calls after the tool returns are ignored by
    /// the runtime, mirroring Pi's per-execution callback scope.
    pub fn send(&self, result: ToolResult) {
        if let Some(callback) = &self.0 {
            callback(result);
        }
    }
}

impl std::fmt::Debug for ToolUpdateSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ToolUpdateSink")
            .field(&self.0.is_some())
            .finish()
    }
}

/// Everything a tool receives for one call.
#[derive(Clone)]
pub struct ToolCallContext {
    /// Provider-assigned call id.
    pub tool_call_id: String,
    /// Validated arguments (always a JSON object).
    pub args: Value,
    /// Cancelled when the run is aborted; tools must observe it.
    pub cancel: CancellationToken,
    /// Partial-result sink, scoped to this call.
    pub on_update: ToolUpdateSink,
    /// The interaction surface, for tools that ask the user (`ask_user`).
    ///
    /// `None` when the runtime has no interaction hub; a tool that needs an
    /// answer must treat `None` as "cannot ask" and fail closed.
    pub interactions: Option<Arc<dyn crate::api::interaction::InteractionHost>>,
    /// The OS-level boundary the active policy requires for this call.
    ///
    /// A tool that spawns a process must apply it: spawn
    /// `<launcher> <launcher_args…> -- <program> <args…>` instead of the
    /// program directly, and report a launcher failure as an error result
    /// rather than running unconstrained. `None` means the policy requires no
    /// boundary; it never means "ignore the decision".
    pub sandbox: Option<crate::api::policy::SandboxSpec>,
    /// The session's working directory: the canonical workspace root the runtime
    /// authorized for this run.
    ///
    /// A tool that spawns a process or resolves a relative path uses it when the
    /// call names no directory of its own, so a session resumed from another
    /// workspace operates there instead of in the directory the process happened
    /// to start in.
    pub working_dir: std::path::PathBuf,
}

impl std::fmt::Debug for ToolCallContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCallContext")
            .field("tool_call_id", &self.tool_call_id)
            .field("args", &self.args)
            .field("on_update", &self.on_update)
            .field("interactions", &self.interactions.is_some())
            .field(
                "sandbox",
                &self.sandbox.as_ref().map(|spec| spec.label.as_str()),
            )
            .finish_non_exhaustive()
    }
}

/// An executable tool.
///
/// Tools are an extension capability: an extension registers them through
/// [`crate::api::ExtensionContext::register_tool`], and the composition layer can also
/// add them directly to a harness configuration. The agent loop never learns
/// which extension a tool came from.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Name, label, schema and mode of this tool.
    fn descriptor(&self) -> ToolDescriptor;

    /// Executes one call. Returning [`ToolResult`] with `is_error` is preferred
    /// over panicking; the runtime converts a panic into an error result.
    async fn execute(&self, ctx: ToolCallContext) -> ToolResult;
}
