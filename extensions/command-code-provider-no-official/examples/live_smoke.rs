//! Live smoke test against the real Command Code API.
//!
//! Frugal by design: one catalog fetch and one streaming request per route, on a
//! model the catalog marks free. Refuses to run when no verified-free model is
//! available, so a paid request can never be triggered by accident.
//!
//! ```bash
//! cargo run -p command-code-provider-no-official --example live_smoke
//! ```
//!
//! The key is read from the environment, or from `.env` in the working
//! directory, and is never printed.

use std::time::Duration;

use command_code_provider_no_official::config::Config;
use command_code_provider_no_official::provider::CommandCodeProvider;
use futures::StreamExt;
use harness_api::{
    CompletionRequest, CostClass, Message, ModelInfo, Provider, ProviderEvent, ProviderStream,
    ThinkingLevel,
};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Loads `.env` if present; the value is never printed.
    let _ = dotenvy::dotenv();
    let config = Config::from_env()?;
    println!("catalog: {}", config.models_url);

    let provider = CommandCodeProvider::load(config.clone()).await?;
    let selected = provider
        .selected_model()
        .cloned()
        .ok_or("no verifiably free model in the catalog")?;
    let model = provider
        .catalog()
        .iter()
        .find(|model| model.id == selected)
        .cloned()
        .ok_or("selected model missing from the catalog")?;

    println!(
        "catalog: {} models, {} verified free",
        provider.catalog().len(),
        provider
            .catalog()
            .iter()
            .filter(|model| model.cost_class == CostClass::VerifiedFree)
            .count()
    );
    println!(
        "model: {} ({}) context={} route={} cost_class={:?}",
        model.id.model,
        model.display_name,
        model.context_window,
        model.api_format,
        model.cost_class
    );
    if model.cost_class != CostClass::VerifiedFree {
        let allow_paid = std::env::var("CMD_ALLOW_PAID").ok().as_deref() == Some("1");
        if !allow_paid {
            return Err(
                "refusing to send a live request to a model that is not verifiably free \
                 (set CMD_ALLOW_PAID=1 to override)"
                    .into(),
            );
        }
        eprintln!("paid request allowed by CMD_ALLOW_PAID=1: this call bills at the model rate");
    }

    let text = stream_once(&provider, &model, model.api_format.clone()).await?;
    println!("chat stream: {text:?}");

    // A model may advertise several routes; validate another one on request.
    if std::env::args().any(|argument| argument == "--responses")
        && model.api_format != harness_api::ApiFormat::OpenAiResponses
    {
        let responses = harness_api::ApiFormat::OpenAiResponses;
        let text = stream_once(&provider, &model, responses).await?;
        println!("responses stream: {text:?}");
    }
    if std::env::args().any(|argument| argument == "--messages")
        && model.api_format != harness_api::ApiFormat::AnthropicMessages
    {
        let messages = harness_api::ApiFormat::AnthropicMessages;
        let text = stream_once(&provider, &model, messages).await?;
        println!("messages stream: {text:?}");
    }

    Ok(())
}

async fn stream_once(
    provider: &CommandCodeProvider,
    model: &ModelInfo,
    api_format: harness_api::ApiFormat,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut info = model.clone();
    info.api_format = api_format;
    let request = CompletionRequest {
        model: info,
        messages: vec![Message::user_text("Reply with exactly: HARNESS_OK")],
        tools: Vec::new(),
        thinking_level: ThinkingLevel::Off,
        max_output_tokens: Some(256),
        session_id: None,
    };
    let started = std::time::Instant::now();
    let stream = provider.stream(request, CancellationToken::new()).await?;
    let mut events = 0usize;
    let text = collect(stream, &mut events).await;
    let elapsed = started.elapsed();

    println!("  {events} provider events in {}ms", elapsed.as_millis());
    assert!(elapsed < Duration::from_secs(120));
    Ok(text)
}

async fn collect(mut stream: ProviderStream, events: &mut usize) -> String {
    let mut text = String::new();
    let mut usage = harness_api::Usage::default();
    let mut message = String::new();
    while let Some(event) = stream.next().await {
        *events += 1;
        match event {
            ProviderEvent::Done {
                message: final_message,
            } => {
                usage = final_message.usage;
                message = format!("{:?}", final_message.stop_reason);
                text = final_message.text_content();
            }
            ProviderEvent::Error { message: error } => {
                message = format!("{:?}", error.stop_reason);
                text = error.error_message.clone().unwrap_or_default();
            }
            ProviderEvent::BlockDelta {
                kind: harness_api::BlockKind::Text,
                delta,
                ..
            } => text.push_str(&delta),
            _ => {}
        }
    }
    println!(
        "usage input={} output={} cache_read={} cache_write={:?} total={} stop={message}",
        usage.input, usage.output, usage.cache_read, usage.cache_write, usage.total_tokens
    );
    assert_ne!(usage.total_tokens, 0, "the provider must report usage");
    assert!(
        !message.contains("Error") && !message.contains("Aborted"),
        "stream ended in {message}"
    );
    assert!(!text.is_empty(), "the model produced no text");
    text
}
