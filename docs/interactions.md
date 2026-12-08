# Interactions

A frontend-agnostic way for any component to ask the user something: a model
picker, a multi-select, a permission decision, a text prompt, a composite form.
The runtime owns the request lifecycle and validates every answer; a frontend
only renders the request and returns an answer. The Ratatui interface is the first
implementation, not the definition.

- contract and validation: `crates/harness-core/src/api/interaction.rs`
- pending requests, routing, cancellation: `crates/harness-core/src/runtime/interaction.rs`
- the reusable terminal component: `extensions/agent-tui/src/interaction.rs`
- the command that consumes it: `app/own-harness/src/interactions.rs` (`/model`)
- a policy that asks: `crates/harness-core/src/policies/gate.rs` (the guardrails `ask`)

## The shape of the exchange

```text
component                      runtime                      frontend
   │                              │                             │
   │ request_interaction(req) ───►│ validate the request         │
   │                              │ assign an id, keep it pending│
   │                              │ Interaction(Requested) ────►│ render it
   │                              │                             │ user answers
   │                              │◄──── respond_interaction ───│
   │                              │ validate the answer          │
   │◄── InteractionOutcome ───────│ Interaction(Resolved) ─────►│ close it
```

Four properties the rest of the system depends on:

1. **One id per request, process-unique.** A response that arrives for an id the
   session never created is rejected as `Unknown`, so one session can never
   resolve another session's request.
2. **Only the runtime validates.** `InteractionRequest::validate` refuses a
   malformed request before a frontend sees it;
   `InteractionRequest::validate_answer` decides whether an answer fits. A
   frontend may call the same function to explain a problem early — the TUI does
   — but the runtime calls it again before the requester sees anything.
3. **An id resolves once.** A duplicate, stale or unknown answer is rejected and
   never applied.
4. **No answer is never an approval.** Dismissal, timeout, run abort, reload and
   session shutdown all resolve as `InteractionOutcome::Cancelled` with a reason.
   A request no attached frontend can present fails at once with an explicit
   error instead of waiting.

## Request

`InteractionRequest` is the semantic description of what to ask:

| field | meaning |
|---|---|
| `origin` | `InteractionOrigin { component, task }`: which component (and subagent/task) is asking |
| `title` | the question, one line |
| `description` | longer explanation (the TUI renders it above the body) |
| `body` | the typed input (see below) |
| `severity` | `Info` / `Warning` / `Danger`; the TUI colors the frame and a policy uses it to avoid preselecting a risky action |
| `allow_cancel` | whether the user may dismiss it; `false` makes the request mandatory |
| `timeout_ms` | resolve as `Cancelled(TimedOut)` after this long |

The runtime adds the parts a requester must not choose: `InteractionId`,
`session`, `created_at` (inside `PendingInteraction`).

### Bodies

```rust
pub enum InteractionBody {
    SelectOne(SelectSpec),   // exactly one option
    SelectMany(SelectSpec),  // many, bounded by min/max
    Confirm(ConfirmSpec),    // yes/no with two labelled outcomes
    Text(TextSpec),          // one single-line value
    Form(FormSpec),          // several labelled fields (text or select)
}
```

`SelectSpec` carries the options, the selection bounds (`min`, `max`, and
`allows_none()`), and an optional `NotesSpec` — so "select one and explain" is a
`SelectOne` with notes, not a separate kind. Each `InteractionOption` has a stable
`id` (the answer carries ids, never labels), a label, an optional description, an
optional disabled reason, and a `default` flag.

Builders keep the call sites short:

```rust
let request = InteractionRequest::select_one(
    InteractionOrigin::new("guardrails"),
    "Run this command?",
    SelectSpec::one(vec![
        InteractionOption::new("allow-once", "Allow once")
            .described("run this one call")
            .default_selected(),
        InteractionOption::new("reject", "Reject").described("block it"),
    ])
    .with_notes(NotesSpec::new().with_placeholder("reason sent to the model")),
)
.with_description("writes outside the workspace")
.with_severity(InteractionSeverity::Danger)
.without_cancel();
```

### Tabs, sections and search

A list can carry chrome without becoming a new kind. `SelectSpec::with_filters`
adds tabs (`SelectFilter { id, label, options }`, each naming the option ids it
shows; an empty list means every option), `SelectSpec::with_sections` groups the
options under headings (`SelectSection { id, label, description }`; each option
names one with `InteractionOption::in_section`), and `SelectSpec::searchable()`
offers a search line. All three default to off, so a plain request renders as a
flat list.

- The TUI renders the tabs as `< All | Workspace >`, switches with
  `Left`/`Right` (and `Tab` when the request has no notes field), and keeps the
  highlight on a visible row.
- Search matches label, description, option id and the option's section heading,
  case-insensitively: typing `command-code` narrows the list to that provider, and
  typing `flint` finds the model. The first `Esc` clears the query, the second
  dismisses the request.
- Sections render as a heading row (label in secondary bold, its description
  under it in muted) with the options of that section beneath, separated by a
  blank row. A section with no visible option is not rendered, so a filter or a
  query cannot leave an empty heading behind. Headings and gaps are rows, which is
  what the scroll offset counts — the highlight always follows a real option.
