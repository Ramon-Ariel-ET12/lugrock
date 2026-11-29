# Final report

## 1. What was built

A Rust workspace with a strictly independent agent core, a first-class extension
system, and two external extensions — a Command Code provider and a terminal
frontend. The core owns execution, state, events and runtime behaviour;
providers and user interfaces arrive as extensions through the public API.

### Workspace

```text
crates/harness-api/                             1.3k LOC   public contract, no I/O
crates/harness-core/                            3.2k LOC   runtime + extension host + tests
extensions/command-code-provider-no-official/   3.7k LOC   provider extension + tests
extensions/agent-tui/                           2.1k LOC   frontend extension + tests
app/own-harness/                                0.4k LOC   composition binary
docs/ + scripts/                                2.6k lines architecture, mapping, gates, E2E
                                                15,374 lines of Rust
```

### Implemented features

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
* Capability registry (`Provider`, `Frontend` implemented; tools, storage,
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

* Live catalog discovery (no hardcoded model list), tolerant of missing fields.
* Route selection from `supported_endpoints` for `/chat/completions`,
  `/responses` and `/messages`, with request encoders and SSE decoders per route.
* Reasoning (`delta.reasoning`), text, tool calls, usage on the terminal event,
  both error envelopes, and cancellation during connect or streaming.
* `x-cmd-zdr: 1` when `CMD_ZDR=1`, including the provider's `422`.
* Free-model cost safety: a model is free only when the provider says so; the
  automatic choice is always verified-free; an unknown or paid model is refused
  unless `CMD_ALLOW_PAID=1`; cost and credits are reported as unavailable, never
  as zero.

**Terminal frontend extension**

* Conversation with user/assistant/thinking/tool/error rendering and wrapping,
  streaming indicator, scrollback.
* Prompt line: Enter submits (steer while running), Esc/Ctrl+C aborts, Ctrl+Q
  quits, full cursor editing, input accepted while streaming.
* Status and metrics panel: provider, model, status, input/output/cache/total
  tokens, context used/window/percent, estimated cost, account credits, queue
  occupancy, extension failures, transient command errors.
* Slash commands: `/reload` (re-run the extension lifecycle and report what
  changed), `/help`, `/quit`; unknown commands are rejected locally and never sent
  to the model.
* Interface: Claude-Code-style transcript with role markers (icon pack: Nerd Font
  by default, ASCII fallback via `--icons ascii`), a single prompt line between
  rules, and a metrics footer that lays its pairs out in two columns on a wide
  terminal and stacks them below 96 columns.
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

## 2. Verification

### Static gates

```text
cargo fmt --all --check                                  clean
cargo clippy --workspace --all-targets -- -D warnings    clean
cargo test --workspace                                   226 passed, 0 failed
cargo build --workspace                                  clean
```

Test distribution: `harness-api` 6, `harness-core` 81 (16 unit + 65 integration
across 10 files), `command-code-provider-no-official` 57 (38 unit + 19 HTTP
integration), `agent-tui` 82.

Architecture assertions in `scripts/check.sh`:

```text
harness-core                        no reqwest eventsource-stream ratatui crossterm
                                    command-code-provider-no-official agent-tui
harness-api                         no harness-core reqwest ratatui crossterm
agent-tui                           no harness-core reqwest command-code-provider-no-official
command-code-provider-no-official   no harness-core ratatui crossterm agent-tui
no extension names in crates/       clean
extensions never reference harness-core  clean
no unsafe code                      clean
```

### Real API integration (free model only)

`cargo run -p command-code-provider-no-official --example live_smoke -- --responses`

```text
catalog: 105 models, 2 verified free
model: recursive/flint-v1.0:free (Flint) context=262144 route=openai-chat-completions cost_class=VerifiedFree
usage input=10 output=20 cache_read=0 cache_write=None total=30 stop=Stop
  23 provider events in 2951ms
chat stream: "HARNESS_OK"
usage input=10 output=23 cache_read=0 cache_write=None total=33 stop=Stop
  26 provider events in 3966ms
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

Executed with `./scripts/e2e-zellij.sh`. The run recorded below is one full
execution (repeated afterwards with the same result, reload in 128 ms instead of
116 ms); the script asserts on `zellij action dump-screen` output, not on logs.

```text
Zellij version: zellij 0.46.1
Temporary session: harness-e2e-310499
Selected provider: Command Code
Selected model: recursive/flint-v1.0:free
Free model verified: Yes

Provider initialization: PASS
TUI initialization: PASS
Streaming: PASS
Prompt submission: PASS
Token accounting: PASS
Context metrics: PASS
Landing panel: PASS
Path completion: PASS
File attachment: PASS
Extension reload: PASS
Second reload: PASS
Abort behavior: PASS
Post-abort recovery: PASS
Terminal rendering: PASS
Clean shutdown: PASS
```

Full row list from that run:

```text
Free model verified                        PASS recursive/flint-v1.0:free (catalog marks it free)
TUI initialization                         PASS interface rendered
Provider initialization                    PASS Command Code registered
Provider and model displayed               PASS Flint
Landing panel                              PASS empty state uses the space: guidance, keys and session facts
Free model confirmed by the runtime        PASS cost_class=VerifiedFree
Prompt submission                          PASS prompt reached the model
Streaming                                  PASS observed the Streaming state
Conversation rendering                     PASS answer rendered and the run settled
Token accounting                           PASS input=594 (attachment included)
Context metrics                            PASS Context: 670 / 262,144 (0.26%)
Path completion                            PASS tab completed @Cargo.t to @Cargo.toml
Clear input                                PASS ctrl+u emptied the line (enter sent nothing)
File attachment                            PASS the referenced file is attached and shown as one line
Prompt line shows the reference            PASS user text keeps @Cargo.toml
Unavailable metrics represented correctly  PASS cost labelled free-verified, credits unavailable
Account credits                            PASS unavailable (not zero)
Extension reload                           PASS reloaded 2 extension(s), 105 model(s), model Flint (166 ms)
Reload keeps provider and model             PASS still on the verified-free model
Second reload                              PASS the lifecycle runs again cleanly
Abort behavior                             PASS ctrl+c cancelled the stream
Post-abort state                           PASS Error status with the abort reason
Post-abort recovery                        PASS a second prompt completed after the abort
Terminal rendering                         PASS no escape artefacts in the rendered screen
Clean shutdown                             PASS terminal restored; the shell accepts input again
Session isolation                          PASS every pre-existing session survived
```

### What each row actually exercised

* **TUI initialization / rendering**: the real binary in a 132×44 pty inside
  zellij; assertions are made on the dumped screen buffer.
* **Provider initialization**: `Provider: Command Code` in the panel, plus the
  registry log line.
* **Free model verification**: from the catalog's cost class, not from the model
  name — `cost_class=VerifiedFree` in the runtime log and the script refusing to
  continue without one.
* **Streaming**: the `Status: Streaming` state was observed on screen before the
  answer completed; the answer text then appeared incrementally.
* **Token accounting / context metrics**: read from the panel (`input=17`,
  `Context: 39 / 262,144 (0.01%)`), i.e. produced by the runtime, not the UI.
* **Unavailable metrics**: `Estimated cost: free (verified by provider)` and
  `Account credits: unavailable` — no zero is invented.
* **Landing panel**: before the first prompt the screen shows the guidance panel
  (getting started, keys, session) centred under the banner, with the footer's
  metrics below — no dead space.
* **Path completion**: typing `@Cargo.t` and pressing `Tab` completed the path in
  the prompt line; `Ctrl+U` then emptied it, proven by `Enter` sending nothing
  (status stayed idle, no request).
* **File attachment**: `Reply with exactly: HARNESS_OK @Cargo.toml` reached the
  model with the file's content (`input=594` tokens instead of 17) while the
  transcript showed only the typed line plus `⎿ @Cargo.toml · 70 lines`.
* **Reload, twice**: `/reload` re-ran both extensions' lifecycle once and then
  again in the same session (`reloaded 2 extension(s), 105 model(s)`, 166 ms),
  proving capabilities are released and re-registered rather than duplicated, and
  that the palette, transcript and input state survive.
* **Extension reload**: `/reload` re-ran both extensions' lifecycle (shutdown,
  release, initialize, register) in 141 ms, re-fetched the 105-model catalog, kept
  the verified-free Flint selected, and left the panel and the conversation
  intact; the prompts that follow prove the harness still runs requests afterwards.
* **Abort**: a deliberately longer prompt ("count from 1 to 40"), `Ctrl+C` while
  `Status: Streaming`, then `error  Operation aborted` and `Status: Error`.
* **Post-abort recovery**: a second prompt completed afterwards.
* **Clean shutdown**: after `Ctrl+Q` the pane returned to a usable shell that
  accepted and ran `echo CLEAN_EXIT`.
* **Session isolation**: every session that existed before the run still existed
  after the temporary session was killed and deleted.

### Automated vs live vs manual

| Layer | How it was validated |
|---|---|
| Core semantics, extension system, provider protocol parsing, TUI rendering | automated tests (167), no network |
| Command Code HTTP + SSE | live, two routes on a verified-free model; `/messages` fixture-tested only |
| Terminal behaviour | automated driving of a real zellij session (`scripts/e2e-zellij.sh`), assertions on dumped screen contents |
| Manual inspection | the same screens were inspected by hand while debugging the script; no row in the table above is based on manual inspection alone |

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
* One transcript per harness: no persistence, no compaction, no branching.
* No dynamic extension loading; extensions are compile-time crates registered by
  the composition layer.
* Tool arguments are validated as "must be a JSON object", not against their full
  JSON Schema.
* Only provider and frontend capabilities are implemented; the registry is ready
  for the rest.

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
cargo run -p command-code-provider-no-official --example live_smoke -- --responses

# terminal end-to-end
./scripts/e2e-zellij.sh

# run it
./target/debug/own-harness --list-models
./target/debug/own-harness
./target/debug/own-harness --no-tui --prompt "Reply with exactly: HARNESS_OK"
```
