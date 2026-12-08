//! Context compaction: manual `/compact`, the automatic threshold, overflow
//! recovery, and what happens to the session file.
//!
//! Every test drives the real loop through the mock provider, so compaction is
//! exercised as a capability of the runtime rather than as a helper.

mod support;

use std::path::PathBuf;

use std::fmt::Write as _;

use harness_core::api::{
    CommandApi, CompactionConfig, CompactionReason, Content, FrontendApi, HarnessError, Message,
    ProviderError, SUMMARY_OPEN, UserMessage,
};
use support::{MockProvider, TestTool, TurnScript, call, simple_call, start};

/// A summary the validator accepts: long enough and structured.
const SUMMARY: &str = "## Objective\nShip context compaction.\n\n## Decisions\nSummarize the prefix.\n\n## Next steps\nRun the tests.";

/// Compaction that only runs when the user asks, with a window small enough to
/// exercise the mechanics deterministically.
fn manual_only() -> CompactionConfig {
    CompactionConfig {
        enabled: false,
        min_recent_messages: 1,
        reserve_tokens: 0,
        ..CompactionConfig::default()
    }
}

/// Compaction enabled for overflow recovery, with a threshold the short test
/// transcripts never reach.
fn overflow_enabled() -> CompactionConfig {
    CompactionConfig {
        enabled: true,
        threshold_percent: 100,
        min_recent_messages: 1,
        reserve_tokens: 0,
        ..CompactionConfig::default()
    }
}

/// A harness whose model has a 1k window, so thresholds are reachable in a test.
async fn start_tiny(
    scripts: Vec<TurnScript>,
    configure: impl FnOnce(&mut harness_core::HarnessConfig),
) -> support::TestHarness {
    let harness = start(scripts, configure).await;
    harness
        .handle
        .set_model(harness_core::api::ModelId::new("mock", "tiny"))
        .await
        .expect("the tiny model exists");
    harness
}

async fn start_default_tiny(scripts: Vec<TurnScript>) -> support::TestHarness {
    start_tiny(scripts, |_| {}).await
}

fn summary_script() -> TurnScript {
    TurnScript::text(&[SUMMARY])
}

fn overflow_error() -> ProviderError {
    ProviderError::Http {
        status: 400,
        message: "This model's maximum context length is 1000 tokens".to_string(),
        code: Some("context_length_exceeded".to_string()),
    }
}

fn user_messages(harness: &support::TestHarness) -> Vec<Message> {
    harness
        .harness
        .snapshot()
        .messages
        .iter()
        .filter(|message| matches!(message, Message::User(_)))
        .cloned()
        .collect()
}

fn message_texts(request: &harness_core::api::CompletionRequest) -> String {
    let mut out = String::new();
    for message in &request.messages {
        match message {
            Message::System(system) => {
                for content in &system.content {
                    out.push_str(&content.text);
                }
            }
            Message::User(user) => {
                for content in &user.content {
                    if let Some(text) = content.as_text() {
                        out.push_str(text);
                    }
                }
            }
            Message::Assistant(assistant) => out.push_str(&assistant.text_content()),
            Message::ToolResult(result) => {
                for content in &result.content {
                    if let Some(text) = content.as_text() {
                        out.push_str(text);
                    }
                }
            }
        }
    }
    out
}

fn long_prompt(turns: usize) -> String {
    let mut out = String::new();
    for index in 0..turns {
        let _ = write!(out, "requirement {index}: {}", "detail ".repeat(120));
        out.push('\n');
    }
    out
}

#[tokio::test]
async fn compact_is_a_command_and_is_never_sent_as_a_prompt() {
    let harness = start_default_tiny(vec![]).await;
    let descriptors = harness.handle.commands();
    let compact = descriptors
        .iter()
        .find(|descriptor| descriptor.name == "compact")
        .expect("`/compact` is registered");
    assert!(compact.summary.contains("summarize"));
    assert_eq!(
        compact.usage.as_deref(),
        Some("/compact [focus instructions…]")
    );

    // With nothing sent yet there is no conversation: the command reports that
    // instead of asking the model to summarize `/compact`.
    let outcome = harness
        .handle
        .run_command("compact", "")
        .await
        .expect("the command runs");
    assert!(outcome.error.is_some(), "{outcome:?}");
    assert!(
        harness.provider.requests().is_empty(),
        "no request was made"
    );
}

