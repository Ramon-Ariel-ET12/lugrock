//! Transport tests over real HTTP with a wiremock gateway.
//!
//! These belong to the shared layer rather than to any provider: retry, backoff,
//! `Retry-After`, cancellation during setup and error classification are the same
//! questions for every HTTP provider, so they are answered once, here.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::StreamExt;
use harness_core::api::ProviderError;
use harness_core::providers::transport::sse::{open_sse, open_sse_with};
use harness_core::providers::transport::{classify_with, error::parse_error_body};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// Answers like a mock source that can be asked how often it was called.
struct ScriptedResponse {
    calls: Arc<AtomicUsize>,
    responses: Vec<ResponseTemplate>,
    fail_first: bool,
}

impl Respond for ScriptedResponse {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        self.responses
            .get(index)
            .or_else(|| self.responses.last())
            .cloned()
            .map_or_else(
                || ResponseTemplate::new(500),
                |response| {
                    if self.fail_first && index == 0 {
                        ResponseTemplate::new(500)
                    } else {
                        response
                    }
                },
            )
    }
}

/// Unwraps a setup failure without requiring `Debug` on the stream.
fn setup_error(
    result: Result<harness_core::providers::transport::SseStream, ProviderError>,
) -> ProviderError {
    match result {
        Ok(_) => panic!("expected a setup failure"),
        Err(error) => error,
    }
}

fn sse_body() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string("data: {\"a\":1}\n\ndata: [DONE]\n\n")
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().build().expect("test client")
}

#[tokio::test]
async fn a_successful_stream_is_decoded() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/stream"))
        .respond_with(sse_body())
        .mount(&server)
        .await;

    let client = client();
    let url = format!("{}/stream", server.uri());
    let events = open_sse(|| client.post(&url), &CancellationToken::new())
        .await
        .expect("stream starts");
    let collected = events.collect::<Vec<_>>().await;
    assert_eq!(collected.len(), 2);
    let first = collected[0].as_ref().expect("decodes");
    assert_eq!(first.data, "{\"a\":1}");
    assert!(collected[1].as_ref().expect("decodes").is_done());
}

#[tokio::test]
async fn a_rate_limit_is_retried_with_the_hint_and_then_succeeds() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/stream"))
        .respond_with(ScriptedResponse {
            calls: calls.clone(),
            responses: vec![
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "0")
                    .set_body_string(r#"{"error":{"message":"slow down"}}"#),
                sse_body(),
            ],
            fail_first: false,
        })
        .mount(&server)
        .await;

    let client = client();
    let url = format!("{}/stream", server.uri());
    let events = open_sse(|| client.post(&url), &CancellationToken::new())
        .await
        .expect("retry succeeds");
    assert!(!events.collect::<Vec<_>>().await.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 2, "one retry");
}

#[tokio::test]
async fn a_rejected_request_is_not_retried() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/stream"))
        .respond_with(ScriptedResponse {
            calls: calls.clone(),
            responses: vec![ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": {"code": "invalid_request_error", "message": "wrong route"}
            }))],
            fail_first: false,
        })
        .mount(&server)
        .await;

    let client = client();
    let url = format!("{}/stream", server.uri());
    let error = setup_error(open_sse(|| client.post(&url), &CancellationToken::new()).await);
    assert!(matches!(
        error,
        ProviderError::InvalidRequest { status: 400, .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "never resent");
}

#[tokio::test]
async fn an_exhausted_retry_budget_surfaces_the_classified_error() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/stream"))
        .respond_with(ScriptedResponse {
            calls: calls.clone(),
            responses: vec![
                ResponseTemplate::new(503)
                    .insert_header("retry-after", "0")
                    .set_body_string(
                        r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                    ),
            ],
            fail_first: false,
        })
        .mount(&server)
        .await;

    let client = client();
    let url = format!("{}/stream", server.uri());
    let error = setup_error(open_sse(|| client.post(&url), &CancellationToken::new()).await);
    assert!(matches!(error, ProviderError::Http { status: 503, .. }));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        harness_core::providers::transport::MAX_ATTEMPTS,
        "the budget is bounded"
    );
}

