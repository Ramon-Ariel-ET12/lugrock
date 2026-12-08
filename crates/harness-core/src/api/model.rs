//! Model metadata: what the harness needs to describe a model without knowing
//! which provider serves it.
//!
//! [`ModelInfo`] is the single normalized descriptor every provider publishes
//! and every frontend consumes. Provider-specific fields that do not fit the
//! common schema travel in [`ModelInfo::provider_metadata`], so an extension
//! never has to drop information the API returned.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::api::ids::ProviderId;
use crate::api::usage::{CostClass, ModelPricing};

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

/// Input or output a model accepts.
///
/// Unknown values a provider reports are preserved as [`Modality::Other`] rather
/// than dropped, so a future modality needs no core change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Modality {
    /// Text.
    Text,
    /// Images.
    Image,
    /// Audio.
    Audio,
    /// Video.
    Video,
    /// Files, documents or attachments addressed as files.
    File,
    /// A modality a provider names itself.
    Other(String),
}

impl Modality {
    /// Stable wire name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::File => "file",
            Self::Other(name) => name,
        }
    }

    /// Parses a wire name, keeping an unknown one.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "text" => Self::Text,
            "image" => Self::Image,
            "audio" => Self::Audio,
            "video" => Self::Video,
            "file" | "document" => Self::File,
            other => Self::Other(other.to_string()),
        }
    }
}

impl fmt::Display for Modality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Modality {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Modality {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::parse(&value))
    }
}

/// Whether a model supports something, does not, or the provider did not say.
///
/// A missing field is [`Support::Unknown`], never [`Support::Supported`]: an
/// absent capability is not evidence of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    /// The provider did not report it.
    #[default]
    Unknown,
    /// The provider reports that the model supports it.
    Supported,
    /// The provider reports that the model does not support it.
    Unsupported,
}

impl Support {
    /// Maps an optional provider boolean, keeping `None` as unknown.
    #[must_use]
    pub fn reported(value: Option<bool>) -> Self {
        match value {
            Some(true) => Self::Supported,
            Some(false) => Self::Unsupported,
            None => Self::Unknown,
        }
    }

    /// True only for [`Support::Supported`].
    #[must_use]
    pub fn is_supported(self) -> bool {
        self == Self::Supported
    }

    /// True when the provider did not report the capability.
    #[must_use]
    pub fn is_unknown(self) -> bool {
        self == Self::Unknown
    }
}

/// One capability a frontend can filter models by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ModelCapability {
    /// Server-sent-event streaming.
    Streaming,
    /// Tool / function calling.
    ToolCalls,
    /// Several tool calls in one response.
    ParallelToolCalls,
    /// Structured output or JSON mode.
    StructuredOutput,
    /// Reasoning / thinking output.
    Reasoning,
    /// Configurable reasoning effort levels.
    ConfigurableReasoning,
    /// Prompt caching.
    PromptCaching,
    /// Image input.
    Vision,
}