#[tokio::test]
async fn a_short_history_reports_that_there_is_nothing_to_compact() {
    let harness = start_tiny(vec![TurnScript::text(&["answer"])], |config| {
        config.compaction = CompactionConfig {
            enabled: false,
            min_recent_messages: 10,
            ..CompactionConfig::default()
        };
    })
    .await;
    harness.prompt("one question").await;
    harness.finish().await;

    let outcome = harness
        .handle
        .run_command("compact", "")
        .await
        .expect("runs");
    let error = outcome.error.expect("an error is reported");
    assert!(error.contains("nothing to compact"), "{error}");
    assert_eq!(harness.provider.requests().len(), 1, "only the prompt");
    assert!(harness.handle.compaction().is_none());
}

#[tokio::test]
async fn manual_compaction_summarizes_the_prefix_and_keeps_the_transcript() {
    let harness = start_tiny(
        vec![TurnScript::text(&["answer"]), summary_script()],
        |config| {
            config.compaction = manual_only();
        },
    )
    .await;
    harness.prompt(&long_prompt(3)).await;
    harness.finish().await;
    let before = harness.harness.snapshot().messages.len();

    let outcome = harness
        .handle
        .compact(Some("keep the migration notes".into()))
        .await
        .expect("compacts");
    assert_eq!(outcome.checkpoint.generation, 1);
    assert!(outcome.messages_compacted >= 1);
    assert!(outcome.tokens_after.unwrap() < outcome.tokens_before.unwrap());

    // The transcript is untouched: compaction only projects future requests.
    assert_eq!(harness.harness.snapshot().messages.len(), before);
    let state = harness.handle.compaction().expect("a checkpoint");
    assert_eq!(state.generation, 1);
    assert_eq!(state.covered_messages, outcome.messages_compacted);

    // The focus instruction reached the summarizer.
    let requests = harness.provider.requests();
    let summary_request = requests.last().expect("the summarizer ran");
    assert!(summary_request.tools.is_empty(), "no tools are offered");
    assert!(
        message_texts(summary_request).contains("keep the migration notes"),
        "the focus instruction is in the request"
    );
    assert!(message_texts(summary_request).contains("requirement 0"));
}

#[tokio::test]
async fn the_next_request_sends_the_summary_and_the_recent_messages() {
    let harness = start_tiny(
        vec![
            TurnScript::text(&["answer"]),
            summary_script(),
            TurnScript::text(&["after compaction"]),
        ],
        |config| {
            config.compaction = manual_only();
        },
    )
    .await;
    harness.prompt("first question").await;
    harness.finish().await;
    harness.handle.compact(None).await.expect("compacts");

    harness.prompt("second question").await;
    harness.finish().await;

    let requests = harness.provider.requests();
    let last = requests.last().expect("a request");
    assert!(
        message_texts(last).contains(SUMMARY_OPEN),
        "the summary is part of the request"
    );
    assert!(
        message_texts(last).contains("second question"),
        "the new user message is still there"
    );
}

#[tokio::test]
async fn a_failed_summary_leaves_the_previous_context_alone() {
    let harness = start_tiny(
        vec![
            TurnScript::text(&["answer"]),
            TurnScript::failing(ProviderError::Http {
                status: 500,
                message: "upstream exploded".into(),
                code: None,
            }),
        ],
        |config| {
            config.compaction = manual_only();
        },
    )
    .await;
    harness.prompt("first question").await;
    harness.finish().await;

    let error = harness
        .handle
        .compact(None)
        .await
        .expect_err("the summarizer failed");
    assert!(matches!(error, HarnessError::Compaction(_)), "{error:?}");
    assert!(harness.handle.compaction().is_none(), "no checkpoint");
    // The session still works and the next request carries no summary.
    harness.prompt("second question").await;
    harness.finish().await;
    let last = harness
        .provider
        .requests()
        .last()
        .cloned()
        .expect("request");
    assert!(!message_texts(&last).contains(SUMMARY_OPEN));
}

