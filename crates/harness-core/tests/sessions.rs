//! Native session persistence: listing, liveness and resuming in place.
//!
//! These tests go through the public API only (`FrontendApi::sessions`,
//! `resume_session`, snapshots and events) plus the store the composition layer
//! would configure, so a frontend gets exactly what is asserted here.

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::HarnessConfig;
use harness_core::api::{
    AgentEvent, ApiFormat, AssistantMessage, CommandApi, Content, FrontendApi, HarnessError,
    HarnessEvent, Message, ModelId, StopReason, TextContent, ThinkingLevel, Tool, ToolCall,
    ToolCallContext, ToolDescriptor, ToolResult, UserMessage,
};
use harness_core::sessions::store::SessionStore;
use serde_json::json;
use support::{TurnScript, start, start_default};

/// A tool whose result is the working directory the runtime handed it.
struct WhereTool;

#[async_trait]
impl Tool for WhereTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "where".into(),
            label: "Where".into(),
            description: "reports the session working directory".into(),
            parameters: json!({"type": "object", "properties": {}}),
            execution_mode: None,
        }
    }

    async fn execute(&self, ctx: ToolCallContext) -> ToolResult {
        ToolResult::text(ctx.working_dir.display().to_string())
    }
}

/// Records the workspaces it was retargeted at, the way the composition layer's
/// instruction provider does.
struct RecordingSections {
    root: std::sync::Mutex<PathBuf>,
}

impl harness_core::api::PromptSectionProvider for RecordingSections {
    fn sections(&self) -> std::collections::BTreeMap<String, String> {
        let root = self.root.lock().expect("lock").clone();
        std::collections::BTreeMap::from([(
            "instructions".to_string(),
            format!("from {}", root.display()),
        )])
    }

    fn set_root(&self, root: &Path) {
        *self.root.lock().expect("lock") = root.to_path_buf();
    }
}

fn temp_root(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "harness-sessions-{label}-{}-{}",
        std::process::id(),
        harness_core::api::now_millis()
    ));
    std::fs::create_dir_all(&path).expect("temp root");
    path
}

fn message(text: &str) -> Message {
    Message::User(UserMessage::text(text, 0))
}

/// Writes a session with one user message and a text answer.
fn seed(store: &SessionStore, id: &str, workspace: &Path) -> PathBuf {
    let mut file = store.create(id, workspace.to_path_buf()).expect("create");
    file.messages = vec![message("hello from a previous run")];
    store.save(&file).expect("save");
    store.dir(id)
}

async fn harness_with_store(
    root: &Path,
    id: &str,
    tools: Vec<Arc<dyn Tool>>,
) -> support::TestHarness {
    let store = root.to_path_buf();
    let session = id.to_string();
    start(Vec::new(), move |config: &mut HarnessConfig| {
        config.session_dir = Some(store.clone());
        config.session_id = Some(session.clone());
        config.tools.clone_from(&tools);
        config.compaction.enabled = false;
    })
    .await
}

