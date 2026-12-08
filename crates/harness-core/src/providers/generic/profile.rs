//! What a provider extension declares: endpoints, authentication, catalog and
//! the two policies the core applies on its behalf.
//!
//! A profile is data, not an execution path. The engine reads it and runs the
//! request, the catalog and the credential lifecycle itself; an extension that
//! needs behaviour outside the profile implements [`crate::api::Provider`]
//! directly instead (the explicit escape hatch).

use std::sync::Arc;

use crate::api::{ApiFormat, AuthMethod, ModelInfo, ProviderError, ProviderMetadata};
use crate::providers::transport::error::{ErrorBody, classify_with};

use super::catalog::CatalogSpec;

/// A provider status the engine may classify on its own.
///
/// The rule runs before the shared table, so a vendor can map one status (a
/// policy refusal, a documented limit) without the shared layer learning it.
pub type ClassifyFn = Arc<dyn Fn(u16, &ErrorBody) -> Option<ProviderError> + Send + Sync>;

/// One streamable endpoint the provider serves.
#[derive(Clone, Debug)]
pub struct RouteDefinition {
    /// Wire format this endpoint speaks.
    pub protocol: ApiFormat,
    /// Absolute URL, built from the provider's configured base.
    pub url: String,
    /// Headers this route needs beyond authentication (`anthropic-version`, a
    /// vendor routing flag).
    pub headers: Vec<(String, String)>,
}

impl RouteDefinition {
    /// A route with no extra headers.
    #[must_use]
    pub fn new(protocol: ApiFormat, url: impl Into<String>) -> Self {
        Self {
            protocol,
            url: url.into(),
            headers: Vec::new(),
        }
    }

    /// Adds one header this route sends on every request.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// How a credential is attached to a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthScheme {
    /// `Authorization: Bearer <secret>`.
    Bearer,
    /// A provider-named header, for example `x-api-key`.
    Header(String),
    /// The provider needs no credential.
    None,
}

/// The stock pasted-key method the core can offer on a provider's behalf.
#[derive(Clone, Debug)]
pub struct PastedKey {
    /// Chooser label (`"Sign in with an API key"`).
    pub label: String,
    /// One line of explanation.
    pub description: Option<String>,
    /// Example shown while the field is empty.
    pub placeholder: Option<String>,
}

impl PastedKey {
    /// A labelled pasted-key method.
    #[must_use]
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            description: None,
            placeholder: None,
        }
    }

    /// Sets the explanation.
    #[must_use]
    pub fn described(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the example text.
    #[must_use]
    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }
}

/// Authentication requirements and the methods a provider offers.
///
/// The engine reads the environment variables, injects the secret into requests
/// and builds the pasted-key flow. A provider only adds the methods that are
/// genuinely its own (for example an external CLI login).
pub struct AuthSpec {
    /// How a secret is attached.
    pub scheme: AuthScheme,
    /// Environment variables consulted, in priority order, when no explicit
    /// secret was supplied.
    pub env_vars: Vec<String>,
    /// A secret the composition already resolved (`/login`, a test, a vendor's
    /// auth file). It wins over the environment.
    pub initial_secret: Option<String>,
    /// Provider-specific methods, offered before the stock pasted key.
    pub methods: Vec<AuthMethod>,
    /// The stock pasted-key method, when the provider accepts a pasted key.
    pub pasted_key: Option<PastedKey>,
}

impl Default for AuthSpec {
    fn default() -> Self {
        Self {
            scheme: AuthScheme::Bearer,
            env_vars: Vec::new(),
            initial_secret: None,
            methods: Vec::new(),
            pasted_key: None,
        }
    }
}

