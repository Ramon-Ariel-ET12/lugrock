//! The catalog half of the Command Code provider: the vendor's response shape,
//! route resolution and the free-model classification.
//!
//! The engine owns the request, caching, freshness and errors; this module only
//! normalizes `GET /provider/v1/models` into the canonical model descriptor.
//! The live endpoint currently returns `id`, `name`, `context_length`,
//! `supported_endpoints`, `created` and `owned_by`. The other fields read here
//! are optional and documented as future metadata: the parser prefers them the
//! moment the API sends them, and never invents a value for an absent field.

use std::collections::{BTreeMap, HashSet};

use harness_sdk::provider::generic::{CatalogEnvelope, CatalogParser};
use harness_sdk::{
    ApiFormat, CostClass, Modality, ModelCapabilities, ModelId, ModelInfo, ModelPricing,
    ProviderError, ProviderId, Support,
};
use serde::Deserialize;
use serde_json::Value;

use crate::config::{PROVIDER_ID, PROVIDER_NAME};

/// Fallback context window when the catalog omits one.
pub const FALLBACK_CONTEXT_WINDOW: u64 = 131_072;

/// One entry of `GET /provider/v1/models`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawModel {
    /// Model id.
    pub id: String,
    /// Display name.
    #[serde(default)]
    pub name: Option<String>,
    /// One-line description.
    #[serde(default)]
    pub description: Option<String>,
    /// Model family.
    #[serde(default)]
    pub family: Option<String>,
    /// Version or release identifier.
    #[serde(default)]
    pub version: Option<String>,
    /// Context window.
    #[serde(default)]
    pub context_length: Option<u64>,
    /// Maximum output tokens, when published.
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    /// Maximum input tokens, when published separately.
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    /// Endpoints that serve this model, as the catalog advertises them.
    #[serde(default)]
    pub supported_endpoints: Option<Vec<String>>,
    /// Per-million-token prices, when published.
    #[serde(default)]
    pub pricing: Option<RawPricing>,
    /// Accepted modalities, when published.
    #[serde(default)]
    pub modalities: Option<RawModalities>,
    /// Reasoning support, when published.
    #[serde(default)]
    pub reasoning: Option<bool>,
    /// Reasoning effort levels, when published.
    #[serde(default)]
    pub reasoning_levels: Option<Vec<String>>,
    /// Tool / function calling support, when published.
    #[serde(default)]
    pub tool_calls: Option<bool>,
    /// Parallel tool calls, when published.
    #[serde(default)]
    pub parallel_tool_calls: Option<bool>,
    /// Structured output / JSON mode, when published.
    #[serde(default)]
    pub structured_output: Option<bool>,
    /// Prompt caching, when published.
    #[serde(default)]
    pub prompt_caching: Option<bool>,
    /// Creation timestamp, kept as opaque provider metadata.
    #[serde(default)]
    pub created: Option<i64>,
    /// Owning organisation, kept as opaque provider metadata.
    #[serde(default)]
    pub owned_by: Option<String>,
    /// Fields this version of the extension does not know; never dropped.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Pricing block of a catalog entry.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawPricing {
    /// Input price.
    #[serde(default)]
    pub input: Option<f64>,
    /// Output price.
    #[serde(default)]
    pub output: Option<f64>,
    /// Cache-read price.
    #[serde(default)]
    pub cache_read: Option<f64>,
    /// Cache-write price.
    #[serde(default)]
    pub cache_write: Option<f64>,
    /// Billing dimensions this version does not know.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Modality block of a catalog entry.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawModalities {
    /// Input modalities.
    #[serde(default)]
    pub input: Option<Vec<String>>,
    /// Output modalities.
    #[serde(default)]
    pub output: Option<Vec<String>>,
}

/// Catalog response envelope.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawCatalog {
    /// Entries.
    #[serde(default)]
    pub data: Vec<RawModel>,
}

/// Which protocol serves a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Route {
    /// `POST /provider/v1/chat/completions`.
    ChatCompletions,
    /// `POST /provider/v1/responses`.
    Responses,
    /// `POST /provider/v1/messages`.
    Messages,
}

