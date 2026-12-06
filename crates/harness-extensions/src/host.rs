//! The host half: start a package, shake hands, expose it as an extension.
//!
//! A package is a process. The host spawns it, checks that it speaks the same
//! contract version, reads what it registers, and wraps each capability in an
//! ordinary `harness-api` trait object — so `harness-core` sees a provider, a
//! tool or a frontend and knows nothing about a pipe.
//!
//! Failure is contained at every step: a package that will not start, that
//! speaks the wrong version, that announces something this runtime cannot host,
//! or that dies mid-call becomes a failed extension. The runtime keeps running
//! and the other extensions are untouched.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use harness_api::{
    AssistantMessage, AuthInteraction, AuthMethod, CapabilityKind, Credential, ExtensionConfig,
    ExtensionContext, ExtensionError, ExtensionManifest, HarnessError, HarnessExtension,
    InteractionOutcome, ModelId, ModelInfo, Provider, ProviderError, ProviderEvent,
    ProviderMetadata, ProviderStream, StopReason, ThinkingLevel,
};
use harness_extension_protocol::{
    AuthMethodDescriptor, Call, CallReply, ExtensionIdentity, Frame, ProviderState, Reject, Reply,
    Request, WireError, read_frame, write_frame,
};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

/// Longest a package may take to say hello.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest a package may take to finish starting after it registers.
pub const START_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a package has to exit after `shutdown` before it is killed.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Variables a package inherits. Everything else — including every API key in
/// the user's environment — is dropped, so a credential reaches a provider only
/// through the store or its own configuration file.
const ENVIRONMENT: [&str; 8] = [
    "PATH",
    "HOME",
    "USER",
    "TMPDIR",
    "TERM",
    "LANG",
    "LC_ALL",
    "SSL_CERT_FILE",
];

/// Why a package could not be hosted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    /// The executable could not be started.
    #[error("could not start {path}: {message}")]
    Spawn {
        /// What was started.
        path: std::path::PathBuf,
        /// What the operating system said.
        message: String,
    },
    /// The package did not introduce itself in time.
    #[error("extension `{id}` did not introduce itself within {}s", HANDSHAKE_TIMEOUT.as_secs())]
    HandshakeTimeout {
        /// The package.
        id: String,
    },
    /// The package does not speak this runtime's contract version.
    #[error(
        "extension `{id}` speaks contract version `{theirs}`, but this runtime speaks `{ours}`; \
         rebuild the extension"
    )]
    Incompatible {
        /// The package.
        id: String,
        /// What it declared.
        theirs: String,
        /// What the runtime speaks.
        ours: String,
    },
    /// The handshake broke or the package refused.
    #[error("extension `{id}` failed its handshake: {message}")]
    Handshake {
        /// The package.
        id: String,
        /// What happened.
        message: String,
    },
}

/// One hosted package.
///
/// The extension and the capabilities it registered share the process, so a
/// provider that is still in use keeps it alive and a reload that drops the
/// extension ends it.
pub struct ProcessExtension {
    process: Arc<Process>,
    manifest: ExtensionManifest,
}

/// The process behind a hosted package.
struct Process {
    identity: ExtensionIdentity,
    connection: Arc<Connection>,
    metadata: ProviderMetadata,
    state: Mutex<ProviderState>,
    child: Mutex<Option<tokio::process::Child>>,
}

impl Process {
    async fn stop(&self) {
        self.connection.send(Frame::Shutdown).await.ok();
        let Some(mut child) = self.child.lock().await.take() else {
            return;
        };
        if tokio::time::timeout(SHUTDOWN_GRACE, child.wait())
            .await
            .is_err()
        {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
}

impl std::fmt::Debug for ProcessExtension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessExtension")
            .field("id", &self.process.identity.id)
            .field("provider", &self.process.state)
            .finish_non_exhaustive()
    }
}

