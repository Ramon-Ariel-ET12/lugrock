# Final report

## 1. What was built

A Rust workspace with a strictly independent agent core, a first-class extension
system, and three external extensions — a Command Code provider, a terminal
frontend with pluggable designs, and the `bash` tool. The core owns execution,
state, events and runtime behaviour; providers, user interfaces and tools arrive
as extensions through the public API.

### Guardrails (security extension)

A mandatory tool-call gateway and the policy on it. The runtime consults every
registered policy before any tool executes; the strictest decision wins, so no
policy can widen another. Guardrails adds `plan` and `auto` modes, allow/ask/deny
rules merged from the user and workspace configuration, a Bash analyzer built on
a real parser (`brush-parser`) with a substitution safety net, a sensitive-file
floor with content sniffing, output redaction, a per-session `0700` scratch
directory owned by the core with an ownership lock, and a Landlock launcher
(`own-harness-sandbox`) that confines writes and can deny TCP/UDP. A composition
that requires a policy (`require_tool_policy`) refuses tool calls when none is
installed. `docs/guardrails.md` is the design document; the limits are listed
there rather than softened.

### Workspace

```text
crates/harness-core/                            47.8k LOC  engine: contract, runtime, providers,
                                                            generic execution, tools, sessions,
                                                            extension host, tests
crates/harness-sdk/                              0.5k LOC   extension kit: contract facade, provider
                                                            profile, protocols, lifecycle, wire
extensions/command-code-provider-no-official/    3.2k LOC   provider extension: catalog parser,
                                                            profile, external CLI auth, tests
extensions/guardrails/                           8.8k LOC   security extension: policy, bash tool,
                                                            analyzer, launcher, tests
extensions/agent-tui/                           14.8k LOC  frontend, designs, layout, render cache, tests
app/own-harness/                                 4.5k LOC   composition binary
                                                ≈78k lines of Rust (tests included)
```

The engine is the current shape of the consolidation: the former contract,
shared provider protocols, extension packages and wire now live inside
`harness-core` as `api/`, `providers/protocols`, `providers/transport`,
`extensions/loading`, `extensions/discovery`, `extensions/lifecycle` and
`extensions/protocol`. Provider execution is now engine-owned too:
`providers/generic` runs a declarative `ProviderProfile`, so the Command Code
extension is a catalog parser and vendor policies rather than a second HTTP,
SSE, credential and catalog stack. `harness-sdk` is the extension-facing facade
over that engine, and the extensions import only `harness_sdk::…`. This is the architecture
recorded by the rest of this document and enforced by `scripts/check.sh`; the
sections that describe the build at an earlier date keep their measurements.

### Implemented features

**Commands, request dump and designs**

* Slash commands are a capability: `CommandDescriptor` (name, aliases, summary,
  usage, argument hint, detail lines), `CommandArgs`, `CommandContext` (the public
  API, install scope, export directory) and `CommandOutcome` (notices, error,
  prompt, quit). Extensions register them like tools; the harness contributes
  `reload`, `tools`, `skills`, `context`, `clear` and `quit`; `/help` and completion are
  generated from `FrontendApi::commands()`.
* `/context` writes what is sent to the model as markdown — the system prompt and
  its named sections, every tool with its JSON schema, and the transcript — into
  `<config dir>/exports/request.md`, and names the path in the transcript.
* `/reload` now also refreshes the prompt sections the composition layer owns
  (`PromptSectionProvider`), so editing `AGENTS.md` and reloading picks it up
  without a restart.
* Designs gained component hooks: `input` and `completion` let a design replace
  the prompt line and the modal, not just the message rendering. `app/own-harness`
  ships `compact` as a worked example, `docs/designs.md` documents the contract,
  and `agent-tui` re-exports `ratatui` so a design crate pins no version.

**Skills (packages, progressive disclosure, marketplace)**

* The open package format: `SKILL.md` with YAML frontmatter (`name`,
  `description`, `license`, `compatibility`, `metadata`, `allowed-tools`,
  `user-invocable`, `disable-model-invocation`, `argument-hint`, `version`) and
  optional `scripts/`, `references/`, `assets/`, `examples/`, `agents/` trees.
  Unknown keys are preserved, never rejected; the YAML reader is a dependency-free
  subset with errors that name the line.
* Discovery across system, user, project (`.agents/skills`, `.claude/skills`,
  every ancestor) and extension-contributed roots, with per-name precedence,
  recorded shadowing, and diagnostics for broken packages.
* Progressive disclosure: metadata at discovery, `SKILL.md` at activation,
  resources one file at a time. The prompt carries a menu, never a body the agent
  did not ask for.
* Two invocation doors — `/skill:<name> [args]` and the `skill` tool (`list`,
  `load`, `read`) — with argument rendering (`$ARGUMENTS`, `$1`, `{{key}}`),
  multiple concurrent activations, an active-character budget, and "already
  active" instead of repeating instructions.
* Security: canonical-root resolution refusing `..`, absolute paths and escaping
  symlinks; size caps; binary refusal; scripts never executed by activation;
  optional `allowed-tools` narrowing chained with the harness hooks.
* skills.sh as the only marketplace, driven through the official `npx skills`
  CLI from the composition layer; `/skills` lists, `/skills <name>` installs,
  `search`/`info`/`update`/`remove` round out the surface, and every operation
  rescans so a package is usable without a restart.

**Agent core (Pi parity where it matters)**

* Pi's execution loop: prompt/continue, turns, streaming, provider requests.
* Tool batches: sequential and parallel, per-tool mode override, preflight,
  `tool_execution_end` in completion order with results in source order, the
  all-results `terminate` rule, truncated-output failures, panic containment.
* Steering and follow-up queues with `all` / `one-at-a-time` modes, Pi's drain
  points (initial poll, after each turn, after a long `prepareNextTurn`, and when
  the agent would stop), and `continue()`'s assistant-tail fallbacks.
* Cancellation propagated to providers and tools; an abort settles the run even
  if the provider ignores the token.
* All five Pi hooks (`prepare_request`, `prepare_next_turn`, `finish_turn`,
  `before_tool_call`, `after_tool_call`).
