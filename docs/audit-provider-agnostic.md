# Provider-Agnostic Architecture Audit — own-harness

> **Status note (read first).** This is a dated, point-in-time audit: it describes
> the tree as it was, and its findings are kept as written. Several of them have
> since been implemented — the shared provider protocol layer, `PartialResponse`
> and `merged_sections` in the contract, the gate holes, the session-id and panic
> fixes, the credential boundary, and the TUI cache — and the others are
> deliberately gated on a second provider. [`report.md`](report.md) records what
> was done; this document records what was found, so read it as history rather
> than as a description of the current tree.
>
> The tree has since been consolidated into exactly two primary crates:
> `harness-core` (the engine, including the contract, the provider transport, the
> reusable adapters and the extension host) and `harness-sdk` (the
> extension-facing facade). The shared protocol layer and the three adapters
> (Chat Completions, Responses, Anthropic Messages) now live in
> `crates/harness-core/src/providers/protocols`, with the transport in
> `crates/harness-core/src/providers/transport`. Every reference below to
> `harness-api`, `provider-protocols`, `harness-extensions` or
> `harness-extension-protocol` describes the tree **as it was at the time of the
> audit**; those crates no longer exist.

Read-only audit. No source file was modified; this document is the only artifact.
Every claim is grounded in the working tree; inferences are labelled
**Inference**.

**State audited:** `HEAD = 28d1b97` plus 29 modified files and 3 untracked files
(`crates/harness-api/src/catalog.rs`, `crates/harness-core/tests/model_catalog.rs`,
`extensions/command-code-provider-no-official/tests/live.rs`). The provider-agnostic
model-catalog layer is therefore **present in the tree but not in HEAD** — it is
another session's in-flight work (`provider model catalog API`). Findings that rest
on it are marked accordingly.

**Scale:** 112 Rust files, ≈59k lines including inline tests: `harness-api` ≈9.7k,
`harness-core` ≈19.0k (10.7k src + 8.3k tests), provider extension ≈6.1k,
`guardrails` ≈8.4k, `agent-tui` ≈12.5k, composition ≈3.2k.

**Method:** read the contract (`harness-api`), the runtime (`harness-core`), the
provider extension (all 4.6k lines of `src`), the composition binary, the
enforcement scripts and the docs; inventory the test suite; then benchmark against
pi, the Vercel AI SDK and the three vendor APIs. Documentation claims were checked
against code, not trusted.

---

## Executive Summary

The core is genuinely provider-agnostic, and this is enforced mechanically rather
than claimed. `harness-core` contains no HTTP client, no SSE parser, no provider
name and no wire-format logic; `crates/harness-api/src/provider.rs` is a small,
protocol-free contract (`CompletionRequest` → `Stream<ProviderEvent>` +
`ModelInfo`); `extensions/command-code-provider-no-official` implements that
contract against `harness-api` alone and is proven to compile and test without the
core (`scripts/check.sh:51,62-65`). The runtime surface a provider must satisfy is
a ~250-line trait, and the *behaviour* it must produce (one `Start`, balanced
blocks, exactly one terminal `Done`/`Error`, parsed tool arguments at
`ToolCallEnd`) is documented and fixture-tested.

The model-catalog layer is unusually strong for a project at this stage:
`ModelInfo` is one normalised descriptor with an escape hatch
(`provider_metadata`), capabilities are tri-state (`Support::Unknown` ≠
unsupported), pricing is `Option` end to end, the registry caches per provider with
freshness and last error, a failed refresh keeps the previous models, and the
frontend path (`/model`, TUI footer, `--list-models`) is already
provider-agnostic: a second provider appears in the picker as a second section with
no frontend change (`app/own-harness/src/interactions.rs:50-75`).

The structural defect is **not** provider coupling — it is **protocol
non-reuse**. The single provider crate owns both vendor facts (auth, base URLs,
catalog, cost policy) *and* the protocol implementation (SSE loop, retry, error
envelopes, message encoding, block accumulation). Everything a provider must
produce is generic and reusable, but it lives only inside that one vendor crate
(`partial.rs`, `protocol/mod.rs`). Adding OpenAI-compatible, Anthropic or Gemini
providers today means copying ~1.3–1.9k lines of protocol code per provider. Both
benchmarks (pi, Vercel AI SDK) solve exactly this with a shared protocol/spec
package and per-vendor adapters; pi's own documentation now says delegating to a
shared API implementation is *"safer than copying a stream implementation"*.

Two further gaps matter before a second provider ships: a provider **panic is not
isolated** (the run task's handle is never joined and nothing catches unwinding, so
the runtime stays `is_running()` forever and `/reload`, `prompt` and `abort` are all
wedged), and the Anthropic adapter **cannot round-trip a thinking block**, so
extended-thinking tool loops have no faithful replay path.

| Dimension | Grade | One-line reason |
|---|---|---|
| Core/runtime provider independence | **A** | no wire knowledge, mechanically enforced |
| Extension contract (API quality) | **A−** | small, typed, rollback + reload; no panic isolation, no version policy |
| Model/catalog abstraction | **A−** | tri-state, stale-not-empty, per-provider refresh; uncommitted |
| Protocol code reuse | **D** | zero reusable protocol layer; one vendor crate owns everything |
| Multi-provider operation | **B−** | registry-level proven; no end-to-end two-provider test |
| Failure isolation | **C** | `Result` failures isolated; panics wedge the run |
| Documentation accuracy | **B** | accurate on architecture, stale in 2 specific claims |

---

## 1. Current Architecture

### 1.1 Crates and the enforced dependency direction

| Crate | Role | Forbidden (asserted in `scripts/check.sh`) |
|---|---|---|
| `harness-api` | contract only: messages, content, events, provider trait, extension trait, model metadata, catalog, usage, policy, interactions, skills | `harness-core`, `reqwest`, `ratatui`, `crossterm` (`:49`) |
| `harness-core` | agent loop, state, event bus, tool execution, compaction, sessions, extension host, provider registry, policy gate, skills | `reqwest`, `eventsource-stream`, `ratatui`, `crossterm`, any extension crate (`:48`) |
| `command-code-provider-no-official` | vendor facts + three wire protocols + SSE | `harness-core`, `ratatui`, `crossterm`, `agent-tui` (`:51`) |
| `guardrails` | the `bash` tool and the mandatory tool-call policy that governs it | `harness-core`, `reqwest`, all other extensions (`:54`) |
| `agent-tui` | frontend | `harness-core`, `reqwest`, the provider crate (`:50`) |
| `own-harness` | composition: the only crate that names extensions | — |

Beyond `cargo tree` assertions, `check.sh:56` greps `crates/` for extension crate
names and `check.sh:62-65` greps `extensions/` for `harness_core`. `unsafe` is
forbidden workspace-wide.

### 1.2 Actual dependency graph