/// The backoff is a real wait in production, so the test drives a paused clock:
/// the assertions are about the policy, not about how long the suite takes.
#[tokio::test(start_paused = true)]
async fn an_exhausted_rate_limit_keeps_the_retry_hint() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/stream"))
        .respond_with(ScriptedResponse {
            calls: calls.clone(),
            responses: vec![
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "2")
                    .set_body_string(r#"{"error":{"message":"slow down"}}"#),
            ],
            fail_first: false,
        })
        .mount(&server)
        .await;

    let client = client();
    let url = format!("{}/stream", server.uri());
    // The clock is paused, so the retries' waits cost no wall clock. What the test
    // asserts is the *policy*: the surfaced hint is the provider's, and the retry
    // count stayed within the bounded budget (three attempts, two waits).
    let started = std::time::Instant::now();
    let error = setup_error(open_sse(|| client.post(&url), &CancellationToken::new()).await);
    match error {
        ProviderError::RateLimited { retry_after_ms, .. } => {
            assert_eq!(retry_after_ms, Some(2_000), "the hint is preserved");
        }
        other => panic!("expected a rate limit, got {other:?}"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        harness_core::providers::transport::MAX_ATTEMPTS,
        "the retry budget is bounded"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the waits were virtual, not real: {:?}",
        started.elapsed()
    );
}

/// A hint under the cap is honoured exactly, and the retry happens after it.
#[tokio::test(start_paused = true)]
async fn a_short_retry_hint_is_waited_out() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/stream"))
        .respond_with(ScriptedResponse {
            calls: calls.clone(),
            responses: vec![
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "1")
                    .set_body_string(r#"{"error":{"message":"slow down"}}"#),
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("data: [DONE]\n\n"),
            ],
            fail_first: false,
        })
        .mount(&server)
        .await;

    let client = client();
    let url = format!("{}/stream", server.uri());
    let started = tokio::time::Instant::now();
    let stream = open_sse(|| client.post(&url), &CancellationToken::new())
        .await
        .expect("the retry succeeds");
    drop(stream);
    assert_eq!(calls.load(Ordering::SeqCst), 2, "one retry, then success");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(1),
        "the hint was waited out on the paused clock: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn cancellation_during_connect_returns_cancelled() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/stream"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_secs(30))
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let client = client();
    let url = format!("{}/stream", server.uri());
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        token.cancel();
    });
    // The timeout turns a regression into a failure instead of a stalled suite.
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        open_sse(|| client.post(&url), &cancel),
    )
    .await
    .expect("cancellation must not hang the connect");
    assert!(matches!(setup_error(error), ProviderError::Cancelled));
}

#[tokio::test]
async fn a_vendor_classifier_sees_the_failed_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/stream"))
        .respond_with(ResponseTemplate::new(422).set_body_json(serde_json::json!({
            "error": {"code": "vendor_specific_refusal", "message": "no upstream"}
        })))
        .mount(&server)
        .await;

    let client = client();
    let url = format!("{}/stream", server.uri());
    let error = setup_error(
        open_sse_with(
            || client.post(&url),
            &CancellationToken::new(),
            |status, body| {
                classify_with(status, body, |status, parsed| {
                    (parsed.code.as_deref() == Some("vendor_specific_refusal")).then(|| {
                        ProviderError::Refused {
                            code: parsed.code.clone(),
                            model: None,
                            message: format!("{status}: {}", parsed.message),
                        }
                    })
                })
            },
        )
        .await,
    );
    match error {
        ProviderError::Refused { code, message, .. } => {
            assert!(message.contains("no upstream"));
            assert_eq!(code.as_deref(), Some("vendor_specific_refusal"));
        }
        other => panic!("expected the vendor classification, got {other:?}"),
    }
}

#[tokio::test]
async fn a_vendor_classifier_does_not_change_the_retry_policy() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/stream"))
        .respond_with(ScriptedResponse {
            calls: calls.clone(),
            responses: vec![ResponseTemplate::new(400).set_body_string("bad")],
            fail_first: false,
        })
        .mount(&server)
        .await;

    let client = client();
    let url = format!("{}/stream", server.uri());
    let _ = setup_error(
        open_sse_with(
            || client.post(&url),
            &CancellationToken::new(),
            |_, _| ProviderError::Cancelled,
        )
        .await,
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a 400 is still never retried"
    );
}

#[test]
fn a_classifier_can_read_the_parsed_code() {
    let parsed = parse_error_body(r#"{"error":{"code":"x","message":"why"}}"#);
    assert_eq!(parsed.code.as_deref(), Some("x"));
    assert_eq!(parsed.message, "why");
}
