//! The extension development kit.
//!
//! An extension — a provider, a tool, a policy, a command, a frontend — is
//! written against this crate. It exposes the engine's contract ([`crate::api`])
//! and the services an extension needs, without exposing the runtime:
//!
//! | Module | What an extension finds there |
//! |---|---|
//! | [`provider`] | the [`Provider`] trait, its request/event vocabulary, model metadata, auth, and the reusable transport and protocol adapters |
//! | [`tool`] | the [`Tool`] trait, descriptors and the call context |
//! | [`command`] | the [`Command`] trait, its descriptor and outcome |
//! | [`policy`] | the tool-call policy contract |
//! | [`hook`] | the pipeline hooks |
//! | [`config`] | composition-supplied configuration, read through typed getters |
//! | [`context`] | the [`ExtensionContext`] an extension registers through |
//! | [`logging`] | diagnostics for an extension process |
//! | [`extension`] | the extension trait, manifest, lifecycle, and the process wire (`serve`) |
//!
//! Nothing else from the engine is reachable through this crate: runtime state,
//! the agent loop, the event bus and the extension host stay internal. That is
//! the boundary the SDK exists to draw.
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use async_trait::async_trait;
//! use harness_sdk::extension::{ExtensionContext, ExtensionError};
//!
//! # struct MyExtension;
//! # #[async_trait]
//! # impl harness_sdk::extension::HarnessExtension for MyExtension {
//! #   fn manifest(&self) -> harness_sdk::extension::ExtensionManifest { unimplemented!() }
//! #   async fn initialize(&self, _: &ExtensionContext) -> Result<(), ExtensionError> { Ok(()) }
//! # }
//! ```
//!
//! The contract vocabulary is also re-exported at the crate root, so an
//! extension can write `harness_sdk::Message` rather than reach into the engine.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod command;
pub mod config;
pub mod context;
pub mod extension;
pub mod hook;
pub mod logging;
pub mod policy;
pub mod provider;
pub mod tool;

/// The contract vocabulary, under its engine name.
///
/// This is a re-export, not a copy: the runtime and every extension speak the
/// same types, so a message produced by an extension is the message the loop
/// stores.
pub use harness_core::api;

/// The whole contract vocabulary at the crate root.
///
/// This is the deliberate public surface an extension is expected to `use`: the
/// engine's contract is exactly what an extension author needs, and re-exporting
/// it here means an extension never has to name the engine. The glob is shadowed
/// for the three module names this crate organises itself ([`provider`],
/// [`policy`], [`extension`]); their types are still re-exported at the root.
pub use harness_core::api::*;
