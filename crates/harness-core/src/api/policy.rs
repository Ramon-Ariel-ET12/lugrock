//! The tool-policy contract: the mandatory evaluation every tool call passes
//! before it executes.
//!
//! A policy is contributed by an extension (see
//! [`crate::api::ExtensionRegistrar::register_policy`]) and consulted by the
//! runtime for **every** tool call, on every execution path. It does not
//! execute anything: it reads the request and the execution context and returns
//! one of three decisions. The runtime enforces the decision:
//!
//! * [`PolicyDecision::Allow`] — execute.
//! * [`PolicyDecision::Ask`] — ask the user first through the interaction
//!   contract; execute only after an explicit approval. A cancelled, timed-out
//!   or unanswerable request is a refusal, never an approval.
//! * [`PolicyDecision::Deny`] — do not execute; report an error result.
//!
//! Several policies may be registered. Their decisions are merged by taking the
//! strictest one (`deny` > `ask` > `allow`), so no policy can widen what
//! another one restricts. A policy cannot be bypassed: the runtime has one tool
//! execution path and it consults the policy set on it.
//!
//! Security boundaries that a policy cannot lift — sensitive files, system
//! directories, catastrophic deletes — belong *inside* the policy: it checks
//! them before it consults any user rule, so a permissive rule cannot override
//! them. The runtime only merges decisions; it never lets an `allow` override a
//! `deny`.

use std::fmt;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::interaction::InteractionSeverity;

/// Option id of "run this one call" in the authorization request the runtime
/// builds from a [`PolicyDecision::Ask`].
///
/// Policies and frontends never see these ids — the runtime owns the request —
/// but they are public so a test can answer the prompt the way a user would.
pub const ALLOW_ONCE: &str = "allow-once";

/// Option id of "run this and stop asking for the rest of the session".
pub const ALLOW_SESSION: &str = "allow-session";

/// Option id of "do not run this".
pub const REJECT: &str = "reject";

/// One tool call as a policy sees it.
///
/// The arguments are the validated JSON object the model produced, exactly as
/// the tool will receive them, so a policy and its tool cannot disagree about
/// what is being authorized.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolRequest {
    /// Name of the tool being called.
    pub tool: String,
    /// Arguments of the call, always a JSON object.
    pub args: Value,
}

impl ToolRequest {
    /// A request for one tool and its arguments.
    #[must_use]
    pub fn new(tool: impl Into<String>, args: Value) -> Self {
        Self {
            tool: tool.into(),
            args,
        }
    }

    /// One string argument, if it is present and a string.
    #[must_use]
    pub fn argument(&self, key: &str) -> Option<&str> {
        self.args.get(key).and_then(Value::as_str)
    }
}

/// The execution context the runtime supplies to every evaluation.
///
/// The runtime owns the session and its temporary workspace; a policy consumes
/// the context and never inspects another session's directories. Paths are
/// absolute; `working_dir` and `scratch_dir` are canonicalized (symlinks
/// resolved) before they reach a policy, so a decision compares real paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionContext {
    /// Id of the session this evaluation belongs to.
    pub session_id: String,
    /// The authorized workspace root: the directory the harness was started in.
    pub working_dir: PathBuf,
    /// The session's private temporary workspace, mode `0700`, unique per
    /// session and never shared between concurrent sessions by default.
    pub scratch_dir: PathBuf,
}

impl ExecutionContext {
    /// A context for one session.
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        working_dir: impl Into<PathBuf>,
        scratch_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            working_dir: working_dir.into(),
            scratch_dir: scratch_dir.into(),
        }
    }

    /// The workspace root.
    #[must_use]
    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    /// The session's private temporary workspace.
    #[must_use]
    pub fn scratch_dir(&self) -> &Path {
        &self.scratch_dir
    }
}

impl fmt::Display for ExecutionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "session {} · workspace {} · scratch {}",
            self.session_id,
            self.working_dir.display(),
            self.scratch_dir.display()
        )
    }
}

/// Why a policy wants the user to authorize a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyAsk {
    /// One line the user reads first.
    pub reason: String,
    /// Context rows under the reason: the command, the path, the rule.
    pub details: Vec<String>,
    /// A key under which the runtime may offer "allow for this session".
    ///
    /// `None` means the ask can never be remembered: every matching call asks
    /// again. A policy chooses a key that names exactly the operation the user
    /// would be approving (the full command text, not a prefix of it).
    pub remember: Option<String>,
    /// How prominently to present it. A `Danger` request defaults to refusal.
    pub severity: InteractionSeverity,
}

