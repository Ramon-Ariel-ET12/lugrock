# Writing an extension

An extension is a crate that depends on `harness-sdk` (and its own libraries) and
is registered by the composition layer. It never depends on `harness-core`, and
the engine never imports it.

## 1. Implement the contract

```rust
use std::sync::Arc;
use async_trait::async_trait;
use harness_sdk::{
    CapabilityKind, ExtensionContext, ExtensionError, ExtensionManifest,
    HarnessExtension,
};

pub struct MyProvider;

#[async_trait]
impl HarnessExtension for MyProvider {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new(
            "my-provider",              // id: lowercase, `-`/`_`/`.`
            "My Provider",              // display name
            "0.1.0",                    // version
            "One sentence about it",
        )
        .with_capability(CapabilityKind::Provider)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        // Build the client, read configuration, fetch the catalog…
        context.register_provider(Arc::new(MyProviderImpl::new()?))?;
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), ExtensionError> {
        Ok(())
    }
}
```

`initialize` receives an `ExtensionContext` exposing only what an extension is
allowed to do:

```text
context.extension_id      the id it registered under
context.config            composition-supplied ExtensionConfig (typed getters)
context.cancel            cancelled when the harness shuts down
context.register_provider(Arc<dyn Provider>)
context.register_frontend(Arc<dyn Frontend>)
context.register_tool(Arc<dyn Tool>)
context.register_command(Arc<dyn Command>)
context.register_policy(Arc<dyn ToolPolicy>)   // the security gateway
context.register_skill_provider(Arc<dyn SkillProvider>)
context.register_modes(Arc<dyn ModeSwitcher>)  // plan/auto/… an interface can show
context.register_capability(Capability)        // forward-compatible slot
```

## 2. Register it

Only the composition layer knows the extensions:

```rust
let harness = Harness::builder(HarnessConfig::default())
    .extension(Arc::new(MyProvider::default()))
    .extension(agent_tui::AgentTui::new())
    .build()
    .await?;
harness.run().await?;      // runs the registered frontends
harness.shutdown().await;  // reverse order, then drop
```

A failing `initialize` does not take the harness down: the extension is marked
`Failed`, its registrations are rolled back, and the rest keep working. The TUI
shows the failure and its message.

## 3. Providers

A standard provider does not implement this trait. It builds a
`ProviderProfile` and lets the engine's `GenericProvider` run the pipeline:

```rust
use harness_sdk::provider::generic::{
    AuthSpec, CatalogSpec, CostPolicy, GenericProvider, ProviderProfile, RouteDefinition,
    SelectionPolicy,
};
use harness_sdk::ApiFormat;

let profile = ProviderProfile::new(metadata, CatalogSpec::new(url, parser))
    .with_route(RouteDefinition::new(ApiFormat::OpenAiChatCompletions, chat_url))
    .with_route(RouteDefinition::new(ApiFormat::OpenAiResponses, responses_url))
    .with_auth(
        AuthSpec::bearer(["VENDOR_API_KEY"])
            .with_pasted_key(PastedKey::new("Sign in with an API key")),
    )
    .with_cost(CostPolicy::strict().permissive(allow_paid))
    .with_selection(
        SelectionPolicy::verified_free_only()
            .with_preferred("vendor/free-model")
            .with_allow_paid(allow_paid),
    );
let provider = GenericProvider::new(profile);
provider.preload().await?;                 // fetch + validate the pinned model
context.register_provider(Arc::new(provider))?;
```

The trait remains the escape hatch for a genuinely different wire:

```rust
#[async_trait]
trait Provider: Send + Sync {
    fn metadata(&self) -> ProviderMetadata;
    async fn discover_models(&self, cancel: CancellationToken) -> Result<Vec<ModelInfo>, ProviderError>;
    async fn refresh_models(&self, cancel: CancellationToken) -> Result<Vec<ModelInfo>, ProviderError> {
        self.discover_models(cancel).await
    }
    fn default_model(&self) -> Option<ModelId> { None }
    fn selection_policy(&self) -> Option<ModelSelection> { None }
    async fn stream(&self, request: CompletionRequest, cancel: CancellationToken)
        -> Result<ProviderStream, ProviderError>;
    async fn account_credits(&self, cancel: CancellationToken) -> Option<AccountCredits> { None }
    fn credits_capability(&self) -> CreditsCapability { CreditsCapability::Unavailable }

    // Credentials: all optional, all inert by default.
    fn auth_methods(&self) -> Vec<AuthMethod> { Vec::new() }
    fn set_credential(&self, credential: Credential) {}
    fn readiness(&self) -> Option<String> { None }
}
```