```
                     ┌──────────────────────────────┐
                     │        harness-api           │  ← types + traits, no I/O
                     │  Message/Content/Assistant   │
                     │  Provider, ProviderEvent     │
                     │  ModelInfo, ModelCatalog     │
                     │  Extension, Frontend, Policy │
                     └───▲────────▲─────────▲───────┘
        depends on exactly  │        │         │
        this, nothing else  │        │         │
┌───────────────────────────┴──┐  ┌──┴─────────┴──────────────┐  ┌────────────────────┐
│  command-code-provider       │  │  guardrails               │  │  agent-tui         │
│  reqwest + eventsource-stream│  │  brush-parser + landlock  │  │  ratatui+crossterm │
│  catalog · 3 protocols · SSE │  │  bash tool + ToolPolicy   │  │  render + input    │
└──────────────▲───────────────┘  └────────────▲──────────────┘  └─────────▲──────────┘
               │                               │                       │
               └───────────┬───────────────────┴───────────────────────┘
                           │  constructed as `Arc<dyn HarnessExtension>`
                 ┌─────────┴──────────────┐
                 │  own-harness (binary)  │  clap, dotenvy, tracing
                 │  composition only      │
                 └─────────┬──────────────┘
                           │ builder.extension(...) ×3   (main.rs:369-371)
                 ┌─────────▼──────────────┐
                 │      harness-core      │  tokio, tracing, uuid
                 │  loop · state · bus    │  NO provider, NO HTTP, NO UI
                 └────────────────────────┘
                 ┌────────────────────────┐
                 │  (none) shared protocol│  ← the missing layer
                 └────────────────────────┘
```

There is no cycle and no upward dependency. The only edge that does **not** exist
is the horizontal one every mature framework has: a reusable protocol layer
between `harness-api` and the vendor extensions.

### 1.3 One run, end to end (verified in source)

```
FrontendApi::prompt(text)                        harness-core/src/harness.rs:1250
  └─ Agent::start_prompt → start_run             loop.rs:997, 1035
       └─ tokio::spawn(run_lifecycle)            loop.rs:1068   (handle stored, never joined)
            └─ run_messages → run_loop            loop.rs:1175, 1219
                 ├─ stream_assistant_response    loop.rs:631
                 │    ├─ ProviderRegistry::stream → dyn Provider   registry.rs:372
                 │    ├─ ProviderEvent → AgentEvent::Message*      loop.rs:1410-1550
                 │    └─ final AssistantMessage appended to transcript
                 ├─ execute_tool_calls            tools.rs:107
                 │    ├─ prepare: object check + before_tool_call hook + PolicyGate
                 │    └─ tool.execute → ToolResult → ToolResultMessage
                 ├─ finish_turn hook → TurnEnd
                 └─ steering / follow-up polling
            └─ finish_run: is_streaming=false, save_session, idle=false
```

The provider is reached through exactly one method
(`ProviderRegistry::stream`, `registry.rs:372`), and its output is consumed in
exactly one place (`loop.rs:1410-1550`). Compaction reuses the same path
(`loop.rs:520-620` → `registry.stream` at `:1437` in the request path), so
compaction works for any provider without provider knowledge.

---

## 2. Core Responsibility Matrix

Status legend: **Full** = implemented and provider-independent in the core ·
**Contract** = type/trait in the core, production is the provider's job (correct) ·
**Wrong layer** = generic logic living in the provider · **Missing** = absent.

| Responsibility | Current location | Status | Findings |
|---|---|---|---|
| Agent execution loop | `harness-core/src/loop.rs` | **Full** | Port of pi's `runLoop`; turn/steering/follow-up semantics verified |
| Conversation lifecycle | `loop.rs`, `state.rs` | **Full** | transcript is `Arc<Vec<Message>>`, `Arc::make_mut` on write |
| Context management | `state.rs:254`, `compaction.rs` | **Full** | estimate + threshold, provider-agnostic |
| Message history | `state.rs::AgentState` | **Full** | serialisable transcript, system sections + tool deltas |
| Session management | `session.rs`, `harness.rs:resume_session` | **Full** | store, list, in-use lock, resume moves workspace + provider root |
| Compaction | `compaction.rs` + `loop.rs:520-620` | **Full** | summarisation goes through `registry.stream`; timeout; persists before commit |
| Cancellation / abort | `CancellationToken` through loop, tools, registry | **Full** | abort beats provider claims (`loop.rs:1559`) |
| Event dispatch / subscription | `event_bus.rs` | **Full** | one total order, awaited sends, bounded journal, replay |
| Tool execution lifecycle | `tools.rs` | **Full** | sequential + parallel, panics caught, updates awaited before end |
| Canonical tool definitions | `harness-api/src/tools.rs` | **Full** | `ToolDescriptor`/`ToolDeclaration`, name is the identity |
| JSON Schema **validation** of arguments | — | **Missing** | only `arguments_error` + "must be an object" (`tools.rs:256-274`); the declared schema is never applied. `docs/extensions.md` "ctx.args is validated" means object-shaped, not schema-valid |
| Tool call normalisation (delta → parsed call) | provider `partial.rs` | **Wrong layer** | protocol-independent accumulator inside one vendor crate |
| Tool result handling | `tools.rs` | **Full** | `details` never reaches the model; `terminate` requires unanimity |
| Permission / policy enforcement | `harness-api/src/policy.rs` + `harness-core/src/policy.rs` | **Full** | additive policies, strictest wins, `ask` via interactions, mandatory mode |
| Parallel tool execution | `tools.rs::execute_parallel` | **Full** | preflight in order, run concurrently, results in source order |
| Provider-independent event representation | `harness-api/src/provider.rs:56` | **Full** | `Start`/`Block*`/`ToolCallEnd`/`Done`/`Error`, `Arc<AssistantMessage>` partials |
| Text / reasoning deltas | core consumes; provider decodes | **Contract** | correct split; block bookkeeping is the missing shared piece |
| Usage updates | `harness-api/src/usage.rs` | **Contract** | canonical `Usage` in core; wire mapping per protocol in the provider (correct) |
| Finish reasons | `harness-api/src/message.rs` (`StopReason`) | **Contract** | per-protocol mapping in the provider (correct) |
| Error events | `provider::ProviderError` + `AssistantMessage.error_message` | **Partial** | typed error is flattened to `String` at `loop.rs:1442,1559`, so the typed classifier `is_context_overflow` (`compaction.rs:333`) is unreachable outside its own tests |
| Incomplete / unterminated stream | `loop.rs:1531-1545` + per-decoder guards | **Full (duplicated)** | two wordings for the same condition, in two crates |
| Model descriptor | `harness-api/src/model.rs:282` | **Full** | one normalised type, `provider_metadata:339` escape hatch |
| Model catalog (aggregation) | `harness-api/src/catalog.rs` + `harness-core/src/registry.rs` | **Full** *(uncommitted)* | per-provider status/freshness/error, dedupe, concurrent load |
| Dynamic discovery + refresh | `registry.rs:88-180,267-340` | **Full** | `discover_models` first load, `refresh_models` on demand, 30s cap, keeps old on failure |
| Capability representation | `model.rs:119-260` | **Full** | tri-state; `ConfigurableReasoning` derived from levels |
| Pricing / usage metadata | `usage.rs` | **Full** | every tier `Option`; estimate unavailable if a needed tier is missing |
| Unknown / partial metadata | `Support::Unknown`, `CostClass::Unknown` | **Full** | never coerced to supported/free |
| Provider-specific metadata | `ModelInfo.provider_metadata:339` | **Full** | raw catalog fields preserved |
| Canonical errors | `harness-api/src/error.rs`, `provider.rs::ProviderError` | **Full** | typed, serialisable, `non_exhaustive` |
| Retry policy | provider `protocol/mod.rs:87-165` | **Wrong layer** | generic HTTP retry (3 attempts, 429/5xx, Retry-After cap) unreachable by a second provider |
| Timeout handling | provider clients + core catalog (30s) + compaction summarizer | **Split** | no run-level request timeout: a provider that never yields only stops on user abort |
| Request limits | provider `config.body_limit_bytes` | **Contract** | vendor limit (32 MiB) belongs in the provider |
| Usage normalisation | `usage.rs` per protocol | **Contract** | three wire structs → one `Usage`; correct layer |

