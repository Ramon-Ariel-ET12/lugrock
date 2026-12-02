//! Protocol adapters: request encoding and SSE decoding per wire format.

pub mod chat;
pub mod messages;
pub mod responses;

use std::pin::Pin;

use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use std::collections::BTreeMap;

use harness_api::{CompletionRequest, Message, ProviderError};
use reqwest::RequestBuilder;
use tokio_util::sync::CancellationToken;

/// The effective named prompt sections across a transcript.
///
/// A later system message replaces a section of the same name, and an empty
/// value removes it, exactly as the `SystemMessage` contract documents. This is
/// what keeps a tool-guidance section current after the harness announces a
/// changed tool loadout instead of stacking two versions of it.
#[must_use]
pub fn merged_sections(messages: &[Message]) -> Vec<String> {
    let mut sections: BTreeMap<&str, &str> = BTreeMap::new();
    for message in messages {
        if let Message::System(system) = message {
            for (name, value) in &system.sections {
                if value.trim().is_empty() {
                    sections.remove(name.as_str());
                } else {
                    sections.insert(name.as_str(), value.as_str());
                }
            }
        }
    }
    sections.into_values().map(str::to_string).collect()
}

/// The requested reasoning effort, when the catalog advertises that level for
/// the model.
///
/// The live catalog publishes no per-model reasoning levels, so this returns
/// `None` for every current model: no undocumented parameter is invented.
pub fn advertised_reasoning_effort(request: &CompletionRequest) -> Option<&'static str> {
    if !request.thinking_level.is_enabled() {
        return None;
    }
    let level = request.thinking_level.as_str();
    request
        .model
        .capabilities
        .reasoning_levels
        .iter()
        .any(|advertised| advertised.eq_ignore_ascii_case(level))
        .then_some(level)
}

/// One decoded server-sent event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// Event name (`message`, `content_block_delta`, …); `message` by default.
    pub event: String,
    /// Payload of the `data:` lines, joined.
    pub data: String,
}

impl SseEvent {
    /// True for the `OpenAI` `[DONE]` sentinel.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.data.trim() == "[DONE]"
    }

    /// Parses the payload as JSON.
    pub fn json(&self) -> Result<serde_json::Value, ProviderError> {
        serde_json::from_str(&self.data).map_err(|error| {
            ProviderError::Protocol(format!("could not parse `{}`: {error}", self.data))
        })
    }
}

/// Boxed SSE stream handed to the decoders.
pub type SseStream = Pin<Box<dyn Stream<Item = Result<SseEvent, ProviderError>> + Send>>;

/// Attempts one request may make, including the first.
const MAX_ATTEMPTS: usize = 3;

/// Sends a request and turns the response body into a stream of SSE events.
///
/// Setup is raced against `cancel`, so aborting during connect or while waiting
/// for headers does not wait for the provider. Transient failures documented as
/// retryable (a transport connect error, 429 and 5xx) are retried with backoff
/// before any body is consumed; a request the provider rejected is never resent.
/// A non-2xx response is parsed with both known error envelopes and returned as
/// a classified setup error.
pub async fn open_sse<F>(make: F, cancel: &CancellationToken) -> Result<SseStream, ProviderError>
where
    F: Fn() -> RequestBuilder,
{
    let mut attempt = 0;
    loop {
        let response = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            response = make().send() => response,
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                let transient = error.is_connect() || error.is_timeout();
                if transient && attempt + 1 < MAX_ATTEMPTS {
                    wait(crate::provider::retry_delay(attempt, None), cancel).await?;
                    attempt += 1;
                    continue;
                }
                return Err(ProviderError::Transport(error.to_string()));
            }
        };

        let status = response.status();
        if status.is_success() {
            let stream = response
                .bytes_stream()
                .eventsource()
                .filter_map(|item| async move {
                    match item {
                        Ok(event) => Some(Ok(SseEvent {
                            event: event.event,
                            data: event.data,
                        })),
                        Err(error) => Some(Err(ProviderError::Protocol(error.to_string()))),
                    }
                });
            return Ok(Box::pin(stream));
        }

        let retry_after = retry_after(response.headers());
        let body = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            body = response.text() => body.unwrap_or_default(),
        };
        if crate::error::retryable_status(status.as_u16()) && attempt + 1 < MAX_ATTEMPTS {
            wait(crate::provider::retry_delay(attempt, retry_after), cancel).await?;
            attempt += 1;
            continue;
        }
        let mut error = crate::error::from_response(status.as_u16(), &body);
        if let ProviderError::RateLimited { retry_after_ms, .. } = &mut error {
            *retry_after_ms = retry_after.and_then(|delay| u64::try_from(delay.as_millis()).ok());
        }
        return Err(error);
    }
}

/// Parses a `Retry-After` header in seconds form.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<std::time::Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(std::time::Duration::from_secs)
}

/// Sleeps, unless the request is cancelled first.
async fn wait(delay: std::time::Duration, cancel: &CancellationToken) -> Result<(), ProviderError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ProviderError::Cancelled),
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

/// Reads a string field, treating JSON null as absent.
#[must_use]
pub fn field_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(serde_json::Value::as_str)
}

/// Reads a boolean field.
#[must_use]
pub fn field_bool(value: &serde_json::Value, key: &str) -> Option<bool> {
    value.get(key).and_then(serde_json::Value::as_bool)
}

/// Reads a `u64` field.
#[must_use]
pub fn field_u64(value: &serde_json::Value, key: &str) -> Option<u64> {
    value.get(key).and_then(serde_json::Value::as_u64)
}

/// Reads an object field.
#[must_use]
pub fn field_object<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    value.get(key).filter(|value| value.is_object())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn done_sentinel_is_recognised() {
        let event = SseEvent {
            event: "message".into(),
            data: "[DONE]".into(),
        };
        assert!(event.is_done());
    }

    #[test]
    fn sections_merge_by_name_with_the_last_one_winning() {
        let mut first = harness_api::SystemMessage::text("prompt", 0);
        first
            .sections
            .insert("tools".into(), "old tool guidance".into());
        first.sections.insert("style".into(), "terse".into());
        let mut second = harness_api::SystemMessage::text("", 1);
        second
            .sections
            .insert("tools".into(), "new tool guidance".into());
        let messages = vec![
            harness_api::Message::System(first),
            harness_api::Message::user_text("go"),
            harness_api::Message::System(second),
        ];

        let sections = merged_sections(&messages);
        assert_eq!(sections.len(), 2, "one copy per name");
        assert!(sections.contains(&"new tool guidance".to_string()));
        assert!(!sections.iter().any(|s| s.contains("old tool")));
        assert!(sections.contains(&"terse".to_string()));
    }

    #[test]
    fn an_empty_section_value_removes_the_section() {
        let mut first = harness_api::SystemMessage::text("prompt", 0);
        first.sections.insert("tools".into(), "guidance".into());
        let mut second = harness_api::SystemMessage::text("", 1);
        second.sections.insert("tools".into(), "   ".into());
        let messages = vec![
            harness_api::Message::System(first),
            harness_api::Message::System(second),
        ];
        assert!(merged_sections(&messages).is_empty());
    }

    #[test]
    fn field_helpers_treat_null_as_absent() {
        let value = json!({"a": "x", "b": true, "c": 7, "d": null});
        assert_eq!(field_str(&value, "a"), Some("x"));
        assert_eq!(field_str(&value, "d"), None);
        assert_eq!(field_bool(&value, "b"), Some(true));
        assert_eq!(field_u64(&value, "c"), Some(7));
        assert!(field_object(&value, "a").is_none());
    }
}
