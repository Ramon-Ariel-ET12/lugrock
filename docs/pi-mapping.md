# Pi → Rust mapping

Every row below was read from the installed sources
(`@earendil-works/pi-agent-core@1.6.1`, `@earendil-works/pi-ai@1.6.1`), not
inferred from documentation. Files: `dist/agent.js`, `dist/agent-loop.js`,
`dist/types.js`/`types.d.ts`, `pi-ai/dist/types.d.ts`,
`pi-ai/dist/utils/estimate.js`.

## Observable state

| Pi (`AgentState`) | Rust (`AgentSnapshot`) | Note |
|---|---|---|
| `systemPrompt` (read-only, replayed) | `system_prompt: String` | replayed from the transcript's system messages |
| `model` | `model: Option<ModelInfo>` | `None` until a provider registers a model |
| `thinkingLevel` | `thinking_level: ThinkingLevel` | same seven levels, `xhigh`/`max` included |
| `tools` (get/set, copied on assign) | `tools: Vec<ToolDescriptor>` in snapshots, `set_tools` on the runtime | assigning copies the array; extensions compose the set and a reload recomposes it |
| `messages` (get/set, copied on assign) | `messages: Arc<Vec<Message>>` | `Arc::make_mut` copies only on write |
| `isStreaming` | `status` + internal `is_streaming` | stays true until the run settles |
| `streamingMessage` | `streaming_message: Option<Arc<AssistantMessage>>` | set on `message_start`, cleared on `message_end` |
| `pendingToolCalls: Set<string>` | `pending_tool_calls: Vec<PendingToolCall>` | ids plus tool names and start times |
| `errorMessage` | `error_message: Option<String>` | set from a failed/aborted `turn_end` |
| — (Pi computes in the app layer) | `usage: UsageTotals`, `context: ContextUsage`, `credits`, `queues`, `extensions`, `run_id`, `turn_index` | runtime metadata the brief asks for |

Status derivation (a frontend convenience, not new semantics):
`pending_tool_calls > 0 → ExecutingTools`, else `is_streaming → Streaming`,
else `error_message.is_some() → Error`, else `Idle`.

## Events

| Pi (`AgentEvent`) | Rust (`AgentEvent`) |
|---|---|
| `agent_start` | `AgentStart { run_id }` |
| `agent_end { messages }` | `AgentEnd { run_id, messages, reason }` |
| `turn_start` | `TurnStart { turn_index }` |
| `turn_end { message, toolResults }` | `TurnEnd { turn_index, message, tool_results }` |
| `message_start { message }` | `MessageStart { message }` |
| `message_update { message, assistantMessageEvent }` | `MessageUpdate { message, event: ProviderEvent }` |
| `message_end { message }` | `MessageEnd { message }` |
| `tool_execution_start` | `ToolExecutionStart` |
| `tool_execution_update { partialResult }` | `ToolExecutionUpdate { partial }` |
| `tool_execution_end { result, isError, durationMs }` | `ToolExecutionEnd { result, is_error, duration_ms }` |
| — (Pi has no extension events) | `HarnessEvent::Extension(ExtensionEvent)` |

### Provider stream events (`AssistantMessageEvent` → `ProviderEvent`)

| Pi | Rust |
|---|---|
| `start { partial }` | `Start { partial }` |
| `text_start` / `text_delta` / `text_end` | `BlockStart` / `BlockDelta` / `BlockEnd` with `kind: BlockKind::Text` |
| `thinking_start` / `thinking_delta` / `thinking_end` | same, `BlockKind::Thinking` |
| `toolcall_start` / `toolcall_delta` | `BlockStart` / `BlockDelta`, `BlockKind::ToolCall` |
| `toolcall_end { toolCall }` | `ToolCallEnd { tool_call }` |
| `done { reason, message }` | `Done { message }` (reason is `message.stop_reason`) |
| `error { reason, error }` | `Error { message }` |

The three block kinds are one variant family parameterised by `BlockKind`
instead of nine separate variants; the observable behaviour is identical and the
matching code is smaller.

## Execution loop

`runLoop` in `agent-loop.js` maps 1:1 onto
`crates/harness-core/src/runtime/loop.rs`:

| Pi | Rust |
|---|---|
| `runAgentLoop` → `agent_start`, `turn_start`, prompt messages | `Agent::run_messages` |
| outer `while (true)` + inner `while (hasMoreToolCalls \|\| pendingMessages)` | the same two loops in `run_loop` |
| initial `getSteeringMessages()` before the loop | `let mut pending = self.drain_steering();` before the outer loop |
| steering re-poll after a long `prepareNextTurn`, only if the earlier poll returned nothing | `if pending.is_empty() { pending = self.drain_steering(); }` |
| `following messages` when the agent would stop | `drain_follow_up()` then `continue` |
| `explicitContinuation` | `explicit_continuation` |
| `hasMoreToolCalls = !executedToolBatch.terminate` | `has_more_tool_calls = !batch.terminate` |
| `stopReason === "length"` ⇒ fail every tool call | `fail_truncated_tool_calls` |
| error/aborted ⇒ `turn_end` + `agent_end`, hard exit | the same, no queue polling |
| `finishTurn` decision `end` ⇒ `agent_end` | `TurnDecision::End` ⇒ `AgentEnd`, `RunEndReason::Terminated` |
| `agent_end` is last | asserted in `tests/event_order.rs` |

## Tool execution

