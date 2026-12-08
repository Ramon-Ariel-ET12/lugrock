# Limitations and deliberate deviations

Honest boundaries of this MVP. Nothing here is an accident.

## Out of scope (by the brief)

GUI, web frontend, databases, MCP, dedicated read/write/edit/grep tools,
subagents, dynamic library loading/ABI, extension marketplaces, other concrete
providers. Extensions are not *libraries* loaded into the process (that is the
ABI this project refuses); they are **packages** — processes speaking a versioned
protocol, described in [extensions.md](extensions.md#8-packages-an-extension-that-is-not-compiled-into-the-binary). (Sessions, compaction, skills and a session selector are implemented;
their own limits are in [sessions.md](sessions.md),
[compaction.md](compaction.md) and [skills.md](skills.md).)

## Providers and model metadata

* **The live catalog publishes less than the descriptor can carry.**
  `GET /provider/v1/models` returns ids, names, context windows and endpoints;
  it has no pricing, modalities, reasoning or maximum-output fields today. The
  descriptor has slots for all of them, but the extension only fills a slot when
  the API provides evidence. It does **not** guess capabilities from model-id
  families (the official pi provider does, for `claude-*`/`gpt-*`/`google/*`);
  absent metadata is `Unknown`, not `Supported`. A model can therefore support
  tools or vision without the catalog saying so.
* **Pricing is unavailable, not zero.** Non-free models are `CostClass::Unknown`
  until the API publishes prices, and the extension refuses to call them unless
  `CMD_ALLOW_PAID=1`. This is a local cost policy, not an API rule; the live
  prices are on `commandcode.ai/models`.
* **`CMD_ALLOW_PAID` does not override a plan restriction.** A 403
  (`MODEL_NOT_IN_PLAN`, region, content policy) is reported as
  `PermissionDenied`; retrying or changing the cost gate cannot fix it.
* **Refresh keeps stale data.** A failed catalog refresh keeps the previous
  models and marks the provider `stale`; a provider whose *first* load failed is
  `unavailable` until an explicit refresh or `/reload`. There is no background
  retry, so a temporarily offline provider does not generate requests forever.
  A successful refresh does not re-select the running model, because switching
  models mid-session is a user decision (`/model` or `--model`).
* **The 32 MiB limit is enforced before the request is sent.** The check covers
  the serialized JSON body; the message tells the user to drop earlier images or
  compact the transcript. A body that the upstream rejects for a different
  reason is still classified from its response.
* **SystemOne is not implemented.** `/provider/v1/systemone` answers typed
  decision questions with probabilities, never a chat message, and has no
  representation in the provider contract. Decision models are absent from the
  live model list today; a future extension would need a new capability, not a
  new `ModelInfo` protocol.
* **The Messages route is conditionally live-tested.** Free models are served on
  chat/responses; the Messages path was verified live against
  `deepseek/deepseek-v4.1-flash` (a documented Messages model), not against a
  Claude model, because those require a higher plan. Thinking parameters are
  derived from the official provider reference and the Anthropic protocol, not
  from Command Code's docs: adaptive for newer Claude models, budget form
  otherwise, sent only when a level is requested. Tool-result images are not
  encoded for Messages.
* **External MCP/built-in tools are never claimed.** The Requests encoders send
  function tools only, matching the official provider; nothing assumes remote
  MCP or provider-hosted tools exist.

## Tools

* **One extension tool: `bash`.** Deliberate. A shell covers reading, searching,
  editing, building and testing, and models reach for it more reliably than for a
  set of narrow tools. Nothing in the runtime is bash-specific: the tool is an
  extension (`extensions/guardrails`, which owns it because it also governs it),
  and `web_search`, `ask_user` or `write_plan` can be added as sibling extensions
  without a core change. The runtime also registers its own `session_name` tool
  when a session store exists.
* **A permission gateway, not a container.** Every `bash` call is evaluated by
  Guardrails before it runs (modes, rules, Bash analysis, sensitive floor), and
  `ask` prompts before a risky call. On Linux a Landlock launcher confines writes
  and can deny TCP/UDP; it is not a full sandbox (no read restriction, no
  namespaces, no seccomp), and it is absent on kernels without Landlock — the
  policy then says so, and `sandbox.mode: required` refuses rather than running
  unconfined. The harness process itself is not sandboxed. See
  [guardrails.md](guardrails.md).
* **Each call is a fresh shell.** `cd` and exported variables do not persist
  between calls; chain them (`cd x && make`) instead. A persistent session is a
  possible future extension, not a current feature.
* **Sequential by design.** Shell commands have side effects, so `bash` declares
  `ToolExecutionMode::Sequential` and the batch runs one call at a time.
