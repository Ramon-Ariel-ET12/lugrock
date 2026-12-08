//! Failure paths that must not corrupt state or wedge the runtime.
//!
//! Each of these is a path where the runtime keeps going after something went
//! wrong: a session file that cannot be written, a transcript that cannot be read,
//! a hook that panics, and a frontend whose `run` returns an error. The assertion
//! in every case is that the failure is reported and the session stays usable.

mod support;

use std::path::PathBuf;
use std::sync::Arc;

use harness_core::HarnessConfig;
use harness_core::api::{
    AgentStatus, BeforeToolCallContext, BeforeToolCallHook, BeforeToolCallResult, Content,
    FrontendApi, HarnessEvent, Message, RunEndReason,
};
use harness_core::sessions::store::SessionStore;
use support::{TurnScript, start};

fn temp_root(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "harness-failure-{label}-{}-{}",
        std::process::id(),
        harness_core::api::now_millis()
    ));
    std::fs::create_dir_all(&path).expect("temp root");
    path
}

/// A session directory that cannot be written to must not fail the run: the
/// answer is still produced, the transcript is still in memory, and the failure is
/// a warning rather than an aborted turn.
#[tokio::test]
async fn a_failed_session_write_does_not_fail_the_run() {
    let root = temp_root("readonly");
    // A *file* where the session directory should be: every write fails, and no
    // permission trickery is needed to make it so.
    let blocked = root.join("sessions");
    std::fs::write(&blocked, "not a directory").expect("write the blocker");

    let harness = start(vec![TurnScript::text(&["the answer"])], {
        let blocked = blocked.clone();
        move |config: &mut HarnessConfig| {
            config.session_dir = Some(blocked.clone());
            config.session_id = Some("blocked".into());
            config.compaction.enabled = false;
        }
    })
    .await;

    let events = harness.prompt("a question").await;
    let events = {
        let _ = events;
        harness.finish().await
    };
    assert!(
        events
            .iter()
            .filter_map(HarnessEvent::as_agent)
            .any(|event| matches!(
                event,
                harness_core::api::AgentEvent::AgentEnd {
                    reason: RunEndReason::Completed,
                    ..
                }
            )),
        "the run completed despite the unwritable session directory"
    );
    let messages = &harness.harness.snapshot().messages;
    assert!(
        messages.iter().any(|message| matches!(
            message,
            Message::Assistant(assistant)
                if assistant.text_content().contains("the answer")
        )),
        "the answer is in the transcript"
    );
    let status = harness.harness.snapshot().status;
    assert_ne!(status, AgentStatus::Streaming, "the run was released");

    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

/// Resuming a session whose transcript cannot be parsed is refused, and the
/// current session is left exactly as it was.
#[tokio::test]
async fn a_corrupt_transcript_is_refused_without_switching() {
    let root = temp_root("corrupt");
    let store = SessionStore::new(&root);
    // A valid session first, so the store has a row to select.
    let mut file = store.create("broken", root.clone()).expect("create");
    file.messages
        .push(Message::User(harness_core::api::UserMessage::text(
            "hello", 0,
        )));
    store.save(&file).expect("save");
    std::fs::write(store.dir("broken").join("session.json"), "{ not json")
        .expect("corrupt the transcript");

    let here = root.join("here");
    std::fs::create_dir_all(&here).expect("here");
    let harness = start(Vec::new(), {
        let root = root.clone();
        let here = here.clone();
        move |config: &mut HarnessConfig| {
            config.session_dir = Some(root.clone());
            config.session_id = Some("here".into());
            config.working_dir = Some(here.clone());
            config.compaction.enabled = false;
        }
    })
    .await;
    let before = harness.handle.session_id();
    let messages_before = harness.harness.snapshot().messages.len();

    let error = harness
        .handle
        .resume_session("broken")
        .await
        .expect_err("a corrupt transcript is refused");
    assert!(
        error.to_string().contains("session") || error.to_string().contains("JSON"),
        "the error names the problem: {error}"
    );
    assert_eq!(
        harness.handle.session_id(),
        before,
        "the current session is untouched"
    );
    assert_eq!(
        harness.harness.snapshot().messages.len(),
        messages_before,
        "the transcript is untouched"
    );

    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

/// A hook that panics must become an error result for that tool call, not a dead
/// runtime: the tool never runs, and the next prompt still works.
struct PanickingHook;

#[async_trait::async_trait]
impl BeforeToolCallHook for PanickingHook {
    async fn before_tool_call(
        &self,
        _context: &BeforeToolCallContext,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Option<BeforeToolCallResult> {
        panic!("the hook panicked on purpose");
    }
}

#[tokio::test]
async fn a_panicking_hook_does_not_kill_the_run() {
    use support::{TestTool, TurnScript, simple_call};

    let tool = TestTool::text("echo", "should not run");
    let harness = start(
        vec![
            TurnScript::tools(vec![simple_call("call-1", "echo")]),
            TurnScript::text(&["recovered"]),
        ],
        {
            let tool: Arc<dyn harness_core::api::Tool> = tool.clone();
            move |config: &mut HarnessConfig| {
                config.tools.push(tool.clone());
                config.hooks.before_tool_call = Some(Arc::new(PanickingHook));
                config.compaction.enabled = false;
            }
        },
    )
    .await;

    harness.prompt("use the tool").await;
    harness.finish().await;
    assert_ne!(
        harness.harness.snapshot().status,
        AgentStatus::Streaming,
        "the run was released after the hook panicked"
    );
    // The tool result reports the failure rather than the tool's output.
    let messages = &harness.harness.snapshot().messages;
    let failed =
        messages.iter().any(|message| match message {
            Message::ToolResult(result) => result.is_error
                && result.content.iter().any(
                    |content| matches!(content, Content::Text(text) if text.text.contains("panic")),
                ),
            _ => false,
        });
    assert!(
        failed || harness.harness.snapshot().error_message.is_some(),
        "the panic is reported: {:?}",
        harness.harness.snapshot().error_message
    );

    harness.prompt("try again").await;
    harness.finish().await;
    assert!(
        harness
            .harness
            .snapshot()
            .messages
            .iter()
            .any(|message| matches!(
                message,
                Message::Assistant(assistant) if assistant.text_content().contains("recovered")
            )),
        "the session still works after the panic"
    );

    harness.harness.shutdown().await;
}

/// A policy that panics must deny the call, and the tool must not run.
#[derive(Debug)]
struct PanickingPolicy;

/// An extension whose only job is to register the panicking policy.
struct PanickingPolicyExtension;

#[async_trait::async_trait]
impl harness_core::api::HarnessExtension for PanickingPolicyExtension {
    fn manifest(&self) -> harness_core::api::ExtensionManifest {
        harness_core::api::ExtensionManifest::new(
            "panicking-policy",
            "Panicking policy",
            "0.1.0",
            "policy",
        )
        .with_capability(harness_core::api::CapabilityKind::Policy)
    }

    async fn initialize(
        &self,
        context: &harness_core::api::ExtensionContext,
    ) -> Result<(), harness_core::api::ExtensionError> {
        context.register_policy(Arc::new(PanickingPolicy))
    }
}

#[async_trait::async_trait]
impl harness_core::api::ToolPolicy for PanickingPolicy {
    fn id(&self) -> &'static str {
        "panicking"
    }

    async fn evaluate(
        &self,
        _request: &harness_core::api::ToolRequest,
        _context: &harness_core::api::ExecutionContext,
    ) -> harness_core::api::PolicyDecision {
        panic!("the policy panicked on purpose");
    }
}

#[tokio::test]
async fn a_panicking_policy_denies_the_call() {
    use support::{TestTool, TurnScript, simple_call};

    let tool = TestTool::text("echo", "the tool must not run");
    let provider = support::MockProvider::new(vec![
        TurnScript::tools(vec![simple_call("call-1", "echo")]),
        TurnScript::text(&["recovered"]),
    ]);
    let mut config = HarnessConfig::default();
    config.tools.push(tool.clone());
    config.compaction.enabled = false;
    let provider_extension: Arc<dyn harness_core::api::HarnessExtension> =
        support::MockProviderExtension::new(provider.clone());
    let harness = harness_core::Harness::builder(config)
        .extension(provider_extension)
        .extension(Arc::new(PanickingPolicyExtension))
        .build()
        .await
        .expect("builds");
    let log = support::EventLog::spawn(harness.subscribe());
    let handle = harness.handle();
    let harness = support::TestHarness {
        harness,
        handle,
        provider: provider.clone(),
        log,
    };

    harness.prompt("use the tool").await;
    harness.finish().await;
    let messages = &harness.harness.snapshot().messages;
    let ran = messages.iter().any(|message| match message {
        Message::ToolResult(result) => result.content.iter().any(
            |content| matches!(content, Content::Text(text) if text.text.contains("must not run")),
        ),
        _ => false,
    });
    assert!(!ran, "a panicking policy must not let the tool run");
    let denied = messages.iter().any(|message| {
        match message {
        Message::ToolResult(result) => {
            result.is_error
                && result.content.iter().any(|content| {
                    matches!(content, Content::Text(text) if text.text.contains("policy panicked"))
                })
        }
        _ => false,
    }
    });
    assert!(denied, "the refusal names the panic: {messages:?}");

    harness.harness.shutdown().await;
}
