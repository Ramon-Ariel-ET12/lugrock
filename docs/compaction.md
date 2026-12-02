# Context compaction

A long conversation eventually fills the model's context window. Compaction frees
space by replacing the **older** part of the conversation with a structured
summary, while the recent messages stay exactly as they were. It is a core
capability: the runtime plans it, asks a model for the summary, validates it, and
commits a checkpoint. Frontends only ask for it (`/compact`) and report it.

```
before:  [system] [messages 1…n]                      [recent messages]
after:   [system] [summary of 1…k]                    [messages k+1…n]
```

The transcript is never rewritten. Compaction changes **what the next request
contains**, not what the session stores, so the full history stays available for
the transcript view, `/context`, the session file, and debugging.

## Manual compaction: `/compact [focus]`

```
/compact
/compact preserve the implementation decisions and pending tasks
/compact focus on the API changes and test failures
```

- It works at any time, including on a short conversation, as long as there is at
  least one message beyond the leading system message and at least one message
  stays verbatim.
- The text after the command is passed to the summarizer as **focus**. The
  summarizer is told to honour it *without* dropping unrelated requirements,
  constraints or unresolved questions.
- The command never reaches the model as a user message: `/compact` is a builtin
  command in the runtime's command registry (`FrontendApi::commands`), so every
  frontend gets it, and completion/`/help` are generated from that registry.
- It is refused while a run is active (`CompactionError::Busy`): the transcript is
  still growing, and summarizing half a turn is how a tool call gets separated
  from its result.
- The switch for automatic compaction does not disable it: `/compact` is the
  user's explicit request.

Lifecycle, in the order it happens:

1. `CompactionStart` is emitted (reason, generation, how many messages will be
   covered).
2. The summary request is sent, bounded by
   `CompactionConfig::summarizer_timeout_seconds` (default 180 s).
3. The answer is validated (non-empty, structurally usable) and capped.
4. The session file is written — transcript **and** the new checkpoint — and
   fsynced before anything in memory changes. If the write fails the compaction
   fails and the previous checkpoint stays in force.
5. The checkpoint is installed and `CompactionEnd` is emitted.
6. The command reports the result: messages compacted and kept, tokens before and
   after, generation, duration, and the focus if one was given.

A compaction that fails (provider error, timeout, unusable summary, storage
error) emits `CompactionFailed`, leaves the previous context in place, and
reports the error. Success is never reported before the checkpoint is committed.

## Automatic compaction

Before **each model request**, at the one boundary where the previous turn is
complete, the runtime measures the projected request and compacts if it is over
the threshold:

```
input_limit = context_window − min(max_output_tokens + reserve_tokens, context_window / 2)
compact when estimated_request_tokens ≥ input_limit × threshold_percent / 100
```

Defaults: `threshold_percent = 85`, `reserve_tokens = 4096`; the reserve also
covers the summarizer request itself, the next user message and provider
overhead. The reserve never claims more than half the window: a small window with
a large reserve would otherwise produce a limit of a few tokens and compact on
every turn.

- The check happens before the request, never during a stream and never between a
  tool call and its result.
- A model that publishes no context window (`context_window == 0`) gets **no**
  threshold: nothing is fabricated, and only overflow recovery applies.
- When the measure is local it is an **estimate**, and it is labelled as such.
  The estimate is one token per four UTF-8 bytes of the serialized transcript
  plus per-message overhead: deliberately conservative (over-counts).
- Context accounting uses the projection, so it reflects what compaction already
  reclaimed. A provider's reported prompt tokens replace the estimate after the
  next response (`AgentSnapshot.context.tokens`).

## What the summary preserves

The summarizer runs under a fixed instruction template (`SUMMARY_INSTRUCTIONS`)
with these sections: objective, requirements and constraints, decisions, work
completed, current state, open tasks, blockers and open questions, files and
locations, commands/configuration/identifiers, test results, next steps.

Rules in the prompt: preserve paths, identifiers, snippets, configuration values
and error messages exactly; keep tool outcomes as outcomes rather than full
output; do not invent decisions or results; keep uncertainty uncertain; the
recent (kept) messages are not repeated. Each covered message is rendered as one
line and clipped to 4 000 characters with a `… (clipped)` marker, so a huge tool
output becomes a described outcome instead of being copied into the request.

The summary is validated: a fenced answer is unwrapped, a summary shorter than
40 characters is refused, and one longer than `max_summary_chars` (default 24 000)
is cut and marked. Summarization is **lossy** — that is the point — and the
original messages remain in the session file.

## Recent messages and tool integrity

`keep_recent_percent` (default 30 % of the input limit) decides how much of the
tail stays verbatim, with `min_recent_messages` (default 1) as a floor. The cut is
then moved to the nearest **safe boundary**:

- the first kept message is never a tool result;
- the last covered message is never an assistant message with tool calls whose
  results are kept.