**Reading of the matrix:** the core owns every provider-independent
responsibility except JSON-Schema validation (absent) and typed-error retention
(partial). The two "wrong layer" rows are the same defect seen from two angles:
generic *provider-side* machinery lives in a vendor crate.

---

## 3. Extension SDK Audit

The contract is `harness-api`: `HarnessExtension` (`extension.rs:485`),
`ExtensionContext` (`:388`), `ExtensionRegistrar` (`:312`), `Capability` /
`CapabilityKind` (`:249,33`), `Provider` (`provider.rs:235`), `Frontend`
(`extension.rs:557`), `Tool` (`tools.rs:229`), `ToolPolicy` (`policy.rs`),
`Command`, `SkillProvider`, `InteractionHost`.

**Deployment model actually implemented:** a *statically linked Rust library
extension*, registered by the composition binary. `ExtensionHost::new` takes
`Vec<Arc<dyn HarnessExtension>>` (`harness-core/src/extension.rs:380`) and
`main.rs:369-371` calls `.extension(provider).extension(guardrails).extension(frontend)`.
There is no discovery, no `cdylib` loading, no ABI, no external process provider.
`docs/limitations.md:8` states dynamic loading/ABI is deliberately out of scope.

| # | Question | Answer | Evidence |
|---|---|---|---|
| 1 | Third party can implement a provider using only the public API? | **Yes, to compile and test.** | The shipped provider depends only on `harness-api`; core tests register `MockProviderExtension` (`tests/support/mod.rs:426`); provider integration tests implement `ExtensionRegistrar` themselves (`tests/provider_integration.rs:653`) |
| 2 | Without modifying `harness-core`? | **Yes.** | To *ship* it in the binary you edit `own-harness` (composition) — one crate import + one builder line, by design |
| 3 | Compiles independently against a stable SDK? | **Compiles yes; "stable" no.** | `harness-api` is `0.1.0`, path-dependency only, unpublished; no stated SemVer promise, no API version in the manifest, no runtime check |
| 4 | Registration/lifecycle isolated? | **Yes, with one constraint.** | Sequential initialize with a single "active extension" slot (`extension.rs:565-567`), attributed registration, rollback on failure (`:571`), reverse shutdown, reload. *Constraint:* a task that registers after `initialize` returns is rejected (`Registrar::current`, `:120`) — registration is initialisation-only |
| 5 | Dependencies properly separated? | **Yes, mechanically.** | `check.sh:48-65`; provider dev-deps are only dotenvy/tokio/wiremock |
| 6 | Dynamic loading? | **No — static only.** | `ExtensionHost::new` + `main.rs`; documented as out of scope |
| 7 | Config / credentials / secrets abstraction? | **Partial, and unexercised.** | `ExtensionConfig` (`extension.rs:204`) reaches `ExtensionContext.config`; `HarnessBuilder::extension_config` can supply it (`harness.rs:181`) — but the shipped provider and guardrails read the process environment directly (`config.rs:55`, `shell.rs:77`), so the documented seam has no production user. No secret type, no redaction at this boundary (guardrails redacts tool *output* only) |
| 8 | Failures isolated from core and other extensions? | **`Result` failures yes; panics no.** | init/shutdown `Err` → `Failed` + rollback (`extension.rs:452-590`); **no** `catch_unwind` around `initialize`/`shutdown`/`stream`, and the run `JoinHandle` (`loop.rs:1068-1074`) is stored but never awaited → a panic leaves `state.is_streaming = true` and `active = Some(..)` forever |
| 9 | Compatibility / versioning contract? | **Declared, not enforced.** | `ExtensionManifest.version` (`:99`) is informational; `ExtensionStage` models "loaded/failed" but not "incompatible"; only some types are `#[non_exhaustive]` (`Capability`, `CapabilityKind`, `ProviderError`, `HarnessError`); `ProviderEvent`, `ModelInfo`, `ProviderMetadata` are not |
| 10 | Provider deps prevented from leaking into core? | **Yes.** | `check.sh:48` plus the `crates/` grep at `:56` |

**What "compatibility" means here:** because extensions are Rust crates linked
into one binary, the contract *is* the crate's SemVer. A trait-item addition is a
breaking change for every extension; an enum variant on a producer-side type is
harmless but on a consumer-side type is breaking. Today the type system does not
express that distinction and the docs do not state it.

**The four deployment models, distinguished:** (a) *Rust library extension* —
what exists; (b) *statically linked extension* — the same thing from the linker's
point of view, which is why adding one means editing the composition binary;
(c) *dynamically loaded plugin* — absent, and unjustified (§8); (d) *independently
distributed executable/service* — absent, and worth noting as the only model that
would need no binary rebuild at all (plausible later for a local `ollama`-style
provider, at the cost of an IPC contract).

---

## 4. Protocol Reuse Audit

### 4.1 What the provider crate contains (verified)

| Piece | File / symbol | Nature |
|---|---|---|
| SSE decoder | `protocol/mod.rs:97` `open_sse`, `:61` `SseEvent` (`[DONE]` at `:71`) | **generic** |
| SSE → events state machine | `chat.rs:140-206`, `responses.rs:139-176`, `messages.rs:225-264` | generic (3 copies) |
| Retry / backoff / Retry-After | `protocol/mod.rs:87,158`, `provider.rs:429` | **generic HTTP** |
| Error envelope parsing + status table | `error.rs:26,70,76` | **generic HTTP** (two known envelopes; the Anthropic shape is generic) |
| Block accumulation, tool-arg buffering, JSON salvage | `partial.rs:16` `PartialResponse`, `:316` `parse_arguments` | **fully protocol-independent** |
| System-section merge rule | `protocol/mod.rs:24` `merged_sections` | **contract semantics** (documented in `harness-api/src/message.rs:42-44`) |
| Chat Completions body / decode | `chat.rs:25`, `:154` | protocol |
| Responses body / decode | `responses.rs:19`, `:139` | protocol |
| Messages body / decode | `messages.rs:22`, `:225` | protocol, **with vendor quirks** |
| Usage wire structs | `usage.rs:11,50,89` (+ `normalize`/`merge_into`) | protocol (chat/responses are field-identical) |
| Auth (bearer), ZDR header, base URLs | `config.rs`, `provider.rs:218` `request` | **vendor** |
| Catalog fetch/parse, route selection, free-model policy | `catalog.rs`, `provider.rs:396,233` | **vendor** (correct) |

### 4.2 The three-way split the audit recommends (and where each piece belongs)

**A. Harness core (`harness-api`)** — must grow by exactly two pure pieces:
`PartialResponse` (block bookkeeping + argument salvage) and a system-section
projection helper (`current_system_prompt` / `collapse_system_messages` in pi's
terms). Both are pure transformations over `harness-api` types, so no dependency
is added and every provider — including in-tree tests — gets the same block
semantics. `ThinkingContent` also needs an opaque `signature` field for §5-B.

