# Architecture

## Crates and the dependency rule

The workspace has exactly two primary crates. Everything else is an extension or
the composition binary.

| Crate | Role | May depend on |
|---|---|---|
| `harness-core` | The engine and the contract. `api/` is the vocabulary (messages, content, events, provider/tool/command/policy/hook/extension traits, models, usage, catalog, auth, interactions, skills, sessions, compaction, settings). `runtime/` is the loop, the `Harness` facade and `AgentHandle`, state, queues, the interaction hub, context dump and compaction. `providers/` is the registry, the per-provider catalog cache, credential adoption, the HTTP/SSE transport, the reusable Chat Completions, Responses and Anthropic Messages adapters (plus their usage shapes and `wire::drive`), and `generic/` — the engine-owned `GenericProvider` that executes a declarative profile (endpoints, auth, catalog parser, cost and selection policies). `tools/`, `policies/`, `hooks/`, `events/`, `skills/`, `storage/` are the gateway, hooks, event bus, skill runtime and filesystem primitives. `sessions/` is the store, the naming tool and the private scratch workspace. `commands/` are the built-ins. `config/` is `HarnessConfig`, `SettingsStore` and frontend resolution. `extensions/` is the in-process host, package discovery, trust/build cache, process wire and reload. Speaks HTTP; names no extension and no UI. | tokio, futures, reqwest, eventsource-stream, serde, serde_json, toml, sha2, uuid, tracing, thiserror |
| `harness-sdk` | The extension development kit. Re-exports the contract and curates the extension-facing modules: `provider` (the trait, its vocabulary, the engine's `generic` execution pipeline and its `protocols`/`transport` re-exports), `tool`, `command`, `policy`, `hook`, `config`, `context`, `logging` and `extension` (the trait, manifest, lifecycle states and the process `serve`). Runtime state, the loop and the host stay unreachable. | `harness-core`, tokio, serde, serde_json, tracing, tracing-subscriber |
| `command-code-provider-no-official` | A provider extension: vendor facts only — the catalog parser, model → route selection, endpoints, ZDR, the body limit, the free-model cost rule, the external CLI login and the gateway refusal status. It builds a `ProviderProfile`; the engine's `GenericProvider` owns HTTP, SSE, credentials, encoding, decoding and the catalog lifecycle. | `harness-sdk`, serde, serde_json, tokio, tokio-util, tracing |
| `guardrails` | The security extension: a mandatory tool-call policy, Markdown modes, allow/ask/deny rules, a Bash analyzer, a sensitive floor, output redaction, the `bash` tool it governs (one shell command per call, bounded output, timeout and abort handling) and the Landlock launcher. | `harness-sdk`, brush-parser, landlock (Linux), tokio (process), serde_json, async-trait, tracing |
| `agent-tui` | A frontend extension: ratatui rendering, crossterm input, status/metrics panel, designs (`design.rs`) and text layout (`layout.rs`). | `harness-sdk`, ratatui, crossterm, futures, tokio, tokio-util, async-trait, tracing |
| `own-harness` | Composition layer: wires the engine and the extensions together, discovers packages, and opens the chosen frontend. | `harness-core`, `harness-sdk`, the extensions, clap, anyhow, dotenvy, tracing-subscriber |

The dependency direction is one way:

```text
harness-sdk  →  harness-core
extensions   →  harness-sdk
own-harness  →  harness-core + harness-sdk + the extensions
```

`harness-core` depends on no extension and on no SDK, and never names one: the
only abstraction it knows is `dyn Provider`. It may speak HTTP, because provider
transport and the protocol adapters are its responsibility; it may not depend on
a terminal library. `harness-sdk` is a facade over the engine, so the reverse
edge would be a cycle. Extensions import only `harness_sdk::…` and never name
`harness-core` in a source file or a manifest. That rule is enforced mechanically
by `scripts/check.sh`:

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

**Where the extension system lives.** The engine owns it. `extensions/host.rs`
runs the in-process lifecycle and the `Registrar`; `extensions/protocol/` is the
JSON-lines wire (frames, `serve`, and the host-side `ProcessExtension`);
`extensions/loading/` validates manifests, fingerprints sources (including the
toolchain), stores trust and builds into the user cache; `extensions/discovery/`
reads the two roots; `extensions/lifecycle/` turns packages into ordinary
providers and reloads them. The process host produces `Arc<dyn Provider>`, and
the runtime registers it exactly like a linked-in one. Nothing in `crates/` names
Command Code, Guardrails or a TUI — the protocol and the host speak about
capabilities. The composition layer registers one `ProviderHost`; on every
`initialize` it re-reads both roots, prepares and starts each provider package,
and registers the providers. That is why `/reload` means the same thing for a
package as for a linked-in extension, and why a second provider package needs no
code change. A checkout with no package installed gets the bundled provider
through the same host, so the linked-in path stays a fallback rather than a
second architecture.

`harness-sdk` is what an extension author sees: the contract at the crate root,
and the engine's generic provider pipeline, protocol adapters and transport
re-exported under `harness_sdk::provider`. The SDK is a curated facade, not a second copy — a
message an extension builds is the type the loop stores.

### Where protocol code lives

Three layers, and each one has a rule:

| Layer | Holds | Must not |
|---|---|---|
| `harness-core/src/api` | pure transformations over the contract types: block assembly (`PartialResponse`), argument salvage, the system-section merge rule, one wording for an unterminated stream | gain I/O, `reqwest`, an extension, or a vendor fact |
| `harness-core/src/providers` (`transport/`, `protocols/`) | the transport and the wire *shapes*: SSE, retry, error classification, usage mapping, JSON field reads, reasoning effort, the three protocol adapters, and the stream driver (`wire::drive` plus the `Format` trait) | gain an extension, a UI, or any vendor fact |
| `harness-core/src/providers/generic` | the execution pipeline a standard provider declares into: HTTP request, credential injection, catalog fetch, protocol selection, body limit, cost check, cancellation and the synchronous selection snapshot | gain a vendor fact or replace the engine's cache |
| the provider extension | a `ProviderProfile`: identity, endpoints, auth requirements, catalog parser, cost and selection policy, vendor headers, a vendor classifier, its preferred default model | own HTTP, SSE, a credential store, a protocol encoder, a catalog lifecycle or a second selection system |

Vendor policy never moves down. A provider that owns one status passes its own
classifier into `open_sse_with`, and one that needs its own wording for a 413
spells it out in its own crate; the shared table keeps the generic mapping and the
retry decision, so a vendor rule cannot make the transport retry what it must not.
A second provider on an existing protocol declares a `ProviderProfile` — the
same transport, error table, usage mapping, adapter and catalog lifecycle run in
the engine — and writes only its vendor facts. A provider with a genuinely
different wire implements `Provider` directly; that is the explicit escape
hatch, not the expected path.

The stream frame is shared. Every protocol decoder implements
`harness_core::providers::protocols::wire::Format` (re-exported as
`harness_sdk::provider::protocols::wire::Format`): `frame` says what one wire
event means and `close` appends the tool calls still in progress. `wire::drive`
owns the rest — opening the response, the event queue, the end marker,
[`NOT_TERMINATED`] and the terminal event — so a third protocol writes its
vocabulary and nothing else. What stays in each adapter is the protocol's own: its
request body and its event shapes.

`crates/harness-core/tests/protocol_equivalence.rs` holds one logical response
expressed in all three wire shapes and asserts they decode identically. That test
is what keeps the shared driver honest: a protocol that drifts fails it
immediately.

`ProviderError::Refused` carries a vendor policy refusal (zero-data-retention
routing with no capable upstream, a region restriction, a content policy) as the
vendor's own code plus the provider's wording. The contract says what happened;
the provider says why.

### Why the contract lives in the engine

The extension contract is part of the engine's vocabulary: the loop, the provider
transport, the protocol adapters and the extension host all speak it. Keeping it
in `harness-core/src/api` means one set of types with no crate boundary that
exists only to describe ownership. `harness-sdk` is the curated public face, not
a second copy: it re-exports the contract and adds the services an extension
needs. The rules that matter — "extensions depend on the SDK, never on the
engine" and "the engine never depends on the SDK or an extension" — are enforced
by the tree assertions above.

The same reasoning folded the former wire and package crates into the engine:
both describe how the engine hosts an extension, and both were used by nothing
else. A new crate now needs a boundary that carries its own dependency rule; a
new module does not.

## Runtime structure

```text
Harness (runtime/harness.rs)
├── AgentHandle                      implements FrontendApi; the only mutable surface
└── Arc<Inner>
    ├── Agent                        loop + state + queues + cancellation (runtime/loop.rs)
    │   ├── Mutex<AgentState>        transcript (Arc<Vec<Message>>), usage, pending tools
    │   ├── Arc<EventBus>            journal + ordered dispatch (events/bus.rs)
    │   ├── Arc<ProviderRegistry>    providers, their catalogs, model resolution (providers/registry.rs)
    │   ├── Mutex<PendingQueue>      steering, follow-up (runtime/queue.rs)
    │   ├── Arc<SessionWorkspace>    the session in force (sessions/workspace.rs)
    │   └── watch::Sender<bool>      idleness signal for wait_for_idle
    ├── Mutex<HashMap<id, workspace>> every session's scratch dir, kept for the process lifetime
    └── Arc<ExtensionHost>           lifecycle + Registrar (the capability sink, extensions/host.rs)
```

Data flow of one run:

```text
FrontendApi::prompt(text)
  └─ Agent::start_prompt      sets is_streaming, spawns the run task, returns RunId
       └─ run_messages        emits agent_start, turn_start, prompt messages
            └─ run_loop       Pi's inner/outer loop
                 ├─ stream_assistant_response
                 │    ├─ ProviderRegistry::stream → dyn Provider (extension)
                 │    ├─ provider events → AgentEvent::message_* → EventBus
                 │    └─ final AssistantMessage appended to the transcript
                 ├─ execute_tool_calls (sequential / parallel)
                 │    ├─ prepare(): argument validation
                 │    │    ├─ before_tool_call hook      (may block)
                 │    │    └─ PolicyGate::check          ← mandatory for every call
                 │    │         deny → error result, execution skipped
                 │    │         ask  → interaction prompt; anything but an
                 │    │                approval is a refusal
                 │    │         allow → run, with ctx.sandbox if the policy set one
                 │    └─ tool_execution_* events + tool result messages
                 ├─ finish_turn hook → turn_end
                 └─ steering / follow-up polling
            └─ agent_end
       └─ finish_run         is_streaming=false, idle notification
```

`AgentEvent` delivery is: reduce into `AgentState` first, then publish. A
subscriber that takes a snapshot on `message_end` therefore already sees the
message in the transcript.

## The tool-call gateway

Tools execute on one path, and that path consults a policy set before anything
runs:

```text
crates/harness-core/src/api/policy.rs         ToolPolicy, PolicyDecision, ExecutionContext, SandboxSpec
crates/harness-core/src/policies/gate.rs      PolicyGate (merge + ask flow)
crates/harness-core/src/sessions/workspace.rs SessionWorkspace (private scratch directory + lock)
crates/harness-core/src/tools/execution.rs    the one execution path (`execute_tool_calls`)
```

* A policy is an extension capability (`register_policy`), not a hook: hooks are
  optional composition wiring, a policy is contributed by an extension and the
  gateway is part of the executor.
* Every registered policy evaluates every call; the decisions merge by rank
  (`deny > ask > allow`), so one policy can never widen another one.
* `ask` is presented through the interaction contract. A rejection, a dismissal,
  a timeout, an abort or a frontend that cannot ask are all refusals, and the
  result says which: "the user rejected it" is not the same message as "no answer
  was given".
* The engine owns the session's temporary workspace (`SessionWorkspace`): a `0700`
  directory per session with an ownership lock, a peer directory for a concurrent
  session with the same id, and cleanup that never touches a live peer. Policies
  receive it as `ExecutionContext` and never inspect another session.

### Session isolation

A session is not just a transcript. Each id has its own scratch directory under
`/tmp/own-harness-<uid>/`, and the runtime keeps a per-process map from id to
workspace so switching back to a session reuses the directory it had. Creating a
new session or resuming one **installs** that workspace into the execution
context and **rebuilds the policy gateway**, so a tool call, a compaction read or
a temporary file from one session is never visible to another. Resuming also
retargets the prompt-section provider at the session's own working directory, so
`AGENTS.md` discovery follows the session. The directory is removed when the
runtime drops it; a concurrent live process with the same id gets a distinct
`~<pid>-<nonce>` directory instead of sharing one.

## Interactions: asking the user without knowing the interface

A component that needs input describes it; the runtime routes it to whichever
frontend can render it and validates the answer. Nothing in that path is
terminal-specific.

```text
crates/harness-core/src/api/interaction.rs      InteractionRequest/Answer/Outcome, InteractionHost
crates/harness-core/src/runtime/interaction.rs  InteractionHub: ids, pending, routing, validation, cancellation
```

* **Contract in `api/`.** `InteractionRequest` (title, description, an
  `InteractionBody` — `SelectOne`, `SelectMany`, `Confirm`, `Text`, `Form` —,
  severity, `allow_cancel`, `timeout_ms`) and `InteractionAnswer` are typed and
  serializable. Options have stable ids; answers carry ids, never labels.
* **Asking is a trait.** `InteractionHost` has `request_interaction`,
  `respond_interaction`, `cancel_interaction` and `pending_interactions`;
  `FrontendApi` extends it, so a frontend has both halves while a tool, a policy
  hook or a command gets an `Arc<dyn InteractionHost>` and can only ask.
* **The hub owns the lifecycle.** One process-unique id per request, a channel per
  request (they resolve independently and out of order), and only the runtime
  validates: `validate()` refuses a malformed request before any frontend sees it,
  `validate_answer()` decides whether an answer fits.
* **Capabilities, not guessing.** A frontend declares the kinds it can present in
  `FrontendManifest::interactions`. A request whose kind nobody declared fails at
  once (`Unsupported`/`NoFrontend`) instead of waiting for an answer that cannot
  come.
* **No answer is never an approval.** Dismissal, timeout, run abort, reload and
  shutdown resolve as `Cancelled(reason)`. The guardrails `ask` treats every
  non-answer as a refusal.
* **Delivery is the ordinary event bus.** `HarnessEvent::Interaction` carries
  `Requested` and `Resolved`, so it is ordered and replayed like every other
  event; `pending_interactions()` covers a frontend that starts late.
* **The requester does not block the interface.** A command that asks runs on its
  own task; the TUI's render loop is what presents and answers the request.

The TUI side is one component (`extensions/agent-tui/src/interaction.rs`): a queue
(one open, the rest in core order), a pure key state machine, and one renderer
that draws a full-width block in the prompt area (rule, header, body, key hints)
instead of a floating dialog. Frontend-local pickers reuse it through
`Queue::open_local`. `docs/interactions.md` is the reference.

## Public state and commands

`AgentSnapshot` is the complete observable state, produced by the runtime and
immutable for callers. Cloning it is cheap: the transcript is `Arc<Vec<Message>>`
and is only copied when it changes (`Arc::make_mut`), so a frontend can refresh
it on every event.

`FrontendApi` is the only surface a frontend gets:

```text
snapshot()            subscribe()            subscribe_with_replay()
prompt()              continue_run()         abort()             wait_for_idle()
steer()               follow_up()            clear_steering_queue()
clear_follow_up_queue()  clear_all_queues()  set_steering_mode()  set_follow_up_mode()
set_model()           models()               providers()          set_thinking_level()
model_catalog()       refresh_model_catalog()
credits()             extension_states()
request_interaction() respond_interaction()  cancel_interaction() pending_interactions()
sessions()            resume_session()        new_session()        session_id()
reload_extensions()   modes()                 active_mode()        set_mode()
```

There is deliberately no accessor for runtime internals, no way to mutate the
transcript, and no handle to tasks or queues.

## Commands

Native commands are registered through the same `Command` contract an extension
uses. The built-ins are `/compact`, `/settings`, `/session`, `/reload`, `/tools`,
`/skills`, `/context`, `/clear` (alias `new`), `/rename` and `/quit` (aliases
`q`, `exit`). `/session` carries the aliases `resume`, `sessions` and `switch` and
the subcommands `list`, `new`, `info`, `rename` and `resume`. An alias is a second
name on one `CommandDescriptor`, mapped by `index_commands` to the same
implementation — never a second command object. `/clear` calls `new_session()`;
`/session` with no argument describes the current session, `/session list` lists
the store, `/session <id>` calls `resume_session()` and `/resume` with no
argument opens the picker. The TUI's `Ctrl+S` is a keybinding for its own picker,
not another command registration.

## Configuration and settings

`HarnessConfig` is the composition layer's input; the persisted file is
`<config dir>/config.toml`. `config::SettingsStore` loads, validates and writes it
atomically, and `config::resolve_frontend` applies the frontend choice in a fixed
order (flag, positional, file, the only registered frontend). `/settings` is the
runtime command over the same store; a missing file means defaults, while a
malformed one is an error instead of a silent fallback. The composition binary
uses these types directly, so it and the runtime cannot disagree about where a
setting lives.

## Events: ordering, concurrency, backpressure, cleanup

* **One total order.** Emission is serialised by an async lock; sequence numbers
  are assigned under the state lock. A run always emits `agent_start` before any
  `turn_start`, `message_start` before `message_update`/`message_end` for the
  same message, and `agent_end` last.
* **Awaited dispatch.** Subscribers are served in registration order and the
  emitter awaits each send, exactly like Pi's awaited listeners. A frontend can
  never observe an event out of order.
* **Backpressure that never drops.** Each subscriber has a bounded channel
  (default 256). A slow subscriber slows the run instead of losing lifecycle
  events. `subscribers.rs` proves this with a capacity of one.
* **Replay.** The bus keeps a bounded journal (default 4096) with sequence
  numbers. `subscribe_with_replay()` writes the journal into the new channel
  before registering the subscriber, so a frontend started after extension
  initialization still sees `Discovered … Active`.
* **Cleanup.** Dropping a `Subscription` removes the subscriber on the next
  emit; a send to a dropped receiver is detected and cleaned up the same way.

## Extension lifecycle

```text
Discovered → Loading → Initializing → Registered → Active → ShuttingDown → Unloaded
                 └────────────────────────────────→ Failed (isolated, rolled back)
```

* Initialization runs in registration order, one extension at a time, so a
  single "current extension" slot attributes every registration.
* A failing extension is marked `Failed` with its error, its registered
  capabilities are rolled back, and the remaining extensions still initialize.
  The harness keeps running.
* A duplicate extension id is rejected **before** initialization; a duplicate
  provider or frontend id fails registration and therefore that extension.
* Shutdown runs in reverse order; failures there are recorded as `Failed`.
* Lifecycle events are published on the same bus, so a frontend can show why a
  provider is missing.

### Reloading extensions

`Harness::reload_extensions()` (exposed to frontends as
`FrontendApi::reload_extensions()`, bound to `/reload` in the TUI) re-runs the
whole lifecycle:

```text
active → ShuttingDown → Unloaded        (reverse order, as on shutdown)
       → release capabilities           (providers, frontends)
       → Discovered → Loading → Initializing → Registered → Active
       → re-resolve the model           (same id if the fresh catalog has it,
                                         otherwise the provider's own default)
```

Releasing capabilities before re-initializing is what keeps re-registration from
tripping over its own provider and frontend ids. Reloading is refused while a run
is active (`HarnessError::AlreadyRunning`), so a provider is never swapped under a
request in flight. The transcript is kept: this reloads extensions, it does not
reset the conversation.

It is a lifecycle reload, not a code reload: extensions are compiled crates, so
`initialize` runs again with whatever the new build and environment provide
(fresh catalog, changed `CMD_*`, rebuilt registration), but the loaded code itself
cannot change at runtime. `initialize` and `shutdown` must therefore be
idempotent — see `docs/extensions.md`.

`ReloadReport` carries the resulting `ExtensionState`s, the fresh catalog, the
selected model and the duration, so a frontend can report what happened without
re-deriving anything.

The registry stores `Capability` values: providers, frontends and tools today.
Adding a category later (storage, context providers, middleware, observability)
means adding a variant and a slot; the agent loop does not change.
`CapabilityKind` already names those categories and `register_capability` rejects
the unimplemented ones with a precise error.

Tools are composed from both sources at build and after every reload: the
composition layer's own list first, then whatever the live extensions registered,
deduplicated by name. A tool's identity is its name — the loop looks tools up by
the name the model called and never learns which extension supplied it.

### Instructions and the config directory

The `AGENTS.md` scan belongs to the composition layer
(`app/own-harness/src/instructions.rs`); the engine takes the result as data. It
discovers the files (global first from the harness config directory
`~/.config/own-harness`, then the working directory's ancestors, outermost to
nearest), caps each at 32 KiB and the total at 96 KiB, and hands the result to
the runtime as a named prompt section through `HarnessConfig::prompt_sections`.
`AgentState::set_prompt_section` writes it onto the leading system message, where
it sits beside the runtime's own `tools` section; a later system message can
replace a section by name, which is how the tool guidance stays current. Because
the instructions are part of the transcript, a `/reload` keeps them (the files are
read at startup; edit and restart to change them).

### Skills

Skills are a runtime subsystem, not a frontend feature and not an extension. The
contract lives in `harness-core/src/api/skills.rs` (names, metadata, descriptors,
argument rendering, errors, events, the marketplace trait), and
`harness-core::skills` owns the filesystem and the state:

| Module | Responsibility |
| --- | --- |
| `frontmatter` | a YAML subset reader for `SKILL.md` (scalars, lists, one level of maps, block scalars); no YAML dependency |
| `discovery` | scans roots and providers, indexes metadata and resource names, resolves name clashes by source rank then root order |
| `registry` | the index, activation state, budgets, resource resolution, the menu section, events |
| `tool` | the `skill` tool (`list`, `load`, `read`) the model calls |
| `guard` | optional `allowed-tools` narrowing, chained with a composition hook |

Ordering inside `HarnessBuilder::build` matters and is fixed:

```text
extensions.start()        → skill providers are registered
SkillRuntime::discover()  → index built from config roots + providers
tools = base + ext + skill tool (only when skills exist)
state = AgentState::new(…); sections = instructions, tools, skills
Agent::new(…); agent.set_skill_runtime(runtime)
```

Loading is progressive by construction: discovery never opens a `SKILL.md` body,
`activate` reads and renders it, `read_resource` opens one file at a time, and the
prompt only ever carries the menu (`skills` section) plus whatever the user or
the model actually activated. Instructions reach the model as data on the
transcript — a tool result for the model's own `load`, a prompt for `/skill:` —
so nothing is injected twice and the transcript stays the only source of truth
for what the model was told.

Discovery is re-run by `reload_extensions` (providers may change) and by the
`rescan_skills` command (a marketplace install). Both keep activations of skills
that still exist and drop the rest, and both refresh the `skills` section, so a
vanished skill also disappears from the model's menu.

The marketplace is a seam, not an implementation: `SkillMarketplace` lives in the
API, `HarnessConfig::marketplace` carries it, and the frontend drives it through
`FrontendApi` (`search_skills`, `install_skill`, `update_skill`, `remove_skill`,
`skill_info`). The skills.sh CLI is used from `app/own-harness/src/marketplace.rs`,
which keeps the CLI process and its output format out of the runtime and the TUI.
Install and remove re-scan the skill roots, so an installation is usable without
a restart.


The frontend layer is split from presentation on purpose. `agent-tui` owns state,
input, palette and text layout; it asks a `design::Design` (a trait) to turn one
block into lines, passing a `BlockView` (kind, text, glyph, style, width, palette,
icons, indent). The design also owns the chrome around the prompt and the
completion list (`Surfaces`: framed or not), so the interface code contains no
design decisions. Nothing in `ui.rs` knows which design it got — `claude` (icons,
neutral bodies, dimmed reasoning, nested tool output, boxed prompt, borderless
completion list) and `cards` (rounded frames everywhere) are two implementations
of the same contract, and a third can override `render` entirely. `SpecDesign` is
the data-driven built-in (open block name → frame, caption, indent, body role),
which is what a theme file would build and tune. The icon pack stays the
interface's input: a design chooses the shape, the pack chooses the glyph.

## Design decisions

1. **The engine owns the execution pipeline; the provider owns its vendor
   facts.** A standard provider declares a `ProviderProfile` — endpoints,
   authentication, a catalog parser and cost/selection policies — and the
   engine's `GenericProvider` performs the HTTP request, credential injection,
   catalog fetch, protocol encoding and decoding, SSE streaming, retry,
   cancellation and error classification. Vendor policy never moves down: a
   profile carries its own classifier (the Command Code ZDR status) instead of
   the engine learning a gateway's status. A nonstandard wire implements
   `Provider` directly.
2. **Partial messages are shared, not recomputed.** Provider events carry
   `Arc<AssistantMessage>` snapshots, mirroring Pi's `partial` field. Forwarding a
   delta costs one refcount bump, and the engine never accumulates protocol
   details beyond the shared adapters.
3. **Model policy is declared, applied by the engine.** A profile names its
   preferred model and whether only a verified-free model may be chosen
   automatically; the registry applies that `ModelSelection` to the default and
   to its first-model fallback. The same selection crosses the process wire, so
   a packaged provider cannot be selected more loosely than a linked one.
4. **Prompt returns a `RunId`, not the final message.** A frontend's event loop
   must stay responsive while a run streams, so the run executes in its own task
   and completion is observed through `agent_end` / `wait_for_idle()`.
5. **Unavailable is not zero.** `cache_write`, `reasoning`, `cost` and credits are
   optional values end to end, so a provider that publishes no pricing can never
   be displayed as free or as `$0`.
6. **The model catalog is engine state, not provider state.** Providers publish
   `ModelInfo` descriptors; the registry caches them per provider with a
   timestamp, freshness and last error. `FrontendApi::model_catalog()` is a
   synchronous snapshot any interface renders, and `refresh_model_catalog()`
   asks one or all providers for a live catalog while keeping the previous one
   when the refresh fails. Capabilities are tri-state: absent metadata is
   `Unknown`, never `Supported`.
7. **Transcript is the source of truth for the prompt and tools.** The leading
   system message carries the prompt and the tool declarations; a changed tool
   loadout is announced in a system message before the next request, as Pi does.
   The loadout is also described to the model in a named prompt section (`tools`):
   models that ignore a wire-level `tools` array still learn what they can call.
   A later system message replaces a section by name (and an empty value removes
   it), so a reload updates the guidance instead of stacking a second copy; the
   provider encoders merge sections across the transcript before sending, and the
   frontend-facing `system_prompt` stays the user's text.
8. **Hooks are optional trait objects.** `prepare_request`, `prepare_next_turn`,
   `finish_turn`, `before_tool_call`, `after_tool_call` are implemented, because
   they are part of Pi's loop control flow. `convert_to_llm` is not applicable
   (our transcript is always LLM-shaped); context compaction, which Pi leaves to
   a hook, is a runtime capability here (`runtime/compaction.rs`,
   `sessions/store.rs`), because it has to run at the request boundary and commit
   a checkpoint atomically rather than as a caller's convenience.
