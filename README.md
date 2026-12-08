# own-harness

A native Rust AI agent harness: a provider-agnostic engine with a first-class
extension system. Providers, user interfaces and **tools** are external
extensions, not part of the engine. The runtime is a structural port of Pi's
`@earendil-works/pi-agent-core`, reduced to the essential agent runtime — loop,
observable state, events, tools, queues, cancellation — with the provider and
frontend contracts moved out into the extension API.

The workspace has exactly two library crates: `harness-core`, the engine and the
contract it speaks, and `harness-sdk`, the curated extension development kit.
Everything else is an extension or the composition binary.

```
┌──────────────────────────────────────────────────────────────────────────┐
│ app/own-harness          composition layer (the only crate that knows    │
│                          the extensions)                                 │
└───────────────┬───────────────────────────────┬──────────────────────────┘
                │                               │
   ┌────────────▼─────────────┐     ┌───────────▼──────────────┐
   │ extensions/              │     │ extensions/agent-tui     │
   │ command-code-provider-   │     │ ratatui + crossterm      │
   │ no-official (reqwest)    │     │ frontend only            │
   ├──────────────────────────┤     └───────────┬──────────────┘
   │ extensions/guardrails    │                 │
   │ policy + the `bash` tool │                 │
   └────────────┬─────────────┘                 │
                │  all depend only on           │
                └───────────────┬───────────────┘
                     ┌──────────▼──────────┐
                     │ crates/harness-sdk  │  extension kit: the contract,
                     │ (the public face)   │  provider protocols + transport
                     └──────────┬──────────┘
                     ┌──────────▼──────────┐
                     │ crates/harness-core │  engine: agent loop, state, events,
                     │ (no UI, no          │  tools, sessions, providers, extension
                     │  extension)         │  host, and the contract itself
                     └─────────────────────┘
```

The engine has no dependency on `ratatui` or `crossterm`, never depends on the
SDK, and never names an extension. It may speak HTTP, because provider transport
and the reusable protocol adapters are its responsibility. `scripts/check.sh`
fails the build if any of that changes.

## Tools

Tools are extensions, exactly like providers and frontends: an extension calls
`context.register_tool(Arc<dyn Tool>)`, and the agent loop never learns where a
tool came from. Tool names share one namespace, so two extensions cannot
silently shadow each other, and a reload recomposes the set (the transcript keeps
what the model was told, and the next request carries a delta system message).

This build ships **one extension tool, `bash`**, because a shell is the tool
models reach for most: reading and searching files, editing, running builds and
tests all go through it. The runtime also registers its own `session_name` tool
when a session store exists, so the model can name the work; that is a runtime
utility, not an extension. Another extension can add `web_search`, `ask_user`,
`write_plan`, or anything else without touching the core.

```bash
# the bash tool reads its own tuning from the environment
HARNESS_BASH_SHELL=bash            # shell to run (default: bash)
HARNESS_BASH_TIMEOUT_MS=120000     # per-command timeout (max 600000)
HARNESS_BASH_MAX_OUTPUT=32768      # bytes of output kept (max 262144)
HARNESS_BASH_CWD=/path/to/project  # default working directory
```

One call is one `bash -c` invocation with stdin closed, `PAGER=cat` and
`GIT_TERMINAL_PROMPT=0` so nothing hangs waiting for input. Output is captured
head-and-tail (the middle is elided with a byte count), the child is killed on
timeout or abort, and a non-zero exit code is reported in the result.