* Tool-loadout announcements in the transcript, exactly as Pi replays them.
* Complete observable state: system prompt, model, thinking level, tools,
  messages, streaming message, pending tool calls, error message, plus usage,
  context metrics, credits, queue occupancy, run/turn ids and extension states.
* Full event lifecycle with one total order, awaited delivery, bounded
  backpressure that never drops events, a replay journal, and unsubscription.

**Extension system**

* Manifest, seven lifecycle stages plus `Failed`, deterministic ordering.
* Failure isolation with rollback of a failed extension's registrations.
* Duplicate extension/provider/frontend detection.
* Capability registry (`Provider`, `Frontend`, `Tool` implemented; storage,
  context, middleware, observability reserved) that new categories extend without
  touching the loop.
* Zero-extension operation is a tested, first-class configuration.
* Frontends receive only `FrontendApi`: snapshots, events, public commands.
* **Reload**: `reload_extensions()` re-runs shutdown → release capabilities →
  initialize → register, re-resolves the model from the fresh catalogs, keeps the
  transcript, refuses while a run is active, and isolates a failing extension
  (`/reload` in the TUI). It is a lifecycle reload; compiled code cannot change
  at runtime.

**Command Code provider extension**

* Live catalog discovery (no hardcoded model list), tolerant of missing fields;
  advertised metadata reaches the normalized descriptor and unknown fields are
  preserved, while absent capabilities stay `Unknown`.
* Per-model routing from `supported_endpoints` for `/chat/completions`,
  `/responses` and `/messages`, with request encoders and SSE decoders per route;
  chat wins for open models advertising both chat and messages, Claude-only
  models use `/messages`, and `gpt-*` prefers `/responses`.
* Reasoning (`delta.reasoning`), text, tool calls (multiple and with argument
  deltas), usage on the terminal event, both error envelopes, and cancellation
  during connect or streaming. A stream that ends before its protocol's terminal
  event is an error, not a fabricated success.
* `x-cmd-zdr: 1` when `CMD_ZDR=1`, including the provider's `422`
  (`ZdrUnavailable`); the header is never silently dropped.
* The documented error table is classified (`Auth`, `PermissionDenied`,
  `InvalidRequest`, `RequestTooLarge`, `ZdrUnavailable`, `RateLimited`, `Http`),
  transient failures retry with bounded backoff (429/5xx, connect/timeout), and
  the 32 MiB serialized-body limit is enforced before sending.
* A live catalog refresh replaces the cached models; a failed refresh keeps them.
* Free-model cost safety: a model is free only when the provider says so; the
  automatic choice is always verified-free; an unknown or paid model is refused
  unless `CMD_ALLOW_PAID=1`; cost and credits are reported as unavailable, never
  as zero.

**Provider-agnostic model catalog**

* `ModelInfo` is the single normalized descriptor: identity (provider, id,
  display name, description, family, version), limits (context, max input and
  output), input and output modalities, tri-state capabilities (streaming, tools,
  parallel tools, structured output, reasoning and advertised levels, prompt
  caching, vision), every supported protocol, optional pricing with explicit
  currency/unit and per-tier `Option`s, and provider-specific metadata.
* `Provider::refresh_models()` is additive (the default rediscovers); the
  registry caches per provider with `fetched_at`, `ready`/`stale`/`unavailable`
  status and the last error, loads all providers concurrently at build, dedupes
  model ids, keeps the previous catalog when a refresh fails, and reflects
  providers added or removed at runtime.
* `FrontendApi::model_catalog()` is a synchronous, serializable snapshot;
  `refresh_model_catalog(provider)` is the explicit refresh. Filtering by
  provider, protocol, modality and capability is core code, so the TUI, a web UI
  or a GUI needs no provider-specific parsing.

**Terminal frontend extension**

* Conversation with user/assistant/thinking/tool/error rendering and wrapping,
  streaming indicator, scrollback.
* Prompt line: Enter submits (steer while running), Esc/Ctrl+C aborts, Ctrl+Q
  quits, full cursor editing, input accepted while streaming.
* Status and metrics: the run's status and age on the prompt's own edge beside
  the session's **name** — never its id, and nothing at all until the model (or
  `/rename`) names it; a footer line with model, provider and reasoning effort, then
  the counters (`↑`, `↓`, cache, total) beside the reported metrics (context
  used/window/percent, cost, credits), each compact and each omitted when the
  provider never reported it; queue occupancy, extension failures and transient
  command errors append rows only when they happen.
* Notices expire: a line a command reports (`/reload` finished, a session was
  started) is an acknowledgment, not conversation, so it leaves the transcript
  after ten seconds instead of accumulating under the conversation.
* Slash commands: `/clear` (a new session, the current one stored), `/rename`
  (name the session, the same record the model's `session_name` tool writes),
  `/reload`
  (re-run the extension lifecycle and report what
  changed), `/help`, `/quit`; unknown commands are rejected locally and never sent
  to the model.
* Interface: Claude-Code-style transcript with role markers (icon pack: Nerd Font
  by default, ASCII fallback via `--icons ascii`), a single prompt line between
  rules, and a footer that lays its pairs out in two columns on a wide terminal
  and stacks them below 96 columns.
* A landing panel fills the empty screen with the key bindings, the `@path` and
  slash-command hints, and the session facts instead of leaving a void.
* Colors come from a semantic palette (`text`, `primary`, `secondary`, `success`,
  `warn`, `info`, `error`, `critical`, `status.*`, and one role per tool). Roles
  are open strings with a dotted fallback chain, so a theme can style
  `tool.read` alone, all of `tool.*`, or nothing; `HARNESS_PALETTE_OVERRIDES`
  exercises the same seam until theme files land.
* `@path` references: files are attached with their content, directories as a
  bounded listing, both under hard caps (48 KiB/file, 192 KiB/prompt, 200 entries,
  depth 3); binary files are noted instead of pasted. A completion popup lists
  candidate paths as you type (`Tab` accepts, directories continue a level), and a
  missing path is reported without sending anything, with the line given back.
* Renders only from public snapshots and events; terminal state restored on quit
  and on panic.
* **Tools as a capability**: an extension registers a `Tool` through the same
  contract it uses for providers; the registry rejects duplicate names, rolls a
  failed extension's tools back, and recomposes the set on `/reload` (the
  transcript keeps what the model saw and the next request carries the delta).