* **Output is bounded, not streamed.** The tool returns text the model reads, not
  live output: head and tail of each stream are kept (32 KiB by default) and the
  middle is elided with a byte count. There are no `tool_execution_update`
  progress events for a running command.
* **A non-zero exit is an error result** with the code in the text and in
  `details.exit_code`; the model sees the failure rather than a silent success.
* **The model is told about the tools, but it can still ignore them.** The prompt
  section makes "I have no tools" unlikely, not impossible: a small model may
  still answer from memory. The runtime cannot force a call.

## Interface designs

* **Two designs, selected at startup.** `claude` (default) and `cards`, chosen by
  `--design` or `HARNESS_DESIGN`. There is no live switch, no per-design file, and
  no theme directory yet; a design is a trait, but only the in-process built-ins
  are wired to the CLI.
* **Cards are outline and text only.** No background fill, by design; the caption
  carries the block's color and the walls use the palette's `border` role.
* **Below 12 columns, or when a caption does not fit, a framed block degrades to a
  marker line** rather than drawing a broken frame.
* **The prompt box takes three rows** in both designs; a terminal shorter than
  that falls back to the single-line prompt.
* **The completion list is borderless in `claude`** (a header line over a
  highlighted list) and framed in `cards`. Paths stay one directory level deep;
  commands complete only at the start of the line (a slash mid-sentence is plain
  text). The design only changes how the list looks.
* **A command menu turns enter into "run the highlighted command".** With `/re`
  typed, enter runs `/reload`; the line is not sent as a prompt.
* **No diff block yet.** The design supports any open block name, but no tool
  produces a diff, so nothing asks for a `diff` style.

## Instructions

* **`AGENTS.md` is read at startup**, from the harness config directory and the
  working directory's ancestors, capped at 32 KiB per file and 96 KiB total. A
  `/reload` re-runs extensions, not the instruction scan; edit the files and
  restart to change them.
* **No per-subdirectory instructions mid-session.** The chain is computed once for
  the working directory; a file in a directory the agent later visits is not
  pulled in automatically.
* **The config directory holds `AGENTS.md` and `config.toml`**; the theme/palette
  loader that will live beside them is not built yet.

## Skills

* **`allowed-tools` is advisory unless `enforce_allowed_tools` is on.** Even then
  it can only narrow what the model may call while the most recently activated
  skill declares it; the harness hooks and the tool runtime stay authoritative.
  It is metadata, not a sandbox.
* **No isolated execution.** A skill runs in the same session, with the same
  tools and transcript. There is no subagent to hand it to, so "run this skill
  alone" means "ask the model to use only the tools it lists".
* **Skills are not re-read while a session runs.** The body is read at
  activation; editing `SKILL.md` afterwards needs a new activation or restart.
  Discovery is re-run by `/reload` and by a marketplace install/remove.
* **The marketplace needs Node.js 22.20+ and network access.** The CLI (`npx
  skills`) is the only path to skills.sh; without it the commands fail with the
  reason instead of falling back to another marketplace or to GitHub search.
  Installs land where the CLI puts them (`.agents/skills`), not in an arbitrary
  directory.
* **Installation scope is one or the other.** `/skills <name>` installs into the
  project scope by default (`--skills-scope global` switches the whole session),
  and a skill installed in the other scope stays invisible until a restart.
* **YAML is a subset.** Anchors, tags, flow maps and multi-document streams are
  not understood; a package using them is reported, not guessed at.
* **`agents/` is indexed but not interpreted.** Vendor per-agent files are listed
  and readable; no agent-specific override logic exists yet.

## Commands

* **A command runs to completion before the next key is read.** The interface
  awaits it, so a command that downloads (`/skills <name>`) blocks the prompt line
  for its duration; progress is not streamed.
* **Commands cannot draw.** They return notices, an error, a prompt or quit; a
  command that wants a full-screen view has to be a frontend instead.
* **`/context` writes a file, it does not page.** The markdown lands in
  `<config dir>/exports/request.md` and the transcript names the path; open it in
  an editor or a pager.
* **A command does not survive its extension.** Reload releases the capabilities
  of a failed extension, so its commands disappear from `/help` on the next
  refresh.

## Interface

* **The mouse is captured** so the wheel can scroll the transcript rather than the
  terminal's scrollback. Selecting text with the mouse then needs the terminal's
  own bypass (usually holding `Shift`); `Ctrl+Shift+C`-style copy shortcuts are
  unaffected.
* **Scrolling is instant, not animated**, and only three inputs drive it: the
  wheel, `PageUp`/`PageDown` and the automatic follow of new output. Arrows stay
  on the input line and the completion list.
