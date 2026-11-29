//! Tool execution: ordering, modes, hooks, failure handling, termination.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use harness_api::{
    AfterToolCallContext, AfterToolCallHook, AfterToolCallResult, AgentEvent, AgentHooks,
    BeforeToolCallContext, BeforeToolCallHook, BeforeToolCallResult, Content, HarnessEvent,
    Message, RunEndReason, Tool, ToolExecutionMode,
};
use tokio_util::sync::CancellationToken;

use support::{
    ToolBehavior, TurnScript, call, simple_call, start, TestTool,
};
use serde_json::json;

fn tool_events(events: &[HarnessEvent], prefix: &str) -> Vec<String> {
    support::event_names(events)
        .into_iter()
        .filter(|name| name.starts_with(prefix))
        .collect()
}

fn tool_result_texts(messages: &[Message]) -> Vec<(String, bool)> {
    messages
        .iter()
        .filter_map(Message::as_tool_result)
        .map(|message| {
            (
                message
                    .content
                    .iter()
                    .filter_map(Content::as_text)
                    .collect::<String>(),
                message.is_error,
            )
        })
        .collect()
}

#[tokio::test]
async fn sequential_mode_runs_one_call_at_a_time() {
    let ready = start(
        vec![
            TurnScript::tools(vec![
                simple_call("a", "first"),
                simple_call("b", "second"),
            ]),
            TurnScript::text(&["done"]),
        ],
        |config| {
            config.tool_execution = ToolExecutionMode::Sequential;
            config.tools = vec![
                support::sleeper("first", Duration::from_millis(10), "one"),
                support::sleeper("second", Duration::from_millis(10), "two"),
            ];
        },
    )
    .await;
    ready.prompt("go").await;
    let events = ready.finish().await;

    assert_eq!(
        tool_events(&events, "tool_"),
        vec![
            "tool_start:first",
            "tool_end:first",
            "tool_start:second",
            "tool_end:second"
        ]
    );
    let transcript = ready.harness.snapshot().messages.clone();
    assert_eq!(
        tool_result_texts(&transcript)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>(),
        vec!["one".to_string(), "two".to_string()]
    );
}

#[tokio::test]
async fn parallel_mode_completes_concurrently_but_orders_results() {
    let ready = start(
        vec![
            TurnScript::tools(vec![
                simple_call("a", "slow"),
                simple_call("b", "fast"),
            ]),
            TurnScript::text(&["done"]),
        ],
        |config| {
            config.tool_execution = ToolExecutionMode::Parallel;
            config.tools = vec![
                support::sleeper("slow", Duration::from_millis(60), "slow"),
                support::sleeper("fast", Duration::from_millis(5), "fast"),
            ];
        },
    )
    .await;
    ready.prompt("go").await;
    let events = ready.finish().await;

    // Starts follow source order; ends follow completion order.
    assert_eq!(
        tool_events(&events, "tool_"),
        vec![
            "tool_start:slow",
            "tool_start:fast",
            "tool_end:fast",
            "tool_end:slow"
        ],
        "parallel mode preflights in order and reports ends as they finish"
    );

    // Result messages stay in assistant source order.
    let transcript = ready.harness.snapshot().messages.clone();
    assert_eq!(
        tool_result_texts(&transcript)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>(),
        vec!["slow".to_string(), "fast".to_string()]
    );

    let request = ready.provider.requests();
    assert_eq!(request.len(), 2);
    let total_ms = events
        .iter()
        .filter_map(|event| match event {
            HarnessEvent::Agent(AgentEvent::ToolExecutionEnd { duration_ms, .. }) => *duration_ms,
            _ => None,
        })
        .max()
        .unwrap_or(0);
    assert!(
        total_ms < 110,
        "two 60ms/5ms tools must overlap, measured {total_ms}ms"
    );
}

#[tokio::test]
async fn a_sequential_tool_forces_the_whole_batch_sequential() {
    let ready = start(
        vec![
            TurnScript::tools(vec![
                simple_call("a", "fast"),
                simple_call("b", "picky"),
            ]),
            TurnScript::text(&["done"]),
        ],
        |config| {
            config.tool_execution = ToolExecutionMode::Parallel;
            config.tools = vec![
                support::sleeper("fast", Duration::from_millis(5), "fast"),
                support::sleeper("picky", Duration::from_millis(1), "picky").sequential(),
            ];
        },
    )
    .await;
    ready.prompt("go").await;
    let events = ready.finish().await;
    assert_eq!(
        tool_events(&events, "tool_"),
        vec![
            "tool_start:fast",
            "tool_end:fast",
            "tool_start:picky",
            "tool_end:picky"
        ]
    );
}