impl Route {
    /// Harness-level API format of this route.
    #[must_use]
    pub fn api_format(self) -> ApiFormat {
        match self {
            Self::ChatCompletions => ApiFormat::OpenAiChatCompletions,
            Self::Responses => ApiFormat::OpenAiResponses,
            Self::Messages => ApiFormat::AnthropicMessages,
        }
    }

    /// Path as the catalog advertises it in `supported_endpoints`.
    #[must_use]
    pub fn catalog_path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/chat/completions",
            Self::Responses => "/responses",
            Self::Messages => "/messages",
        }
    }

    /// Path appended to the route's base URL.
    #[must_use]
    pub fn path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/chat/completions",
            Self::Responses => "/responses",
            Self::Messages => "/v1/messages",
        }
    }

    /// True when the route lives on the OpenAI-shaped base URL.
    #[must_use]
    pub fn uses_openai_base(self) -> bool {
        !matches!(self, Self::Messages)
    }

    /// Resolves a route from the harness API format, for request dispatch.
    #[must_use]
    pub fn from_api_format(format: &ApiFormat) -> Option<Self> {
        match format {
            ApiFormat::OpenAiChatCompletions => Some(Self::ChatCompletions),
            ApiFormat::OpenAiResponses => Some(Self::Responses),
            ApiFormat::AnthropicMessages => Some(Self::Messages),
            _ => None,
        }
    }
}

/// Resolves the preferred route of a model from its advertised endpoints.
///
/// The rules follow the documented route table and the official provider
/// reference, and use a model-id prefix only to choose *between* routes the
/// catalog already advertises:
///
/// 1. `/messages` alone is the Claude route (Claude rejects every other route);
/// 2. `gpt-*` prefers `/responses` when the catalog advertises it;
/// 3. any model advertising `/chat/completions` uses it (`OpenAI` and open models
///    answer there, and it is the most widely supported shape);
/// 4. otherwise `/messages`, then `/responses`.
///
/// A model advertising none of them is not routable and is reported, never
/// guessed at.
#[must_use]
pub fn route_for(id: &str, endpoints: &[String]) -> Option<Route> {
    let has = |path: &str| endpoints.iter().any(|endpoint| endpoint == path);
    let has_chat = has(Route::ChatCompletions.catalog_path());
    let has_responses = has(Route::Responses.catalog_path());
    let has_messages = has(Route::Messages.catalog_path());

    if has_messages && !has_chat && !has_responses {
        return Some(Route::Messages);
    }
    if id.starts_with("gpt-") && has_responses {
        return Some(Route::Responses);
    }
    if has_chat {
        return Some(Route::ChatCompletions);
    }
    if has_messages {
        return Some(Route::Messages);
    }
    if has_responses {
        return Some(Route::Responses);
    }
    None
}

/// Every protocol the catalog advertises for a model, in advertised order.
#[must_use]
pub fn supported_protocols(endpoints: &[String]) -> Vec<ApiFormat> {
    let mut seen = HashSet::new();
    let mut protocols = Vec::new();
    for endpoint in endpoints {
        let route = match endpoint.as_str() {
            "/chat/completions" => Some(Route::ChatCompletions),
            "/responses" => Some(Route::Responses),
            "/messages" => Some(Route::Messages),
            _ => None,
        };
        if let Some(route) = route
            && seen.insert(route.api_format())
        {
            protocols.push(route.api_format());
        }
    }
    protocols
}

/// Classifies a catalog entry by price evidence.
///
/// Free is claimed only when the provider says so: a `:free` id suffix (the
/// marker the live catalog uses) or a published price of zero for every
/// published tier. An unpriced entry is `Unknown`, never free.
#[must_use]
pub fn cost_class(item: &RawModel) -> CostClass {
    if item.id.to_ascii_lowercase().ends_with(":free") {
        return CostClass::VerifiedFree;
    }
    match &item.pricing {
        Some(pricing) if pricing.is_all_zero() => CostClass::VerifiedFree,
        Some(pricing) if pricing.is_priced() => CostClass::Priced,
        Some(_) | None => CostClass::Unknown,
    }
}

