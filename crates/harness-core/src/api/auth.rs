//! Credentials: how a provider is signed in, and where the result is kept.
//!
//! A provider that needs an account declares *methods* — a pasted API key, a
//! browser flow, a command the user runs themselves — and the runtime asks one
//! of them through the interaction contract, exactly as `/model` asks for a
//! choice. Nothing here opens a browser or reads a file: the contract is data,
//! and the composition layer owns the store and the prompts.
//!
//! The split mirrors what a coding agent needs and nothing more:
//!
//! * [`AuthMethod`] says *what the user has to do* (`ApiKey`, `Browser`,
//!   `External`), so an interface can present the same three shapes for every
//!   provider instead of one dialog per vendor.
//! * [`Credential`] is the *result*, and its `Debug` is redacted: a credential
//!   travels through logs, snapshots and error messages, so the secret must not
//!   be reachable from a format string.
//! * [`CredentialStore`] is app-owned, one credential per provider id. The
//!   provider never writes a file and the core never sees a path.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::api::error::HarnessError;
use crate::api::ids::ProviderId;
use crate::api::interaction::{InteractionKind, InteractionRequest};

/// A refusal or failure while signing in.
pub type AuthError = HarnessError;

/// How a user signs in to a provider.
///
/// The three kinds are deliberately vendor-neutral: an interface renders one
/// dialog per kind, and a new provider picks a kind instead of inventing steps
/// the frontend has never seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethodKind {
    /// The user pastes a token. One question, answered in the interface.
    ApiKey,
    /// The user approves in a browser. The provider supplies the URL and then
    /// either receives a code to paste back or is told the callback completed.
    Browser,
    /// The user runs a command of their own (the vendor's CLI, for example) and
    /// the provider then finds the credential. Nothing is asked in the
    /// interface except whether to retry.
    External,
}

impl fmt::Display for AuthMethodKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ApiKey => "api key",
            Self::Browser => "browser",
            Self::External => "external",
        })
    }
}

/// One way to sign in to a provider.
///
/// `login` is the whole flow: it asks the user what it needs through the
/// interaction contract, verifies the result with the provider, and returns the
/// credential to store. The runtime never interprets the steps, so a browser
/// flow and a pasted key are one code path.
///
/// Defined as a struct of data plus one closure rather than a trait, because a
/// method has no identity of its own: the provider id and the method id name it.
#[derive(Clone)]
pub struct AuthMethod {
    /// Stable id, unique within the provider (`"api-key"`, `"browser"`).
    pub id: String,
    /// Text the user reads in the chooser (`"Sign in with an API key"`).
    pub label: String,
    /// One line of explanation under the label.
    pub description: Option<String>,
    /// What the user has to do, for interfaces that group methods by kind.
    pub kind: AuthMethodKind,
    /// Runs the flow and returns the credential to store.
    ///
    /// The method asks for everything it needs through `login.interaction`, so
    /// a headless composition can answer a `Browser` method with a pasted code
    /// and an `ApiKey` method with a value from its own input.
    pub login: Arc<dyn Fn(Arc<dyn AuthInteraction>) -> AuthFuture + Send + Sync>,
}

impl fmt::Debug for AuthMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthMethod")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl AuthMethod {
    /// A method of the given kind whose flow is `login`.
    #[must_use]
    pub fn new<F>(
        id: impl Into<String>,
        label: impl Into<String>,
        kind: AuthMethodKind,
        login: F,
    ) -> Self
    where
        F: Fn(Arc<dyn AuthInteraction>) -> AuthFuture + Send + Sync + 'static,
    {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
            kind,
            login: Arc::new(login),
        }
    }

    /// Sets the explanation.
    #[must_use]
    pub fn described(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

/// A logged-in credential, as the provider will use it.
///
/// The value is opaque to the runtime: it is stored under the provider id,
/// carried back to the provider on the next request, and never inspected. That
/// keeps a short-lived OAuth token and a long-lived API key on one path.
///
/// The secret is serialised over an extension's own pipe, which is how a process
/// extension hands a credential back into the runtime. It must never be logged:
/// `Debug` is redacted, and every log site prints the method, not the value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    /// Provider the credential belongs to.
    pub provider: ProviderId,
    /// The method that produced it.
    pub method: String,
    /// The secret, or token set, in whatever shape the provider round-trips.
    pub secret: String,
    /// Explanation for the status panel (`"Command Code account"`, `"~/.commandcode/auth.json"`).
    pub label: Option<String>,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("provider", &self.provider)
            .field("method", &self.method)
            .field("secret", &"<redacted>")
            .field("label", &self.label)
            .finish()
    }
}