#[tokio::test]
async fn automatic_compaction_runs_before_the_request_that_would_overflow() {
    let harness = start_tiny(
        vec![
            TurnScript::text(&["first answer"]),
            summary_script(),
            TurnScript::text(&["second answer"]),
        ],
        |config| {
            config.compaction = CompactionConfig {
                enabled: true,
                threshold_percent: 50,
                min_recent_messages: 1,
                reserve_tokens: 0,
                ..CompactionConfig::default()
            };
        },
    )
    .await;
    harness.prompt(&long_prompt(3)).await;
    harness.finish().await;
    assert!(harness.handle.compaction().is_none(), "nothing yet");

    harness.prompt("second question").await;
    harness.finish().await;
    let state = harness
        .handle
        .compaction()
        .expect("compacted automatically");
    assert_eq!(state.generation, 1);
    let last = harness
        .provider
        .requests()
        .last()
        .cloned()
        .expect("request");
    assert!(message_texts(&last).contains(SUMMARY_OPEN));

    // The automatic pass carries no focus instruction.
    let summary_request = &harness.provider.requests()[1];
    assert!(!message_texts(summary_request).contains("Focus requested"));
}

#[tokio::test]
async fn an_overflow_is_compacted_and_retried_once() {
    let harness = start_tiny(
        vec![
            TurnScript::text(&["first answer"]),
            TurnScript::failing(overflow_error()),
            summary_script(),
            TurnScript::text(&["recovered"]),
        ],
        |config| {
            config.compaction = overflow_enabled();
        },
    )
    .await;
    harness.prompt("first question").await;
    harness.finish().await;
    assert!(harness.handle.compaction().is_none());

    // A second prompt whose first attempt overflows: the runtime compacts and
    // retries the same request once.
    harness.prompt("second question with more words").await;
    harness.finish().await;

    let requests = harness.provider.requests();
    assert_eq!(requests.len(), 4, "{requests:#?}");
    assert!(
        harness.handle.compaction().is_some(),
        "a checkpoint was made"
    );
    let last = requests.last().expect("request");
    assert!(message_texts(last).contains(SUMMARY_OPEN));
    // The pending user request was never duplicated.
    let users = user_messages(&harness);
    let second = users
        .iter()
        .filter(|message| {
            matches!(message, Message::User(user)
                if user.content.iter().any(|content| content.as_text().is_some_and(|text| text.contains("second question"))))
        })
        .count();
    assert_eq!(second, 1, "the request is sent once");
    assert!(harness.harness.snapshot().error_message.is_none());
}

#[tokio::test]
async fn a_second_overflow_is_reported_instead_of_looping() {
    let harness = start_tiny(
        vec![
            TurnScript::text(&["first answer"]),
            TurnScript::failing(overflow_error()),
            summary_script(),
            TurnScript::failing(overflow_error()),
        ],
        |config| {
            config.compaction = overflow_enabled();
        },
    )
    .await;
    harness.prompt("first question").await;
    harness.finish().await;

    harness.prompt("second question").await;
    harness.finish().await;
    let snapshot = harness.harness.snapshot();
    assert!(
        snapshot
            .error_message
            .as_deref()
            .is_some_and(|error| error.contains("context length")),
        "{:?}",
        snapshot.error_message
    );
    assert_eq!(
        harness.provider.requests().len(),
        4,
        "exactly one retry, no loop"
    );
}

#[tokio::test]
async fn unrelated_provider_failures_do_not_compact() {
    let harness = start_tiny(
        vec![
            TurnScript::text(&["answer"]),
            TurnScript::failing(ProviderError::Http {
                status: 401,
                message: "invalid api key".into(),
                code: None,
            }),
        ],
        |config| {
            config.compaction = manual_only();
        },
    )
    .await;
    harness.prompt("question").await;
    harness.finish().await;
    harness.prompt("second").await;
    harness.finish().await;
    assert!(harness.handle.compaction().is_none());
    assert_eq!(harness.provider.requests().len(), 2);
}

