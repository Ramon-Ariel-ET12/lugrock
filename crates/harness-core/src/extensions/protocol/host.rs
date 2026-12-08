//! The host half: start a package, shake hands, expose it as an extension.
//!
//! A package is a process. The host spawns it, checks that it speaks the same
//! contract version, reads what it registers, and wraps each capability in an
//! ordinary `api::Provider` trait object — so `harness-core` sees a provider, a
//! tool or a frontend and knows nothing about a pipe.
//!
//! Failure is contained at every step: a package that will not start, that
//! speaks the wrong version, that announces something this runtime cannot host,
//! or that dies mid-call becomes a failed extension. The runtime keeps running
//! and the other extensions are untouched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::api::{
    AssistantMessage, AuthInteraction, AuthMethod, CapabilityKind, Credential, ExtensionConfig,
    ExtensionContext, ExtensionError, ExtensionManifest, HarnessError, HarnessExtension,
    InteractionOutcome, ModelId, ModelInfo, Provider, ProviderError, ProviderEvent,
    ProviderMetadata, ProviderStream, StopReason, ThinkingLevel,
};
use crate::extensions::protocol::{
    AuthMethodDescriptor, Call, CallReply, ExtensionIdentity, Frame, ProviderState, Reject, Reply,
    Request, WireError, read_frame, write_frame,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::extensions::loading::manifest::Permission;

/// Longest a package may take to say hello and finish registering.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a package has to exit after `shutdown` before it is killed.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Longest a non-streaming call may take before it is abandoned.
///
/// A generation is not bounded (a model may think for a long time), but a
/// catalog, a credential check or a credits query that never answers is a broken
/// package, and the caller must not wait forever for it.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Longest stderr line relayed to the log; the rest is dropped.
const MAX_STDERR_LINE: usize = 64 * 1024;

/// Variables a package inherits. Everything else — including every API key in
/// the user's environment — is dropped, so a credential reaches a provider only
/// through the store or its own configuration file.
const ENVIRONMENT: [&str; 9] = [
    "PATH",
    "HOME",
    "USER",
    "TMPDIR",
    "TERM",
    "LANG",
    "LC_ALL",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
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
/// extension ends it. `shutdown` stops the process but leaves the object usable:
/// `/reload` re-runs `initialize`, which starts a fresh process (after asking
/// the source plan for the current executable, so an edited package is rebuilt).
pub struct ProcessExtension {
    manifest: ExtensionManifest,
    launch: Launch,
    executable: Mutex<PathBuf>,
    process: Mutex<Option<Arc<Process>>>,
}

/// What a restart needs, fixed at start time.
struct Launch {
    id: String,
    config: ExtensionConfig,
    config_dir: Option<PathBuf>,
    permissions: Vec<Permission>,
    /// Re-resolves (and, for a source package, rebuilds) the executable before a
    /// restart. `None` means "restart the same binary".
    refresh: Option<Arc<dyn Fn() -> Result<PathBuf, String> + Send + Sync>>,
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
            .field("id", &self.manifest.id)
            .field("provider", &self.manifest.name)
            .finish_non_exhaustive()
    }
}

impl ProcessExtension {
    /// Starts a package and completes the handshake.
    ///
    /// `config_dir` is the package's own settings directory, handed over so a
    /// package can read `<config dir>/extensions.d/<id>/config.toml` instead of
    /// guessing; it is also the working directory, so a package that writes a
    /// relative file writes into its own directory and not into wherever the
    /// user started the harness. `expected_id` is the package id discovery
    /// recorded, and a package that announces a different one is refused: the
    /// directory decided precedence, so the directory decides identity too.
    /// `permissions` is what the package's manifest declares; the host grants
    /// only the ones it can honour (see the module documentation).
    ///
    /// # Errors
    ///
    /// Fails when the executable does not start, does not introduce itself, does
    /// not speak this contract version, or registers nothing this runtime hosts.
    pub async fn start(
        executable: &Path,
        expected_id: &str,
        config: ExtensionConfig,
        config_dir: Option<PathBuf>,
        permissions: Vec<Permission>,
    ) -> Result<Self, HostError> {
        let launch = Launch {
            id: expected_id.to_string(),
            config,
            config_dir,
            permissions,
            refresh: None,
        };
        let process = begin(&launch, executable).await?;
        let manifest = ExtensionManifest::new(
            process.identity.id.clone(),
            process.identity.name.clone(),
            process.identity.version.clone(),
            process.identity.description.clone(),
        )
        .with_capability(CapabilityKind::Provider);
        Ok(Self {
            manifest,
            launch,
            executable: Mutex::new(executable.to_path_buf()),
            process: Mutex::new(Some(Arc::new(process))),
        })
    }

    /// Asks the source plan for the current executable before a restart, so
    /// `/reload` picks up an edited (and re-approved) package.
    #[must_use]
    pub fn with_refresh(
        mut self,
        refresh: impl Fn() -> Result<PathBuf, String> + Send + Sync + 'static,
    ) -> Self {
        self.launch.refresh = Some(Arc::new(refresh));
        self
    }

    /// The provider state the package reported.
    #[must_use]
    pub fn provider_state(&self) -> ProviderState {
        let Ok(slot) = self.process.try_lock() else {
            return ProviderState::default();
        };
        let Some(process) = slot.as_ref() else {
            return ProviderState::default();
        };
        process
            .state
            .try_lock()
            .map(|state| state.clone())
            .unwrap_or_default()
    }

    /// An ordinary provider handle for the running process.
    ///
    /// The host registers one of these per package; the handle shares the
    /// process, so several calls in flight use one connection.
    pub async fn provider(&self) -> Option<Arc<dyn Provider>> {
        let slot = self.process.lock().await;
        let process = slot.as_ref()?;
        Some(Arc::new(RemoteProvider {
            process: process.clone(),
            permissions: self.launch.permissions.clone(),
        }))
    }

    /// True while a process is running for this extension.
    pub async fn is_running(&self) -> bool {
        self.process.lock().await.is_some()
    }

    async fn restart(&self) -> Result<Arc<Process>, String> {
        if let Some(refresh) = self.launch.refresh.clone() {
            let fallback = self.executable.lock().await.clone();
            let result = tokio::task::spawn_blocking(move || refresh()).await;
            match result {
                Ok(Ok(executable)) => *self.executable.lock().await = executable,
                Ok(Err(error)) => {
                    // A rebuild that failed must not discard a working binary.
                    if !fallback.is_file() {
                        return Err(error);
                    }
                    tracing::warn!(
                        extension = %self.launch.id,
                        %error,
                        "the package could not be rebuilt; restarting the previous build"
                    );
                }
                Err(error) => {
                    tracing::warn!(extension = %self.launch.id, %error, "the rebuild panicked");
                    if !fallback.is_file() {
                        return Err(error.to_string());
                    }
                }
            }
        }
        let executable = self.executable.lock().await.clone();
        begin(&self.launch, &executable)
            .await
            .map(Arc::new)
            .map_err(|error| error.to_string())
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
        let process = {
            let mut slot = self.process.lock().await;
            if slot.is_none() {
                *slot = Some(self.restart().await.map_err(ExtensionError::initialize)?);
            }
            slot.as_ref().expect("a process was just started").clone()
        };
        context.register_provider(Arc::new(RemoteProvider {
            process,
            permissions: self.launch.permissions.clone(),
        }))?;
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), ExtensionError> {
        let process = self.process.lock().await.take();
        if let Some(process) = process {
            process.stop().await;
        }
        Ok(())
    }
}

async fn begin(launch: &Launch, executable: &Path) -> Result<Process, HostError> {
    let mut command = tokio::process::Command::new(executable);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear();
    if let Some(dir) = &launch.config_dir {
        command.current_dir(dir);
    }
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
        id: launch.id.clone(),
        message: "the package has no stdin".to_string(),
    })?;
    let stdout = child.stdout.take().ok_or_else(|| HostError::Handshake {
        id: launch.id.clone(),
        message: "the package has no stdout".to_string(),
    })?;
    if let Some(stderr) = child.stderr.take() {
        relay_stderr(launch.id.clone(), stderr);
    }

    let connection = Arc::new(Connection::new(stdin, launch.permissions.clone()));
    let (identity, metadata, provider) = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        handshake(
            &connection,
            stdout,
            &launch.id,
            launch.config.clone(),
            launch.config_dir.clone(),
        ),
    )
    .await
    .map_err(|_| HostError::HandshakeTimeout {
        id: launch.id.clone(),
    })??;

    Ok(Process {
        identity,
        connection,
        metadata,
        state: Mutex::new(provider),
        child: Mutex::new(Some(child)),
    })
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
    if api != crate::api::API_VERSION {
        return Err(HostError::Incompatible {
            id: extension.id,
            theirs: api,
            ours: crate::api::API_VERSION.to_string(),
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
            api: crate::api::API_VERSION.to_string(),
            config_dir,
        })
        .await
        .map_err(|error| HostError::Handshake {
            id: extension.id.clone(),
            message: error.clone(),
        })?;

    let mut provider = ProviderState::default();
    let mut metadata = ProviderMetadata {
        id: crate::api::ProviderId::new(extension.id.clone()),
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
                // This runtime hosts providers only. Accepting a package that
                // also announces a tool, a frontend or a command and then
                // ignoring half of it would be a half-started extension, so the
                // handshake is refused instead.
                if let Some(other) = capabilities
                    .iter()
                    .find(|capability| capability.kind != CapabilityKind::Provider)
                {
                    return Err(HostError::Handshake {
                        id: extension.id.clone(),
                        message: format!(
                            "it registers a `{}` capability, which this runtime cannot host yet; \
                             only providers run out of process",
                            other.kind
                        ),
                    });
                }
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
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            match read_line_capped(&mut reader, &mut line).await {
                Ok(0) | Err(()) => break,
                Ok(_) => tracing::info!(extension = %id, "{line}"),
            }
        }
    });
}

