# Agent snapshot: what a frontend pays per event

The terminal frontend calls `FrontendApi::snapshot()` on every harness event —
once per streamed block delta, not once per turn. `AgentSnapshot` shares the
transcript (`Arc<Vec<Message>>`) but used to deep-clone three other fields:
`system_prompt: String`, `model: Option<ModelInfo>`, and `tools: Vec<ToolDescriptor>`
rebuilt from every `Arc<dyn Tool>` on every call.

## Method

```bash
cargo run --release -p harness-core --example measure_snapshot
```

10 tool descriptors (5 440 bytes as JSON), a 96 KiB system prompt (the cap the
composition layer imposes), a model descriptor. Metric: wall time per snapshot
field-set, `--release`, Linux x86-64.

## Result

| Shape | Per snapshot |
|---|---|
| Deep clone (before) | 4.5 µs |
| Shared prompt and model, cached descriptors (after) | 2.8 µs |

| Cost | Before | After |
|---|---|---|
| prompt copy | 96 KiB per event | refcount bump |
| model copy | one descriptor per event | refcount bump |
| tool descriptors | rebuilt per event | rebuilt on `set_tools` only |

The absolute numbers are small; the point is that they were paid at 5 Hz while
idle and once per streamed delta otherwise, for data that never changes during a
run. The transcript — the only field whose size grows with the conversation — was
already shared and still is.

## What is left

`tools: Vec<ToolDescriptor>` is still cloned per snapshot (2.8 µs of the 4.5 µs is
this and the remaining allocations). Making it `Arc<[ToolDescriptor]>` would
remove the rest, but it changes the public `AgentSnapshot` shape again for a
smaller win; the descriptor *rebuild* was the expensive part and is gone.
