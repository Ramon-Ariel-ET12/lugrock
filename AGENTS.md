# own-harness

Rust agent harness. Providers, user interfaces and tools are **extensions**; the
engine is provider-agnostic and knows no extension by name.

Two primary architectural crates, and no others:

- `crates/harness-core` — the engine and the shared implementation:
  - `api/` — the contract vocabulary (messages, events, provider/tool/command/
    policy/hook/extension traits, models, usage, catalog, auth, interactions,
    skills, sessions, compaction, settings).
  - `runtime/` — agent loop, harness facade, state, queues, interaction hub,
    context dump.
  - `providers/` — provider registry, catalog cache, credential routing, the
    HTTP/SSE transport, the reusable wire protocol adapters (Chat Completions,
    Responses, Anthropic Messages) with their usage shapes and the shared stream
    driver, and `generic/` — the engine-owned `GenericProvider` that executes a
    declarative provider profile.
  - `tools/`, `policies/`, `hooks/`, `events/`, `skills/`, `storage/` — the
    mandatory tool gateway, policy merge/ask flow, pipeline hooks, event bus,
    skill runtime and filesystem primitives.
  - `sessions/` — the session store, its naming tool, and the private per-session
    scratch workspace with its ownership lock.
  - `commands/` — native slash commands, including `/session` (aliases
    `resume`, `sessions`, `switch`) and `/settings`.
  - `config/` — `HarnessConfig`, the persisted settings store and frontend
    resolution.
  - `extensions/` — in-process lifecycle, package discovery, manifest
    validation, trust/build cache, the process wire and `serve`, and the
    provider host that reloads packages.
- `crates/harness-sdk` — the extension development kit. Depends on the engine and
  re-exports the contract plus extension-facing modules: `provider` (including
  `generic`, `protocols` and `transport`), `tool`, `command`, `policy`, `hook`,
  `config`,
  `context`, `logging`, `extension` (including the process `serve`).
- `extensions/command-code-provider-no-official` — provider: a
  `ProviderProfile` (endpoints, catalog parser, auth, cost/selection policies)
  plus the external CLI login and the gateway refusal status; the engine's
  `GenericProvider` owns HTTP, SSE, credentials, protocols and the catalog
  lifecycle.
- `extensions/guardrails` — the mandatory tool-call policy and the `bash` tool
  it governs: modes, rules, Bash analysis, the sensitive floor, output
  redaction and the Landlock launcher. The component that decides whether a
  command may run is the component that runs it.
- `extensions/agent-tui` — terminal frontend, designs, palette.
- `app/own-harness` — composition binary (the only crate that knows the
  extensions).

Dependency direction: `harness-sdk` → `harness-core`; extensions → `harness-sdk`;
`own-harness` → engine + extensions. The engine never depends on the SDK or on an
extension.

## Skills

Skill packages live in `.agents/skills/<name>/SKILL.md` (project) and
`~/.agents/skills` (user). No skill ships in this repository: a skill is data a
user installs, so the zellij end-to-end script writes its own package into a
config directory it owns and points the binary at it with `HARNESS_CONFIG_DIR`.
Do not install marketplace packages into the repository for experiments —
install, inspect, then `/skills remove`.

## Rules

- Exactly two primary crates: `harness-core` and `harness-sdk`. Do not split a
  responsibility into another crate; use internal modules. `harness-core` must
  not depend on `harness-sdk` (that would be a cycle). Extensions must never
  name or depend on `harness-core`; they use `harness_sdk`.
- The engine must not depend on `ratatui` or `crossterm`, and must never name an
  extension. It may speak HTTP: provider transport and protocol adapters are its
  responsibility. `./scripts/check.sh` enforces these boundaries.
- New capabilities go through the extension contract (`register_provider`,
  `register_frontend`, `register_tool`, `register_policy`, `register_command`,
  `register_capability`), never by editing the loop.
- A standard provider declares a `ProviderProfile`; it does not implement a
  second HTTP client, SSE loop, credential store, protocol encoder or catalog
  lifecycle. Implementing `Provider` directly is the escape hatch for a
  genuinely different wire. Selection rules travel as `ModelSelection`, so a
  packaged provider cannot be chosen more loosely than a linked one.
- A command alias is a name on the same `CommandDescriptor`, never a second
  command object: `index_commands` and the registry map every alias to the one
  implementation. `/session` and `/resume` are one command.
- Unavailable is not zero: cost, credits and cache-write usage are `Option`s.
- A credential is not a startup requirement: a provider without one must still
  **initialize** and report itself through `readiness()`. Refusing to build leaves
  the user with no interface in which to run `/login`. `/login` names no
  provider: it lists the registered ones, asks for their `auth_methods()`, and the
  provider runs the flow. A secret never reaches the transcript and is never
  printed (`Credential` has a redacted `Debug`).
- A protocol decoder implements `harness_core::providers::protocols::wire::Format`
  and calls `wire::drive`; it does not write the frame loop. A new protocol adds
  its vocabulary and its request body, and
  `crates/harness-core/tests/protocol_equivalence.rs` asserts the three adapters
  decode an equivalent response.
- Vendor policy stays in the vendor crate: a gateway-specific status, a `:free`
  suffix, a body limit, a ZDR header. The engine's shared layers hold only what
  every provider needs.
- A session owns its conversation, compaction checkpoint, metadata and its own
  private scratch directory. Switching sessions installs that workspace into the
  execution context and rebuilds the policy gateway; no temporary data or tool
  context crosses sessions.
- A workspace configuration may only tighten: `redact: false`, `sandbox.mode: off`,
  `sandbox.network: allow`, `sandbox.launcher`, `sensitive.allow` and built-in
  modes are user-only. The check goes through `Source::may_weaken`.
- A `bash` child gets a constructed environment (`shell::ENVIRONMENT_ALLOWLIST`),
  never the harness's.
- Tests render with the ASCII icon pack (`render_ascii`) so assertions never
  depend on a Nerd Font being installed.
- Extension integration tests use `wiremock` fixtures, not the live API.

## Gates

```bash
cargo test --workspace        # unit + integration, no API key
./scripts/check.sh            # fmt, clippy -D warnings, tests, build, boundaries
./scripts/e2e-zellij.sh       # real terminal run (own session, cleaned up)
./scripts/e2e-sessions-zellij.sh  # session selector, scripted provider, own session
```

The zellij end-to-end script creates `harness-e2e-<pid>`, drives the real binary,
asserts on dumped screens, and kills only its own session.

## Docs

Keep `README.md` and `docs/` (architecture, extensions, credentials, testing,
limitations, report, pi-mapping) in step with the code: counts, tables and the
E2E row list.