impl AuthSpec {
    /// A bearer-token provider whose secret comes from the environment.
    #[must_use]
    pub fn bearer(env_vars: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            scheme: AuthScheme::Bearer,
            env_vars: env_vars.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// Uses a provider-named credential header instead of `Authorization`.
    #[must_use]
    pub fn with_scheme(mut self, scheme: AuthScheme) -> Self {
        self.scheme = scheme;
        self
    }

    /// Seeds a secret the composition already resolved.
    #[must_use]
    pub fn with_secret(mut self, secret: impl Into<String>) -> Self {
        self.initial_secret = Some(secret.into());
        self
    }

    /// Adds a provider-specific login method.
    #[must_use]
    pub fn with_method(mut self, method: AuthMethod) -> Self {
        self.methods.push(method);
        self
    }

    /// Adds the stock pasted-key method.
    #[must_use]
    pub fn with_pasted_key(mut self, pasted: PastedKey) -> Self {
        self.pasted_key = Some(pasted);
        self
    }

    /// The secret in force before `/login` runs: the composition's pick, then
    /// the first non-empty environment variable.
    #[must_use]
    pub fn resolve_secret(&self) -> Option<String> {
        self.initial_secret
            .as_deref()
            .and_then(non_empty)
            .map(str::to_string)
            .or_else(|| {
                self.env_vars
                    .iter()
                    .filter_map(|name| std::env::var(name).ok())
                    .find_map(|value| non_empty(&value).map(str::to_string))
            })
    }
}

fn non_empty(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// When the engine may spend money without an explicit model choice.
///
/// The catalog's [`crate::api::CostClass`] is the evidence: a model the provider
/// proves free is always callable, and a priced or unknown one needs the user's
/// opt-in. Unknown is never treated as zero.
#[derive(Clone, Debug, Default)]
pub struct CostPolicy {
    /// Allow a model the catalog prices as paid.
    pub allow_priced: bool,
    /// Allow a model whose price the catalog does not state.
    pub allow_unknown: bool,
    /// Appended to the refusal so the message names the provider's own opt-in.
    pub hint: Option<String>,
}

impl CostPolicy {
    /// A policy that allows nothing whose price is not proven zero.
    #[must_use]
    pub fn strict() -> Self {
        Self::default()
    }

    /// A policy for a provider whose catalog prices everything it serves.
    #[must_use]
    pub fn allow_all() -> Self {
        Self {
            allow_priced: true,
            allow_unknown: true,
            hint: None,
        }
    }

    /// Allows priced and unknown models, for an explicit opt-in.
    #[must_use]
    pub fn permissive(mut self, allow: bool) -> Self {
        self.allow_priced = allow;
        self.allow_unknown = allow;
        self
    }

    /// Sets the provider-specific opt-in hint.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Refuses a model whose price this policy does not cover.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Other`] with the cost class and the opt-in hint.
    pub fn check(&self, model: &ModelInfo) -> Result<(), ProviderError> {
        use crate::api::CostClass;
        let allowed = match model.cost_class {
            CostClass::VerifiedFree => true,
            CostClass::Priced => self.allow_priced,
            CostClass::Unknown => self.allow_unknown,
        };
        if allowed {
            return Ok(());
        }
        let price = match model.cost_class {
            CostClass::Priced => "published as paid",
            CostClass::Unknown => "unknown to the catalog",
            CostClass::VerifiedFree => "free",
        };
        let hint = self
            .hint
            .as_deref()
            .map_or(String::new(), |hint| format!(" {hint}"));
        Err(ProviderError::Other(format!(
            "refusing to call `{}`: its price is {price} and this run has no explicit opt-in.\
             {hint}",
            model.id
        )))
    }

    /// True when automatic selection may choose this model.
    #[must_use]
    pub fn allows(&self, model: &ModelInfo) -> bool {
        self.check(model).is_ok()
    }
}

/// How the engine chooses a model when the user pinned none.
///
/// `preferred` is the provider's own default; the free rule keeps an unattended
/// choice from spending money, and `allow_paid` is the provider's explicit opt-in
/// (it also gates the pinned model).
#[derive(Clone, Debug)]
pub struct SelectionPolicy {
    /// The provider's preferred model id, used when it is allowed.
    pub preferred: Option<String>,
    /// A model the user pinned; it must exist and be allowed.
    pub pinned: Option<String>,
    /// Only a model the catalog proves free may be chosen automatically.
    pub require_verified_free: bool,
    /// The user opted in to paid or unknown models.
    pub allow_paid: bool,
}

impl Default for SelectionPolicy {
    fn default() -> Self {
        Self {
            preferred: None,
            pinned: None,
            require_verified_free: false,
            allow_paid: true,
        }
    }
}

impl SelectionPolicy {
    /// A policy that only ever chooses a verified-free model automatically.
    #[must_use]
    pub fn verified_free_only() -> Self {
        Self {
            preferred: None,
            pinned: None,
            require_verified_free: true,
            allow_paid: false,
        }
    }

    /// Sets the provider's preferred default.
    #[must_use]
    pub fn with_preferred(mut self, model: impl Into<String>) -> Self {
        self.preferred = Some(model.into());
        self
    }

    /// Sets the model the user pinned.
    #[must_use]
    pub fn with_pinned(mut self, model: impl Into<String>) -> Self {
        self.pinned = Some(model.into());
        self
    }

    /// Sets the explicit paid-model opt-in.
    #[must_use]
    pub fn with_allow_paid(mut self, allow: bool) -> Self {
        self.allow_paid = allow;
        self
    }

    /// True when `model` may be chosen automatically.
    #[must_use]
    pub fn allows(&self, model: &ModelInfo) -> bool {
        if !self.require_verified_free || self.allow_paid {
            return true;
        }
        model.cost_class == crate::api::CostClass::VerifiedFree
    }

    /// Checks a pinned model against the catalog.
    ///
    /// # Errors
    ///
    /// Fails when the pinned model is absent, or is not allowed by the free rule.
    pub fn validate(&self, models: &[ModelInfo], provider_name: &str) -> Result<(), ProviderError> {
        let Some(pinned) = self.pinned.as_deref() else {
            return Ok(());
        };
        let Some(model) = models.iter().find(|model| model.id.model == pinned) else {
            return Err(ProviderError::Other(format!(
                "the pinned model `{pinned}` is not in the {provider_name} catalog"
            )));
        };
        if self.allows(model) {
            return Ok(());
        }
        let free = models
            .iter()
            .filter(|model| model.cost_class == crate::api::CostClass::VerifiedFree)
            .map(|model| model.id.model.clone())
            .collect::<Vec<_>>();
        let free = if free.is_empty() {
            "the catalog advertises no verified-free model".to_string()
        } else {
            format!("choose one of: {}", free.join(", "))
        };
        Err(ProviderError::Other(format!(
            "the pinned model `{pinned}` is not verifiably free and this run has no explicit \
             opt-in; {free}"
        )))
    }

    /// The model to use, honouring the pin, the preference and the free rule.
    #[must_use]
    pub fn select<'a>(&self, models: &'a [ModelInfo]) -> Option<&'a ModelInfo> {
        if let Some(pinned) = self.pinned.as_deref() {
            let model = models.iter().find(|model| model.id.model == pinned)?;
            return self.allows(model).then_some(model);
        }
        if let Some(preferred) = self.preferred.as_deref()
            && let Some(model) = models
                .iter()
                .find(|model| model.id.model == preferred && self.allows(model))
        {
            return Some(model);
        }
        models.iter().find(|model| self.allows(model))
    }
}