impl Credential {
    /// A credential for `provider`, produced by `method`.
    #[must_use]
    pub fn new(provider: ProviderId, method: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            provider,
            method: method.into(),
            secret: secret.into(),
            label: None,
        }
    }

    /// Sets the label shown in the status panel.
    #[must_use]
    pub fn labelled(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }
}

/// Where credentials live. Owned by the composition layer.
///
/// One credential per provider id: signing in again replaces it, and the
/// runtime never holds two. Implementations are expected to write with
/// owner-only permissions and atomically, but that is their business — the
/// contract only says what a caller may observe.
#[async_trait]
pub trait CredentialStore: Send + Sync {
    /// The stored credential for `provider`, when there is one.
    async fn read(&self, provider: &ProviderId) -> Option<Credential>;

    /// Stores a credential, replacing any previous one for that provider.
    async fn write(&self, credential: Credential) -> Result<(), String>;

    /// Removes the stored credential, if any.
    async fn delete(&self, provider: &ProviderId) -> Result<(), String>;
}

/// What a sign-in produced, for the note the interface shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginReport {
    /// Provider that was signed in.
    pub provider: ProviderId,
    /// Method the user chose.
    pub method: String,
    /// Text describing the result, never the secret.
    pub summary: String,
}

/// What a login flow may ask the user and tell them.
///
/// It is the interaction contract plus one-way progress messages, so a flow can
/// say "open this URL, waiting…" without opening a dialog per line.
#[async_trait]
pub trait AuthInteraction: Send + Sync {
    /// Asks the user one question and returns the validated answer.
    ///
    /// `kind` is the interaction the caller needs; the runtime routes it to a
    /// frontend that declared it, and returns
    /// [`crate::api::interaction::InteractionError::NoFrontend`] otherwise, so a
    /// flow that cannot be presented fails with a message instead of waiting.
    async fn ask(
        &self,
        request: InteractionRequest,
    ) -> Result<crate::api::interaction::InteractionOutcome, HarnessError>;

    /// Reports progress the user should see while the flow runs.
    fn progress(&self, message: &str);
}

/// Cancellation, so a flow that is waiting on a browser can be stopped.
pub type AuthFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Credential, AuthError>> + Send>>;

/// Interaction kinds an auth flow is allowed to need.
///
/// A frontend that presents these can drive every method, which is what makes
/// the flow discoverable: `/login` refuses up front instead of failing halfway.
#[must_use]
pub fn supported_interaction_kinds() -> &'static [InteractionKind] {
    &[
        InteractionKind::SelectOne,
        InteractionKind::Text,
        InteractionKind::Confirm,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credential_never_prints_its_secret() {
        let credential =
            Credential::new(ProviderId::new("command-code"), "api-key", "sk-live-1234")
                .labelled("account");
        let printed = format!("{credential:?}");
        assert!(!printed.contains("sk-live-1234"), "{printed}");
        assert!(printed.contains("<redacted>"), "{printed}");
        assert!(printed.contains("api-key"), "{printed}");
    }

    #[test]
    fn a_method_prints_its_shape_and_not_its_closure() {
        let method = AuthMethod::new(
            "api-key",
            "Sign in with an API key",
            AuthMethodKind::ApiKey,
            |_| Box::pin(async { Err(HarnessError::Message("unused".to_string())) }),
        );
        let printed = format!("{method:?}");
        assert!(printed.contains("api-key"), "{printed}");
        assert!(printed.contains("ApiKey"), "{printed}");
    }

    #[test]
    fn the_kinds_are_vendor_neutral_and_readable() {
        assert_eq!(AuthMethodKind::ApiKey.to_string(), "api key");
        assert_eq!(AuthMethodKind::Browser.to_string(), "browser");
        assert_eq!(AuthMethodKind::External.to_string(), "external");
    }
}