**B. Shared protocol layer (new workspace crate, e.g. `provider-protocols`)** —
SSE stream + `[DONE]`, retry/backoff/Retry-After, HTTP status → `ProviderError`
classification, and the three wire adapters (encode body, decode stream) behind
a small per-vendor parameter struct:

```rust
pub struct VendorProfile {
    pub chat_path: &'static str,        // "/chat/completions"
    pub messages_path: &'static str,    // "/v1/messages"
    pub api_version: Option<(&'static str, &'static str)>, // ("anthropic-version", …)
    pub quirks: Quirks,                 // reasoning headers, thinking shape, fallback caps
}
```

Depends on `harness-api`, `serde_json`, `futures-core`, `reqwest`,
`eventsource-stream`. **Never** on `harness-core`. `check.sh` gets two more
`assert_absent` lines. This is the layer pi calls `packages/ai/src/api/` and
Vercel calls `@ai-sdk/provider-utils`.

**C. Provider extension** — keeps auth, base URL, headers, catalog discovery,
model→protocol routing, request-length limit, cost policy, vendor quirks table.
It shrinks from ~4.6k to roughly 1.5k lines and becomes what its own module doc
already claims: "vendor facts".

### 4.3 What must *not* move

Do not move per-vendor facts into the core or the shared layer: the `:free`
suffix rule, `CMD_ALLOW_PAID`, ZDR, the 32 MiB body cap, `anthropic-version`
value, `adaptive_thinking` model markers (`messages.rs:173-190`), fallback
context window / max output constants. `docs/architecture.md:327-330`
("Providers own their protocol") is right about vendor facts and wrong — as a
statement of intent — about the *protocol*; the two are different axes.

---

## 5. Provider Independence Assessment

### Scenario A — a new OpenAI-compatible provider (`/chat/completions`, API key, own catalog)

* **Reusable today:** the contract itself, the registry/catalog, `/model`, the
  TUI, `CompletionRequest`. **Nothing of the protocol.**
* **Missing:** a shared chat-completions adapter. `chat.rs` (596 lines) +
  `partial.rs` (430) + `open_sse`/retry (~120) + usage (~90) would be copied.
* **Required changes:** new crate, one line in `main.rs`, `check.sh` line, docs.
  Core: **none**.
* **Complexity:** low code risk, ~1.5k lines of duplication.

### Scenario B — an Anthropic provider (Messages, streaming, tools, thinking)

* **Reusable today:** `messages.rs` exists but is entangled with the gateway: the
  base path (`/provider` + `/v1/messages`, `config.rs:81`), the `anthropic-version`
  header (`config.rs:27`), and `apply_thinking`'s Claude-version markers.
* **Missing / broken:** (1) the adapter is not extractable without the parameter
  struct above; (2) **thinking blocks are not replayed** — `body()`
  (`messages.rs:76-86`) emits only `text` and `tool_use` for an assistant turn, and
  the decoder drops `signature_delta` (`:385-390`); `ThinkingContent`
  (`content.rs:29`) has no signature field. *Verified in code.* **Inference:** with
  extended thinking enabled, Anthropic requires the assistant's thinking blocks to
  be returned when a tool result is sent, so this path likely fails on a real
  Claude tool loop. The Messages route has no live Claude coverage
  (`docs/limitations.md:44-51`), which is why it has not surfaced.
* **Required changes:** extract adapter + parameterise version/paths + add
  signature round-trip (API field + encoder + decoder). Core: **none** beyond the
  `ThinkingContent` field.
* **Complexity:** medium; the protocol is already 90% written.

### Scenario C — ChatGPT-specific auth and transport (OAuth, not API key)

* **Reusable today:** the Responses adapter (`responses.rs`) is the transport;
  the registry, catalog and UI need nothing.
* **Missing:** no credential abstraction of any kind — `ExtensionConfig` exists but
  is unused (§3.7), there is no token store, no refresh hook, no `/login`
  equivalent. pi treats provider authentication as a first-class capability
  (login flow, token refresh, `auth.json`, UI-neutral callbacks — *Custom
  Providers*, "Provide authentication").
* **Required changes:** none in the core; the extension implements device-code /
  refresh and its own token file. This **works**, but every future OAuth provider
  re-invents it, and secrets handling has no shared convention (no redaction, no
  file-mode guidance).
* **Complexity:** medium-high in the extension, low in architecture. Core
  modifications: **none**. Recommended: a documented credential convention and use
  of `ExtensionConfig`, not a new core subsystem.

### Scenario D — OpenCode Go (own discovery, capabilities, possibly own protocol)

* **Reusable today:** catalog/registry/capability/freshness, `ApiFormat::Other`
  (`model.rs:45`) keeps a novel protocol out of the core, frontend picker.
* **Missing:** if the protocol is novel, `PartialResponse` (block semantics) and
  the retry/SSE layer are the only reusable pieces — and today they are not
  reachable. There is also no per-call provider-options channel
  (`CompletionRequest` is fixed: model/messages/tools/thinking/max_output/session),
  so provider-specific request parameters can only come from the extension's own
  config.
* **Required changes:** core **none**; a new adapter; move `PartialResponse` to
  the shared layer first or copy it again.
* **Complexity:** medium; same duplication tax as A.

**Summary:** three of four scenarios require **zero core changes**, which is the
central architectural claim and it holds. What they all require is protocol code
that the repository cannot yet share.

---

## 6. Coupling and Duplication Findings

Severity: **H** blocks clean multi-provider growth · **M** real defect, contained ·
**L** hygiene.

