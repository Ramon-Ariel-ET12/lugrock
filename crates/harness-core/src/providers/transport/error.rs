//! Error envelopes and the HTTP status table shared by HTTP providers.
//!
//! A provider answers an error with one of a few shapes: the route-level
//! `OpenAI` envelope, the Anthropic envelope, or a gateway envelope that adds a
//! numeric status. [`parse_error_body`] handles all of them tolerantly, and
//! [`classify`] maps the status onto a typed [`ProviderError`] so the runtime can
//! tell an auth failure from a rate limit without matching on English text.
//!
//! Vendor rules stay in the provider. Two examples that belong to a vendor and
//! not here: a status that maps to a vendor-specific failure (for instance a
//! zero-data-retention refusal), and a documented body limit that the provider
//! wants spelled out in the message of a
//! [`ProviderError::RequestTooLarge`].

use crate::api::ProviderError;

/// A parsed error body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ErrorBody {
    /// Provider error code (`unsupported_model`, `overloaded_error`, …).
    pub code: Option<String>,
    /// Human-readable message.
    pub message: String,
}

/// Extracts message and code from any of the known envelopes.
///
/// Every shape carries an `error` object: the route-level ones put the code in
/// `code` (`OpenAI`) or `type` (Anthropic), the gateway one in `code`. One
/// tolerant parser handles them all, and a non-JSON body falls back to a trimmed
/// excerpt so the user still sees what the endpoint said.
#[must_use]
pub fn parse_error_body(body: &str) -> ErrorBody {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return ErrorBody {
            code: None,
            message: excerpt(body),
        };
    };

    if let Some(error) = value.get("error").filter(|error| error.is_object()) {
        let code = error
            .get("code")
            .and_then(serde_json::Value::as_str)
            .or_else(|| error.get("type").and_then(serde_json::Value::as_str))
            .map(str::to_string);
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map_or_else(|| "request rejected".to_string(), str::to_string);
        return ErrorBody { code, message };
    }

    ErrorBody {
        code: None,
        message: excerpt(body),
    }
}

fn excerpt(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "empty error body".to_string();
    }
    if trimmed.len() > 400 {
        // Cut on a character boundary so a multi-byte body cannot panic.
        let mut end = 400;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        return format!("{}…", &trimmed[..end]);
    }
    trimmed.to_string()
}

/// True for statuses the documented APIs say to retry with backoff.
///
/// A rate limit and the upstream-availability answers (502/503) are raised
/// before the request is billed; a 5xx is the same class of transient failure. A
/// 4xx describing the request itself is never retried.
#[must_use]
pub fn retryable_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504) || (500..600).contains(&status)
}

/// Maps a failed response onto a classified provider error.
#[must_use]
pub fn classify(status: u16, parsed: &ErrorBody) -> ProviderError {
    let message = parsed.message.clone();
    let code = parsed.code.clone();
    match status {
        401 => ProviderError::Auth { message },
        403 => ProviderError::PermissionDenied {
            status,
            code,
            message,
        },
        400 | 422 => ProviderError::InvalidRequest {
            status,
            code,
            message,
        },
        413 => ProviderError::RequestTooLarge { message },
        429 => ProviderError::RateLimited {
            retry_after_ms: None,
            message,
        },
        _ => ProviderError::Http {
            status,
            message,
            code,
        },
    }
}

/// Parses and classifies one failed response in a single step.
///
/// This is the path [`crate::providers::transport::sse::open_sse`] takes. A provider that refines one
/// status for itself calls [`parse_error_body`] and [`classify`] separately, so
/// its vendor rule sits next to the reason it exists.
#[must_use]
pub fn from_response(status: u16, body: &str) -> ProviderError {
    classify(status, &parse_error_body(body))
}

