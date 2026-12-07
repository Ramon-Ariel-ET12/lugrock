# Architecture

## Crates and the dependency rule

| Crate | Role | May depend on |
|---|---|---|
| `harness-api` | The public contract: state, events, messages, usage, model metadata, the provider trait, the extension/frontend traits and the frontend-facing command surface. Also the pure pieces every provider shares (`PartialResponse`, `parse_tool_arguments`, `merged_sections`). No I/O, no runtime, no tasks. | tokio (channels only), tokio-util, futures-core, serde, serde_json, thiserror, async-trait |
| `provider-protocols` | The shared protocol layer a provider reuses: SSE decoding, retry/backoff/`Retry-After`, HTTP status → `ProviderError`, the three wire usage shapes, null-tolerant JSON reads, advertised reasoning effort, and the stream driver `wire::drive` every decoder plugs into. A library, not a registry. | `harness-api`, reqwest, eventsource-stream, futures, serde, serde_json, tokio, tokio-util |
| `harness-core` | The runtime: agent loop, state reduction, event bus, tool execution, queues, cancellation, provider registry, extension host, persisted sessions (store, listing, resume). | `harness-api`, tokio, futures, tracing, uuid, serde_json |
| `harness-extension-protocol` | The wire between the runtime and an extension process: the frames (hello/welcome/register/ready/call/event/reply/error/cancel/shutdown), the request and reply vocabulary, the provider state the runtime reads synchronously, and the `serve` helpers an extension binary calls. One JSON object per line; no Rust layout or ABI crosses it. | `harness-api`, tokio, serde, serde_json, futures-util, tokio-util, thiserror |
| `harness-extensions` | Extension packages: `manifest.toml` validation, discovery in two independent roots (the package's `/usr/lib/own-harness/extensions` and the user's config directory) with user-over-system precedence, a content fingerprint that includes the toolchain, the build cache under `<cache home>/own-harness/extensions`, the trust store, the process host that turns a package into an ordinary `Provider`, and the `ProviderHost` extension that discovers, starts and re-starts them on reload. | `harness-api`, `harness-extension-protocol`, tokio, serde, toml, sha2, tokio-util, thiserror |
| `command-code-provider-no-official` | A provider extension: catalog discovery, model → route selection, the three wire formats' encoders and decoders, ZDR, the body limit, free-model cost safety and its preferred default model. | `harness-api`, `provider-protocols`, reqwest, serde, serde_json, futures, tokio, tokio-util, tracing |
| `guardrails` | The security extension: a mandatory tool-call policy, Markdown modes, allow/ask/deny rules, a Bash analyzer, a sensitive floor, output redaction, the `bash` tool it governs (one shell command per call, bounded output, timeout and abort handling) and the Landlock launcher. | `harness-api`, brush-parser, landlock (Linux), tokio (process), serde_json, async-trait, tracing |
| `agent-tui` | A frontend extension: ratatui rendering, crossterm input, status/metrics panel, designs (`design.rs`) and text layout (`layout.rs`). | `harness-api`, ratatui, crossterm, futures, tokio, tokio-util, async-trait, tracing |
| `own-harness` | Composition layer: wires the harness and the extensions together, discovers packages, and opens the chosen frontend. | everything above, plus clap, anyhow, dotenvy, sha2-adjacent parsing, tracing-subscriber |

`harness-core` depends on no provider, no UI library and no extension. It also
never names one: the only abstraction it knows is `dyn Provider`. That rule is
enforced mechanically by `scripts/check.sh`:

```text
harness-core                        no reqwest eventsource-stream ratatui crossterm
                                    provider-protocols command-code-provider-no-official
                                    agent-tui guardrails
harness-api                         no harness-core reqwest ratatui crossterm
                                    provider-protocols
provider-protocols                  no harness-core ratatui crossterm
                                    command-code-provider-no-official agent-tui guardrails
harness-extension-protocol          no harness-core ratatui crossterm reqwest
                                    command-code-provider-no-official agent-tui guardrails
harness-extensions                  no harness-core ratatui crossterm reqwest
                                    command-code-provider-no-official agent-tui guardrails
agent-tui                           no harness-core reqwest command-code-provider-no-official
command-code-provider-no-official   no harness-core ratatui crossterm agent-tui
guardrails                          no harness-core reqwest ratatui crossterm
                                    command-code-provider-no-official agent-tui
no extension names in crates/       clean
extensions never reference harness-core  clean
```

**Where the extension system lives.** `harness-core` is untouched by it: the
process host produces `Arc<dyn Provider>`, and the runtime registers it exactly
like a linked-in one. `crates/` still names no extension — the protocol and the
host speak about capabilities, never about Command Code, Guardrails or a TUI.
The composition layer registers one `ProviderHost`; on every `initialize` it
re-reads both roots, prepares and starts each provider package, and registers the
providers. That is why `/reload` means the same thing for a package as for a
linked-in extension, and why a second provider package needs no code change. A
checkout with no package installed gets the bundled provider through the same
host, so the linked-in path stays a fallback rather than a second architecture.

### Where protocol code lives

Three layers, and each one has a rule:

| Layer | Holds | Must not |
|---|---|---|
| `harness-api` | pure transformations over contract types: block assembly (`PartialResponse`), argument salvage, the system-section merge rule, one wording for an unterminated stream | gain I/O or `reqwest` |
| `provider-protocols` | the transport and the wire *shapes*: SSE, retry, error classification, usage mapping, JSON field reads, reasoning effort, and the stream driver (`wire::drive` plus the `Format` trait) | gain `harness-core`, an extension, a UI, or any vendor fact |
| the provider extension | vendor facts only: endpoints, auth, catalog, route choice, cost policy, ZDR, body limit, quirks, its preferred default model | grow back a second copy of the layer above |

Vendor policy never moves down. A provider that owns one status passes its own
classifier into `open_sse_with`, and one that needs its own wording for a 413
spells it out in its own crate; the shared table keeps the generic mapping and the
retry decision, so a vendor rule cannot make the transport retry what it must not.
A second provider on an existing protocol therefore reuses the transport, the
error table and the usage mapping, and writes only its encoders/decoders — which
are the part a profile cannot generalise without inventing vendor facts.

The stream frame is shared. Every protocol decoder implements
`provider_protocols::wire::Format`: `frame` says what one wire event means and
`close` appends the tool calls still in progress. `wire::drive` owns the rest —
opening the response, the event queue, the end marker, [`NOT_TERMINATED`] and the
terminal event — so a third protocol writes its vocabulary and nothing else. What
stays in each module is the protocol's own: its request body and its event shapes.

`crates/provider-protocols/tests/` (in the provider crate,
`tests/equivalence.rs`) holds one logical response expressed in all three wire
shapes and asserts they decode identically. That test is what keeps the shared
driver honest: a protocol that drifts fails it immediately.

`ProviderError::Refused` carries a vendor policy refusal (zero-data-retention
routing with no capable upstream, a region restriction, a content policy) as the
vendor's own code plus the provider's wording. The contract says what happened;
the provider says why.

### Why there is no `harness-extension-api` crate

The brief allows folding it in: the extension contract is part of the public
contract, and a frontend must import `harness-api` anyway to see state and
events. A separate crate would either re-export or duplicate it, and it would own
no dependency rule of its own — the rule that matters ("extensions depend on the
API, never on the core") is enforced by the tree assertions above instead.

## Runtime structure

```text
Harness (facade)
├── AgentHandle                      implements FrontendApi; the only mutable surface
└── Arc<Inner>
    ├── Agent                        loop + state + queues + cancellation
    │   ├── Mutex<AgentState>        transcript (Arc<Vec<Message>>), usage, pending tools
    │   ├── Arc<EventBus>            journal + ordered dispatch
    │   ├── Arc<ProviderRegistry>    providers, their catalogs, model resolution
    │   ├── Mutex<PendingQueue>      steering, follow-up
    │   └── watch::Sender<bool>      idleness signal for wait_for_idle
    └── Arc<ExtensionHost>           lifecycle + Registrar (the capability sink)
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
crates/harness-api/src/policy.rs   ToolPolicy, PolicyDecision, ExecutionContext, SandboxSpec
crates/harness-core/src/policy.rs  PolicyGate (merge + ask flow), SessionWorkspace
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
* The core owns the session's temporary workspace (`SessionWorkspace`): a `0700`
  directory per session with an ownership lock, a peer directory for a concurrent
  session with the same id, and cleanup that never touches a live peer. Policies
  receive it as `ExecutionContext` and never inspect another session.

## Interactions: asking the user without knowing the interface

A component that needs input describes it; the runtime routes it to whichever
frontend can render it and validates the answer. Nothing in that path is
terminal-specific.

```text
crates/harness-api/src/interaction.rs   InteractionRequest/Answer/Outcome, InteractionHost
crates/harness-core/src/interaction.rs  InteractionHub: ids, pending, routing, validation, cancellation
```

* **Contract in the API crate.** `InteractionRequest` (title, description, an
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

The core does no file I/O, so `AGENTS.md` belongs to the composition layer. It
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
contract lives in `harness-api` (names, metadata, descriptors, argument
rendering, errors, events, the marketplace trait), and `harness-core::skills`
owns the filesystem and the state:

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
which keeps `reqwest`, `tokio::process` and the CLI's output format out of both
the core and the TUI. Install and remove re-scan the skill roots, so an
installation is usable without a restart.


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

1. **Providers own their protocol.** The core sees `CompletionRequest`,
   `ProviderEvent` and `ModelInfo`. It never serializes a request, never parses
   SSE, and has no endpoint knowledge.
2. **Partial messages are shared, not recomputed.** Provider events carry
   `Arc<AssistantMessage>` snapshots, mirroring Pi's `partial` field. Forwarding a
   delta costs one refcount bump, and the core never accumulates provider
   protocol details.
3. **Model policy lives with the provider.** The provider decides its default
   model (Command Code picks a verified-free one); the composition layer only
   overrides it when the user asks. The TUI therefore works with any provider.
4. **Prompt returns a `RunId`, not the final message.** A frontend's event loop
   must stay responsive while a run streams, so the run executes in its own task
   and completion is observed through `agent_end` / `wait_for_idle()`.
5. **Unavailable is not zero.** `cache_write`, `reasoning`, `cost` and credits are
   optional values end to end, so a provider that publishes no pricing can never
   be displayed as free or as `$0`.
6. **The model catalog is core state, not provider state.** Providers publish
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
   a hook, is a runtime capability here (`src/compaction.rs`,
   `src/session.rs`), because it has to run at the request boundary and commit a
   checkpoint atomically rather than as a caller's convenience.