impl ProcessExtension {
    /// Starts a package and completes the handshake.
    ///
    /// `config_dir` is the package's own settings directory, handed over so a
    /// package can read `<config dir>/extensions/<id>/config.toml` instead of
    /// guessing. `expected_id` is the package id discovery recorded, and a
    /// package that announces a different one is refused: the directory decided
    /// precedence, so the directory decides identity too.
    ///
    /// # Errors
    ///
    /// Fails when the executable does not start, does not introduce itself, does
    /// not speak this contract version, or registers nothing this runtime hosts.
    pub async fn start(
        executable: &Path,
        expected_id: &str,
        config: ExtensionConfig,
        config_dir: Option<std::path::PathBuf>,
    ) -> Result<Self, HostError> {
        let mut command = tokio::process::Command::new(executable);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env_clear();
        for name in ENVIRONMENT {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let mut child = command.spawn().map_err(|error| HostError::Spawn {
            path: executable.to_path_buf(),
            message: error.to_string(),
        })?;
        let stdin = child.stdin.take().ok_or_else(|| HostError::Handshake {
            id: expected_id.to_string(),
            message: "the package has no stdin".to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| HostError::Handshake {
            id: expected_id.to_string(),
            message: "the package has no stdout".to_string(),
        })?;
        if let Some(stderr) = child.stderr.take() {
            relay_stderr(expected_id.to_string(), stderr);
        }

        let connection = Arc::new(Connection::new(stdin));
        let (identity, metadata, provider) = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            handshake(&connection, stdout, expected_id, config, config_dir),
        )
        .await
        .map_err(|_| HostError::HandshakeTimeout {
            id: expected_id.to_string(),
        })??;

        let manifest = ExtensionManifest::new(
            identity.id.clone(),
            identity.name.clone(),
            identity.version.clone(),
            identity.description.clone(),
        )
        .with_capability(CapabilityKind::Provider);

        Ok(Self {
            process: Arc::new(Process {
                identity,
                connection,
                metadata,
                state: Mutex::new(provider),
                child: Mutex::new(Some(child)),
            }),
            manifest,
        })
    }

    /// The provider state the package reported.
    #[must_use]
    pub fn provider_state(&self) -> ProviderState {
        self.process
            .state
            .try_lock()
            .map(|state| state.clone())
            .unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl HarnessExtension for ProcessExtension {
    fn manifest(&self) -> ExtensionManifest {
        self.manifest.clone()
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        // The connection is shared, not owned: a call in flight keeps working
        // while the extension is being asked for its catalog.
        let provider = Arc::new(RemoteProvider {
            process: self.process.clone(),
        });
        context.register_provider(provider)?;
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), ExtensionError> {
        self.process.stop().await;
        Ok(())
    }
}

async fn handshake(
    connection: &Arc<Connection>,
    stdout: ChildStdout,
    expected_id: &str,
    config: ExtensionConfig,
    config_dir: Option<std::path::PathBuf>,
) -> Result<(ExtensionIdentity, ProviderMetadata, ProviderState), HostError> {
    let mut reader = BufReader::new(stdout);
    let frame = read_frame(&mut reader)
        .await
        .map_err(|error| HostError::Handshake {
            id: expected_id.to_string(),
            message: error.to_string(),
        })?
        .ok_or_else(|| HostError::Handshake {
            id: expected_id.to_string(),
            message: "it exited without saying anything".to_string(),
        })?;
    let Frame::Hello { api, extension, .. } = frame else {
        return Err(HostError::Handshake {
            id: expected_id.to_string(),
            message: format!("expected a hello, got {frame:?}"),
        });
    };
    if api != harness_api::API_VERSION {
        return Err(HostError::Incompatible {
            id: extension.id,
            theirs: api,
            ours: harness_api::API_VERSION.to_string(),
        });
    }
    if extension.id != expected_id {
        return Err(HostError::Handshake {
            id: expected_id.to_string(),
            message: format!(
                "it announced itself as `{}`, but the package directory is `{expected_id}`",
                extension.id
            ),
        });
    }
    connection
        .send(Frame::Welcome {
            api: harness_api::API_VERSION.to_string(),
            config_dir,
        })
        .await
        .map_err(|error| HostError::Handshake {
            id: extension.id.clone(),
            message: error.clone(),
        })?;

    let mut provider = ProviderState::default();
    let mut metadata = ProviderMetadata {
        id: harness_api::ProviderId::new(extension.id.clone()),
        display_name: extension.name.clone(),
        version: extension.version.clone(),
    };
    let mut registered = false;
    loop {
        let frame = read_frame(&mut reader)
            .await
            .map_err(|error| HostError::Handshake {
                id: extension.id.clone(),
                message: error.to_string(),
            })?
            .ok_or_else(|| HostError::Handshake {
                id: extension.id.clone(),
                message: "it exited before registering anything".to_string(),
            })?;
        match frame {
            Frame::Register {
                capabilities,
                provider_state,
            } => {
                registered = capabilities
                    .iter()
                    .any(|capability| capability.kind == CapabilityKind::Provider);
                if let Some(found) = capabilities
                    .iter()
                    .find(|capability| capability.provider.is_some())
                    && let Some(found) = &found.provider
                {
                    metadata = found.clone();
                }
                if let Some(state) = provider_state {
                    provider = *state;
                }
                if !registered {
                    return Err(HostError::Handshake {
                        id: extension.id.clone(),
                        message: "it registered no provider".to_string(),
                    });
                }
            }
            Frame::Ready => break,
            Frame::Reject(Reject { reason }) => {
                return Err(HostError::Handshake {
                    id: extension.id.clone(),
                    message: reason,
                });
            }
            other => {
                return Err(HostError::Handshake {
                    id: extension.id.clone(),
                    message: format!("unexpected {other:?} during the handshake"),
                });
            }
        }
    }
    if !registered {
        return Err(HostError::Handshake {
            id: extension.id,
            message: "it never registered a capability".to_string(),
        });
    }

    // The reader takes over stdout from here; it must not race the handshake.
    tokio::spawn(reader_loop(connection.clone(), reader));
    tracing::debug!(
        extension = %extension.id,
        config_keys = config.values().len(),
        "extension handshake complete"
    );
    Ok((extension, metadata, provider))
}

fn relay_stderr(id: String, stderr: tokio::process::ChildStderr) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::info!(extension = %id, "{line}");
        }
    });
}

