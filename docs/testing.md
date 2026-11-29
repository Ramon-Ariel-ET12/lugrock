# Testing

226 tests, no API key required. Live validation is separate and explicit.

## The gates

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace
```

or, in one step, with the architecture assertions included:

```bash
./scripts/check.sh          # everything
./scripts/check.sh --quick  # skip the final build (tests already build)
```

`scripts/check.sh` also fails the build if `harness-core` gains a dependency on
`reqwest`/`eventsource-stream`/`ratatui`/`crossterm`/an extension, if `crates/`
ever names an extension, if an extension references `harness_core`, or if `unsafe`
appears anywhere.

## Test matrix

### `harness-api` (6)

Unit tests for the pure contract pieces: usage accumulation and context maths,
cost availability, model ids, content helpers.

### `harness-core` (81)

| File | What it proves |
|---|---|
| `src/event_bus.rs` (4) | order, sequence numbers, replay, dropped-subscriber cleanup, bounded journal |
| `src/queue.rs` (3) | `all` vs `one-at-a-time`, peek does not consume |
| `src/state.rs` (3) | leading system message, status precedence, context percent |
| `src/extension.rs` (6) | lifecycle event order, failure isolation, duplicate ids, reverse shutdown, duplicate frontend, invalid manifest |
| `tests/state_init.rs` (5) | zero-extension build, initial state, model selection through the registry, credits, tool-loadout announcement |
| `tests/event_order.rs` (5) | exact event sequences for prompt, tool round trip, provider failure; one `agent_end`, last |
| `tests/streaming.rs` (6) | partial growth, reasoning content, usage accumulation, context from the latest response, priced estimate, pending tools, updates before end |
| `tests/abort.rs` (5) | mid-stream abort, abort before output, abort during connection, recovery, aborted tool batch |
| `tests/queues.rs` (11) | initial steering poll, both drain modes, follow-ups, clears, continue fallbacks, busy rejection |
| `tests/tools.rs` (14) | sequential/parallel ordering, sequential override, unknown tool, bad arguments, blocked calls, after-hook rewrite, terminate rules, truncation, panic handling, ids and args |
| `tests/subscribers.rs` (4) | identical order for two subscribers, cleanup, replay of lifecycle events, slow subscriber backpressure |
| `tests/reload.rs` (7) | re-initialization without duplicate capabilities, catalog refresh, model survival and fallback, transcript preserved and usable after reload, refusal while running, failure isolation during reload, full lifecycle event sequence again |
| `tests/extension_host.rs` (6) | failing extension isolation, rollback, duplicate provider, frontend run against the public API, provider without models, shutdown |
| `tests/zero_extensions.rs` (2) | the harness builds, runs, prompts (with a precise error) and shuts down with no extensions at all |

### `command-code-provider-no-official` (57)

| File | What it proves |
|---|---|
| `src/*` unit tests (38) | catalog parsing and routing, free classification, model selection matrix, request encoding per protocol, SSE decoding per protocol, usage mapping, both error envelopes, partial-message assembly, argument salvage |
| `tests/provider_integration.rs` (19) | catalog fetch over HTTP, route resolution from the live shape, chat/responses/messages streams end to end against `wiremock`, auth header, ZDR header, ZDR 422, 401, 400 envelopes, wrong-route and unknown-model refusal, paid-model refusal, cancellation during connect, catalog failure, configuration parsing, provider registration through the extension contract |

### `agent-tui` (82)

| Module | What it proves |
|---|---|
| `format.rs` (5) | thousands separators, "unavailable" is never zero, free vs priced vs unknown cost, context rendering, usage line |
| `keys.rs` (6) | editing keys, Enter, Esc/Ctrl+C semantics by run state, Ctrl+Q, Tab, Ctrl+U, Ctrl+E |
| `app.rs` (8) | input editing and cursor, submit/blank, abort vs quit, scroll clamping, provider names, elapsed tracking, extension failure reporting, notice capping |
| `ui.rs` (5) | word wrapping (width, hard breaks, unicode, empty paragraphs), footer height stacking |
| `palette.rs` (9) | color parsing (hex/name/index) and round-trip, dotted fallback chain, open roles, overrides that accept new roles and reject bad colors without dropping good ones, the default palette defines every role the interface asks for, per-tool roles, override-spec parsing |
| `icons.rs` (2) | pack name parsing and default, every slot has a single-width ASCII fallback |
| `attach.rs` (12) | reference extraction (word start, punctuation, dedup), file and directory collection, binary detection, truncation on a char boundary, caps, prompt composition and its inverse |
| `completion.rs` (6) | directories first, case-insensitive prefix, nested levels, hidden files, ignored directories, bound |
| `command.rs` (3) | `/reload`, `/help`, `/quit`, aliases, unknown commands are not prompts |
| `lib.rs` (26) | rendered screens via `TestBackend`: idle, streaming, error, metrics from the snapshot, prompt vs steer, Esc/Ctrl+C, event refresh, failed extension, rejected command, `/reload` reporting, `/reload` failure, `/help` + `/quit`, unknown command; `@path` attachments in the prompt, directory listings, missing-path recovery, chip rendering, Tab completion (file and directory), Esc closing the list, Ctrl+U, palette roles painted per message/tool/metric (asserted on cell colors), and `/reload` keeping the palette |

## Live smoke (needs credentials)

```bash
cargo run -p command-code-provider-no-official --example live_smoke             # chat completions
cargo run -p command-code-provider-no-official --example live_smoke -- --responses
```

Reads `CMD_API_KEY`/`COMMAND_CODE_API_KEY` from the environment or `.env`,
picks only a model the catalog marks free, refuses anything else, and prints the
selected model, the event count, the usage and the streamed text.

Observed run:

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

## End-to-end in a real terminal (zellij)

```bash
./scripts/e2e-zellij.sh          # full run, own session, cleaned up
./scripts/e2e-zellij.sh --keep   # keep the session and dumps for inspection
```

What it does:

1. checks `zellij`, builds the binary;
2. runs `own-harness --list-models` to prove credentials work and to read the
   cost class of the selected model (the key is never printed);
3. refuses to continue unless a model is verifiably free;
4. creates one temporary session (`harness-e2e-<pid>`) on a sized pty
   (`stty rows 44 cols 132`) and records every pre-existing session;
5. launches the real binary in that pane and drives it with
   `zellij action write-chars` / `write` / `send-keys`;
6. asserts on `zellij action dump-screen` output, not on application logs;
7. kills and deletes only its own session, then verifies every pre-existing
   session survived.

New rows beyond the brief cover this build's additions: path completion, clearing
the line, file attachment, the prompt line keeping its `@reference`, the landing
panel that fills the empty screen, extension reload and a second reload (the
lifecycle is idempotent). The rows
it reports also include the ones in the brief (provider and TUI initialization,
free-model verification, provider/model display, prompt submission, streaming,
conversation rendering, token accounting, context metrics, unavailable
cost/credits, abort, post-abort recovery, terminal rendering, clean shutdown and
session isolation) plus two it needs for this build: **extension reload** and
**reload keeps provider and model**. `docs/report.md` records the result of an actual run.

### Manual fallback

If automated driving is unavailable, do exactly the same steps by hand:

```bash
zellij --session harness-manual
# in the pane:
cd <repo> && ./target/debug/own-harness --log-file /tmp/harness.log
```

Then, watching the real screen:

1. confirm `Provider: Command Code`, `Model: Flint`, `Status: Idle`;
2. type `Reply with exactly: HARNESS_OK`, press Enter;
3. watch the text arrive incrementally and `Status: Streaming` → `Status: Idle`;
4. read the counters: `Input …`, `Output …`, `Context: … / 262,144`, and
   `Estimated cost: free (verified by provider)`, `Account credits: unavailable`;
5. type `@Cargo.t` and press `Tab`; confirm the line completes to `@Cargo.toml`,
   then press `Ctrl+U` to clear it;
6. type `/reload`, press Enter; confirm a `· reloaded …` line appears and the
   footer is unchanged;
7. type `Count from 1 to 40, one number per line.`, press Enter, press `Esc`
   while streaming, confirm `error  Operation aborted` and `Status: Error`;
8. type `Reply with exactly: HARNESS_OK` again, confirm the agent still answers;
9. press `Ctrl+Q`; confirm the shell prompt returns and accepts `echo ok`;
10. `zellij kill-session harness-manual` and `zellij delete-session harness-manual`.

Record which of those you actually performed; do not claim the automated run if
you did the manual one.