Rules that matter:

* `stream()` returns `Err` only for failures **before** generation starts (auth,
  unknown model, HTTP 4xx). Everything after `Start` is encoded in the stream and
  must end with exactly one `Done` or `Error`.
* Honour `cancel`: race the request against it, and report an abort as
  `StopReason::Aborted`. A provider that ignores the token entirely is still
  cancelled by the runtime, but its HTTP request lingers until the connection
  drops.
* Fill `ModelInfo` honestly. If the catalog publishes no price, set
  `pricing: None` and `cost_class: CostClass::Unknown`; leaving those out (rather
  than claiming zero) is what keeps the UI from inventing a free model. The
  descriptor carries input and output modalities, tri-state capabilities
  (streaming, tools, parallel tools, structured output, reasoning and its
  advertised levels, prompt caching, vision), every supported protocol,
  input/output token limits, family/version/description, and
  `provider_metadata` for fields that do not fit the common schema. A missing
  entry is `Support::Unknown`, never `Support::Supported`.
* `discover_models()` returns the cached catalog; `refresh_models()` fetches the
  live one. The default implementation calls `discover_models()`, so a provider
  without a separate live source needs no extra code. The core keeps a failed
  refresh's previous models and reports the error per provider.
* Emit `Arc<AssistantMessage>` partials that reflect the message so far. The
  runtime forwards them; it never reconstructs provider output.
* Model policy is declared, not executed: `selection_policy()` says whether an
  automatic choice must be verified free, and `default_model()` names the
  preferred model. The registry applies the policy to the default and to its
  first-model fallback; the same value travels over the process wire.

### Signing in

A standard provider declares its authentication in the profile: the environment
variables, the header scheme and, optionally, a stock pasted-key method
(`PastedKey`). The engine builds the dialog, reads the environment, injects the
secret into every request and keeps the credential in place across `/login`.

* `AuthMethodKind` is `ApiKey` (paste one value), `Browser` (a callback this
  process receives) or `External` (the user runs a vendor command and the
  provider later finds the credential). An external CLI login is `External`, not
  `Browser`; the Command Code flow is `cli` for exactly that reason.
* The flow returns a `Credential`, whose `Debug` is redacted. `set_credential` is
  called at startup for a stored credential and again after a login, so the key
  swaps in place without a rebuild.
* Do not add a preflight `verify_credential`: a public catalog does not prove a
  key valid. Authentication errors from the real request are already typed as
  `ProviderError::Auth`. A provider with a genuine validation endpoint may
  override it, but a success there is only a hint — the first request is the
  proof.
* `readiness()` is how a provider says "registered, not usable yet". The
  interface shows it, and `/login` is the fix. Initializing without a credential
  must therefore **succeed** — an extension that fails to initialize has nothing
  left for `/login` to reach.
* Where the credential lives is the composition layer's business
  (`harness_sdk::CredentialStore`); a provider must not read or write the store's
  file. The Command Code extension additionally reads the vendor CLI's
  `~/.commandcode/auth.json`; that is an optional vendor-specific external
  credential source, not an OAuth implementation and not a parallel store.

The Command Code extension is a full worked example: `config.rs` reads the
vendor's documented environment, `catalog.rs` parses the response into
`ModelInfo`, `provider.rs` builds the profile plus the external CLI method and
the ZDR classifier, and `lib.rs`/`main.rs` register or serve it
(`extensions/command-code-provider-no-official/src`).

### What you do not have to write

The `GenericProvider` plus the shared transport/protocol layers keep a provider
to its own facts.

**The contract** — pure pieces over the contract types, re-exported at the SDK
root:

```rust
use harness_sdk::{PartialResponse, NOT_TERMINATED, merged_sections, parse_tool_arguments};

let (mut partial, start) = PartialResponse::start(message);   // ProviderEvent::Start
partial.thinking("…");      // opens/accumulates a block, returns BlockStart/BlockDelta
partial.text("…");
partial.tool_arguments(&id, &name, "{"a":");
partial.tool_call_end(&id, &name);                            // parses + salvages arguments
partial.close();            // BlockEnd for the open text/thinking block
partial.finish(usage, StopReason::Stop, raw_reason);          // ProviderEvent::Done
partial.finish_unterminated();                                // Error with NOT_TERMINATED
let sections = merged_sections(&request.messages);             // section rule, applied once
```

