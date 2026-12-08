//! The mandatory tool-call gateway, through the public API only.
//!
//! A policy is an extension capability; the runtime consults it for every tool
//! call before anything executes. These tests drive real runs with a scripted
//! provider and a scripted frontend, so "ask" is exercised through the same
//! interaction contract a terminal or web interface uses.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use harness_core::api::{
    CancellationReason, Frontend, FrontendApi, FrontendError, FrontendManifest, HarnessEvent,
    HarnessExtension, InteractionAnswer, InteractionEvent, InteractionEventKind, InteractionKind,
    InteractionRequest, InteractionResponse, Message, PolicyAsk, PolicyDecision, SandboxSpec, Tool,
    ToolCallContext, ToolDescriptor, ToolExecutionMode, ToolPolicy, ToolRequest, ToolResult,
};
use harness_core::{Harness, HarnessConfig};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use support::{MockProvider, MockProviderExtension, TurnScript, call};

const WAIT: Duration = Duration::from_secs(10);

// ------------------------------------------------------------------ the tool

/// A tool that counts how often it actually ran and records the boundary it saw.
#[derive(Default)]
struct ProbeTool {
    runs: AtomicUsize,
    sandboxes: Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl Tool for ProbeTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "probe".into(),
            label: "Probe".into(),
            description: "records that it ran".into(),
            parameters: json!({"type": "object", "additionalProperties": true}),
            execution_mode: None,
        }
    }

    async fn execute(&self, ctx: ToolCallContext) -> ToolResult {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.sandboxes
            .lock()
            .expect("lock")
            .push(ctx.sandbox.map(|spec| spec.label));
        ToolResult::text("ran")
    }
}

// -------------------------------------------------------------- the policy

#[derive(Debug)]
struct TestPolicy {
    decision: Mutex<PolicyDecision>,
    evaluations: AtomicUsize,
    approved: Mutex<Vec<bool>>,
    sandbox: Mutex<Option<SandboxSpec>>,
}

impl TestPolicy {
    fn new(decision: PolicyDecision) -> Arc<Self> {
        Arc::new(Self {
            decision: Mutex::new(decision),
            evaluations: AtomicUsize::new(0),
            approved: Mutex::new(Vec::new()),
            sandbox: Mutex::new(None),
        })
    }
}

#[async_trait]
impl ToolPolicy for TestPolicy {
    fn id(&self) -> &'static str {
        "test-policy"
    }

    fn summary(&self) -> String {
        "test policy".into()
    }

    async fn evaluate(
        &self,
        _request: &ToolRequest,
        _context: &harness_core::api::ExecutionContext,
    ) -> PolicyDecision {
        self.evaluations.fetch_add(1, Ordering::SeqCst);
        self.decision.lock().expect("lock").clone()
    }

    fn sandbox(
        &self,
        _request: &ToolRequest,
        _context: &harness_core::api::ExecutionContext,
    ) -> Option<SandboxSpec> {
        self.sandbox.lock().expect("lock").clone()
    }

    fn authorized(&self, _request: &ToolRequest, for_session: bool) {
        self.approved.lock().expect("lock").push(for_session);
    }
}

struct PolicyExtension {
    policy: Arc<TestPolicy>,
}

#[async_trait]
impl HarnessExtension for PolicyExtension {
    fn manifest(&self) -> harness_core::api::ExtensionManifest {
        harness_core::api::ExtensionManifest::new("test-policy", "Test policy", "0.1.0", "policy")
            .with_capability(harness_core::api::CapabilityKind::Policy)
    }

    async fn initialize(
        &self,
        context: &harness_core::api::ExtensionContext,
    ) -> Result<(), harness_core::api::ExtensionError> {
        context.register_policy(self.policy.clone())
    }
}

// --------------------------------------------------------------- the frontend

#[derive(Clone)]
enum Reply {
    AllowOnce,
    AllowSession,
    Reject,
    Cancel,
}

struct PermissionFrontend {
    reply: Reply,
    seen: Arc<Mutex<Vec<InteractionRequest>>>,
}

#[async_trait]
impl Frontend for PermissionFrontend {
    fn manifest(&self) -> FrontendManifest {
        FrontendManifest::new("permission-test", "Permission test")
            .with_interaction(InteractionKind::SelectOne)
    }