#[tokio::test]
async fn unknown_tool_becomes_an_error_result() {
    let ready = start(
        vec![
            TurnScript::tools(vec![simple_call("a", "missing")]),
            TurnScript::text(&["recovered"]),
        ],
        |_| {},
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;

    let transcript = ready.harness.snapshot().messages.clone();
    let results = tool_result_texts(&transcript);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "unknown tool results are errors");
    assert!(results[0].0.contains("not found"));
    // The model still gets a follow-up turn with the error result.
    assert_eq!(
        ready.assistant_messages().pop().map(|m| m.text_content()),
        Some("recovered".to_string())
    );
}

#[tokio::test]
async fn malformed_arguments_are_rejected_before_execution() {
    let ready = start(
        vec![
            TurnScript::tools(vec![call("a", "echo", json!("not-an-object"))]),
            TurnScript::text(&["ok"]),
        ],
        |config| config.tools = vec![TestTool::text("echo", "should not run")],
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;

    let results = tool_result_texts(&ready.harness.snapshot().messages.clone());
    assert!(results[0].1);
    assert!(results[0].0.contains("expected a JSON object"));
}

#[tokio::test]
async fn argument_parse_errors_are_surfaced() {
    let mut broken = call("a", "echo", json!({}));
    broken.arguments_error = Some("unexpected end of JSON".into());
    let ready = start(
        vec![
            TurnScript::tools(vec![broken]),
            TurnScript::text(&["ok"]),
        ],
        |config| config.tools = vec![TestTool::text("echo", "nope")],
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;

    let results = tool_result_texts(&ready.harness.snapshot().messages.clone());
    assert!(results[0].1);
    assert!(results[0].0.contains("unexpected end of JSON"));
}

struct BlockingHook {
    calls: AtomicUsize,
}

#[async_trait]
impl BeforeToolCallHook for BlockingHook {
    async fn before_tool_call(
        &self,
        _context: &BeforeToolCallContext,
        _cancel: CancellationToken,
    ) -> Option<BeforeToolCallResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Some(BeforeToolCallResult::blocked("not allowed"))
    }
}

#[tokio::test]
async fn before_tool_call_can_block_execution() {
    let hook = Arc::new(BlockingHook {
        calls: AtomicUsize::new(0),
    });
    let hooks = AgentHooks {
        before_tool_call: Some(hook.clone()),
        ..AgentHooks::default()
    };
    let ready = start(
        vec![
            TurnScript::tools(vec![simple_call("a", "explode")]),
            TurnScript::text(&["ok"]),
        ],
        |config| {
            config.hooks = hooks;
            config.tools = vec![support::panicking("explode")];
        },
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;

    assert_eq!(hook.calls.load(Ordering::SeqCst), 1);
    let results = tool_result_texts(&ready.harness.snapshot().messages.clone());
    assert!(results[0].1);
    assert_eq!(results[0].0, "not allowed");
}

struct RewritingHook;

#[async_trait]
impl AfterToolCallHook for RewritingHook {
    async fn after_tool_call(
        &self,
        context: &AfterToolCallContext,
        _cancel: CancellationToken,
    ) -> Option<AfterToolCallResult> {
        Some(AfterToolCallResult {
            content: Some(vec![Content::text(format!(
                "rewritten: {}",
                context.result.text_content()
            ))]),
            is_error: Some(false),
            ..AfterToolCallResult::default()
        })
    }
}

#[tokio::test]
async fn after_tool_call_can_rewrite_the_result() {
    let ready = start(
        vec![
            TurnScript::tools(vec![simple_call("a", "echo")]),
            TurnScript::text(&["ok"]),
        ],
        |config| {
            config.hooks = AgentHooks {
                after_tool_call: Some(Arc::new(RewritingHook)),
                ..AgentHooks::default()
            };
            config.tools = vec![TestTool::text("echo", "original")];
        },
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;

    let results = tool_result_texts(&ready.harness.snapshot().messages.clone());
    assert_eq!(results[0].0, "rewritten: original");
}

#[tokio::test]
async fn a_fully_terminating_batch_ends_the_run() {
    let ready = start(
        vec![
            TurnScript::tools(vec![simple_call("a", "stop")]),
            TurnScript::text(&["should never be requested"]),
        ],
        |config| config.tools = vec![support::terminating("stop", "bye")],
    )
    .await;
    ready.prompt("go").await;
    let events = ready.finish().await;

    assert_eq!(ready.provider.requests().len(), 1, "no follow-up request");
    let reason = events
        .iter()
        .find_map(|event| match event {
            HarnessEvent::Agent(AgentEvent::AgentEnd { reason, .. }) => Some(*reason),
            _ => None,
        })
        .expect("agent_end");
    assert_eq!(reason, RunEndReason::Terminated);
}

#[tokio::test]
async fn a_mixed_batch_keeps_going() {
    let ready = start(
        vec![
            TurnScript::tools(vec![
                simple_call("a", "stop"),
                simple_call("b", "keep"),
            ]),
            TurnScript::text(&["continued"]),
        ],
        |config| {
            config.tools = vec![
                support::terminating("stop", "bye"),
                TestTool::text("keep", "still here"),
            ];
        },
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;
    assert_eq!(
        ready.provider.requests().len(),
        2,
        "a mixed batch does not terminate the run"
    );
}

#[tokio::test]
async fn truncated_responses_never_execute_tool_calls() {
    let ready = start(
        vec![
            TurnScript::truncated(vec![simple_call("a", "explode")]),
            TurnScript::text(&["recovered"]),
        ],
        |config| config.tools = vec![support::panicking("explode")],
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;

    let results = tool_result_texts(&ready.harness.snapshot().messages.clone());
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(results[0].0.contains("output token limit"));
}

#[tokio::test]
async fn a_panicking_tool_becomes_an_error_result() {
    let ready = start(
        vec![
            TurnScript::tools(vec![simple_call("a", "explode")]),
            TurnScript::text(&["survived"]),
        ],
        |config| config.tools = vec![support::panicking("explode")],
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;

    let results = tool_result_texts(&ready.harness.snapshot().messages.clone());
    assert!(results[0].1);
    assert!(results[0].0.contains("panicked"));
    assert_eq!(
        ready.assistant_messages().pop().map(|m| m.text_content()),
        Some("survived".to_string())
    );
}

#[tokio::test]
async fn tool_errors_are_sent_back_to_the_model() {
    let ready = start(
        vec![
            TurnScript::tools(vec![simple_call("a", "fails")]),
            TurnScript::text(&["retried"]),
        ],
        |config| {
            config.tools = vec![TestTool::with(
                "fails",
                ToolBehavior::Error("disk full".into()),
            )];
        },
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;

    let results = tool_result_texts(&ready.harness.snapshot().messages.clone());
    assert!(results[0].1);
    assert_eq!(results[0].0, "disk full");

    let last_request = ready.provider.requests().pop().expect("request");
    let tool_result = last_request
        .messages
        .iter()
        .find_map(Message::as_tool_result)
        .expect("tool result in request");
    assert!(tool_result.is_error);
}

#[tokio::test]
async fn tools_receive_their_call_id_and_arguments() {
    struct Recorder {
        seen: Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
    }

    #[async_trait]
    impl Tool for Recorder {
        fn descriptor(&self) -> harness_api::ToolDescriptor {
            harness_api::ToolDescriptor {
                name: "recorder".into(),
                label: "Recorder".into(),
                description: "records".into(),
                parameters: json!({"type": "object"}),
                execution_mode: None,
            }
        }

        async fn execute(&self, ctx: harness_api::ToolCallContext) -> harness_api::ToolResult {
            self.seen
                .lock()
                .unwrap()
                .push((ctx.tool_call_id.clone(), ctx.args.clone()));
            harness_api::ToolResult::text("recorded")
        }
    }

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder: Arc<dyn Tool> = Arc::new(Recorder { seen: seen.clone() });
    let ready = start(
        vec![
            TurnScript::tools(vec![call("call-42", "recorder", json!({"value": "x"}))]),
            TurnScript::text(&["ok"]),
        ],
        |config| config.tools = vec![recorder],
    )
    .await;
    ready.prompt("go").await;
    ready.finish().await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "call-42");
    assert_eq!(seen[0].1, json!({"value": "x"}));
}