/// The pipe: one writer, one reader task, one channel per open call.
struct Connection {
    writer: Mutex<ChildStdin>,
    pending: Mutex<HashMap<u64, mpsc::UnboundedSender<Frame>>>,
    next_id: AtomicU64,
    interaction: Mutex<Option<Arc<dyn AuthInteraction>>>,
    closed: std::sync::atomic::AtomicBool,
}

impl Connection {
    fn new(stdin: ChildStdin) -> Self {
        Self {
            writer: Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            interaction: Mutex::new(None),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    async fn send(&self, frame: Frame) -> Result<(), String> {
        if self.closed.load(Ordering::Relaxed) {
            return Err("the extension process ended".to_string());
        }
        let mut writer = self.writer.lock().await;
        write_frame(&mut *writer, &frame)
            .await
            .map_err(|error| error.to_string())
    }

    /// Opens one call and returns the frames that belong to it.
    async fn open(
        &self,
        request: Request,
    ) -> Result<(u64, mpsc::UnboundedReceiver<Frame>), String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::unbounded_channel();
        self.pending.lock().await.insert(id, sender);
        if let Err(error) = self.send(Frame::Call { id, request }).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        Ok((id, receiver))
    }

    async fn close(&self, id: u64) {
        self.pending.lock().await.remove(&id);
    }
}

async fn reader_loop(connection: Arc<Connection>, mut reader: BufReader<ChildStdout>) {
    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(%error, "an extension broke the protocol; stopping it");
                break;
            }
        };
        match frame {
            Frame::CallBack { id, call } => {
                let connection = connection.clone();
                tokio::spawn(async move {
                    let reply = answer_callback(&connection, call).await;
                    let _ = connection.send(Frame::CallResult { id, reply }).await;
                });
            }
            other => {
                let Some(id) = other.id() else {
                    tracing::debug!("ignoring an unexpected frame from an extension");
                    continue;
                };
                if let Some(sender) = connection.pending.lock().await.get(&id).cloned() {
                    // A receiver that went away is not an error: the caller was
                    // cancelled.
                    let _ = sender.send(other);
                } else {
                    tracing::debug!(id, "a frame arrived for a call nobody opened");
                }
            }
        }
    }
    connection.closed.store(true, Ordering::Relaxed);
    // Dropping the senders ends every waiting stream with `None`.
    connection.pending.lock().await.clear();
}

