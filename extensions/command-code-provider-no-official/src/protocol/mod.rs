//! Protocol adapters: request encoding and SSE decoding per wire format.

pub mod chat;
pub mod messages;
pub mod responses;

use std::pin::Pin;

use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use harness_api::ProviderError;
use reqwest::RequestBuilder;
use tokio_util::sync::CancellationToken;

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

/// Sends a request and turns the response body into a stream of SSE events.
///
/// Setup is raced against `cancel`, so aborting during connect or while waiting
/// for headers does not wait for the provider. A non-2xx response is parsed
/// with both known error envelopes and returned as a setup error.
pub async fn open_sse(
    builder: RequestBuilder,
    cancel: &CancellationToken,
) -> Result<SseStream, ProviderError> {
    let response = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ProviderError::Cancelled),
        response = builder.send() => {
            response.map_err(|error| ProviderError::Transport(error.to_string()))?
        }
    };

    let status = response.status();
    if !status.is_success() {
        let body = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            body = response.text() => body.unwrap_or_default(),
        };
        return Err(crate::error::from_response(status.as_u16(), &body));
    }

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
    Ok(Box::pin(stream))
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
    fn field_helpers_treat_null_as_absent() {
        let value = json!({"a": "x", "b": true, "c": 7, "d": null});
        assert_eq!(field_str(&value, "a"), Some("x"));
        assert_eq!(field_str(&value, "d"), None);
        assert_eq!(field_bool(&value, "b"), Some(true));
        assert_eq!(field_u64(&value, "c"), Some(7));
        assert!(field_object(&value, "a").is_none());
    }
}