impl RawPricing {
    /// Published tiers, ignoring absent ones.
    fn published(&self) -> Vec<f64> {
        [self.input, self.output, self.cache_read, self.cache_write]
            .into_iter()
            .flatten()
            .collect()
    }

    /// True when input and output are both published as zero and no other
    /// published tier is non-zero. A partial block never proves a model free.
    fn is_all_zero(&self) -> bool {
        self.input == Some(0.0)
            && self.output == Some(0.0)
            && self.published().iter().all(|price| *price == 0.0)
    }

    /// True when any published tier is non-zero.
    fn is_priced(&self) -> bool {
        self.published().iter().any(|price| *price > 0.0)
    }

    /// Normalized pricing, `None` when no tier is published.
    fn normalize(&self) -> Option<ModelPricing> {
        if self.published().is_empty() {
            return None;
        }
        let extra = self
            .extra
            .iter()
            .filter_map(|(name, value)| value.as_f64().map(|value| (name.clone(), value)))
            .collect();
        Some(ModelPricing {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            extra,
            ..ModelPricing::default()
        })
    }
}

fn modalities(list: Option<&Vec<String>>) -> Option<Vec<Modality>> {
    list.map(|values| values.iter().map(|value| Modality::parse(value)).collect())
}

/// Builds the harness model metadata for one catalog entry.
///
/// Returns `None` when the catalog advertises no route the extension speaks.
#[must_use]
pub fn to_model_info(item: &RawModel, api_base: &str, anthropic_base: &str) -> Option<ModelInfo> {
    if item.id.trim().is_empty() {
        return None;
    }
    let endpoints = item.supported_endpoints.clone().unwrap_or_default();
    let route = route_for(&item.id, &endpoints)?;

    let input_modalities = modalities(item.modalities.as_ref().and_then(|m| m.input.as_ref()));
    let output_modalities = modalities(item.modalities.as_ref().and_then(|m| m.output.as_ref()));
    let supported_modalities = input_modalities
        .clone()
        .unwrap_or_else(|| vec![Modality::Text]);
    let vision = match &input_modalities {
        Some(list) if list.contains(&Modality::Image) => Support::Supported,
        Some(_) => Support::Unsupported,
        None => Support::Unknown,
    };
    let reasoning = Support::reported(item.reasoning);
    let reasoning_levels = item.reasoning_levels.clone().unwrap_or_default();
    let capabilities = ModelCapabilities {
        streaming: Support::Supported,
        tool_calls: Support::reported(item.tool_calls),
        parallel_tool_calls: Support::reported(item.parallel_tool_calls),
        structured_output: Support::reported(item.structured_output),
        reasoning: if reasoning == Support::Unknown && !reasoning_levels.is_empty() {
            Support::Supported
        } else {
            reasoning
        },
        reasoning_levels,
        prompt_caching: Support::reported(item.prompt_caching),
        vision,
        extra: BTreeMap::new(),
    };

    let mut raw = serde_json::Map::new();
    if let Some(created) = item.created {
        raw.insert("created".to_string(), Value::from(created));
    }
    if let Some(owned_by) = &item.owned_by {
        raw.insert("owned_by".to_string(), Value::String(owned_by.clone()));
    }
    raw.insert(
        "supported_endpoints".to_string(),
        serde_json::to_value(&endpoints).unwrap_or(Value::Null),
    );
    for (key, value) in &item.extra {
        raw.insert(key.clone(), value.clone());
    }
    let provider_metadata = (!raw.is_empty()).then_some(Value::Object(raw));

    let base = if route.uses_openai_base() {
        api_base.to_string()
    } else {
        anthropic_base.to_string()
    };
    Some(ModelInfo {
        id: ModelId::new(PROVIDER_ID, item.id.clone()),
        display_name: item.name.clone().unwrap_or_else(|| item.id.clone()),
        api_format: route.api_format(),
        context_window: item.context_length.unwrap_or(FALLBACK_CONTEXT_WINDOW),
        max_output_tokens: item.max_output_tokens,
        supports_reasoning: capabilities.reasoning.is_supported(),
        supported_modalities,
        supported_output_modalities: output_modalities.unwrap_or_default(),
        pricing: item.pricing.as_ref().and_then(RawPricing::normalize),
        cost_class: cost_class(item),
        base_url: Some(base),
        description: item.description.clone(),
        family: item.family.clone(),
        version: item.version.clone(),
        max_input_tokens: item.max_input_tokens,
        capabilities,
        supported_protocols: supported_protocols(&endpoints),
        provider_metadata,
    })
}

