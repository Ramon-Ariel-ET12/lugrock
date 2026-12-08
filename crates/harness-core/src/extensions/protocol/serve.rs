//! The extension's half: announce, register, answer calls.
//!
//! An extension binary is a few lines:
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use harness_core::api::Provider;
//! # async fn demo(provider: Arc<dyn Provider>) -> Result<(), harness_core::extensions::protocol::ServeError> {
//! harness_core::extensions::protocol::serve(
//!     harness_core::extensions::protocol::ExtensionIdentity {
//!         id: "demo".into(),
//!         name: "Demo".into(),
//!         version: "1.0.0".into(),
//!         description: String::new(),
//!     },
//!     provider,
//! )
//! .await
//! # }
//! ```
//!
//! An extension built outside this crate reaches the same helpers through the
//! SDK: `harness_sdk::extension::serve`, `harness_sdk::extension::ExtensionIdentity`.
//!
//! Everything else — the handshake, the frame loop, cancellation, streaming, and
//! routing a sign-in flow's questions back to the interface — is here, so a
//! provider author writes a `Provider` and nothing else.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::api::{AuthInteraction, HarnessError, InteractionOutcome, InteractionRequest, Provider};
use futures_util::StreamExt as _;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::extensions::protocol::frame::{
    AuthMethodDescriptor, Call, CallReply, CapabilityDescriptor, ExtensionIdentity, Frame,
    FrameError, Reject, Reply, Request, WireError, read_frame, write_frame,
};

/// Why serving stopped.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// The pipe failed, or the line was not a frame.
    #[error("{0}")]
    Frame(#[from] FrameError),
    /// The host refused this extension.
    #[error("the runtime refused this extension: {reason}")]
    Rejected {
        /// What the host said.
        reason: String,
    },
    /// The host went away without shutting down.
    #[error("the runtime closed the connection")]
    Closed,
}

/// Runs a provider extension until the host shuts it down.
///
/// # Errors
///
/// Fails when the handshake is refused, when the pipe breaks, or when the frame
/// stream is not protocol.
pub async fn serve(
    identity: ExtensionIdentity,
    provider: Arc<dyn Provider>,
) -> Result<(), ServeError> {
    serve_with_api(identity, provider, crate::api::API_VERSION).await
}

/// Serves a provider while claiming a specific contract version.
///
/// Only a test needs this, to prove that a runtime refuses a package built
/// against another version instead of running it half-way.
///
/// # Errors
///
/// Same as [`serve`].
pub async fn serve_with_api(
    identity: ExtensionIdentity,
    provider: Arc<dyn Provider>,
    api: &str,
) -> Result<(), ServeError> {
    let incoming = tokio::io::BufReader::new(tokio::io::stdin());
    serve_on_api(identity, provider, api, incoming).await
}

/// Serves a provider over an arbitrary pipe, for tests.
///
/// # Errors
///
/// Same as [`serve`].
#[allow(dead_code)]
pub async fn serve_on<R>(
    identity: ExtensionIdentity,
    provider: Arc<dyn Provider>,
    incoming: R,
) -> Result<(), ServeError>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    serve_on_api(identity, provider, crate::api::API_VERSION, incoming).await
}

