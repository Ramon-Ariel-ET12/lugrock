//! The mandatory tool-call gateway, and the session workspace it evaluates in.
//!
//! The runtime has exactly one tool execution path, and it consults this gate
//! before every call:
//!
//! ```text
//! model requests a tool call
//!   └─ prepare()                  argument validation
//!        ├─ before_tool_call hook  (may block)
//!        └─ PolicyGate::check      ← mandatory, this module
//!             ├─ every policy evaluates → strictest decision wins
//!             ├─ deny  → error result, nothing executes
//!             ├─ ask   → interaction prompt; approval required, anything else
//!             │          (reject, dismiss, timeout, no interface) is a refusal
//!             └─ allow → the tool runs, under the policy's sandbox if it set one
//! ```
//!
//! The gate is deliberately not a hook: hooks are optional composition wiring, a
//! policy is a capability an extension registers, and the gateway is part of the
//! executor. An `allow` from one policy never widens another policy's `deny`;
//! [`harness_api::PolicyDecision::negotiate`] takes the strictest rank.
//!
//! [`SessionWorkspace`] is the other half of the module: the runtime owns the
//! session's temporary workspace (creation, permissions, ownership, cleanup) and
//! hands its path to policies through [`harness_api::ExecutionContext`]. A
//! policy never inspects another session's directories.

use futures::FutureExt as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use harness_api::{
    ALLOW_ONCE, ALLOW_SESSION, ExecutionContext, InteractionAnswer, InteractionHost,
    InteractionOption, InteractionOrigin, InteractionRequest, InteractionSeverity, NotesSpec,
    PolicyAsk, PolicyDecision, PolicyDeny, REJECT, SandboxSpec, SelectSpec, ToolPolicy,
    ToolRequest,
};
use tokio_util::sync::CancellationToken;

/// Directory created under the system temporary directory.
pub const BASE_DIR: &str = "own-harness";

/// Suffix of the ownership marker directory.
const LOCK_SUFFIX: &str = ".lock";

/// Separator between a session name and a concurrent peer's suffix.
const PEER_MARK: &str = "~";

/// Longest accepted session id.
const MAX_SESSION_ID: usize = 64;

/// Why a session workspace could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// The session id cannot be used as a directory name.
    #[error(
        "session id `{0}` is not usable: use 1-{MAX_SESSION_ID} characters from A-Z a-z 0-9 . _ -"
    )]
    InvalidSessionId(String),
    /// A filesystem operation failed.
    #[error("session temporary directory {path}: {source}")]
    Io {
        /// The path involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The path exists but is not a plain directory.
    #[error(
        "session temporary directory {0} exists but is not a plain directory \
         (a symlink is refused)"
    )]
    NotADirectory(PathBuf),
    /// The created directory is not inside the base directory.
    #[error("session temporary directory {0} escapes the temporary base directory")]
    Escapes(PathBuf),
}

