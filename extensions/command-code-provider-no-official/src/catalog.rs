//! Model catalog: fetching, tolerant parsing, route resolution and the
//! free-model classification the cost-safety rules depend on.

use std::collections::BTreeMap;

use harness_api::{ApiFormat, CostClass, Modality, ModelId, ModelInfo, ModelPricing, ProviderId};
use serde::Deserialize;

use crate::config::{PROVIDER_ID, PROVIDER_NAME};

/// Fallback context window when the catalog omits one.
pub const FALLBACK_CONTEXT_WINDOW: u64 = 131_072;

/// One entry of `GET /provider/v1/models`.
///
/// The live endpoint currently returns `id`, `name`, `context_length` and
/// `supported_endpoints`; every other field is optional and read anyway, so the
/// extension picks up capability metadata the day the API adds it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawModel {
    /// Model id.
    pub id: String,
    /// Display name.
    #[serde(default)]
    pub name: Option<String>,
    /// Context window.
    #[serde(default)]
    pub context_length: Option<u64>,
    /// Endpoints that serve this model.
    #[serde(default)]
    pub supported_endpoints: Option<Vec<String>>,
    /// Per-million-token prices, when published.
    #[serde(default)]
    pub pricing: Option<RawPricing>,
    /// Maximum output tokens, when published.
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    /// Accepted input modalities, when published.
    #[serde(default)]
    pub modalities: Option<RawModalities>,
    /// Reasoning support, when published.
    #[serde(default)]
    pub reasoning: Option<bool>,
}

/// Pricing block of a catalog entry.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawPricing {
    /// Input price per million tokens.
    #[serde(default)]
    pub input: Option<f64>,
    /// Output price per million tokens.
    #[serde(default)]
    pub output: Option<f64>,
    /// Cache-read price per million tokens.
    #[serde(default)]
    pub cache_read: Option<f64>,
    /// Cache-write price per million tokens.
    #[serde(default)]
    pub cache_write: Option<f64>,
}