* **The model is told what it can call**: a named `tools` prompt section lists
  every registered tool and instructs the model to call them instead of guessing.
  Verified live: before the change the same model answered "I don't have any tools
  available"; after it, "Yes, I have a bash tool available for running shell
  commands", and still did after a `/reload`. Sections merge by name (last wins,
  empty removes) across the transcript, so a reload replaces the guidance instead
  of stacking a second copy.
* **Instructions and its own config directory**: `AGENTS.md` is discovered from
  the config directory (`~/.config/own-harness`, `HARNESS_CONFIG_DIR` overrides)
  and the working directory's ancestors, then delivered as a named prompt section
  (32 KiB per file, 96 KiB total). Verified live: asked for the verification gate,
  the model answered `./scripts/check.sh`, a line that exists only in this
  repository's `AGENTS.md`.
* **Pluggable designs**: the terminal frontend asks a `design::Design` trait to
  render each block and to own the prompt/completion chrome; `claude` (the
  default) keeps the icon-pack glyphs but reads like Claude Code — neutral
  message text, dimmed reasoning, tool output indented under its call, a rounded
  prompt box, and a borderless completion list with a header — while `cards`
  frames every block and the popup (`--design cards`, `HARNESS_DESIGN`).
  `SpecDesign` is the data-driven built-in (open block name → frame, caption,
  indent, body role), layout counts terminal columns so CJK and emoji keep the
  walls aligned, and a design can override `render` entirely — proven by a test
  design supplied from outside the frontend.
* **The `bash` tool**: one `bash -c` per call with stdin closed, `PAGER=cat` and
  `GIT_TERMINAL_PROMPT=0`; bounded head-and-tail output (32 KiB default, middle
  elided with a byte count), a per-call timeout that kills and reaps the child,
  cancellation on abort, and a non-zero exit reported with its code. Live-verified:
  the model called `bash({"command":"echo HARNESS_BASH_TOOL_OK && uname -s"})` and
  returned the shell's real output, before and after a `/reload`.

### The audit remediation pass

A five-lens audit (architecture, security, providers, TUI, tests/docs/performance)
produced the findings below; each was fixed with a regression test and a commit.
The measured numbers are in [`docs/benchmarks/`](benchmarks/).

| Area | Finding | Fix |
|---|---|---|
| Correctness | A compaction after `/new` or a resume wrote the transcript into the session just left | the id is resolved once in the builder; one `current_session_id()` is the only reader |
| Correctness | A panic in the run task left `is_running` true forever | the lifecycle is panic-isolated and a `Drop` guard releases the run |
| Correctness | A panicking hook or policy was unguarded (the failure-path test exposed it) | both are caught: a hook panic refuses the call, a policy panic denies it |
| Security | `dotenvy` read `.env` from the working directory and its parents, before the config dir, launcher and shell were resolved | only the user's file or an explicit `--dotenv` |
| Security | A workspace `guardrails/config.md` could set `redact: false`, `sandbox.mode: off`, `network: allow`, `launcher`, `sensitive.allow`, and redefine a built-in mode | `Source::may_weaken` gates every weakening key; built-in modes are immutable |
| Security | `bash` children inherited the environment, so `printenv \| base64` reached the transcript | a constructed allowlist environment; `printenv`/`env` gained an `environment` mode effect |
| Security | `Config` derived `Debug` over the API key; `/skills remove` joined an unvalidated name; `/context` wrote with the umask | manual `Debug`, one-segment validation, private atomic write |
| Providers | ~1,020 of the three decoders' 1,118 lines were the same frame loop, retry, finish and fail sequences | `harness_core::providers::protocols::wire` (`Format` + `drive`), with a cross-protocol equivalence test written first |
| Providers | `ProviderError::ZdrUnavailable` named one vendor's feature in the shared contract | `ProviderError::Refused { code, model, message }` |
| Providers | A second retry policy and an unused validator sat dead in the vendor crate | deleted |
| Performance | `estimate_tokens` serialised the whole transcript per request | a length walk: 896 µs → 28 µs, and never under-counts |
| Performance | A snapshot deep-cloned the 96 KiB prompt, the model and every rebuilt tool descriptor | `Arc<str>`, `Arc<ModelInfo>`, cached descriptors: 4.5 µs → 2.8 µs |
| Performance | The TUI rebuilt and re-wrapped the whole transcript every frame | a keyed cache: 72 ms → 1.5 ms at 400 turns |
| Maintainability | `CommandContext` handed every command the whole 48-method frontend | a 12-method `CommandApi`; the two composition commands opt in to the full one |
| Maintainability | The prompt caret and box counted characters, not columns | `Input::cursor_column`/`visible` over `unicode-width` |
| Maintainability | Boxes, rules and popup sizes were built four ways; three key tables; two advertised bindings did nothing | `layout::FrameGlyphs`/`box_row`/`popup_size`; one `KEY_TABLE`; `Esc`×2 and `Ctrl+C`×2 implemented, `Alt+C` via OSC 52 |
| Gates | The boundary check missed dev-deps, target tables, `--all-features`, table-form manifests and case | the gate covers all of it, rejects obsolete crate names and directories, and asserts the engine→SDK and extension→engine edges stay one-way |
| Tests | The Landlock suite skipped silently; the retry tests slept 4 s; four failure paths untested | `GUARDRAILS_REQUIRE_LANDLOCK=1`, a paused clock, and `tests/failure_paths.rs` |
| Usability | The binary refused to start without `CMD_API_KEY`, so there was no interface in which to sign in | a credential is a sign-in state: the provider registers itself as unavailable, and `/login` supplies it |
| Usability | The provider hard-coded one credential source (two env vars) | env → stored credential → the official CLI's auth file, with `/login`/`/logout` and a `CredentialStore` contract |