/// The Command Code catalog normalizer.
pub struct CommandCodeCatalog {
    /// OpenAI-shaped base URL, recorded on the model for diagnostics.
    pub openai_base: String,
    /// Anthropic-shaped base URL, recorded on the model for diagnostics.
    pub anthropic_base: String,
}

impl CommandCodeCatalog {
    /// A parser for the configured bases.
    #[must_use]
    pub fn new(openai_base: impl Into<String>, anthropic_base: impl Into<String>) -> Self {
        Self {
            openai_base: openai_base.into(),
            anthropic_base: anthropic_base.into(),
        }
    }
}

impl CatalogParser for CommandCodeCatalog {
    fn parse(&self, body: &str) -> Result<Vec<ModelInfo>, ProviderError> {
        let envelope: CatalogEnvelope<RawModel> = serde_json::from_str(body).map_err(|error| {
            ProviderError::Protocol(format!(
                "the Command Code catalog is not valid JSON: {error}"
            ))
        })?;
        let raw = RawCatalog {
            data: envelope.into_models(),
        };
        let parsed = parse_catalog(&raw, &self.openai_base, &self.anthropic_base);
        log_parse(&parsed);
        if parsed.models.is_empty() {
            return Err(ProviderError::Protocol(
                "the Command Code catalog returned no model with a supported endpoint".to_string(),
            ));
        }
        Ok(parsed.models)
    }
}

/// Result of parsing one catalog body.
#[derive(Debug, Clone, Default)]
pub struct ParsedCatalog {
    /// Routable models, in catalog order, first occurrence of an id kept.
    pub models: Vec<ModelInfo>,
    /// Model ids without a route the extension speaks.
    pub skipped: Vec<String>,
    /// Duplicate ids that were ignored.
    pub duplicates: Vec<String>,
}

/// Parses a catalog body into models, keeping deterministic order.
#[must_use]
pub fn parse_catalog(body: &RawCatalog, api_base: &str, anthropic_base: &str) -> ParsedCatalog {
    let mut parsed = ParsedCatalog::default();
    let mut seen = HashSet::new();
    for item in &body.data {
        match to_model_info(item, api_base, anthropic_base) {
            Some(model) => {
                if seen.insert(model.id.model.clone()) {
                    parsed.models.push(model);
                } else {
                    parsed.duplicates.push(item.id.clone());
                }
            }
            None => parsed.skipped.push(item.id.clone()),
        }
    }
    parsed
}

fn log_parse(parsed: &ParsedCatalog) {
    if !parsed.skipped.is_empty() {
        tracing::debug!(
            skipped = %parsed.skipped.join(", "),
            "models without a supported endpoint were ignored"
        );
    }
    if !parsed.duplicates.is_empty() {
        tracing::warn!(
            duplicates = %parsed.duplicates.join(", "),
            "the catalog repeated a model id; the first entry was kept"
        );
    }
}