impl SessionError {
    fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// A session's private temporary workspace.
///
/// Layout under the system temporary directory:
///
/// ```text
/// /tmp/own-harness-<uid>/                mode 0700, our base
/// ├── <session-id>/                      mode 0700, the session scratch dir
/// ├── <session-id>.lock/                 ownership marker (pid inside)
/// └── <session-id>~<pid>-<nonce>/        a concurrent peer with the same id
/// ```
///
/// * Opening the same id while the owner is alive gives the second process its
///   own `~<pid>-<nonce>` directory: two live sessions never share files.
/// * Re-opening after the owner is gone reclaims `<session-id>` **with its
///   files**, which is what a resumed session expects; only a dead owner's lock
///   is taken over.
/// * Every directory is created mode 0700, a symlink in its place is refused,
///   and the canonicalized path must stay inside the base.
/// * Dropping a workspace removes only what it owns, never a live peer's
///   directory.
#[derive(Debug)]
pub struct SessionWorkspace {
    session_id: String,
    base: PathBuf,
    root: PathBuf,
    lock: Option<PathBuf>,
}

impl SessionWorkspace {
    /// Opens (or creates) the workspace of `session_id` under `temp_root`.
    ///
    /// `temp_root` is normally [`std::env::temp_dir`]; a test passes a
    /// disposable directory. The base directory is
    /// `<temp_root>/own-harness-<uid>`.
    pub fn open(temp_root: impl AsRef<Path>, session_id: &str) -> Result<Self, SessionError> {
        let session_id = validate_session_id(session_id)?;
        let base = temp_root
            .as_ref()
            .join(format!("{BASE_DIR}-{}", user_tag()));
        ensure_private_dir(&base)?;

        let canonical_base =
            fs::canonicalize(&base).map_err(|error| SessionError::io(&base, error))?;
        let lock = base.join(format!("{session_id}{LOCK_SUFFIX}"));
        let canonical_root = base.join(&session_id);

        let owned = claim_lock(&lock);

        let root = if owned {
            ensure_private_dir(&canonical_root)?;
            remove_stale_peers(&base, &session_id);
            canonical_root
        } else {
            let peer = base.join(format!(
                "{session_id}{PEER_MARK}{}-{}",
                std::process::id(),
                nonce()
            ));
            ensure_private_dir(&peer)?;
            fs::write(peer.join(".pid"), std::process::id().to_string())
                .map_err(|error| SessionError::io(&peer, error))?;
            peer
        };

        let canonical = fs::canonicalize(&root).map_err(|error| SessionError::io(&root, error))?;
        if !canonical.starts_with(&canonical_base) {
            if owned {
                release_lock(&lock);
                let _ = fs::remove_dir_all(&root);
            }
            return Err(SessionError::Escapes(canonical));
        }

        Ok(Self {
            session_id,
            base,
            root: canonical,
            lock: owned.then_some(lock),
        })
    }

    /// The session id this workspace belongs to.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The base directory holding every session workspace of this user.
    #[must_use]
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// The session's private scratch directory (mode 0700).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// True when this process owns the session-named directory (as opposed to a
    /// concurrent peer's suffixed directory).
    #[must_use]
    pub fn owns_session(&self) -> bool {
        self.lock.is_some()
    }
}

impl Drop for SessionWorkspace {
    fn drop(&mut self) {
        // Remove the directory before the lock: while the lock exists nobody else
        // can claim the session, so we never delete a directory a new owner has
        // just started writing into.
        let _ = fs::remove_dir_all(&self.root);
        if let Some(lock) = self.lock.take() {
            release_lock(&lock);
        }
    }
}

/// Rejects anything that is not a single safe path segment.
pub(crate) fn validate_session_id(session_id: &str) -> Result<String, SessionError> {
    let trimmed = session_id.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= MAX_SESSION_ID
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && trimmed != "."
        && trimmed != "..";
    if valid {
        Ok(trimmed.to_string())
    } else {
        Err(SessionError::InvalidSessionId(session_id.to_string()))
    }
}

/// A stable, filesystem-safe tag for the current user.
fn user_tag() -> String {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let Ok(metadata) = fs::metadata("/proc/self") {
            return metadata.uid().to_string();
        }
    }
    let user = std::env::var("USER").unwrap_or_default();
    validate_session_id(&user).unwrap_or_else(|_| "user".to_string())
}

/// Creates a directory if it is missing, refusing a symlink or a file in its
/// place and enforcing mode 0700.
fn ensure_private_dir(path: &Path) -> Result<(), SessionError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(SessionError::NotADirectory(path.to_path_buf()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                if metadata.permissions().mode() & 0o777 != 0o700 {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                        .map_err(|error| SessionError::io(path, error))?;
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Two harnesses in one process can race to create the base directory;
            // losing that race is not an error, but the winner must be a directory.
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(path)
                        .map_err(|error| SessionError::io(path, error))?;
                    if !metadata.is_dir() {
                        return Err(SessionError::NotADirectory(path.to_path_buf()));
                    }
                }
                Err(error) => return Err(SessionError::io(path, error)),
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                    .map_err(|error| SessionError::io(path, error))?;
            }
            Ok(())
        }
        Err(error) => Err(SessionError::io(path, error)),
    }
}