/// Parses a body and lets the caller decide before the shared table runs.
///
/// A provider that owns one status passes a closure; returning `Some` short
/// circuits the shared classification, returning `None` falls back to it. The
/// order is deliberate: the vendor rule is the more specific one, so it must be
/// able to override a generic mapping without the shared table growing a case
/// only one provider needs.
pub fn classify_with<F>(status: u16, body: &str, vendor: F) -> ProviderError
where
    F: FnOnce(u16, &ErrorBody) -> Option<ProviderError>,
{
    let parsed = parse_error_body(body);
    match vendor(status, &parsed) {
        Some(error) => error,
        None => classify(status, &parsed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_route_level_openai_envelope() {
        let body = r#"{"error":{"message":"Model \"x\" is not supported on this endpoint.","type":"invalid_request_error","param":"model","code":"unsupported_model"}}"#;
        let parsed = parse_error_body(body);
        assert_eq!(parsed.code.as_deref(), Some("unsupported_model"));
        assert!(parsed.message.contains("not supported"));
    }

    #[test]
    fn parses_gateway_envelope() {
        let body = r#"{"success":false,"error":{"code":"UNAUTHORIZED","status":401,"message":"Invalid 'Authorization' header or token.","docs":"https://example.invalid/errors"}}"#;
        let parsed = parse_error_body(body);
        assert_eq!(parsed.code.as_deref(), Some("UNAUTHORIZED"));
        assert!(parsed.message.contains("Invalid"));
    }

    #[test]
    fn parses_anthropic_envelope() {
        let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        let parsed = parse_error_body(body);
        assert_eq!(parsed.code.as_deref(), Some("overloaded_error"));
        assert_eq!(parsed.message, "Overloaded");
    }

    #[test]
    fn falls_back_to_an_excerpt() {
        let parsed = parse_error_body("upstream blew up");
        assert_eq!(parsed.message, "upstream blew up");
        assert!(parsed.code.is_none());
        assert_eq!(parse_error_body("  ").message, "empty error body");
    }

    #[test]
    fn a_long_multibyte_body_is_cut_on_a_character_boundary() {
        let body = "é".repeat(500);
        let parsed = parse_error_body(&body);
        assert!(parsed.message.ends_with('…'));
        assert!(parsed.message.chars().count() <= 401);
    }

    #[test]
    fn classifies_the_documented_statuses() {
        assert!(matches!(
            from_response(401, r#"{"error":{"message":"nope"}}"#),
            ProviderError::Auth { .. }
        ));
        assert!(matches!(
            from_response(
                403,
                r#"{"error":{"code":"upgrade_required","message":"add credits"}}"#
            ),
            ProviderError::PermissionDenied {
                status: 403,
                code: Some(_),
                ..
            }
        ));
        assert!(matches!(
            from_response(
                400,
                r#"{"error":{"code":"invalid_request_error","message":"wrong route"}}"#
            ),
            ProviderError::InvalidRequest { status: 400, .. }
        ));
        assert!(matches!(
            from_response(413, r#"{"error":{"message":"request too large"}}"#),
            ProviderError::RequestTooLarge { .. }
        ));
        assert!(matches!(
            from_response(429, r#"{"error":{"message":"slow down"}}"#),
            ProviderError::RateLimited { .. }
        ));
        assert!(matches!(
            from_response(
                503,
                r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#
            ),
            ProviderError::Http { status: 503, .. }
        ));
    }

    #[test]
    fn a_vendor_rule_can_override_one_status() {
        let body = r#"{"error":{"code":"vendor_specific","message":"nope"}}"#;
        let overridden = classify_with(422, body, |status, parsed| {
            (status == 422).then(|| ProviderError::Other(parsed.message.clone()))
        });
        assert!(matches!(overridden, ProviderError::Other(text) if text == "nope"));

        let untouched = classify_with(400, body, |status, _| {
            (status == 422).then_some(ProviderError::Cancelled)
        });
        assert!(matches!(untouched, ProviderError::InvalidRequest { .. }));
    }

    #[test]
    fn only_transient_statuses_are_retried() {
        for status in [429, 500, 502, 503, 504] {
            assert!(retryable_status(status), "{status} should retry");
        }
        for status in [400, 401, 403, 413, 422] {
            assert!(!retryable_status(status), "{status} must not retry");
        }
    }
}
