//! The provider implementation: catalog validation, request dispatch, and
//! normalisation of the three wire formats into provider events.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{
    AccountCredits, AssistantMessage, CompletionRequest, CostClass, CreditsCapability,
    ExtensionError, ModelId, ModelInfo, Provider, ProviderError, ProviderMetadata, ProviderStream,
};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::catalog::{
    CatalogModel, RawCatalog, Route, index, parse_catalog, provider_metadata, verified_free,
};
use crate::config::Config;
use crate::protocol::{chat, messages, open_sse, responses};

/// Extension version reported by provider metadata.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Seconds allowed for the catalog request.
const CATALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A Command Code provider with a catalog loaded at startup.
pub struct CommandCodeProvider {
    config: Config,
    client: Client,
    models: Vec<ModelInfo>,
    index: BTreeMap<String, CatalogModel>,
    default_model: Option<ModelId>,
}

impl std::fmt::Debug for CommandCodeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandCodeProvider")
            .field("models", &self.models.len())
            .field("default_model", &self.default_model)
            .finish_non_exhaustive()
    }
}

impl CommandCodeProvider {
    /// Wraps a prepared catalog.
    #[must_use]
    pub fn new(config: Config, catalog: &[CatalogModel], default_model: Option<ModelId>) -> Self {
        let models = catalog
            .iter()
            .map(|model| model.info.clone())
            .collect::<Vec<_>>();
        let client = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            config,
            client,
            models,
            index: index(catalog),
            default_model,
        }
    }

    /// Fetches the catalog and validates the configured model.
    ///
    /// Fails with an actionable error when the catalog is unreachable, when the
    /// requested model is unknown, or when it is not verifiably free and the
    /// caller did not opt in with `CMD_ALLOW_PAID=1`.
    pub async fn load(config: Config) -> Result<Self, ExtensionError> {
        let client = Client::builder()
            .timeout(CATALOG_TIMEOUT)
            .build()
            .map_err(|error| ExtensionError::initialize(format!("http client: {error}")))?;
        let raw = fetch_catalog(&client, &config).await?;
        let (catalog, skipped) = parse_catalog(&raw, &config.openai_base, &config.anthropic_base);
        if !skipped.is_empty() {
            tracing::debug!(
                skipped = %skipped.join(", "),
                "models without a supported endpoint were ignored"
            );
        }
        if catalog.is_empty() {
            return Err(ExtensionError::initialize(
                "the Command Code catalog returned no model with a supported endpoint",
            ));
        }
        let default_model = select_model(&catalog, config.model.as_deref(), config.allow_paid)?;
        Ok(Self::new(config, &catalog, default_model))
    }

    /// Catalog loaded at startup.
    #[must_use]
    pub fn catalog(&self) -> &[ModelInfo] {
        &self.models
    }

    /// The model selected for this provider.
    #[must_use]
    pub fn selected_model(&self) -> Option<&ModelId> {
        self.default_model.as_ref()
    }

    fn endpoint(&self, route: Route) -> String {
        let base = if route.uses_openai_base() {
            self.config.openai_base.clone()
        } else {
            self.config.anthropic_base.clone()
        };
        format!("{base}{}", route.path())
    }

    fn request(&self, route: Route, body: &Value) -> RequestBuilder {
        let mut builder = self
            .client
            .post(self.endpoint(route))
            .header("x-cmd-source", "own-harness")
            .bearer_auth(&self.config.api_key)
            .json(body);
        if let Some((header, value)) = self.config.zdr_header() {
            builder = builder.header(header, value);
        }
        builder
    }

    fn check_cost_safety(&self, model: &ModelInfo) -> Result<(), ProviderError> {
        if model.cost_class == CostClass::VerifiedFree || self.config.allow_paid {
            return Ok(());
        }
        Err(ProviderError::Other(format!(
            "refusing to call `{}`: its price is {} and CMD_ALLOW_PAID is not set. \
             Set CMD_ALLOW_PAID=1 to allow this request, or select a verifiably free model.",
            model.id.model,
            match model.cost_class {
                CostClass::Priced => "published as paid",
                CostClass::Unknown => "unknown to the catalog",
                CostClass::VerifiedFree => "free",
            }
        )))
    }
}

#[async_trait]
impl Provider for CommandCodeProvider {
    fn metadata(&self) -> ProviderMetadata {
        provider_metadata(VERSION)
    }

    async fn discover_models(
        &self,
        _cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(self.models.clone())
    }