/// What a provider reports about a model's capabilities.
///
/// Every entry is tri-state. Capabilities a provider publishes that do not fit
/// here are kept in [`ModelCapabilities::extra`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelCapabilities {
    /// Server-sent-event streaming.
    #[serde(default)]
    pub streaming: Support,
    /// Tool / function calling.
    #[serde(default)]
    pub tool_calls: Support,
    /// Several tool calls in one response.
    #[serde(default)]
    pub parallel_tool_calls: Support,
    /// Structured output or JSON mode.
    #[serde(default)]
    pub structured_output: Support,
    /// Reasoning / thinking output.
    #[serde(default)]
    pub reasoning: Support,
    /// Reasoning effort levels the provider advertises, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    /// Prompt caching.
    #[serde(default)]
    pub prompt_caching: Support,
    /// Image input, mirrored from the reported modalities.
    #[serde(default)]
    pub vision: Support,
    /// Provider-published capability flags that do not fit the common schema.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ModelCapabilities {
    /// Whether the requested capability is supported.
    #[must_use]
    pub fn supports(&self, capability: ModelCapability) -> bool {
        self.support(capability) == Support::Supported
    }

    /// Tri-state answer for one capability.
    #[must_use]
    pub fn support(&self, capability: ModelCapability) -> Support {
        match capability {
            ModelCapability::Streaming => self.streaming,
            ModelCapability::ToolCalls => self.tool_calls,
            ModelCapability::ParallelToolCalls => self.parallel_tool_calls,
            ModelCapability::StructuredOutput => self.structured_output,
            ModelCapability::Reasoning => self.reasoning,
            ModelCapability::ConfigurableReasoning => {
                if self.reasoning_levels.is_empty() {
                    Support::Unknown
                } else {
                    Support::Supported
                }
            }
            ModelCapability::PromptCaching => self.prompt_caching,
            ModelCapability::Vision => self.vision,
        }
    }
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
///
/// The type is the normalized, provider-agnostic descriptor. New providers fill
/// the fields their API reports and leave the rest at their defaults; missing
/// metadata is never interpreted as support.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Provider-scoped identifier.
    pub id: ModelId,
    /// Human-readable name for display.
    pub display_name: String,
    /// Preferred wire format the provider uses for this model.
    pub api_format: ApiFormat,
    /// Context window in tokens.
    pub context_window: u64,
    /// Maximum output tokens, when the provider publishes it.
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    /// Whether the model supports reasoning output.
    ///
    /// Kept for compatibility with earlier descriptors; prefer
    /// [`ModelInfo::capabilities`] (`capabilities.reasoning`), which can also say
    /// "unknown".
    #[serde(default)]
    pub supports_reasoning: bool,
    /// Accepted input modalities.
    #[serde(default)]
    pub supported_modalities: Vec<Modality>,
    /// Accepted output modalities, when the provider publishes them separately.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_output_modalities: Vec<Modality>,
    /// Prices reported by the provider catalog.
    #[serde(default)]
    pub pricing: Option<ModelPricing>,
    /// What the provider can prove about the price.
    #[serde(default)]
    pub cost_class: CostClass,
    /// Base URL the provider uses for this model, for diagnostics.
    #[serde(default)]
    pub base_url: Option<String>,
    /// One-line description, when the provider publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Model family, when the provider publishes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    /// Model version or release identifier, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Maximum input tokens, when the provider publishes it separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    /// Capability metadata; every entry is tri-state.
    #[serde(default)]
    pub capabilities: ModelCapabilities,
    /// Every protocol advertised for this model.
    ///
    /// `api_format` is the provider's preferred route; this list is what the
    /// model can answer on, in the order the provider published it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_protocols: Vec<ApiFormat>,
    /// Fields the provider reports that do not fit the common schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_metadata: Option<serde_json::Value>,
}

impl Default for ModelInfo {
    fn default() -> Self {
        Self {
            id: ModelId::new("", ""),
            display_name: String::new(),
            api_format: ApiFormat::OpenAiChatCompletions,
            context_window: 0,
            max_output_tokens: None,
            supports_reasoning: false,
            supported_modalities: Vec::new(),
            supported_output_modalities: Vec::new(),
            pricing: None,
            cost_class: CostClass::Unknown,
            base_url: None,
            description: None,
            family: None,
            version: None,
            max_input_tokens: None,
            capabilities: ModelCapabilities::default(),
            supported_protocols: Vec::new(),
            provider_metadata: None,
        }
    }
}

impl ModelInfo {
    /// Stable unique identifier, `provider/model`.
    #[must_use]
    pub fn stable_id(&self) -> String {
        self.id.to_string()
    }

    /// Estimated cost of one response, `None` when any required price is unknown.
    #[must_use]
    pub fn estimate_cost(
        &self,
        usage: &crate::api::usage::Usage,
    ) -> Option<crate::api::usage::Cost> {
        self.pricing.as_ref().and_then(|p| p.estimate(usage))
    }

    /// True when images can be sent to this model.
    #[must_use]
    pub fn supports_images(&self) -> bool {
        self.supported_modalities.contains(&Modality::Image)
    }

