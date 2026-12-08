//! The stock authentication flows the engine can run for a provider.
//!
//! An API key is the same interaction for every vendor: one concealed field,
//! validated by the caller, turned into a [`Credential`]. The flow lives here so
//! an extension does not build a second form; a provider with a genuine
//! provider-specific flow (an external CLI, a device code) adds its own method
//! beside this one.

use std::sync::Arc;

use crate::api::{
    AuthInteraction, AuthMethod, AuthMethodKind, Credential, HarnessError, InteractionAnswer,
    InteractionOrigin, InteractionRequest, ProviderId, TextSpec,
};

use super::profile::PastedKey;

/// The pasted-key method for `provider`.
#[must_use]
pub fn api_key_method(provider: &ProviderId, spec: &PastedKey) -> AuthMethod {
    let captured = provider.to_owned();
    let label = spec.label.clone();
    let description = spec.description.clone();
    let placeholder = spec.placeholder.clone();
    let question = spec
        .description
        .clone()
        .unwrap_or_else(|| "Paste the key from the provider's console.".to_string());

    let mut method = AuthMethod::new(
        "api-key",
        label.clone(),
        AuthMethodKind::ApiKey,
        move |interaction: Arc<dyn AuthInteraction>| {
            let provider = captured.clone();
            let label = label.clone();
            let placeholder = placeholder.clone();
            let question = question.clone();
            Box::pin(async move {
                let mut field = TextSpec::new("API key").secret().described(question);
                if let Some(placeholder) = placeholder {
                    field = field.with_placeholder(placeholder);
                }
                let request = InteractionRequest::text(
                    InteractionOrigin::new("/login"),
                    label.clone(),
                    field,
                );
                let outcome = interaction.ask(request).await?;
                if let Some(InteractionAnswer::Text { value }) = outcome.answer()
                    && !value.trim().is_empty()
                {
                    return Ok(Credential::new(provider, "api-key", value.trim())
                        .labelled("pasted API key"));
                }
                Err(HarnessError::Message(
                    "the login was cancelled before a key was entered".to_string(),
                ))
            })
        },
    );
    if let Some(description) = description {
        method = method.described(description);
    }
    method
}
