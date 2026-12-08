//! The mandatory tool-call gateway.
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
//! [`crate::api::PolicyDecision::negotiate`] takes the strictest rank.
//!
//! The session's scratch directory is [`crate::sessions::SessionWorkspace`]; the
//! gate only reads the [`crate::api::ExecutionContext`] it is handed.

use futures::FutureExt as _;
use std::sync::Arc;

use crate::api::{
    ALLOW_ONCE, ALLOW_SESSION, ExecutionContext, InteractionAnswer, InteractionHost,
    InteractionOption, InteractionOrigin, InteractionRequest, InteractionSeverity, NotesSpec,
    PolicyAsk, PolicyDecision, PolicyDeny, REJECT, SandboxSpec, SelectSpec, ToolPolicy,
    ToolRequest,
};
use tokio_util::sync::CancellationToken;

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
                        let detail = crate::tools::execution::panic_message(panic.as_ref());
                        tracing::error!(%detail, "a tool policy panicked; refusing the call");
                        PolicyDecision::Deny(crate::api::PolicyDeny::new(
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
            .map(crate::api::OptionId::as_str)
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
    use std::path::Path;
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
}