/// Tries to take the session lock, taking over one whose owner is gone.
///
/// The lock is a directory created with `create_dir`: atomic on POSIX, no
/// dependencies, and it survives a crash rather than vanishing with a file
/// handle.
fn claim_lock(lock: &Path) -> bool {
    if fs::create_dir(lock).is_ok() {
        let _ = fs::write(lock.join("pid"), std::process::id().to_string());
        return true;
    }
    if let Some(pid) = owner_pid(lock) {
        if process_is_alive(pid) {
            return false;
        }
    } else if is_fresh(lock) {
        // The owner is creating the lock right now: `create_dir` succeeds a few
        // microseconds before the `pid` file is written, and treating that window
        // as "stale" would let two harnesses own the same session directory
        // (their drops then delete each other's files).
        return false;
    }
    // The owner is gone: move the stale marker aside (atomic, so two processes
    // racing here cannot both win) and try once more.
    let aside = lock.with_extension(format!("stale-{}", nonce()));
    if fs::rename(lock, &aside).is_err() {
        return false;
    }
    let _ = fs::remove_dir_all(&aside);
    if fs::create_dir(lock).is_ok() {
        let _ = fs::write(lock.join("pid"), std::process::id().to_string());
        return true;
    }
    false
}

fn release_lock(lock: &Path) {
    let _ = fs::remove_dir_all(lock);
}

/// True when a process with this pid exists.
///
/// Linux answers from `/proc`; elsewhere the answer is conservatively "alive",
/// so a lock is never taken over on a system where liveness cannot be checked.
#[cfg(target_os = "linux")]
fn process_is_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(not(target_os = "linux"))]
fn process_is_alive(_pid: u32) -> bool {
    true
}

/// Removes peer directories left behind by crashed processes.
fn remove_stale_peers(base: &Path, session_id: &str) {
    let prefix = format!("{session_id}{PEER_MARK}");
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&prefix) {
            continue;
        }
        let dir = entry.path();
        match owner_pid_of(&dir, ".pid") {
            Some(pid) if process_is_alive(pid) => continue,
            None if is_fresh(&dir) => continue,
            _ => {}
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Reads the owner pid of a lock or peer directory.
///
/// A directory exists before its `pid` file does, so a missing file is retried
/// briefly instead of being read as "the owner is gone".
fn owner_pid(dir: &Path) -> Option<u32> {
    owner_pid_of(dir, "pid")
}

fn owner_pid_of(dir: &Path, name: &str) -> Option<u32> {
    for attempt in 0..8 {
        if let Ok(text) = fs::read_to_string(dir.join(name))
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return Some(pid);
        }
        if attempt < 7 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    None
}

/// True when `dir` was created moments ago, i.e. its owner may still be
/// writing the `pid` file.
fn is_fresh(dir: &Path) -> bool {
    fs::metadata(dir)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < std::time::Duration::from_secs(2))
}

/// A short unique suffix without a `uuid` round trip through a string.
fn nonce() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| u64::try_from(elapsed.as_nanos())
                .unwrap_or(u64::MAX))
            ^ u64::from(std::process::id())
            ^ COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// What the gateway decided about one tool call.
#[derive(Debug, Clone)]
pub enum GateOutcome {
    /// Run the call, optionally under an OS-level boundary.
    Allow {
        /// The boundary the executor must apply, when the policy set one.
        sandbox: Option<SandboxSpec>,
        /// Id of the policy whose decision allowed the call.
        policy: Option<String>,
    },
    /// Do not run the call. `message` is the error result the model reads.
    Block {
        /// Why the call was refused, as the model sees it.
        message: String,
        /// The decision that produced the refusal.
        decision: PolicyDecision,
        /// Id of the policy that produced it.
        policy: Option<String>,
    },
}

impl GateOutcome {
    /// True for [`Self::Block`].
    #[must_use]
    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Block { .. })
    }

    /// The model-facing refusal text, when the call is blocked.
    #[must_use]
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Allow { .. } => None,
            Self::Block { message, .. } => Some(message),
        }
    }
}

/// One merged evaluation, with the policy that produced it.
struct Evaluation {
    decision: PolicyDecision,
    policy: Option<Arc<dyn ToolPolicy>>,
}

impl Evaluation {
    fn policy_id(&self) -> Option<String> {
        self.policy.as_ref().map(|policy| policy.id().to_string())
    }
}