async fn answer_callback(connection: &Arc<Connection>, call: Call) -> CallReply {
    match call {
        Call::Ask(request) => {
            let interaction = connection.interaction.lock().await.clone();
            let Some(interaction) = interaction else {
                return CallReply::Outcome(Box::new(InteractionOutcome::Cancelled {
                    reason: harness_api::CancellationReason::Closed,
                    detail: Some("no interface is attached to answer".to_string()),
                }));
            };
            match interaction.ask(*request).await {
                Ok(outcome) => CallReply::Outcome(Box::new(outcome)),
                Err(error) => CallReply::Outcome(Box::new(InteractionOutcome::Cancelled {
                    reason: harness_api::CancellationReason::Closed,
                    detail: Some(error.to_string()),
                })),
            }
        }
        Call::Progress { message } => {
            if let Some(interaction) = connection.interaction.lock().await.clone() {
                interaction.progress(&message);
            }
            CallReply::Unit
        }
    }
}

/// A provider that lives in another process.
struct RemoteProvider {
    process: Arc<Process>,
}

impl RemoteProvider {
    fn connection(&self) -> &Arc<Connection> {
        &self.process.connection
    }

    fn state(&self) -> &Mutex<ProviderState> {
        &self.process.state
    }
}

#[async_trait::async_trait]
impl Provider for RemoteProvider {
    fn metadata(&self) -> ProviderMetadata {
        self.process.metadata.clone()
    }