/// Everything an extension declares about its provider.
pub struct ProviderProfile {
    /// Identity and display name.
    pub metadata: ProviderMetadata,
    /// Endpoints, one per wire format the provider serves.
    pub routes: Vec<RouteDefinition>,
    /// Authentication requirements and methods.
    pub auth: AuthSpec,
    /// Where the catalog is fetched and how it is parsed.
    pub catalog: CatalogSpec,
    /// When requests may spend money.
    pub cost: CostPolicy,
    /// How a default model is chosen.
    pub selection: SelectionPolicy,
    /// Largest request body this provider accepts; `usize::MAX` means no limit.
    pub body_limit_bytes: usize,
    /// A provider status checked before the shared HTTP table.
    pub classifier: Option<ClassifyFn>,
    /// What `readiness()` says before a credential exists.
    pub not_signed_in: Option<String>,
}

impl ProviderProfile {
    /// A profile with no routes, no credential and a strict cost policy.
    #[must_use]
    pub fn new(metadata: ProviderMetadata, catalog: CatalogSpec) -> Self {
        Self {
            metadata,
            routes: Vec::new(),
            auth: AuthSpec::default(),
            catalog,
            cost: CostPolicy::strict(),
            selection: SelectionPolicy::default(),
            body_limit_bytes: usize::MAX,
            classifier: None,
            not_signed_in: None,
        }
    }

    /// Adds a streamable endpoint.
    #[must_use]
    pub fn with_route(mut self, route: RouteDefinition) -> Self {
        self.routes.push(route);
        self
    }

    /// Sets authentication.
    #[must_use]
    pub fn with_auth(mut self, auth: AuthSpec) -> Self {
        self.auth = auth;
        self
    }

    /// Sets the cost policy.
    #[must_use]
    pub fn with_cost(mut self, cost: CostPolicy) -> Self {
        self.cost = cost;
        self
    }

    /// Sets the model selection policy.
    #[must_use]
    pub fn with_selection(mut self, selection: SelectionPolicy) -> Self {
        self.selection = selection;
        self
    }

    /// Sets the request body limit.
    #[must_use]
    pub fn with_body_limit(mut self, bytes: usize) -> Self {
        self.body_limit_bytes = bytes;
        self
    }

    /// Sets the provider-specific classification rule.
    #[must_use]
    pub fn with_classifier(mut self, classifier: ClassifyFn) -> Self {
        self.classifier = Some(classifier);
        self
    }

    /// Sets the message shown while no credential is available.
    #[must_use]
    pub fn with_not_signed_in(mut self, message: impl Into<String>) -> Self {
        self.not_signed_in = Some(message.into());
        self
    }

    /// The endpoint for one wire format, when the provider serves it.
    #[must_use]
    pub fn route_for(&self, protocol: &ApiFormat) -> Option<&RouteDefinition> {
        self.routes.iter().find(|route| &route.protocol == protocol)
    }

    /// Classifies a failed response with the vendor rule first, then the shared
    /// table.
    #[must_use]
    pub fn classify(&self, status: u16, body: &str) -> ProviderError {
        classify_with(status, body, |status, parsed| {
            self.classifier
                .as_ref()
                .and_then(|classifier| classifier(status, parsed))
        })
    }

    /// The readiness note before a credential exists.
    #[must_use]
    pub fn not_signed_in_message(&self) -> String {
        self.not_signed_in
            .clone()
            .unwrap_or_else(|| "not signed in: run /login".to_string())
    }
}