* **The transcript is cached, not virtualised.** The rendered lines are rebuilt
  when the transcript, the width, the design, the palette, the glyph pack, the
  notices or the instructions change — not on every frame — but a change still
  materialises the whole line vector and the drawer renders all of it. A session
  of tens of thousands of turns would need windowing; the measured cost at 400
  turns is 1.5 ms per frame (see
  [benchmarks/transcript-cache.md](benchmarks/transcript-cache.md)).
* **A document copied with `Alt+C` goes through OSC 52**, so the terminal decides
  whether to accept it. A terminal with clipboard integration disabled ignores the
  sequence; the interface still reports that it sent it.

## Interactions

* **One request is presented at a time.** The runtime keeps any number pending and
  each resolves independently, but the TUI shows them in core order: a second
  request waits (visible only after the first is answered) instead of stacking
  dialogs.
* **Text fields are single-line.** A text request and the form's text fields take
  one line; a long value scrolls inside its field rather than wrapping. Long prose
  belongs in the prompt line, not in an interaction.
* **No pointer input.** The picker is keyboard-only by design; the mouse wheel is
  ignored while it is open so the transcript does not scroll behind it.
* **Rows are measured in terminal columns, not bytes.** Every row is clipped and
  padded to the block width using `unicode-width`, so CJK and emoji stay inside
  it. A terminal that renders East Asian *ambiguous* glyphs (the `↑↓`, `⏎`, `⇥`,
  `·` hints) two cells wide may leave trailing padding short by a column; the
  content and the keys are unaffected.
* **A very small terminal truncates the picker.** The block sits in the prompt
  area and takes its rows from the transcript; the rule, the header and the key
  hints are kept, and on a terminal with no room the body (options, notes, an
  error line) is dropped first rather than pushing the prompt off the screen.
* **No listener on the contract.** A hook or tool asks and awaits; there is no
  "interaction started/finished" callback for extensions that want to observe
  someone else's request.
* **No web or GUI frontend yet.** The contract, the routing and the events are
  serializable and frontend-independent, and a non-terminal frontend is covered by
  tests, but only the Ratatui frontend ships.
* **Few consumers ship yet.** `/model` (runtime-delivered), the session picker
  (frontend-local) and the Guardrails `ask` are the only ones; a multi-select, a
  form or a text prompt has no product feature behind it, so those shapes are
  proven by tests rather than reachable from the interface.

## Input timing

* **A prompt typed while a run is genuinely working becomes a steering message**
  (drained at the next turn boundary), as in Pi.
* **A prompt typed while an aborted run is still settling is handed back** to the
  input line with a notice, because that run is past its last drain point and a
  queued message would be lost. Press enter again a moment later.

## Deviations from Pi, and why

| Area | Pi | Here | Why |
|---|---|---|---|
| Prompt completion | `await agent.prompt()` resolves after the run | `prompt()` returns a `RunId` immediately; completion via `agent_end`/`wait_for_idle()` | a frontend event loop must stay responsive while streaming |
| Unreported usage fields | `cacheWrite`/`reasoning` are numbers, `0` when absent; `cost` is always a number | `Option<u64>` / `Option<Cost>` | "never represent unavailable pricing as zero" (brief §13); a `0` cache-write or cost would be a fabrication |
| Provider dispatch | `pi-ai` keys adapters by `api` and owns the encoders | the core owns the adapters and a `GenericProvider`; a standard extension declares a profile, a nonstandard one implements `Provider` | vendor facts stay out of the engine, and generic HTTP/serialization stay out of extensions |
| Block events | nine variants (`text_start`, `thinking_delta`, `toolcall_end`, …) | six variants with a `BlockKind` | identical observable behaviour, less matching code |
| `convertToLlm` | converts custom `AgentMessage` roles | not implemented | the transcript is always LLM-shaped; there are no custom roles |
| `transformContext` | used for pruning/compaction | not implemented | compaction is out of scope |
| `prepareRequest`/`prepareNextTurn` | may replace the context (messages, model, level) | may adjust model, thinking level and output cap, not the transcript | a hook must not be able to desynchronise state from the next request |
| Tool argument validation | full JSON-Schema validation via TypeBox | must be a JSON object (plus provider-reported `arguments_error`) | `jsonschema` would be a new dependency for a capability no MVP tool needs; tools validate their own arguments |
| Hooks | assignable fields on the agent | `AgentHooks` with trait objects | same extension points, typed |
| Frontends | the application calls the agent directly | `FrontendApi` facade | a frontend must not get mutable runtime access |

## Command Code specifics