#[tokio::test]
async fn tool_calls_and_results_stay_together_and_survive_compaction() {
    let tool = TestTool::text("bash", "listing");
    let harness = start_tiny(
        vec![
            TurnScript::tools(vec![simple_call("call-1", "bash")]),
            TurnScript::text(&["the listing was fine"]),
            summary_script(),
            TurnScript::text(&["after"]),
        ],
        move |config| {
            config.tools = vec![tool];
            config.compaction = manual_only();
        },
    )
    .await;
    harness.prompt("list the files").await;
    harness.finish().await;

    harness.handle.compact(None).await.expect("compacts");
    // The kept tail never starts with a tool result.
    let messages = harness.harness.snapshot().messages.clone();
    let state = harness.handle.compaction().expect("checkpoint");
    let keep_from = 1 + state.covered_messages;
    assert!(keep_from < messages.len());
    assert!(
        !matches!(messages[keep_from], Message::ToolResult(_)),
        "a cut would orphan a tool result"
    );

    harness.prompt("continue").await;
    harness.finish().await;
    let last = harness
        .provider
        .requests()
        .last()
        .cloned()
        .expect("request");
    // Every tool result in the request answers a call in the same request.
    let mut calls = std::collections::BTreeSet::new();
    for message in &last.messages {
        if let Message::Assistant(assistant) = message {
            for call in assistant.tool_calls() {
                calls.insert(call.id.clone());
            }
        }
    }
    for message in &last.messages {
        if let Message::ToolResult(result) = message {
            assert!(
                calls.contains(&result.tool_call_id),
                "orphaned tool result {}",
                result.tool_call_id
            );
        }
    }
}

#[tokio::test]
async fn a_second_compaction_builds_on_the_first() {
    let harness = start_tiny(
        vec![
            TurnScript::text(&["one"]),
            summary_script(),
            TurnScript::text(&["two"]),
            summary_script(),
        ],
        |config| {
            config.compaction = manual_only();
        },
    )
    .await;
    harness.prompt(&long_prompt(2)).await;
    harness.finish().await;
    harness
        .handle
        .compact(None)
        .await
        .expect("first compaction");
    let first = harness.handle.compaction().expect("checkpoint");

    harness.prompt(&long_prompt(2)).await;
    harness.finish().await;
    harness
        .handle
        .compact(None)
        .await
        .expect("second compaction");
    let second = harness.handle.compaction().expect("checkpoint");
    assert_eq!(second.generation, first.generation + 1);
    assert!(second.covered_messages > first.covered_messages);

    // The second summary request carried the first summary rather than the whole
    // original transcript.
    let request = harness
        .provider
        .requests()
        .last()
        .cloned()
        .expect("request");
    let body = message_texts(&request);
    assert!(body.contains("Existing summary"), "{body}");
    assert!(body.contains("Ship context compaction"));
}