/// Serves over an arbitrary pipe while claiming a specific contract version.
///
/// # Errors
///
/// Same as [`serve`].
pub async fn serve_on_api<R>(
    identity: ExtensionIdentity,
    provider: Arc<dyn Provider>,
    api: &str,
    mut incoming: R,
) -> Result<(), ServeError>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    // One task owns stdout: every producer sends frames to it, so two concurrent
    // calls can never interleave half a line.
    let (frames, mut outgoing) = mpsc::unbounded_channel::<Frame>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(frame) = outgoing.recv().await {
            if write_frame(&mut stdout, &frame).await.is_err() {
                return;
            }
        }
    });

    let calls = CallClient {
        frames: frames.clone(),
        pending: Arc::default(),
        next: Arc::new(AtomicU64::new(1)),
    };

    let send = |frame: Frame| {
        let frames = frames.clone();
        async move { frames.send(frame).map_err(|_| ServeError::Closed) }
    };

    send(Frame::Hello {
        api: api.to_string(),
        extension: identity,
        pid: std::process::id(),
    })
    .await?;

    match read_frame(&mut incoming).await? {
        Some(Frame::Welcome { .. }) => {}
        Some(Frame::Reject(Reject { reason })) => return Err(ServeError::Rejected { reason }),
        Some(other) => {
            return Err(ServeError::Frame(FrameError::Malformed(format!(
                "expected a welcome, got {other:?}"
            ))));
        }
        None => return Err(ServeError::Closed),
    }

    send(Frame::Register {
        capabilities: vec![CapabilityDescriptor::provider(provider.metadata())],
        provider_state: Some(Box::new(state_of(&provider))),
    })
    .await?;
    send(Frame::Ready).await?;

    // A call runs in its own task: one stream may be in flight while the catalog
    // is refreshed. Each has a token the host's cancel frame fires.
    let running: Arc<std::sync::Mutex<HashMap<u64, CancellationToken>>> = Arc::default();
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    loop {
        let Some(frame) = read_frame(&mut incoming).await? else {
            break;
        };
        match frame {
            Frame::Call { id, request } => {
                let token = CancellationToken::new();
                running
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(id, token.clone());
                let provider = provider.clone();
                let frames = frames.clone();
                let calls = calls.clone();
                tasks.push(tokio::spawn(async move {
                    let closing =
                        match dispatch(id, &provider, request, token, &frames, &calls).await {
                            Ok(reply) => Frame::Reply { id, reply },
                            Err(error) => Frame::Error { id, error },
                        };
                    let _ = frames.send(closing);
                }));
            }
            Frame::Cancel { id } => {
                if let Some(token) = running
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id)
                {
                    token.cancel();
                }
            }
            Frame::CallResult { id, reply } => {
                let waiting = calls
                    .pending
                    .lock()
                    .await
                    .remove(&id)
                    .is_some_and(|sender| sender.send(reply).is_ok());
                if !waiting {
                    tracing::debug!(id, "a host answer arrived with nobody waiting");
                }
            }
            Frame::Shutdown => break,
            _ => {}
        }
    }

    for task in &tasks {
        task.abort();
    }
    drop(frames);
    let _ = writer.await;
    Ok(())
}

async fn dispatch(
    id: u64,
    provider: &Arc<dyn Provider>,
    request: Request,
    cancel: CancellationToken,
    frames: &mpsc::UnboundedSender<Frame>,
    calls: &CallClient,
) -> Result<Reply, WireError> {
    match request {
        Request::Models => provider
            .discover_models(cancel)
            .await
            .map(Reply::Models)
            .map_err(Into::into),
        Request::Refresh => provider
            .refresh_models(cancel)
            .await
            .map(Reply::Models)
            .map_err(Into::into),
        Request::DefaultModel => Ok(Reply::DefaultModel(provider.default_model())),
        Request::State => Ok(Reply::State(Box::new(state_of(provider)))),
        Request::Stream(request) => {
            let mut stream = provider.stream(*request, cancel).await?;
            while let Some(event) = stream.next().await {
                frames
                    .send(Frame::Event { id, event })
                    .map_err(|_| WireError::message("the runtime closed the connection"))?;
            }
            Ok(Reply::Unit)
        }
        Request::Readiness => Ok(Reply::Readiness(provider.readiness())),
        Request::Verify(credential) => {
            provider
                .verify_credential(&credential)
                .await
                .map_err(WireError::message)?;
            Ok(Reply::Unit)
        }
        Request::SetCredential(credential) => {
            provider.set_credential(credential);
            Ok(Reply::Unit)
        }
        Request::Credits => Ok(Reply::Credits(provider.account_credits(cancel).await)),
        Request::CreditsCapability => Ok(Reply::CreditsCapability(provider.credits_capability())),
        Request::AuthMethods => Ok(Reply::AuthMethods(describe_methods(provider))),
        Request::Login { method } => {
            let Some(method) = provider
                .auth_methods()
                .into_iter()
                .find(|candidate| candidate.id == method)
            else {
                return Err(WireError::message(format!(
                    "this provider offers no sign-in method `{method}`"
                )));
            };
            let interaction: Arc<dyn AuthInteraction> = Arc::new(RemoteAuth {
                calls: calls.clone(),
            });
            let credential = (method.login)(interaction)
                .await
                .map_err(|error| WireError::message(error.to_string()))?;
            Ok(Reply::Credential(credential))
        }
    }
}