/// The registered policies and the execution context they evaluate in.
///
/// One gate belongs to one harness: a second harness (another session) has its
/// own gate and its own [`ExecutionContext`], so a policy can never be asked
/// about a directory it does not own.
pub struct PolicyGate {
    policies: Vec<Arc<dyn ToolPolicy>>,
    context: ExecutionContext,
    /// When true, an empty policy set refuses every call instead of allowing
    /// everything: a composition layer that requires a security policy must not
    /// lose it silently when the extension fails to load.
    required: bool,
}

impl std::fmt::Debug for PolicyGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PolicyGate")
            .field(
                "policies",
                &self
                    .policies
                    .iter()
                    .map(|policy| policy.id())
                    .collect::<Vec<_>>(),
            )
            .field("context", &self.context)
            .field("required", &self.required)
            .finish()
    }
}

impl PolicyGate {
    /// A gate over the registered policies.
    ///
    /// `required` is the composition layer's promise that a policy is installed:
    /// with no policy registered, every call is then refused instead of running
    /// unguarded.
    #[must_use]
    pub fn new(
        policies: Vec<Arc<dyn ToolPolicy>>,
        context: ExecutionContext,
        required: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            policies,
            context,
            required,
        })
    }

    /// True when this gate refuses calls because no policy is installed.
    #[must_use]
    pub fn is_missing_required_policy(&self) -> bool {
        self.required && self.policies.is_empty()
    }

    /// The execution context every evaluation sees.
    #[must_use]
    pub fn context(&self) -> &ExecutionContext {
        &self.context
    }

    /// The registered policies, in registration order.
    #[must_use]
    pub fn policies(&self) -> &[Arc<dyn ToolPolicy>] {
        &self.policies
    }

    /// True when no policy is registered, so nothing restricts a call.
    ///
    /// The composition layer decides whether that is acceptable: it sets
    /// `require_tool_policy`, which makes an empty set refuse every call. The
    /// gateway itself stays on the execution path either way.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.policies.is_empty()
    }

    /// One `(id, summary)` row per policy, for the policy command and logs.
    #[must_use]
    pub fn status(&self) -> Vec<(String, String)> {
        self.policies
            .iter()
            .map(|policy| (policy.id().to_string(), policy.summary()))
            .collect()
    }

    /// Evaluates every policy and merges the results (strictest wins).
    async fn evaluate(&self, request: &ToolRequest) -> Evaluation {
        let mut best: Option<Evaluation> = None;
        for policy in &self.policies {
            // A policy that panics has failed to decide, and a failed decision must
            // fail closed: an allow it never returned is not an allow.
            let decision =
                match std::panic::AssertUnwindSafe(policy.evaluate(request, &self.context))
                    .catch_unwind()
                    .await
                {
                    Ok(decision) => decision,
                    Err(panic) => {
                        let detail = crate::tools::panic_message(panic.as_ref());
                        tracing::error!(%detail, "a tool policy panicked; refusing the call");
                        PolicyDecision::Deny(harness_api::PolicyDeny::new(
                            "policy.panic",
                            format!("the tool policy panicked: {detail}"),
                        ))
                    }
                };
            let stricter = best
                .as_ref()
                .is_none_or(|current| decision.rank() > current.decision.rank());
            if stricter {
                best = Some(Evaluation {
                    decision,
                    policy: Some(policy.clone()),
                });
            }
        }
        best.unwrap_or(Evaluation {
            decision: PolicyDecision::Allow,
            policy: None,
        })
    }

    /// The mandatory check every tool call passes.
    pub async fn check(
        &self,
        request: &ToolRequest,
        interactions: Option<&Arc<dyn InteractionHost>>,
        cancel: &CancellationToken,
    ) -> GateOutcome {
        if self.is_missing_required_policy() {
            return GateOutcome::Block {
                message: format!(
                    "No tool policy is installed and this harness requires one, so the `{}` call \
                     was not executed. A policy extension failed to load or was reloaded away.",
                    request.tool
                ),
                decision: PolicyDecision::deny(
                    "no-policy",
                    "this harness refuses tool execution without a policy",
                ),
                policy: None,
            };
        }
        let evaluation = self.evaluate(request).await;
        let policy_id = evaluation.policy_id();
        match evaluation.decision {
            PolicyDecision::Allow => GateOutcome::Allow {
                sandbox: evaluation
                    .policy
                    .as_ref()
                    .and_then(|policy| policy.sandbox(request, &self.context)),
                policy: policy_id,
            },
            PolicyDecision::Deny(deny) => GateOutcome::Block {
                message: denied_message(request, &deny),
                decision: PolicyDecision::Deny(deny),
                policy: policy_id,
            },
            PolicyDecision::Ask(ask) => {
                self.authorize(request, ask, evaluation.policy, interactions, cancel)
                    .await
            }
        }
    }

    /// Asks the user and turns the answer into an outcome.
    ///
    /// Every path that is not an explicit approval is a refusal: a rejection, a
    /// dismissal, a timeout, an abort, an interface that cannot ask, and an
    /// answer this code does not recognise all block the call.
    async fn authorize(
        &self,
        request: &ToolRequest,
        ask: PolicyAsk,
        policy: Option<Arc<dyn ToolPolicy>>,
        interactions: Option<&Arc<dyn InteractionHost>>,
        cancel: &CancellationToken,
    ) -> GateOutcome {
        let policy_id = policy.as_ref().map(|policy| policy.id().to_string());
        let Some(interactions) = interactions else {
            return GateOutcome::Block {
                message: format!(
                    "This `{}` call requires approval ({}) but this runtime has no interface to \
                     ask. It was not executed. Do not retry it; report that it needs approval.",
                    request.tool, ask.reason
                ),
                decision: PolicyDecision::Ask(ask),
                policy: policy_id,
            };
        };

        let danger = ask.severity == InteractionSeverity::Danger;
        let mut options = Vec::new();
        if !danger {
            options.push(
                InteractionOption::new(ALLOW_ONCE, "Allow once")
                    .described("run this one call")
                    .default_selected(),
            );
        }
        if let Some(key) = &ask.remember {
            options.push(
                InteractionOption::new(ALLOW_SESSION, "Allow for this session").described(format!(
                    "stop asking about this for the rest of the session: {key}"
                )),
            );
        }
        options.push({
            let option = InteractionOption::new(REJECT, "Reject")
                .described("block the call and tell the model why");
            if danger {
                option.default_selected()
            } else {
                option
            }
        });

        let mut description = ask.reason.clone();
        for detail in &ask.details {
            description.push('\n');
            description.push_str(detail);
        }
        let prompt = InteractionRequest::select_one(
            InteractionOrigin::new(policy_id.clone().unwrap_or_else(|| "policy".to_string())),
            format!("Allow `{}`?", request.tool),
            SelectSpec::one(options).with_notes(
                NotesSpec::new().with_placeholder("reason sent to the model (optional)"),
            ),
        )
        .with_description(description)
        .with_severity(ask.severity);

        let outcome = match interactions
            .request_interaction(prompt, cancel.clone())
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                return GateOutcome::Block {
                    message: format!(
                        "This `{}` call requires approval ({}) but the request failed: {error}. \
                         It was not executed.",
                        request.tool, ask.reason
                    ),
                    decision: PolicyDecision::Ask(ask),
                    policy: policy_id,
                };
            }
        };

        let selected = outcome
            .selected()
            .map(harness_api::OptionId::as_str)
            .map(str::to_string);
        let notes = match outcome.answer() {
            Some(InteractionAnswer::Selected { notes, .. }) => {
                notes.as_deref().map(str::trim).filter(|n| !n.is_empty())
            }
            _ => None,
        };
        let suffix = notes.map_or_else(String::new, |notes| format!(" ({notes})"));

        match selected.as_deref() {
            Some(ALLOW_ONCE) => {
                if let Some(policy) = &policy {
                    policy.authorized(request, false);
                }
                GateOutcome::Allow {
                    sandbox: policy
                        .as_ref()
                        .and_then(|policy| policy.sandbox(request, &self.context)),
                    policy: policy_id,
                }
            }
            Some(ALLOW_SESSION) if ask.remember.is_some() => {
                if let Some(policy) = &policy {
                    policy.authorized(request, true);
                }
                GateOutcome::Allow {
                    sandbox: policy
                        .as_ref()
                        .and_then(|policy| policy.sandbox(request, &self.context)),
                    policy: policy_id,
                }
            }
            Some(REJECT) => GateOutcome::Block {
                message: format!(
                    "The user rejected this `{}` call: {}{suffix}. It was not executed. \
                     Do not retry it unchanged.",
                    request.tool, ask.reason
                ),
                decision: PolicyDecision::Ask(ask),
                policy: policy_id,
            },
            Some(other) => GateOutcome::Block {
                message: format!(
                    "The approval interface returned an unexpected answer `{other}` for a `{}` \
                     call; it is treated as a refusal and the call was not executed.",
                    request.tool
                ),
                decision: PolicyDecision::Ask(ask),
                policy: policy_id,
            },
            None => {
                let reason = outcome
                    .cancellation()
                    .map_or_else(|| "no answer".to_string(), |reason| reason.to_string());
                GateOutcome::Block {
                    message: format!(
                        "No approval was given for this `{}` call ({reason}); it was not executed. \
                         The user did not necessarily refuse — wait for a new instruction before \
                         retrying.",
                        request.tool
                    ),
                    decision: PolicyDecision::Ask(ask),
                    policy: policy_id,
                }
            }
        }
    }
}