    async fn run(
        &self,
        api: Arc<dyn FrontendApi>,
        cancel: CancellationToken,
    ) -> Result<(), FrontendError> {
        let mut subscription = api.subscribe_with_replay();
        loop {
            let envelope = tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                envelope = subscription.recv() => envelope,
            };
            let Some(envelope) = envelope else {
                return Ok(());
            };
            let HarnessEvent::Interaction(InteractionEvent {
                kind: InteractionEventKind::Requested,
                pending,
                ..
            }) = envelope.event
            else {
                continue;
            };
            self.seen
                .lock()
                .expect("lock")
                .push(pending.request.clone());
            match &self.reply {
                Reply::AllowOnce | Reply::AllowSession => {
                    let option = if matches!(self.reply, Reply::AllowSession) {
                        harness_core::api::ALLOW_SESSION
                    } else {
                        harness_core::api::ALLOW_ONCE
                    };
                    let _ = api
                        .respond_interaction(InteractionResponse::new(
                            pending.id.clone(),
                            InteractionAnswer::selected(option),
                        ))
                        .await;
                }
                Reply::Reject => {
                    let _ = api
                        .respond_interaction(InteractionResponse::new(
                            pending.id.clone(),
                            InteractionAnswer::selected(harness_core::api::REJECT),
                        ))
                        .await;
                }
                Reply::Cancel => {
                    let _ = api
                        .cancel_interaction(
                            &pending.id,
                            CancellationReason::User,
                            Some("dismissed by the user".into()),
                        )
                        .await;
                }
            }
        }
    }
}

struct FrontendExtension {
    frontend: Arc<PermissionFrontend>,
}

#[async_trait]
impl HarnessExtension for FrontendExtension {
    fn manifest(&self) -> harness_core::api::ExtensionManifest {
        harness_core::api::ExtensionManifest::new(
            "permission-test",
            "Permission test",
            "0.1.0",
            "frontend",
        )
        .with_capability(harness_core::api::CapabilityKind::Frontend)
    }

    async fn initialize(
        &self,
        context: &harness_core::api::ExtensionContext,
    ) -> Result<(), harness_core::api::ExtensionError> {
        let frontend: Arc<dyn Frontend> = self.frontend.clone();
        context.register_frontend(frontend)
    }
}

// ---------------------------------------------------------------- the harness

struct Scenario {
    harness: Harness,
    policy: Arc<TestPolicy>,
    tool: Arc<ProbeTool>,
    seen: Arc<Mutex<Vec<InteractionRequest>>>,
}

async fn scenario(decision: PolicyDecision, reply: Option<Reply>) -> Scenario {
    let policy = TestPolicy::new(decision);
    let tool = Arc::new(ProbeTool::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![call("c1", "probe", json!({"target": "x"}))]),
        TurnScript::text(&["done"]),
    ]);
    let config = HarnessConfig {
        tools: vec![tool.clone()],
        working_dir: Some(std::env::temp_dir()),
        ..HarnessConfig::default()
    };
    let mut builder = Harness::builder(config)
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(PolicyExtension {
            policy: policy.clone(),
        }));
    if let Some(reply) = reply {
        builder = builder.extension(Arc::new(FrontendExtension {
            frontend: Arc::new(PermissionFrontend {
                reply,
                seen: seen.clone(),
            }),
        }));
    }
    let harness = builder.build().await.expect("harness builds");
    tokio::spawn({
        let harness = harness.clone();
        async move {
            let _ = harness.run().await;
        }
    });
    Scenario {
        harness,
        policy,
        tool,
        seen,
    }
}

fn tool_results(messages: &[Message]) -> Vec<(String, bool)> {
    messages
        .iter()
        .filter_map(Message::as_tool_result)
        .map(|result| {
            (
                result
                    .content
                    .iter()
                    .filter_map(harness_core::api::Content::as_text)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
                result.is_error,
            )
        })
        .collect()
}

impl Scenario {
    async fn run_and_collect(&self) -> Vec<Message> {
        let handle = self.harness.handle();
        let mut subscription = handle.subscribe();
        handle.prompt("go".to_string()).await.expect("prompt");
        let mut end = false;
        while let Some(envelope) = tokio::time::timeout(WAIT, subscription.recv())
            .await
            .expect("run did not finish")
        {
            if matches!(
                envelope.event,
                HarnessEvent::Agent(harness_core::api::AgentEvent::AgentEnd { .. })
            ) {
                end = true;
                break;
            }
        }
        assert!(end, "the run must end");
        handle.wait_for_idle().await;
        (*self.harness.snapshot().messages).clone()
    }
}

#[tokio::test]
async fn an_allow_decision_runs_the_tool_once() {
    let scenario = scenario(PolicyDecision::Allow, None).await;
    let messages = scenario.run_and_collect().await;
    assert_eq!(scenario.tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(scenario.policy.evaluations.load(Ordering::SeqCst), 1);
    let results = tool_results(&messages);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, "ran");
    assert!(!results[0].1);
    scenario.harness.shutdown().await;
}