/// Reads one line, keeping at most [`MAX_STDERR_LINE`] bytes of it and
/// discarding the rest.
///
/// `BufRead::lines` allocates the whole line first: a package that prints a
/// gigabyte without a newline would exhaust the host's memory. This drains the
/// pipe (so the package never blocks on `write`) while bounding what is kept.
/// Returns the number of bytes consumed, 0 at EOF.
async fn read_line_capped<R>(reader: &mut R, line: &mut String) -> Result<usize, ()>
where
    R: AsyncBufRead + Unpin,
{
    let mut consumed = 0;
    loop {
        let Ok(available) = reader.fill_buf().await else {
            return Err(());
        };
        if available.is_empty() {
            return Ok(consumed);
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        if line.len() < MAX_STDERR_LINE {
            let room = MAX_STDERR_LINE - line.len();
            line.push_str(&String::from_utf8_lossy(&available[..take.min(room)]));
        }
        reader.consume(take);
        consumed += take;
        if newline.is_some() {
            return Ok(consumed);
        }
    }
}

/// The pipe: one writer, one reader task, one channel per open call.
struct Connection {
    writer: Mutex<ChildStdin>,
    pending: Mutex<HashMap<u64, mpsc::UnboundedSender<Frame>>>,
    next_id: AtomicU64,
    interaction: Mutex<Option<Arc<dyn AuthInteraction>>>,
    permissions: Vec<Permission>,
    closed: std::sync::atomic::AtomicBool,
}

impl Connection {
    fn new(stdin: ChildStdin, permissions: Vec<Permission>) -> Self {
        Self {
            writer: Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            interaction: Mutex::new(None),
            permissions,
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn allows(&self, permission: Permission) -> bool {
        self.permissions.contains(&permission)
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
    if !connection.allows(Permission::Interactions) {
        return CallReply::Outcome(Box::new(InteractionOutcome::Cancelled {
            reason: crate::api::CancellationReason::Closed,
            detail: Some("the package did not declare the `interactions` permission".to_string()),
        }));
    }
    match call {
        Call::Ask(request) => {
            let interaction = connection.interaction.lock().await.clone();
            let Some(interaction) = interaction else {
                return CallReply::Outcome(Box::new(InteractionOutcome::Cancelled {
                    reason: crate::api::CancellationReason::Closed,
                    detail: Some("no interface is attached to answer".to_string()),
                }));
            };
            match interaction.ask(*request).await {
                Ok(outcome) => CallReply::Outcome(Box::new(outcome)),
                Err(error) => CallReply::Outcome(Box::new(InteractionOutcome::Cancelled {
                    reason: crate::api::CancellationReason::Closed,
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
    permissions: Vec<Permission>,
}

impl RemoteProvider {
    fn connection(&self) -> &Arc<Connection> {
        &self.process.connection
    }

    fn state(&self) -> &Mutex<ProviderState> {
        &self.process.state
    }

    fn allows(&self, permission: Permission) -> bool {
        self.permissions.contains(&permission)
    }

    /// Waits for one frame, abandoning the call after [`CALL_TIMEOUT`].
    async fn next_frame(
        &self,
        id: u64,
        frames: &mut mpsc::UnboundedReceiver<Frame>,
    ) -> Option<Frame> {
        let frame = tokio::time::timeout(CALL_TIMEOUT, frames.recv())
            .await
            .ok()
            .flatten();
        if frame.is_none() {
            // Tell the package to stop working on a call nobody waits for.
            let _ = self.connection().send(Frame::Cancel { id }).await;
        }
        frame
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

    fn selection_policy(&self) -> Option<crate::api::ModelSelection> {
        self.state()
            .try_lock()
            .ok()
            .and_then(|state| state.selection)
    }

    async fn stream(
        &self,
        request: crate::api::CompletionRequest,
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
        let result = match self.next_frame(id, &mut frames).await {
            Some(Frame::Reply { .. }) => Ok(()),
            Some(Frame::Error { error, .. }) => Err(error.to_string()),
            Some(_) => Err("the extension answered a credential check with the wrong frame".into()),
            None => Err(format!(
                "the extension did not answer within {}s",
                CALL_TIMEOUT.as_secs()
            )),
        };
        self.connection().close(id).await;
        result
    }

    fn set_credential(&self, credential: Credential) {
        // A stored credential is a secret the package asked for in its manifest.
        // Without that declaration the host never sends it, whatever the registry
        // decided to adopt.
        if !self.allows(Permission::Credentials) {
            tracing::warn!(
                provider = %self.process.metadata.id,
                "a stored credential was not sent: the package declares no `credentials` permission"
            );
            return;
        }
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

    fn credits_capability(&self) -> crate::api::CreditsCapability {
        self.state()
            .try_lock()
            .map_or(crate::api::CreditsCapability::Unavailable, |state| {
                state.credits_capability
            })
    }

    async fn account_credits(
        &self,
        cancel: CancellationToken,
    ) -> Option<crate::api::AccountCredits> {
        let _ = cancel;
        let Ok((id, mut frames)) = self.connection().open(Request::Credits).await else {
            return None;
        };
        let credits = match self.next_frame(id, &mut frames).await {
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
                        let reply = tokio::time::timeout(CALL_TIMEOUT, frames.recv())
                            .await
                            .ok()
                            .flatten();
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
                    result.map(|credential| crate::api::Credential {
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
            frame = self.next_frame(id, &mut frames) => match frame {
                Some(Frame::Reply { reply: Reply::Models(models), .. }) => Ok(models),
                Some(Frame::Error { error, .. }) => Err(wire_to_provider(error)),
                Some(other) => Err(ProviderError::Protocol(format!(
                    "a catalog request was answered with {other:?}"
                ))),
                None => Err(ProviderError::Transport(format!(
                    "the extension did not answer within {}s",
                    CALL_TIMEOUT.as_secs()
                ))),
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
        }) = self.next_frame(id, &mut frames).await
        {
            *self.state().lock().await = *state;
        }
        self.connection().close(id).await;
    }
}

/// What a mid-stream failure needs to synthesize a terminal event.
struct ErrorContext {
    model: ModelId,
    api: crate::api::ApiFormat,
    provider: crate::api::ProviderId,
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