**`harness_sdk::provider::transport`** — the transport — and
**`harness_sdk::provider::protocols`** — the three adapters:

```rust
use harness_sdk::provider::protocols::{ChatUsage, chat, messages, responses};
use harness_sdk::provider::transport::{SseEvent, classify_with, field_str, open_sse_with};

let body = chat::body(&request, true);                          // encode
let events = open_sse_with(|| client.post(url).json(&body), &cancel, my_classifier).await?;
// retry/backoff/Retry-After, cancellation during connect, and the status table
// are already applied; `my_classifier` only refines a status the vendor owns.
let stream = chat::stream(events, assistant_message);           // decode
```

**The stream driver.** A new protocol adapter does not write the frame loop. It
implements `wire::Format` — one method for a wire event, one for the finish
sequence — and `wire::drive` runs the rest:

```rust
use harness_sdk::provider::protocols::wire::{Format, Pump, drive};

struct MyDecoder { usage: Usage, stop: Option<StopReason> }

impl Format for MyDecoder {
    fn frame(&mut self, pump: &mut Pump, event: &SseEvent) {
        let Ok(value) = event.json() else { return };
        if let Some(text) = field_str(&value, "delta") {
            let events = pump.partial().text(text);
            pump.emit(events);
        }
        if let Some(reason) = field_str(&value, "stop_reason") {
            pump.mark_terminal();
            self.stop = Some(stop_reason(reason));
        }
    }
    fn close(&mut self, pump: &mut Pump) { pump.close_blocks(); }
    fn usage(&self) -> Usage { self.usage }
    fn stop(&self) -> Option<StopReason> { self.stop }
}

let stream = drive(events, assistant_message, MyDecoder { .. });
```

`drive` owns the queue, the `[DONE]` sentinel, the "no terminal event" error and
the order of the terminal event, so a new protocol writes its vocabulary and its
request body — nothing else.

`classify_with(status, body, my_rule)` runs the vendor rule first and the shared
table second, so a gateway-specific refusal code is stated where it belongs.
Usage comes from `ChatUsage`/`ResponsesUsage`/`AnthropicUsage`, each with a
`normalize`/`merge_into` that keeps an unreported field `None` rather than zero.

The Command Code crate is the worked example: `catalog.rs` parses the vendor's
catalog and picks a route, `config.rs` reads the documented environment,
`provider.rs` declares the profile plus the external CLI method and the ZDR
classifier, and `lib.rs`/`main.rs` register or serve it. The HTTP client, SSE
loop, credential injection, request encoder, stream decoder, error table, usage
mapping and catalog lifecycle are not in the crate.

### Adding a provider: what is left to write

For a vendor that serves OpenAI Chat Completions, OpenAI Responses or Anthropic
Messages, `GenericProvider` already owns the HTTP request, SSE, retry, retry
after, cancellation during setup, credential injection, body limit, error table,
usage mapping, stream frame (`wire::drive`) and the adapter for the wire format.
A provider therefore declares:

1. **A catalog parser** — the models endpoint's own response shape, normalized
   into `ModelInfo`. Capability metadata it does not publish stays
   `Support::Unknown`; a price it does not publish is `pricing: None` and
   `CostClass::Unknown`.
2. **Endpoints** — one `RouteDefinition` per supported protocol, with the base
   URL and any vendor header (`anthropic-version`, a ZDR flag).
3. **Authentication** — the environment variables, the header scheme, the stock
   pasted key and any genuinely provider-specific method (an external CLI).
4. **Policies** — the cost opt-in and the automatic-selection rule, plus a
   `ClassifyFn` for a status the vendor owns (the Command Code ZDR refusal).
5. **Model naming** — the catalog's own `supported_endpoints` decide the
   preferred `ApiFormat`; the engine checks compatibility and picks the route.

The three adapters live in `crates/harness-core/src/providers/protocols/`
(`chat.rs`, `responses.rs`, `messages.rs`); each owns its request body and event
vocabulary, while `wire.rs` owns the frame loop all three share.
`crates/harness-core/tests/protocol_equivalence.rs` keeps them aligned: one
logical response in all three wire shapes, decoded to the same message.

### Model catalogs

The core is the single source of truth for model metadata. It loads every
provider's catalog when the harness is built (concurrently, best effort), keeps
the models with `fetched_at` and the last error, and exposes:

```rust
fn model_catalog(&self) -> ModelCatalog;                         // synchronous snapshot
async fn refresh_model_catalog(&self, provider: Option<String>)
    -> Result<CatalogRefreshReport, HarnessError>;               // live refresh
```

`ModelCatalog` lists providers with their status (`not_loaded`, `ready`, `stale`,
`unavailable`) and models; it resolves by `ModelId` or `"provider/model"`, filters
by provider, protocol, modality or capability, and serializes to JSON. Availability
is per provider and separate from a model's intrinsic capabilities: an unreachable
provider does not make its models lose a capability. Duplicate model ids within
one provider are dropped and counted. Removing or adding a provider is reflected
on the next snapshot; no frontend keeps its own registry.

## 3a. Reloading: make the lifecycle idempotent

`/reload` re-runs `shutdown()` and then `initialize()` on every extension, after
releasing the capabilities they registered. An extension therefore has to
survive its own lifecycle twice:

* `shutdown()` must stop background work and drop clients, but leave the
  extension object usable for another `initialize()`;
* `initialize()` must rebuild whatever it needs (fetch the catalog again, re-read
  the environment) instead of assuming it runs once;
* registrations are attributed to the extension and released automatically, so
  registering the same provider id again is expected, not a duplicate.

For the Command Code extension that is exactly the useful behaviour: the catalog
is re-fetched, so new models appear and a changed `CMD_MODEL`/`CMD_API_KEY` takes
effect, all without restarting the process.

## 3b. Tools

A tool is one executable the model can call. It declares a name, a human label,
a description, a JSON Schema for its arguments and an optional execution mode,
and it executes one call at a time:

```rust
#[async_trait]
impl Tool for MyTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "web_search".into(),
            label: "Web search".into(),
            description: "Search the web and return the top results.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"]
            }),
            execution_mode: None, // parallel by default
        }
    }

    async fn execute(&self, ctx: ToolCallContext) -> ToolResult {
        // ctx.args is validated and always a JSON object,
        // ctx.cancel fires when the run is aborted,
        // ctx.on_update publishes partial results.
        ToolResult::text("…")
    }
}

async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
    context.register_tool(Arc::new(MyTool::default()))
}
```

The contract is deliberately small, because the runtime owns the hard parts:

* **names are one namespace.** A duplicate tool name fails the second extension
  with `DuplicateTool` and rolls its registrations back; nothing is shadowed
  silently. A composition-level tool wins a name collision with an extension.
* **abort is enforced.** The loop checks cancellation before and after every call
  and replaces a completed result with `Operation aborted`; a long-running tool
  must still observe `ctx.cancel` itself to stop early (the `bash` tool kills its
  child that way).
* **panics are errors.** A panicking tool becomes an error result for the model;
  it never takes the run down.
* **results are structured.** `details` is for interfaces and logs and never
  reaches the model; `terminate` stops the run when every result in the batch
  asks for it; `usage` reports a model call made by the tool itself.
* **reload recomposes the set.** Whatever an extension registers during
  `initialize` is what exists after a reload; the transcript keeps the
  declarations the model already saw and the next request carries the delta.
* **the model is told what exists.** The harness adds a named prompt section
  listing every registered tool (name plus the first line of its description) and
  tells the model to call tools instead of guessing. A small model that ignores
  the wire `tools` array still answers "yes, I have bash" because of it, and a
  reload replaces the section instead of leaving stale guidance behind.

`extensions/guardrails/src/shell.rs` is the reference implementation: argument
validation, a bounded head-and-tail output window, a timeout that kills the
child, cancellation, and structured `details` (`exit_code`, `duration_ms`,
`truncated`, `stdout_bytes`, `stderr_bytes`).

## 3c. Skills

An extension can contribute skill packages — either a directory to scan or a
skill defined in memory:

```rust
struct TeamSkills;

impl SkillProvider for TeamSkills {
    fn id(&self) -> String {
        "team-skills".to_string()          // shown as the skill's source
    }

    fn roots(&self, source: &SkillSource) -> Vec<SkillRoot> {
        vec![SkillRoot::new("/srv/team/skills", source.clone())]
    }

    fn skills(&self) -> Vec<InlineSkill> {
        let metadata = SkillMetadata::new(
            SkillName::new("deploy")?,
            "Deploy the service; use when the user says 'ship it'.",
        );
        vec![InlineSkill::new(metadata, "Run the deploy script: $ARGUMENTS")]
    }
}

async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
    context.register_skill_provider(Arc::new(TeamSkills))
}
```