/// Provider metadata shared by every path.
#[must_use]
pub fn provider_metadata(version: &str) -> harness_sdk::ProviderMetadata {
    harness_sdk::ProviderMetadata {
        id: ProviderId::new(PROVIDER_ID),
        display_name: PROVIDER_NAME.to_string(),
        version: version.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw(id: &str, endpoints: &[&str]) -> RawModel {
        RawModel {
            id: id.to_string(),
            supported_endpoints: Some(endpoints.iter().map(|value| (*value).to_string()).collect()),
            ..RawModel::default()
        }
    }

    fn convert(item: &RawModel) -> Option<ModelInfo> {
        to_model_info(
            item,
            "https://api.example/provider/v1",
            "https://api.example/provider",
        )
    }

    #[test]
    fn claude_only_models_use_messages() {
        assert_eq!(
            route_for("claude-sonnet-5", &["/messages".to_string()]),
            Some(Route::Messages)
        );
    }

    #[test]
    fn chat_wins_over_messages_for_open_models_that_advertise_both() {
        assert_eq!(
            route_for(
                "deepseek/deepseek-v4.1-flash",
                &["/chat/completions".to_string(), "/messages".to_string()]
            ),
            Some(Route::ChatCompletions)
        );
    }

    #[test]
    fn gpt_prefers_responses_and_unknown_families_fall_back_to_chat() {
        assert_eq!(
            route_for(
                "gpt-6-sol",
                &["/chat/completions".to_string(), "/responses".to_string()]
            ),
            Some(Route::Responses)
        );
        assert_eq!(
            route_for(
                "vendor/new-model",
                &["/chat/completions".to_string(), "/responses".to_string()]
            ),
            Some(Route::ChatCompletions)
        );
    }

    #[test]
    fn responses_only_and_no_route() {
        assert_eq!(
            route_for("vendor/x", &["/responses".to_string()]),
            Some(Route::Responses)
        );
        assert_eq!(route_for("vendor/x", &[]), None);
        assert_eq!(route_for("vendor/x", &["/unknown".to_string()]), None);
    }

    #[test]
    fn absent_capabilities_are_unknown_not_supported() {
        let model = convert(&raw("vendor/x", &["/chat/completions"])).expect("routable");
        assert_eq!(model.capabilities.reasoning, Support::Unknown);
        assert_eq!(model.capabilities.tool_calls, Support::Unknown);
        assert_eq!(model.capabilities.vision, Support::Unknown);
        assert_eq!(model.supported_modalities, vec![Modality::Text]);
        assert!(!model.supports_reasoning);
    }

    #[test]
    fn published_metadata_reaches_the_descriptor() {
        let item = RawModel {
            id: "vendor/capable".into(),
            name: Some("Capable".into()),
            description: Some("does things".into()),
            family: Some("vendor".into()),
            version: Some("1.2.3".into()),
            context_length: Some(500_000),
            max_output_tokens: Some(64_000),
            max_input_tokens: Some(400_000),
            supported_endpoints: Some(vec!["/chat/completions".into(), "/responses".into()]),
            reasoning: Some(true),
            reasoning_levels: Some(vec!["low".into(), "high".into()]),
            tool_calls: Some(true),
            parallel_tool_calls: Some(false),
            structured_output: Some(true),
            modalities: Some(RawModalities {
                input: Some(vec!["text".into(), "image".into(), "audio".into()]),
                output: Some(vec!["text".into()]),
            }),
            pricing: Some(RawPricing {
                input: Some(1.0),
                output: Some(2.0),
                cache_read: Some(0.1),
                cache_write: None,
                ..RawPricing::default()
            }),
            created: Some(42),
            owned_by: Some("vendor".into()),
            extra: [("brand_new".to_string(), json!({"x": 1}))]
                .into_iter()
                .collect(),
            ..RawModel::default()
        };
        let model = convert(&item).expect("routable");
        assert_eq!(model.api_format, ApiFormat::OpenAiChatCompletions);
        assert_eq!(model.description.as_deref(), Some("does things"));
        assert_eq!(model.family.as_deref(), Some("vendor"));
        assert_eq!(model.version.as_deref(), Some("1.2.3"));
        assert_eq!(model.max_input_tokens, Some(400_000));
        assert_eq!(model.max_output_tokens, Some(64_000));
        assert_eq!(model.capabilities.reasoning, Support::Supported);
        assert_eq!(
            model.capabilities.reasoning_levels,
            vec!["low".to_string(), "high".to_string()]
        );
        assert_eq!(model.capabilities.tool_calls, Support::Supported);
        assert_eq!(model.capabilities.parallel_tool_calls, Support::Unsupported);
        assert_eq!(model.capabilities.vision, Support::Supported);
        assert_eq!(
            model.supported_modalities,
            vec![Modality::Text, Modality::Image, Modality::Audio]
        );
        assert_eq!(model.supported_output_modalities, vec![Modality::Text]);
        assert_eq!(
            model.supported_protocols,
            vec![ApiFormat::OpenAiChatCompletions, ApiFormat::OpenAiResponses]
        );
        let pricing = model.pricing.expect("priced");
        assert_eq!(pricing.currency, "USD");
        assert_eq!(pricing.input, Some(1.0));
        assert_eq!(pricing.cache_write, None, "unpublished is not zero");
        let metadata = model.provider_metadata.expect("metadata");
        assert_eq!(metadata["created"], 42);
        assert_eq!(metadata["brand_new"]["x"], 1);
    }

    #[test]
    fn partial_pricing_keeps_the_missing_tiers_unavailable() {
        let item = RawModel {
            id: "vendor/x".into(),
            supported_endpoints: Some(vec!["/chat/completions".into()]),
            pricing: Some(RawPricing {
                input: Some(0.5),
                ..RawPricing::default()
            }),
            ..RawModel::default()
        };
        let model = convert(&item).expect("routable");
        assert_eq!(model.cost_class, CostClass::Priced);
        let pricing = model.pricing.expect("priced");
        assert_eq!(pricing.input, Some(0.5));
        assert_eq!(pricing.output, None);
    }

    #[test]
    fn free_classification_requires_evidence() {
        let mut item = raw("vendor/x", &["/chat/completions"]);
        assert_eq!(cost_class(&item), CostClass::Unknown);
        item.pricing = Some(RawPricing {
            input: Some(0.0),
            output: Some(0.0),
            ..RawPricing::default()
        });
        assert_eq!(cost_class(&item), CostClass::VerifiedFree);
        item.pricing = Some(RawPricing {
            input: Some(0.0),
            output: Some(1.0),
            ..RawPricing::default()
        });
        assert_eq!(cost_class(&item), CostClass::Priced);
        item.pricing = Some(RawPricing {
            input: Some(0.0),
            ..RawPricing::default()
        });
        assert_eq!(
            cost_class(&item),
            CostClass::Unknown,
            "a partial zero block does not prove the output free"
        );
        item.pricing = None;
        item.id = "vendor/x:free".into();
        assert_eq!(cost_class(&item), CostClass::VerifiedFree);
    }

    #[test]
    fn catalog_parsing_reports_skipped_and_duplicate_ids() {
        let body = RawCatalog {
            data: vec![
                raw("a", &["/chat/completions"]),
                raw("a", &["/responses"]),
                raw("b", &[]),
                raw("", &["/chat/completions"]),
            ],
        };
        let parsed = parse_catalog(&body, "https://openai", "https://anthropic");
        assert_eq!(parsed.models.len(), 1);
        assert_eq!(parsed.models[0].id.model, "a");
        assert_eq!(parsed.duplicates, vec!["a".to_string()]);
        assert_eq!(parsed.skipped, vec!["b".to_string(), String::new()]);
    }

    #[test]
    fn unknown_endpoints_are_kept_in_metadata_but_not_routed() {
        let item = raw("vendor/x", &["/chat/completions", "/future"]);
        let model = convert(&item).expect("routable");
        assert_eq!(
            model.supported_protocols,
            vec![ApiFormat::OpenAiChatCompletions]
        );
        let metadata = model.provider_metadata.expect("metadata");
        assert_eq!(metadata["supported_endpoints"][1], "/future");
    }

    #[test]
    fn the_parser_accepts_a_bare_array_or_an_envelope() {
        let parser = CommandCodeCatalog::new("https://openai", "https://anthropic");
        let bare = r#"[{"id":"x:free","supported_endpoints":["/chat/completions"]}]"#;
        let enveloped = r#"{"data":[{"id":"y:free","supported_endpoints":["/responses"]}]}"#;
        assert_eq!(parser.parse(bare).expect("bare").len(), 1);
        assert_eq!(parser.parse(enveloped).expect("envelope").len(), 1);
    }

    #[test]
    fn an_unroutable_catalog_is_a_protocol_error() {
        let parser = CommandCodeCatalog::new("https://openai", "https://anthropic");
        let body = r#"{"data":[{"id":"x","supported_endpoints":[]}]}"#;
        assert!(matches!(
            parser.parse(body),
            Err(ProviderError::Protocol(_))
        ));
        assert!(matches!(
            parser.parse("not json"),
            Err(ProviderError::Protocol(_))
        ));
    }
}