* **The live catalog publishes no prices and no free flag.** Free is claimed only
  from a `:free` id suffix or a published zero price. At the time of writing the
  catalog has exactly two such models: `recursive/flint-v1.0:free` and
  `stealth/glyph-cluster:free` ("free while the tier lasts", up to 1000 requests
  a day). Everything else is `Unknown` and is refused unless `CMD_ALLOW_PAID=1`.
* **Cost is therefore unknown for every model**, not `$0`. Account credits are
  unknown too: the provider API exposes no balance endpoint, and the extension
  does not invent one. The footer leaves both out rather than print
  `unavailable`, so a free model shows `free` and a paid one shows nothing until
  it has a price to report. A paid model with published pricing would show a
  computed estimate instead.
* **The Anthropic `/messages` route is implemented and fixture-tested but not
  validated live.** No free model advertises `/messages` (it is Claude-only), and
  the free-model rule forbids paying for that one call. The decoder follows the
  documented Anthropic SSE shape (`message_start`, `content_block_*`,
  `message_delta`, `message_stop`) and the request encoder follows the documented
  payload (`system`, `tools[].input_schema`, `tool_result` blocks).
* **ZDR and the free tier are incompatible.** `CMD_ZDR=1` on the free models
  answers `422 cmd_zdr_no_providers`, by design at the provider. The header and
  the error path are implemented and unit-tested; the live end-to-end run leaves
  ZDR off.
* **Tool arguments are assembled, not streamed deltas.** Reasoning and text are
  forwarded per delta; tool-call argument fragments are accumulated and emitted as
  one `tool_call_end`. The event stream still carries the complete call.
* **Reasoning is echoed back only as text.** Assistant reasoning is not replayed
  into the request (no `reasoning_content` echo), which some providers use for
  cache/quality. Chat Completions works without it; this is the first thing to add
  if a model starts complaining.

## Runtime specifics

* **The environment file is the user's, not the workspace's.** `.env` is read from
  the harness config directory (`$HARNESS_CONFIG_DIR`, `$XDG_CONFIG_HOME/own-harness`,
  `~/.config/own-harness`) or from an explicit `--dotenv PATH`; the working
  directory and its parents are never searched, because a cloned repository could
  otherwise point the config directory, the sandbox launcher or the shell
  somewhere of its choosing.
* **A workspace Guardrails file may only tighten.** `redact: false`,
  `sandbox.mode: off`, `sandbox.network: allow`, `sandbox.launcher`,
  `sensitive.allow` and redefinitions of the built-in modes are user-only, and a
  workspace file that sets them is told so in `/guardrails`. This is a behaviour
  change from the first release, where the workspace file won.
* **`abort()` during connect** is reported as `Operation aborted` even though the
  provider returned a cancellation error: the run token is the authoritative
  reason. A provider-internal cancellation that is not a run abort keeps its own
  text.
* **A provider that ignores the cancellation token** still cannot hang the run:
  the streaming loop races the stream against the token and synthesizes the
  aborted message. The HTTP connection is dropped when the stream is dropped.
* **One live transcript per harness, but sessions persist.** Each turn is
  written to `<sessions dir>/<id>/session.json`, and a frontend can list and
  resume sessions (`Ctrl+S`, or `/session` with `/resume` as its alias). There
  are no branches and no rewind: resuming
  continues a session, it does not fork one. See [sessions.md](sessions.md).
* **Tool results are not part of context accounting** in the way a compaction
  aware app would do it: context tokens come from the last assistant usage, per
  Pi's `calculateContextTokens`.
* **Frontends run concurrently and all must finish.** `Harness::run()` awaits
  every registered frontend; with none registered it returns immediately. There
  is no "first frontend to exit wins" policy yet.
* **Extension registration is compile-time.** No dynamic loading, no ABI. The
  composition layer decides which extensions exist.
* **`/reload` re-runs the lifecycle, it cannot re-import code.** Compiled
  extensions cannot be swapped at runtime, so a reload refreshes catalogs,
  credentials, configuration and registrations — not behaviour. An extension
  whose `initialize` is not idempotent will fail on reload (it is then reported as
  `Failed`, and the rest of the harness keeps running).
* **Reload is refused while a run is active** (`AlreadyRunning`): swapping a
  provider under a streaming request is not attempted, by choice.
* **Only `Provider` and `Frontend` capabilities are implemented.** `Capability`
  and `CapabilityKind` already name tools, storage, context, middleware and
  observability, and `register_capability` rejects them with a precise error until
  they exist.
