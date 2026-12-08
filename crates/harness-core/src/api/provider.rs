//! The provider contract: everything the harness needs in order to talk to a
//! model without knowing a single wire detail.

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::api::content::{BlockKind, ToolCall};
use crate::api::ids::ProviderId;
use crate::api::message::{AssistantMessage, Message};
use crate::api::model::{ModelId, ModelInfo};
use crate::api::thinking::ThinkingLevel;
use crate::api::tools::ToolDeclaration;
use crate::api::usage::{AccountCredits, CostClass};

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
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
    /// The credentials are valid but the plan, region or content policy refused the request.
    #[error("permission denied (HTTP {status}): {message}")]
    PermissionDenied {
        /// HTTP status code.
        status: u16,
        /// Provider error code, when present.
        code: Option<String>,
        /// Error message.
        message: String,
    },
    /// The request body or route was invalid; retrying the same request cannot help.
    #[error("invalid request (HTTP {status}): {message}")]
    InvalidRequest {
        /// HTTP status code.
        status: u16,
        /// Provider error code, when present.
        code: Option<String>,
        /// Error message.
        message: String,
    },
    /// The request body exceeds the provider's documented limit.
    #[error("request body too large: {message}")]
    RequestTooLarge {
        /// Explanation, including the limit when known.
        message: String,
    },
    /// The provider rate-limited the request after the retry budget was spent.
    #[error("rate limited: {message}")]
    RateLimited {
        /// Retry delay the provider asked for, when it sent one.
        retry_after_ms: Option<u64>,
        /// Error message.
        message: String,
    },
    /// The provider refused the request under a policy of its own.
    ///
    /// A vendor policy — zero-data-retention routing with no capable upstream,
    /// a region restriction, a content policy — is reported as a refusal with
    /// the vendor's code rather than as a variant named after one vendor's
    /// feature: the contract says what happened, the provider says why.
    #[error("request refused: {message}")]
    Refused {
        /// The provider's own error code, when it sent one.
        code: Option<String>,
        /// Model that was refused, when known.
        model: Option<String>,
        /// Explanation from the provider, including what policy refused it.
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

/// How a provider wants an unattended model choice restricted.
///
/// A provider that publishes no prices needs no rule. One that does can say that
/// only a verified-free model may be chosen without the user's explicit opt-in;
/// the runtime applies the same rule whether the provider is linked in or runs
/// behind the process wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelection {
    /// Only a model the catalog proves free may be chosen automatically.
    #[serde(default)]
    pub require_verified_free: bool,
    /// The user opted in to paid or unknown models.
    #[serde(default)]
    pub allow_paid: bool,
}

impl Default for ModelSelection {
    fn default() -> Self {
        Self {
            require_verified_free: false,
            allow_paid: true,
        }
    }
}

impl ModelSelection {
    /// No restriction: every model may be chosen automatically.
    #[must_use]
    pub fn any() -> Self {
        Self::default()
    }

    /// A provider's rule that automatic choices must stay verified free.
    #[must_use]
    pub fn verified_free_only() -> Self {
        Self {
            require_verified_free: true,
            allow_paid: false,
        }
    }

    /// True when `model` may be chosen without the user pinning it.
    #[must_use]
    pub fn allows(&self, model: &ModelInfo) -> bool {
        !self.require_verified_free
            || self.allow_paid
            || model.cost_class == CostClass::VerifiedFree
    }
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

    /// Returns the provider's model catalog.
    ///
    /// The core reaches a provider through [`Provider::refresh_models`], whose
    /// default calls this method. Implement this when one discovery is enough; a
    /// provider with a separate live endpoint implements `refresh_models` and can
    /// keep this as the cached initial fetch (as the Command Code extension does).
    async fn discover_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError>;

    /// Fetches the live model catalog, replacing the cached one on success.
    ///
    /// The core calls this for the first load and for `refresh_model_catalog`.
    /// The default rediscovers through [`Provider::discover_models`].
    async fn refresh_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.discover_models(cancel).await
    }

    /// Provider-selected default model, for example a model it verified as free.
    fn default_model(&self) -> Option<ModelId> {
        None
    }

    /// How the runtime must restrict an unattended model choice.
    ///
    /// `None` (the default) means every model may be chosen. A provider with a
    /// spending rule returns its [`ModelSelection`], which the registry applies
    /// before falling back to the first model. The process wire carries the same
    /// value, so a packaged provider cannot be selected more loosely than a
    /// linked one.
    fn selection_policy(&self) -> Option<ModelSelection> {
        None
    }

    /// Whether the runtime may choose `model` automatically when the user has
    /// not pinned one.
    ///
    /// Derived from [`Provider::selection_policy`]; a provider overrides the
    /// policy, not this predicate.
    fn is_auto_selectable(&self, model: &ModelInfo) -> bool {
        self.selection_policy()
            .is_none_or(|policy| policy.allows(model))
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

    /// Ways a user can sign this provider in.
    ///
    /// Empty (the default) means the provider needs no account, or reads its
    /// credential from the environment only. A non-empty list is what `/login`
    /// offers: the runtime asks one method, the provider runs the flow, and the
    /// resulting [`crate::api::auth::Credential`] is stored under this provider's id.
    ///
    /// Methods carry their own flow, so a browser redirect and a pasted token
    /// are one code path in the runtime and one shape in an interface.
    fn auth_methods(&self) -> Vec<crate::api::auth::AuthMethod> {
        Vec::new()
    }

    /// Adopts a credential the store returned at startup.
    ///
    /// Called before the first request, and again after a login, so a provider
    /// can swap its key without a rebuild. The default does nothing: a provider
    /// that reads the environment has nothing to adopt.
    fn set_credential(&self, _credential: crate::api::auth::Credential) {}

    /// Whether this provider can serve requests right now.
    ///
    /// `None` means "the provider always answers": it either has a credential or
    /// does not need one. `Some(reason)` reports a provider that is registered
    /// but unusable — no key yet, an expired token — so the interface can say so
    /// and offer `/login` instead of failing a request with a transport error.
    fn readiness(&self) -> Option<String> {
        None
    }

    /// Checks a credential before the runtime stores it.
    ///
    /// A login that produces a bad key should say so while the user is still in
    /// the flow, not on the next request. `Err` is shown verbatim, so it must be
    /// a sentence and must not contain the secret.
    async fn verify_credential(
        &self,
        _credential: &crate::api::auth::Credential,
    ) -> Result<(), String> {
        Ok(())
    }
}