    async fn discover_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.models(Request::Models, cancel).await
    }

    async fn refresh_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        let models = self.models(Request::Refresh, cancel).await;
        if models.is_ok() {
            // A refresh can change the readiness note and the default model.
            self.reload_state().await;
        }
        models
    }

    fn default_model(&self) -> Option<ModelId> {
        self.state()
            .try_lock()
            .ok()
            .and_then(|state| state.default_model.clone())
    }

    async fn stream(
        &self,
        request: harness_api::CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let model = request.model.id.clone();
        let api = request.model.api_format.clone();
        let provider = self.process.metadata.id.clone();
        let thinking = request.thinking_level;
        let (id, mut frames) = self
            .connection()
            .open(Request::Stream(Box::new(request)))
            .await
            .map_err(transport)?;

        let cancelling = {
            let connection = self.connection().clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                let _ = connection.send(Frame::Cancel { id }).await;
            })
        };

        // A call that fails before producing anything is an error, not an empty
        // stream: the caller must not treat "it never started" as "it answered
        // nothing".
        let first = frames.recv().await;
        match first {
            Some(Frame::Error { error, .. }) => {
                cancelling.abort();
                self.connection().close(id).await;
                Err(wire_to_provider(error))
            }
            Some(frame) => Ok(stream_from(
                frames,
                cancel,
                cancelling,
                self.connection().clone(),
                id,
                ErrorContext {
                    model,
                    api,
                    provider,
                    thinking,
                },
                frame,
            )),
            None => {
                cancelling.abort();
                self.connection().close(id).await;
                Err(ProviderError::Transport(
                    "the extension process ended before the stream started".to_string(),
                ))
            }
        }
    }

    fn readiness(&self) -> Option<String> {
        self.state()
            .try_lock()
            .ok()
            .and_then(|state| state.readiness.clone())
    }

    async fn verify_credential(&self, credential: &Credential) -> Result<(), String> {
        let (id, mut frames) = self
            .connection()
            .open(Request::Verify(credential.clone()))
            .await
            .map_err(|error| error.clone())?;
        let result = match frames.recv().await {
            Some(Frame::Reply { .. }) => Ok(()),
            Some(Frame::Error { error, .. }) => Err(error.to_string()),
            _ => Err("the extension process ended".to_string()),
        };
        self.connection().close(id).await;
        result
    }

    fn set_credential(&self, credential: Credential) {
        // The runtime has already stored it; the provider adopts it here. A
        // failure is not fatal — the next request answers with an auth error,
        // which is the same thing the user would see.
        let connection = self.connection().clone();
        tokio::spawn(async move {
            if let Ok((id, _frames)) = connection.open(Request::SetCredential(credential)).await {
                connection.close(id).await;
            }
        });
    }

    fn credits_capability(&self) -> harness_api::CreditsCapability {
        self.state()
            .try_lock()
            .map_or(harness_api::CreditsCapability::Unavailable, |state| {
                state.credits_capability
            })
    }

    async fn account_credits(
        &self,
        cancel: CancellationToken,
    ) -> Option<harness_api::AccountCredits> {
        let _ = cancel;
        let Ok((id, mut frames)) = self.connection().open(Request::Credits).await else {
            return None;
        };
        let credits = match frames.recv().await {
            Some(Frame::Reply {
                reply: Reply::Credits(credits),
                ..
            }) => credits,
            _ => None,
        };
        self.connection().close(id).await;
        credits
    }

    fn auth_methods(&self) -> Vec<AuthMethod> {
        let methods = self
            .state()
            .try_lock()
            .map(|state| state.auth_methods.clone())
            .unwrap_or_default();
        methods
            .into_iter()
            .map(|method| self.auth_method(method))
            .collect()
    }
}

impl RemoteProvider {
    fn auth_method(&self, method: AuthMethodDescriptor) -> AuthMethod {
        let connection = self.connection().clone();
        let provider = self.process.metadata.id.clone();
        AuthMethod {
            id: method.id.clone(),
            label: method.label,
            description: method.description,
            kind: method.kind,
            login: Arc::new(move |interaction: Arc<dyn AuthInteraction>| {
                let connection = connection.clone();
                let provider = provider.clone();
                let method_id = method.id.clone();
                Box::pin(async move {
                    *connection.interaction.lock().await = Some(interaction);
                    let result = async {
                        let (id, mut frames) = connection
                            .open(Request::Login { method: method_id })
                            .await
                            .map_err(HarnessError::Message)?;
                        let reply = frames.recv().await;
                        connection.close(id).await;
                        match reply {
                            Some(Frame::Reply {
                                reply: Reply::Credential(credential),
                                ..
                            }) => Ok(credential),
                            Some(Frame::Error { error, .. }) => {
                                Err(HarnessError::Message(wire_to_provider(error).to_string()))
                            }
                            _ => Err(HarnessError::Message(
                                "the extension process ended during sign-in".to_string(),
                            )),
                        }
                    }
                    .await;
                    // The state a login changes: readiness, and possibly the
                    // default model.
                    *connection.interaction.lock().await = None;
                    result.map(|credential| harness_api::Credential {
                        provider,
                        ..credential
                    })
                })
            }),
        }
    }

    async fn models(
        &self,
        request: Request,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        let (id, mut frames) = self.connection().open(request).await.map_err(transport)?;
        let outcome = tokio::select! {
            () = cancel.cancelled() => Err(ProviderError::Cancelled),
            frame = frames.recv() => match frame {
                Some(Frame::Reply { reply: Reply::Models(models), .. }) => Ok(models),
                Some(Frame::Error { error, .. }) => Err(wire_to_provider(error)),
                Some(other) => Err(ProviderError::Protocol(format!(
                    "a catalog request was answered with {other:?}"
                ))),
                None => Err(ProviderError::Transport(
                    "the extension process ended".to_string(),
                )),
            },
        };
        self.connection().close(id).await;
        outcome
    }