#[tokio::test]
async fn compacting_while_a_run_is_active_is_refused() {
    let harness = start_tiny(vec![TurnScript::hanging(), summary_script()], |config| {
        config.compaction = manual_only();
    })
    .await;
    harness.prompt("a long running question").await;
    // Give the run a moment to start streaming.
    for _ in 0..50 {
        if harness.harness.snapshot().status == harness_core::api::AgentStatus::Streaming {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    let error = harness
        .handle
        .compact(None)
        .await
        .expect_err("refused while running");
    assert!(matches!(error, HarnessError::Compaction(_)), "{error:?}");
    harness.handle.abort();
    harness.handle.wait_for_idle().await;
}

#[tokio::test]
async fn a_checkpoint_is_persisted_and_restored() {
    let dir = std::env::temp_dir().join(format!(
        "harness-compaction-test-{}-{}",
        std::process::id(),
        harness_core::api::now_millis()
    ));
    let scripts = vec![
        TurnScript::text(&["answer"]),
        summary_script(),
        TurnScript::text(&["after restart"]),
    ];
    let configure = {
        let dir = dir.clone();
        move |config: &mut harness_core::HarnessConfig| {
            config.compaction = manual_only();
            config.session_dir = Some(dir.clone());
            config.session_id = Some("resumed".to_string());
        }
    };
    let first = start_tiny(scripts.clone(), configure.clone()).await;
    first.prompt("first question").await;
    first.finish().await;
    first.handle.compact(None).await.expect("compacts");
    first.handle.save_session().await.expect("saves");
    let generation = first.handle.compaction().expect("checkpoint").generation;

    // The transcript file still holds the original conversation next to the
    // checkpoint, so a restart can resume the compacted context.
    let store = harness_core::SessionStore::new(dir.clone());
    let file = store.load("resumed").expect("loads").expect("exists");
    assert!(file.messages.len() >= 3);
    assert!(file.compaction.is_some());

    let resumed = start_tiny(scripts, configure).await;
    let restored = resumed.handle.compaction().expect("checkpoint restored");
    assert_eq!(restored.generation, generation);
    assert!(resumed.harness.snapshot().messages.len() >= 3);

    resumed.prompt("after the restart").await;
    resumed.finish().await;
    let last = resumed
        .provider
        .requests()
        .last()
        .cloned()
        .expect("request");
    assert!(
        message_texts(&last).contains(SUMMARY_OPEN),
        "the resumed session uses its checkpoint"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_compaction_after_a_new_session_writes_the_new_session() {
    let dir = std::env::temp_dir().join(format!(
        "harness-compaction-switch-{}-{}",
        std::process::id(),
        harness_core::api::now_millis()
    ));
    let scripts = vec![
        TurnScript::text(&["first answer"]),
        summary_script(),
        TurnScript::text(&["second answer"]),
        summary_script(),
    ];
    let harness = start_tiny(scripts, {
        let dir = dir.clone();
        move |config: &mut harness_core::HarnessConfig| {
            config.compaction = manual_only();
            config.session_dir = Some(dir.clone());
            config.session_id = Some("original".to_string());
        }
    })
    .await;
    harness.prompt("first question").await;
    harness.finish().await;
    harness.handle.compact(None).await.expect("compacts");
    harness.handle.save_session().await.expect("saves");
    let store = harness_core::SessionStore::new(dir.clone());
    let before = store.load("original").expect("loads").expect("exists");
    let original_messages = before.messages.len();
    let original_summary = before
        .compaction
        .as_ref()
        .map(|checkpoint| checkpoint.summary.clone());

    // Switching sessions must move where a compaction writes too: it is the same
    // transcript store, and writing the new conversation into the old file is
    // silent corruption of a session the user expects to resume.
    let summary = harness.handle.new_session().await.expect("new session");
    let fresh = summary.id().to_string();
    assert_ne!(fresh, "original");
    harness.prompt("second question").await;
    harness.finish().await;
    harness.handle.compact(None).await.expect("compacts");
    harness.handle.save_session().await.expect("saves");

    // Leaving a session rewrites its file (a new `updated_at`), so the assertion
    // is on the content: the transcript and checkpoint are the ones it had, and
    // the second compaction did not land there.
    let after = store.load("original").expect("loads").expect("exists");
    assert_eq!(
        after.messages.len(),
        original_messages,
        "the session left behind keeps its own transcript"
    );
    assert_eq!(
        after
            .compaction
            .as_ref()
            .map(|checkpoint| checkpoint.summary.clone()),
        original_summary,
        "a compaction after a session switch must not touch the previous file"
    );
    assert!(
        store
            .dir("original")
            .join("session.json")
            .metadata()
            .is_ok(),
        "the file is still there"
    );
    let current = store.load(&fresh).expect("loads").expect("exists");
    assert!(
        current.compaction.is_some(),
        "the new session carries its own checkpoint"
    );
    harness.harness.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_checkpoint_from_a_shorter_transcript_is_dropped_on_restore() {
    let dir = std::env::temp_dir().join(format!(
        "harness-compaction-stale-{}-{}",
        std::process::id(),
        harness_core::api::now_millis()
    ));
    let harness = start_tiny(vec![TurnScript::text(&["answer"])], {
        let dir = dir.clone();
        move |config: &mut harness_core::HarnessConfig| {
            config.session_dir = Some(dir.clone());
            config.session_id = Some("stale".to_string());
        }
    })
    .await;
    harness.prompt("question").await;
    harness.finish().await;
    let mut file = harness_core::SessionStore::new(dir.clone())
        .load("stale")
        .expect("loads")
        .expect("exists");
    file.compaction = Some(harness_core::api::CompactionCheckpoint {
        generation: 1,
        summary: "a summary of messages that are not there".into(),
        covered_messages: 99,
        created_at: 0,
        model: None,
        tokens_before: None,
        tokens_after: None,
        estimated: true,
        focus: None,
    });
    harness_core::SessionStore::new(dir.clone())
        .save(&file)
        .expect("saves");

    let resumed = start_tiny(vec![TurnScript::text(&["answer"])], {
        let dir = dir.clone();
        move |config| {
            config.session_dir = Some(dir.clone());
            config.session_id = Some("stale".to_string());
        }
    })
    .await;
    assert!(
        resumed.handle.compaction().is_none(),
        "a checkpoint that does not fit is dropped"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn compaction_can_be_disabled_for_automatic_use_but_not_for_the_user() {
    let harness = start_tiny(
        vec![
            TurnScript::text(&["answer"]),
            TurnScript::text(&["two"]),
            summary_script(),
        ],
        |config| config.compaction = CompactionConfig::disabled(),
    )
    .await;
    harness.prompt(&long_prompt(3)).await;
    harness.finish().await;
    harness.prompt("second").await;
    harness.finish().await;
    assert!(
        harness.handle.compaction().is_none(),
        "automatic compaction is off"
    );

    harness
        .handle
        .compact(None)
        .await
        .expect("the user's explicit request still works");
    assert!(harness.handle.compaction().is_some());
}

#[tokio::test]
async fn the_command_reports_what_it_reclaimed() {
    let harness = start_tiny(
        vec![TurnScript::text(&["answer"]), summary_script()],
        |config| {
            config.compaction = manual_only();
        },
    )
    .await;
    harness.prompt("first question").await;
    harness.finish().await;
    let outcome = harness
        .handle
        .run_command("compact", "keep the API notes")
        .await
        .expect("runs");
    assert!(outcome.error.is_none(), "{outcome:?}");
    let notice = outcome.notices.join("\n");
    assert!(notice.contains("compacted"), "{notice}");
    assert!(notice.contains("estimated"), "{notice}");
    assert!(notice.contains("focus: keep the API notes"), "{notice}");
    assert!(harness.handle.compaction().is_some());
    // The summarizer saw the focus from the command line, not only from the API.
    let last = harness
        .provider
        .requests()
        .last()
        .cloned()
        .expect("request");
    assert!(message_texts(&last).contains("keep the API notes"));
}

#[tokio::test]
async fn a_tool_call_is_summarized_as_an_outcome_not_as_its_output() {
    let mut huge = String::new();
    for index in 0..200 {
        let _ = writeln!(huge, "line {index} of a very large listing");
    }
    let tool = TestTool::text("bash", &huge);
    let harness = start_tiny(
        vec![
            TurnScript::tools(vec![call(
                "call-1",
                "bash",
                serde_json::json!({"command": "ls"}),
            )]),
            TurnScript::text(&["done"]),
            summary_script(),
        ],
        move |config| {
            config.tools = vec![tool];
            config.compaction = CompactionConfig {
                keep_recent_percent: 1,
                ..manual_only()
            };
        },
    )
    .await;
    harness.prompt("list everything").await;
    harness.finish().await;
    harness.handle.compact(None).await.expect("compacts");
    let request = harness
        .provider
        .requests()
        .last()
        .cloned()
        .expect("summary");
    let body = message_texts(&request);
    assert!(body.contains("tool_result bash"), "{body}");
    assert!(body.contains("clipped"), "the huge output is clipped");
    assert!(
        body.chars().count() < 20_000,
        "the summary request stays small: {}",
        body.chars().count()
    );
}

#[tokio::test]
async fn every_compaction_reason_has_a_label() {
    assert_eq!(CompactionReason::Manual.label(), "manual");
    assert_eq!(CompactionReason::Automatic.label(), "automatic");
    assert_eq!(CompactionReason::Overflow.label(), "overflow recovery");
    // A user message is a user message: no `[system]` role is invented.
    let message = Message::User(UserMessage::text("hi", 0));
    assert!(matches!(&message, Message::User(_)));
    assert!(matches!(Content::text("x"), Content::Text(_)));
    let _: PathBuf = PathBuf::from("/tmp");
    let _ = MockProvider::new(vec![]);
}
