//! Error envelope parsing for the three wire formats Command Code answers on.
//!
//! Two envelopes exist in the wild: the route-level OpenAI/Anthropic shapes and
//! a gateway shape (`{"success":false,"error":{code,status,message,docs}}`).
//! Both are parsed here and mapped onto the classified [`ProviderError`]
//! variants by [`from_response`].

use harness_api::ProviderError;

/// A parsed error body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ErrorBody {
    /// Provider error code (`unsupported_model`, `cmd_zdr_no_providers`, …).
    pub code: Option<String>,
    /// Human-readable message.
    pub message: String,
}

/// Extracts message and code from any of the envelopes.
///
/// All three shapes carry an `error` object: the route-level ones put the code
/// in `code` (`OpenAI`) or `type` (Anthropic), the gateway one in `code`. A single
/// tolerant parser handles them, and a non-JSON body falls back to a trimmed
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
        return format!("{}…", &trimmed[..400]);
    }
    trimmed.to_string()
}

/// True for statuses the documented API says to retry with backoff.
///
/// A rate limit and the upstream-availability answers (502/503) are raised
/// before the request is billed; a 5xx is the same class of transient failure.
/// A 4xx describing the request itself is never retried.
#[must_use]
pub fn retryable_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504) || (500..600).contains(&status)
}

/// Maps a failed response onto a classified provider error.
#[must_use]
pub fn from_response(status: u16, body: &str) -> ProviderError {
    let parsed = parse_error_body(body);
    match status {
        401 => ProviderError::Auth {
            message: parsed.message,
        },
        403 => ProviderError::PermissionDenied {
            status,
            code: parsed.code,
            message: parsed.message,
        },
        422 if parsed.code.as_deref() == Some("cmd_zdr_no_providers") => {
            ProviderError::ZdrUnavailable {
                model: None,
                message: parsed.message,
            }
        }
        400 | 422 => ProviderError::InvalidRequest {
            status,
            code: parsed.code,
            message: parsed.message,
        },
        413 => ProviderError::RequestTooLarge {
            message: format!(
                "{} (the documented limit is 32 MiB; drop earlier images or compact the transcript)",
                parsed.message
            ),
        },
        429 => ProviderError::RateLimited {
            retry_after_ms: None,
            message: parsed.message,
        },
        _ => ProviderError::Http {
            status,
            message: parsed.message,
            code: parsed.code,
        },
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
        let body = r#"{"success":false,"error":{"code":"UNAUTHORIZED","status":401,"message":"Invalid 'Authorization' header or token.","docs":"https://commandcode.ai/docs/reference/errors/unauthorized"}}"#;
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
    fn keeps_zdr_refusal_as_its_own_error_with_its_code() {
        let error = from_response(
            422,
            r#"{"error":{"message":"This model has no zero-data-retention upstream.","type":"invalid_request_error","code":"cmd_zdr_no_providers"}}"#,
        );
        match error {
            ProviderError::ZdrUnavailable { message, .. } => {
                assert!(message.contains("zero-data-retention"));
            }
            other => panic!("expected a ZDR error, got {other:?}"),
        }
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