| Pi | Rust |
|---|---|
| `executeToolCallsSequential` | `tools::execute_sequential` |
| `executeToolCallsParallel` (preflight in order, run concurrently) | `tools::execute_parallel` |
| `tool_execution_end` in completion order, results in source order | same, asserted in `tests/tools.rs` |
| any `executionMode: "sequential"` tool forces the batch sequential | same |
| `prepareToolCall`: abort check → find tool → validate → `beforeToolCall` | same (`validate` = must be a JSON object plus `arguments_error`) |
| blocked call ⇒ error result with the hook's reason, optional `terminate` | same |
| `afterToolCall` field-by-field override | same (`AfterToolCallResult`) |
| thrown tool ⇒ error result | panic caught ⇒ error result |
| `shouldTerminateToolBatch` (all results) | same |
| updates awaited before `tool_execution_end` | forwarder task awaited before the end event |
| tools are plain objects in `tools: [...]` at construction | tools are an extension capability (`register_tool`), composed with the composition layer's own list at build and after every reload, deduplicated by name |
| no tool guidance in the system prompt (the app writes its own) | a `tools` prompt section names every registered tool and says to call them; a later system message replaces the section |

## Queues

`PendingMessageQueue` maps to `crates/harness-core/src/runtime/queue.rs`
unchanged: `all` peeks everything, `one-at-a-time` peeks the oldest, `drain`
removes exactly what `peek` returned, `clear` empties. `continue()` keeps Pi's behaviour: an assistant
tail may consume one queued steering batch, then one queued follow-up batch, and
is otherwise rejected.

## Hooks

| Pi | Rust |
|---|---|
| `prepareRequest({context, model, thinkingLevel})` | `PrepareRequestHook::prepare_request(turn_index)` → `RequestAdjustment` |
| `prepareNextTurn(context)` | `PrepareNextTurnHook::prepare_next_turn(&TurnContext)` → `RequestAdjustment` |
| `finishTurn(context)` | `FinishTurnHook::finish_turn(&TurnContext)` → `Option<TurnDecision>` |
| `beforeToolCall(context)` | `BeforeToolCallHook::before_tool_call(&BeforeToolCallContext)` |
| `afterToolCall(context)` | `AfterToolCallHook::after_tool_call(&AfterToolCallContext)` |
| `convertToLlm` | not implemented: our transcript is always LLM-shaped |
| `transformContext` | not a hook: context compaction is a runtime capability at the request boundary (`docs/compaction.md`) |

`RequestAdjustment` deliberately cannot replace the transcript, so a hook cannot
desynchronise the runtime state from the next request (documented in
`docs/limitations.md`).

## Usage and context

`calculateContextTokens(usage) = usage.totalTokens || input+output+cacheRead+cacheWrite`
becomes `Usage::context_tokens()`, and `ContextUsage::from_usage` applies Pi's
`percent = tokens / contextWindow * 100` with `None` when the window is unknown.
The snapshot's context reflects the **latest** response, not the sum, exactly as
`getContextUsage()` does.

Deviation: `cache_write` and `reasoning` are `Option<u64>` in `Usage`, and cost is
`Option<Cost>`. Pi uses `0` for "not reported"; that would make an unpriced model
look free, which the brief forbids ("never represent unavailable pricing as
zero"). Accumulation follows Pi otherwise: totals sum, and a single response
without pricing makes the session cost estimate unavailable.

## State reduction

Pi's `Agent.processEvents` is `Agent::reduce` with the same cases:
`message_start`/`message_update` set the streaming message, `message_end` clears
it and appends to the transcript, tool start/end maintain the pending set,
`turn_end` records `errorMessage`, `agent_end` clears the streaming message.
Rust adds usage/context accumulation on assistant `message_end`, which Pi does in
its application layer.

## Provider contract

| Pi (`pi-ai` `Provider`/`StreamFn`) | Rust (`Provider`) |
|---|---|
| `stream(model, context, options)` | `stream(CompletionRequest, CancellationToken) -> ProviderStream` |
| `model` (id, name, api, provider, baseUrl, reasoning, input, cost, contextWindow, maxTokens) | `ModelInfo` (id, display_name, api_format, context_window, max_output_tokens, supports_reasoning, supported_modalities, pricing, cost_class, base_url) |
| api-keyed adapter registry (`anthropic-messages`, `openai-completions`, …) | the engine owns the reusable adapters (`providers/protocols`) and the provider supplies its vendor facts; `ApiFormat` is metadata |
| contract: never throw after `start`; encode failures in the stream | documented and enforced the same way |
| `AbortSignal` | `tokio_util::sync::CancellationToken` |

## Skills (no Pi equivalent)

Pi has no skill packages, so this section is a deliberate addition rather than a
port. The shape was chosen to fit mechanisms Pi already has:

| Skill subsystem | Built on |
|---|---|
| the menu in the prompt | a named prompt section, the same mechanism as the `tools` section |
| activation from the model | a tool (`skill`) with `list`/`load`/`read`, so it needs no new loop hook |
| activation from the user | the frontend's slash-command path, which already owns prompting |
| instructions reaching the model | the transcript: a tool result, or the prompt the frontend submits |
| extension contributions | the capability registry (a new `Capability::Skill`), with the same rollback rules |
| reload | the existing lifecycle reload plus a rescan |
| the marketplace | a trait in the API implemented by the composition layer, which keeps HTTP/process work out of the core, exactly as providers and frontends are kept out |