impl PolicyAsk {
    /// An ask with a reason and no details.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            details: Vec::new(),
            remember: None,
            severity: InteractionSeverity::Warning,
        }
    }

    /// Adds one context row.
    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.details.push(detail.into());
        self
    }

    /// Allows the runtime to offer "allow for this session" under `key`.
    #[must_use]
    pub fn rememberable(mut self, key: impl Into<String>) -> Self {
        self.remember = Some(key.into());
        self
    }

    /// Sets the severity.
    #[must_use]
    pub fn with_severity(mut self, severity: InteractionSeverity) -> Self {
        self.severity = severity;
        self
    }
}

/// Why a policy refused a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyDeny {
    /// One line the model and the user read.
    pub reason: String,
    /// The rule or boundary that produced the refusal, for the transcript.
    pub rule: String,
}

impl PolicyDeny {
    /// A refusal naming its rule.
    #[must_use]
    pub fn new(rule: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            rule: rule.into(),
        }
    }
}

/// What a policy decided about one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PolicyDecision {
    /// Execute the call.
    Allow,
    /// Ask the user before executing.
    Ask(PolicyAsk),
    /// Never execute.
    Deny(PolicyDeny),
}

impl PolicyDecision {
    /// Allows the call.
    #[must_use]
    pub fn allow() -> Self {
        Self::Allow
    }

    /// Asks the user first.
    #[must_use]
    pub fn ask(reason: impl Into<String>) -> Self {
        Self::Ask(PolicyAsk::new(reason))
    }

    /// Refuses the call.
    #[must_use]
    pub fn deny(rule: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Deny(PolicyDeny::new(rule, reason))
    }

    /// How restrictive the decision is: `0` allow, `1` ask, `2` deny.
    ///
    /// The runtime merges decisions by taking the highest rank, which is why an
    /// `allow` from one policy can never widen another policy's restriction.
    #[must_use]
    pub fn rank(&self) -> u8 {
        match self {
            Self::Allow => 0,
            Self::Ask(_) => 1,
            Self::Deny(_) => 2,
        }
    }

    /// True for [`Self::Allow`].
    #[must_use]
    pub fn is_allow(&self) -> bool {
        matches!(self, Self::Allow)
    }

    /// True for [`Self::Deny`].
    #[must_use]
    pub fn is_deny(&self) -> bool {
        matches!(self, Self::Deny(_))
    }

    /// True for [`Self::Ask`].
    #[must_use]
    pub fn is_ask(&self) -> bool {
        matches!(self, Self::Ask(_))
    }

    /// The stricter of two decisions. On a tie the first one is kept, so the
    /// result is deterministic for a fixed policy order.
    #[must_use]
    pub fn negotiate(self, other: Self) -> Self {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }

    /// One line describing the decision, for the transcript and the policy command.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::Allow => "allow".to_string(),
            Self::Ask(ask) => format!("ask: {}", ask.reason),
            Self::Deny(deny) => format!("deny[{}]: {}", deny.rule, deny.reason),
        }
    }
}

/// An OS-level boundary the executor must apply to the child process.
///
/// A policy decides; the tool that spawns a process enforces. The spec is plain
/// data so it crosses the policy/tool boundary without a trait object, can be
/// logged, and can be tested on both sides independently.
///
/// The contract: instead of spawning `program args…`, the tool spawns
///
/// ```text
/// <launcher> <launcher_args…> -- <program> <args…>
/// ```
///
/// The launcher applies the restriction to itself and then `exec`s the command,
/// so the boundary is inherited by the whole process tree. It must fail when it
/// cannot establish the restriction; the tool reports that failure as an error
/// result instead of running the command unconstrained.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub struct SandboxSpec {
    /// Launcher executable.
    pub launcher: PathBuf,
    /// Arguments that configure the restriction.
    #[serde(default)]
    pub launcher_args: Vec<String>,
    /// Which boundary this is, for the tool result and the logs
    /// (`"landlock abi 10 · writes: workspace, scratch · network: denied"`).
    pub label: String,
}