So a tool call is never separated from its result, and a kept tail can always be
sent on its own.

## Incremental compaction

Every checkpoint records `covered_messages` (after the leading system message) and
a `generation`. A later compaction starts from the messages after the previous
checkpoint and sends the **previous summary plus only the newly covered
messages** — not the whole original transcript. The new checkpoint's generation is
the previous one plus one.

## Persistence

Sessions live in a directory, one per session:

```
<sessions root>/<id>/session.json   full transcript + the active checkpoint
<sessions root>/<id>/meta.json      title, workspace, timestamps, counts, active pid
```

`session.json` always holds **every** message; compaction adds
`compaction: { generation, summary, covered_messages, created_at, model,
tokens_before, tokens_after, estimated, focus }` next to it. Writes are atomic
(temporary file, `sync_all`, rename) and the transcript is written before
metadata, so a crash leaves at worst metadata one save behind.

- Enabled with `HarnessConfig::session_dir` (app flag `--session-dir`, default
  `<config dir>/sessions`); `--no-session-store` keeps everything in memory.
- The file is written when a run ends and when a compaction commits.
- On start, a session with the same id is restored: the transcript comes from the
  file, the **leading system message from the live state** (instructions, tool
  loadout and skill menu are current), and a checkpoint is restored only when its
  range still fits the transcript. A checkpoint that does not fit is dropped
  rather than applied.
- A file that cannot be parsed is reported (`tracing` warning); the session does
  not silently start over.

## Context overflow recovery

Automatic thresholds cannot prevent every overflow (a provider's real accounting
can differ from the estimate). When a provider explicitly reports an overflow —
HTTP 413, `context_length_exceeded`, "maximum context length", "prompt is too
long", and similar — the runtime:

1. drops the failed assistant message it had appended to the transcript,
2. compacts (`CompactionReason::Overflow`), and
3. retries the **same** request once, on the compacted context.

Exactly one retry: a second overflow is reported as the error it is. The pending
user message is not resent as a new message, tools are not re-executed, and a
second failure of any kind ends the turn. Authentication, rate-limit, network and
transport errors are never treated as overflows.

## Configuration

| Where | Setting | Default |
|---|---|---|
| `HarnessConfig.compaction` (`CompactionConfig`) | `enabled` | `true` |
| | `threshold_percent` | `85` |
| | `keep_recent_percent` | `30` |
| | `min_recent_messages` | `1` |
| | `reserve_tokens` | `4096` |
| | `max_summary_chars` | `24000` |
| | `summarizer_timeout_seconds` | `180` |
| `HarnessConfig.session_dir` | where sessions are written | unset (memory only) |
| CLI | `--compaction-threshold`, `--compaction-keep` | `85`, `30` |
| CLI | `--no-compaction` | automatic compaction and overflow recovery off |
| CLI | `--session-dir`, `--no-session-store`, `--session-id` | `<config dir>/sessions` |

The summarizer uses the session's model. No model is switched and no paid model is
chosen implicitly. Its token usage is added to the session's usage totals, and its
cost only when the catalog publishes prices — nothing is fabricated.

## Frontend surface

`FrontendApi` (all with defaults, so a frontend only implements what it shows):

```rust
fn context_budget(&self) -> Option<ContextBudget>;
fn compaction(&self) -> Option<CompactionState>;
async fn compact(&self, focus: Option<String>) -> Result<CompactionOutcome, HarnessError>;
async fn save_session(&self) -> Result<Option<PathBuf>, HarnessError>;
```

Events: `AgentEvent::{CompactionStart, CompactionEnd, CompactionFailed}`, plus
`AgentSnapshot.compaction` (generation, covered/kept counts, summary).
The TUI turns the events into transcript notices and renders `/compact` from the
command registry; a web or GUI frontend uses the same calls and events.

`/context` dumps the **projected** request, so after a compaction the dump shows
the summary message where the covered messages were.

## Known limitations

- Summarization is lossy: details outside the template and the focus can be lost,
  and a later model cannot recover what the summary does not mention.
- The estimate is a heuristic. It over-counts (safe for the threshold) but can
  disagree with the provider; overflow recovery is the backstop.
- Only the model's own context window is considered. Provider-specific input
  limits (if any) are not modelled beyond `max_output_tokens`.
- One checkpoint is active at a time; there is no rewind to an older checkpoint
  through the API (the checkpoints in the session file are a record, not a stack).
- The summarizer runs in the foreground, before the request or on `/compact`.
  There is no background "prepare a summary early" pass: the architecture has no
  place to keep an unused summary without a second invalidatable snapshot
  protocol, and foreground compaction already removes the overflow failure mode.
- Summarization spends tokens (and money, on a paid model), including provider
  "thinking" that the request cannot switch off.
- If the summarizer request itself overflows (a very large covered range), the
  compaction fails; there is no recursive reduction of the summarization input.