- An answer must be a **visible** row: a filter or query that hides the highlight
  makes `Enter` refuse instead of submitting an option the user cannot see.
- A tab whose options are all hidden shows `nothing to show`; a query with no
  matches shows `nothing matches "…"`. Empty states are the requester's job: the
  session selector passes a disabled placeholder row per tab.

Three consumers use this component today: `/model` ships a search line and one
section per provider (a second provider arrives as a second heading) and follows
the model choice with a reasoning-effort picker, `/mode` is a plain single choice
over the modes an extension offers, and the session selector
([docs/sessions.md](sessions.md)) ships tabs, a search line and a disabled
placeholder row per empty tab. `/mode` and `Shift+Tab` read the same list through
`FrontendApi::modes()`, so a new mode appears in both without a code change.

## Answer and outcome

```rust
pub enum InteractionAnswer {
    Selected { option: OptionId, notes: Option<String> },
    SelectedMany { options: Vec<OptionId>, notes: Option<String> },
    Confirmed { accepted: bool },
    Text { value: String },
    Form { values: BTreeMap<String, String> },   // keyed by FieldId
    Cancelled { reason: Option<String> },
}
```

`validate_answer` enforces, for every kind: the answer variant matches the body;
an option id exists and is enabled; a single choice carries exactly one id; a
multi choice is inside `min..=max` with no duplicates; required notes are
non-empty; notes are refused when the request has no notes field; a required text
or form field is non-empty; lengths respect `max_chars`; unknown form field keys
are rejected; and a cancellation is refused on a mandatory request.

The requester receives an `InteractionOutcome`:

```rust
pub enum InteractionOutcome {
    Responded { answer: InteractionAnswer },
    Cancelled { reason: CancellationReason, detail: Option<String> },
}
```

`CancellationReason` is `User`, `TimedOut`, `Aborted`, `Superseded`,
`ShuttingDown` or `Closed`. Helpers: `answer()`, `is_answered()`, `selected()`,
`accepted()`, `text()`, `cancellation()`.

## Asking from a component

`InteractionHost` is the asking surface; `FrontendApi` extends it, so a frontend
has both halves while a hook, tool, command or extension that receives an
`Arc<dyn InteractionHost>` can only ask.

```rust
let outcome = interactions
    .request_interaction(request, cancel.clone())   // the caller's own cancellation
    .await?;
match outcome.selected().map(OptionId::as_str) {
    Some("allow-once") => { /* proceed */ }
    _ => { /* refuse: cancelled, rejected, timed out, unavailable */ }
}
```

`cancel` is the caller's token (the run, the tool call, the command). Cancelling
it retires the request with `Cancelled(Aborted)` instead of leaving a dialog for a
run that no longer exists.

Where a component gets the host:

| component | field | notes |
|---|---|---|
| tool | `ToolCallContext::interactions` | `None` when the runtime has no hub: fail closed |
| policy hook | `BeforeToolCallContext::interactions` | same |
| command | `CommandContext::api` (`Arc<dyn FrontendApi>`) | plus `CommandContext::cancel` |
| extension (`initialize`) | not handed in yet | an extension can keep asking through a tool/hook/command it registers |

`None` means "cannot ask", never "approved": the guardrails gateway blocks the
call with a message the model can act on.

## Implementing a frontend

A frontend declares what it can present, then answers requests:

```rust
impl Frontend for MyFrontend {
    fn manifest(&self) -> FrontendManifest {
        FrontendManifest::new("my-ui", "My UI")
            .with_interactions(InteractionKind::all().iter().copied())
    }

    async fn run(&self, api: Arc<dyn FrontendApi>, cancel: CancellationToken) -> Result<(), FrontendError> {
        // Replay covers requests created before this frontend started.
        let mut events = api.subscribe_with_replay();
        // …and this covers anything the journal no longer holds.
        for pending in api.pending_interactions() {
            self.present(pending);
        }
        while let Some(envelope) = events.recv().await {
            if let Some(event) = envelope.event.as_interaction() {
                match event.kind {
                    InteractionEventKind::Requested => self.present(event.pending.clone()),
                    InteractionEventKind::Resolved => self.close(&event.pending.id),
                }
            }
        }
        Ok(())
    }
}
```

On a submit, call `api.respond_interaction(InteractionResponse::new(id, answer))`
and show the error in place when it is refused (the request stays pending). On a
dismissal, call `api.cancel_interaction(&id, CancellationReason::User, None)`.

Rules that keep a frontend honest:

- render `PendingInteraction.request`, nothing else; do not decide what an answer
  means;
- keep one request open at a time and show the rest from core order
  (`pending_interactions()` is creation order) — never overwrite one with another;
- never send a response for an id you did not receive from the runtime;
- never treat "no frontend" or "timed out" as a positive answer;
- do not block your own render loop on a task that waits for an answer: in the TUI
  a slash command runs on its own task and reports back through a channel
  (`AppState::command_sink`), because the loop itself answers the interaction.