/// Modality block of a catalog entry.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawModalities {
    /// Input modalities.
    #[serde(default)]
    pub input: Option<Vec<String>>,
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

    /// True when the catalog says this route serves the model.
    #[must_use]
    pub fn served_by(self, endpoints: &[String]) -> bool {
        endpoints
            .iter()
            .any(|endpoint| endpoint == self.catalog_path())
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

/// A catalog entry with its resolved route.
#[derive(Debug, Clone)]
pub struct CatalogModel {
    /// Model metadata handed to the harness.
    pub info: ModelInfo,
    /// Route the extension prefers for this model.
    pub route: Route,
    /// Every route the catalog says serves this model.
    pub endpoints: Vec<String>,
}

/// Resolves the route of a model from its advertised endpoints.
///
/// Claude answers on `/messages` only and rejects every other route; `gpt-*`
/// answers on `/responses`; everything else uses Chat Completions.
#[must_use]
pub fn route_for(id: &str, endpoints: &[String]) -> Option<Route> {
    let has = |path: &str| endpoints.iter().any(|endpoint| endpoint == path);
    if has("/messages") {
        return Some(Route::Messages);
    }
    if has("/responses") && id.starts_with("gpt-") {
        return Some(Route::Responses);
    }
    if has("/chat/completions") {
        return Some(Route::ChatCompletions);
    }
    if has("/responses") {
        return Some(Route::Responses);
    }
    None
}

/// Classifies a catalog entry by price evidence.
///
/// Free is claimed only when the provider says so: a `:free` id suffix (the
/// marker the live catalog uses) or a published price of zero for both input
/// and output. Anything else that is unpriced is `Unknown`, never free.
#[must_use]
pub fn cost_class(item: &RawModel) -> CostClass {
    if item.id.to_ascii_lowercase().ends_with(":free") {
        return CostClass::VerifiedFree;
    }
    match &item.pricing {
        Some(pricing) if pricing.input == Some(0.0) && pricing.output == Some(0.0) => {
            CostClass::VerifiedFree
        }
        Some(_) => CostClass::Priced,
        None => CostClass::Unknown,
    }
}

/// Family-level capability fallbacks, used only when the catalog is silent.
struct Family {
    matches: fn(&str) -> bool,
    reasoning: bool,
    vision: bool,
}

const FAMILIES: [Family; 3] = [
    Family {
        matches: |id| id.starts_with("claude-"),
        reasoning: true,
        vision: true,
    },
    Family {
        matches: |id| id.starts_with("gpt-"),
        reasoning: true,
        vision: true,
    },
    Family {
        matches: |id| id.starts_with("google/"),
        reasoning: true,
        vision: true,
    },
];

/// Builds the harness model metadata for one catalog entry.
///
/// Returns `None` when the catalog advertises no route the extension speaks.
#[must_use]
pub fn to_catalog_model(
    item: &RawModel,
    api_base: &str,
    anthropic_base: &str,
) -> Option<CatalogModel> {
    if item.id.trim().is_empty() {
        return None;
    }
    let endpoints = item.supported_endpoints.clone().unwrap_or_default();
    let route = route_for(&item.id, &endpoints)?;
    let family = FAMILIES.iter().find(|family| (family.matches)(&item.id));
    let vision = match item.modalities.as_ref().and_then(|m| m.input.as_ref()) {
        Some(input) => input.iter().any(|modality| modality == "image"),
        None => family.is_some_and(|family| family.vision),
    };
    let pricing = item.pricing.as_ref().map(|pricing| ModelPricing {
        input_per_mtok: pricing.input.unwrap_or(0.0),
        output_per_mtok: pricing.output.unwrap_or(0.0),
        cache_read_per_mtok: pricing.cache_read.unwrap_or(0.0),
        cache_write_per_mtok: pricing.cache_write.unwrap_or(0.0),
    });
    let base = if route.uses_openai_base() {
        api_base.to_string()
    } else {
        anthropic_base.to_string()
    };
    let info = ModelInfo {
        id: ModelId::new(PROVIDER_ID, item.id.clone()),
        display_name: item.name.clone().unwrap_or_else(|| item.id.clone()),
        api_format: route.api_format(),
        context_window: item.context_length.unwrap_or(FALLBACK_CONTEXT_WINDOW),
        max_output_tokens: item.max_output_tokens,
        supports_reasoning: item
            .reasoning
            .unwrap_or_else(|| family.is_none_or(|family| family.reasoning)),
        supported_modalities: if vision {
            vec![Modality::Text, Modality::Image]
        } else {
            vec![Modality::Text]
        },
        pricing,
        cost_class: cost_class(item),
        base_url: Some(base),
    };
    Some(CatalogModel {
        info,
        route,
        endpoints,
    })
}

/// Provider metadata shared by every path.
#[must_use]
pub fn provider_metadata(version: &str) -> harness_api::ProviderMetadata {
    harness_api::ProviderMetadata {
        id: ProviderId::new(PROVIDER_ID),
        display_name: PROVIDER_NAME.to_string(),
        version: version.to_string(),
    }
}

/// Parses a catalog body into models, keeping deterministic order.
///
/// Models without a usable route are skipped and reported in the second value
/// so the extension can log them without failing.
#[must_use]
pub fn parse_catalog(
    body: &RawCatalog,
    api_base: &str,
    anthropic_base: &str,
) -> (Vec<CatalogModel>, Vec<String>) {
    let mut models = Vec::new();
    let mut skipped = Vec::new();
    for item in &body.data {
        match to_catalog_model(item, api_base, anthropic_base) {
            Some(model) => models.push(model),
            None => skipped.push(item.id.clone()),
        }
    }
    (models, skipped)
}

/// Model ids of every entry the provider verified as free.
#[must_use]
pub fn verified_free(model: &ModelInfo) -> bool {
    model.cost_class == CostClass::VerifiedFree
}

/// Catalog indexed by model id, for request-time validation.
#[must_use]
pub fn index(models: &[CatalogModel]) -> BTreeMap<String, CatalogModel> {
    models
        .iter()
        .map(|model| (model.info.id.model.clone(), model.clone()))
        .collect()
}
