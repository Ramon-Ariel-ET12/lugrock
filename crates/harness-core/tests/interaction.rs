//! The interaction contract through the public API only: routing to frontends,
//! answer validation, correlation, concurrency, session isolation, lifecycle
//! cancellation, and the permission seam a guardrail would use.
//!
//! Nothing here uses the terminal interface: the frontends are plain
//! implementations of `Frontend` that consume `FrontendApi`. That is the point
//! of the test file — a web or GUI frontend would be written the same way.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use harness_core::api::{
    BeforeToolCallContext, BeforeToolCallHook, BeforeToolCallResult, CancellationReason, Frontend,
    FrontendApi, FrontendError, FrontendManifest, HarnessError, HarnessEvent, HarnessExtension,
    InteractionAnswer, InteractionError, InteractionEvent, InteractionEventKind, InteractionHost,
    InteractionKind, InteractionOption, InteractionOrigin, InteractionOutcome, InteractionRequest,
    InteractionResponse, Message, NotesSpec, OptionId, PendingInteraction, SelectSpec, TextSpec,
    Tool, ToolCallContext, ToolResult,
};
use harness_core::{AgentHandle, Harness, HarnessBuilder, HarnessConfig};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use support::{MockProvider, MockProviderExtension, TestTool, TurnScript, call};

const WAIT: Duration = Duration::from_secs(5);

// --------------------------------------------------------------- frontends

type AnswerScript = Arc<dyn Fn(&PendingInteraction) -> Option<InteractionAnswer> + Send + Sync>;

/// A frontend that answers through a script and records what it saw.
///
/// It knows nothing about terminals: it subscribes, looks at the request, and
/// submits a structured answer. A web frontend would do the same after a click.
struct ScriptedFrontend {
    id: &'static str,
    kinds: Vec<InteractionKind>,
    answer: Option<AnswerScript>,
    /// Every request the frontend was shown.
    seen: Arc<Mutex<Vec<PendingInteraction>>>,
    /// Every resolution it was told about.
    resolved: Arc<Mutex<Vec<(String, InteractionOutcome)>>>,
    /// Return from `run` after the first request, to simulate a frontend that
    /// goes away.
    exit_after_first: bool,
}

#[async_trait]
impl Frontend for ScriptedFrontend {
    fn manifest(&self) -> FrontendManifest {
        FrontendManifest {
            id: self.id.to_string(),
            name: self.id.to_string(),
            interactions: self.kinds.clone(),
        }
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
                kind,
                pending,
                outcome,
            }) = envelope.event
            else {
                continue;
            };
            match kind {
                InteractionEventKind::Requested => {
                    self.seen
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(pending.clone());
                    if let Some(script) = &self.answer
                        && let Some(answer) = script(&pending)
                    {
                        let response = InteractionResponse::new(pending.id.clone(), answer);
                        // A rejected answer is the test's problem, not the
                        // frontend's: record it and keep going.
                        let _ = api.respond_interaction(response).await;
                    }
                    if self.exit_after_first {
                        return Ok(());
                    }
                }
                InteractionEventKind::Resolved => {
                    if let Some(outcome) = outcome {
                        self.resolved
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((pending.id.to_string(), outcome));
                    }
                }
            }
        }
    }
}

/// Registers one scripted frontend.
struct FrontendExtension {
    frontend: Arc<ScriptedFrontend>,
}