impl SandboxSpec {
    /// A boundary applied by `launcher` with the given arguments.
    #[must_use]
    pub fn new(
        launcher: impl Into<PathBuf>,
        launcher_args: Vec<String>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            launcher: launcher.into(),
            launcher_args,
            label: label.into(),
        }
    }
}

/// Evaluation of tool calls against the active mode and execution context.
///
/// Implementations must be deterministic for a fixed request and context (the
/// exception is a session grant recorded through [`Self::authorized`]), must not
/// panic, and must fail closed when they cannot analyse a request: an
/// unparseable command is at least an `Ask`, never an `Allow`.
#[async_trait]
pub trait ToolPolicy: Send + Sync + fmt::Debug {
    /// Stable id of the policy, used as the interaction origin and in events.
    fn id(&self) -> &str;

    /// One-line status for a frontend (`/permissions`): the active mode and the
    /// boundaries in force. Keep it short enough for a notice line.
    fn summary(&self) -> String {
        self.id().to_string()
    }

    /// Evaluates one call. Called for every tool invocation before execution.
    async fn evaluate(&self, request: &ToolRequest, context: &ExecutionContext) -> PolicyDecision;

    /// The OS-level boundary to apply to an **allowed** call, when the policy
    /// imposes one.
    ///
    /// This is separate from the decision because it describes what the kernel
    /// will enforce, not what the user was asked: an `allow` does not lift it,
    /// and an `ask` approval does not lift it either. It is consulted after the
    /// decision, so a denied call never needs a boundary.
    fn sandbox(&self, _request: &ToolRequest, _context: &ExecutionContext) -> Option<SandboxSpec> {
        None
    }

    /// Reports that the user answered this policy's [`PolicyDecision::Ask`].
    ///
    /// Called only after an approval, and only when the policy returned a
    /// `remember` key. `for_session` is true when the user chose "allow for this
    /// session"; a policy that remembers grants must then accept the same
    /// request without asking again, while still honouring its fixed
    /// restrictions (a grant never lifts a mandatory deny).
    fn authorized(&self, _request: &ToolRequest, _for_session: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_strictest_decision_wins_regardless_of_order() {
        let allow = PolicyDecision::allow();
        let ask = PolicyDecision::ask("network access");
        let deny = PolicyDecision::deny("sensitive", "reads a private key");

        assert!(allow.clone().negotiate(ask.clone()).is_ask());
        assert!(ask.clone().negotiate(allow.clone()).is_ask());
        assert!(allow.negotiate(deny.clone()).is_deny());
        assert!(deny.clone().negotiate(ask).is_deny());
        assert!(deny.clone().negotiate(deny.clone()).is_deny());
    }

    #[test]
    fn a_tie_keeps_the_first_decision_so_the_result_is_stable() {
        let first = PolicyDecision::ask("first reason");
        let second = PolicyDecision::ask("second reason");
        assert_eq!(first.clone().negotiate(second), first);
    }

    #[test]
    fn an_ask_carries_details_and_an_optional_remember_key() {
        let ask = PolicyAsk::new("writes outside the workspace")
            .detail("path: /etc/hosts")
            .rememberable("bash:tee /etc/hosts")
            .with_severity(InteractionSeverity::Danger);
        assert_eq!(ask.details, vec!["path: /etc/hosts"]);
        assert_eq!(ask.remember.as_deref(), Some("bash:tee /etc/hosts"));
        assert_eq!(ask.severity, InteractionSeverity::Danger);

        let unrememberable = PolicyAsk::new("ambiguous");
        assert!(unrememberable.remember.is_none());
    }

    #[test]
    fn a_request_reads_its_own_string_arguments() {
        let request = ToolRequest::new("bash", json!({"command": "ls", "timeout_ms": 5}));
        assert_eq!(request.argument("command"), Some("ls"));
        assert_eq!(request.argument("timeout_ms"), None, "not a string");
        assert_eq!(request.argument("cwd"), None);
    }

    #[test]
    fn decisions_round_trip_through_json_for_events_and_logs() {
        let deny = PolicyDecision::deny("sensitive.authorized-keys", "world-writable key");
        let encoded = serde_json::to_string(&deny).expect("serialize");
        assert!(encoded.contains("\"decision\":\"deny\""), "{encoded}");
        let decoded: PolicyDecision = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, deny);
    }
}