/// Asks the host the questions a sign-in flow needs.
struct RemoteAuth {
    calls: CallClient,
}

#[async_trait::async_trait]
impl AuthInteraction for RemoteAuth {
    async fn ask(&self, request: InteractionRequest) -> Result<InteractionOutcome, HarnessError> {
        match self
            .calls
            .call(Call::Ask(Box::new(request)))
            .await
            .map_err(|error| HarnessError::Message(error.to_string()))?
        {
            CallReply::Outcome(outcome) => Ok(*outcome),
            CallReply::Unit => Err(HarnessError::Message(
                "the runtime answered an interaction with nothing".to_string(),
            )),
        }
    }

    fn progress(&self, message: &str) {
        let calls = self.calls.clone();
        let message = message.to_string();
        tokio::spawn(async move {
            let _ = calls.call(Call::Progress { message }).await;
        });
    }
}

/// Sends calls back to the host and waits for their answers.
#[derive(Clone)]
struct CallClient {
    frames: mpsc::UnboundedSender<Frame>,
    pending: Arc<tokio::sync::Mutex<HashMap<u64, oneshot::Sender<CallReply>>>>,
    next: Arc<AtomicU64>,
}

impl CallClient {
    async fn call(&self, call: Call) -> Result<CallReply, ServeError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().await.insert(id, sender);
        self.frames
            .send(Frame::CallBack { id, call })
            .map_err(|_| ServeError::Closed)?;
        receiver.await.map_err(|_| ServeError::Closed)
    }
}

/// The provider facts the runtime reads without a round trip.
fn state_of(provider: &Arc<dyn Provider>) -> crate::extensions::protocol::frame::ProviderState {
    crate::extensions::protocol::frame::ProviderState {
        readiness: provider.readiness(),
        default_model: provider.default_model(),
        selection: provider.selection_policy(),
        auth_methods: describe_methods(provider),
        credits_capability: provider.credits_capability(),
    }
}

fn describe_methods(provider: &Arc<dyn Provider>) -> Vec<AuthMethodDescriptor> {
    provider
        .auth_methods()
        .into_iter()
        .map(|method| AuthMethodDescriptor {
            id: method.id,
            label: method.label,
            description: method.description,
            kind: method.kind,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{CompletionRequest, ModelId, ModelInfo, ProviderMetadata};

    struct EchoProvider;

    #[async_trait::async_trait]
    impl Provider for EchoProvider {
        fn metadata(&self) -> ProviderMetadata {
            ProviderMetadata {
                id: crate::api::ProviderId::new("echo"),
                display_name: "Echo".to_string(),
                version: "1.0.0".to_string(),
            }
        }

        async fn discover_models(
            &self,
            _cancel: CancellationToken,
        ) -> Result<Vec<ModelInfo>, crate::api::ProviderError> {
            Ok(Vec::new())
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<crate::api::ProviderStream, crate::api::ProviderError> {
            Err(crate::api::ProviderError::UnsupportedModel {
                model: ModelId::parse("echo/one").unwrap().to_string(),
                message: "not here".to_string(),
            })
        }
    }

    fn identity() -> ExtensionIdentity {
        ExtensionIdentity {
            id: "echo".to_string(),
            name: "Echo".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
        }
    }

    #[tokio::test]
    async fn a_rejection_ends_the_process_cleanly() {
        let reject = serde_json::to_string(&Frame::Reject(Reject {
            reason: "api 99".to_string(),
        }))
        .unwrap();
        let text = format!("{reject}\n");
        let host = tokio::io::BufReader::new(text.as_bytes());
        let error = serve_on(identity(), Arc::new(EchoProvider), host)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("api 99"), "{error}");
    }

    #[tokio::test]
    async fn a_closed_pipe_is_not_an_error_of_the_extension() {
        let host = tokio::io::BufReader::new("".as_bytes());
        let error = serve_on(identity(), Arc::new(EchoProvider), host)
            .await
            .unwrap_err();
        assert!(matches!(error, ServeError::Closed), "{error}");
    }
}
