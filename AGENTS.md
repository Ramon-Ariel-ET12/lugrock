# own-harness

Rust agent harness. Providers, user interfaces and tools are **extensions**; the
runtime is provider-agnostic and knows no extension by name.

- `crates/harness-api` — public contract: state, events, messages, `Provider`,
  `Frontend`, `Tool`, the extension traits. No I/O, no runtime.
- `crates/harness-core` — the runtime: loop, state, event bus, queues, tool
  execution, extension host, skills (discovery, activation, the `skill` tool).
- `crates/provider-protocols` — the shared provider layer: SSE decoding and the
  stream driver a protocol decoder plugs into, retry/backoff, the HTTP status
  table, the three usage shapes, null-tolerant JSON reads, reasoning effort. It
  may speak HTTP and may never depend on the core, a UI or an extension.
- `extensions/command-code-provider-no-official` — provider.
- `extensions/guardrails` — the mandatory tool-call policy and the `bash` tool
  it governs: modes, rules, Bash analysis, the sensitive floor, output
  redaction and the Landlock launcher. The component that decides whether a
  command may run is the component that runs it.
- `extensions/agent-tui` — terminal frontend, designs, palette.
- `app/own-harness` — composition binary (the only crate that knows the
  extensions).

## Skills

Skill packages live in `.agents/skills/<name>/SKILL.md` (project) and
`~/.agents/skills` (user). No skill ships in this repository: a skill is data a
user installs, so the zellij end-to-end script writes its own package into a
config directory it owns and points the binary at it with `HARNESS_CONFIG_DIR`.
Do not install marketplace packages into the repository for experiments —
install, inspect, then `/skills remove`.

## Rules

- The core must not depend on `reqwest`, `eventsource-stream`, `ratatui` or
  `crossterm`, and must never name an extension. Extensions must never reference
  `harness_core`. `./scripts/check.sh` fails the build if that changes.
- New capabilities go through the extension contract (`register_provider`,
  `register_frontend`, `register_tool`, `register_capability`), never by editing
  the loop.
- Unavailable is not zero: cost, credits and cache-write usage are `Option`s.
- A credential is not a startup requirement: a provider without one must still
  **initialize** and report itself through `readiness()`. Refusing to build leaves
  the user with no interface in which to run `/login`. `/login` names no
  provider: it lists the registered ones, asks for their `auth_methods()`, and the
  provider runs the flow. A secret never reaches the transcript and is never
  printed (`Credential` has a redacted `Debug`).
- A protocol decoder implements `provider-protocols::wire::Format` and calls
  `wire::drive`; it does not write the frame loop. A new protocol adds its
  vocabulary and its request body, and `tests/equivalence.rs` asserts it decodes
  an equivalent response.
- Vendor policy stays in the vendor crate: a gateway-specific status, a `:free`
  suffix, a body limit, a ZDR header. The shared crate holds only what every
  provider needs.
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