## 2. Verification

### Static gates

```text
cargo fmt --all --check                                  clean
cargo clippy --workspace --all-targets -- -D warnings    clean
cargo test --workspace                                   978 passed, 0 failed, 1 ignored
cargo build --workspace                                  clean
```

Test distribution after the consolidation (measured with `cargo test -p <crate>`,
summing every test binary): `harness-core` 507 (including its doc test) — the
contract, runtime, provider transport, generic provider pipeline, protocol
equivalence and package suites are now one crate; `harness-sdk` 6 (4 plus 2 doc
tests; the surface test proves a provider, tool, command, policy and hook are
implementable from the SDK alone); `command-code-provider-no-official` 57 (24
unit + 1 registration + 32 HTTP integration, plus the opt-in live test);
`guardrails` 121 (111 unit + 2 launcher unit + 8 real-Landlock integration);
`agent-tui` 239 (plus 1 ignored measurement); `own-harness` 48.

### Packaging and the installed layout

```text
makepkg (PKGBUILD, VCS source)                          own-harness 0.1.0-1, exit 0
Package contents                                        1 runtime, 1 launcher, 1 extension package, SDK, licence
Dynamic dependencies                                    glibc + gcc-libs only (checked with ldd)
$srcdir references in the binaries                      none (RUSTFLAGS --remap-path-prefix)
```

The recipe does not run the test suite: `./scripts/check.sh` is the gate, in CI.

The build above used the recipe's documented `OWN_HARNESS_SOURCE_DIR` override so
the package was built from the release tree rather than from `master` (the
branch is the recipe's default until the v0.1.0 GitHub release publishes the
checksummed tarball and the source line is switched). `options=('!lto')` is
deliberate: makepkg's CFLAGS otherwise carry `-flto`, and rust-lld cannot link
the GCC LTO objects aws-lc-sys produces. `AWS_LC_SYS_USE_SYSTEM=0` makes the
recipe build and statically link its own AWS-LC: without it a clean build picks
up the build host's `libcrypto-awslc.so.1`, an undeclared runtime dependency.

The package installs `/usr/bin/own-harness`, the Landlock launcher at
`/usr/lib/own-harness/own-harness-sandbox` (a helper, not a command in `$PATH`),
the bundled provider at `/usr/lib/own-harness/extensions/command-code/`, and the
SDK at `/usr/share/own-harness/sdk/`. It has no install script and touches
nothing under `/home`.

Installation and runtime were verified in a sandbox where the extracted package
is mounted at those paths with `$HOME` pointed at a fresh directory: discovery
found the system package and executed its binary from its installed location;
a user source package was refused until approved, built in
`~/.cache/own-harness/extensions/<id>/<hash>/` against the packaged SDK, started
as a process, and streamed through both `--no-tui` and the TUI; `/extensions`,
`/reload`, `--extension-dir`, `--cache-dir`, `--frontend` diagnostics and
`--no-extensions` were exercised; a malformed manifest, an incompatible API
version, an untrusted prebuilt package and a failing build were each reported
without disturbing the working provider. Re-extracting the package (upgrade) and
deleting it (removal) left the user configuration and build cache byte-identical,
and the installed tree stayed byte-identical across runs and refused writes.

Environment limits: no `devtools`/`namcap` on the build host and no `devtools`
chroot, so the build used `makepkg` on an Arch-family host (CachyOS) and
installation was simulated with bubblewrap rather than a clean chroot or a
system-wide `pacman -U`.

### Sessions and the selector

```text
cargo test -p harness-core --test sessions             19 passed (listing, filtering, liveness, resume)
cargo test -p agent-tui                                239 passed (picker chrome, selector rows, Ctrl+S and /session flow, masked secret fields)
./scripts/e2e-sessions-zellij.sh                       16 passed, 0 failed (real TUI, scripted provider)
```

The store tests go through the public API: newest-first listing with the
canonical workspace and the derived title, two directories sharing a basename
staying distinct, a live holder being `in_use` and unresumable, a resume
restoring the transcript and keeping the id, the next tool call running in the
resumed workspace while new turns go back to the same file, a missing workspace
being refused without disturbing the running session, `AlreadyRunning` during a
run, the claim/release pair, model restore, the current leading system message,
and the prompt-section provider being retargeted.