    /// True when the model can produce `modality` (empty list means unreported).
    #[must_use]
    pub fn supports_output_modality(&self, modality: &Modality) -> bool {
        self.supported_output_modalities.contains(modality)
    }

    /// Tri-state answer for one capability.
    ///
    /// The legacy [`ModelInfo::supports_reasoning`] boolean only ever adds
    /// evidence: `true` fills in an unknown reasoning capability as supported;
    /// `false` does not turn unknown into unsupported, because older providers
    /// set it to `false` when they simply have no metadata.
    #[must_use]
    pub fn capability(&self, capability: ModelCapability) -> Support {
        let support = self.capabilities.support(capability);
        if capability == ModelCapability::Reasoning
            && support == Support::Unknown
            && self.supports_reasoning
        {
            Support::Supported
        } else {
            support
        }
    }

    /// True when the model can answer on `format`.
    #[must_use]
    pub fn supports_protocol(&self, format: &ApiFormat) -> bool {
        self.api_format == *format || self.supported_protocols.contains(format)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::usage::Usage;

    fn model(pricing: Option<ModelPricing>) -> ModelInfo {
        ModelInfo {
            id: ModelId::new("command-code", "stealth/glyph-cluster:free"),
            display_name: "Flint".into(),
            api_format: ApiFormat::OpenAiChatCompletions,
            context_window: 262_144,
            max_output_tokens: None,
            supports_reasoning: true,
            supported_modalities: vec![Modality::Text],
            supported_output_modalities: Vec::new(),
            pricing,
            cost_class: CostClass::VerifiedFree,
            base_url: None,
            description: None,
            family: None,
            version: None,
            max_input_tokens: None,
            capabilities: ModelCapabilities {
                reasoning: Support::Supported,
                ..ModelCapabilities::default()
            },
            supported_protocols: vec![ApiFormat::OpenAiChatCompletions, ApiFormat::OpenAiResponses],
            provider_metadata: None,
        }
    }

    #[test]
    fn model_id_roundtrip() {
        let id = ModelId::parse("command-code/stealth/glyph-cluster:free").expect("parses");
        assert_eq!(id.provider.as_str(), "command-code");
        assert_eq!(id.model, "stealth/glyph-cluster:free");
        assert_eq!(id.to_string(), "command-code/stealth/glyph-cluster:free");
        assert!(ModelId::parse("no-slash").is_none());
    }

    #[test]
    fn cost_is_unavailable_without_pricing() {
        assert!(model(None).estimate_cost(&Usage::new(1, 1, 2)).is_none());
    }

    #[test]
    fn modalities_roundtrip_known_and_unknown_values() {
        let value = serde_json::to_value(vec![
            Modality::Text,
            Modality::Image,
            Modality::Other("hologram".into()),
        ])
        .expect("serializes");
        assert_eq!(value, serde_json::json!(["text", "image", "hologram"]));
        let back: Vec<Modality> = serde_json::from_value(value).expect("parses");
        assert_eq!(back[2], Modality::Other("hologram".into()));
    }

    #[test]
    fn capability_is_tristate_and_falls_back_to_the_legacy_boolean() {
        let mut model = model(None);
        assert_eq!(
            model.capability(ModelCapability::ToolCalls),
            Support::Unknown
        );
        model.supports_reasoning = false;
        model.capabilities.reasoning = Support::Unknown;
        assert_eq!(
            model.capability(ModelCapability::Reasoning),
            Support::Unknown,
            "a legacy false is not proof of no reasoning support"
        );
        model.supports_reasoning = true;
        assert_eq!(
            model.capability(ModelCapability::Reasoning),
            Support::Supported,
            "a legacy true is evidence of support"
        );
    }

    #[test]
    fn supported_protocols_include_the_preferred_one() {
        let mut model = model(None);
        assert!(model.supports_protocol(&ApiFormat::OpenAiResponses));
        assert!(!model.supports_protocol(&ApiFormat::AnthropicMessages));
        model.supported_protocols.clear();
        assert!(model.supports_protocol(&model.api_format.clone()));
    }
}
