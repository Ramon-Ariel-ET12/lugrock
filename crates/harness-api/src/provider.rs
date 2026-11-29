//! The provider contract: everything the harness needs in order to talk to a
//! model without knowing a single wire detail.

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::content::{BlockKind, ToolCall};
use crate::ids::ProviderId;
use crate::message::{AssistantMessage, Message};
use crate::model::{ModelId, ModelInfo};
use crate::thinking::ThinkingLevel;
use crate::tools::ToolDeclaration;
use crate::usage::AccountCredits;

/// Static provider metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMetadata {
    /// Provider id used in [`ModelId`]s (`"command-code"`).
    pub id: ProviderId,
    /// Display name for interfaces (`"Command Code"`).
    pub display_name: String,
    /// Extension version.
    pub version: String,
}

/// One normalised model request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionRequest {
    /// Model to call, including its metadata.
    pub model: ModelInfo,
    /// Transcript to send, already in LLM shape.
    pub messages: Vec<Message>,
    /// Tools the model may call.
    pub tools: Vec<ToolDeclaration>,
    /// Requested reasoning effort.
    pub thinking_level: ThinkingLevel,
    /// Output token cap; `None` lets the provider use the model default.
    pub max_output_tokens: Option<u32>,
    /// Session id for cache-aware backends.
    pub session_id: Option<String>,
}

/// One normalised streaming event.
///
/// The variants mirror pi-ai's `AssistantMessageEvent`: a `Start`, zero or more
/// block events, and exactly one terminal `Done` or `Error`. `partial` is the
/// live response so far, shared by `Arc` so forwarding a delta costs one
/// refcount bump.
#[derive(Debug, Clone)]
pub enum ProviderEvent {
    /// Generation started and the response skeleton exists.
    Start {
        /// Partial assistant message.
        partial: Arc<AssistantMessage>,
    },
    /// A content block was opened at `index`.
    BlockStart {
        /// Block index in the message content.
        index: u32,
        /// Block kind.
        kind: BlockKind,
        /// Partial assistant message.
        partial: Arc<AssistantMessage>,
    },
    /// A content block grew by `delta`.
    BlockDelta {
        /// Block index in the message content.
        index: u32,
        /// Block kind.
        kind: BlockKind,
        /// Incremental text.
        delta: String,
        /// Partial assistant message.
        partial: Arc<AssistantMessage>,
    },
    /// A content block was closed with its authoritative content.
    BlockEnd {
        /// Block index in the message content.
        index: u32,
        /// Block kind.
        kind: BlockKind,
        /// Final block content (text, reasoning, or raw argument JSON).
        content: String,
        /// Partial assistant message.
        partial: Arc<AssistantMessage>,
    },
    /// A tool call block was completed and parsed.
    ToolCallEnd {
        /// Block index in the message content.
        index: u32,
        /// Parsed tool call.
        tool_call: ToolCall,
        /// Partial assistant message.
        partial: Arc<AssistantMessage>,
    },
    /// The response finished successfully.
    Done {
        /// Final assistant message.
        message: Arc<AssistantMessage>,
    },
    /// The response failed or was aborted.
    Error {
        /// Final assistant message with `stop_reason` `Error` or `Aborted`.
        message: Arc<AssistantMessage>,
    },
}

impl fmt::Display for ProviderEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start { .. } => f.write_str("start"),
            Self::BlockStart { index, kind, .. } => write!(f, "block_start({index},{kind:?})"),
            Self::BlockDelta { index, kind, .. } => write!(f, "block_delta({index},{kind:?})"),
            Self::BlockEnd { index, kind, .. } => write!(f, "block_end({index},{kind:?})"),
            Self::ToolCallEnd { index, .. } => write!(f, "tool_call_end({index})"),
            Self::Done { .. } => f.write_str("done"),
            Self::Error { .. } => f.write_str("error"),
        }
    }
}

/// Streaming provider output.
pub type ProviderStream = Pin<Box<dyn Stream<Item = ProviderEvent> + Send + 'static>>;

/// Whether a provider can report an account credit balance at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditsCapability {
    /// The provider returns a balance.
    Available,
    /// The provider has no balance endpoint; interfaces must show `unavailable`.
    Unavailable,
}

/// A provider failure that prevented the request from starting.
///
/// Failures after [`ProviderEvent::Start`] are encoded in the stream as
/// [`ProviderEvent::Error`], never returned here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProviderError {
    /// Missing or rejected credentials.
    #[error("authentication failed: {message}")]
    Auth {
        /// Explanation from the provider, if any.
        message: String,
    },
    /// The model is not served on the endpoint the provider chose.
    #[error("model {model} is not supported: {message}")]
    UnsupportedModel {
        /// Model id that was requested.
        model: String,
        /// Explanation from the provider.
        message: String,
    },
    /// The request was rejected or the endpoint failed.
    #[error("HTTP {status}: {message}")]
    Http {
        /// HTTP status code.
        status: u16,
        /// Error message or body excerpt.
        message: String,
        /// Provider error code, when present.
        code: Option<String>,
    },
    /// The connection or body stream failed.
    #[error("transport error: {0}")]
    Transport(String),
    /// The provider response did not match the protocol it answered on.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The request was cancelled before it started.
    #[error("request cancelled")]
    Cancelled,
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

/// A model provider contributed by an extension.
///
/// Implementations own their protocol details (endpoints, auth headers,
/// serialization, SSE parsing). The harness only sees [`CompletionRequest`],
/// [`ProviderEvent`] and [`ModelInfo`].
#[async_trait]
pub trait Provider: Send + Sync {
    /// Static metadata.
    fn metadata(&self) -> ProviderMetadata;

    /// Fetches the current model catalog. Called at most once per harness
    /// lifetime, and again only when a caller asks for a refresh.
    async fn discover_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError>;

    /// Provider-selected default model, for example a model it verified as free.
    fn default_model(&self) -> Option<ModelId> {
        None
    }

    /// Starts one streaming completion.
    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError>;

    /// Account credit balance, when the provider can report one.
    async fn account_credits(&self, _cancel: CancellationToken) -> Option<AccountCredits> {
        None
    }

    /// Whether [`Provider::account_credits`] can ever return a value.
    fn credits_capability(&self) -> CreditsCapability {
        CreditsCapability::Unavailable
    }
}
