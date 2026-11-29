//! Model metadata: what the harness needs to describe a model without knowing
//! which provider serves it.

use serde::{Deserialize, Serialize};
use std::fmt;

use crate::ids::ProviderId;
use crate::usage::{CostClass, ModelPricing};

/// Wire format a model answers on.
///
/// The harness never serializes requests itself; the variant is metadata a
/// provider publishes and a frontend can display.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApiFormat {
    /// `OpenAI` Chat Completions.
    OpenAiChatCompletions,
    /// `OpenAI` Responses.
    OpenAiResponses,
    /// Anthropic Messages.
    AnthropicMessages,
    /// Any format a provider names itself.
    Other(String),
}

impl fmt::Display for ApiFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenAiChatCompletions => f.write_str("openai-chat-completions"),
            Self::OpenAiResponses => f.write_str("openai-responses"),
            Self::AnthropicMessages => f.write_str("anthropic-messages"),
            Self::Other(name) => f.write_str(name),
        }
    }
}

/// Input a model accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    /// Text.
    Text,
    /// Images.
    Image,
}

/// Identifier of a model within a provider.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModelId {
    /// Provider that serves the model.
    pub provider: ProviderId,
    /// Provider-specific model id.
    pub model: String,
}

impl ModelId {
    /// Creates a model id.
    #[must_use]
    pub fn new(provider: impl Into<ProviderId>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
        }
    }

    /// Parses `provider/model`, splitting on the first slash.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let (provider, model) = value.split_once('/')?;
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        Some(Self::new(provider, model))
    }
}

impl fmt::Display for ModelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

/// Everything the harness and a frontend need to know about a model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Provider-scoped identifier.
    pub id: ModelId,
    /// Human-readable name for display.
    pub display_name: String,
    /// Wire format the provider uses for this model.
    pub api_format: ApiFormat,
    /// Context window in tokens.
    pub context_window: u64,
    /// Maximum output tokens, when the provider publishes it.
    pub max_output_tokens: Option<u64>,
    /// Whether the model supports reasoning output.
    pub supports_reasoning: bool,
    /// Accepted input modalities.
    pub supported_modalities: Vec<Modality>,
    /// Prices reported by the provider catalog.
    pub pricing: Option<ModelPricing>,
    /// What the provider can prove about the price.
    pub cost_class: CostClass,
    /// Base URL the provider uses for this model, for diagnostics.
    pub base_url: Option<String>,
}

impl ModelInfo {
    /// Estimated cost of one response, `None` when pricing is unknown.
    #[must_use]
    pub fn estimate_cost(&self, usage: &crate::usage::Usage) -> Option<crate::usage::Cost> {
        self.pricing.as_ref().map(|p| p.estimate(usage))
    }

    /// True when images can be sent to this model.
    #[must_use]
    pub fn supports_images(&self) -> bool {
        self.supported_modalities.contains(&Modality::Image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Usage;

    fn model(pricing: Option<ModelPricing>) -> ModelInfo {
        ModelInfo {
            id: ModelId::new("command-code", "recursive/flint-v1.0:free"),
            display_name: "Flint".into(),
            api_format: ApiFormat::OpenAiChatCompletions,
            context_window: 262_144,
            max_output_tokens: None,
            supports_reasoning: true,
            supported_modalities: vec![Modality::Text],
            pricing,
            cost_class: CostClass::VerifiedFree,
            base_url: None,
        }
    }

    #[test]
    fn model_id_roundtrip() {
        let id = ModelId::parse("command-code/recursive/flint-v1.0:free").expect("parses");
        assert_eq!(id.provider.as_str(), "command-code");
        assert_eq!(id.model, "recursive/flint-v1.0:free");
        assert_eq!(id.to_string(), "command-code/recursive/flint-v1.0:free");
        assert!(ModelId::parse("no-slash").is_none());
    }

    #[test]
    fn cost_is_unavailable_without_pricing() {
        assert!(model(None).estimate_cost(&Usage::new(1, 1, 2)).is_none());
    }
}
