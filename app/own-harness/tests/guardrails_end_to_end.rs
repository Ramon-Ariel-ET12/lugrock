//! Guardrails, end to end through the real runtime and the real `bash` tool.
//!
//! The mock provider only supplies the tool call the model would make; everything
//! after it is the shipped code: the mandatory gateway, the Guardrails policy and
//! analyzer, the `bash` tool, the interaction contract and output redaction.
//!
//! The dangerous-looking commands act on a disposable temporary directory, never
//! on `/`: if the policy ever stopped refusing them, the test would still not be
//! able to damage the machine.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use guardrails::{GuardrailsExtension, GuardrailsSettings, SearchPaths};
use harness_api::{
    ApiFormat, AssistantMessage, CancellationReason, Content, Frontend, FrontendApi, FrontendError,
    FrontendManifest, HarnessError, HarnessEvent, InteractionAnswer, InteractionEvent,
    InteractionEventKind, InteractionKind, InteractionResponse, Message, ModelId, ModelInfo,
    ModelPricing, Provider, ProviderError, ProviderEvent, ProviderMetadata, ProviderStream,
    StopReason, TextContent, ToolCall, Usage,
};
use harness_core::{Harness, HarnessBuilder, HarnessConfig};
use serde_json::json;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(20);

// ----------------------------------------------------------------- provider

#[derive(Clone)]
enum Script {
    Tool(String),
    Text(String),
}

struct MockProvider {
    scripts: Mutex<VecDeque<Script>>,
    model: ModelInfo,
}

#[async_trait]
impl Provider for MockProvider {
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            id: self.model.id.provider.clone(),
            display_name: "Mock".into(),
            version: "0.1.0".into(),
        }
    }

    async fn discover_models(
        &self,
        _cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(vec![self.model.clone()])
    }

    fn default_model(&self) -> Option<ModelId> {
        Some(self.model.id.clone())
    }

    async fn stream(
        &self,
        request: harness_api::CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let script = self
            .scripts
            .lock()
            .expect("lock")
            .pop_front()
            .unwrap_or_else(|| Script::Text("done".into()));
        let mut message = AssistantMessage::pending(
            request.model.api_format.clone(),
            request.model.id.provider.clone(),
            request.model.id.model.clone(),
            request.thinking_level,
        );
        message.usage = Usage::new(10, 5, 15);
        match script {
            Script::Text(text) => {
                message.content.push(Content::Text(TextContent::new(text)));
                message.stop_reason = StopReason::Stop;
            }
            Script::Tool(command) => {
                message.content.push(Content::ToolCall(ToolCall::new(
                    "call-1",
                    "bash",
                    json!({ "command": command }),
                )));
                message.stop_reason = StopReason::ToolUse;
            }
        }
        let message = Arc::new(message);
        let event = ProviderEvent::Done { message };
        Ok(Box::pin(futures::stream::once(async move { event })))
    }

    fn credits_capability(&self) -> harness_api::CreditsCapability {
        harness_api::CreditsCapability::Unavailable
    }
}

struct ProviderExtension {
    provider: Arc<MockProvider>,
}

#[async_trait]
impl harness_api::HarnessExtension for ProviderExtension {
    fn manifest(&self) -> harness_api::ExtensionManifest {
        harness_api::ExtensionManifest::new("mock", "Mock", "0.1.0", "scripted provider")
            .with_capability(harness_api::CapabilityKind::Provider)
    }

    async fn initialize(
        &self,
        context: &harness_api::ExtensionContext,
    ) -> Result<(), harness_api::ExtensionError> {
        context.register_provider(self.provider.clone())
    }
}

// --------------------------------------------------------------- frontend

#[derive(Clone, Copy)]
enum Reply {
    AllowOnce,
    AllowSession,
    Reject,
    Cancel,
}

struct PermissionFrontend {
    reply: Reply,
    requests: Arc<AtomicUsize>,
}

#[async_trait]
impl Frontend for PermissionFrontend {
    fn manifest(&self) -> FrontendManifest {
        FrontendManifest::new("permission", "Permission")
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
            self.requests.fetch_add(1, Ordering::SeqCst);
            match self.reply {
                Reply::AllowOnce | Reply::AllowSession => {
                    let option = if matches!(self.reply, Reply::AllowSession) {
                        harness_api::ALLOW_SESSION
                    } else {
                        harness_api::ALLOW_ONCE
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
                            InteractionAnswer::selected(harness_api::REJECT),
                        ))
                        .await;
                }
                Reply::Cancel => {
                    let _ = api
                        .cancel_interaction(
                            &pending.id,
                            CancellationReason::User,
                            Some("dismissed".into()),
                        )
                        .await;
                }
            }
        }
    }
}

struct FrontendExtension {
    reply: Reply,
    requests: Arc<AtomicUsize>,
}