| # | Sev | Finding | Evidence | Verified |
|---|---|---|---|---|
| F1 | **H** | Protocol-independent machinery lives in the vendor crate: block accumulator, SSE event, retry, error classification, section merge | `partial.rs:16,316`; `protocol/mod.rs:24,61,87,97`; `error.rs:26,70,76` | code |
| F2 | **H** | Vendor constants inside protocol code: base path `/v1/messages` under a `/provider` base, hardcoded `anthropic-version: 2023-06-01`, Claude-version marker table, hardcoded `8_192` fallback | `config.rs:27,80-81`; `catalog.rs:227-245,160-172`; `messages.rs:113,154,173-190` | code |
| F3 | **H** | Three near-identical prompt-assembly loops (sections drained into the first system message; later system messages diverge: chat appends to every system message, Messages folds them into user turns, Responses into `instructions` + input system). Divergence here silently drops or duplicates tool guidance | `chat.rs:25-56`; `messages.rs:22-74`; `responses.rs:19-50`; rule in `harness-api/src/message.rs:42-44` | code |
| F4 | **H** | Thinking blocks cannot round-trip: no `signature` field, decoder ignores `signature_delta`, encoder omits thinking entirely | `content.rs:29`; `messages.rs:76-86,385-390` | code; API requirement = **inference** |
| F5 | **H** | Provider panic wedges the runtime: run future spawned, handle stored, never awaited; no `catch_unwind` around `initialize` or the stream loop; `is_streaming`/`active` never cleared | `loop.rs:1068-1074`; `extension.rs:452-590`; only tools (`tools.rs:372`) and commands (`harness.rs:1392`) are guarded | code |
| F6 | **M** | Typed provider errors are flattened to `String`, making the typed classifier dead and recovery driven by English text matching | `loop.rs:1442,1559`; `is_context_overflow` used only in tests (`compaction.rs:333,509`); overflow path matches text (`loop.rs:643`) | code |
| F7 | **M** | Two catalog caches with the same fields, and "keep first duplicate id" implemented twice | `provider.rs:36-62` + `refresh_catalog:183` vs `registry.rs:36-42,185-200`; `catalog.rs:450-460` vs `registry.rs:186` | code |
| F8 | **M** | Inconsistent transient-failure policy inside one provider: stream retries 3× with backoff, catalog fetch does not retry | `protocol/mod.rs:87` vs `provider.rs:396-424` | code |
| F9 | **L** | `RawPricing::is_all_zero/is_priced` re-implement `ModelPricing::is_all_zero/is_priced` | `catalog.rs:300-317` vs `usage.rs:240-255` | code |
| F10 | **L** | Inconsistent unknown-modelling: `cache_read: 0` when unreported, while `cache_write`/`reasoning` are `Option` | `usage.rs:107-157` | code |
| F11 | **M** | `ExtensionConfig` is threaded end-to-end but no shipped extension reads it; credentials are env-only and there is no secret convention | `extension.rs:204`; `harness.rs:181`; `config.rs:55`; `guardrails/shell.rs:77` | code |
| F12 | **M** | No JSON-Schema validation of tool arguments; "validated" means "is an object" | `tools.rs:256-274`; schema only ever serialised to the model (`state.rs:302`) | code |
| F13 | **L** | `ApiFormat` names three protocols but is open via `Other(String)`; no core branch on it | `model.rs:24-46`; only `Other("unknown")` in `loop.rs:1132` | code |
| F14 | **M** | No channel for per-call provider-specific parameters (temperature, `tool_choice`, cache control, vendor extensions) | `provider.rs:34-50` | code |
| F15 | **L** | `harness-api` inherits tokio's full workspace feature set (rt-multi-thread, macros, signal, process) although it only needs `sync`; contradicts `docs/architecture.md:7` "tokio (channels only)" | `crates/harness-api/Cargo.toml:16`; workspace tokio features | code |
| F16 | **M** | Docs drift: `architecture.md:261` and `limitations.md:113-114` say `AGENTS.md` is read at startup and `/reload` does not re-read it, but `InstructionSections::sections()` re-discovers on every call and reload refreshes sections | `app/own-harness/src/instructions.rs:254-284`; `harness.rs:refresh_prompt_sections` | code |
| F17 | **L** | With several providers, startup default is "first registration wins"; no user-level default-provider preference | `registry.rs:347-370` | code |
| F18 | **L** | Partial snapshots clone the whole assistant message per delta; cost grows quadratically with response length (unmeasured) | `partial.rs:69-71` (`snapshot()` per `BlockDelta`) | **inference** |

**Not found (verified):** no provider name or wire constant in `crates/` outside
doc comments and test fixtures; no `reqwest`/`eventsource` anywhere in
`harness-api`/`harness-core`; no extension depending on the core; no circular
edges; no duplicated SSE consumer outside the provider (the marketplace shells out
to `npx skills`, `app/own-harness/src/marketplace.rs`).

**Abstractions that are more generic than needed:** `CapabilityKind`'s reserved
variants (storage/context/middleware/observability) are inert; `Provider`'s
two-phase `discover_models`/`refresh_models` is one phase more than strictly needed
but is justified by the live catalog; `FrontendApi` is a 30-method trait with
defaults (acceptable — frontends implement one method but inherit the contract).

---

## 7. Testing Gaps

Existing coverage is genuinely good for a single provider: 9 catalog tests
(`tests/model_catalog.rs`), lifecycle/rollback/reload (`extension_host.rs`,
`reload.rs`, `zero_extensions.rs`), event ordering, abort, tool capability, 90
provider tests (59 unit + 30 wiremock integration + live smoke), and the boundary
assertions in `check.sh`.

| Property | Verdict | Evidence | Gap |
|---|---|---|---|
| Provider registers without core changes | **proven** | `model_catalog.rs:386`; `support/mod.rs:426`; `provider_integration.rs:653` | — |
| Provider fails independently | **partial** | init: `extension_host.rs:69`; catalog: `model_catalog.rs:253` | no test where A's *stream* fails and B keeps serving |
| Multiple providers coexist | **partial** | registry only: `model_catalog.rs:140,253,274` | **no Harness-level two-provider test**: no `set_model` across providers, no run routed to the second |
| Catalogs refresh independently | **partial** | `model_catalog.rs:213,290,386` | no "refresh A, assert B untouched" test |
| Unknown capabilities safe | **partial** | `model.rs:477`; provider `catalog.rs:552` | no consumer-side test; the core never reads capabilities |
| Different protocols → identical canonical events | **absent** | per-protocol fixtures only (`provider_integration.rs:212,309,349`) | **the central claim is untested**; no shared expected event sequence |
| Tool calls consistent across protocols | **partial** | per-protocol decoders; `partial.rs:372,381`; `tools.rs:365` | never compared across protocols |
| Provider errors don't leak | **partial** | `event_order.rs:119` (Auth); `error.rs:151,206` (classification) | no core test for RateLimited/PermissionDenied/ZdrUnavailable flattening; no test that variants stay distinguishable |
| Extensions testable independently | **proven** | provider tests import only the crate + `harness-api`; `check.sh:62-65` | — |
| Lifecycle: rollback, reload, duplicates, zero | **proven** | `extension_host.rs:101,126`; `reload.rs:179-357`; `tool_capability.rs:287`; `zero_extensions.rs:7,30` | — |

**Missing tests that would expose architectural problems**

1. **Cross-protocol equivalence (highest value).** One logical response — reasoning,
   text, one tool call with split arguments, usage, terminal reason — encoded as
   three protocol fixtures; assert the canonical `ProviderEvent` sequences are
   equal (modulo block indices). This is the test that would have caught every
   divergence in F3/F4 and any future adapter.
2. **Two providers in one Harness.** Register two provider extensions, assert the
   picker lists both, `set_model` routes a run to the second, a catalog refresh of
   one leaves the other's status and models untouched, and A's `stream` error does
   not disturb B.
3. **Provider panic isolation.** A mock provider whose `stream` panics (and one
   whose `initialize` panics) must leave the harness usable: run ends as an error,
   `is_running() == false`, a second prompt works. Currently impossible to pass.
4. **Provider failure typing.** A 429/403/413 from the mock provider must yield
   distinguishable, machine-readable state (today only text).
5. **Extended-thinking replay** (golden request body for an Anthropic tool loop).
6. **Credential/config injection** through `ExtensionConfig`, proving the seam
   works before a second provider relies on it.
7. **Cross-provider session handoff** — a session written by A resumed under B
   (pi lists this explicitly for provider authors; our docs do not).

---

## 8. Recommended Target Architecture