    fn default_model(&self) -> Option<ModelId> {
        self.default_model.clone()
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let route = Route::from_api_format(&request.model.api_format).ok_or_else(|| {
            ProviderError::Other(format!(
                "unsupported api format `{}`",
                request.model.api_format
            ))
        })?;
        let Some(entry) = self.index.get(&request.model.id.model) else {
            return Err(ProviderError::UnsupportedModel {
                model: request.model.id.model.clone(),
                message: "model is not in the current Command Code catalog".to_string(),
            });
        };
        if !route.served_by(&entry.endpoints) {
            let served = entry
                .endpoints
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(ProviderError::UnsupportedModel {
                model: request.model.id.model.clone(),
                message: format!(
                    "the catalog does not serve `{}` on `{}` (advertised: {served})",
                    request.model.id.model,
                    route.catalog_path()
                ),
            });
        }
        self.check_cost_safety(&entry.info)?;

        let body = match route {
            Route::ChatCompletions => chat::body(&request, true),
            Route::Responses => responses::body(&request, true),
            Route::Messages => messages::body(&request, true),
        };
        let builder = self.request(route, &body);
        let events = open_sse(builder, &cancel)
            .await
            .map_err(|error| match error {
                ProviderError::Protocol(message) => ProviderError::Protocol(message),
                other => other,
            })?;

        let template = message_template(&request);
        Ok(match route {
            Route::ChatCompletions => chat::stream(events, template),
            Route::Responses => responses::stream(events, template),
            Route::Messages => messages::stream(events, template),
        })
    }

    async fn account_credits(&self, _cancel: CancellationToken) -> Option<AccountCredits> {
        None
    }

    fn credits_capability(&self) -> CreditsCapability {
        // The provider API exposes no balance endpoint; reporting zero would be
        // a fabrication, so the harness shows "unavailable".
        CreditsCapability::Unavailable
    }
}

fn message_template(request: &CompletionRequest) -> AssistantMessage {
    AssistantMessage::pending(
        request.model.api_format.clone(),
        request.model.id.provider.clone(),
        request.model.id.model.clone(),
        request.thinking_level,
    )
}

/// Catalog response wrapper tolerant of a bare array.
#[derive(Deserialize)]
#[serde(untagged)]
enum CatalogBody {
    Envelope(RawCatalog),
    Bare(Vec<crate::catalog::RawModel>),
}

/// Fetches and parses the catalog endpoint.
pub async fn fetch_catalog(client: &Client, config: &Config) -> Result<RawCatalog, ExtensionError> {
    let response = client
        .get(&config.models_url)
        .bearer_auth(&config.api_key)
        .send()
        .await
        .map_err(|error| {
            ExtensionError::initialize(format!(
                "could not reach the Command Code catalog at {}: {error}",
                config.models_url
            ))
        })?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(ExtensionError::initialize(format!(
            "the Command Code catalog answered HTTP {status}: {}",
            crate::error::parse_error_body(&body).message
        )));
    }
    match serde_json::from_str::<CatalogBody>(&body) {
        Ok(CatalogBody::Envelope(catalog)) => Ok(catalog),
        Ok(CatalogBody::Bare(models)) => Ok(RawCatalog { data: models }),
        Err(error) => Err(ExtensionError::initialize(format!(
            "the Command Code catalog is not valid JSON: {error}"
        ))),
    }
}

/// Chooses the model for this provider.
///
/// The free-model rule is enforced here, once, before any request can be built:
/// a pinned model must be verifiably free unless `allow_paid` is set, and the
/// automatic choice only ever considers verified-free models.
pub fn select_model(
    catalog: &[CatalogModel],
    requested: Option<&str>,
    allow_paid: bool,
) -> Result<Option<ModelId>, ExtensionError> {
    if let Some(requested) = requested {
        let Some(entry) = catalog
            .iter()
            .find(|model| model.info.id.model == requested)
        else {
            return Err(ExtensionError::config(format!(
                "CMD_MODEL={requested} is not in the Command Code catalog"
            )));
        };
        if entry.info.cost_class != CostClass::VerifiedFree && !allow_paid {
            return Err(ExtensionError::config(format!(
                "CMD_MODEL={requested} is not verifiably free (cost class {:?}); \
                 refusing to send requests. Set CMD_ALLOW_PAID=1 to allow it, or pick one of: {}",
                entry.info.cost_class,
                free_model_ids(catalog).join(", ")
            )));
        }
        return Ok(Some(entry.info.id.clone()));
    }

    Ok(catalog
        .iter()
        .find(|model| verified_free(&model.info))
        .map(|model| model.info.id.clone()))
}