Every call passes a **mandatory security gateway** before it executes; the
`guardrails` extension is the policy on it. See [Guardrails](#guardrails).

## Guardrails

A tool call is not executed because the model asked for it: it is evaluated
first, by a policy the runtime always consults, and the decision is enforced.

```
deny  → an error result; the tool never runs
ask   → an interaction prompt; reject, dismiss, timeout, abort or "no interface"
        all refuse. Approve once, or for the rest of the session.
allow → run, under the OS-level boundary the policy set
```

* **Modes.** `plan` allows inspection (reads, the scratch directory) and refuses
  writes, deletes, network and code execution — `cargo test` and `npm install`
  are not read-only. `auto` allows development inside the workspace and asks
  before anything leaves it. A mode is a Markdown file, so `careful`, `review` or
  your own whitelist needs no Rust.
* **Rules.** `allow`, `ask` and `deny` for a whole tool, a path glob, or a
  command word prefix. Deny beats ask beats allow, and no rule can lift a deny.
* **Bash analysis.** A real Bash parser splits chains, pipelines, subshells,
  command substitutions, nested shells and wrappers, and resolves quoting,
  variables that are statically known, `~`, `..` and symlinks before a rule sees
  a path. Unknown constructs are reported as unknown (ask in `auto`, deny in
  `plan`) instead of assumed safe.
* **Sensitive floor.** `.env`, private keys, SSH/GPG/cloud credentials and system
  files are denied in every mode; a file about to be read is also sniffed for a
  key or token shape, and tool output is redacted for the shapes it recognises.
* **Session isolation.** The core owns a per-session `0700` scratch directory
  with an ownership lock: concurrent sessions with the same id never share files,
  a resumed session keeps its directory, and cleanup never removes a live peer's.
* **Defense in depth.** `own-harness-sandbox` applies a Landlock ruleset before
  `exec`: reads everywhere, writes only in the workspace, the scratch directory
  and the package caches, optional TCP/UDP denial, `no_new_privs`, and a refusal
  when the kernel cannot enforce the full ruleset. `/guardrails` reports whether
  the boundary is real on this machine; `sandbox.mode: required` makes its absence
  a refusal.

```bash
own-harness --guardrails-mode plan      # or `auto`, or a mode file's name
```

```text
/guardrails                     mode, effects, sandbox, rules, grants, paths
/guardrails modes               every mode and where it came from
/guardrails mode careful        switch for this session
/guardrails explain rm -rf /    what the policy would decide, without running it
```

Configuration is two Markdown files, merged — the user's
`<config dir>/guardrails/config.md` and the project's
`.agents/guardrails/config.md`:

```markdown
---
mode: auto
commands:
  allow: ["git status *", "cargo test *"]
  ask:   ["git push *"]
  deny:  ["git clean *"]
paths:
  deny: ["~/Documents/**"]
sandbox:
  mode: preferred
---
```

The full design, the effect table, the analyzer's coverage, the sandbox contract
and the honest limits are in [docs/guardrails.md](docs/guardrails.md).

## Instructions and configuration

The harness reads `AGENTS.md` the way an agent should: global rules from its own
config directory, then every `AGENTS.md` from the outermost ancestor of the
working directory down to it, so a repository file applies from any subdirectory.

```bash
~/.config/own-harness/AGENTS.md     # global rules (XDG; HARNESS_CONFIG_DIR overrides)
<repo>/AGENTS.md                    # project rules; nearer files win
```

```bash
./target/debug/own-harness --list-instructions   # what applies here, and where the config dir is
./target/debug/own-harness --no-instructions     # start without them
```

The files become one `instructions` prompt section (the same named-section
mechanism that carries the tool list), capped at 32 KiB per file and 96 KiB in
total, so a huge file cannot crowd out the conversation. The config directory is
the harness's own (`~/.config/own-harness` by default); themes and other user
settings will live there next to the global `AGENTS.md`.

## Context compaction

A long conversation fills the model's context window. `/compact` summarizes the
older part of the conversation and keeps the recent messages verbatim:

```text
❯ /compact preserve the implementation decisions and pending tasks
  compacted 14 message(s), kept 6 verbatim; context 96,204 → 21,880 tokens (74,324
  reclaimed, estimated, generation 1, 412 ms) — focus: preserve the implementation…
```

The transcript is never rewritten: compaction changes what the *next request*
contains (a summary message followed by the untouched tail), so the conversation
view, `/context` and the session file still hold every message.

- **Automatic**: before each request, at a turn boundary, the runtime measures the
  projected request and compacts at 85 % of the model's input limit
  (`context_window − min(max_output + reserve, window/2)`). A model that publishes
  no window gets no threshold — nothing is invented.
- **Overflow recovery**: when a provider explicitly reports that the request was
  too large, the runtime compacts and retries the same request exactly once.
- **Checkpoints persist**: `<config dir>/sessions/<id>/session.json` holds the
  transcript *and* its checkpoint; resuming with the same `--session-id` continues
  on the compacted context. Writes are atomic, and the checkpoint is written before
  it is used.
- **Focus** only steers what the summary emphasizes; it cannot delete requirements
  or constraints from it.

Sizes, thresholds, timeouts and the store are configured with
`CompactionConfig`, `--compaction-threshold`, `--compaction-keep`,
`--no-compaction`, `--session-dir`, `--no-session-store`, `--list-sessions` and
`--resume <id|prefix>`. The design, the
summary template and its honest limits are in
[docs/compaction.md](docs/compaction.md).

## Skills

Skills are self-contained packages — instructions, scripts, references, assets,
examples — that the agent loads on demand. Discovery reads metadata only, the
`SKILL.md` body is read when a skill is activated, and resources are read one file
at a time, so a directory of twenty skills costs a few prompt lines instead of
twenty documents. See [`docs/skills.md`](docs/skills.md) for the format.

```text
.agents/skills/<name>/SKILL.md    project (also .claude/skills)
~/.agents/skills/<name>/SKILL.md  user   (also ~/.claude/skills, ~/.config/own-harness/skills)
--skills-dir <DIR>                explicit, searched first
```

```bash
/skill:frontend-design "a pricing page"   # activate and hand the instructions to the model
/skills                                   # list installed packages
/skills search playwright                 # search skills.sh
/skills <name>                            # install from skills.sh (project scope)
/skills info|update|remove <name>         # inspect, update, uninstall
```

The model has the same door through the `skill` tool (`list`, `load`, `read`), so
it can activate a package by description; `disable-model-invocation` and
`user-invocable` decide who may open which. Activating a skill never runs its
scripts — scripts are files the model can reach through `bash`, under the same
hooks, timeouts and cancellation as any command.

**skills.sh is the only marketplace.** It is driven through the official CLI
(`npx skills`, Node.js 22.20+); installs land in `.agents/skills/<name>` where the
harness already looks, and a rescan makes them usable immediately. There is no
fallback to another marketplace: if skills.sh or the CLI is unavailable, the
command says so.

```bash
./target/debug/own-harness --list-skills          # what is discovered, and where from
./target/debug/own-harness --no-skills
./target/debug/own-harness --skills-scope global  # install user-wide
```

## Interactions

Every question the interface asks goes through one frontend-independent contract:
a model or provider picker, a multi-select, a confirmation, a text prompt, a
composite form, and the guardrails permission prompt. The runtime owns the request
lifecycle (ids, session context, pending queue, validation, cancellation,
timeouts) and any frontend renders it; the Ratatui picker is the first
implementation: while a request is open it takes the footer's place — the bottom
of the screen, where the prompt line and the metrics were — rather than floating
over the conversation or pushing the prompt down. `/model` selects from the live catalog through it, the session
picker (`ctrl+s`) is a picker the interface owns, and the Guardrails `ask` presents
a tool decision:

```bash
/model                     # single choice over the provider catalogs; type to search
/mode                      # single choice over the modes (plan, auto, …)
/login                     # provider picker, then that provider's own sign-in methods
/logout                    # forget the credential /login stored
```

`/extensions` lists the extension packages that were discovered and whether each
one can run, and `/extensions trust <id>` approves a user package's sources so it
may be compiled.

`/login` knows no provider of its own: it lists what is registered, asks the
chosen provider for its methods, and hands over. A provider that needs a
credential says so in its method list instead of the binary refusing to start —
the interface always opens, and its status line reads
`Command Code (not signed in — /login)` until you sign in.

The mode is shown in the footer and **`Shift+Tab`** cycles it, so the security
profile is one keystroke away without opening anything. `/model` asks for the
model and then for the reasoning effort; both are kept in the session, and
**`↑`/`↓`** walk the prompts this session already sent.

Models are grouped under a provider heading and the list has a search line, so a
large catalog stays navigable: type to filter (label, id, description or the
provider heading), `Esc` clears the query, `Esc` again dismisses.

The block replaces the prompt: a rule, a header (the question and its details),
the body (options, notes, fields) and a footer with the keys it accepts — e.g.
`↑↓ select · ⏎ confirm · ⇥ notes · esc cancel`. `↑`/`↓` move, `space` toggles,
`Tab`/`Shift+Tab` change field, `Enter` submits, `Esc` dismisses (unless the
request is mandatory).
[`docs/interactions.md`](docs/interactions.md) is the reference.

## Sessions

Every turn is persisted under `<sessions dir>/<id>/` (transcript, compaction
checkpoint, model, workspace, activity time), so a restart continues where you
left off and old work is recoverable. **`Ctrl+S`** opens the terminal picker.
The runtime command is **`/session`** (aliases **`/resume`**, **`/sessions`**,
**`/switch`**): `/session` describes the current one, `/session list` lists the
stored ones, and `/session <id>` (or `/resume <id>`) jumps to a session by id or
unambiguous prefix. `/resume` with no argument opens the same picker at the
prompt and lists when headless; every alias is a name on one descriptor and one
implementation.
The picker has two tabs — **All** (every persisted session) and **Workspace**
(only sessions whose recorded directory is exactly this one, canonical paths
compared) — a search line over titles, directories and ids, and `Enter` to
resume. Resuming keeps the original session id and transcript, moves the working
directory — and the tools, the policy, the session's own scratch directory and
project instructions — to the session's workspace, and refuses rather than
redirect to a directory that no longer exists.

```bash
./target/debug/own-harness --session-dir ~/.config/own-harness/sessions   # default
./target/debug/own-harness --no-session-store                             # memory only
./target/debug/own-harness --list-sessions       # every stored session, newest first
./target/debug/own-harness --resume e2e-al       # start in that session's own workspace
```

`--list-sessions` and `--resume` are the terminal-facing half of the same two
operations (`/session` and `Ctrl+S` are the other half): the list shows id,
message count, age, workspace and title, and `--resume` accepts an id or a
unique prefix, moves the process to the session's recorded directory before
anything reads it (instructions, Guardrails paths, the session workspace all
follow), and refuses a session another live process holds or whose directory is
gone.

Keys in the selector: `↑`/`↓` move, `←`/`→` (or `Tab`) switch tab, printable
characters search, `Enter` resumes, `Esc` clears the search then closes.

**`/clear`** (alias `/new`) ends the current session and starts a fresh one in
the same workspace: the transcript it was writing is stored and released, a new
session is created and claimed, and the conversation — messages, usage, the
compaction checkpoint, the queues — is emptied. What describes the environment
stays: model, reasoning effort, mode, tools. The prompt history belongs to the
session, so the new one starts with none, and `/session list` still shows both.
[`docs/sessions.md`](docs/sessions.md) covers the on-disk format, workspace
matching, concurrency and the limits.

## Designs

The frontend is **design-agnostic**: it hands one block of conversation (a user
message, reasoning, a tool call, a result, an error, a notice) to a design, and
the design decides the shape — including the prompt box and the completion list.
Two designs ship, selected with `--design` or `HARNESS_DESIGN`:

| Design | Look |
|---|---|
| `cards` (default) | a rounded frame for every row the model is sent again, a filled band for every row it never sees, framed completion popup |
| `claude` | an icon per block, neutral message text, reasoning dimmed, tool output nested under its call, rounded prompt box, borderless completion list with a header |

The default follows one rule: **a message the model gets is a card, anything
else is a background.** User messages, answers, tool calls and tool results are
replayed to the model, so they are cards; reasoning (the providers drop it from
the replayed assistant message), `@path` chips, notices and local failures are
only ever shown here, so they are `panel`-filled bands padded to the transcript
width.

A card is titled in its top border (what is speaking) and divided into up to
three regions by two rules: the **header** (what was asked for), the **body**
(what came back) and the **footer** (how it went). One tool call and its result
are one card, not two:

```text
╭ + bash ─────────────────────────────────────────╮
│ $ cargo test 2>&1 | tail -3                      │   header: the input
├──────────────────────────────────────────────────┤
│ test result: FAILED. 1 passed; 1 failed          │   body: the output
│ process didn't exit successfully                  │
├──────────────────────────────────────────────────┤
│ ✔ done in 1204 ms                                 │   footer: the details
╰──────────────────────────────────────────────────╯
```

The tool's name replaces the static `tool` caption, and a failed call keeps its
card — the failure is the color and the `✗ failed in 7 ms` footer, not a
different shape. A message has no header region (its title already says who is
speaking), so it is one rule, the text and one rule.

Both designs stay icon-rich: the pack (Nerd Font by default, ASCII fallback)
draws the glyph in front of every block.

```bash
./target/debug/own-harness                     # cards, the default
./target/debug/own-harness --design claude     # marker lines
./target/debug/own-harness --design compact    # bare prompt, one-row menu (see docs/designs.md)
HARNESS_DESIGN=cards ./target/debug/own-harness
```

```text
╭ user ───────────────────────────────────────────╮
│ do the thing                                     │
╰──────────────────────────────────────────────────╯
~ weighing the options                             ── a band: the model never sees it
╭ + bash ─────────────────────────────────────────╮
│ $ ls                                             │
├──────────────────────────────────────────────────┤
│ Cargo.toml  README.md  crates  extensions        │
├──────────────────────────────────────────────────┤
│ ✔ done in 12 ms                                   │
╰──────────────────────────────────────────────────╯
╭ agent ──────────────────────────────────────────╮
│ here is the answer                               │
╰──────────────────────────────────────────────────╯
```

`--design claude` instead reads like Claude Code (icons shown as their ASCII
fallbacks here):

```text
> run the tests
~ the user wants the suite; read the failure first
+ bash({"command":"cargo test 2>&1 | tail -3"})
  | test result: FAILED. 1 passed; 1 failed
* The failure is a stale snapshot assertion.
╭──────────────────────────────────────────────────────────╮
│ ❯                                                         │
╰──────────────────────────────────────────────────────────╯
```

(The icon pack draws its glyph before the caption; the sketch is icon-free.)

A design is a trait: `id`/`name`/`description`, a per-block style lookup,
`surfaces` (input and completion chrome), `render` for a message, and the
component hooks `input` and `completion` that replace the prompt line and the
modal outright. [`docs/designs.md`](docs/designs.md) walks through them with a
complete design. A block style says whether
it is framed and captioned, how far it is indented, and which palette role paints
its body — that is how `claude` keeps message text neutral while `thinking` is
dimmed and a tool result nests two columns under its call. The built-in
`SpecDesign` is data-driven (open block name → style) and is the seam a theme
file will use; another design can implement `render` itself and lay a block out
however it wants. Block names are open strings, so a
new kind (a diff, say) needs no code change in the interface. A card is outline
and text only; a band is a fill; a narrow terminal falls back to marker lines.

## Colors

The built-in palette (`own-harness-dark`) is the only one for now; a theme file
loader (`settings/themes/<name>`) will plug into the same seam. Until then the
palette can be tuned from the environment:

```bash
HARNESS_PALETTE=dark \
HARNESS_PALETTE_OVERRIDES='tool.read=#89dceb,tool.bash=bright-green,text=#cdd6f4' \
./target/debug/own-harness
```

Colors accept `#rgb`, `#rrggbb`, a 0–255 terminal index, or a name (`red`,
`bright-blue`, `dark-gray`, …). Unknown roles are accepted — that is what makes a
theme able to add `diff.added` or `tool.webfetch` without a code change — and an
unparsable color is reported instead of silently ignored.

## Install (Arch Linux)

The repository root contains an AUR-style `PKGBUILD`. It installs the runtime,
the Landlock launcher, the bundled Command Code provider package and the SDK an
extension compiles against:

```bash
git clone https://github.com/Ramon-Ariel-ET12/own-harness.git
cd own-harness
makepkg -Ccf                     # build (the test suite is not run here; see ./scripts/check.sh)
sudo pacman -U ./own-harness-0.1.0-1-$(uname -m).pkg.tar.zst
```

No root is needed to run it, and nothing is created outside the user's own
configuration and cache directories (`~/.config/own-harness`,
`~/.cache/own-harness`). Upgrade by installing a newer package; remove with
`sudo pacman -R own-harness` — configuration, sessions, user extensions and
caches are left untouched.

The recipe has no `check()`: the project's gates (`./scripts/check.sh`) run in CI,
not in every package build. Run them in the source tree when you want them.

Until the v0.1.0 GitHub release is published, the recipe tracks the default
branch; once it exists, the source line switches to the checksummed release
tarball (the comment in `PKGBUILD` has the exact two lines and the command that
fills the checksum). A committed local checkout can be built without pushing
with `OWN_HARNESS_SOURCE_DIR=$PWD makepkg -Ccf`.

## Quick start

For development in a checkout:

```bash
cargo build --workspace          # build everything
cargo test --workspace           # 978 tests, no API key needed
./scripts/check.sh               # fmt + clippy -D warnings + tests + boundaries
./scripts/check.sh test          # one gate at a time (fmt, clippy, test, build, boundaries)
```

Pushing runs the same gates on GitHub Actions (`.github/workflows/ci.yml`), one
job per step, plus the session-selector end-to-end in a real terminal. The live
provider run is manual: dispatch `Live end-to-end` with a `CMD_API_KEY` secret.

Live use needs a credential, and the interface opens without one: no key is not a
startup error, and the public catalog does not need one either. The default
provider lists the free models and selects one before signing in; only the
request needs the key, which `/login` supplies. `/login` asks which provider
(read from the extensions, not from this binary), then which of that provider's
methods to use — a browser sign-in or a pasted API key for Command Code — and
stores the result in `<config dir>/credentials.json` (owner-only, `0600`).
`/logout` forgets it.

A credential can also come from the environment or from the user's
`<config dir>/.env` (`$HARNESS_CONFIG_DIR`, else `$XDG_CONFIG_HOME/own-harness`,
else `~/.config/own-harness`), which still wins over the stored one:

```env
CMD_API_KEY=...
# optional:
# CMD_MODEL=stealth/glyph-cluster:free   (also the built-in default)
# CMD_ZDR=1
# CMD_API_BASE=https://api.commandcode.ai
# CMD_MODELS_URL=https://api.commandcode.ai/provider/v1/models
# CMD_ALLOW_PAID=1
```

A `.env` in the working directory is **never** read: it arrives with the checkout,
and it could redirect the config directory, the sandbox launcher or the shell.
Load another file on purpose with `--dotenv PATH`, or read none with
`--no-dotenv`.

The external CLI method runs the vendor CLI's own sign-in (`cmd login`) and reads
the key it leaves in `~/.commandcode/auth.json`; it is an `External` flow, not a
browser callback this process receives. If the CLI is not installed the interface
says so and the pasted key still works. A key already sitting in that
file is used at startup, so a machine where the CLI is logged in needs no login
here at all.

```bash
./target/debug/own-harness --list-models           # catalog, with the cost class per model
./target/debug/own-harness                        # terminal interface
./target/debug/own-harness --no-tui --prompt "Reply with exactly: HARNESS_OK"
./target/debug/own-harness --model command-code/recursive/flint-v1.0:free
./target/debug/own-harness --guardrails-mode plan   # inspect without changing anything
```

The provider extension selects a **verified-free** model automatically, preferring
`stealth/glyph-cluster:free` (Glyph Cluster) and falling back to the first
verified-free entry when the catalog stops pricing it free or drops it. `CMD_MODEL`
or `--model` overrides the choice. It refuses a model whose price the catalog does
not publish unless `CMD_ALLOW_PAID=1` is set, and never falls back to a paid model
silently.

## What is implemented

* **Agent core** — Pi's execution loop: prompt/continue, turns, streaming,
  tool batches (sequential and parallel), steering and follow-up queues
  (`all` / `one-at-a-time`), cancellation, five pipeline hooks, tool-loadout
  announcements, truncated-output handling, and Pi's observable state model
  (`systemPrompt`, `model`, `thinkingLevel`, `tools`, `messages`,
  `isStreaming`, `streamingMessage`, `pendingToolCalls`, `errorMessage`) plus
  usage, context metrics, credits, queues, and extension states.
* **Event model** — `agent_start`, `agent_end`, `turn_start`, `turn_end`,
  `message_start`, `message_update`, `message_end`, `tool_execution_start`,
  `tool_execution_update`, `tool_execution_end`, and extension lifecycle events,
  with one total order, awaited delivery, bounded backpressure that never drops
  an event, a replay journal for late subscribers, and unsubscription.
* **Extension system** — manifests, discovery, loading, initialization,
  registration, active, shutdown in reverse order, unload, failure isolation,
  rollback of a failed extension's registrations, duplicate detection, and a
  capability registry that new categories can extend without touching the loop.
  Extensions can be **reloaded** (`/reload` in the TUI): the lifecycle re-runs,
  catalogs are re-fetched, capabilities are re-registered, and the model is
  re-resolved from the fresh catalog.
* **Generic provider execution** — a standard provider declares a
  `ProviderProfile` (endpoints, auth, catalog parser, cost and selection
  policies) and the engine runs HTTP, SSE, retry, cancellation, credential
  injection, the three protocol encoders/decoders, the catalog lifecycle and
  the request-time cost check. A genuinely different wire can implement
  `Provider` directly.
* **Command Code provider** — a profile-driven integration: live catalog
  discovery (no hardcoded models), route selection per advertised endpoint for
  all three wire formats (`/chat/completions`, `/responses`, `/messages`), the
  documented 32 MiB body limit, ZDR (including the 422), free-model cost safety,
  and the external CLI sign-in. Streaming, retries, errors, credentials and the
  catalog lifecycle come from the engine's generic pipeline.
* **Provider-agnostic model catalog** — every provider publishes a normalized
  `ModelInfo` (identity, limits, input/output modalities, tri-state capabilities,
  protocols, optional pricing with currency/units, provider-specific metadata).
  The core caches each provider's catalog with its freshness and last error,
  refreshes one or all providers on request (keeping stale models when a
  refresh fails), and exposes the snapshot through `FrontendApi` so the TUI,
  a web UI or a GUI renders models without provider-specific code.
* **Guardrails** — the mandatory tool-call gateway: a policy extension the
  runtime consults for every call, with `plan`/`auto` modes written in Markdown,
  allow/ask/deny rules, a Bash analyzer built on a real parser, a sensitive-file
  floor with content sniffing and output redaction, per-session `0700` scratch
  directories with ownership locks, and a Landlock launcher for the OS-level
  boundary. `/guardrails` shows the policy and can explain a command without
  running it.
* **Tools as a capability** — an extension registers a `Tool`; the registry
  rejects duplicate names, rolls a failed extension's tools back, and recomposes
  the set on `/reload`. This build registers `bash`: one `bash -c` per call,
  bounded head-and-tail output, a per-call timeout, kill on abort, and an exit
  code in the result (the runtime adds `session_name` when a session store
  exists). The registered tools are announced in the system prompt
  (name plus the first line of the description), so a model that ignores the wire
  `tools` array still knows what it can call; `/tools` shows the same list.
* **Terminal frontend** — a transcript rendered through a design: `cards` by
  default (a frame for what the model is sent, a filled band for what it is not)
  or `claude` for marker lines (`>` you, `⏺` agent, `✻` reasoning, `⎿` tool
  output, `✗` failure). A single prompt line, and a two-row footer: model, provider and reasoning effort
  on one line, then the counters the provider reported — built purely from public
  snapshots and events. The run's status and age ride the prompt's own edge,
  beside the session name, so the footer keeps its rows for what changes.
  `@path` references attach files and directories, and typing `/` opens a
  command menu — both with completion (`⇥` fills, enter runs the highlighted
  command); slash commands cover `/reload`, `/tools`, `/skills`, `/compact`,
  `/context`, `/session` (aliases `/resume`, `/sessions`, `/switch`), `/clear`,
  `/rename`, `/settings`, `/model`, `/mode`, `/help` and `/quit`. `/clear` starts
  a new session and keeps the current one stored; `/session` manages sessions and
  `/resume` opens the picker. The transcript is rendered through whichever design
  is selected with `--design`/`HARNESS_DESIGN`.
  An icon pack (Nerd Font by default, ASCII fallback) labels roles and metrics,
  and the empty screen is a landing panel rather than a void.
* **Colors by semantic role.** Every cell is painted from a palette keyed by role
  name — `text`, `primary`, `secondary`, `accent`, `muted`, `border`, `success`,
  `warn`, `info`, `error`, `critical`, `user`, `agent`, `thinking`, `attachment`,
  `status.*` and one role per tool (`tool.read`, `tool.bash`, `tool.edit`, …) —
  never a literal color. Roles are **open**: a lookup walks a dotted fallback
  chain (`tool.read` → `tool` → `text`), so a theme can single out one tool, all
  tools, or nothing at all.

```text
 own-harness 0.1.0 · Command Code · Flint
  /home/me/project · /help commands · @path attaches files

  getting started          ← landing panel while the transcript is empty
    type a prompt and press ⏎ — the answer streams in place
    @path attaches a file or directory   @Cargo.toml · @app/ · @src/main.rs
  keys
    ⇥ complete · ⏎ send · esc interrupt · ctrl+u clear · ctrl+q quit
  session
    Command Code · Flint · verified free · context 262,144 tokens

 fix the build, see @Cargo.toml
  @Cargo.toml · 70 lines
 HARNESS_OK

╭─  Idle ─────────────────────────────────────────────────────────── demo ─╮
│ ❯                                                                        │
╰──────────────────────────────────────────────────────────────────────────╯
Flint · Command Code                               ⏎ send · ⇥ complete · ctrl+q quit
↑ 594 · ↓ 34 · total 628                                      ctx 628/262k (0%) · free
Auto · Normal development inside the workspace, with the floor still on.  ⇧⇥ cycle
```

The prompt's top edge carries the status and the run's age on the left and the
session name on the right (the name is dropped first on a narrow terminal).
Below it, one line names what is answering — `model · provider · thinking` — and
the next holds the counters beside the metrics, each compact (`12.3k`, `262k`).
A metric the provider never reported takes no room and no word: the footer says
nothing rather than `unavailable`, and no counter appears until something ran.

Glyphs come from a Nerd Font by default; `--icons ascii` (or `HARNESS_ICONS=ascii`)
switches to a single-width fallback on a terminal without one, and the footer
stacks its pairs into one column below 96 columns.

The interface captures the mouse so the wheel scrolls the conversation instead
of the terminal's scrollback (hold Shift to select text as usual), and the
completion list — commands, skill names, `@paths` — takes the full width of the
screen. Arrow keys move the cursor and the completion highlight, never the
transcript: `PageUp`/`PageDown` scroll a page and `Ctrl+E` jumps back to the
newest output.

## Documentation

The [documentation index](docs/README.md) lists every document with what it
answers. The main ones:

| Document | Contents |
|---|---|
| [docs/architecture.md](docs/architecture.md) | crates, dependency rule, data flow, design decisions |
| [docs/pi-mapping.md](docs/pi-mapping.md) | how Pi's states, events, loop, queues and hooks map to Rust |
| [docs/extensions.md](docs/extensions.md) | writing an extension: contracts, lifecycle, worked example |
| [docs/skills.md](docs/skills.md) | skill package format, discovery, invocation, marketplace |
| [docs/designs.md](docs/designs.md) | designing the prompt, the messages and the modal |
| [docs/interactions.md](docs/interactions.md) | the frontend-agnostic interaction contract, its lifecycle and the TUI component |
| [docs/compaction.md](docs/compaction.md) | `/compact`, the automatic threshold, overflow recovery, checkpoints and what a summary keeps |
| [docs/guardrails.md](docs/guardrails.md) | security gateway, modes, rules, Bash analysis, sandbox, limits |
| [docs/sessions.md](docs/sessions.md) | persisted sessions, `/session`/`/resume`, the Ctrl+S picker, the All/Workspace tabs, resuming across workspaces, per-session scratch isolation |
| [docs/testing.md](docs/testing.md) | test matrix, live smoke, zellij end-to-end procedure |
| [docs/limitations.md](docs/limitations.md) | deliberate deviations, scope exclusions, known gaps |
| [docs/report.md](docs/report.md) | final report, including the zellij validation table |
| [docs/audit-provider-agnostic.md](docs/audit-provider-agnostic.md) | the provider-agnosticism audit, its benchmark, and what has been fixed since |
| [docs/benchmarks/](docs/benchmarks/) | measured costs: token estimate, agent snapshot, transcript cache |
| [CHANGELOG.md](CHANGELOG.md) | what changed in each release |

## Extension packages

A provider need not be linked into the binary. A **package** is a directory with
a `manifest.toml` and a program; the runtime discovers it, compiles it into a
cache the user owns, starts it, and talks to it over a versioned protocol of JSON
lines — so an extension can be updated, or written in another language, without
rebuilding `own-harness`. No Rust ABI is involved, and `unsafe` is still
forbidden.

```text
/usr/lib/own-harness/extensions/<id>/          the package's, read-only
~/.config/own-harness/extensions/<id>/         your own
~/.cache/own-harness/extensions/<id>/<hash>/   build trees
```

```bash
own-harness --list-extensions        # what was found, and why it cannot run
own-harness --trust-extension demo   # approve a user package's sources (it compiles)
```

A source package declares `harness-sdk = { path = "sdk/harness-sdk" }` and
compiles against the installed SDK at
`/usr/share/own-harness/sdk/{harness-core,harness-sdk}`; the host links that
directory into the build tree, so the same manifest works for a root-owned system
package and a user one. A user package is compiled only after it is approved, and
the approval is bound to its content — editing it asks again. A prebuilt user
package is approved the same way: it is code too. A package installed by the
distribution package ships prebuilt, is trusted by provenance and needs no
toolchain. Every provider package that is discovered is hosted, so two vendors
are two packages; `/reload`
re-reads both roots, so a package installed or edited while the application is
running is picked up there. Today providers run as packages; tools, policies,
commands and frontends are still linked in, and a package that announces one of
those is refused at the handshake instead of started half-way.
[`docs/extensions.md`](docs/extensions.md#8-packages-an-extension-that-is-not-compiled-into-the-binary)
has the manifest, the protocol and the trust model.

Which interface a bare `own-harness` opens is `--frontend <id>`, a bare argument
(`own-harness agent-tui`), or `frontend = "agent-tui"` in
`~/.config/own-harness/config.toml`; an unknown id is an error that lists what is
registered.

## Repository layout

```text
crates/harness-core/                       the engine: contract, agent loop, providers,
                                           tools, sessions, commands, extension host
crates/harness-sdk/                        extension development kit: contract facade,
                                           generic provider, protocols and transport
extensions/command-code-provider-no-official/   provider extension: catalog parser, profile,
                                           external CLI auth, vendor policies
extensions/guardrails/                     security extension (policy, `bash` tool, modes, analyzer, sandbox)
extensions/agent-tui/                      frontend extension
app/own-harness/                           composition binary
docs/                                      architecture, mapping, testing, report
.github/workflows/ci.yml                   the same gates, one job per step
.github/workflows/e2e-live.yml             the live provider run, dispatched by hand
scripts/check.sh                           verification gate + boundary assertions (step by step too)
scripts/e2e-zellij.sh                      real-terminal end-to-end validation
scripts/e2e-sessions-zellij.sh             session selector, scripted provider (no quota)
PKGBUILD                                   Arch package: binary, Landlock launcher, SDK, bundled provider package
CHANGELOG.md                               release notes
LICENSE                                    MIT
```

## License

MIT. See [LICENSE](LICENSE).