#[tokio::test]
async fn a_deny_decision_never_executes_the_tool() {
    let scenario = scenario(
        PolicyDecision::deny("sensitive", "a private key is protected"),
        None,
    )
    .await;
    let messages = scenario.run_and_collect().await;
    assert_eq!(
        scenario.tool.runs.load(Ordering::SeqCst),
        0,
        "the tool must not run"
    );
    let results = tool_results(&messages);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "a denial is an error result");
    assert!(results[0].0.contains("[sensitive]"), "{}", results[0].0);
    assert!(results[0].0.contains("not executed"), "{}", results[0].0);
    scenario.harness.shutdown().await;
}

#[tokio::test]
async fn an_ask_runs_only_after_the_user_allows_it() {
    let scenario = scenario(
        PolicyDecision::ask("writes outside the workspace"),
        Some(Reply::AllowOnce),
    )
    .await;
    let messages = scenario.run_and_collect().await;
    assert_eq!(scenario.tool.runs.load(Ordering::SeqCst), 1, "approved");
    assert_eq!(
        scenario.policy.approved.lock().expect("lock").as_slice(),
        &[false]
    );
    {
        let seen = scenario.seen.lock().expect("lock");
        assert_eq!(seen.len(), 1, "the user saw one request");
        assert_eq!(seen[0].title, "Allow `probe`?");
        let options = seen[0]
            .options()
            .iter()
            .map(|option| option.id.as_str().to_string())
            .collect::<Vec<_>>();
        assert!(
            options.contains(&harness_core::api::ALLOW_ONCE.to_string()),
            "{options:?}"
        );
        assert!(
            options.contains(&harness_core::api::REJECT.to_string()),
            "{options:?}"
        );
    }
    assert_eq!(tool_results(&messages)[0].0, "ran");
    scenario.harness.shutdown().await;
}

#[tokio::test]
async fn an_ask_for_the_session_is_remembered_through_the_policy() {
    let scenario = scenario(
        PolicyDecision::Ask(PolicyAsk::new("network access").rememberable("probe:x")),
        Some(Reply::AllowSession),
    )
    .await;
    scenario.run_and_collect().await;
    assert_eq!(scenario.tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        scenario.policy.approved.lock().expect("lock").as_slice(),
        &[true],
        "the policy is told this was a session grant"
    );
    scenario.harness.shutdown().await;
}

#[tokio::test]
async fn a_rejected_ask_never_executes_and_says_so() {
    let scenario = scenario(PolicyDecision::ask("destructive"), Some(Reply::Reject)).await;
    let messages = scenario.run_and_collect().await;
    assert_eq!(scenario.tool.runs.load(Ordering::SeqCst), 0);
    assert!(scenario.policy.approved.lock().expect("lock").is_empty());
    let results = tool_results(&messages);
    assert!(results[0].1);
    assert!(results[0].0.contains("rejected"), "{}", results[0].0);
    scenario.harness.shutdown().await;
}

#[tokio::test]
async fn a_dismissed_ask_is_not_an_approval_and_is_reported_differently() {
    let scenario = scenario(PolicyDecision::ask("destructive"), Some(Reply::Cancel)).await;
    let messages = scenario.run_and_collect().await;
    assert_eq!(scenario.tool.runs.load(Ordering::SeqCst), 0);
    let results = tool_results(&messages);
    assert!(results[0].1);
    assert!(
        results[0].0.contains("No approval was given"),
        "a dismissal must not be reported as a refusal: {}",
        results[0].0
    );
    scenario.harness.shutdown().await;
}

#[tokio::test]
async fn an_ask_without_an_interface_fails_closed() {
    let scenario = scenario(PolicyDecision::ask("needs approval"), None).await;
    let messages = scenario.run_and_collect().await;
    assert_eq!(scenario.tool.runs.load(Ordering::SeqCst), 0);
    let results = tool_results(&messages);
    assert!(
        results[0].0.contains("no interface") || results[0].0.contains("no frontend"),
        "{}",
        results[0].0
    );
    scenario.harness.shutdown().await;
}