* **Themes are not loaded from disk yet.** The palette is data-driven (role
  strings → colors, open role set, dotted fallback) and `HARNESS_PALETTE_OVERRIDES`
  exercises the same seam a `settings/themes/<name>` loader will use, but there is
  no theme directory, no variant switching beyond the `variant` field, and no live
  palette reload. `/reload` re-runs extensions; it does not re-read a theme.
* **The default glyphs need a Nerd Font.** Roles and metrics are drawn with Nerd
  Font icons; on an unpatched terminal they render as boxes or blanks. Run with
  `--icons ascii` (or `HARNESS_ICONS=ascii`) there — every slot has a single-width
  character fallback, verified by a unit test.
* **Attachments are prompt text, not a first-class type.** `@path` support lives
  in the TUI: references are resolved against the working directory and appended
  as delimited `<attached …>` blocks. There is no image/attachment content type in
  the public API yet, no `@` references for other frontends, and the caps are
  deliberate (48 KiB per file, 192 KiB per prompt, 200 entries and depth 3 for
  directories; binary files are replaced by a note).
* **Logging in TUI mode goes to a file** (`own-harness.log` by default) because
  stdout/stderr belong to the interface. `HARNESS_LOG` selects the filter.

## Context compaction

Compaction is summarization, and summarization is lossy. The checkpoint keeps what
the template and the focus ask for; a detail nobody wrote down is gone from the
*request*, though it stays in the session file.

- The token measure is a local estimate (one token per four UTF-8 bytes plus
  overhead). It over-counts, which is the safe direction, but it can disagree with
  the provider; provider-reported prompt tokens replace it after the next response.
- A model that publishes no context window gets no automatic threshold. Only
  overflow recovery applies there.
- One checkpoint is active at a time. Older checkpoints are recorded in the
  session file but there is no API to rewind to one.
- Compaction runs in the foreground: on `/compact`, or before the request that
  would otherwise overflow. There is no background "summarize early and hold it"
  pass, because keeping an unused summary valid would need a second snapshot and
  invalidation protocol for a failure mode the foreground pass already covers.
- The summary request spends tokens, including provider "thinking" output that the
  request cannot switch off on every model. Its usage is added to the session
  totals; cost only when the catalog publishes a price.
- `/compact` is refused while a run is active: the transcript is still growing.
  The command says so instead of summarizing half a turn.
- If the summarization request itself exceeds the model's limit, the compaction
  fails and the previous context stays in force; there is no recursive reduction
  of the summarization input.
- See [compaction.md](compaction.md) for the full design and the template.

## Credentials

* **No token refresh.** A credential is stored and handed back verbatim, so a
  provider whose access token expires must refresh it itself (inside
  `set_credential` or before a request). Command Code's keys do not expire.
* **One credential per provider.** A second account means signing in again.
* **The browser flow needs the vendor CLI.** Command Code's authorization
  endpoint is not public, so `Browser` starts `cmd login` and waits for the file
  it writes. Without the CLI, the pasted-key method is the only path — and the
  error names the command to install.
* **`/login` is one flow at a time** and refuses while a run is active.

## Extension packages

* **Only providers run as packages today.** Tools, policies, commands, modes and
  frontends are still linked into the composition binary; their process adapters
  are the next stage. A package that announces one of them is refused at the
  handshake rather than started half-way.
* **A user package needs approval before it runs**, because compiling runs its
  build script and a binary is code either way. The approval is bound to the
  content fingerprint, so editing the package asks again. A system package is
  trusted by provenance.
* **`cargo` is needed only for user packages.** Bundled extensions ship prebuilt,
  which is why `rust` is an optdepend of the package rather than a dependency.
* **One process per package.** A crash is a failed extension, not a failed
  session, and a hung one is killed on shutdown — but each package costs a process
  and its memory.
* **The trust model is content, not identity.** Two packages with the same id from
  different sources are different approvals, and moving a trusted package to a new
  directory asks again.
* **A system package is trusted as delivered.** The package manager's signature
  is the guarantee; nothing here verifies its binary against its sources. A user
  package is approved, but approval means "the user read/installed this", not a
  build from source.
* **The process boundary is isolation, not a sandbox.** The child gets a stripped
  environment, its own working directory, a frame-size cap and call timeouts; it
  does not get a private network, a confined file system or a cgroup. `network`
  in a manifest is declarative; `credentials` and `interactions` are enforced
  because the host is the one handing them over.
* **Two instances building the same package** use the same cache directory; the
  build is atomic per fingerprint (the marker is written last), so neither loads
  a partial tree, but one may wait on the other's `cargo` and repeat the work.
* **Only provider packages are hosted.** A package that also announces a tool, a
  command or a frontend is refused at the handshake rather than half-started.
