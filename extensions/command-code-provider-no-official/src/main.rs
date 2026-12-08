//! The Command Code provider as an extension package.
//!
//! The same code runs in-process when the composition binary bundles it, and as
//! this program when it is installed as a package. The only difference is who
//! answers the calls: the runtime directly, or the protocol on stdin/stdout.

use std::sync::Arc;

use command_code_provider_no_official::{CommandCodeProvider, Config};

fn main() {
    // Logs go to stderr, which the host relays; stdout is the wire.
    harness_sdk::logging::init();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("command-code: no async runtime: {error}");
            std::process::exit(1);
        }
    };
    let identity = harness_sdk::extension::ExtensionIdentity {
        id: "command-code".to_string(),
        name: "Command Code".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        description: "Command Code models through the provider API".to_string(),
    };
    let served = runtime.block_on(async move {
        let provider = load().await;
        harness_sdk::extension::serve(identity, provider).await
    });
    if let Err(error) = served {
        eprintln!("command-code: {error}");
        std::process::exit(1);
    }
}

/// The provider, in whatever state its configuration allows.
///
/// A missing or unusable configuration is a *sign-in* state here: the runtime
/// needs a provider to reach so `/login` can fix it, and refusing to start would
/// take that away.
async fn load() -> Arc<dyn harness_sdk::Provider> {
    let config = Config::from_env().unwrap_or_else(|error| {
        eprintln!("command-code: {error}; starting without a key");
        // `from_env` validates the environment; when it refuses, the provider
        // still starts so the interface can report why and `/login` can run.
        Config::from_lookup(|_| None).expect("a keyless configuration is valid")
    });
    match command_code_provider_no_official::provider(config.clone()).await {
        Ok(provider) => Arc::new(provider),
        Err(error) => {
            eprintln!("command-code: {error}");
            Arc::new(CommandCodeProvider::unavailable(config, error.to_string()))
        }
    }
}