```
                    ┌──────────────────────────────────────┐
                    │             harness-api              │
                    │  contract + PartialResponse +        │
                    │  system-section projection +         │
                    │  ThinkingContent.signature           │
                    └────────▲───────────────▲─────────────┘
                             │               │
        ┌────────────────────┴────┐   ┌──────┴──────────────────────┐
        │  provider-protocols     │   │        harness-core         │
        │  (NEW, shared)          │   │  loop · tools · registry    │
        │  sse · retry · errors   │   │  compaction · sessions      │
        │  chat · responses ·     │   │  NO HTTP, NO protocol       │
        │  messages adapters      │   └──────────────▲──────────────┘
        │  parameterised by       │                  │
        │  VendorProfile          │                  │
        └────────▲────────────────┘                  │
                 │                                   │
   ┌─────────────┴──────────────┐   ┌────────────────┴───────────────┐
   │ command-code-provider      │   │ guardrails · frontends · tools │
   │ auth · base URLs · catalog │   └────────────────────────────────┘
   │ route · cost · quirks      │
   └─────────────▲──────────────┘
                 │
   ┌─────────────┴────────────────────────────────────────────────────┐
   │ openai-compatible · anthropic · gemini · opencode   (future)     │
   │ small crates: vendor facts + a protocol adapter name             │
   └──────────────────────────────────────────────────────────────────┘
                 │
        ┌────────┴─────────┐
        │ own-harness (bin) │
        └──────────────────┘
```

Rules the target keeps (do not weaken):

* `harness-core` stays free of HTTP, protocol and vendor knowledge; the
  `check.sh` assertions extend to the new crate (`assert_absent
  provider-protocols harness-core agent-tui guardrails`).
* `provider-protocols` depends on `harness-api` only. It is a *library*, not a
  registry: providers import the adapter they need and pass their profile.
* Vendor policy (cost, ZDR, `:free`, 32 MiB, auth) never leaves the vendor crate.
* `harness-api` gains only pure data transformations; it never gains `reqwest`.

Rejected alternatives:

* **Move all protocol code into `harness-core`.** Violates the brief's own rule
  ("do not recommend moving provider-specific code into the core") and forces
  `reqwest` into the runtime — `check.sh:48` exists precisely to prevent that.
* **Make the provider crate the shared library.** Technically importable (only
  `harness-core`/UI are forbidden), but it carries vendor config, env names and
  cost policy; a second vendor would inherit Command Code's semantics. This is how
  the current defect would become load-bearing.
* **Dynamic plugin loading.** Not justified here: Rust layout is explicitly
  unstable across compilations, `abi_stable` needs FFI-safe boundary types and
  supports no unloading, async streams and rich error enums cannot cross a stable
  ABI without callbacks, and compile-time composition already gives failure
  isolation and reload. Keep it out of scope, as `docs/limitations.md:8` does.

---

## 9. Prioritized Recommendations

**No P0 architectural blocker exists.** Nothing in the current design prevents a
second, third or fourth provider from being added without touching the core; the
cost is duplication and failure-isolation debt, not a structural wall. This is the
audit's most important positive finding, and it is why the list starts at P1.

### P1 — before the next provider is written

> **Status (implemented).** R1 landed in two steps: `PartialResponse`,
> `parse_tool_arguments`, `merged_sections` and `NOT_TERMINATED` moved to
> `harness-api`; SSE, retry, the error table, the three usage shapes, the JSON
> field readers and the reasoning-effort helper moved to the new
> `crates/provider-protocols`. The provider crate dropped from 5.9k to 4.9k lines
> and from 14 dependencies to 10. The three adapters stay in the vendor crate
> until a second provider needs them (phase C below), which is the step that makes
> `VendorProfile` meaningful rather than speculative.
>
> **R1. Extract a shared protocol layer.**
*Problem:* every new adapter re-implements SSE, retry, error classification,
message encoding and block accumulation (F1, F2, F3).
*Evidence:* `partial.rs`, `protocol/mod.rs`, `error.rs`, three `body()` functions;
pi: *"delegating request conversion and streaming to an existing API
implementation … is safer than copying a stream implementation"*.
*Solution:* new `provider-protocols` workspace crate (§8); move `PartialResponse`
and the section-projection helper into `harness-api`; parameterise the three
adapters with `VendorProfile`.
*Benefit:* a new provider becomes ~300–600 lines of vendor facts; protocol fixes
land once; makes the cross-protocol equivalence test meaningful.
*Files:* new `crates/provider-protocols/**`; `harness-api/src/{lib,content,message}.rs`;
provider `src/{protocol/*,partial.rs,provider.rs,error.rs,usage.rs}`; `Cargo.toml`;
`scripts/check.sh`; `docs/{architecture,extensions,pi-mapping}.md`.
*Breaking:* no public API removal; `harness-api` grows additive items.

**R2. Isolate extension panics and guarantee run settlement.**
*Problem:* a panic in `initialize` takes the process down; a panic in a provider
stream leaves the runtime permanently "running" (F5).
*Evidence:* `loop.rs:1068-1074` (handle stored, never awaited), no `catch_unwind`
in `extension.rs:452-590` or around the stream loop.
*Solution:* (a) a `RunGuard` whose `Drop` clears `active`, `is_streaming`,
`pending_tool_calls` and flips `idle`, so *any* exit path unwedges; (b) await the
run handle in `wait_for_idle`/shutdown, or spawn with a supervisor task that
records the panic as a failed run; (c) `catch_unwind` around `initialize`/
`shutdown` and convert to `ExtensionStage::Failed`; (d) an optional first-event
timeout in `RuntimeSettings` so a never-yielding provider fails instead of hanging.
*Benefit:* a buggy third-party provider cannot brick the session; failure isolation
becomes true for all failure modes, not just `Err`.
*Files:* `harness-core/src/loop.rs`, `extension.rs`, `harness.rs`.
*Breaking:* no.

**R3. Round-trip reasoning signatures.**
*Problem:* Anthropic (and Gemini `thoughtSignature`) thinking cannot be replayed;
the Messages encoder drops it (F4).
*Solution:* `ThinkingContent.signature: Option<String>` (serde default), decoder
captures `signature_delta`, Messages encoder emits `thinking`/`redacted_thinking`
blocks with signatures; golden test for an extended-thinking tool loop.
*Benefit:* Scenarios B/C work with reasoning models; a latent live-only failure
becomes a tested invariant.
*Files:* `harness-api/src/content.rs`; provider `protocol/messages.rs` (+ tests).
*Breaking:* additive field; struct-literal construction sites need updating.

