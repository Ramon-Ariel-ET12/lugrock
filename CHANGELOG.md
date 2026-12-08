# Changelog

All notable changes to own-harness are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html) for the runtime and
the SDK. The extension wire protocol has its own version
(`harness_sdk::API_VERSION`), which is independent of the release number.

## [Unreleased]

### Architecture

- The workspace is now exactly two primary crates. `harness-core` is the engine
  and owns the contract (`api/`), the agent runtime (`runtime/`), providers
  (`providers/`: registry, catalog, auth, transport, the three reusable wire
  adapters and the generic execution pipeline), tools, sessions, commands,
  configuration, events, policies, hooks,
  skills, storage and the extension host (in-process lifecycle, package loading,
  discovery, the process wire and reload). `harness-sdk` is the extension
  development kit: it re-exports the contract and curates the provider, tool,
  command, policy, hook, config, context, logging and extension modules.
- The former contract, shared provider protocols, extension package and wire
  crates were merged into `harness-core`; their tests moved with them
  (`protocol_equivalence.rs`, `provider_transport.rs`, `extensions_host.rs`,
  `extensions_provider_host.rs`, `extensions_build_cache.rs`). The dependency
  direction is `harness-sdk → harness-core`, extensions → `harness-sdk`, and the
  composition binary → engine + extensions. `scripts/check.sh` also rejects the
  obsolete crate names and directories.
- Extensions import only `harness_sdk::…`. The Command Code provider is now a
  declarative integration: it parses the vendor catalog, builds a
  `ProviderProfile` and keeps only the external CLI login and the gateway refusal
  classifier. HTTP, SSE, credential injection, request/response protocols, the
  catalog lifecycle and model selection are the engine's `GenericProvider`. The
  SDK surface test proves a provider, tool, command, policy and hook are
  implementable without naming the engine.

### Added

- `harness_core::providers::generic` and its SDK re-export: a profile-driven
  `GenericProvider` that owns the HTTP request, SSE streaming, retry and
  cancellation, credential injection, catalog fetch, protocol encoding and
  decoding, body limit, cost check and the synchronous selection snapshot. A
  provider with a genuinely different wire can still implement `Provider`
  directly.
- Generic model selection: `Provider::selection_policy()` travels with the
  provider state, so a verified-free rule is applied to the default and the
  registry fallback, and crosses the process wire. `Provider::is_auto_selectable`
  is derived from it.
- The engine's stock pasted API-key flow (`PastedKey` /
  `harness_sdk::provider::generic::api_key_method`), so a provider declares its
  key field instead of building a form.
- Native `/settings` for the persisted `<config dir>/config.toml`, backed by the
  engine's `SettingsStore`.
- `/session` (aliases `/resume`, `/sessions`, `/switch`) with `list`, `new`,
  `info`, `rename` and `resume` subcommands. An alias is a name on one command
  descriptor and one implementation; the TUI's `Ctrl+S` remains a local picker
  keybinding rather than a second command registration.
- Per-session scratch-directory isolation: each session id has its own `0700`
  workspace kept in a per-process map, and creating or resuming a session installs
  it into the execution context and rebuilds the policy gateway, so temporary data
  and tool context never cross sessions.

### Changed

- The Command Code CLI login is an `External` method, not `Browser`: it starts
  the vendor command and adopts the credential the CLI writes. A key is no
  longer preflighted against the public catalog; a rejected key surfaces as
  `ProviderError::Auth` from the actual request.
- A packaged provider no longer swallows a configured initialization failure: it
  exits so the host reports it, matching the linked extension path.

### Packaging

- The installed SDK is now `/usr/share/own-harness/sdk/harness-core` and
  `/usr/share/own-harness/sdk/harness-sdk`; a package declares
  `harness-sdk = { path = "sdk/harness-sdk" }` and the host links the installed
  directory into the build tree.

## [0.1.0] - 2026-12-07

The first public beta. Release artifacts are published on GitHub Releases.

### Runtime

- Provider-agnostic agent runtime: the agent loop, observable state, events,
  cancellation and queues live in `harness-core`, which depends on no provider,
  no HTTP client and no terminal library. `scripts/check.sh` enforces that.
- Providers, tools, policies, commands and frontends are extensions behind the
  public contract; `/reload` re-runs their lifecycle and recomposes the tool set.
- Sessions: transcripts and compaction checkpoints under `<config dir>/sessions`,
  a session picker, `--list-sessions`, `--resume`, and session names instead of
  raw ids.
- Context compaction with a threshold, an overflow retry and checkpoints.
- Skills: discovery over project and user roots, activation with arguments,
  progressive disclosure through the `skill` tool, and a marketplace command.
- Provider credentials through `/login` and `/logout`, a stored credential file
  (`0600` in a `0700` directory), environment and vendor-CLI sources, and a
  sign-in state instead of a startup refusal.

### Extensions

- Extension packages are separate executables discovered in
  `/usr/lib/own-harness/extensions` (system) and
  `<config dir>/extensions` (user), with user-over-system precedence and
  diagnostics that name the override.
- The versioned JSON Lines wire carries registration, streaming, cancellation,
  callbacks and provider state.
- User packages — source or prebuilt — need an explicit approval bound to the
  package's content fingerprint; system packages are trusted by package
  provenance. Source packages compile in `<cache dir>/own-harness/extensions`.
- Every discovered provider package is hosted and restarted by `/reload`;
  the linked-in provider remains the fallback for a checkout with no package.

### Security

- A mandatory tool-call policy gateway: the strictest decision wins, a missing
  policy refuses when one is required, and no interface fails closed.
- Guardrails modes (`plan`, `auto`, user files), allow/ask/deny rules, a Bash
  analyzer, a sensitive-path floor and output redaction.
- `own-harness-sandbox`: a Landlock launcher that confines writes, sets
  `no_new_privs` and can deny TCP/UDP; the policy reports whether the boundary
  is real.
- A constructed child environment for extensions and for `bash`; credentials and
  interaction routing are gated on the permissions a package declares.

### Terminal interface

- A `ratatui` frontend with designs (`cards`, `claude`), a semantic palette,
  Nerd Font and ASCII icon packs, `@path` attachments, command and path
  completion, an interaction picker, and a two-row footer built from public
  snapshots.

### Packaging

- Arch Linux package (`PKGBUILD`) installing the runtime, the Landlock launcher,
  the bundled Command Code provider package, the compilable SDK and the licence,
  with no install script and nothing under `/home`.
- The release fixes packaging and runtime defects found in the pre-release
  audit: the missing licence file, the absent launcher in the package, the
  extension settings directory colliding with the user extension root, reload
  losing a hosted provider or its credential, symlink-following in fingerprinting,
  a deadlock on large build output, the TUI log file being written to the
  working directory, and unbounded frame and stderr reads.
- The public model catalog is read without a credential: the default provider
  lists the free models and selects one before `/login`, and a credential
  arriving later no longer clears the catalog under a running request.
- The package builds and statically links its own AWS-LC instead of using
  whatever shared copy the build host happens to have, and keeps C LTO off
  because rust-lld cannot link GCC LTO objects.
