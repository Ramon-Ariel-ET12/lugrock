//! Optional live integration test against the Command Code Provider API.
//!
//! It is a no-op unless `CMD_LIVE_TEST=1` **and** a key is configured, so the
//! normal `cargo test --workspace` never touches the network:
//!
//! ```bash
//! CMD_LIVE_TEST=1 CMD_API_KEY=... cargo test -p command-code-provider-no-official --test live
//! ```
//!
//! The key is read from the environment or `.env`; it is never printed. A free
//! model is used when the catalog offers one, so the test cannot spend money. An
//! exhausted free quota is reported as a skip, not as a protocol failure.

use command_code_provider_no_official::config::Config;
use command_code_provider_no_official::provider::CommandCodeProvider;
use futures::StreamExt;
use harness_sdk::{
    ApiFormat, CompletionRequest, CostClass, Message, Provider, ProviderEvent, ThinkingLevel,
};
use tokio_util::sync::CancellationToken;

fn enabled() -> bool {
    std::env::var("CMD_LIVE_TEST").as_deref() == Ok("1")
        && (std::env::var("CMD_API_KEY").is_ok() || std::env::var("COMMAND_CODE_API_KEY").is_ok())
}

#[tokio::test]
async fn live_catalog_is_routable_and_a_free_model_streams() {
    // `.env` is loaded before the gate so a configured key is enough to opt in.
    let _ = dotenvy::dotenv();
    if !enabled() {
        eprintln!("skipping the live test: set CMD_LIVE_TEST=1 and CMD_API_KEY to run it");
        return;
    }
    let config = Config::from_env().expect("configuration from the environment");
    let provider = CommandCodeProvider::load(config)
        .await
        .expect("catalog loads");

    let models = provider.catalog();
    assert!(!models.is_empty(), "the live catalog is not empty");
    assert!(
        models
            .iter()
            .all(|model| !model.id.model.is_empty() && model.context_window > 0),
        "every model carries an id and a context window"
    );
    assert!(
        models
            .iter()
            .all(|model| model.api_format != ApiFormat::Other(String::new())),
        "every model has a known preferred protocol"
    );

    let Some(model) = models
        .iter()
        .find(|model| model.cost_class == CostClass::VerifiedFree)
    else {
        eprintln!("skipping the stream: the catalog offers no verified-free model");
        return;
    };
    let request = CompletionRequest {
        model: model.clone(),
        messages: vec![Message::user_text("Reply with exactly: HARNESS_OK")],
        tools: Vec::new(),
        thinking_level: ThinkingLevel::Off,
        max_output_tokens: Some(64),
        session_id: None,
    };
    let stream = match provider.stream(request, CancellationToken::new()).await {
        Ok(stream) => stream,
        Err(harness_sdk::ProviderError::RateLimited { .. }) => {
            eprintln!("skipping the stream: the free quota is exhausted");
            return;
        }
        Err(error) => panic!("the live request could not start: {error}"),
    };
    let events = stream.collect::<Vec<_>>().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ProviderEvent::Done { .. })),
        "the live stream reaches a terminal Done event"
    );
}