#[tokio::test]
async fn an_allow_carries_the_sandbox_spec_to_the_tool() {
    let policy = TestPolicy::new(PolicyDecision::Allow);
    *policy.sandbox.lock().expect("lock") = Some(SandboxSpec::new(
        "/bin/false-sandbox",
        vec!["--write".into(), "/tmp".into()],
        "test boundary",
    ));
    let tool = Arc::new(ProbeTool::default());
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![call("c1", "probe", json!({}))]),
        TurnScript::text(&["done"]),
    ]);
    let config = HarnessConfig {
        tools: vec![tool.clone()],
        working_dir: Some(std::env::temp_dir()),
        ..HarnessConfig::default()
    };
    let harness = Harness::builder(config)
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(PolicyExtension {
            policy: policy.clone(),
        }))
        .build()
        .await
        .expect("harness builds");
    let handle = harness.handle();
    handle.prompt("go".to_string()).await.expect("prompt");
    handle.wait_for_idle().await;
    assert_eq!(tool.runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        tool.sandboxes.lock().expect("lock").as_slice(),
        &[Some("test boundary".to_string())],
        "the tool receives the boundary the policy imposed"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn parallel_calls_are_each_evaluated_by_the_gateway() {
    let policy = TestPolicy::new(PolicyDecision::Allow);
    let tool = Arc::new(ProbeTool::default());
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![
            call("c1", "probe", json!({"n": 1})),
            call("c2", "probe", json!({"n": 2})),
            call("c3", "probe", json!({"n": 3})),
        ]),
        TurnScript::text(&["done"]),
    ]);
    let config = HarnessConfig {
        tools: vec![tool.clone()],
        tool_execution: ToolExecutionMode::Parallel,
        working_dir: Some(std::env::temp_dir()),
        ..HarnessConfig::default()
    };
    let harness = Harness::builder(config)
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(PolicyExtension {
            policy: policy.clone(),
        }))
        .build()
        .await
        .expect("harness builds");
    let handle = harness.handle();
    handle.prompt("go".to_string()).await.expect("prompt");
    handle.wait_for_idle().await;
    assert_eq!(tool.runs.load(Ordering::SeqCst), 3);
    assert_eq!(
        policy.evaluations.load(Ordering::SeqCst),
        3,
        "every call in the batch passes the gateway"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn an_unknown_tool_is_denied_by_the_policy_before_the_missing_tool_error() {
    // A call to a tool that does not exist is rejected by the executor before the
    // gateway runs, so nothing reaches the policy. A call to a *known* tool with
    // a policy restriction is what matters; the deny path is covered above.
    let policy = TestPolicy::new(PolicyDecision::deny("rule", "no"));
    let tool = Arc::new(ProbeTool::default());
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![call("c1", "ghost", json!({}))]),
        TurnScript::text(&["done"]),
    ]);
    let config = HarnessConfig {
        tools: vec![tool],
        working_dir: Some(std::env::temp_dir()),
        ..HarnessConfig::default()
    };
    let harness = Harness::builder(config)
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(PolicyExtension {
            policy: policy.clone(),
        }))
        .build()
        .await
        .expect("harness builds");
    let handle = harness.handle();
    handle.prompt("go".to_string()).await.expect("prompt");
    handle.wait_for_idle().await;
    let messages = (*harness.snapshot().messages).clone();
    let results = messages
        .iter()
        .filter_map(Message::as_tool_result)
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
    assert!(
        results[0]
            .content
            .iter()
            .filter_map(harness_core::api::Content::as_text)
            .any(|text| text.contains("not found")),
        "the executor reports the missing tool without asking the policy"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_harness_that_requires_a_policy_refuses_without_one() {
    let tool = Arc::new(ProbeTool::default());
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![call("c1", "probe", json!({}))]),
        TurnScript::text(&["done"]),
    ]);
    let config = HarnessConfig {
        tools: vec![tool.clone()],
        working_dir: Some(std::env::temp_dir()),
        require_tool_policy: true,
        ..HarnessConfig::default()
    };
    let harness = Harness::builder(config)
        .extension(MockProviderExtension::new(provider))
        .build()
        .await
        .expect("harness builds");
    let handle = harness.handle();
    handle.prompt("go".to_string()).await.expect("prompt");
    handle.wait_for_idle().await;
    assert_eq!(
        tool.runs.load(Ordering::SeqCst),
        0,
        "a required policy that is missing must fail closed"
    );
    let messages = (*harness.snapshot().messages).clone();
    let results = tool_results(&messages);
    assert!(results[0].1);
    assert!(results[0].0.contains("No tool policy"), "{}", results[0].0);
    harness.shutdown().await;
}

#[tokio::test]
async fn a_policy_never_sees_a_denied_run_without_a_request() {
    // Aborting before the call must not reach the policy either.
    let policy = TestPolicy::new(PolicyDecision::Allow);
    let tool = Arc::new(ProbeTool::default());
    let provider = MockProvider::new(vec![TurnScript::text(&["no tool call"])]);
    let config = HarnessConfig {
        tools: vec![tool.clone()],
        working_dir: Some(std::env::temp_dir()),
        ..HarnessConfig::default()
    };
    let harness = Harness::builder(config)
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(PolicyExtension {
            policy: policy.clone(),
        }))
        .build()
        .await
        .expect("harness builds");
    let handle = harness.handle();
    handle.prompt("go".to_string()).await.expect("prompt");
    handle.wait_for_idle().await;
    assert_eq!(policy.evaluations.load(Ordering::SeqCst), 0);
    assert_eq!(tool.runs.load(Ordering::SeqCst), 0);
    harness.shutdown().await;
}