* **Contributed skills are indexed like filesystem ones**, and an extension
  contribution outranks a project package with the same name, because it is the
  more explicit choice. The provider's `id()` is the source label; use the
  extension id so `/skills` names who contributed it.
* **Discovery is re-run after a reload**, so a provider can start returning
  different skills (a checkout, a remote list) and the menu follows.
* **The runtime owns the rules**: invocation flags, argument rendering, the
  context budget and path resolution are the same for contributed packages. A
  provider never gains access to the model or the transcript.
* **Rollback is automatic.** A failed extension loses its providers with its
  other capabilities, and the next rescan drops what it contributed.

## 3d. Commands

A slash command is a capability, so an extension can add `/deploy` without a
frontend knowing it exists:

```rust
struct DeployCommand;

#[async_trait]
impl Command for DeployCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("deploy", "ship the current branch")
            .with_usage("/deploy [env]")
            .with_argument_hint("[staging|production]")
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        match context.args.first() {
            Some(env) => CommandOutcome::prompt(format!("Deploy to {env} and report")),
            None => CommandOutcome::error("/deploy needs an environment"),
        }
    }
}

async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
    context.register_command(Arc::new(DeployCommand))
}
```

* **names and aliases share one namespace** with the built-ins: registering
  `/quit` or an alias of it fails the second extension, which is then rolled back.