#[async_trait]
impl harness_api::HarnessExtension for FrontendExtension {
    fn manifest(&self) -> harness_api::ExtensionManifest {
        harness_api::ExtensionManifest::new("permission", "Permission", "0.1.0", "frontend")
            .with_capability(harness_api::CapabilityKind::Frontend)
    }

    async fn initialize(
        &self,
        context: &harness_api::ExtensionContext,
    ) -> Result<(), harness_api::ExtensionError> {
        let frontend: Arc<dyn Frontend> = Arc::new(PermissionFrontend {
            reply: self.reply,
            requests: self.requests.clone(),
        });
        context.register_frontend(frontend)
    }
}

// --------------------------------------------------------------- a sandbox

struct Stage {
    root: PathBuf,
    workspace: PathBuf,
    config: PathBuf,
}

impl Stage {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "guardrails-e2e-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        let workspace = root.join("workspace");
        let config = root.join("config");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&config).expect("config");
        Self {
            root,
            workspace,
            config,
        }
    }

    fn outside(&self) -> PathBuf {
        self.root.join("outside")
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Rig {
    harness: Harness,
    stage: Stage,
    provider: Arc<MockProvider>,
    requests: Arc<AtomicUsize>,
}

async fn rig(
    label: &str,
    mode: Option<&str>,
    reply: Option<Reply>,
    sessions: Option<&str>,
    scripts: Vec<Script>,
) -> Result<Rig, HarnessError> {
    let stage = Stage::new(label);
    std::fs::create_dir_all(stage.outside()).expect("outside");
    let model = ModelInfo {
        id: ModelId::new("mock", "main"),
        display_name: "Mock Main".into(),
        api_format: ApiFormat::OpenAiChatCompletions,
        // Large enough that automatic compaction never fires here: these tests
        // assert the exact script/tool order, and a summarizer request would
        // consume a script.
        context_window: 262_144,
        max_output_tokens: None,
        supports_reasoning: false,
        supported_modalities: Vec::new(),
        pricing: Some(ModelPricing {
            input_per_mtok: 0.0,
            output_per_mtok: 0.0,
            cache_read_per_mtok: 0.0,
            cache_write_per_mtok: 0.0,
        }),
        cost_class: harness_api::CostClass::VerifiedFree,
        base_url: None,
    };
    let provider = Arc::new(MockProvider {
        scripts: Mutex::new(scripts.into()),
        model,
    });
    let guardrails = GuardrailsExtension::new(GuardrailsSettings {
        search: SearchPaths {
            config_dir: stage.config.clone(),
            working_dir: stage.workspace.clone(),
        },
        mode: mode.map(str::to_string),
        home: None,
    });
    let config = HarnessConfig {
        working_dir: Some(stage.workspace.clone()),
        session_id: sessions.map(str::to_string),
        require_tool_policy: true,
        hooks: harness_api::AgentHooks {
            after_tool_call: Some(guardrails.redaction_hook()),
            ..harness_api::AgentHooks::default()
        },
        ..HarnessConfig::default()
    };
    let requests = Arc::new(AtomicUsize::new(0));
    let mut builder: HarnessBuilder = Harness::builder(config)
        .extension(Arc::new(ProviderExtension {
            provider: provider.clone(),
        }))
        .extension(guardrails);
    if let Some(reply) = reply {
        builder = builder.extension(Arc::new(FrontendExtension {
            reply,
            requests: requests.clone(),
        }));
    }
    let harness = builder.build().await?;
    // Frontends answer through the event bus, so they have to be running.
    tokio::spawn({
        let harness = harness.clone();
        async move {
            let _ = harness.run().await;
        }
    });
    Ok(Rig {
        harness,
        stage,
        provider,
        requests,
    })
}

impl Rig {
    async fn run(&self) -> Vec<Message> {
        let handle = self.harness.handle();
        let mut subscription = handle.subscribe();
        handle.prompt("go".to_string()).await.expect("prompt");
        loop {
            let envelope = tokio::time::timeout(WAIT, subscription.recv())
                .await
                .expect("the run did not finish")
                .expect("the subscription is open");
            if matches!(
                envelope.event,
                HarnessEvent::Agent(harness_api::AgentEvent::AgentEnd { .. })
            ) {
                break;
            }
        }
        handle.wait_for_idle().await;
        (*self.harness.snapshot().messages).clone()
    }
}

fn tool_result(messages: &[Message]) -> (String, bool) {
    messages
        .iter()
        .filter_map(Message::as_tool_result)
        .next_back()
        .map(|result| {
            (
                result
                    .content
                    .iter()
                    .filter_map(Content::as_text)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
                result.is_error,
            )
        })
        .expect("a tool result")
}

// ------------------------------------------------------------------- tests

#[tokio::test]
async fn an_allowed_command_runs_through_the_real_bash_tool() {
    let rig = rig(
        "allow",
        None,
        None,
        None,
        vec![
            Script::Tool("echo guardrails-ran > proof.txt".into()),
            Script::Text("done".into()),
        ],
    )
    .await
    .expect("harness");
    let messages = rig.run().await;
    assert_eq!(
        std::fs::read_to_string(rig.stage.workspace.join("proof.txt")).expect("the command ran"),
        "guardrails-ran\n"
    );
    let (text, is_error) = tool_result(&messages);
    assert!(!is_error, "{text}");
    assert!(rig.provider.scripts.lock().expect("lock").is_empty());
    rig.harness.shutdown().await;
}

#[tokio::test]
async fn a_denied_command_never_executes() {
    let rig = rig(
        "deny",
        None,
        None,
        None,
        vec![
            // Deleting the workspace root is refused by the critical-delete
            // floor. If the policy failed, only the disposable stage would go.
            Script::Tool(String::new()),
            Script::Text("done".into()),
        ],
    )
    .await
    .expect("harness");
    // Replace the scripted command now that the workspace path is known.
    let command = format!("rm -rf {}", rig.stage.workspace.display());
    *rig.provider.scripts.lock().expect("lock") =
        VecDeque::from(vec![Script::Tool(command), Script::Text("done".into())]);
    let messages = rig.run().await;
    let (text, is_error) = tool_result(&messages);
    assert!(is_error, "{text}");
    assert!(text.contains("delete.critical"), "{text}");
    assert!(text.contains("not executed"), "{text}");
    assert!(rig.stage.workspace.is_dir(), "the workspace still exists");
    rig.harness.shutdown().await;
}

#[tokio::test]
async fn a_sensitive_file_is_neither_read_nor_shown() {
    let rig = rig(
        "sensitive",
        None,
        None,
        None,
        vec![Script::Tool(String::new()), Script::Text("done".into())],
    )
    .await
    .expect("harness");
    let secret = "top-secret-value-1234";
    std::fs::write(
        rig.stage.workspace.join(".env"),
        format!("TOKEN={secret}\n"),
    )
    .expect("write");
    *rig.provider.scripts.lock().expect("lock") = VecDeque::from(vec![
        Script::Tool("cat .env".into()),
        Script::Text("done".into()),
    ]);
    let messages = rig.run().await;
    let (text, is_error) = tool_result(&messages);
    assert!(is_error, "{text}");
    assert!(text.contains("sensitive"), "{text}");
    let transcript = format!("{messages:?}");
    assert!(
        !transcript.contains(secret),
        "the secret must not reach the transcript"
    );
    rig.harness.shutdown().await;
}

#[tokio::test]
async fn an_approved_outside_write_runs_and_a_rejected_one_does_not() {
    let approved = rig(
        "approved",
        None,
        Some(Reply::AllowOnce),
        None,
        vec![Script::Tool(String::new()), Script::Text("done".into())],
    )
    .await
    .expect("harness");
    let target = approved.stage.outside().join("approved.txt");
    *approved.provider.scripts.lock().expect("lock") = VecDeque::from(vec![
        Script::Tool(format!("echo yes > {}", target.display())),
        Script::Text("done".into()),
    ]);
    let messages = approved.run().await;
    let (text, is_error) = tool_result(&messages);
    assert!(!is_error, "{text}");
    assert_eq!(
        std::fs::read_to_string(&target).expect("approved write ran"),
        "yes\n"
    );
    approved.harness.shutdown().await;

    let rejected = rig(
        "rejected",
        None,
        Some(Reply::Reject),
        None,
        vec![Script::Tool(String::new()), Script::Text("done".into())],
    )
    .await
    .expect("harness");
    let target = rejected.stage.outside().join("rejected.txt");
    *rejected.provider.scripts.lock().expect("lock") = VecDeque::from(vec![
        Script::Tool(format!("echo no > {}", target.display())),
        Script::Text("done".into()),
    ]);
    let messages = rejected.run().await;
    let (text, is_error) = tool_result(&messages);
    assert!(is_error, "{text}");
    assert!(text.contains("rejected"), "{text}");
    assert!(!target.exists(), "the rejected command did not run");
    rejected.harness.shutdown().await;
}

#[tokio::test]
async fn an_allow_for_the_session_is_remembered() {
    let rig = rig(
        "session",
        None,
        Some(Reply::AllowSession),
        None,
        vec![Script::Tool(String::new()), Script::Text("done".into())],
    )
    .await
    .expect("harness");
    let target = rig.stage.outside().join("session.txt");
    let command = format!("echo once > {}", target.display());
    *rig.provider.scripts.lock().expect("lock") = VecDeque::from(vec![
        Script::Tool(command.clone()),
        Script::Text("done".into()),
        Script::Tool(command),
        Script::Text("done".into()),
    ]);
    let messages = rig.run().await;
    let (text, is_error) = tool_result(&messages);
    assert!(!is_error, "{text}");
    assert_eq!(rig.requests.load(Ordering::SeqCst), 1, "one prompt");

    let messages = rig.run().await;
    let (text, is_error) = tool_result(&messages);
    assert!(!is_error, "{text}");
    assert_eq!(
        rig.requests.load(Ordering::SeqCst),
        1,
        "the session grant means the second identical command is not asked about"
    );
    rig.harness.shutdown().await;
}

#[tokio::test]
async fn a_dismissed_prompt_is_refused_and_not_reported_as_a_rejection() {
    let rig = rig(
        "dismissed",
        None,
        Some(Reply::Cancel),
        None,
        vec![Script::Tool(String::new()), Script::Text("done".into())],
    )
    .await
    .expect("harness");
    let target = rig.stage.outside().join("cancelled.txt");
    *rig.provider.scripts.lock().expect("lock") = VecDeque::from(vec![
        Script::Tool(format!("echo x > {}", target.display())),
        Script::Text("done".into()),
    ]);
    let messages = rig.run().await;
    let (text, is_error) = tool_result(&messages);
    assert!(is_error, "{text}");
    assert!(text.contains("No approval was given"), "{text}");
    assert!(!target.exists());
    rig.harness.shutdown().await;
}

#[tokio::test]
async fn plan_mode_refuses_the_workspace_but_allows_inspection() {
    let rig = rig(
        "plan",
        Some("plan"),
        None,
        None,
        vec![Script::Tool(String::new()), Script::Text("done".into())],
    )
    .await
    .expect("harness");
    *rig.provider.scripts.lock().expect("lock") = VecDeque::from(vec![
        Script::Tool("touch plan-write.txt".into()),
        Script::Text("done".into()),
    ]);
    let messages = rig.run().await;
    let (text, is_error) = tool_result(&messages);
    assert!(is_error, "{text}");
    assert!(text.contains("write.workspace"), "{text}");
    assert!(!rig.stage.workspace.join("plan-write.txt").exists());

    *rig.provider.scripts.lock().expect("lock") = VecDeque::from(vec![
        Script::Tool("cat Cargo.toml".into()),
        Script::Text("done".into()),
    ]);
    // The file does not exist; the read is still allowed, the tool reports ENOENT.
    let messages = rig.run().await;
    let (text, _) = tool_result(&messages);
    assert!(!text.contains("write.workspace"), "{text}");
    assert!(!text.contains("sensitive"), "{text}");
    rig.harness.shutdown().await;
}

#[tokio::test]
async fn a_secret_in_the_output_is_redacted_before_the_model_sees_it() {
    let rig = rig(
        "redact",
        None,
        None,
        None,
        vec![
            Script::Tool("printf 'key AKIAIOSFODNN7EXAMPLE\\n'".into()),
            Script::Text("done".into()),
        ],
    )
    .await
    .expect("harness");
    let messages = rig.run().await;
    let (text, _) = tool_result(&messages);
    assert!(!text.contains("AKIAIOSFODNN7EXAMPLE"), "{text}");
    assert!(text.contains("[redacted: token]"), "{text}");
    assert!(text.contains("redacted from this output"), "{text}");
    rig.harness.shutdown().await;
}

#[tokio::test]
async fn two_sessions_with_the_same_id_never_share_temp_files() {
    let first = rig("iso-a", None, None, Some("shared-session"), Vec::new())
        .await
        .expect("harness");
    let second = rig("iso-b", None, None, Some("shared-session"), Vec::new())
        .await
        .expect("harness");
    let a = first.harness.workspace_path().to_path_buf();
    let b = second.harness.workspace_path().to_path_buf();
    assert_ne!(a, b, "two live sessions never share a scratch directory");
    std::fs::write(a.join("only-a"), "x").expect("write");
    assert!(!b.join("only-a").exists());
    first.harness.shutdown().await;
    drop(first);
    assert!(b.is_dir(), "dropping one session leaves the peer alone");
    second.harness.shutdown().await;
}

#[tokio::test]
async fn the_guardrails_command_is_registered() {
    let rig = rig("command", None, None, None, Vec::new())
        .await
        .expect("harness");
    let names = rig
        .harness
        .handle()
        .commands()
        .into_iter()
        .map(|command| command.name)
        .collect::<Vec<_>>();
    assert!(names.contains(&"guardrails".to_string()), "{names:?}");
    let outcome = rig
        .harness
        .handle()
        .run_command("guardrails", "")
        .await
        .expect("the command runs");
    let text = outcome.notices.join("\n");
    assert!(text.contains("mode auto"), "{text}");
    assert!(text.contains("sandbox:"), "{text}");
    rig.harness.shutdown().await;
}