#[async_trait]
impl HarnessExtension for FrontendExtension {
    fn manifest(&self) -> harness_core::api::ExtensionManifest {
        harness_core::api::ExtensionManifest::new(
            format!("{}-extension", self.frontend.id),
            self.frontend.id,
            "0.1.0",
            "scripted test frontend",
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

/// A frontend that declares capabilities but never answers on its own, so the
/// test can drive `respond_interaction` directly.
fn silent_frontend(id: &'static str, kinds: Vec<InteractionKind>) -> Arc<ScriptedFrontend> {
    Arc::new(ScriptedFrontend {
        id,
        kinds,
        answer: None,
        seen: Arc::new(Mutex::new(Vec::new())),
        resolved: Arc::new(Mutex::new(Vec::new())),
        exit_after_first: false,
    })
}

/// A frontend that answers every request with the same script.
fn answering_frontend(
    id: &'static str,
    answer: &InteractionAnswer,
) -> (Arc<ScriptedFrontend>, Arc<Mutex<Vec<PendingInteraction>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let given = answer.clone();
    let frontend = Arc::new(ScriptedFrontend {
        id,
        kinds: InteractionKind::all().to_vec(),
        answer: Some(Arc::new(move |_| Some(given.clone()))),
        seen: seen.clone(),
        resolved: Arc::new(Mutex::new(Vec::new())),
        exit_after_first: false,
    });
    (frontend, seen)
}

// ----------------------------------------------------------------- helpers

async fn build(
    frontends: Vec<Arc<ScriptedFrontend>>,
    scripts: Vec<TurnScript>,
    configure: impl FnOnce(&mut HarnessConfig),
) -> Harness {
    let provider = MockProvider::new(scripts);
    let mut config = HarnessConfig {
        system_prompt: "You are a test harness.".to_string(),
        ..HarnessConfig::default()
    };
    configure(&mut config);
    let mut builder: HarnessBuilder =
        Harness::builder(config).extension(MockProviderExtension::new(provider));
    for frontend in frontends {
        builder = builder.extension(Arc::new(FrontendExtension { frontend }));
    }
    let harness = builder.build().await.expect("the harness builds");
    // A frontend answers through the event bus, so it has to be running; the
    // harness stops it when the test shuts down.
    tokio::spawn({
        let harness = harness.clone();
        async move {
            let _ = harness.run().await;
        }
    });
    harness
}

fn origin() -> InteractionOrigin {
    InteractionOrigin::new("test")
}

fn select_one() -> InteractionRequest {
    InteractionRequest::select_one(
        origin(),
        "pick one",
        SelectSpec::one(vec![
            InteractionOption::new("a", "Alpha"),
            InteractionOption::new("b", "Beta"),
        ]),
    )
}

fn text_request() -> InteractionRequest {
    InteractionRequest::text(origin(), "type something", TextSpec::new("value"))
}

fn spawn_request(
    handle: &AgentHandle,
    request: InteractionRequest,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<Result<InteractionOutcome, HarnessError>> {
    let handle = handle.clone();
    tokio::spawn(async move { handle.request_interaction(request, cancel).await })
}

/// Waits until `count` requests are pending.
async fn wait_for_pending(handle: &AgentHandle, count: usize) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if handle.pending_interactions().len() == count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {count} pending request(s), saw {}",
            handle.pending_interactions().len()
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn outcome_of(
    handle: tokio::task::JoinHandle<Result<InteractionOutcome, HarnessError>>,
) -> InteractionOutcome {
    tokio::time::timeout(WAIT, handle)
        .await
        .expect("the requester finished in time")
        .expect("the requester task did not panic")
        .expect("the request resolved")
}

#[allow(dead_code)]
fn pending_id(handle: &AgentHandle, index: usize) -> String {
    handle.pending_interactions()[index].id.to_string()
}

// ------------------------------------------------------------------- tests

#[tokio::test]
async fn a_request_reaches_a_frontend_and_the_answer_reaches_the_requester() {
    let (frontend, seen) = answering_frontend("web", &InteractionAnswer::selected("b"));
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();

    let requester = spawn_request(&handle, select_one(), CancellationToken::new());
    let outcome = outcome_of(requester).await;

    assert_eq!(outcome.selected().map(OptionId::as_str), Some("b"));
    assert!(outcome.is_answered());
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the frontend saw the request"
    );
    assert!(
        handle.pending_interactions().is_empty(),
        "an answered request is no longer pending"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn an_answered_request_notifies_every_frontend() {
    // Two independent frontends implement the same contract. The first one to
    // answer resolves the request; both are told, so neither leaves a stale
    // dialog on screen.
    let (first, _) = answering_frontend("first", &InteractionAnswer::selected("a"));
    let second = silent_frontend("second", InteractionKind::all().to_vec());
    let resolved = second.resolved.clone();
    let harness = build(vec![first, second], Vec::new(), |_| {}).await;
    let handle = harness.handle();

    let outcome = outcome_of(spawn_request(
        &handle,
        select_one(),
        CancellationToken::new(),
    ))
    .await;
    assert_eq!(outcome.selected().map(OptionId::as_str), Some("a"));

    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Some((_, outcome)) = resolved.lock().unwrap().first().cloned() {
            assert_eq!(outcome.selected().map(OptionId::as_str), Some("a"));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "no resolved event");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn an_invalid_answer_is_refused_and_the_request_stays_pending() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    let requester = spawn_request(&handle, select_one(), CancellationToken::new());
    wait_for_pending(&handle, 1).await;
    let id = handle.pending_interactions()[0].id.clone();

    let refused = handle
        .respond_interaction(InteractionResponse::new(
            id.clone(),
            InteractionAnswer::selected("ghost"),
        ))
        .await
        .expect_err("an unknown option is not an answer");
    assert!(
        matches!(
            refused,
            HarnessError::Interaction(InteractionError::InvalidAnswer { .. })
        ),
        "{refused:?}"
    );
    assert_eq!(
        handle.pending_interactions().len(),
        1,
        "a refused answer leaves the request waiting"
    );

    handle
        .respond_interaction(InteractionResponse::new(
            id,
            InteractionAnswer::selected("b"),
        ))
        .await
        .expect("the corrected answer is accepted");
    assert_eq!(
        outcome_of(requester).await.selected().map(OptionId::as_str),
        Some("b")
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_duplicate_response_is_rejected() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    let requester = spawn_request(&handle, select_one(), CancellationToken::new());
    wait_for_pending(&handle, 1).await;
    let id = handle.pending_interactions()[0].id.clone();

    handle
        .respond_interaction(InteractionResponse::new(
            id.clone(),
            InteractionAnswer::selected("a"),
        ))
        .await
        .expect("first answer");
    let second = handle
        .respond_interaction(InteractionResponse::new(
            id,
            InteractionAnswer::selected("b"),
        ))
        .await
        .expect_err("a second answer must not resolve anything");
    assert!(
        matches!(
            second,
            HarnessError::Interaction(InteractionError::AlreadyResolved { .. })
        ),
        "{second:?}"
    );
    assert_eq!(
        outcome_of(requester).await.selected().map(OptionId::as_str),
        Some("a"),
        "the first answer stands"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn an_unknown_request_id_is_rejected() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();

    let error = handle
        .respond_interaction(InteractionResponse::new(
            "int-does-not-exist",
            InteractionAnswer::selected("a"),
        ))
        .await
        .expect_err("nothing carries that id");
    assert!(
        matches!(
            error,
            HarnessError::Interaction(InteractionError::Unknown { .. })
        ),
        "{error:?}"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn multiple_pending_requests_resolve_independently_and_out_of_order() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    let first = spawn_request(&handle, select_one(), CancellationToken::new());
    let second = spawn_request(&handle, text_request(), CancellationToken::new());
    wait_for_pending(&handle, 2).await;

    let pending = handle.pending_interactions();
    let (first_id, second_id) = (pending[0].id.clone(), pending[1].id.clone());
    assert_eq!(pending[0].request.kind(), InteractionKind::SelectOne);
    assert_eq!(pending[1].request.kind(), InteractionKind::Text);

    // Answer the newer request first: correlation is by id, not by order.
    handle
        .respond_interaction(InteractionResponse::new(
            second_id,
            InteractionAnswer::text("later"),
        ))
        .await
        .expect("text answer");
    handle
        .respond_interaction(InteractionResponse::new(
            first_id,
            InteractionAnswer::selected("a"),
        ))
        .await
        .expect("selection answer");

    assert_eq!(outcome_of(second).await.text(), Some("later"));
    assert_eq!(
        outcome_of(first).await.selected().map(OptionId::as_str),
        Some("a")
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_cancellation_is_never_an_approval() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    let requester = spawn_request(&handle, select_one(), CancellationToken::new());
    wait_for_pending(&handle, 1).await;
    let id = handle.pending_interactions()[0].id.clone();

    handle
        .cancel_interaction(&id, CancellationReason::User, None)
        .await
        .expect("cancel");
    let outcome = outcome_of(requester).await;
    assert!(!outcome.is_answered());
    assert!(outcome.answer().is_none());
    assert_eq!(outcome.cancellation(), Some(CancellationReason::User));
    harness.shutdown().await;
}

#[tokio::test]
async fn a_mandatory_request_refuses_a_cancellation() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    let request = select_one().without_cancel();
    let _requester = spawn_request(&handle, request, CancellationToken::new());
    wait_for_pending(&handle, 1).await;
    let id = handle.pending_interactions()[0].id.clone();

    let error = handle
        .cancel_interaction(&id, CancellationReason::User, None)
        .await
        .expect_err("a mandatory request cannot be dismissed");
    assert!(
        matches!(
            error,
            HarnessError::Interaction(InteractionError::InvalidAnswer { .. })
        ),
        "{error:?}"
    );
    assert_eq!(handle.pending_interactions().len(), 1);
    harness.shutdown().await;
}

#[tokio::test]
async fn a_timeout_resolves_as_cancelled() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    // Long enough that a loaded machine cannot turn the timer into a different
    // outcome; the assertion is about *which* cancellation is reported.
    let request = select_one().with_timeout_ms(150);
    let outcome = outcome_of(spawn_request(&handle, request, CancellationToken::new())).await;
    assert_eq!(outcome.cancellation(), Some(CancellationReason::TimedOut));
    assert!(handle.pending_interactions().is_empty());
    harness.shutdown().await;
}

#[tokio::test]
async fn a_run_abort_cancels_a_pending_request() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    let cancel = CancellationToken::new();
    let requester = spawn_request(&handle, select_one(), cancel.clone());
    wait_for_pending(&handle, 1).await;

    cancel.cancel();
    let outcome = outcome_of(requester).await;
    assert_eq!(outcome.cancellation(), Some(CancellationReason::Aborted));
    assert!(handle.pending_interactions().is_empty());
    harness.shutdown().await;
}

#[tokio::test]
async fn shutdown_cancels_pending_requests_instead_of_hanging_them() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    let requester = spawn_request(&handle, select_one(), CancellationToken::new());
    wait_for_pending(&handle, 1).await;

    harness.shutdown().await;
    let outcome = outcome_of(requester).await;
    assert_eq!(
        outcome.cancellation(),
        Some(CancellationReason::ShuttingDown)
    );
}

#[tokio::test]
async fn a_frontend_that_exits_does_not_leave_a_request_hanging() {
    let frontend = Arc::new(ScriptedFrontend {
        id: "exiting",
        kinds: InteractionKind::all().to_vec(),
        answer: None,
        seen: Arc::new(Mutex::new(Vec::new())),
        resolved: Arc::new(Mutex::new(Vec::new())),
        exit_after_first: true,
    });
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    let requester = spawn_request(&handle, select_one(), CancellationToken::new());
    // `run` returns once the frontend has seen the request; after every frontend
    // is gone the harness retires what is still pending.
    harness.run().await.expect("frontends ran");
    let outcome = outcome_of(requester).await;
    assert_eq!(outcome.cancellation(), Some(CancellationReason::Closed));
    harness.shutdown().await;
}

#[tokio::test]
async fn a_request_no_frontend_can_present_fails_closed() {
    // Attached, but only declares confirmations.
    let frontend = silent_frontend("confirm-only", vec![InteractionKind::Confirm]);
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let error = harness
        .handle()
        .request_interaction(select_one(), CancellationToken::new())
        .await
        .expect_err("a select cannot be presented");
    assert!(
        matches!(
            error,
            HarnessError::Interaction(InteractionError::Unsupported { .. })
        ),
        "{error:?}"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_request_with_no_frontend_at_all_fails_closed() {
    let harness = build(Vec::new(), Vec::new(), |_| {}).await;
    let error = harness
        .handle()
        .request_interaction(select_one(), CancellationToken::new())
        .await
        .expect_err("no interface can present it");
    assert!(
        matches!(
            error,
            HarnessError::Interaction(InteractionError::NoFrontend { .. })
        ),
        "{error:?}"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_malformed_request_is_refused_before_a_frontend_sees_it() {
    let (frontend, seen) = answering_frontend("web", &InteractionAnswer::selected("a"));
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let malformed = InteractionRequest::select_one(
        origin(),
        "pick",
        SelectSpec::one(vec![InteractionOption::new("a", "A").disabled("nope")]),
    );
    let error = harness
        .handle()
        .request_interaction(malformed, CancellationToken::new())
        .await
        .expect_err("every option is disabled");
    assert!(
        matches!(
            error,
            HarnessError::Interaction(InteractionError::InvalidRequest { .. })
        ),
        "{error:?}"
    );
    assert!(seen.lock().unwrap().is_empty(), "the frontend saw nothing");
    harness.shutdown().await;
}

#[tokio::test]
async fn one_session_cannot_resolve_another_sessions_request() {
    let first = build(
        vec![silent_frontend("a", InteractionKind::all().to_vec())],
        Vec::new(),
        |_| {},
    )
    .await;
    let second = build(
        vec![silent_frontend("b", InteractionKind::all().to_vec())],
        Vec::new(),
        |_| {},
    )
    .await;
    let (a, b) = (first.handle(), second.handle());
    let requester = spawn_request(&a, select_one(), CancellationToken::new());
    wait_for_pending(&a, 1).await;
    let id = a.pending_interactions()[0].id.clone();

    let error = b
        .respond_interaction(InteractionResponse::new(
            id.clone(),
            InteractionAnswer::selected("a"),
        ))
        .await
        .expect_err("the other session never created that request");
    assert!(
        matches!(
            error,
            HarnessError::Interaction(InteractionError::Unknown { .. })
        ),
        "{error:?}"
    );

    a.respond_interaction(InteractionResponse::new(
        id,
        InteractionAnswer::selected("b"),
    ))
    .await
    .expect("the owning session answers");
    assert_eq!(
        outcome_of(requester).await.selected().map(OptionId::as_str),
        Some("b")
    );
    first.shutdown().await;
    second.shutdown().await;
}

#[tokio::test]
async fn a_frontend_that_attaches_late_can_still_present_a_pending_request() {
    let harness = build(
        vec![silent_frontend("headless", InteractionKind::all().to_vec())],
        Vec::new(),
        |_| {},
    )
    .await;
    let handle = harness.handle();
    let _requester = spawn_request(&handle, select_one(), CancellationToken::new());
    wait_for_pending(&handle, 1).await;

    // A frontend started after the request exists replays the journal and finds
    // the request waiting in the core.
    let mut late = harness.subscribe_with_replay();
    let mut seen_request = None;
    while let Some(envelope) = tokio::time::timeout(WAIT, late.recv())
        .await
        .expect("an event arrives")
    {
        if let HarnessEvent::Interaction(InteractionEvent {
            kind: InteractionEventKind::Requested,
            pending,
            ..
        }) = envelope.event
        {
            seen_request = Some(pending);
            break;
        }
    }
    let seen_request = seen_request.expect("the pending request was replayed");
    assert_eq!(seen_request.id, handle.pending_interactions()[0].id);
    assert_eq!(seen_request.request.kind(), InteractionKind::SelectOne);
    harness.shutdown().await;
}

#[tokio::test]
async fn a_request_keeps_its_origin_and_session() {
    let harness = build(
        vec![silent_frontend("headless", InteractionKind::all().to_vec())],
        Vec::new(),
        |config| config.session_id = Some("session-42".into()),
    )
    .await;
    let handle = harness.handle();
    let request = select_one().with_description("why");
    let _requester = spawn_request(&handle, request, CancellationToken::new());
    wait_for_pending(&handle, 1).await;

    let pending = &handle.pending_interactions()[0];
    assert_eq!(pending.session.as_deref(), Some("session-42"));
    assert_eq!(pending.request.origin.component, "test");
    assert_eq!(pending.request.description.as_deref(), Some("why"));
    harness.shutdown().await;
}

#[tokio::test]
async fn required_notes_are_enforced_by_the_runtime() {
    let frontend = silent_frontend("headless", InteractionKind::all().to_vec());
    let harness = build(vec![frontend], Vec::new(), |_| {}).await;
    let handle = harness.handle();
    let request = InteractionRequest::select_one(
        origin(),
        "approve",
        SelectSpec::one(vec![InteractionOption::new("yes", "Yes")])
            .with_notes(NotesSpec::new().required()),
    );
    let requester = spawn_request(&handle, request, CancellationToken::new());
    wait_for_pending(&handle, 1).await;
    let id = handle.pending_interactions()[0].id.clone();

    let error = handle
        .respond_interaction(InteractionResponse::new(
            id.clone(),
            InteractionAnswer::selected("yes"),
        ))
        .await
        .expect_err("the note is required");
    assert!(
        matches!(
            error,
            HarnessError::Interaction(InteractionError::InvalidAnswer { .. })
        ),
        "{error:?}"
    );
    handle
        .respond_interaction(InteractionResponse::new(
            id,
            InteractionAnswer::selected_with_notes("yes", "because"),
        ))
        .await
        .expect("the noted answer is accepted");
    let outcome = outcome_of(requester).await;
    match outcome.answer() {
        Some(InteractionAnswer::Selected { notes, .. }) => {
            assert_eq!(notes.as_deref(), Some("because"));
        }
        other => panic!("expected a selection, got {other:?}"),
    }
    harness.shutdown().await;
}

// ------------------------------------------------- permission-shaped flows

/// A guardrail-shaped hook: it asks, and blocks unless the answer says allow.
struct PermissionHook {
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl BeforeToolCallHook for PermissionHook {
    async fn before_tool_call(
        &self,
        context: &BeforeToolCallContext,
        cancel: CancellationToken,
    ) -> Option<BeforeToolCallResult> {
        let interactions = context.interactions.clone()?;
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(context.tool_call.name.clone());
        let request = InteractionRequest::select_one(
            InteractionOrigin::new("permission-test"),
            format!("Run {}?", context.tool_call.name),
            SelectSpec::one(vec![
                InteractionOption::new("allow", "Allow").default_selected(),
                InteractionOption::new("reject", "Reject"),
            ]),
        )
        .with_description(format!("arguments: {}", context.args))
        .with_severity(harness_core::api::InteractionSeverity::Danger)
        .without_cancel();
        let outcome = interactions
            .request_interaction(request, cancel)
            .await
            .ok()?;
        match outcome.selected().map(OptionId::as_str) {
            Some("allow") => None,
            _ => Some(BeforeToolCallResult::blocked(
                "blocked by the permission prompt",
            )),
        }
    }
}

fn tool_scripts() -> Vec<TurnScript> {
    vec![
        TurnScript::tools(vec![call("call-1", "echo", json!({"value": "hi"}))]),
        TurnScript::text(&["done"]),
    ]
}

fn tool_result_messages(harness: &Harness) -> Vec<harness_core::api::ToolResultMessage> {
    harness
        .snapshot()
        .messages
        .iter()
        .filter_map(Message::as_tool_result)
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_hook_can_deny_a_tool_call_through_an_interaction() {
    let (frontend, _) = answering_frontend("web", &InteractionAnswer::selected("reject"));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hook_seen = seen.clone();
    let harness = build(vec![frontend], tool_scripts(), move |config| {
        config.tools = vec![TestTool::text("echo", "the tool ran") as Arc<dyn Tool>];
        config.hooks.before_tool_call = Some(Arc::new(PermissionHook { seen: hook_seen }));
    })
    .await;

    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;

    let results = tool_result_messages(&harness);
    assert_eq!(results.len(), 1);
    assert!(results[0].is_error, "the call was blocked");
    let text = results[0]
        .content
        .iter()
        .filter_map(harness_core::api::Content::as_text)
        .collect::<String>();
    assert!(text.contains("blocked by the permission prompt"), "{text}");
    assert!(!text.contains("the tool ran"), "the tool never executed");
    assert_eq!(*seen.lock().unwrap(), vec!["echo".to_string()]);
    harness.shutdown().await;
}

#[tokio::test]
async fn a_hook_can_allow_a_tool_call_through_an_interaction() {
    let (frontend, seen) = answering_frontend("web", &InteractionAnswer::selected("allow"));
    let harness = build(vec![frontend], tool_scripts(), move |config| {
        config.tools = vec![TestTool::text("echo", "the tool ran") as Arc<dyn Tool>];
        config.hooks.before_tool_call = Some(Arc::new(PermissionHook {
            seen: Arc::new(Mutex::new(Vec::new())),
        }));
    })
    .await;

    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;

    let results = tool_result_messages(&harness);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
    let text = results[0]
        .content
        .iter()
        .filter_map(harness_core::api::Content::as_text)
        .collect::<String>();
    assert_eq!(text, "the tool ran");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the permission was asked once"
    );
    harness.shutdown().await;
}

/// A tool that asks the user a question mid-call.
struct AskingTool;

#[async_trait]
impl Tool for AskingTool {
    fn descriptor(&self) -> harness_core::api::ToolDescriptor {
        harness_core::api::ToolDescriptor {
            name: "ask".into(),
            label: "ask".into(),
            description: "asks the user".into(),
            parameters: json!({"type": "object"}),
            execution_mode: None,
        }
    }

    async fn execute(&self, ctx: ToolCallContext) -> ToolResult {
        let Some(interactions) = ctx.interactions.clone() else {
            return ToolResult::error("no interaction host");
        };
        let request = InteractionRequest::text(
            InteractionOrigin::new("ask-tool"),
            "What is your name?",
            TextSpec::new("name"),
        );
        match interactions
            .request_interaction(request, ctx.cancel.clone())
            .await
        {
            Ok(outcome) => ToolResult::text(format!("hello {}", outcome.text().unwrap_or("?"))),
            Err(error) => ToolResult::error(error.to_string()),
        }
    }
}

#[tokio::test]
async fn a_tool_can_ask_the_user_and_use_the_answer() {
    let (frontend, _) = answering_frontend("web", &InteractionAnswer::text("ramon"));
    let harness = build(
        vec![frontend],
        vec![
            TurnScript::tools(vec![call("call-1", "ask", json!({}))]),
            TurnScript::text(&["done"]),
        ],
        |config| config.tools = vec![Arc::new(AskingTool) as Arc<dyn Tool>],
    )
    .await;

    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;

    let results = tool_result_messages(&harness);
    assert_eq!(results.len(), 1);
    let text = results[0]
        .content
        .iter()
        .filter_map(harness_core::api::Content::as_text)
        .collect::<String>();
    assert_eq!(text, "hello ramon");
    harness.shutdown().await;
}
