# Testing

978 tests, no API key required. Live validation is separate and explicit.

Per-file counts are deliberately absent: they drift within a release and cost
more to maintain than they inform. Per-crate totals are measured with
`cargo test -p <crate>`; `docs/report.md` records the last measured run.

## Where a new test goes

| The behaviour involves | Put the test in |
|---|---|
| a pure rule (a message merge, a token estimate, a key mapping) | a `#[cfg(test)]` module in the same file |
| the loop, the state, sessions, tools, skills, an extension's lifecycle | `crates/harness-core/tests/<area>.rs`, driving `HarnessBuilder` and the public API |
| a protocol adapter or the transport | `crates/harness-core/tests/provider_transport.rs` for HTTP and retry, `crates/harness-core/tests/protocol_equivalence.rs` for a wire shape, or a `#[cfg(test)]` module beside the adapter in `crates/harness-core/src/providers/protocols/` |
| the interface's rendering | `agent-tui/src/*.rs` `#[cfg(test)]`, with `render_ascii` so no Nerd Font is needed |
| the security policy | `guardrails/src/*.rs` for the rules, `guardrails/tests/sandbox.rs` for the kernel boundary |
| something visible in a real terminal | `scripts/e2e-*.sh`, asserting on dumped screens |

A test that needs a provider uses the scripted one in
`crates/harness-core/tests/support`; a test that needs the network does not exist.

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
./scripts/check.sh fmt clippy test   # just those steps, in this order
```

`.github/workflows/ci.yml` runs the same steps, one job each, on every push and
pull request: `fmt`, `clippy`, `test`, `boundaries`, and the session-selector
end-to-end against the scripted provider (zellij installed from its release,
`KEEP=1` so a failure uploads the screens). `.github/workflows/e2e-live.yml` is
the full live run, `workflow_dispatch` only because it spends provider quota; with
no `CMD_API_KEY` secret its rows report `blocked` rather than passing quietly.
The scripts are the source of truth in both directions — no workflow re-implements
a gate.

`scripts/check.sh` also fails the build if `harness-core` depends on a terminal
library, an extension or `harness-sdk`; if `harness-sdk` depends on a terminal
library or an extension; if an extension depends on `harness-core` or names it in
source; if `crates/` ever names an extension; if an obsolete crate directory or
manifest reappears; or if `unsafe` appears anywhere. `reqwest` is allowed in the
engine: provider transport and the protocol adapters are its responsibility.

## Test matrix

### `guardrails`

| Area | What it proves |
|---|---|
| `src/modes.rs` | the built-ins parse and say what they mean (including `tools: skill: allow`), an unmentioned effect is denied, an unknown effect or decision is an error, a missing name falls back to the file stem, a user file overrides a built-in and a broken file is a diagnostic, and only `.md` files are modes |
| `src/config.rs` | rules merge from both files with the workspace winning scalars, a broken file is fatal, relative and `~` patterns become absolute, an unknown mode is reported with the alternatives, and an invalid decision is fatal |
| `src/glob.rs` | `*` stays inside a component, `**` crosses them, `?` and literals behave, trailing slashes are ignored, and the matcher never normalizes `..` |
| `src/rules.rs` | deny beats ask beats allow, an allow rule lifts an ask but never a deny, command prefixes match exactly or with a trailing `*`, rules are tool-scoped and compare basenames, a compound is matched per component, and path rules use normalized globs |
| `src/paths.rs` | locations are component-wise, devices are not system writes, the sensitive floor covers names/directories/templates, configured patterns add and exempt, a secret under an innocent name is sniffed, `..` is lexical, a symlink cannot smuggle a path, and non-existent paths resolve through their existing ancestor |
| `src/bash.rs` | one call is one component, chains are split, `&&`/`||`/`&`/groups/subshells are not guards, quoting does not hide a command, symlinked paths resolve, redirections are effects, substitutions are followed, nested shells and script files are analyzed, stdin shells are unresolved, download-into-shell is flagged, variables resolve only when statically known, ANSI-C quoting is dynamic, `eval`/wrappers are followed, `xargs` input is unresolved, privilege is reported, `find`/`git` subcommands are classified, package managers report network and code, unknown programs are unresolved, parse errors are reported, loop bodies are analyzed, functions are conservative, `cd` moves the cwd, and the raw-substitution safety net catches `[[ … $(…) ]]` |
| `src/policy.rs` | auto allows development and denies the floor, auto asks outside/network/unknown, plan refuses writes and code but allows reads and scratch, the workspace root is never deleted, a sensitive file is denied in every mode and by no rule, a hidden secret is sniffed, an unknown tool is denied by default, a session grant lifts an ask but never a deny, a broken configuration refuses everything, rules can lift asks, the sandbox mode is reported and `required` refuses, `explain` decides without executing, the CLI mode wins and an unknown one is fatal, a Markdown mode is loaded and selectable, `git status` stays a read in plan mode, and an approved outside write grants its directory |
| `src/sandbox.rs` | off reports it, a missing launcher is unavailable and `required` refuses, the spec names the write roots, the env and the network boundary (and an approved directory), and a launcher that refuses the probe is unavailable |
| `src/redact.rs` | a private-key block is replaced whole, token shapes are replaced but short words are not, assignment values are masked with the key kept, an unterminated key block is redacted to the end, and ordinary output is untouched |
| `src/command.rs` | status names the mode and the sandbox, `explain` shows a denial without executing, and an unknown mode is an error while switching works |
| `src/shell.rs` | the moved `bash` tool: descriptor and schema, stdout, stderr merged after stdout, non-zero exit reported with its code, silent success, an explicit cwd honoured, the session directory as the default, a missing session directory reported, unusable/missing/blank commands rejected, bad `timeout_ms` rejected, timeout and cancellation kill the child, middle truncation keeps the tail, a bad shell is a tool error, config clamping |
| `src/lib.rs` | the manifest declares policy, tools and commands, and initialization registers one policy, one `bash` tool and one command |
| `tests/sandbox.rs` | the real launcher (skipped with a message when the kernel has no Landlock): the probe, an allowed write, a refused outside write, `/dev/null`, `--no-network` refusing TCP, an env variable, a usage error exiting 64, and a missing directory not created |

### `own-harness` — session commands (8)

`src/session_cli.rs` covers the command-line half of the session list:
newest-first rows with workspace, count and title; an empty store; an exact id
and a unique prefix resolving to the canonical workspace; an ambiguous prefix
naming its candidates; an unknown id pointing at `--list-sessions`; a session a
live process holds being refused and marked `in use by pid`; a workspace that is
gone being refused without rewriting the record; and the store following
`--session-dir` or the config directory.

`tests/guardrails_end_to_end.rs` runs the shipped code — the gateway, the
Guardrails policy and analyzer, the real `bash` tool, the interaction contract and
output redaction — with a scripted provider and a scripted frontend:
an allowed command runs and writes its proof file, a denied one never executes
(and the workspace survives), a sensitive file is neither read nor shown, an
approved outside write runs while a rejected one does not, a dismissal is not
reported as a rejection, plan mode refuses the workspace but allows inspection, a
token in the output is redacted before the model sees it, two live sessions with
the same id never share a temp file, and `/guardrails` is registered and answers.

### `harness-core` — provider transport and protocols

| File | What it proves |
|---|---|
| `src/providers/transport/sse.rs` | the `[DONE]` sentinel is recognised and a payload parses as JSON, an invalid payload is a protocol error, and the retry backoff is bounded by the hint and the cap (a 60 s hint becomes the 5 s cap, a short hint is honoured) |
| `src/providers/transport/error.rs` | the `OpenAI`, gateway and Anthropic error envelopes all parse, a non-JSON body falls back to a trimmed excerpt, a long multi-byte body is cut on a character boundary, the status table classifies 401/403/400/413/429/503, only transient statuses retry, and a vendor rule can override exactly one status |
| `src/providers/transport/json.rs` | the field readers treat `null` and a missing key the same |
| `src/providers/transport/request.rs` | a reasoning effort is sent only when the catalog advertises that level, an undeclared level is not sent, and `off` never produces one |
| `src/providers/protocols/usage.rs` | chat usage maps cache-read, reasoning and a provider-reported zero cache-write, responses usage leaves an unreported cache-write `None`, and Anthropic usage merges its two events |
| `src/providers/protocols/{chat,responses,messages}.rs` | each adapter encodes its request body and decodes its stream vocabulary; the shared `wire::drive` owns the frame loop, the terminal event and `NOT_TERMINATED` |
| `tests/provider_transport.rs` | over a real wiremock gateway: a stream decodes, a 429 is retried with the hint and then succeeds, a 400 is never retried, the retry budget is bounded and surfaces the classified error, an exhausted rate limit keeps its `Retry-After` in ms, cancellation during connect returns `Cancelled`, a vendor classifier sees the failed response, a vendor classifier cannot change which statuses retry |
| `tests/provider_generic.rs` | a declarative profile loads and parses the catalog, injects the bearer credential, selects the preferred verified-free model and streams; a keyless provider reports readiness; a 401 is `ProviderError::Auth`; priced and unknown models require the opt-in; an unknown model and a wrong route are refused before the request; cancellation during catalog setup is `Cancelled`; discovery reuses the loaded snapshot; a pinned model is validated; the stock pasted-key method and the unavailable credits capability are declared |
| `tests/protocol_equivalence.rs` | one logical response expressed in all three wire shapes decodes to the same message, so an adapter that drifts fails immediately |

### `harness-core` — packages and the wire

| File | What it proves |
|---|---|
| `src/extensions/protocol/frame.rs` | every frame round-trips through JSON unchanged; a request is tagged by operation (`refresh`, `default_model`); a provider error crosses the pipe intact; frames travel over a buffer in both directions and EOF is `None`; a line that is not a frame is reported with an excerpt; a frame over the cap is refused before it is parsed |
| `src/extensions/protocol/serve.rs` | a rejection from the host ends the process with the host's reason; a closed pipe is reported as closed, not as a protocol error |
| `src/extensions/loading/manifest.rs` | a source and a prebuilt package parse; the id must match the directory and be a safe name; a different contract version names both versions; an extension that registers nothing is refused; exactly one of `entry`/`binary`, with an existing binary; a path may not escape the package; an unknown key is an error; capabilities and permissions deduplicate |
| `src/extensions/discovery/mod.rs` | both roots are read and a user package overrides a system one (with a diagnostic); a missing root is a note, not a failure; a broken package is reported while the rest load, a stray file is not a package and a hidden directory is skipped; an incompatible package is an error; discovery never writes to the system root; the layout follows the environment |
| `src/extensions/loading/fingerprint.rs` | identical trees hash identically; a changed byte, an added file or a different toolchain changes the hash; build output and version control are ignored; a symlink is hashed by its target text, a changed link target changes the hash, and a link to `/dev/zero` is never opened; a package too large to hash whole is refused rather than approved in part |
| `src/extensions/loading/trust.rs` | an approval survives a reload; a missing file means no approvals; a malformed file is an error rather than an empty store; forgetting removes exactly one approval; a save leaves no temporary file behind |
| `src/extensions/lifecycle/runtime.rs` | the approval decides before the cache (forgetting an approval hides a build that is still on disk), and a listing re-reads both roots so a package added after startup appears |
| `src/extensions/loading/build.rs` | a user prebuilt package and a user source package are both refused until approved, and a system one is trusted by provenance; a changed package is reported as changed; a missing `cargo` is named; the package directory is copied, never written; a symlink that leaves the package is refused before `cargo` runs, and a relative link inside it is recreated; the installed SDK is linked into the build tree |
| `tests/extensions_build_cache.rs` | against a real `cargo`: a system package builds, runs and is reused from the cache without touching its source directory; a changed package gets a new build and keeps the old one; a broken package reports the compiler error and leaves no marker; a build that writes far more than a pipe buffer finishes instead of deadlocking; a package that compiles against the installed SDK builds; a user package is rebuilt only after approval |
| `tests/extensions_host.rs` | the host against the fixture package in `tests/fixtures/echo-provider`, which the test compiles and starts: it starts and registers its provider; the catalog and the stream come from the process; a rejected credential is rejected across the pipe; a sign-in flow asks the interface through the host; a package built against another contract is refused with both versions; a package that exits before introducing itself, or that announces another id, is refused; shutdown stops the process and is idempotent; a shutdown/initialize pair (what `/reload` does) starts a fresh process that serves, and a failing rebuild restarts the previous binary; a process that dies mid-stream becomes a terminal error event |
| `tests/extensions_provider_host.rs` | discovery, preparation, process start and registration together, with a real fixture package copied into a system root as a prebuilt binary; with no package the linked-in fallback serves; a package installed after startup is hosted by the next initialize, and the fallback is not registered beside it |

The fixture `tests/fixtures/echo-provider` is not a workspace member: it declares
its own `[workspace]`, depends on `harness-sdk` by path, and is built into
`target/fixture-sdk` by the test that uses it, so the host tests run against a
real process rather than a mock of one.

### `harness-sdk`

`tests/extension_surface.rs` proves the SDK is usable on its own: a provider, a
tool, a command, a policy and a hook are implemented using only `harness_sdk::…`
paths, and the provider encodes and decodes through the engine's adapters
re-exported under `harness_sdk::provider::protocols` and
`harness_sdk::provider::transport`. It is a compile-time contract as much as a
behavioural test: no test file names the engine.

### `harness-core` — the contract

Unit tests for the pure contract pieces: usage accumulation and context maths,
cost availability, model ids, content helpers, the command contract (arguments, aliases, help rows, outcomes, the name index)
the compaction contract (the input limit subtracts the output cap and the
reserve but never more than half the window, the threshold is a share of that
limit, the estimate grows with the transcript, only explicit overflow signals
count, a checkpoint message carries its summary and focus, an over-long summary
is cut and marked, the checkpoint round-trips) and session metadata (a title is
the first user line clamped to 80 characters, an empty transcript says so,
an active claim exposes its pid), the skill contract — name
validation (rejects uppercase, empty, leading/trailing separators, over-long),
argument rendering (`$ARGUMENTS`, `$1`/`${2}`, `{{key}}`, quoted spaces, the
append-when-no-placeholder rule, missing positional values), `/skill:` parsing,
and source precedence. `src/api/interaction.rs` covers the interaction
contract: a single choice accepts exactly one enabled option, notes are refused
when the request has none, a multi-selection honours its bounds and rejects
duplicates, required notes are enforced, a disabled option cannot be answered, a
malformed request (empty options, blank title, duplicate ids, everything disabled,
an impossible minimum) is refused before it is offered, a text request enforces
required and length, a form checks every field and refuses unknown keys and
unreachable options, a confirmation reports both outcomes, a mandatory request
refuses a cancellation, and outcomes distinguish answers from cancellations.

| File | What it proves |
|---|---|
| `src/api/stream.rs` | the block accumulator (`PartialResponse`): text opens a block and streams deltas, a changed kind closes the previous block, tool arguments accumulate and parse, invalid arguments are reported not dropped, `finish` carries usage and stop reason, an unterminated stream keeps what was streamed and uses `NOT_TERMINATED`, and arguments that are not an object are refused |
| `src/api/message.rs` | the section rule every encoder applies: a later section of the same name wins, and an empty value removes it |
| `src/api/frontmatter.rs` | scalars, quoted values, lists (`- item` and `[a, b]`), nested `metadata`, block and folded scalars, comments, BOM, missing/unclosed frontmatter, an unparsable line is an error |

### `harness-core` — the runtime

| File | What it proves |
|---|---|
| `src/events/bus.rs` | order, sequence numbers, replay, dropped-subscriber cleanup, bounded journal |
| `src/runtime/queue.rs` | `all` vs `one-at-a-time`, peek does not consume |
| `src/runtime/context_dump.rs` | the request dump names the prompt, its sections, the tools and the transcript; it is deterministic; an unreported cache counter is labelled instead of printed as zero; with a checkpoint it dumps the projected request (summary instead of the covered prefix) |
| `src/runtime/compaction.rs` | a system message alone has nothing to compact and one exchange does; the tail is kept by ratio with a minimum and a cut never separates a tool call from its result; a second compaction builds on the first and carries the previous summary; the request has no tools and a bounded output; a huge tool output is clipped; short and fenced summaries are handled; an over-long summary is cut; a model without a window still gets a ratio |
| `src/sessions/store.rs` | a missing session is `None` and a broken one is an error; a round trip keeps transcript, checkpoint, title and workspace; listing reads metadata only, newest first, and skips a directory with no session; an unreadable metadata file is an error, not a hidden row; ids never escape the root; titles are clamped; a second save keeps creation time and leaves no temporary; the active claim round-trips and a dead pid is stale |
| `tests/compaction.rs` | `/compact` is registered and never sent as a prompt; manual compaction summarizes the prefix, keeps the transcript and passes the focus; the next request carries the summary; a failed summary leaves the context alone; the automatic threshold fires before the request; an overflow is compacted and retried exactly once (the user message is not duplicated); a second overflow is reported; auth failures never compact; tool results never orphan; a second compaction is incremental; compaction is refused while a run is live; a checkpoint is persisted and restored; a checkpoint that does not fit is dropped; the switch governs automatic use but not the user; the command reports what it reclaimed; a huge tool output is summarized as an outcome; reasons are labelled |
| `src/runtime/state.rs` | leading system message, the `tools` prompt section (names, first-line summaries, abbreviations, empty and over-long descriptions), status precedence, context percent |
| `src/extensions/host.rs` | lifecycle event order, failure isolation, duplicate ids, reverse shutdown, duplicate frontend, invalid manifest (also covered end to end in `tests/extension_host.rs`) |
| `src/skills/discovery.rs` | a package is indexed with its scripts/references/assets/other, a directory without `SKILL.md` is not an error, a broken package is reported and skipped, project beats user and the loser is recorded, the earlier root wins within one level, required vs optional roots, unknown metadata is preserved, and `Bash(npx --no-install playwright:*)`-style specs split whole and normalise to tool names |
| `tests/interaction.rs` | the contract through the public API with plain (non-TUI) frontends: a request reaches a frontend and the answer reaches the requester; two independent frontends consume it and both are told when one answers; an invalid answer is refused and the request stays pending; a duplicate answer, an unknown id, a mandatory request's dismissal, a timeout, a run abort, shutdown and a frontend that exits are all rejected or resolved explicitly; several requests resolve independently and out of order; a malformed request never reaches a frontend; one session cannot resolve another session's request; a late frontend replays the pending request; the origin and session survive; required notes are enforced by the runtime; a policy-shaped hook denies a tool call through an interaction (the tool never runs) and allows the next one; and a tool asks the user mid-call and uses the answer |
| `tests/state_init.rs` | zero-extension build, initial state, model selection through the registry, credits, tool-loadout announcement |
| `tests/event_order.rs` | exact event sequences for prompt, tool round trip, provider failure; one `agent_end`, last |
| `tests/streaming.rs` | partial growth, reasoning content, usage accumulation, context from the latest response, priced estimate, pending tools, updates before end |
| `tests/abort.rs` | mid-stream abort, abort before output, abort during connection, recovery, aborted tool batch |
| `tests/queues.rs` | initial steering poll, both drain modes, follow-ups, clears, continue fallbacks, busy rejection |
| `tests/tools.rs` | sequential/parallel ordering, sequential override, unknown tool, bad arguments, blocked calls, after-hook rewrite, terminate rules, truncation, panic handling, ids and args |
| `tests/subscribers.rs` | identical order for two subscribers, cleanup, replay of lifecycle events, slow subscriber backpressure |
| `tests/reload.rs` | re-initialization without duplicate capabilities, catalog refresh, model survival and fallback, transcript preserved and usable after reload, refusal while running, failure isolation during reload, full lifecycle event sequence again |
| `tests/model_catalog.rs` | two providers publish one unified catalog; lookup by `ModelId` and `provider/model`; filtering by provider, protocol, modality and capability; duplicate ids dropped and counted; refresh replaces the catalog and a failure keeps the previous models with `stale` freshness and the old timestamp; one unavailable provider does not hide a healthy one; a provider added or removed is reflected; a provider without a live source refreshes through the default `discover_models`; provider-specific metadata and pricing survive serialization; the frontend API exposes and refreshes the catalog and reports an unknown provider |
| `tests/tool_capability.rs` | an extension's tool is declared to the model and executes, the leading prompt names the tools (and a tool-less harness has no section), a failed extension's tools roll back, two extensions cannot claim one name, composition tools win a collision without duplicating, reload recomposes the set and announces the delta, a reload that empties the loadout removes the section, an unchanged set announces nothing, declarations sort, a tool sees its args and cancel token, an unknown tool is reported to the model |
| `tests/commands.rs` | the harness registers its built-ins for every frontend (aliases included), `/tools` `/reload` `/quit` answer through the public API, `/context` writes the markdown with sections/tools/transcript, an extension command is indistinguishable from a built-in, a duplicate name fails the second extension, an alias cannot shadow a built-in, and a panicking command becomes an error outcome |
| `tests/skills.rs` | discovery indexes metadata without loading bodies (the prompt names the skill but never contains its body), activation renders `$1`/`{{key}}` arguments and marks the skill active in the menu, the model loads and reads through the `skill` tool (progressive disclosure), `user-invocable: false` and `disable-model-invocation: true` are honoured per caller, resource reads refuse traversal/absolute/missing/binary paths, the active budget refuses a second skill and frees after deactivating, several skills can be active and re-activation is idempotent, a rescan adds new packages and drops vanished ones (also from the menu), the `allowed-tools` guard blocks an undeclared tool while enabled, activation emits `SkillEvent::Activated`, an extension contributes an inline skill that survives a reload, a project skill overrides a user skill of the same name, a harness without skills registers no tool and no section, no marketplace means a precise error, and an install through the marketplace rescans so the skill is usable without a restart |
| `tests/sessions.rs` | through the public API: sessions list newest-activity first with their canonical workspace and derived title, two directories that share a basename stay distinct, a live holder is `in_use` and cannot be resumed, resuming restores the transcript and keeps the original id, the next tool call runs in the resumed workspace and the new turns go back to the same file, a session whose workspace is gone is refused without moving the running one, an unknown id and a harness without a store report precisely, resuming during a run is `AlreadyRunning`, the running session is claimed and released, a recorded model is restored when still offered, the leading system message stays the current one, the previous session is released and the new one claimed, and the prompt-section provider is retargeted at the new workspace; `/clear` starts a new session (empty transcript, zeroed usage, settings kept) while the previous one stays stored with its transcript and title, and is refused with `AlreadyRunning` under a live run; resuming from another directory keeps the session's recorded workspace (a settings restore during the switch must not rewrite it with the starting directory) |
| `tests/instructions.rs` | a composition-supplied prompt section reaches the leading system message and the request once, survives a reload through the transcript, sits beside the tool guidance, and an empty map leaves the prompt alone (the runtime's own `tools` and `workspace` sections aside) |
| `src/policies/gate.rs` | the strictest decision wins whatever the order, an ask without an interface fails closed, an allow carries the sandbox to the tool, an empty gate allows only when the policy is optional, and a required policy refuses a call |
| `src/sessions/workspace.rs` | private `0700` directories, per-session isolation, a concurrent peer never sharing a directory, reuse after a dead owner with its files kept, symlinks refused, unsafe ids refused, and no live peer ever removed |
| `src/config/settings.rs` | a missing `config.toml` is the defaults, a change is persisted and read back, a typo is an error rather than a default, the frontend order is flag then positional then file then the only registered frontend, and an unknown id names what exists |
| `tests/policy_gateway.rs` | through the public API: an allow runs a tool once, a deny never executes and names its rule, an ask runs only after an approval, a session approval reaches the policy as such, a rejection and a dismissal are both refusals with different text, no interface fails closed, the sandbox spec reaches the tool, every call of a parallel batch is evaluated, an unknown tool is reported without consulting the policy, a required-but-missing policy refuses, and a run with no tool call never reaches the policy |
| `tests/extension_host.rs` | failing extension isolation, rollback, duplicate provider, frontend run against the public API, provider without models, shutdown |
| `tests/credentials.rs` | a login runs the provider's flow, stores the result and hands it to the live provider; a rejected credential is not stored; an unknown method and a provider with no methods are refused with a usable message; a failing flow keeps the provider's own error; a stored credential is adopted before the first request and again by a reload; `/logout` forgets it; a missing store, a missing frontend and an empty transcript are each reported rather than guessed at |
| `tests/zero_extensions.rs` | the harness builds, runs, prompts (with a precise error) and shuts down with no extensions at all |

### `own-harness` — composition (48)

| File | What it proves |
|---|---|
| `src/designs.rs` | the `compact` example draws a bare prompt with the caret after the text, a one-row menu that counts what is hidden, and is reachable by name |
| `src/marketplace.rs` | `skills find` output is parsed into results (identifier, install count suffix, installs count, homepage), human lines produce nothing, the repository listing is parsed into name/description, the project install directory follows the CLI layout, a missing CLI is reported as `MissingTool` |
| `src/skills.rs` | the ancestors of the working directory are searched project-first while the user and system roots come last, explicit `--skills-dir` entries win and duplicates are searched once |
| `src/instructions.rs` | the config directory comes from `HARNESS_CONFIG_DIR`/XDG/app name, global then outermost-to-nearest ordering, missing and empty files contribute nothing, one path is read once, a large file is truncated on a character boundary, the section names each file and states the precedence, and the total is bounded |
| `src/credentials.rs` | a written credential round-trips through the file, deleting leaves the file readable and empty, the file is `0600` inside a `0700` directory, a corrupt file reads as empty and can be replaced, and `Debug` never prints a secret |
| `src/interactions.rs` | `/model`, `/mode`, `/login` and `/logout` are registered in that order, every descriptor explains itself, and `/login` names no vendor and no environment variable; `/extensions` joins them when the application has a discovery |

### `command-code-provider-no-official`

| File | What it proves |
|---|---|
| `src/*` unit tests (49) | the extension offers a browser flow and a pasted key (browser first), an unconfigured provider reports `/login` instead of failing, adopting a credential replaces the key and forgets the old catalog (an empty one is ignored), the CLI auth file is read in the shapes it is written in, catalog parsing and routing (Claude-only, chat+messages, gpt responses, responses-only, unknown/no route), free classification requiring input and output zero, model selection matrix including the preferred default and its fallback when it is missing or repriced, capability metadata stays `Unknown` when absent, published metadata and unknown fields preserved, request encoding per protocol, thinking shapes (adaptive vs budget, room for the answer), empty system messages dropped, SSE decoding per protocol, terminal-event requirement |
| `tests/live.rs` | opt-in live test: a no-op unless `CMD_LIVE_TEST=1` and a key are set; loads the real catalog, asserts every model is routable, streams a verified-free model, and reports an exhausted free quota as a skip |
| `tests/provider_integration.rs` | catalog fetch over HTTP, the live shape, rich metadata mapping, the preferred default model winning over an earlier free entry, refresh replacing the catalog and keeping it on failure, cached discovery not re-fetching, chat/responses/messages streams end to end against `wiremock`, auth and Anthropic headers, ZDR header, ZDR 422, 401/403/400 classification, wrong-route and unknown-model refusal, paid-model refusal, a 413-sized body refused before sending, 429 retried then succeeding, 400 not retried, Responses reasoning item not duplicating a function call, `response.incomplete` → Length, a stream without a terminal event becoming an error, cancellation during connect, catalog failure, configuration parsing, provider registration through the extension contract |

### `agent-tui`

| Module | What it proves |
|---|---|
| `format.rs` | thousands separators, "unavailable" is never zero, free vs priced vs unknown cost, context rendering, and the compact forms the footer uses (`12.3k`, `262k`, `free`) with an unreported metric returning nothing, usage line |
| `keys.rs` | editing keys, Enter, Esc/Ctrl+C semantics by run state, Ctrl+Q, Tab, Ctrl+U, Ctrl+E, and arrows that leave the transcript alone (the wheel arrives as arrows in the alternate screen) |
| `app.rs` | input editing and cursor, submit/blank, abort vs quit, scroll clamping, provider names, elapsed tracking, extension failure reporting, notice capping and notice expiry (one line at a time, an error keeping its own clock, a session switch dropping the ages with the notices), and a session switch dropping the history, notices and scroll the old session owned |
| `ui.rs` | footer height stacking and the completion popup spanning the terminal instead of a narrow column; the identity line reads `model · provider · thinking` and drops the effort when it is off; an unknown metric takes no row and no word; counters are compact and share the row with the metrics; a bare prompt rule is captioned across its whole width |
| `layout.rs` | word wrapping (width, hard breaks, unicode, empty paragraphs), padding and wrapping in terminal columns (CJK and emoji stay inside the budget) |
| `design.rs` | `cards` frames what the model is sent and fills the rest (the default), `claude` is marker lines with neutral bodies, dimmed reasoning, nested results, a borderless completion list and no fills; a title overrides a static caption; a card is divided into header, body and footer by two rules, with the input in the header and the details as the last row inside the frame, and a marker line shows both as extra rows; a band pads to the block width and paints every cell while an unfilled marker keeps its natural width; unknown blocks fall back; a block can be restyled like a theme would; names, aliases and the default; every design styles every block the interface asks for; a custom `Design` owns its layout; card rows are exactly the card width at wide and narrow widths, including wide glyphs |
| `palette.rs` | color parsing (hex/name/index) and round-trip, dotted fallback chain, open roles, overrides that accept new roles and reject bad colors without dropping good ones, the default palette defines every role the interface asks for, per-tool roles, override-spec parsing |
| `icons.rs` | pack name parsing and default, every slot has a single-width ASCII fallback |
| `attach.rs` | reference extraction (word start, punctuation, dedup), file and directory collection, binary detection, truncation on a char boundary, caps, prompt composition and its inverse |
| `completion.rs` | directories first, case-insensitive prefix, nested levels, hidden files, ignored directories, bound; a bare slash offers every command with its description, and command prefixes filter with prefix matches first |
| `sessions.rs` | the selector's rows: both tabs exist and Workspace holds only the exact directory, the current and a held session are disabled with their reason, empty states are per tab, it is searchable and cancellable, and a long title is clamped while the directory and message count are shown |
| `command.rs` | `/name arguments` becomes a named invocation (unknown names are reported by the runtime, not here), and `/skill:<name>` keeps the name and arguments apart, with an unusable name reported as a skill error |
| `interaction.rs` | the reusable component without a terminal: a single choice starts on its default and submits it; a sectioned list renders a heading per section with a gap between them and hides a heading whose options are all filtered out, the search matches a heading and narrows to that section, and the scroll offset counts rendered rows; navigation skips disabled rows and stops at the ends; a multi-select toggles with space, submits the set and refuses one below its minimum; required notes block a submit and then travel with the answer, while typing with the list focused edits nothing; a text request edits one value (home/backspace/delete at both ends), refuses an empty required value and enforces the character limit in place; both confirmation outcomes work and a `dangerous` confirmation puts the safe row first; a form moves between fields, submits their values, enforces a required one, and changes a select field with the arrows; escape cancels only when allowed; Ctrl chords stay with the interface; a long list scrolls a ten-row window that follows the highlight; a late request waits behind the open one and a duplicate announcement is presented once; and the renderer marks the highlight, the checks, the descriptions, the disabled reasons and the focused field with its cursor, shows a refused submit in the body, keeps every row exactly the block width, and drops the body before the header and hints on a short screen |
| `lib.rs` | rendered screens via `TestBackend`: idle (identity line, no labels, no zero counters, no `unavailable`), the status on the prompt's edge, the session's name on the same edge (never its id, nothing when unnamed, and the name cut when the terminal is narrow), streaming, error, metrics from the snapshot, prompt vs steer, Esc/Ctrl+C, event refresh, failed extension, rejected command, `/reload` reporting, `/reload` failure, `/help` + `/quit`, unknown command; `@path` attachments in the prompt, directory listings, missing-path recovery, chip rendering, Tab completion (file and directory), Esc closing the list, Ctrl+U, palette roles painted per message/tool/metric (asserted on cell colors), `/reload` keeping the palette, the landing panel listing the registered tools and the active design (and saying so when there are none), the `cards` design framing what the model is sent (a tool call and its result are one card: title, the `$ command` header region, a dividing rule, the output, a second rule and the `done in 4 ms` footer; a failed result keeps its card with `failed in 7 ms`) and painting a full-width band for reasoning, the default design drawing no frames, `/tools` listing and reporting an empty set, a custom design supplied by a test changing the output — proof the interface renders through whatever design it is given, a prompt typed in the window between an abort and `agent_end` reaching the model instead of being queued into a dead run (a refused prompt hands the line back with a notice, so nothing is lost), the claude design keeping the icon-pack glyphs while nesting tool output, the framed prompt box, and the completion list following the design (borderless with a header, or framed); a slash opens the command menu, tab fills it, and enter runs the highlighted command (without tab), while plain text containing a slash opens nothing; installed skills are offered by name (`/skill:pdf-tools`) rather than as a `/skill:<name>` placeholder, a non-invocable skill is not offered, the wheel scrolls the transcript but is dropped while a list is open (so it cannot move the highlight), the popup spans the available width; `↑` recalls what was just sent and `↓` returns to the draft, a resumed transcript is already recallable, an open completion list still owns the arrows, and `/clear` follows the runtime to the new session: transcript emptied, history emptied, the notice drawn, the landing panel back |

## Live smoke (needs credentials)

There is no separate smoke binary: the live test *is* the smoke test, and it is
the only thing in the tree that touches the network.

```bash
CMD_LIVE_TEST=1 cargo test -p command-code-provider-no-official --test live
```

Reads `CMD_API_KEY`/`COMMAND_CODE_API_KEY` from the environment or `.env`,
prefers a model the catalog marks free, and refuses a paid one unless
`CMD_ALLOW_PAID=1` is also set. Prints the selected model, the event count, the
usage and the streamed text. Without `CMD_LIVE_TEST=1` it returns immediately, so
`cargo test --workspace` never spends a request.

Observed run (2026-12-02, free tier):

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

The Messages route was verified the same day with
`CMD_MODEL=deepseek/deepseek-v4.1-flash CMD_ALLOW_PAID=1 … -- --messages`
(`input=38 output=18`, `HARNESS_OK`). Flint's free quota was exhausted, so the
default run reported `RateLimited` with the provider's reset message rather than
a stream. Two further live checks confirmed the error mapping: `CMD_ZDR=1` on
Glyph Cluster returned `ZdrUnavailable` (the provider's 422
`cmd_zdr_no_providers`), an invalid key returned `Auth` (401), and a Claude
Haiku request returned `PermissionDenied` (403 `MODEL_NOT_IN_PLAN`).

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
   `zellij action write-chars` / `write` / `send-keys`, waiting for ` Idle ` on the
   prompt's edge before every scripted prompt (a prompt typed while a run is live becomes a
   steering message, which would make a later row race the queue);
6. asserts on `zellij action dump-screen` output, not on application logs;
7. kills and deletes only its own session, then verifies every pre-existing
   session survived.

### The selector, offline

The full script needs the live model, so a session-only run exists that does not:

```bash
./scripts/e2e-sessions-zellij.sh          # scripted provider, own session, cleaned up
LIVE=1 ./scripts/e2e-sessions-zellij.sh   # same rows against the configured provider
```

It seeds two sessions with the real binary in two directories (`--no-tui
--session-dir … --prompt …`), starts the real interface in a throwaway
`harness-probe-<pid>` session, checks the same two sessions from the shell (`--list-sessions` names
both workspaces, `--resume <prefix>` moves a headless run to the session's own
directory), and drives the selector with real keys: `Ctrl+S`
opens it, `All` lists both workspaces, `→` leaves only the exact directory,
typing narrows the rows, `Enter` resumes the other session in place, a `bash`
call then runs in *that* workspace (asserted by the file it writes and by the
absence of the file in the previous directory), no duplicate session is created,
the id stays the same, `Esc` closes, `Ctrl+Q` restores the terminal. The provider
is `scripts/mock-provider.py`, which answers text, can emit one `bash` tool call
on request (`RUN-BASH: …`) and scripts compaction summaries — the selector, the
store and the runtime are the real ones. All 16 rows pass.

Command rows: `/help` must list the runtime's commands (`/context` included), and
`/context` must leave a markdown file whose `## Tools` section exists. The abort
row waits only 0.3 s before `Ctrl+C`: a free model can finish a forty-line answer
faster than a second, and aborting during connect is supported anyway.

The reload rows retry `/reload` until the app reports success: a run can be
between turns with the status line reading `Idle`, so the script trusts the
app's own answer (a growing notice count) instead of the status text.

`--design cards` and `/tools` are covered by render tests (`agent-tui`) and by a
manual live probe on a real terminal: the framed transcript, "Yes, I have a bash
tool available for running shell commands", `/tools` → `1 tool: bash (Bash)`, a
working tool call, `--design bogus` refused at startup, and the same tool
knowledge after `/reload`.

Instruction rows: `--list-instructions` names the config directory and the
project file, and a prompt asking for the verification gate is answered from
`AGENTS.md` (`./scripts/check.sh`) — proof the instructions reached the model.

Skill rows: the script writes its own package (`e2e-probe`, with a reference
file) into a config directory it owns and points the binary at it with
`HARNESS_CONFIG_DIR` — a skill is data a user installs, so none ships in the tree.
`--list-skills` discovers it and prints its root and resource summary;
`/skill:e2e-probe ping-1234` activates it and the model answers
`SKILL-E2E:PING-1234` (the skill asks for the uppercased marker, so the answer
cannot be a copy of the prompt); `/skills` then lists it as active; and a prompt
that asks the model to *use its skill tool* makes it load the same package and
answer `SKILL-E2E:TOOL-42`, which exercises model-driven invocation and the tool
result path. Marketplace rows stay out of the automated run — they need network
and `npx`, which would make the gate flaky — and are verified manually with the
real CLI (see `docs/report.md`).

Guardrails rows drive the policy from the interface without executing anything
dangerous: `/guardrails` reports the active mode and the sandbox status,
`/guardrails explain rm -rf /` shows `delete.critical`, `explain cat .env` shows
the sensitive refusal while `explain cat Cargo.toml` shows an allow,
`explain echo x > /tmp/…` shows the ask without prompting,
`/guardrails mode plan` switches the mode and `explain touch new-file.txt` then
refuses the workspace write, and `/guardrails mode auto` restores it.

Interaction rows drive the shared component through the real interface: `/model`
opens a single choice over the live catalog with the current model preselected and
the answer reported as `model set to …`, and a second `/model` reaches the request's
notes field with `Tab`, types into it and shows the note in the notice — the real
consumer's answer path, end to end. A third `/model` types a query that matches
nothing (`nothing matches`), then two escapes clear it and dismiss the request, so
the catalog search is exercised without changing the session's model. The picker's other shapes (multi-select, text,
form, confirmation, a mandatory request) have no shipped consumer to drive them
from, so they are covered where they belong: the component tests render each one
through `TestBackend` and the core tests resolve each one through the contract.
The policy `ask` (`tests/guardrails_end_to_end.rs`) uses the same path with a real
decision.

New rows beyond the brief cover this build's additions: path completion, clearing
the line, file attachment, the prompt line keeping its `@reference`, the landing
panel that fills the empty screen, the registered tool being listed, a real tool
call whose proof is the file the shell wrote (a hallucinated answer cannot create
it) with the arithmetic result rendered on screen, extension reload and a second
reload (the lifecycle is idempotent), and a second command after the reload that
proves the recomposed tool set still runs. The rows
it reports also include the ones in the brief (provider and TUI initialization,
free-model verification, provider/model display, prompt submission, streaming,
conversation rendering, token accounting, context metrics, the free price and
unknown metrics being left out, abort, post-abort recovery, terminal rendering, clean shutdown and
session isolation) plus the ones it needs for this build: **extension reload**,
**reload keeps provider and model**, **second reload**, **tool registered**,
**tool call rendered**, **tool executed**, **tool result in transcript**,
**tool survives reload**, **reloaded tool result rendered**, **command menu**,
**command completion**, **command runs from the menu**, **skills listed**, **interaction opened**, **selection defaults**, **single selection answered**, **disabled options**, **preselected default answered**, **multi selection opened**, **multi selection toggles**, **notes submitted**, **confirmation opened**, **confirmation details**, **mandatory prompt held**, **confirmation answered**, **text input opened**, **text input answered**, **form opened**, **form answered**, **permission request opened**, **permission request answered**, **skills listed**,
**skill resources indexed**, **skill activation**, **skill listed after
activation**, **skill tool invocation**, **guardrails policy shown**,
**guardrails sandbox reported**, **denied command explained**, **sensitive file
explained**, **allowed command explained**, **approval decision explained**,
**mode switch**, **plan mode refuses writes**, **mode restored**,
**clear starts a new session**, **clear empties the transcript** and **clear keeps
the previous session**. `docs/report.md` records the result
of an actual run.

### Manual fallback

If automated driving is unavailable, do exactly the same steps by hand:

```bash
zellij --session harness-manual
# in the pane:
cd <repo> && ./target/debug/own-harness --log-file /tmp/harness.log
```

Then, watching the real screen:

1. confirm the identity line (`<model> · Command Code`), the mode row, and
   ` Idle ` captioned on the prompt's top edge beside the session's name;
2. type `Reply with exactly: HARNESS_OK`, press Enter;
3. watch the text arrive incrementally and the edge read `Streaming · <age>s`,
   then `Idle` again;
4. read the counters: `↑ …`, `↓ …`, `total …`, `ctx … / … (` — compact, with no
   `unavailable` placeholders;
5. type `@Cargo.t` and press `Tab`; confirm the line completes to `@Cargo.toml`,
   then press `Ctrl+U` to clear it;
6. type `/reload`, press Enter; confirm a `· reloaded …` line appears and the
   footer is unchanged;
7. type `Count from 1 to 40, one number per line.`, press Enter, press `Esc`
   while streaming, confirm `error  Operation aborted` and `Error` on the edge;
8. type `Reply with exactly: HARNESS_OK` again, confirm the agent still answers;
9. press `Ctrl+Q`; confirm the shell prompt returns and accepts `echo ok`;
10. `zellij kill-session harness-manual` and `zellij delete-session harness-manual`.

Record which of those you actually performed; do not claim the automated run if
you did the manual one.
