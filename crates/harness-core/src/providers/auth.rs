//! Credential routing: giving a provider the credential the store holds for it,
//! and forgetting one on `/logout`.
//!
//! The login *flow* belongs to the provider — it asks the questions, opens
//! whatever it opens, and verifies what it got. The runtime only stores the
//! result and hands it back, so a browser flow and a pasted key are one code path
//! here. The interaction surface a flow receives ([`AuthRouter`]) is the same hub
//! a tool uses, so one frontend, one queue and one cancellation path cover
//! pickers, prompts and sign-in dialogs alike.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::api::{
    AuthInteraction, Credential, CredentialStore, HarnessError, InteractionOutcome,
    InteractionRequest, ProviderId,
};
use crate::providers::registry::ProviderRegistry;
use crate::runtime::interaction::{InteractionHub, InteractionSupport};

/// Gives every registered provider the credential the store holds for it.
///
/// Run before the first catalog fetch and again after a login, so a provider
/// never answers anonymously out of an ordering accident.
pub async fn adopt_stored(registry: &ProviderRegistry, store: &dyn CredentialStore) {
    for metadata in registry.metadata() {
        let Some(credential) = store.read(&metadata.id).await else {
            continue;
        };
        let Some(provider) = registry.provider(metadata.id.as_str()) else {
            continue;
        };
        tracing::debug!(provider = %metadata.id, "adopting the stored credential");
        provider.set_credential(credential);
    }
}

/// Forgets a provider's stored credential.
///
/// # Errors
///
/// Fails when the provider is not registered or the store cannot delete.
pub async fn forget(
    registry: &ProviderRegistry,
    store: &dyn CredentialStore,
    provider: &ProviderId,
) -> Result<(), HarnessError> {
    if registry.provider(provider.as_str()).is_none() {
        return Err(HarnessError::NoProvider(provider.to_string()));
    }
    store
        .delete(provider)
        .await
        .map_err(HarnessError::Message)?;
    tracing::info!(provider = %provider, "provider signed out");
    Ok(())
}

/// The interaction surface an auth flow receives.
///
/// It asks through the same hub a tool uses, so one frontend, one queue and one
/// cancellation path cover pickers, prompts and login dialogs alike.
pub struct AuthRouter {
    hub: Arc<InteractionHub>,
    support: InteractionSupport,
    cancel: CancellationToken,
}

impl std::fmt::Debug for AuthRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthRouter")
            .field("hub", &"interaction hub")
            .finish_non_exhaustive()
    }
}

impl AuthRouter {
    /// Builds the router a login flow receives.
    #[must_use]
    pub fn new(
        hub: Arc<InteractionHub>,
        support: InteractionSupport,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            hub,
            support,
            cancel,
        }
    }
}

#[async_trait]
impl AuthInteraction for AuthRouter {
    async fn ask(&self, request: InteractionRequest) -> Result<InteractionOutcome, HarnessError> {
        self.hub.request(request, &self.support, &self.cancel).await
    }

    fn progress(&self, message: &str) {
        // A login step is progress, not transcript: it is logged, and the
        // interface shows its own dialog. Publishing it as a message would put
        // "open this URL" in the conversation the model then reads.
        tracing::info!(target: "harness::auth", "{message}");
    }
}

/// Checks that a flow returned a credential for the provider that ran it.
pub fn expect_credential(
    credential: &Credential,
    provider: &ProviderId,
    method: &str,
) -> Result<(), HarnessError> {
    if credential.provider != *provider {
        return Err(HarnessError::Message(format!(
            "the `{method}` flow returned a credential for `{}`, not `{provider}`",
            credential.provider
        )));
    }
    Ok(())
}