* **the outcome is the contract**: `notices`, `error`, `prompt` (submitted as if
  typed, through the frontend's own path so `@path` and steering still work) and
  `quit`. A command never touches the terminal.
* **`context.api` is the public surface** — snapshot, prompts, skills, the
  marketplace, reload — so a command can do anything a frontend can, and the
  context also carries the install scope and the export directory the composition
  layer chose.
* **panics are contained**: a panicking command becomes an error line, not a dead
  interface.
* **`/help` and completion are generated** from `FrontendApi::commands()`, so a
  registered command shows up in the menu and in `/help` immediately, including
  its aliases, usage row and detail lines.

## 3e. Interactions: asking the user

A component that needs input asks; it does not render a dialog and it does not
depend on which interface is attached. `docs/interactions.md` is the reference;
this is the short version.

```rust
async fn execute(&self, context: CommandContext) -> CommandOutcome {
    let request = InteractionRequest::select_one(
        InteractionOrigin::new("/deploy"),
        "Which environment?",
        SelectSpec::one(vec![
            InteractionOption::new("staging", "Staging").default_selected(),
            InteractionOption::new("production", "Production")
                .described("live traffic"),
        ])
        .with_notes(NotesSpec::new().with_placeholder("why?")),
    );
    match context.api.request_interaction(request, context.cancel.clone()).await {
        Ok(outcome) => match outcome.selected().map(OptionId::as_str) {
            Some("production") => CommandOutcome::prompt("Deploy to production"),
            Some(_) => CommandOutcome::prompt("Deploy to staging"),
            None => CommandOutcome::notice("deploy cancelled"),
        },
        Err(error) => CommandOutcome::error(format!("/deploy: {error}")),
    }
}
```

* **five bodies**: `SelectOne`, `SelectMany` (bounded by `min`/`max`), `Confirm`,
  `Text`, `Form`. Notes are part of a selection, not a separate kind.
* **typed answers**: `Selected`, `SelectedMany`, `Confirmed`, `Text`, `Form`,
  `Cancelled`. Options are answered by id.
* **the runtime validates**: `validate()` refuses a malformed request, and
  `validate_answer()` is the single decision on whether an answer fits — a
  frontend that submits something impossible gets a rejection and the request
  stays pending.
* **where the host comes from**: a tool gets `ToolCallContext::interactions`, a
  policy hook gets `BeforeToolCallContext::interactions`, a command gets
  `CommandContext::api`. All three are `Arc<dyn InteractionHost>`; `None` means
  "cannot ask" and a security decision must fail closed.
* **a command may block on an answer**, so a frontend must not run it on its
  render loop. The TUI spawns the command and applies the outcome from a channel;
  the interface loop is what presents and answers the request.
* **unavailable is explicit**: with no frontend attached, or none declaring the
  kind, the request fails at once (`NoFrontend` / `Unsupported`) instead of waiting.

### Declaring it on a frontend

```rust
fn manifest(&self) -> FrontendManifest {
    FrontendManifest::new("my-ui", "My UI")
        .with_interactions(InteractionKind::all().iter().copied())
}
```

Then subscribe (`subscribe_with_replay`) for `HarnessEvent::Interaction`, present
the `Requested` payload from `pending_interactions()`, and answer with
`respond_interaction(InteractionResponse::new(id, answer))` or
`cancel_interaction(&id, CancellationReason::User, None)`. `Resolved` tells every
other frontend to close its copy. A frontend that declares nothing can still run —
it just cannot be asked anything.

## 4. Frontends

```rust
#[async_trait]
trait Frontend: Send + Sync {
    fn manifest(&self) -> FrontendManifest;
    async fn run(&self, api: Arc<dyn FrontendApi>, cancel: CancellationToken)
        -> Result<(), FrontendError>;
}
```

`FrontendApi` is the whole surface: `snapshot()`, `subscribe()`,
`resume_session()`/`new_session()`/`rename_session()` and
`session_name()` (the session switch, including `/clear`, and the name the
`session_name` tool or `/rename` recorded),
`subscribe_with_replay()`, `prompt()`, `continue_run()`, `steer()`,
`follow_up()`, `abort()`, `wait_for_idle()`, the queue clears and modes,
`set_model()`, `models()`, `modes()`, `active_mode()`, `set_mode()`,
`providers()`, `set_thinking_level()`, `credits()`, `extension_states()`,
`reload_extensions()`, and the interaction half inherited from `InteractionHost`
(`request_interaction()`, `respond_interaction()`, `cancel_interaction()`,
`pending_interactions()`).

The three mode methods are the generic half of a security policy: an extension
contributes named modes through `register_modes()` (Guardrails contributes
`plan`, `auto` and any mode file), the runtime routes a switch to the provider
that owns the id, and a frontend only has to render `Mode: <name>` and offer a
picker — it never learns what the mode means. With no mode provider,
`modes()` is empty and `set_mode()` fails, which a frontend must treat as
"unchanged".

Things a frontend must not do, and cannot:

* mutate the transcript or the runtime's state (it only gets snapshots);
* recompute token usage, context, cost or credits (they are in the snapshot);
* reach into another extension (there is no path).

`prompt()` returns as soon as the run is accepted; completion is observed through
`agent_end` or `wait_for_idle()`. That is what keeps a UI responsive while the
model streams.

The `agent-tui` crate shows the pattern: bootstrap from `snapshot()` +
`providers()`, subscribe with replay, `select!` over `crossterm`'s event stream,
the subscription, and a tick, and re-read the snapshot after every event.

It also shows where context assembly belongs: `@path` references are resolved by
the frontend (`attach.rs`), which reads the files and appends delimited
`<attached …>` blocks to the prompt text. The runtime stays text-in/text-out, so
any frontend can offer its own attachment UX without the core learning about
files — and the transcript still shows what the user typed, because the
interface parses its own blocks back out for rendering.

## 5. Testing an extension

Do not test it through the core. Test the extension's own contracts:

* provider: encode requests against fixtures, decode SSE fixtures, assert usage,
  errors and cancellation — `wiremock` is enough and needs no key;
* frontend: implement `FrontendApi` as a mock runtime, feed snapshots and events,
  and render into `ratatui::backend::TestBackend`;
* extension lifecycle: implement `ExtensionRegistrar` yourself and assert what
  `initialize` registers (`extensions/guardrails/src/lib.rs` does exactly this);
* tool: call `execute` with a `ToolCallContext` and assert the result, including
  cancellation, timeouts, and malformed arguments.

`extensions/command-code-provider-no-official/tests/provider_integration.rs` and
the `#[cfg(test)]` module in `extensions/agent-tui/src/lib.rs` are the reference
implementations of those three patterns.

## 6. A policy: controlling tool calls

A `ToolPolicy` is consulted for **every** tool call, on the one execution path,
before the tool runs. It returns `allow`, `ask` (the runtime asks the user) or
`deny`, and it can require an OS-level boundary by returning a `SandboxSpec` from
`sandbox()`. `ask` is presented through the interaction contract, so a policy
never renders anything; a missing answer is a refusal.

```rust
use async_trait::async_trait;
use harness_sdk::{ExecutionContext, PolicyDecision, ToolPolicy, ToolRequest};

#[derive(Debug)]
struct NoWrites;

#[async_trait]
impl ToolPolicy for NoWrites {
    fn id(&self) -> &str { "no-writes" }

    async fn evaluate(&self, request: &ToolRequest, context: &ExecutionContext)
        -> PolicyDecision
    {
        // Only an example: the real analyzer lives in `extensions/guardrails`.
        if request.tool == "bash" && request.argument("command").is_some_and(|c| c.contains(">")) {
            return PolicyDecision::deny("no-writes", "this policy refuses redirections");
        }
        let _ = context;   // session id, workspace root, scratch directory
        PolicyDecision::Allow
    }
}
```

Registration is `context.register_policy(Arc::new(NoWrites))`. Several policies
can be registered: the runtime takes the strictest decision, so a policy cannot
loosen another one. A policy is the security boundary's *decision*, not its
enforcement — see [guardrails.md](guardrails.md) for the OS-level half.

## 7. Adding a new capability category later

The registry stores a `Capability` enum (`#[non_exhaustive]`). Providers,
frontends and tools are implementable today; storage backends, context
providers, middleware and observability are named in `CapabilityKind` but not
wired. Adding one means adding a variant, a slot in the registry, and the
consuming code — the agent loop keeps working against the same boundaries it uses
today.

## 8. Packages: an extension that is not compiled into the binary

Everything above describes an extension as a Rust crate linked into the
composition binary. An extension can also be a **package**: a directory with a
`manifest.toml` and a program, discovered at startup, compiled into a cache the
user owns, and started as a child process. The runtime is unchanged — the host
turns what the package announces into an ordinary `Arc<dyn Provider>`.

### Where packages live

```text
/usr/lib/own-harness/extensions/<id>/       the distribution package's, read-only
~/.config/own-harness/extensions/<id>/      the user's own
~/.cache/own-harness/extensions/<id>/<hash>/  build trees
```

The system root is under `/usr/lib` because it holds executables: the runtime
invokes each package by its explicit path, and nothing there is in `$PATH`. The
SDK a package compiles against is data and stays under
`/usr/share/own-harness/sdk/`, as `harness-core/` and `harness-sdk/` (sources and
manifests). The package installs both; neither is created or written by an
ordinary run.

The two roots are read independently. There are **no links between them**: a
package upgrade or removal never touches a user's extension, and one user's
directory is never visible to another. A user package with the same id as a
system package wins, and the override is printed by `--list-extensions`, by
`/extensions` and in the diagnostics — never applied silently.

### The manifest

```toml
[extension]
id = "command-code"                 # must equal the directory name
name = "Command Code"
version = "0.1.0"
description = "Command Code models through the provider API"
api_version = "1"                   # harness_sdk::API_VERSION
capabilities = ["provider"]

[build]
binary = "bin/command-code"         # or: entry = "Cargo.toml" (compile from source)
permissions = ["network", "credentials", "interactions"]
```

The id must equal the directory name because the directory decides precedence;
`api_version` must equal the runtime's, and a mismatch is a diagnostic that names
both versions rather than a half-started extension. `entry` and `binary` are
mutually exclusive, and neither may point outside the package. The engine and the
SDK are versioned together; the wire version (`harness_sdk::API_VERSION`) is
separate from both and is the only compatibility number a package declares.

A source package's `Cargo.toml` depends on the SDK it was written against:

```toml
[dependencies]
harness-sdk = { path = "sdk/harness-sdk" }
```

`sdk/harness-sdk`'s own manifest points at `../harness-core`, which is installed
beside it. The host symlinks the installed `sdk/` directory into the build tree
(`link_sdk` in `extensions/loading/build.rs`), so the same `path` works for a
root-owned system package and a user one, and a package never names the engine.
Only the two installed crate directories exist; the earlier single-crate SDK
paths are gone.

### Compiling, and trusting

A source package is copied into `~/.cache/own-harness/extensions/<id>/<hash>/`
and built there with `cargo build --release` and a stripped environment. The
package directory itself is never written: it may be root-owned, and `cargo`
writes a lock file next to the manifest.

The cache directory is named after a **fingerprint**: the file tree (every path,
size, mtime and byte; symlinks by their target text, never by what they point
at), the contract version and the `rustc` version. A change in any of them is a
different directory, so a stale build is never mistaken for a current one, and
`/reload` rebuilds and restarts exactly the package that changed. A package that
is too large to hash whole (4096 files or 32 MiB) is refused rather than approved
for part of its content.

Compiling runs the package's build script, so a user package needs approval
first — and so does a user package that ships a **prebuilt** binary, because
running it is code execution too. The approval is bound to the fingerprint:

```text
/extensions                     list packages and their readiness
/extensions trust <id>          approve these files, then build
/extensions forget <id>         drop the approval
--trust-extension <id>          the same, from the command line
```

A package installed by the distribution package is trusted by provenance and is
never approved here, which keeps the trust file meaning "the user approved these
files". Forgetting an approval makes the package `needs trust` again even while a
build of the same sources is still in the cache.

### The protocol

An extension binary is a program that speaks one JSON object per line on stdin
and stdout:

```text
ext  → host  {"t":"hello","api":"1","extension":{…},"pid":412}
host → ext   {"t":"welcome","api":"1"}
ext  → host  {"t":"register","capabilities":[…],"provider_state":{…}}
ext  → host  {"t":"ready"}
host → ext   {"t":"call","id":1,"request":{"op":"stream","params":{…}}}
ext  → host  {"t":"event","id":1,"event":{"type":"block_delta",…}}
ext  → host  {"t":"reply","id":1,"reply":{"reply":"unit"}}
```

* **Versioned.** The hello carries `harness_sdk::API_VERSION` (re-exported from
  the engine's contract); a mismatch is a refusal that names both versions. New
  operations within a version are additive.
* **Streaming** is a sequence of `event` frames and one closing frame.
  Cancellation is a frame, and EOF means cancelled.
* **Both directions.** A sign-in flow runs inside the extension but the questions
  belong to the interface, so the extension sends `call_back` frames and the host
  answers them from the interaction hub.
* **Synchronous getters** (`default_model`, `readiness`, `credits_capability`,
  `auth_methods`) cannot round-trip, so they travel in `provider_state` at
  registration and again whenever they change.

An extension that speaks the protocol in another language is a valid package:
nothing about the boundary is Rust.

Each hosted package is started with `<config dir>/extensions.d/<id>/` as its
working directory and as the `config_dir` in the welcome frame, so a relative
write lands in its own directory. That path is deliberately **outside** both
extension roots: a directory the host created inside one would look like a
package without a manifest on the next discovery.

### Writing one

```rust
fn main() {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let identity = harness_sdk::extension::ExtensionIdentity {
        id: "my-provider".into(), name: "My provider".into(),
        version: "0.1.0".into(), description: String::new(),
    };
    let provider: Arc<dyn harness_sdk::Provider> = Arc::new(MyProvider::new());
    runtime.block_on(harness_sdk::extension::serve(identity, provider)).unwrap();
}
```

`serve` does the handshake, the registration, the frame loop, cancellation and
the interaction routing. The rest is the same `Provider` implementation the
in-process path uses.

### What the host does and does not host yet

| Readiness | What it means |
|---|---|
| `prebuilt` | the package ships a binary and can start (a user one once approved) |
| `built` | a build tree for exactly this source exists and is approved |
| `not built` | it compiles on first use |
| `needs trust` / `changed` | a user package that must be approved (again) |

Today the host starts **provider** packages, all of them: each discovered
provider package becomes its own extension, so one broken package is a
diagnostic and the others (or the linked-in fallback in a checkout) keep
serving. `initialize` re-reads both roots, so `/reload` picks up a package that
was installed, edited or removed while the application was running; a failing
rebuild restarts the previous binary instead of taking the provider away.

Tools, policies, commands, modes and frontends still run in-process; their
adapters are the next stage of the same protocol, and the frame vocabulary
already has the shape for them. A package that announces another capability is
refused at the handshake instead of being started half-way.

### What the boundary does and does not protect

The package is an ordinary child process with a constructed environment (no
inherited API keys), its own working directory, a bounded frame size and a
pinned contract version. Its `permissions` are enforced where the host is the
one handing something over: a credential from the store is only sent to a package
that declares `credentials`, and a sign-in question is only routed to one that
declares `interactions`. **`network` is not enforced and file-system access is
not confined**: this is process isolation, not a sandbox. A package runs with the
user's rights and can read what the user can read — which is why a user package
(including a prebuilt one) needs approval.

### Frontend selection

Which interface a bare `own-harness` opens is chosen by `--frontend <id>`, a
bare positional (`own-harness agent-tui`), or `frontend = "agent-tui"` in
`<config dir>/config.toml`, in that order. An unknown id is an error that lists
what is registered — a frontend is the interface, so nothing is guessed.
