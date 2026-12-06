//! Request parameters derived from model metadata.
//!
//! A provider must not invent a parameter the catalog did not advertise: sending
//! an undocumented `reasoning_effort` is at best ignored and at worst rejected.
//! This helper reads the capability metadata the provider published and returns a
//! value only when the model says it takes one.

use harness_api::CompletionRequest;

/// The requested reasoning effort, when the catalog advertises that level.
///
/// Returns the level's stable name only when the model published it in
/// `capabilities.reasoning_levels`; a model that publishes nothing gets no
/// parameter, and the level the user picked is then carried only in metadata.
#[must_use]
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

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{ApiFormat, ModelCapabilities, ModelId, ModelInfo, ThinkingLevel};

    fn request(levels: &[&str], thinking: ThinkingLevel) -> CompletionRequest {
        CompletionRequest {
            model: ModelInfo {
                id: ModelId::new("test", "model"),
                display_name: "Model".into(),
                api_format: ApiFormat::OpenAiChatCompletions,
                context_window: 1_000,
                capabilities: ModelCapabilities {
                    reasoning_levels: levels.iter().map(|level| (*level).to_string()).collect(),
                    ..ModelCapabilities::default()
                },
                ..ModelInfo::default()
            },
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: thinking,
            max_output_tokens: None,
            session_id: None,
        }
    }

    #[test]
    fn an_advertised_level_is_sent() {
        let advertised = request(&["low", "high"], ThinkingLevel::High);
        assert_eq!(advertised_reasoning_effort(&advertised), Some("high"));
    }

    #[test]
    fn an_undeclared_level_is_not_sent() {
        let undeclared = request(&["low"], ThinkingLevel::High);
        assert_eq!(advertised_reasoning_effort(&undeclared), None);
    }

    #[test]
    fn off_never_produces_an_effort() {
        let off = request(&["low", "high"], ThinkingLevel::Off);
        assert!(advertised_reasoning_effort(&off).is_none());
    }
}