The runtime refuses a request whose kind no attached frontend declared:
`InteractionError::Unsupported { kind, frontends }`, or `NoFrontend { kind }` with
nothing attached. Both are immediate, so a requester fails closed instead of
hanging.

## How the TUI renders each kind

`extensions/agent-tui/src/interaction.rs` renders one block from
`PendingInteraction`. It is not a floating dialog and it is not stacked above the
prompt either: while a request is open it **takes the footer's place** — the
block owns the bottom of the screen where the prompt line and the metrics were,
and the transcript keeps the rows above it. The prompt and the footer are not
drawn under it, so there is nothing to mistake for a second input. Its rows are a
rule, a header (title, then the requester's description and any detail lines),
the body, and a footer with the key hints:

```text
────────────────────────────────────────────────────────────────────
 > Select a model
   The choice is resolved through the provider registry.
 ❯ Flint      (recursive/flint-v1.0:free)   free · context 262k
   Deep       (stealth/glyph-cluster:free)   priced · context 256k
   Additional notes (optional): what for?

 ↑↓ select · ⏎ confirm · ⇥ notes · esc cancel
────────────────────────────────────────────────────────────────────
```

The header carries the title in the severity colour (`info` primary, `warning`
warn, `danger` critical), the body scrolls when it does not fit, and the footer is a
`key action · key action` helper that names only the keys this request accepts —
`↑↓ select · space toggle · ⏎ confirm`, `⇥ notes`, `esc cancel` (or
`must be answered` when the request cannot be dismissed), `y yes · n no` for a
confirmation, `⇥ field · ↑↓ change · ⏎ submit` for a form.

| kind | rendering |
|---|---|
| `SelectOne` | one choice per row, `❯` on the highlighted row, descriptions in a column, disabled rows dimmed with `disabled: <reason>`, the preselected default highlighted on open |
| `SelectMany` | `[x]`/`[ ]` per row, `N selected (min, max)` under the list, space toggles |
| select + notes | the notes field under the list, reached with `Tab`, edited in place; the answer carries the text |
| `Confirm` | one row per outcome, `(yes)`/`(no)`; the safe outcome is highlighted first when the request is `dangerous`; `y`/`n` answer directly |
| `Text` | one labelled field with a placeholder, cursor placed in it, `chars / max` when bounded |
| `Form` | each field on its own row; text fields edit in place, select fields show `‹ value ›` and change with `↑`/`↓`; `Tab` moves between fields; one validation error line |

Keys: `↑`/`↓` move, `PageUp`/`PageDown` move ten rows, `space` toggles in a
multi-select, `Tab`/`Shift+Tab` change focus, `Enter` submits, `Esc` dismisses
(only when `allow_cancel`; a mandatory request shows `must be answered` and stays
open), `Ctrl+C`/`Ctrl+Q` keep their global meaning so a dialog can never trap the
interface. A long list scrolls in a ten-row window that follows the highlight;
navigation skips disabled rows. The terminal cursor is placed in the focused text
field, so typing feels like the prompt line.

A refused submit (invalid answer, or the runtime rejecting it) is shown in the
block's body and the request stays open — the popup and the core use the same
`validate_answer`, so the message explains exactly what the core refused.

State is pure: `OpenInteraction::handle_key` returns `Redraw`, `Cancel` or
`Submit(answer)`; only `render` touches ratatui. That is what makes the component
testable without a terminal.

## Frontend-local pickers

A frontend can reuse the component for a picker it owns (the session selector):
`Queue::open_local(PendingInteraction)` opens it without touching the
runtime-delivered queue, `Queue::is_local()` tells the key handler to collect the
answer instead of submitting it, `Queue::take_local_answer()` hands the answer to
the feature, and `Queue::store_local_answer` closes the popup. A local picker
never covers a request the runtime is waiting on (`open_local` returns false).

## Concurrency and lifecycle

- Every session (one `Harness`) owns its own hub; ids are process-unique.
- any number of requests can be pending; each has its own channel, so they resolve
  independently and out of order.
- the last 64 resolved ids are remembered, so a late duplicate is reported as
  `AlreadyResolved` rather than `Unknown`; after that it is `Unknown`. Both are
  rejections.
- `reload_extensions` retires pending requests as `Superseded` before the
  extensions restart; `Harness::shutdown` retires them as `ShuttingDown`;
  `Harness::run` retires what is left as `Closed` once every frontend returned.
- an aborted run retires its request through the caller's `CancellationToken`.

## Extending the contract

Adding a kind means: a variant in `InteractionBody` (+ its spec, answer variant
and validation arm in `validate_answer`), a value in `InteractionKind` so
frontends can declare it, a render arm and a key branch in the TUI component, and
a row in `InteractionKind::all()`. Adding a *field* to an existing kind (like
notes) needs no new kind: it is validated by the same function and ignored by
frontends that do not render it (they must refuse an answer they cannot build —
the validation refuses notes on a request without a notes field).

The contract is serializable (`serde`), so a frontend over a socket (web, GUI)
can carry `PendingInteraction` and `InteractionResponse` unchanged.