The offline terminal run is the selector's live proof: two real sessions seeded
by the real binary in two directories, then `Ctrl+S` → both tabs and both rows,
`→` → only the exact directory, typing → one row, `Enter` → resumed in place with
its transcript, a `bash` call writing into the resumed workspace (and nothing in
the previous one), no duplicate session, `Esc` → closed, `Ctrl+Q` → terminal
restored. It also drives the shell half: `--list-sessions` names both
workspaces, and `--resume e2e-al` runs the next turn in that session's
directory (asserted on the runtime's own `session workspace` line).
`LIVE=1` runs the same rows against the configured provider.

### The default design

`cargo test -p agent-tui design::` → 17 passed. The default design follows one
rule — a message the model is sent again is a card, everything else is a band —
and a card is divided into three regions by two rules: the header (what was
asked for), the body (what came back) and the footer (how it went). A tool call
and its result are **one** card, not two.

```text
╭ + bash ─────────────────────────────────────────────────────────────────────╮
│ $ echo bash-tool-wrote-this > …/target/e2e-tool-proof.txt; echo $((123456+1))│
├─────────────────────────────────────────────────────────────────────────────┤
│ 123457                                                                      │
├─────────────────────────────────────────────────────────────────────────────┤
│ ✔ done in 2 ms                                                              │
╰─────────────────────────────────────────────────────────────────────────────╯
```

That block is copied from a live run against the real provider (the tool-proof
row), not sketched: the header carries the command the agent wrote, the body the
output, the footer the duration and status. The tests pin the regions (a band has
no frame and paints every cell, a title overrides the static `tool` caption, the
header and footer are separated by `├─┤` rules, a failed result keeps its card
with `failed in 7 ms`) and `claude` still paints no fills, showing the same three
regions as indented rows.

Architecture assertions in `scripts/check.sh`:

```text
harness-core                        no ratatui crossterm command-code-provider-no-official
                                    agent-tui guardrails harness-sdk
harness-sdk                         no ratatui crossterm command-code-provider-no-official
                                    agent-tui guardrails
agent-tui                           no command-code-provider-no-official
command-code-provider-no-official   no ratatui crossterm agent-tui
guardrails                          no ratatui crossterm command-code-provider-no-official
                                    agent-tui
no extension names in crates/       clean
extensions never reference harness-core  clean
no obsolete crates                  clean
no unsafe code                      clean
```

### Interactions

```text
cargo test -p harness-core --test interaction          22 passed (contract through plain frontends)
cargo test -p harness-core --lib                       248 passed (contract + runtime unit tests, including interactions)
cargo test -p agent-tui                                239 passed (queue, block layout, keys, selector)
```

An interaction is a request the *runtime* makes and *a frontend* answers: one
choice, many choices, a text field, a form, a confirmation, each with optional
required notes. Validation lives in the contract (`harness-core/src/api`; a
single choice accepts one enabled option, required notes are enforced, an
impossible request is refused before it is offered); routing, replay for a late
frontend, cancellation and timeouts live in the runtime hub; the terminal block
is one component
in `agent-tui` that any capability reuses — the Guardrails `ask` and the
`/model` command are two callers of the same code, and the session picker is a
third that the interface opens for itself (`Queue::open_local`).

Rendered in a real terminal (120 columns, real binary, scripted provider), the
block is **inline and full-width, anchored directly above the prompt**:

```text
──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
 > Select a model
 The choice is resolved through the provider registry, exactly like `--model`.

 ❯ Mock Free  (mock/free-model:free) command-code · context 8k · free

   Additional notes (optional): why this model? (optional)

 ↑↓ select · ⏎ confirm · ⇥ notes · esc cancel
╭────────────────────────────────────────────────────────────────────────────────────────────────────────────────────╮
│ ❯                                                                                                                  │
```

Rows end where the prompt box begins (118 of 120 columns after the margin), the
block clears its own rows so nothing shows through, and a picker that carries
tabs and a search line keeps them in the same block:

```text
 > Resume a session
 left/right switches tabs · type to search titles, directories and ids · enter resumes · esc closes (1 session(s))

 < All | Workspace >

 search: type to filter

 ❯ short answer please disabled: the session this harness is running

 ↑↓ select · ⏎ confirm · esc cancel
```

The `/model` rows and the interaction rows of `scripts/e2e-zellij.sh` were
verified in a live zellij run (all 20 interaction rows passed, including
`Form answered → form: branch=main · mode=fast · note=n` and
`Text input answered → text: hello e2e`); the geometry above is from a separate
run against the deterministic provider, so it does not depend on live quota.

### Guardrails

```text
cargo test -p guardrails                              121 passed (111 unit, 2 launcher, 8 real Landlock)
cargo test -p harness-core --test policy_gateway      12 passed (the gateway through the public API)
cargo test -p harness-core --lib policy               6 passed (decision merge and ask flow)
cargo test -p harness-core --lib workspace            8 passed (session scratch isolation and ownership)
cargo test -p own-harness --test guardrails_end_to_end 10 passed (real runtime + policy + bash + redaction)
./target/debug/own-harness-sandbox --probe            landlock fully enforced
```

The launcher tests spawn the real `own-harness-sandbox`: a write inside the
granted root succeeds, a write outside it fails with `EACCES` and the file is not
created, `/dev/null` keeps working, `--no-network` refuses a TCP connection, and
`--env` reaches the child. The end-to-end test drives the shipped code with a
scripted provider: an allowed command writes its proof file, a denied command
never executes (the disposable workspace survives), `.env` is neither read nor
shown, an approved outside write runs while a rejected one does not, a dismissal
is reported as "no approval" rather than a rejection, plan mode refuses the
workspace and allows inspection, an AWS-shaped token in the output is redacted
before the model sees it, two live sessions with the same id never share a temp
file, and `/guardrails` answers through the public command surface.

### Real API integration (free model only)

`CMD_LIVE_TEST=1 cargo test -p command-code-provider-no-official --test live`

```text
catalog: 107 models, 2 verified free
model: stealth/glyph-cluster:free (Glyph Cluster) context=256000 route=openai-chat-completions cost_class=VerifiedFree
usage input=149 output=15 cache_read=0 cache_write=None total=164 stop=Stop
  6 provider events in 4819ms
chat stream: "HARNESS_OK"
usage input=149 output=15 cache_read=0 cache_write=None total=164 stop=Stop
  6 provider events in 5712ms
responses stream: "HARNESS_OK"
```

Headless end-to-end through the composition layer
(`./target/debug/own-harness --no-tui --prompt "Reply with exactly: HARNESS_OK"`):

```text
INFO command_code_provider_no_official: Command Code provider ready models=105 selected="recursive/flint-v1.0:free" zdr=false
INFO harness_core::harness: default model selected provider=command-code model=recursive/flint-v1.0:free cost_class=VerifiedFree
HARNESS_OK

provider=command-code model=recursive/flint-v1.0:free status=Idle
input=17 output=19 cache_read=0 cache_write=0 total=36 cost=None context=Some(0.0137)
```

`cost=None` is the required behaviour: the catalog publishes no prices, so no
cost is claimed.

## 3. Zellij End-to-End Validation

The procedure, the row list and what each row exercises live in
[testing.md](testing.md); this section records one dated execution of it.

Executed with `./scripts/e2e-zellij.sh`. The run recorded below is one full
execution (repeated afterwards with the same result, reload in 128 ms instead of
116 ms; the final run with the Guardrails rows below passed every row, reload in
93 ms); the script asserts on `zellij action dump-screen` output, not on logs.

```text
Zellij version: zellij 0.46.1
Temporary session: harness-e2e-388322
Selected provider: Command Code
Selected model: recursive/flint-v1.0:free
Free model verified: Yes

Provider initialization: PASS
TUI initialization: PASS
Tool registered: PASS
Tool call rendered: PASS
Tool executed: PASS
Tool result in transcript: PASS
Streaming: PASS
Prompt submission: PASS
Token accounting: PASS
Context metrics: PASS
Landing panel: PASS
Guardrails policy shown: PASS
Guardrails sandbox reported: PASS
Denied command explained: PASS
Sensitive file explained: PASS
Allowed command explained: PASS
Approval decision explained: PASS
Mode switch: PASS
Plan mode refuses writes: PASS
Mode restored: PASS
Path completion: PASS
File attachment: PASS
Extension reload: PASS
Second reload: PASS
Tool survives reload: PASS
Reloaded tool result rendered: PASS
Abort behavior: PASS
Post-abort recovery: PASS
Terminal rendering: PASS
Clean shutdown: PASS
```

Full row list from the Guardrails run (all 54 rows passed):

```text
CHECK                                      RESULT
Instructions listed                        PASS project  /home/ramon-ariel-et12/Projects/own-harness/AGENTS.md · 2435 
Config directory                           PASS /home/ramon-ariel-et12/.config/own-harness
Skills listed                              PASS   harness-e2e              project   Verification skill for the own-harn
Skill resources indexed                    PASS /home/ramon-ariel-et12/Projects/own-harness/.agents/skills/harness-e2e ·
Free model verified                        PASS recursive/flint-v1.0:free (catalog marks it free)
TUI initialization                         PASS interface rendered
Provider initialization                    PASS Command Code registered
Provider and model displayed               PASS Flint
Landing panel                              PASS empty state uses the space: guidance, keys and session facts
Tool registered                            PASS guardrails contributed bash before the first prompt
Free model confirmed by the runtime        PASS cost_class=VerifiedFree
Path completion                            PASS tab completed @Cargo.t to @Cargo.toml
Clear input                                PASS ctrl+u emptied the line (enter sent nothing)
Prompt submission                          PASS prompt reached the model
Streaming                                  PASS observed the Streaming state
Conversation rendering                     PASS answer rendered and the run settled
File attachment                            PASS the referenced file is attached and shown as one line
Prompt line shows the reference            PASS user text keeps @Cargo.toml
Token accounting                           PASS input=2,546
Context metrics                            PASS Context: 2,641 / 262,144 (1.01%)
Unavailable metrics represented correctly  PASS cost labelled free-verified, credits unavailable
Account credits                            PASS unavailable (not zero)
Instructions reach the model               PASS it answered from AGENTS.md
Tool call rendered                         PASS the model called bash in the transcript
Tool executed                              PASS the command ran and wrote /home/ramon-ariel-et12/Projects/own-harness/target/e2e-tool-proof.txt
Tool result in transcript                  PASS the computed result reached the screen
Guardrails policy shown                    PASS mode auto (built-in) · Normal development inside the workspace, with the
Guardrails sandbox reported                PASS sandbox: preferred (landlock fully enforced)
Denied command explained                   PASS rm -rf / is refused by delete.critical
Sensitive file explained                   PASS reading .env is refused
Allowed command explained                  PASS reading Cargo.toml is allowed
Approval decision explained                PASS a write outside the workspace asks first
Mode switch                                PASS plan selected for the session
Plan mode refuses writes                   PASS touch is refused in plan mode
Mode restored                              PASS auto selected again
Extension reload                           PASS reloaded 4 extension(s), 106 model(s), model Flint (115 ms)
Reload keeps provider and model            PASS still on the verified-free model
Second reload                              PASS the lifecycle runs again cleanly
Tool survives reload                       PASS the recomposed tool set still runs commands
Reloaded tool result rendered              PASS the fresh result reached the screen
Command menu                               PASS a bare slash lists the commands with their descriptions
Command completion                         PASS tab completed /too to /tools
Command runs from the menu                 PASS enter ran the completed command
Command registry                           PASS /help lists the runtime's commands, /context included
Request dump                               PASS request.md written with the prompt, tools and transcript
Skill activation                           PASS /skill:harness-e2e ran and the model followed the instructions
Skill listed after activation              PASS  * harness-e2e [project] Verification skill for the own-harness end-t
Skill tool invocation                      PASS the model loaded the skill through the skill tool
Abort behavior                             PASS ctrl+c cancelled the run
Post-abort state                           PASS Error status with the abort reason
Post-abort recovery                        PASS a second prompt streamed and settled after the abort
Terminal rendering                         PASS no escape artefacts in the rendered screen
Clean shutdown                             PASS terminal restored; the shell accepts input again
Session isolation                          PASS every pre-existing session survived

All checks passed.
```

### Session rows and today's quota

The default is `stealth/glyph-cluster:free` (`PREFERRED_MODEL`): the catalog marks
two models free, but `recursive/flint-v1.0:free` is no longer usable for the
account, so picking the first free entry was the wrong rule. Selection now prefers
the named model while the catalog classifies it free and otherwise falls back to
the first verified-free entry, so a repriced or dropped default costs nothing at
startup. The launch line reads
`Selected model: command-code/stealth/glyph-cluster:free`, which is also what
`--model` takes — `--list-models` prints the provider-scoped id for that reason.

The suite also seeds two persisted sessions in two workspaces and drives the
`Ctrl+S` selector (`Session seeding`, `Session picker opened`, `All lists both
workspaces`, `Workspace tab filters`, `Session search`, `Session resumed`,
`Resumed workspace shown`, `Resumed tools use its workspace`, `Old workspace
untouched`, `Session identity preserved`, `Escape closes the selector`).

Two live runs after the model change show how far the free tier lets the suite
get: the first reached the token/context rows before answering
`HTTP 429: You've used all 1000 free Flint requests for today` (it was still on
Flint — the account's Flint quota is gone), and the second, pinned to
`glyph-cluster:free`, passed 42 rows — including streaming, token accounting,
attachments and the tool card above — before the provider answered
`HTTP 429: Upstream model provider is temporarily unavailable`. Those rows are
**blocked by provider availability, not failing on behaviour**; the offline
selector run below needs no quota and is deterministic.

The selector is therefore verified in a separate, quota-free terminal run that
uses the real binary and real sessions against `scripts/mock-provider.py`:
`./scripts/e2e-sessions-zellij.sh` → **16 passed, 0 failed** (see
*Sessions and the selector*). `LIVE=1 ./scripts/e2e-sessions-zellij.sh` runs the
same rows against the configured provider when the quota is back.

### What each row actually exercised

* **TUI initialization / rendering**: the real binary in a 132×44 pty inside
  zellij; assertions are made on the dumped screen buffer. The landing panel
  also shows the registered tool (`tools bash`) and the active design.
* **Instructions listed / reach the model**: `--list-instructions` names the
  config directory and the project file (`AGENTS.md` · 1904 bytes), and a prompt
  asking for the verification gate is answered `./scripts/check.sh` — a string
  that exists only in this repository's `AGENTS.md`.
* **Command menu / completion**: a bare `/` opens the list with descriptions,
  `⇥` fills `/re` → `/reload`, and enter runs the completed command (the reload
  notice is the proof).
* **Designs**: `claude` is what the E2E drives; `cards` and `/tools` are covered
  by render tests and by a manual live probe (framed transcript, "Yes, I have a
  bash tool available", `/tools` → `1 tool: bash (Bash)`, `--design bogus`
  refused, tool knowledge intact after a reload).
* **Provider initialization**: the identity line (`<model> · Command Code`) and
  `Command Code` in the landing panel, plus the registry log line.
* **Free model verification**: from the catalog's cost class, not from the model
  name — `cost_class=VerifiedFree` in the runtime log and the script refusing to
  continue without one.
* **Streaming**: the `Streaming · <age>` caption on the prompt's edge was
  observed before the answer completed; the answer text then appeared
  incrementally.
* **Token accounting / context metrics**: read from the footer (`↑ 919`,
  `ctx 965/262k (0%)`), i.e. produced by the runtime, not the UI.
* **Unknown metrics**: the footer shows `· free` for a verified-free model and
  leaves out the cost and credits it was never given — no zero is invented and no
  row is spent on `unavailable`.
* **Landing panel**: before the first prompt the screen shows the guidance panel
  (getting started, keys, session) centred under the banner, with the footer's
  metrics below — no dead space.
* **Path completion**: typing `@Cargo.t` and pressing `Tab` completed the path in
  the prompt line; `Ctrl+U` then emptied it, proven by `Enter` sending nothing
  (status stayed idle, no request).
* **File attachment**: `Reply with exactly: HARNESS_OK @Cargo.toml` reached the
  model with the file's content (`input=594` tokens instead of 17) while the
  transcript showed only the typed line plus `⎿ @Cargo.toml · 70 lines`.
* **Tools registered**: the landing panel lists `tools bash` before the first
  prompt, from the snapshot the tool extension populated during `initialize`.
* **Tool call rendered / executed / result**: the prompt asked for
  `echo bash-tool-wrote-this > <file>; echo $((123456+1))`. The transcript showed
  `bash({"command": …})`, the proof file existed on disk with the expected content
  (a hallucinated answer cannot create a file), and the screen showed `123457` —
  a value that only exists if the shell evaluated the arithmetic and the result
  reached the model and back.
* **Tool survives reload**: after two `/reload`s the same kind of command was run
  again (`$((765432+1))` → `765433`, a fresh proof file), proving the reload
  recomposed the tool set rather than dropping it.
* **Reload, twice**: `/reload` re-ran all three extensions' lifecycle once and then
  again in the same session (`reloaded 3 extension(s), 105 model(s)`, 151 ms),
  proving capabilities are released and re-registered rather than duplicated, and
  that the palette, transcript and input state survive.
* **Extension reload**: `/reload` re-ran every extension's lifecycle (shutdown,
  release, initialize, register) in 141 ms, re-fetched the 105-model catalog, kept
  the verified-free Flint selected, and left the panel and the conversation
  intact; the prompts that follow prove the harness still runs requests afterwards.
* **Command registry / request dump**: `/help` lists what the runtime registered
  (`/context` included), and `/context` wrote
  `<config dir>/exports/request.md` (420 lines) whose `## Tools` section holds the
  two tools with their JSON schemas — the same snapshot the provider request is
  built from.
* **Skills listed / resources indexed** (`--list-skills`, no credentials): the
  package the run seeds (`e2e-probe`, written into a config directory the script
  owns — at the time of this run it was a committed project skill named
  `harness-e2e`) is reported with its root and `1 reference · tools: bash,
  skill`, which proves discovery, frontmatter parsing and the resource index
  without a model. No skill ships in the repository now.
* **Skill activation**: `/skill:harness-e2e ping-1234` parsed the command,
  rendered `$1` into the body, submitted the instructions as the prompt, and the
  model answered `SKILL-E2E:PING-1234`. The skill asks for the marker
  **uppercased**, so the screen match cannot be a copy of the prompt.
* **Skill listed after activation**: `/skills` then showed
  `* harness-e2e [project] …` — the activation state is in the snapshot the
  interface renders.
* **Skill tool invocation**: a prompt that never mentions `/skill:` ("use your
  skill tool to load … marker tool-42") made the model call `skill` with
  `action=load`; the tool result carried the instructions and the answer was
  `SKILL-E2E:TOOL-42`, proving model-driven invocation, progressive disclosure
  and the tool path.
* **Abort**: a deliberately longer prompt ("count from 1 to 40"), `Ctrl+C` while
  `Status: Streaming`, then `error  Operation aborted` and `Status: Error`.
* **Abort / post-abort recovery**: Ctrl+C is sent one second after the prompt,
  not while polling for `Status: Streaming` — a fast model can finish a short
  answer between the poll and the key, and aborting during connect is supported
  anyway. The recovery row asserts state transitions rather than a count of a
  marker, because the aborted turn's output can scroll an earlier answer off the
  screen. The interface also hands a message typed while an aborted run is still
  settling back to the line with a notice, instead of steering it into a run with
  no drain point left.
* **Clean shutdown**: after `Ctrl+Q` the pane returned to a usable shell that
  accepted and ran `echo CLEAN_EXIT`.
* **Session isolation**: every session that existed before the run still existed
  after the temporary session was killed and deleted.

### Automated vs live vs manual

| Layer | How it was validated |
|---|---|
| Core semantics, extension system, provider protocol parsing, TUI rendering, skills (discovery, activation, budgets, resources, marketplace parsing, guard) | automated tests (382), no network |
| Command Code HTTP + SSE | live, two routes on a verified-free model; `/messages` fixture-tested only |
| Terminal behaviour | automated driving of a real zellij session (`scripts/e2e-zellij.sh`), assertions on dumped screen contents |
| Manual inspection | the same screens were inspected by hand while debugging the script; no row in the table above is based on manual inspection alone |

### Marketplace (skills.sh) verification

Run against the real CLI and the real marketplace on this machine (Node
`v26.13.1`, `npx skills`), with the free model. The harness command line was
driven in a throwaway zellij session; the transcript rows below are the app's own
notices.

```text
/skills search typescript
  skills.sh: 10 result(s) for `typescript` — install with `/skills <name>`
  typescript-pro — owner/repo · 16700 installs
  …

/skills typescript-pro
  installing `typescript-pro` from skills.sh (project (<repo>)…)
  installed `typescript-pro` (6 file(s)) into <repo>/.agents/skills/typescript-pro
  7 skill(s) available now — `/skill:typescript-pro` activates it

/skills typescript-pro            # second install: existing detected
  installed `typescript-pro` (6 file(s)) into … , replacing the previous copy

/skills update typescript-pro
  updated `typescript-pro` (6 file(s)) in <repo>/.agents/skills/typescript-pro

/skills info typescript-pro       # installed: local metadata
  typescript-pro [project]
    root: <repo>/.agents/skills/typescript-pro

/skills info webapp-testing       # not installed: resolved on skills.sh
  webapp-testing — not installed (skills.sh)
    source: anthropics/skills
    page: https://skills.sh/anthropics/skills/webapp-testing
    Toolkit for interacting with and testing local web applications using Playwright…
    install with `/skills webapp-testing`

/skills remove typescript-pro
  removed `typescript-pro` from <repo>/.agents/skills/typescript-pro

/skills remove typescript-pro     # nothing there any more
  error: /skills remove typescript-pro failed: skill `typescript-pro` is not installed here
```

**skills.sh was the only marketplace used.** Discovery (`find`), resolution
(`add <source> -l`), installation (`add <source> --skill <name> -a codex -y`),
update and removal all went through the official Vercel Labs CLI; the harness
issues no marketplace HTTP request of its own and has no GitHub search. The only
GitHub traffic was the CLI cloning the repository skills.sh named.

**Mandatory installations**

| Skill | How it was installed | Where it landed | Recognised by the harness |
|---|---|---|---|
| Playwright CLI | `playwright-cli install --skills=agents` (the package's own official mechanism, CLI already present at `~/.bun/bin/playwright-cli`) | `~/.agents/skills/playwright-cli` | yes: `--list-skills` shows it as a `user` skill with 10 references and `allowed-tools: bash` |
| frontend-design | `npx skills add anthropics/skills --skill frontend-design -g -a codex -y` (skills.sh) | `~/.agents/skills/frontend-design` | yes: `--list-skills` shows its description and root |

One deviation to record precisely: the brief names
`https://github.com/anthropics/claude-code`,
`plugins/frontend-design/skills/frontend-design/`. That path returns **404** on
the repository's default branch today (checked directly). skills.sh resolves the
skill to the official Anthropic repository `anthropics/skills`, path
`skills/frontend-design/SKILL.md` (1.2M installs on skills.sh), and that is what
was installed. No unofficial copy was used, and no substitute marketplace was
consulted.

Both packages survive a restart: they are ordinary files under
`~/.agents/skills`, which is in the user-level scan, and a fresh
`own-harness --list-skills` reports them without any session state.

## 4. Architecture notes worth repeating

* **The core cannot reach a provider's endpoint, a TUI, or an extension.** The
  only abstraction it holds is `dyn Provider` (plus `dyn Frontend` in the host).
  `scripts/check.sh` fails if that changes.
* **The harness runs with zero extensions**: it builds, reports an empty
  registry, rejects a prompt with `NoModel`, and shuts down cleanly
  (`tests/zero_extensions.rs`).
* **A broken extension cannot take the harness down**: it is marked `Failed`,
  rolled back, and the rest keep working; the TUI shows the reason.
* **Adding a provider or a frontend needs no loop change**: register a capability
  and the existing registry, snapshot and command surface pick it up. The TUI
  displays whatever provider and model the registry selected.

## 5. Remaining limitations

Summarised from `docs/limitations.md`:

* The Anthropic `/messages` route is implemented and fixture-tested but has no
  live validation: no free model advertises that route.
* ZDR (`CMD_ZDR=1`) cannot be exercised on the free tier (provider answers 422);
  the header and the error path are unit-tested.
* The live catalog publishes no pricing and no credits endpoint, so cost and
  credits are always `unavailable` for Command Code models.
* `/reload` re-runs the extension lifecycle; it cannot re-import compiled code,
  and it is refused while a run is active.
* One transcript per harness: sessions persist (opt-in `session_dir`) and
  compaction has one active checkpoint; branching is out of scope.
* No dynamic library loading. Provider packages are separate processes speaking
  the versioned wire; linked-in extensions are compile-time crates registered by
  the composition layer.
* Tool arguments are validated as "must be a JSON object", not against their full
  JSON Schema.
* Providers, frontends, tools, commands, policies, modes and skills are
  implemented; storage, context, middleware and observability are reserved in the
  capability registry.

## 6. Commands

```bash
# build, test, lint, architecture boundaries
./scripts/check.sh

# individual gates
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace

# live provider smoke (verified-free model only)
CMD_LIVE_TEST=1 cargo test -p command-code-provider-no-official --test live

# terminal end-to-end
./scripts/e2e-zellij.sh

# run it
./target/debug/own-harness --list-models
./target/debug/own-harness
./target/debug/own-harness --no-tui --prompt "Reply with exactly: HARNESS_OK"
```
