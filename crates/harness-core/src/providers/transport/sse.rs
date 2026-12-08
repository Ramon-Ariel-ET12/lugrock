//! Server-sent events: the transport every streaming HTTP protocol shares.
//!
//! [`open_sse`] sends one request and hands back the response body as a stream
//! of decoded events. It owns the parts that are true of any provider:
//!
//! * **Cancellation during setup.** Aborting while connecting or waiting for
//!   headers returns [`crate::api::ProviderError::Cancelled`] instead of waiting
//!   for the provider.
//! * **A bounded retry budget.** A connect or timeout failure and the statuses
//!   that are safe to retry (429 and 5xx) are retried with backoff, honouring a
//!   `Retry-After` hint but never for longer than one cap. A request the provider
//!   rejected is never resent.
//! * **Classification, not text matching.** A non-2xx answer is parsed with the
//!   known error envelopes and returned as a typed
//!   [`crate::api::ProviderError`] through [`crate::providers::transport::error::classify`].

use std::pin::Pin;

use crate::api::ProviderError;
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use reqwest::RequestBuilder;
use tokio_util::sync::CancellationToken;

/// Attempts one request may make, including the first.
pub const MAX_ATTEMPTS: usize = 3;

/// Longest delay a `Retry-After` header may impose inside one request.
pub const MAX_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// Backoff before the first retry.
pub const FIRST_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);

/// Backoff before every retry after the first.
pub const NEXT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(750);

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

/// Boxed SSE stream handed to a protocol decoder.
pub type SseStream = Pin<Box<dyn Stream<Item = Result<SseEvent, ProviderError>> + Send>>;

/// The delay before one retry, honouring a `Retry-After` hint within bounds.
#[must_use]
pub fn retry_delay(
    attempt: usize,
    retry_after: Option<std::time::Duration>,
) -> std::time::Duration {
    let backoff = if attempt == 0 {
        FIRST_BACKOFF
    } else {
        NEXT_BACKOFF
    };
    retry_after.map_or(backoff, |after| after.min(MAX_RETRY_AFTER))
}

/// Sends a request and turns the response body into a stream of SSE events.
///
/// Setup is raced against `cancel`, so aborting during connect or while waiting
/// for headers does not wait for the provider. Transient failures documented as
/// retryable (a transport connect error, 429 and 5xx) are retried with backoff
/// before any body is consumed; a request the provider rejected is never resent.
///
/// The caller keeps its vendor policy: `make` builds the request with whatever
/// headers and body the provider documents, and a status the provider refines
/// itself can be checked on the returned error.
pub async fn open_sse<F>(make: F, cancel: &CancellationToken) -> Result<SseStream, ProviderError>
where
    F: Fn() -> RequestBuilder,
{
    open_sse_with(
        make,
        cancel,
        crate::providers::transport::error::from_response,
    )
    .await
}

/// [`open_sse`] with the provider's own failure classifier.
///
/// A provider that owns one status (a vendor-specific refusal code, a body limit
/// spelled out in its own words) passes [`crate::providers::transport::error::classify_with`] here. The
/// retry decision stays shared: only the statuses in
/// [`crate::providers::transport::error::retryable_status`] are ever resent, so a vendor rule cannot
/// make the transport retry something it must not.
pub async fn open_sse_with<F, C>(
    make: F,
    cancel: &CancellationToken,
    classify: C,
) -> Result<SseStream, ProviderError>
where
    F: Fn() -> RequestBuilder,
    C: Fn(u16, &str) -> ProviderError,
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
                    wait(retry_delay(attempt, None), cancel).await?;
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
        if crate::providers::transport::error::retryable_status(status.as_u16())
            && attempt + 1 < MAX_ATTEMPTS
        {
            wait(retry_delay(attempt, retry_after), cancel).await?;
            attempt += 1;
            continue;
        }
        let mut error = classify(status.as_u16(), &body);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn done_sentinel_is_recognised() {
        let event = SseEvent {
            event: "message".into(),
            data: "[DONE]".into(),
        };
        assert!(event.is_done());
        let other = SseEvent {
            event: "message".into(),
            data: "{\"a\":1}".into(),
        };
        assert!(!other.is_done());
        assert_eq!(other.json().expect("parses")["a"], 1);
    }

    #[test]
    fn retry_backoff_is_bounded_by_the_hint_and_the_cap() {
        assert_eq!(retry_delay(0, None), FIRST_BACKOFF);
        assert_eq!(retry_delay(1, None), NEXT_BACKOFF);
        assert_eq!(retry_delay(2, None), NEXT_BACKOFF);
        assert_eq!(
            retry_delay(0, Some(std::time::Duration::from_secs(60))),
            MAX_RETRY_AFTER,
            "a long hint is capped"
        );
        assert_eq!(
            retry_delay(1, Some(std::time::Duration::from_millis(10))),
            std::time::Duration::from_millis(10),
            "a short hint is honoured"
        );
    }

    #[test]
    fn an_invalid_payload_is_a_protocol_error() {
        let event = SseEvent {
            event: "message".into(),
            data: "not json".into(),
        };
        assert!(matches!(event.json(), Err(ProviderError::Protocol(_))));
    }
}
