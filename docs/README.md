# Documentation

Every document in this directory, with what it answers and who it is for. Start
with the README's overview; come here for the reasoning behind a decision.

## Architecture

| Document | Answers |
|---|---|
| [architecture.md](architecture.md) | What are the two crates, what may each depend on, how does a request flow, and why does the contract live in the engine? Where do the contract, the transport, the protocol adapters and the vendor facts live? |
| [pi-mapping.md](pi-mapping.md) | How do Pi's states, events, loop, queues and hooks map onto this runtime? |
| [compaction.md](compaction.md) | How does `/compact` work, when does it fire automatically, what does a checkpoint keep, and what does the summary cost? |
| [interactions.md](interactions.md) | What is the frontend-agnostic request/answer contract, how does it time out or get cancelled, and how does the terminal component use it? |

## Guides

| Document | Answers |
|---|---|
| [extensions.md](extensions.md) | How do I write a provider, a tool, a command, a frontend or a policy against `harness-sdk`? What does the shared layer already give me, and what does the lifecycle guarantee? |
| [skills.md](skills.md) | What does a skill package look like, how is it discovered and activated, and how does an installed skill become a tool call? |
| [designs.md](designs.md) | How do I change what the interface draws, without forking it? |
| [sessions.md](sessions.md) | Where do sessions live, how does the selector work, and what does resuming restore and refuse? |

## Reference and security

| Document | Answers |
|---|---|
| [credentials.md](credentials.md) | Where does a provider credential come from, what does `/login` do, and what is stored where? |
| [guardrails.md](guardrails.md) | What are the modes, the rules, the Bash analysis, the sensitive floor, the child environment and the kernel boundary — and which of them can a workspace weaken? |
| [testing.md](testing.md) | Which gate does what, where does a new test go, and how is the end-to-end run performed? |

## Limitations and history

| Document | Answers |
|---|---|
| [limitations.md](limitations.md) | What is deliberately missing, what is a known gap, and what is a scope exclusion rather than a bug? |
| [report.md](report.md) | What did the implementation deliver, and what are the measured results at the date it was written? |
| [audit-provider-agnostic.md](audit-provider-agnostic.md) | The provider-agnosticism audit and its benchmark: what was wrong, what has since been fixed, and what is still gated on a second provider. |
| [benchmarks/estimate-tokens.md](benchmarks/estimate-tokens.md) | The measured cost of the token estimate before and after the length walk, with the corpus that reproduces it. |
| [benchmarks/agent-snapshot.md](benchmarks/agent-snapshot.md) | The measured cost of one `AgentSnapshot`, which a frontend takes per event. |
| [benchmarks/transcript-cache.md](benchmarks/transcript-cache.md) | The measured cost of rebuilding the transcript every frame, and what the cache saves. |

## Conventions

* One fact, one owner. A test count belongs to `report.md`; how to run a test
  belongs to `testing.md`; a boundary rule belongs to `architecture.md` and is
  enforced by `scripts/check.sh`.
* A measurement states its method, its environment and the command that
  reproduces it, or it is not a measurement.
* A limitation is documented where a reader will look for the feature, and listed
  once in `limitations.md`.
* Historical documents (`report.md`, `audit-provider-agnostic.md`) keep their
  dated results; corrections are noted in place rather than silently rewritten.
