# Changelog

All notable changes to own-harness are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html) for the runtime and
the SDK. The extension wire protocol has its own version
(`harness_api::API_VERSION`), which is independent of the release number.

## [0.1.0] - 2026-12-07

The first public beta. Release artifacts are published on GitHub Releases.

### Runtime

- Provider-agnostic agent runtime: the agent loop, observable state, events,
  cancellation and queues live in `harness-core`, which depends on no provider,
  no HTTP client and no terminal library. `scripts/check.sh` enforces that.
- Providers, tools, policies, commands and frontends are extensions behind the
  `harness-api` contract; `/reload` re-runs their lifecycle and recomposes the
  tool set.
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
- The versioned JSON Lines protocol (`harness-extension-protocol`) carries
  registration, streaming, cancellation, callbacks and provider state.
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