    async fn reload_state(&self) {
        let Ok((id, mut frames)) = self.connection().open(Request::Readiness).await else {
            return;
        };
        if let Some(Frame::Reply {
            reply: Reply::State(state),
            ..
        }) = frames.recv().await
            && let Ok(mut current) = self.state().try_lock()
        {
            *current = *state;
        }
        self.connection().close(id).await;
    }
}

/// What a mid-stream failure needs to synthesize a terminal event.
struct ErrorContext {
    model: ModelId,
    api: harness_api::ApiFormat,
    provider: harness_api::ProviderId,
    thinking: ThinkingLevel,
}

/// One open stream: the frames still to read and the handles to release.
struct StreamState {
    pending: Option<Frame>,
    frames: mpsc::UnboundedReceiver<Frame>,
    cancel: CancellationToken,
    cancelling: Option<tokio::task::JoinHandle<()>>,
    connection: Arc<Connection>,
    id: u64,
    context: ErrorContext,
    done: bool,
}

/// Turns a started call into a stream of provider events.
///
/// The first frame is already in hand (that is what makes "it never started" an
/// error). A process that dies mid-stream owes the caller a terminal error
/// event, because a stream that stops without one would leave the run waiting
/// for a completion that can never come.
#[allow(clippy::too_many_arguments)]
fn stream_from(
    frames: mpsc::UnboundedReceiver<Frame>,
    cancel: CancellationToken,
    cancelling: tokio::task::JoinHandle<()>,
    connection: Arc<Connection>,
    id: u64,
    context: ErrorContext,
    first: Frame,
) -> ProviderStream {
    let state = StreamState {
        pending: Some(first),
        frames,
        cancel,
        cancelling: Some(cancelling),
        connection,
        id,
        context,
        done: false,
    };

    Box::pin(futures_util::stream::unfold(
        state,
        |mut state| async move {
            loop {
                if state.done {
                    return None;
                }
                let frame = if let Some(frame) = state.pending.take() {
                    Some(frame)
                } else {
                    tokio::select! {
                        () = state.cancel.cancelled() => None,
                        frame = state.frames.recv() => frame,
                    }
                };
                match frame {
                    Some(Frame::Event { event, .. }) => return Some((event, state)),
                    Some(Frame::Error { error, .. }) => {
                        state.done = true;
                        state.finish().await;
                        let message = wire_to_provider(error).to_string();
                        return Some((terminal_error(&state.context, message), state));
                    }
                    Some(Frame::Reply { .. } | Frame::End { .. }) => {
                        state.done = true;
                        state.finish().await;
                        return None;
                    }
                    Some(_) => {}
                    None => {
                        state.done = true;
                        state.finish().await;
                        if state.cancel.is_cancelled() {
                            return None;
                        }
                        return Some((
                            terminal_error(
                                &state.context,
                                "the extension process ended mid-stream".to_string(),
                            ),
                            state,
                        ));
                    }
                }
            }
        },
    ))
}

impl StreamState {
    async fn finish(&mut self) {
        if let Some(task) = self.cancelling.take() {
            task.abort();
        }
        self.connection.close(self.id).await;
    }
}

fn terminal_error(context: &ErrorContext, message: String) -> ProviderEvent {
    let mut assistant = AssistantMessage::pending(
        context.api.clone(),
        context.provider.clone(),
        context.model.model.clone(),
        context.thinking,
    );
    assistant.stop_reason = StopReason::Error;
    assistant.error_message = Some(message);
    ProviderEvent::Error {
        message: Arc::new(assistant),
    }
}

fn transport(error: String) -> ProviderError {
    ProviderError::Transport(error)
}

fn wire_to_provider(error: WireError) -> ProviderError {
    match error {
        WireError::Provider(error) => error,
        other => ProviderError::Protocol(other.to_string()),
    }
}