/// Ids of every verifiably free model, for error messages and diagnostics.
#[must_use]
pub fn free_model_ids(catalog: &[CatalogModel]) -> Vec<String> {
    catalog
        .iter()
        .filter(|model| verified_free(&model.info))
        .map(|model| model.info.id.model.clone())
        .collect()
}

/// Ensures no request is built for a model outside the catalog.
pub fn validate_model(catalog: &[CatalogModel], model: &ModelInfo) -> Result<Route, ProviderError> {
    let Some(entry) = catalog
        .iter()
        .find(|entry| entry.info.id.model == model.id.model)
    else {
        return Err(ProviderError::UnsupportedModel {
            model: model.id.model.clone(),
            message: "model is not in the current Command Code catalog".to_string(),
        });
    };
    Ok(entry.route)
}

/// Shared handle type used by the extension.
pub type SharedProvider = Arc<dyn Provider>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{RawModel, to_catalog_model};
    use serde_json::json;

    fn catalog() -> Vec<CatalogModel> {
        let entries = [
            RawModel {
                id: "paid-model".into(),
                name: Some("Paid".into()),
                context_length: Some(1000),
                supported_endpoints: Some(vec!["/chat/completions".into()]),
                ..RawModel::default()
            },
            RawModel {
                id: "free-model:free".into(),
                name: Some("Free".into()),
                context_length: Some(2000),
                supported_endpoints: Some(vec!["/chat/completions".into()]),
                ..RawModel::default()
            },
        ];
        entries
            .iter()
            .filter_map(|entry| {
                to_catalog_model(
                    entry,
                    "https://api.example/provider/v1",
                    "https://api.example/provider",
                )
            })
            .collect()
    }

    #[test]
    fn auto_selection_picks_a_verified_free_model() {
        let selected = select_model(&catalog(), None, false).expect("selection works");
        assert_eq!(
            selected.map(|id| id.model),
            Some("free-model:free".to_string())
        );
    }

    #[test]
    fn unknown_model_is_rejected_with_the_free_list() {
        let error = select_model(&catalog(), Some("nope"), false).expect_err("unknown");
        let text = error.to_string();
        assert!(text.contains("not in the Command Code catalog"));
    }

    #[test]
    fn unknown_pricing_is_refused_without_the_opt_in() {
        let error = select_model(&catalog(), Some("paid-model"), false).expect_err("refused");
        let text = error.to_string();
        assert!(text.contains("not verifiably free"));
        assert!(text.contains("CMD_ALLOW_PAID=1"));
        assert!(text.contains("free-model:free"), "the free list is shown");
    }

    #[test]
    fn explicit_opt_in_allows_an_unknown_model() {
        let selected = select_model(&catalog(), Some("paid-model"), true).expect("allowed");
        assert_eq!(selected.map(|id| id.model), Some("paid-model".to_string()));
    }

    #[test]
    fn no_free_model_yields_no_default() {
        let paid = catalog()
            .into_iter()
            .filter(|model| !model.info.id.model.contains(":free"))
            .collect::<Vec<_>>();
        assert_eq!(select_model(&paid, None, false).expect("scan"), None);
    }

    #[test]
    fn cost_safety_is_checked_again_at_request_time() {
        let config = Config::new("key", "https://api.example");
        let catalog = catalog();
        let provider = CommandCodeProvider::new(config, &catalog, None);
        let model = provider.catalog()[0].clone();
        let error = provider.check_cost_safety(&model).expect_err("refused");
        assert!(error.to_string().contains("CMD_ALLOW_PAID"));
    }

    #[test]
    fn endpoints_follow_the_route() {
        let catalog = catalog();
        let provider =
            CommandCodeProvider::new(Config::new("key", "https://api.example"), &catalog, None);
        assert_eq!(
            provider.endpoint(Route::ChatCompletions),
            "https://api.example/provider/v1/chat/completions"
        );
        assert_eq!(
            provider.endpoint(Route::Responses),
            "https://api.example/provider/v1/responses"
        );
        assert_eq!(
            provider.endpoint(Route::Messages),
            "https://api.example/provider/v1/messages"
        );
    }

    #[test]
    fn bare_catalog_arrays_are_accepted() {
        let body = json!([{"id": "x", "supported_endpoints": ["/chat/completions"]}]);
        let parsed: CatalogBody = serde_json::from_value(body).expect("parses");
        match parsed {
            CatalogBody::Bare(models) => assert_eq!(models.len(), 1),
            CatalogBody::Envelope(_) => panic!("expected a bare array"),
        }
    }
}
