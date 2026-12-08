# Token estimate: measuring the walk against the serialisation

`estimate_tokens` runs on every request (`maybe_auto_compact`) and on every
`FrontendApi::context_budget` call. It used to serialise the whole transcript to
JSON just to count bytes; it now walks the message tree and counts what the
serialisation would contain.

## Method

Reproduce with the `measure_estimate` example, whose corpus is written out in the
source so the numbers below can be re-derived:

```bash
cargo run --release -p harness-core --example measure_estimate
```

* Corpus: 2335 messages, 1 002 701 bytes of message JSON, mixed ASCII (400-char
  bodies), short strings, CJK text, tool calls and tool results, plus 20 tool
  declarations.
* Metric: wall time of 50 calls, divided; tokens reported by both definitions.
* Environment: Linux x86-64, AMD Ryzen-class CPU, `--release`, Rust 1.98.

## Result

| Path | Per call | Tokens |
|---|---|---|
| JSON serialisation (removed) | 896 µs | 263 317 |
| Length walk | 38 µs | 273 176 |

24× faster, and 3.7 % higher — the safe direction for a compaction threshold.

## Why the walk is higher

The walk adds a fixed envelope per variant, measured from an empty message of
that variant with a margin (system 64, user 80, assistant 256, tool result 112
bytes), plus a per-string allowance. The JSON definition counted exactly; the walk
rounds up, so a transcript never under-counts — an under-count would defer
compaction until the provider itself rejects the request.

`crates/harness-core/src/api/compaction.rs::the_estimate_is_never_below_the_serialised_size`
pins both bounds: the walk is never below the JSON definition, and never more
than 25 % above it.

## What is not measured

Memory. The JSON path allocated a buffer the size of the transcript per call; the
walk allocates nothing, which is the larger win for a long session but is not
reported here as a number.