/// The error result the model reads for a denial.
fn denied_message(request: &ToolRequest, deny: &PolicyDeny) -> String {
    format!(
        "`{}` was blocked by the active security policy [{}]: {}. It was not executed. \
         Do not retry it unchanged; use an allowed alternative or ask the user.",
        request.tool, deny.rule, deny.reason
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use async_trait::async_trait;

    /// A policy whose decision and sandbox are fixed.
    #[derive(Debug)]
    struct Fixed {
        id: &'static str,
        decision: PolicyDecision,
        sandbox: Option<SandboxSpec>,
        approved: Mutex<Vec<(String, bool)>>,
    }

    #[async_trait]
    impl ToolPolicy for Fixed {
        fn id(&self) -> &str {
            self.id
        }

        async fn evaluate(
            &self,
            _request: &ToolRequest,
            _context: &ExecutionContext,
        ) -> PolicyDecision {
            self.decision.clone()
        }

        fn sandbox(
            &self,
            _request: &ToolRequest,
            _context: &ExecutionContext,
        ) -> Option<SandboxSpec> {
            self.sandbox.clone()
        }

        fn authorized(&self, request: &ToolRequest, for_session: bool) {
            self.approved
                .lock()
                .expect("lock")
                .push((request.tool.clone(), for_session));
        }
    }

    fn policy(id: &'static str, decision: PolicyDecision) -> Arc<Fixed> {
        Arc::new(Fixed {
            id,
            decision,
            sandbox: None,
            approved: Mutex::new(Vec::new()),
        })
    }

    fn context(root: &Path) -> ExecutionContext {
        ExecutionContext::new("test", root, root.join("scratch"))
    }

    fn request() -> ToolRequest {
        ToolRequest::new("bash", serde_json::json!({"command": "ls"}))
    }

    #[tokio::test]
    async fn the_strictest_policy_decides_and_deny_wins_over_allow() {
        let dir = std::env::temp_dir();
        let gate = PolicyGate::new(
            vec![
                policy("permissive", PolicyDecision::Allow).clone(),
                policy("strict", PolicyDecision::deny("rule", "no")).clone(),
            ],
            context(&dir),
            false,
        );
        let outcome = gate
            .check(&request(), None, &CancellationToken::new())
            .await;
        assert!(outcome.is_blocked());
        assert!(outcome.message().unwrap().contains("[rule]"));
        match outcome {
            GateOutcome::Block { policy, .. } => assert_eq!(policy.as_deref(), Some("strict")),
            GateOutcome::Allow { .. } => panic!("expected a block"),
        }
    }

    #[tokio::test]
    async fn an_ask_without_an_interface_fails_closed() {
        let dir = std::env::temp_dir();
        let gate = PolicyGate::new(
            vec![policy("asker", PolicyDecision::ask("network access"))],
            context(&dir),
            false,
        );
        let outcome = gate
            .check(&request(), None, &CancellationToken::new())
            .await;
        assert!(outcome.is_blocked());
        let message = outcome.message().unwrap();
        assert!(message.contains("no interface to ask"), "{message}");
        assert!(message.contains("not executed"), "{message}");
    }

    #[tokio::test]
    async fn an_allow_carries_the_sandbox_and_an_empty_set_allows_everything() {
        let dir = std::env::temp_dir();
        let spec = SandboxSpec::new("/bin/sandbox", vec!["--write".into()], "test boundary");
        let strict = Arc::new(Fixed {
            id: "sandboxing",
            decision: PolicyDecision::Allow,
            sandbox: Some(spec.clone()),
            approved: Mutex::new(Vec::new()),
        });
        let gate = PolicyGate::new(vec![strict], context(&dir), false);
        match gate
            .check(&request(), None, &CancellationToken::new())
            .await
        {
            GateOutcome::Allow { sandbox, policy } => {
                assert_eq!(sandbox, Some(spec));
                assert_eq!(policy.as_deref(), Some("sandboxing"));
            }
            GateOutcome::Block { message, .. } => panic!("unexpected block: {message}"),
        }

        let empty = PolicyGate::new(Vec::new(), context(&dir), true);
        assert!(empty.is_empty());
        assert!(empty.is_missing_required_policy());
        let blocked = empty
            .check(&request(), None, &CancellationToken::new())
            .await;
        assert!(
            blocked.is_blocked(),
            "a harness that requires a policy refuses calls without one"
        );
        assert!(blocked.message().unwrap().contains("No tool policy"));
        let optional = PolicyGate::new(Vec::new(), context(&dir), false);
        assert!(
            !optional
                .check(&request(), None, &CancellationToken::new())
                .await
                .is_blocked(),
            "a harness without the requirement is unchanged"
        );
        assert_eq!(empty.status(), Vec::new());
    }

    // ----------------------------------------------------- session workspace

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("harness-ws-test-{}", nonce()));
            fs::create_dir_all(&path).expect("temp root");
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }

    #[test]
    fn sessions_get_private_independent_directories() {
        let root = TempRoot::new();
        let first = SessionWorkspace::open(&root.0, "alpha").expect("first");
        let second = SessionWorkspace::open(&root.0, "beta").expect("second");
        assert_ne!(first.path(), second.path());
        assert!(first.path().is_dir());
        assert!(second.path().is_dir());
        assert!(first.owns_session());
        assert!(second.owns_session());
        #[cfg(unix)]
        {
            assert_eq!(mode(first.path()), 0o700);
            assert_eq!(mode(second.path()), 0o700);
            assert_eq!(mode(first.base()), 0o700);
        }
        fs::write(first.path().join("only-in-alpha"), "x").expect("write");
        assert!(!second.path().join("only-in-alpha").exists());
    }

    #[test]
    fn concurrent_sessions_with_the_same_id_never_share_a_directory() {
        let root = TempRoot::new();
        let owner = SessionWorkspace::open(&root.0, "shared").expect("owner");
        let peer = SessionWorkspace::open(&root.0, "shared").expect("peer");
        assert!(owner.owns_session());
        assert!(!peer.owns_session(), "the second opener is a peer");
        assert_ne!(owner.path(), peer.path());
        fs::write(owner.path().join("owner-file"), "a").expect("write");
        assert!(!peer.path().join("owner-file").exists());

        // Dropping the owner removes only its own directory, never a live peer.
        let peer_path = peer.path().to_path_buf();
        drop(owner);
        assert!(peer_path.is_dir(), "the live peer directory survives");
        drop(peer);
        assert!(!peer_path.exists(), "the peer removes its own directory");
    }

    #[test]
    fn a_lock_whose_owner_is_still_writing_its_pid_is_not_stolen() {
        let root = TempRoot::new();
        // The window between `create_dir` and writing the `pid` file: the lock
        // exists and looks ownerless. Taking it over would give two harnesses
        // the same session directory, and their drops would delete each other's
        // files.
        let base = root.0.join(format!("{BASE_DIR}-{}", user_tag()));
        fs::create_dir_all(base.join("in-flight.lock")).expect("lock");

        let workspace = SessionWorkspace::open(&root.0, "in-flight").expect("workspace");
        assert!(
            !workspace.owns_session(),
            "a fresh lock without its pid is treated as owned"
        );
        assert!(
            workspace
                .path()
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("in-flight~")),
            "the second harness takes a peer directory instead: {}",
            workspace.path().display()
        );
    }

    #[test]
    fn a_session_is_reused_after_its_owner_is_gone_but_not_while_it_is_alive() {
        let root = TempRoot::new();
        let workspace = SessionWorkspace::open(&root.0, "resume-me").expect("workspace");
        fs::write(workspace.path().join("kept"), "state").expect("write");
        let path = workspace.path().to_path_buf();
        // Simulate a crash: the directory and its lock stay behind with a pid
        // that no longer exists.
        let lock = root
            .0
            .join(format!("{BASE_DIR}-{}", user_tag()))
            .join("resume-me.lock");
        fs::write(lock.join("pid"), "999999").expect("stale pid");
        std::mem::forget(workspace);

        let resumed = SessionWorkspace::open(&root.0, "resume-me").expect("resume");
        assert!(resumed.owns_session(), "a stale lock is taken over");
        assert_eq!(
            resumed.path(),
            path,
            "the resumed session keeps its directory"
        );
        assert_eq!(
            fs::read_to_string(path.join("kept")).expect("read"),
            "state",
            "files from the previous run are still there"
        );
    }

    #[test]
    fn a_symlinked_session_directory_is_refused() {
        let root = TempRoot::new();
        let base = root.0.join(format!("{BASE_DIR}-{}", user_tag()));
        fs::create_dir_all(base.join("evil.lock")).expect("lock dir");
        // A dead owner, so the lock is genuinely stale and the takeover reaches
        // the session directory itself.
        fs::write(base.join("evil.lock").join("pid"), "999999").expect("stale pid");
        let elsewhere = root.0.join("elsewhere");
        fs::create_dir_all(&elsewhere).expect("target");
        std::os::unix::fs::symlink(&elsewhere, base.join("evil")).expect("symlink");
        let error = SessionWorkspace::open(&root.0, "evil").expect_err("must refuse");
        assert!(matches!(error, SessionError::NotADirectory(_)), "{error}");
    }

    #[test]
    fn session_ids_must_be_one_safe_path_segment() {
        let root = TempRoot::new();
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "../escape",
            "with space",
            &"x".repeat(65),
        ] {
            assert!(
                matches!(
                    SessionWorkspace::open(&root.0, bad),
                    Err(SessionError::InvalidSessionId(_))
                ),
                "`{bad}` must be refused"
            );
        }
        assert!(SessionWorkspace::open(&root.0, "ok-1._x").is_ok());
    }

    #[test]
    fn a_peer_left_by_a_dead_process_is_removed_when_the_lock_is_reclaimed() {
        let root = TempRoot::new();
        let base = root.0.join(format!("{BASE_DIR}-{}", user_tag()));
        fs::create_dir_all(base.join("cleanup~999999-dead")).expect("peer dir");
        fs::write(base.join("cleanup~999999-dead/.pid"), "999999").expect("pid");
        let workspace = SessionWorkspace::open(&root.0, "cleanup").expect("workspace");
        assert!(
            !base.join("cleanup~999999-dead").exists(),
            "a dead peer's directory is cleaned on reclaim"
        );
        drop(workspace);
    }

    #[test]
    fn a_peer_directory_of_a_live_process_is_kept() {
        let root = TempRoot::new();
        let base = root.0.join(format!("{BASE_DIR}-{}", user_tag()));
        let live = format!("live~{}-x", std::process::id());
        fs::create_dir_all(base.join(&live)).expect("peer dir");
        fs::write(
            base.join(&live).join(".pid"),
            std::process::id().to_string(),
        )
        .expect("pid");
        let workspace = SessionWorkspace::open(&root.0, "live").expect("workspace");
        assert!(base.join(&live).is_dir(), "a live peer is never removed");
        drop(workspace);
    }
}