**R4. Prove multi-provider operation in the core tests.**
*Problem:* coexistence is proven only at registry level; nothing exercises
selection/streaming across providers or per-provider refresh (§7).
*Solution:* two-provider Harness test + selective-refresh test + cross-protocol
equivalence test (which also locks R1's contract).
*Files:* `crates/harness-core/tests/model_catalog.rs`, new
`tests/multi_provider.rs`, `tests/protocol_equivalence.rs`, `support/mod.rs`.
*Breaking:* no.

**R5. Make configuration and credentials a used contract.**
*Problem:* `ExtensionConfig` is a documented seam with no production user; every
credential is an ad-hoc env var (F11), which makes ChatGPT-style OAuth a
ground-up build per provider.
*Solution:* provider reads `context.config` first, env second, with documented
precedence; a short "credentials" convention in `docs/extensions.md` (0600 file
under the harness config dir, never logged, redaction note); optionally a tiny
`harness-api` helper for "config → env" resolution — no secret store in the core.
*Files:* provider `config.rs`/`lib.rs`; `app/own-harness/src/main.rs`;
`docs/extensions.md`.
*Breaking:* no (env fallback preserves behaviour).

### P2 — before the provider count exceeds ~3

**R6. Keep the typed provider error on the failed message.**
*Problem:* flattening to `String` kills `is_context_overflow` and hides retry/auth
semantics (F6).
*Solution:* an optional `error_kind`/serde-tagged slot on `AssistantMessage` (or a
cloned `ProviderError`) populated by `failure_message`, with `is_context_overflow`
used again for overflow recovery; snapshots expose it read-only.
*Files:* `harness-api/src/message.rs`; `harness-core/src/loop.rs`.
*Breaking:* additive field.

**R7. One prompt-projection helper; one section rule.**
*Problem:* three assembly loops for the same contract rule (F3).
*Solution:* a `harness-api` helper `project_system(messages) -> {instructions,
extra_system, turns}`, used by all adapters; test that a tool-section replacement
appears once per request across all three protocols.
*Files:* `harness-api/src/message.rs` (new fn); adapters.
*Breaking:* no.

**R8. Unify catalog caching ownership.**
*Problem:* two caches and two duplicate-id policies (F7); catalog fetch has a
different retry policy from streaming (F8).
*Solution:* the provider keeps only the route index + `fetched_at`; the registry
stays the single model cache; route the catalog fetch through the same retry helper.
*Files:* provider `provider.rs`/`catalog.rs`; possibly none in core.
*Breaking:* no.

**R9. Decide the versioning contract and write it down.**
*Problem:* the manifest version is decorative; `#[non_exhaustive]` is inconsistent
(§3.9).
*Solution:* a "Compatibility" section in `docs/extensions.md`: the contract is
`harness-api` SemVer; adding a defaulted trait item is minor; adding a trait item
without a default, or a variant to a consumer-matched enum, is major; provider-side
enums marked `#[non_exhaustive]` so consumers can extend their matching. Optionally
an `api_version` in `ProviderMetadata` for frontends to display.
*Files:* docs; `harness-api` attributes.
*Breaking:* marking enums `non_exhaustive` is breaking for exhaustive matches
inside the repo (small, compile-time).

**R10. Correct the documented behaviour.**
*Problem:* F16 — two docs say `/reload` does not re-read `AGENTS.md`; it does.
`docs/extensions.md` §4 also lists an outdated `FrontendApi` surface (no skills,
sessions, compaction, commands, marketplace).
*Solution:* update `architecture.md:261`, `limitations.md:113-114`,
`extensions.md` §4; re-check test counts in `docs/report.md`/`testing.md` after the
catalog work lands.
*Files:* docs only.
*Breaking:* no.

### P3 — worthwhile, can wait

**R11.** Single-source the pricing predicates (`RawPricing` → `ModelPricing`, F9)
and make `cache_read` an `Option` for symmetry (F10) — small, wide-blast-radius
type change.
**R12.** Document (or validate) tool-argument JSON Schema (F12). A schema-validating
gateway is a per-call cost; at minimum, stop calling the current check "validated".
**R13.** Add a per-call provider-options map to `CompletionRequest` **only when** a
frontend needs to control sampling (F14). Prefer extension config until then.
**R14.** Narrow `harness-api`'s tokio features to `sync` (F15).
**R15.** Consider a user-level default-provider preference for multi-provider
setups (F17).
**R16.** Measure the per-delta snapshot clone (F18) before optimising; if it
matters, carry a delta-only view alongside the Arc snapshot.

---

## 10. Final Verdict

1. **Is the current harness genuinely provider-agnostic?**
   **Yes, at the core.** `harness-core` holds no protocol, endpoint, header or
   vendor name; it reaches a model only through `dyn Provider`
   (`registry.rs:372`) and consumes only normalised events. This is enforced by
   `scripts/check.sh`, not merely documented. The caveat is the *binary*: it
   constructs one specific provider and refuses to start without `CMD_API_KEY`
   (`main.rs:346-356`) — a composition decision, not a core coupling.

2. **Can third parties implement providers without modifying the core?**
   **Yes — with one edit outside the core.** A provider crate compiles and is
   tested against `harness-api` alone (proven by the shipped provider and by the
   core's mock). Registering it in the shipped application requires editing
   `own-harness` (one import, one builder line), because extensions are statically
   linked. There is no discovery mechanism and no dynamic loading; that is a
   deliberate, documented scope decision (`limitations.md:8`).

3. **Is protocol implementation reusable across extensions?**
   **No.** This is the one clear architectural failure. The three adapters, SSE
   parsing, retry/backoff, error-envelope classification and the block accumulator
   are all generic, all correct, and all confined to
   `extensions/command-code-provider-no-official`. A second vendor on an existing
   protocol must copy 1.3–1.9k lines — the exact anti-pattern pi's provider guide
   warns against.

4. **Is there unnecessary duplication?**
   **Yes, but concentrated.** Cross-crate duplication is essentially zero today
   (SSE, retry, error mapping each have exactly one implementation). The
   duplication risk is entirely *prospective* (F1) plus a few small, real
   redundancies: two catalog caches and two dedupe policies (F7), pricing
   predicates twice (F9), three prompt-assembly loops (F3), two wordings for
   "stream ended early". Internal to the provider the three decoders already share
   `PartialResponse`, which is good design — it is simply in the wrong crate.

5. **What must be fixed before ChatGPT and OpenCode Go?**
   In order: (i) the shared protocol layer **R1** — without it every new provider
   forks the protocol; (ii) panic/settlement isolation **R2** — a third-party
   provider must not be able to wedge the session; (iii) reasoning-signature
   round-trip **R3** — required by Anthropic-family and Gemini reasoning models,
   and already missing on the Messages path; (iv) multi-provider and
   cross-protocol tests **R4** so the invariants are enforced rather than assumed;
   (v) the config/credential seam **R5** for OAuth-style providers. None of these
   requires a core architectural redesign.

6. **What should remain unchanged?**
   * `harness-core` never learning HTTP, SSE or a vendor (`check.sh:48`).
   * `Provider` as a small, protocol-free trait with `Arc<AssistantMessage>`
     partials and one terminal `Done`/`Error`.
   * `ModelInfo` as the single descriptor with tri-state capabilities, optional
     pricing, `provider_metadata`, and `ApiFormat::Other` as the escape hatch.
   * The registry as the single catalog authority: per-provider status, freshness,
     last error, keep-stale-on-failure, dedupe.
   * Additive policy merge (`deny > ask > allow`) and the mandatory gateway.
   * "Unavailable is not zero" (credits, cost, cache-write, reasoning).
   * Static linking, compile-time composition, no ABI — provided R1 exists.
   * The extension lifecycle: sequential init, attributed registration, rollback,
     reverse shutdown, reload-without-code-reload.

---

## External Architectural Benchmark

### pi (`earendil-works/pi`)

*Sources:* <https://docs.pi.dev/latest/custom-provider>;
<https://github.com/earendil-works/pi> (`packages/ai/README.md`,
`packages/ai/src/types.ts`, `packages/ai/src/api/`, `packages/ai/src/providers/`,
`packages/agent/src/agent-loop.ts`).

* **Worth adopting.** pi splits *protocol* from *vendor*: `packages/ai/src/api/<protocol>.ts`
  implements a wire protocol; `src/providers/<vendor>.ts` supplies id, base URL,
  auth, catalog and compat flags. A model carries an `api` discriminator, so
  `deepseek` reuses `openai-completions` rather than re-implementing HTTP. Its
  provider guide is explicit: *"Reuse a supported streaming API … The provider can
  still customize authentication, base URLs, headers, model filtering, and
  discovery while delegating request conversion and streaming to an existing API
  implementation. This is safer than copying a stream implementation because it
  preserves Pi's message conversion, tool handling, usage accounting,
  cancellation, and compatibility behavior."* This is precisely R1.
* pi also has a **"choose the smallest integration"** ladder (`models.json`
  endpoint → header/base-URL override → dynamic discovery → OAuth → custom stream).
  Our harness jumps from "one hardcoded provider" to "write a crate"; a
  config-driven compatible-endpoint path (base URL + key + catalog) would cover
  Scenario A with no code at all. Worth adopting as a P2/P3 idea.
* **Unsuitable.** Generated model catalogs (`models.generated.ts`) — this harness
  fetches a live catalog, which is better for an unofficial gateway. No dynamic
  loading either (TS modules compiled in).
* **Already better/different here.** Transcript-as-source-of-truth for the prompt
  and tool loadout (`SystemMessage.tools_added/removed` + named sections) matches
  pi's `getCurrentSystemPrompt`/`getCurrentTools` model and is verified in the Rust
  loop; our tri-state capability/pricing model is stricter than pi's zero-defaulted
  cost fields.
* **Remaining gap.** pi ships `collapseSystemMessages(context)` as a platform
  helper for exactly the rule our adapters re-implement three times (F3).

### Vercel AI SDK (`vercel/ai`)

*Sources:* <https://github.com/vercel/ai/blob/HEAD/contributing/provider-architecture.md>;
`architecture/provider-abstraction.md`; `packages/provider/src/language-model/v*/`;
`packages/provider-utils/`. (Version note: main is now `LanguageModelV4`; V2 was
the AI SDK 5 generation.)

* **Worth adopting.** The three-layer split: `ai` (runtime) → `@ai-sdk/provider`
  (types only) + `@ai-sdk/provider-utils` (shared runtime: `postJsonToApi`, SSE
  response handling, `StreamingToolCallTracker`) → per-vendor packages
  (`@ai-sdk/openai`). Stream parts (`text`, `reasoning`, `tool-input-*`, `finish`,
  `error`) are normalised in the shared layer. This is the cleanest statement of
  the target crate layout in §8.
* **Unsuitable.** `specificationVersion` with structural typing and forward
  adaptation between v2/v3/v4 — cheap in TypeScript, impossible to mirror in Rust
  without per-version adapters. Do not imitate it.
* **Already better/different here.** Our provider contract is narrower (one
  `stream`, no separate `doGenerate`), and the catalog/registry with per-provider
  freshness has no direct AI SDK analogue.
* **Remaining gap.** SSE parsing and tool-argument accumulation are shared there
  and vendor-local here.

### OpenAI API

*Sources:* Chat Completions vs Responses guides;
<https://developers.openai.com/api/docs/guides/migrate-to-responses>.

* **Worth adopting.** Treat the two dialects as two adapters over one vendor
  profile, which the current crate already does (`Route`, `chat.rs`,
  `responses.rs`). Chat Completions streams unnamed chunks with
  `delta.tool_calls[].function.arguments` fragments and reports usage only with
  `stream_options.include_usage` (final chunk with `choices: []`); Responses uses
  named semantic events (`response.output_text.delta`,
  `response.function_call_arguments.delta`, `response.completed`). OpenAI states
  Responses is *"recommended for all new projects"* while Chat Completions remains
  supported.
* **Unsuitable.** Responses statefulness (`previous_response_id`) and built-in
  tools conflict with a stateless text-in/text-out runtime; do not model them.
* **Already better/different here.** The Chat decoder tolerates the gateway's
  non-standard `delta.reasoning` and unsolicited usage chunk (`chat.rs:216-232`) —
  vendor facts correctly kept in the vendor.
* **Remaining gap.** A vendor reusing `/chat/completions` still cannot reuse
  `chat.rs`.

### Anthropic Messages API

*Sources:* <https://platform.claude.com/docs/en/build-with-claude/streaming>
(event names, `input_json_delta`, `signature_delta`, required `anthropic-version`).

* **Worth adopting.** The index-based block model maps almost 1:1 onto
  `ProviderEvent`; the decoder already uses it (`messages.rs:299-400`).
* **Unsuitable.** Nothing material.
* **Already better/different here.** Thinking-shape selection (`adaptive` vs
  budget, with room for the answer) is a genuinely careful vendor quirk
  (`messages.rs:145-190`), correctly outside any shared layer.
* **Remaining gap — the important one.** `signature_delta` has no representation:
  `ThinkingContent` carries only `thinking` + `redacted`, and the assistant chunk
  of `body()` emits only `text`/`tool_use`. Replaying an extended-thinking tool
  loop faithfully therefore does not work (F4, R3). *Inference:* Anthropic
  requires the thinking blocks (with signatures) to be returned when continuing a
  tool-use turn; this could not be verified live here because the Messages route
  has no Claude-model coverage (`docs/limitations.md:44-51`).

### Google Gemini API

*Sources:* <https://ai.google.dev/api/generate-content>;
<https://ai.google.dev/gemini-api/docs/streaming> (interaction-based streaming).

* **Worth adopting.** `ApiFormat::Other` already keeps a novel protocol out of the
  core; `thoughtSignature` is the same opaque-signature problem as Anthropic and
  strengthens R3's case as a general feature, not an Anthropic special case.
* **Unsuitable.** The newer Interactions API couples state
  (`previous_interaction_id`) and a different transport; the legacy
  `:streamGenerateContent?alt=sse` is stateless and closer to this runtime. Adding
  either is a *protocol* project, not a vendor project — exactly why R1 pays off.
* **Already better/different here.** Nothing in the core assumes block indices
  from the wire; a Gemini adapter can synthesise them in the accumulator.
* **Remaining gap.** No shared accumulator/SSE layer to build on.

### Rust ecosystem

*Sources:* <https://blog.rust-lang.org/2023/12/21/async-fn-rpit-in-traits/>;
<https://doc.rust-lang.org/cargo/reference/semver.html>;
<https://doc.rust-lang.org/reference/type-layout.html>; `abi_stable` / `stabby` /
`libloading` documentation.

* **Worth adopting.** Keep `async_trait` while the runtime stores
  `Arc<dyn Provider>`: async-fn-in-trait is stable but not dyn-compatible, so the
  current design is the correct one. Version the contract by SemVer and state it
  (R9).
* **Unsuitable / why static composition is right.** `libloading` only resolves
  `unsafe extern "C"` symbols and type-checks nothing; `abi_stable` requires every
  boundary type to be FFI-safe, supports no unloading, and still needs a
  hand-versioned ABI; async streams and rich `enum` errors do not cross a stable
  ABI without callbacks. Rust layout is explicitly unstable across compilations.
  A plugin system would buy nothing this project needs.
* **Already better/different here.** The compile-time extension model plus
  `check.sh`'s tree assertions gives stronger guarantees than a runtime plugin
  boundary, with none of the ABI risk.
* **Remaining gap.** No written compatibility policy (R9).

### What could not be verified

* No live Anthropic/Gemini/OAuth provider exists here; Scenario B/C behaviour is
  reasoned from code plus vendor documentation, not executed.
* F18's performance impact is unmeasured.
* The catalog layer (`harness-api/src/catalog.rs`, `tests/model_catalog.rs`) is
  uncommitted work by another session; its presence in a release is not confirmed.
* Third-party implementability is proven by in-repo fixtures (mock provider,
  guardrails tool/policy), not by an external author.