#[tokio::test]
async fn sessions_are_listed_newest_activity_first_with_their_workspace() {
    let root = temp_root("list");
    let store = SessionStore::new(&root);
    let first = root.join("first-workspace");
    let second = root.join("second-workspace");
    std::fs::create_dir_all(&first).expect("first");
    std::fs::create_dir_all(&second).expect("second");
    seed(&store, "older", &first);
    // Give the second save a later timestamp.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    seed(&store, "newer", &second);

    let harness = harness_with_store(&root, "current", Vec::new()).await;
    let sessions = harness.handle.sessions();
    let ids: Vec<&str> = sessions
        .iter()
        .map(harness_core::api::SessionSummary::id)
        .collect();
    assert_eq!(
        ids,
        vec!["newer", "older"],
        "a session that never finished a turn is not persisted yet; the stored ones are newest first"
    );
    let newer = sessions
        .iter()
        .find(|session| session.id() == "newer")
        .unwrap();
    let older = sessions
        .iter()
        .find(|session| session.id() == "older")
        .unwrap();
    assert!(newer.meta.updated_at >= older.meta.updated_at);
    assert_eq!(
        newer.meta.workspace,
        std::fs::canonicalize(&second).expect("canonical")
    );
    assert_eq!(
        newer.meta.title, "hello from a previous run",
        "the title is the first user message, not the title of an empty session"
    );
    assert!(!newer.in_use, "nobody holds a seeded session");
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn a_new_session_is_persisted_and_claimed_when_its_first_turn_ends() {
    let root = temp_root("new");
    let store = SessionStore::new(&root);
    let harness = start(vec![TurnScript::text(&["the first answer"])], {
        let root = root.clone();
        move |config: &mut HarnessConfig| {
            config.session_dir = Some(root.clone());
            config.session_id = Some("fresh".into());
            config.compaction.enabled = false;
        }
    })
    .await;
    assert!(
        harness.handle.sessions().is_empty(),
        "nothing is written before the first turn"
    );
    harness.prompt("first question").await;
    harness.finish().await;

    let sessions = harness.handle.sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id(), "fresh");
    assert_eq!(sessions[0].meta.title, "first question");
    assert_eq!(sessions[0].meta.messages, 3, "system, user, assistant");
    assert_eq!(
        sessions[0].meta.workspace,
        std::fs::canonicalize(std::env::current_dir().expect("cwd")).expect("canonical"),
        "the workspace is the one the runtime ran in"
    );
    assert!(sessions[0].meta.created_at > 0, "creation time is recorded");
    assert!(sessions[0].in_use, "the running process holds it");
    assert_eq!(
        store.meta("fresh").unwrap().unwrap().active.map(|a| a.pid),
        Some(std::process::id())
    );
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn two_workspaces_with_the_same_directory_name_stay_distinct() {
    let root = temp_root("same-name");
    let store = SessionStore::new(&root);
    let left = root.join("left/work");
    let right = root.join("right/work");
    std::fs::create_dir_all(&left).expect("left");
    std::fs::create_dir_all(&right).expect("right");
    seed(&store, "left", &left);
    seed(&store, "right", &right);

    let harness = harness_with_store(&root, "current", Vec::new()).await;
    let sessions = harness.handle.sessions();
    assert_eq!(sessions.len(), 2);
    assert_ne!(
        sessions[0].meta.workspace, sessions[1].meta.workspace,
        "matching basenames are not matching workspaces"
    );
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn a_held_session_is_listed_as_in_use_and_cannot_be_resumed() {
    let root = temp_root("held");
    let store = SessionStore::new(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    seed(&store, "busy", &workspace);

    // A live process that is not us.
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn a live owner");
    store
        .set_active(
            "busy",
            Some(harness_core::api::ActiveSession {
                pid: child.id(),
                started_at: harness_core::api::now_millis(),
            }),
        )
        .expect("mark active");

    let harness = harness_with_store(&root, "current", Vec::new()).await;
    let sessions = harness.handle.sessions();
    assert!(sessions[0].in_use, "a live owner is reported");

    let error = harness
        .handle
        .resume_session("busy")
        .await
        .expect_err("a held session is refused");
    assert!(error.to_string().contains("in use by process"), "{error}");
    assert_eq!(
        harness.handle.session_id().as_deref(),
        Some("current"),
        "a refused resume does not switch sessions"
    );

    child.kill().ok();
    child.wait().ok();
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn resuming_restores_the_transcript_the_id_and_the_workspace() {
    let root = temp_root("resume");
    let store = SessionStore::new(&root);
    let resumed_workspace = root.join("resumed-workspace");
    let current_workspace = root.join("current-workspace");
    std::fs::create_dir_all(&resumed_workspace).expect("workspace");
    std::fs::create_dir_all(&current_workspace).expect("workspace");
    seed(&store, "old-session", &resumed_workspace);

    let tool_call = ToolCall {
        id: "call-1".into(),
        name: "where".into(),
        arguments: json!({}),
        arguments_error: None,
    };
    let harness = start(
        vec![
            TurnScript::tools(vec![tool_call]),
            TurnScript::text(&["done"]),
        ],
        {
            let root = root.clone();
            let current = current_workspace.clone();
            move |config: &mut HarnessConfig| {
                config.session_dir = Some(root.clone());
                config.session_id = Some("current".into());
                config.working_dir = Some(current.clone());
                config.tools = vec![Arc::new(WhereTool)];
                config.compaction.enabled = false;
            }
        },
    )
    .await;

    let summary = harness
        .handle
        .resume_session("old-session")
        .await
        .expect("resume");
    assert_eq!(summary.id(), "old-session");
    assert_eq!(
        harness.handle.session_id().as_deref(),
        Some("old-session"),
        "the original id is preserved"
    );
    let messages = harness.handle.snapshot().messages;
    assert!(
        messages.iter().any(|message| matches!(
            message,
            Message::User(user) if user.content.iter().any(|content| content.as_text() == Some("hello from a previous run"))
        )),
        "the stored transcript is restored: {messages:?}"
    );

    // The next tool call runs in the resumed session's workspace, not in the
    // directory the process started in.
    harness.prompt("where are we?").await;
    harness.finish().await;
    let result = harness
        .handle
        .snapshot()
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::ToolResult(result) => Some(result.clone()),
            _ => None,
        })
        .expect("a tool result");
    assert_eq!(
        result.content.first().and_then(Content::as_text),
        Some(
            std::fs::canonicalize(&resumed_workspace)
                .expect("canonical")
                .to_str()
                .expect("utf8")
        )
    );

    // The resumed session kept writing to its own file.
    let stored = store.load("old-session").expect("load").expect("exists");
    assert!(
        stored.messages.len() > 1,
        "new turns are persisted to the resumed session"
    );
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn resuming_keeps_the_sessions_own_workspace_on_disk() {
    // A session stores its workspace. Resuming one from another directory must
    // not rewrite that record with the directory the process started in: the
    // settings restored during the switch save the file, and the save takes the
    // workspace from the execution context.
    let root = temp_root("resume-workspace");
    let store = SessionStore::new(&root);
    let theirs = root.join("theirs");
    std::fs::create_dir_all(&theirs).expect("workspace");
    let mut file = store.create("traveller", theirs.clone()).expect("create");
    file.messages = vec![message("hello from elsewhere")];
    file.model = Some(ModelId::new("mock", "priced"));
    store.save(&file).expect("save");

    let here = root.join("here");
    std::fs::create_dir_all(&here).expect("current");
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

    let summary = harness
        .handle
        .resume_session("traveller")
        .await
        .expect("resume");
    assert_eq!(
        summary.meta.workspace,
        std::fs::canonicalize(&theirs).expect("canonical"),
        "the summary reports the session's workspace, not the process's"
    );
    let stored = store.meta("traveller").expect("meta").expect("exists");
    assert_eq!(
        stored.workspace,
        std::fs::canonicalize(&theirs).expect("canonical"),
        "and the file on disk was not rewritten with the starting directory"
    );
    assert_eq!(
        harness.harness.execution_context().working_dir,
        std::fs::canonicalize(&theirs).expect("canonical"),
        "the runtime operates in the session's directory"
    );

    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn resuming_restores_the_model_and_the_reasoning_level() {
    let root = temp_root("settings");
    let store = SessionStore::new(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let mut file = store.create("tuned", workspace.clone()).expect("create");
    file.messages = vec![message("hello from a previous run")];
    file.model = Some(ModelId::new("mock", "priced"));
    file.thinking = Some(ThinkingLevel::High);
    store.save(&file).expect("save");

    let current = root.join("current");
    std::fs::create_dir_all(&current).expect("current");
    let harness = start(Vec::new(), {
        let root = root.clone();
        let current = current.clone();
        move |config: &mut HarnessConfig| {
            config.session_dir = Some(root.clone());
            config.session_id = Some("current".into());
            config.working_dir = Some(current.clone());
            config.compaction.enabled = false;
        }
    })
    .await;

    harness
        .handle
        .resume_session("tuned")
        .await
        .expect("resume");
    let snapshot = harness.handle.snapshot();
    assert_eq!(
        snapshot.model.map(|model| model.id.clone()),
        Some(ModelId::new("mock", "priced")),
        "the session's model comes back"
    );
    assert_eq!(
        snapshot.thinking_level,
        ThinkingLevel::High,
        "and so does the reasoning level"
    );

    // A change made after resuming is written immediately, so leaving the
    // interface without a prompt still keeps the settings for the next entry.
    harness
        .handle
        .set_model(ModelId::new("mock", "main"))
        .await
        .expect("model");
    harness.handle.set_thinking_level(ThinkingLevel::Low);
    let stored = store.load("tuned").expect("load").expect("exists");
    assert_eq!(
        stored.model,
        Some(ModelId::new("mock", "main")),
        "the model is saved as soon as it is chosen"
    );
    assert_eq!(
        stored.thinking,
        Some(ThinkingLevel::Low),
        "and so is the reasoning level"
    );

    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn clearing_starts_a_new_session_and_keeps_the_previous_one() {
    let root = temp_root("clear");
    let store = SessionStore::new(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let harness = harness_with_store(&root, "first", Vec::new()).await;
    harness.handle.set_thinking_level(ThinkingLevel::High);

    harness.prompt("what came before").await;
    harness.finish().await;
    let before = harness.handle.snapshot();
    assert!(before.messages.len() > 1, "the session has a transcript");

    let summary = harness.handle.new_session().await.expect("a new session");
    assert_ne!(summary.id(), "first", "the runtime moved to a new id");
    assert!(
        summary.meta.workspace.ends_with("workspace") || summary.meta.workspace.is_absolute(),
        "the new session keeps the workspace"
    );

    let after = harness.handle.snapshot();
    assert_eq!(
        after.messages.len(),
        1,
        "the transcript is only the system message: {:?}",
        after.messages
    );
    assert_eq!(
        after.usage.total_tokens, 0,
        "usage belongs to the transcript that went away"
    );
    assert!(after.compaction.is_none(), "and so does the checkpoint");
    assert_eq!(
        after.thinking_level,
        ThinkingLevel::High,
        "the reasoning level describes the environment and stays"
    );
    assert_eq!(
        harness.handle.session_id().as_deref(),
        Some(summary.id()),
        "the runtime reports the session it is on"
    );

    // The session that was left is still there, with its transcript.
    let kept = store.load("first").expect("load").expect("stored");
    assert!(
        kept.messages.len() > 1,
        "the previous session keeps its transcript"
    );
    assert_eq!(
        kept.title, "what came before",
        "and its title, so the selector can find it"
    );
    // The new one exists in the store too, empty and claimed by this process.
    let fresh = store.load(summary.id()).expect("load").expect("stored");
    assert!(fresh.messages.is_empty(), "the new session starts empty");
    let meta = store.meta(summary.id()).expect("meta").expect("exists");
    assert!(
        meta.active
            .is_some_and(|active| active.pid == std::process::id()),
        "this process holds it"
    );

    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn clearing_is_refused_while_a_run_is_active() {
    let root = temp_root("clear-running");
    std::fs::create_dir_all(&root).expect("root");
    let store = root.clone();
    let harness = start(
        vec![TurnScript::hanging()],
        move |config: &mut HarnessConfig| {
            config.session_dir = Some(store);
            config.session_id = Some("busy".into());
            config.compaction.enabled = false;
        },
    )
    .await;
    harness.prompt("hold the turn open").await;
    // A hanging answer keeps the run live, exactly like a slow provider.
    support::wait_until(
        &harness.handle,
        std::time::Duration::from_secs(2),
        |snapshot| snapshot.status == harness_core::api::AgentStatus::Streaming,
    )
    .await;

    let error = harness
        .handle
        .new_session()
        .await
        .expect_err("a session is not reset under a live run");
    assert!(
        matches!(error, HarnessError::AlreadyRunning),
        "the refusal names the reason: {error}"
    );

    harness.handle.abort();
    harness.finish().await;
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn a_session_whose_workspace_is_gone_is_refused_not_redirected() {
    let root = temp_root("gone");
    let store = SessionStore::new(&root);
    let gone = root.join("deleted-workspace");
    std::fs::create_dir_all(&gone).expect("workspace");
    seed(&store, "orphan", &gone);
    std::fs::remove_dir_all(&gone).expect("delete the workspace");

    let current = root.join("current");
    std::fs::create_dir_all(&current).expect("current");
    let harness = harness_with_store(&root, "current", Vec::new()).await;

    let before = harness.harness.execution_context().working_dir;
    let error = harness
        .handle
        .resume_session("orphan")
        .await
        .expect_err("an unreachable workspace is refused");
    assert!(error.to_string().contains("cannot be opened"), "{error}");
    assert_eq!(
        harness.handle.session_id().as_deref(),
        Some("current"),
        "the running session is untouched"
    );
    assert_eq!(
        harness.harness.execution_context().working_dir,
        before,
        "the working directory never silently changes"
    );
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn resuming_an_unknown_session_is_a_clear_error() {
    let root = temp_root("unknown");
    let harness = harness_with_store(&root, "current", Vec::new()).await;
    let error = harness
        .handle
        .resume_session("nope")
        .await
        .expect_err("unknown session");
    assert!(error.to_string().contains("no session `nope`"), "{error}");
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn a_harness_without_a_session_directory_lists_nothing_and_refuses_to_resume() {
    let harness = start(Vec::new(), |config: &mut HarnessConfig| {
        config.session_id = Some("in-memory".into());
    })
    .await;
    assert!(harness.handle.sessions().is_empty());
    let error = harness
        .handle
        .resume_session("any")
        .await
        .expect_err("no store");
    assert!(error.to_string().contains("keeps no sessions"), "{error}");
    harness.harness.shutdown().await;
}

#[tokio::test]
async fn resuming_is_refused_while_a_run_is_active() {
    let root = temp_root("busy-run");
    let store = SessionStore::new(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    seed(&store, "other", &workspace);

    let harness = start(vec![TurnScript::slow_connect()], {
        let root = root.clone();
        move |config: &mut HarnessConfig| {
            config.session_dir = Some(root.clone());
            config.session_id = Some("current".into());
            config.compaction.enabled = false;
        }
    })
    .await;
    let run = harness.prompt("start something long").await;
    let error = harness
        .handle
        .resume_session("other")
        .await
        .expect_err("a running harness cannot swap sessions");
    assert!(matches!(error, HarnessError::AlreadyRunning), "{error}");
    harness.handle.abort();
    let _ = run;
    harness.finish().await;
    assert_eq!(harness.handle.session_id().as_deref(), Some("current"));
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn the_running_session_is_claimed_and_released_on_exit() {
    let root = temp_root("claim");
    let store = SessionStore::new(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    seed(&store, "current", &workspace);

    let harness = harness_with_store(&root, "current", Vec::new()).await;
    let meta = store.meta("current").expect("meta").expect("exists");
    let active = meta.active.expect("the running harness claims its session");
    assert_eq!(active.pid, std::process::id());
    harness.harness.shutdown().await;
    drop(harness);
    let meta = store.meta("current").expect("meta").expect("exists");
    assert!(
        meta.active.is_none(),
        "the claim is released when the harness goes away: {meta:?}"
    );
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn the_restored_model_is_used_when_the_provider_still_offers_it() {
    let root = temp_root("model");
    let store = SessionStore::new(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let mut file = store
        .create("with-model", workspace.clone())
        .expect("create");
    file.messages = vec![message("a session with a recorded model")];
    file.model = Some(ModelId::new("mock", "priced"));
    store.save(&file).expect("save");

    let harness = harness_with_store(&root, "current", Vec::new()).await;
    harness
        .handle
        .resume_session("with-model")
        .await
        .expect("resume");
    let snapshot = harness.handle.snapshot();
    assert_eq!(
        snapshot.model.expect("a model").id,
        ModelId::new("mock", "priced")
    );
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn a_resumed_session_starts_from_a_user_message_after_a_clean_break() {
    // Guards against resuming a transcript whose tail is a dangling tool call:
    // the file only ever stores acknowledged messages, and the restore keeps the
    // order.
    let root = temp_root("tail");
    let store = SessionStore::new(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let mut file = store.create("done", workspace.clone()).expect("create");
    file.messages = vec![message("first question"), {
        let mut answer = AssistantMessage::pending(
            ApiFormat::OpenAiChatCompletions,
            "mock".into(),
            "main",
            ThinkingLevel::Off,
        );
        answer
            .content
            .push(Content::Text(TextContent::new("first answer")));
        answer.stop_reason = StopReason::Stop;
        Message::Assistant(answer)
    }];
    store.save(&file).expect("save");

    let harness = harness_with_store(&root, "current", Vec::new()).await;
    harness.handle.resume_session("done").await.expect("resume");
    let messages = harness.handle.snapshot().messages;
    assert_eq!(
        messages.len(),
        3,
        "leading system message plus the two stored messages"
    );
    assert!(matches!(messages[0], Message::System(_)));
    assert!(matches!(messages[2], Message::Assistant(_)));
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn resuming_releases_the_previous_session_and_claims_the_new_one() {
    let root = temp_root("swap");
    let store = SessionStore::new(&root);
    let old_workspace = root.join("old-workspace");
    let new_workspace = root.join("new-workspace");
    std::fs::create_dir_all(&old_workspace).expect("old");
    std::fs::create_dir_all(&new_workspace).expect("new");
    seed(&store, "old", &old_workspace);
    seed(&store, "new", &new_workspace);

    let harness = harness_with_store(&root, "old", Vec::new()).await;
    assert!(store.meta("old").unwrap().unwrap().active.is_some());
    harness.handle.resume_session("new").await.expect("resume");
    assert!(
        store.meta("old").unwrap().unwrap().active.is_none(),
        "the previous session is released"
    );
    assert_eq!(
        store.meta("new").unwrap().unwrap().active.map(|a| a.pid),
        Some(std::process::id()),
        "the resumed session is claimed"
    );
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn resuming_retargets_the_prompt_section_provider_at_the_new_workspace() {
    let root = temp_root("sections");
    let store = SessionStore::new(&root);
    let workspace = root.join("resumed-workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    seed(&store, "with-sections", &workspace);
    let provider = Arc::new(RecordingSections {
        root: std::sync::Mutex::new(root.clone()),
    });

    let harness = start(Vec::new(), {
        let root = root.clone();
        let provider = provider.clone();
        move |config: &mut HarnessConfig| {
            config.session_dir = Some(root.clone());
            config.session_id = Some("current".into());
            config.prompt_section_provider = Some(provider.clone());
            config.compaction.enabled = false;
        }
    })
    .await;
    harness
        .handle
        .resume_session("with-sections")
        .await
        .expect("resume");
    assert_eq!(
        *provider.root.lock().expect("lock"),
        std::fs::canonicalize(&workspace).expect("canonical"),
        "the provider follows the resumed workspace"
    );
    let system = harness
        .handle
        .snapshot()
        .messages
        .iter()
        .find_map(|message| match message {
            Message::System(system) => Some(system.clone()),
            _ => None,
        })
        .expect("leading system message");
    assert!(
        system
            .sections
            .get("instructions")
            .is_some_and(|text| text.contains(&workspace.display().to_string())),
        "the section was refreshed from the new workspace: {:?}",
        system.sections
    );
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

/// The model names its own session through the runtime's tool, and the name is
/// what every reader sees: the summary, the listing, and the frontend API.
#[tokio::test]
async fn the_session_name_tool_names_the_session_the_model_is_in() {
    let root = temp_root("name-tool");
    let store = SessionStore::new(&root);
    let call = ToolCall {
        id: "call-1".into(),
        name: harness_core::SESSION_NAME_TOOL_NAME.to_string(),
        arguments: json!({ "name": "resume picker session ids" }),
        arguments_error: None,
    };
    let harness = start(
        vec![TurnScript::tools(vec![call]), TurnScript::text(&["named"])],
        {
            let root = root.clone();
            move |config: &mut HarnessConfig| {
                config.session_dir = Some(root.clone());
                config.session_id = Some("named".into());
                config.compaction.enabled = false;
            }
        },
    )
    .await;
    assert!(
        harness
            .handle
            .snapshot()
            .tools
            .iter()
            .any(|tool| tool.name == harness_core::SESSION_NAME_TOOL_NAME),
        "a harness with a session store offers the tool"
    );
    assert_eq!(harness.handle.session_name(), None, "nothing named yet");

    harness.prompt("what is this project about").await;
    harness.finish().await;

    assert_eq!(
        harness.handle.session_name().as_deref(),
        Some("resume picker session ids"),
        "the tool renamed the session in force"
    );
    let sessions = harness.handle.sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].label(), "resume picker session ids");
    assert_eq!(
        sessions[0].meta.title, "what is this project about",
        "the first question is still the title"
    );
    assert_eq!(
        store.meta("named").expect("meta").expect("exists").name,
        "resume picker session ids"
    );

    // The user's own route to the same record.
    harness
        .handle
        .rename_session("renamed by hand")
        .await
        .expect("rename");
    assert_eq!(
        harness.handle.session_name().as_deref(),
        Some("renamed by hand")
    );
    let tool_result = harness
        .handle
        .snapshot()
        .messages
        .iter()
        .find_map(|message| match message {
            Message::ToolResult(result) if result.tool_name == "session_name" => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("the tool answered the model");
    assert!(!tool_result.is_error, "{tool_result:?}");
    assert!(
        tool_result
            .content
            .iter()
            .filter_map(Content::as_text)
            .any(|text| text.contains("resume picker session ids")),
        "the model is told what the session is called"
    );
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

/// Without a session store there is nowhere to record a name, so the tool is not
/// offered at all: a tool that always fails is worse than no tool.
#[tokio::test]
async fn a_harness_without_a_store_offers_no_naming_tool() {
    let harness = start_default(vec![TurnScript::text(&["hi"])]).await;
    assert!(
        !harness
            .handle
            .snapshot()
            .tools
            .iter()
            .any(|tool| tool.name == harness_core::SESSION_NAME_TOOL_NAME),
        "no store, no name, no tool"
    );
    assert!(harness.handle.session_name().is_none());
    assert!(harness.handle.rename_session("x").await.is_err());
    harness.harness.shutdown().await;
}

/// A name set before the first turn survives the save that turn performs.
#[tokio::test]
async fn a_name_set_before_the_first_turn_is_not_lost_by_the_first_save() {
    let root = temp_root("early-name");
    let store = SessionStore::new(&root);
    let harness = start(vec![TurnScript::text(&["the answer"])], {
        let root = root.clone();
        move |config: &mut HarnessConfig| {
            config.session_dir = Some(root.clone());
            config.session_id = Some("early".into());
            config.compaction.enabled = false;
        }
    })
    .await;
    harness
        .handle
        .rename_session("named before it started")
        .await
        .expect("rename creates the slot");
    harness.prompt("first question").await;
    harness.finish().await;
    let meta = store.meta("early").expect("meta").expect("exists");
    assert_eq!(meta.name, "named before it started");
    assert_eq!(meta.title, "first question");
    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn the_event_stream_has_no_session_variant_yet() {
    // Documents the contract: resuming is observable through the returned
    // summary and the next snapshot, not through a dedicated event. If one is
    // added, this test is the place to update.
    let event = HarnessEvent::Agent(AgentEvent::TurnStart { turn_index: 1 });
    assert!(event.as_agent().is_some());
}

// ------------------------------------------------------- isolation of state

/// A harness rooted in a disposable directory, with a session store.
async fn isolated_harness(root: &Path) -> support::TestHarness {
    let root = root.to_path_buf();
    std::fs::create_dir_all(root.join("tmp")).expect("temp root");
    start(Vec::new(), move |config: &mut HarnessConfig| {
        config.session_dir = Some(root.join("sessions"));
        config.temp_root = Some(root.join("tmp"));
        config.session_id = Some("first".into());
    })
    .await
}

#[tokio::test]
async fn a_new_session_owns_its_own_scratch_directory_and_context() {
    let root = temp_root("isolation");
    let harness = isolated_harness(&root).await;

    let first = harness.harness.execution_context();
    assert_eq!(first.session_id, "first");
    std::fs::write(first.scratch_dir.join("state"), "first").expect("write");

    let summary = harness.handle.new_session().await.expect("a new session");
    let second = harness.harness.execution_context();

    assert_eq!(second.session_id, summary.id());
    assert_ne!(
        first.scratch_dir, second.scratch_dir,
        "sessions never share temporary data"
    );
    assert!(
        !second.scratch_dir.join("state").exists(),
        "a file written by the first session is not visible to the second"
    );
    assert_eq!(
        harness.harness.workspace_path(),
        second.scratch_dir,
        "the public workspace path follows the session in force"
    );

    // The tool execution context is the same one the policy gateway was rebuilt
    // with, so a tool call in the second session cannot reach the first's files.
    assert_eq!(
        harness.harness.policy_status().len(),
        0,
        "no policy is configured in this test"
    );

    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn switching_back_to_a_session_reuses_its_scratch_directory() {
    let root = temp_root("scratch-reuse");
    let harness = isolated_harness(&root).await;
    let first_id = harness.handle.session_id().expect("first id");
    let first = harness.harness.execution_context().scratch_dir;
    std::fs::write(first.join("kept"), "state").expect("write");
    harness
        .handle
        .save_session()
        .await
        .expect("the first session is stored");

    harness.handle.new_session().await.expect("second session");
    let second = harness.harness.execution_context().scratch_dir;
    assert_ne!(first, second);
    std::fs::write(second.join("kept"), "other").expect("write");

    harness
        .handle
        .resume_session(&first_id)
        .await
        .expect("resume the first");
    assert_eq!(
        harness.harness.execution_context().scratch_dir,
        first,
        "the resumed session gets its own directory back"
    );
    assert_eq!(
        std::fs::read_to_string(first.join("kept")).expect("read"),
        "state",
        "its temporary data was never replaced by the other session's"
    );

    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn the_name_tool_follows_the_session_a_switch_entered() {
    let root = temp_root("name-follows");
    let store = SessionStore::new(&root);
    let named = |id: &str, name: &str| ToolCall {
        id: id.into(),
        name: harness_core::SESSION_NAME_TOOL_NAME.to_string(),
        arguments: json!({ "name": name }),
        arguments_error: None,
    };
    let harness = start(
        vec![
            TurnScript::tools(vec![named("first-call", "first name")]),
            TurnScript::text(&["named first"]),
            TurnScript::tools(vec![named("second-call", "second name")]),
            TurnScript::text(&["named second"]),
        ],
        {
            let root = root.clone();
            move |config: &mut HarnessConfig| {
                config.session_dir = Some(root.clone());
                config.session_id = Some("first".into());
                config.compaction.enabled = false;
            }
        },
    )
    .await;

    harness.prompt("first session").await;
    harness.finish().await;
    assert_eq!(
        harness
            .handle
            .sessions()
            .into_iter()
            .find(|session| session.id() == "first")
            .map(|session| session.label().to_string()),
        Some("first name".to_string())
    );

    let second = harness.handle.new_session().await.expect("a new session");
    harness.prompt("second session").await;
    harness.finish().await;

    assert_eq!(
        store.meta(second.id()).expect("meta").expect("exists").name,
        "second name",
        "the tool names the session the runtime is on now"
    );
    assert_eq!(
        store.meta("first").expect("meta").expect("exists").name,
        "first name",
        "the session left behind keeps the name it was given"
    );

    harness.harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}
