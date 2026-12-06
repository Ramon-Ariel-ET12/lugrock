//! Usage mapping for the three wire formats.
//!
//! Every streaming protocol eventually reports how many tokens it spent; the
//! shapes differ, the normalised result does not. Fields the provider does not
//! send stay `None` instead of zero, so an unreported cache-write can never be
//! displayed as "no cache used".
//!
//! These structs are wire shapes, not policy: they are deserialized from what the
//! provider sent and converted into [`harness_api::Usage`].

use harness_api::Usage;
use serde::Deserialize;

/// Chat Completions `usage` object.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatUsage {
    /// Prompt tokens.
    #[serde(default)]
    pub prompt_tokens: u64,
    /// Completion tokens.
    #[serde(default)]
    pub completion_tokens: u64,
    /// Total tokens.
    #[serde(default)]
    pub total_tokens: u64,
    /// Prompt token details.
    #[serde(default)]
    pub prompt_tokens_details: Option<ChatPromptDetails>,
    /// Completion token details.
    #[serde(default)]
    pub completion_tokens_details: Option<ChatCompletionDetails>,
    /// Cache-write tokens, when the gateway reports them at the top level.
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
}

/// Chat Completions prompt-token details.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatPromptDetails {
    /// Prompt tokens served from cache.
    #[serde(default)]
    pub cached_tokens: Option<u64>,
}

/// Chat Completions completion-token details.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatCompletionDetails {
    /// Reasoning tokens, a subset of the completion tokens.
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
}

/// Responses `usage` object.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResponsesUsage {
    /// Input tokens.
    #[serde(default)]
    pub input_tokens: u64,
    /// Output tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// Total tokens.
    #[serde(default)]
    pub total_tokens: u64,
    /// Input token details.
    #[serde(default)]
    pub input_tokens_details: Option<ResponsesInputDetails>,
    /// Output token details.
    #[serde(default)]
    pub output_tokens_details: Option<ResponsesOutputDetails>,
    /// Cache-write tokens, when the gateway reports them at the top level.
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
}

/// Responses input-token details.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResponsesInputDetails {
    /// Input tokens served from cache.
    #[serde(default)]
    pub cached_tokens: Option<u64>,
}

/// Responses output-token details.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResponsesOutputDetails {
    /// Reasoning tokens.
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
}

/// Anthropic `usage` object.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AnthropicUsage {
    /// Input tokens.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    /// Output tokens.
    #[serde(default)]
    pub output_tokens: Option<u64>,
    /// Tokens written to the prompt cache.
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u64>,
    /// Tokens read from the prompt cache.
    #[serde(default)]
    pub cache_read_input_tokens: Option<u64>,
}

impl ChatUsage {
    /// Normalised usage.
    #[must_use]
    pub fn normalize(&self) -> Usage {
        Usage {
            input: self.prompt_tokens,
            output: self.completion_tokens,
            cache_read: self
                .prompt_tokens_details
                .as_ref()
                .and_then(|details| details.cached_tokens)
                .unwrap_or(0),
            cache_write: self.cache_creation_input_tokens,
            reasoning: self
                .completion_tokens_details
                .as_ref()
                .and_then(|details| details.reasoning_tokens),
            total_tokens: if self.total_tokens > 0 {
                self.total_tokens
            } else {
                self.prompt_tokens + self.completion_tokens
            },
        }
    }
}

impl ResponsesUsage {
    /// Normalised usage.
    #[must_use]
    pub fn normalize(&self) -> Usage {
        Usage {
            input: self.input_tokens,
            output: self.output_tokens,
            cache_read: self
                .input_tokens_details
                .as_ref()
                .and_then(|details| details.cached_tokens)
                .unwrap_or(0),
            cache_write: self.cache_creation_input_tokens,
            reasoning: self
                .output_tokens_details
                .as_ref()
                .and_then(|details| details.reasoning_tokens),
            total_tokens: if self.total_tokens > 0 {
                self.total_tokens
            } else {
                self.input_tokens + self.output_tokens
            },
        }
    }
}

impl AnthropicUsage {
    /// Normalised usage, merged over an earlier snapshot of the same response.
    #[must_use]
    pub fn merge_into(&self, usage: Usage) -> Usage {
        let input = self.input_tokens.unwrap_or(usage.input);
        let output = self.output_tokens.unwrap_or(usage.output);
        Usage {
            input,
            output,
            cache_read: self.cache_read_input_tokens.unwrap_or(usage.cache_read),
            cache_write: self.cache_creation_input_tokens.or(usage.cache_write),
            reasoning: usage.reasoning,
            total_tokens: input + output,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_usage_maps_cache_and_reasoning() {
        let usage: ChatUsage = serde_json::from_str(
            r#"{"prompt_tokens":10,"completion_tokens":32,"total_tokens":42,
                "prompt_tokens_details":{"cached_tokens":4,"audio_tokens":0},
                "completion_tokens_details":{"reasoning_tokens":27,"reasoning_tokens_estimated":true},
                "cache_creation_input_tokens":0}"#,
        )
        .expect("parses");
        let normalized = usage.normalize();
        assert_eq!(normalized.input, 10);
        assert_eq!(normalized.output, 32);
        assert_eq!(normalized.cache_read, 4);
        assert_eq!(normalized.reasoning, Some(27));
        assert_eq!(normalized.total_tokens, 42);
        assert_eq!(
            normalized.cache_write,
            Some(0),
            "a provider-reported zero is a known value"
        );
    }

    #[test]
    fn responses_usage_leaves_cache_write_unknown_without_a_value() {
        let usage: ResponsesUsage = serde_json::from_str(
            r#"{"input_tokens":10,"output_tokens":47,"total_tokens":57,
                "input_tokens_details":{"cached_tokens":0},
                "output_tokens_details":{"reasoning_tokens":0}}"#,
        )
        .expect("parses");
        let normalized = usage.normalize();
        assert_eq!(normalized.input, 10);
        assert_eq!(normalized.output, 47);
        assert_eq!(normalized.cache_write, None);
        assert_eq!(normalized.reasoning, Some(0));

        let with_cache: ResponsesUsage = serde_json::from_str(
            r#"{"input_tokens":10,"output_tokens":47,"cache_creation_input_tokens":9}"#,
        )
        .expect("parses");
        assert_eq!(with_cache.normalize().cache_write, Some(9));
    }

    #[test]
    fn anthropic_usage_merges_the_two_events() {
        let start: AnthropicUsage = serde_json::from_str(
            r#"{"input_tokens":25,"cache_creation_input_tokens":7,"cache_read_input_tokens":3}"#,
        )
        .expect("parses");
        let delta: AnthropicUsage =
            serde_json::from_str(r#"{"output_tokens":12}"#).expect("parses");
        let usage = start.merge_into(Usage::default());
        assert_eq!(usage.input, 25);
        assert_eq!(usage.output, 0);
        assert_eq!(usage.cache_read, 3);
        assert_eq!(usage.cache_write, Some(7));

        let usage = delta.merge_into(usage);
        assert_eq!(usage.output, 12);
        assert_eq!(usage.total_tokens, 37);
    }
}
