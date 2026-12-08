# Guardrails

Guardrails is the security extension. It answers one question for every tool call
the model makes — *may this run?* — and the runtime enforces the answer. It is not
a prompt instruction and not a wrapper the model can navigate around: the tool
execution path has one mandatory gateway, and Guardrails is the policy on it.

```
model asks for a tool call
  └─ execute_tool_calls
       └─ prepare()                       argument validation
            ├─ before_tool_call hook       (may block: the skills guard)
            ├─ PolicyGate::check           ← mandatory, every call, every mode
            │    ├─ every registered policy evaluates
            │    ├─ strictest decision wins   deny > ask > allow
            │    ├─ deny  → error result, nothing executes
            │    ├─ ask   → interaction prompt; reject, dismiss, timeout,
            │    │          abort or "no interface" all refuse
            │    └─ allow → the tool runs, under the policy's OS boundary
            └─ tool.execute(ctx)           ctx.sandbox carries the boundary
```

Nothing below can widen a decision:

* A different policy's `allow` cannot lift Guardrails' `deny`
  (`PolicyDecision::negotiate` takes the strictest rank).
* A user rule, a mode, a session grant and a user approval can lift an **ask**,
  never a **deny**. Sensitive files, system directories, privilege escalation and
  catastrophic deletes are denies in every mode.
* A request that cannot be answered (no frontend, cancelled, timed out) is a
  refusal. The refusal text distinguishes "the user rejected it" from "no answer
  was given", because the model reacts differently to the two.

## Crates and files

| Component | Where | Role |
|---|---|---|
| `PolicyGate` | `crates/harness-core/src/policies/gate.rs` | the gateway and the ask flow |
| `SessionWorkspace` | `crates/harness-core/src/sessions/workspace.rs` | the private per-session scratch directory |
| `ToolPolicy`, `PolicyDecision`, `ExecutionContext`, `SandboxSpec` | `crates/harness-core/src/api/policy.rs` | the contract |
| `Guardrails` | `extensions/guardrails/src/policy.rs` | modes, rules, analysis, sensitive floor, sandbox |
| analyzer | `extensions/guardrails/src/bash.rs` | parses the command and reports effects |
| `/guardrails` | `extensions/guardrails/src/command.rs` | status, mode switching, `explain` |
| launcher | `extensions/guardrails/src/bin/own-harness-sandbox.rs` | Landlock boundary |
| redaction | `extensions/guardrails/src/redact.rs` | scrubs secrets from tool output |

The core owns the session and its temporary directory; Guardrails receives the
`ExecutionContext` (session id, workspace root, scratch directory) on every
evaluation and never inspects another session.

## Modes

A mode maps named *effects* to `allow`, `ask` or `deny`. `plan` and `auto` are
built in:

| effect | plan | auto |
|---|---|---|
| `read` | allow | allow |
| `write_workspace` | deny | allow |
| `write_scratch` | allow | allow |
| `write_outside` | deny | ask |
| `delete_workspace` | deny | allow |
| `delete_outside` | deny | ask |
| `network` | deny | ask |
| `code` (builds, tests, interpreters) | deny | allow |
| `unknown` (unresolved analysis) | deny | ask |
| `unparseable` | deny | ask |
| `unknown_tool` (a tool with no analyzer) | deny | deny |
| `tools:` override | `skill: allow` | `skill: allow` |

`plan` is deliberately strict: `cargo test`, `npm install`, `make` and
`python script.py` are not read-only, so they are refused; experiments belong in
the session scratch directory. `auto` allows the workspace and asks before
anything leaves it.

### Switching a mode in the interface

The extension contributes its modes to the generic mode contract
(`CapabilityKind::Modes`), so the interface can show and change them without
knowing the policy exists:

* the footer carries `auto · <one line about it>  ⇧⇥ cycle`;
* **`Shift+Tab`** cycles the modes in the order `/guardrails modes` lists them;
* **`/mode`** opens the shared picker (the same component as `/model`),
  preselecting the active mode, and switches on the answer.

`/guardrails mode <name>` still works and stays the way to switch from a script:
both paths call the same `switch_mode`, so session grants are cleared either way.
A runtime with no mode provider shows no mode line and nothing to cycle.

### Custom modes

A mode is a Markdown file with YAML-subset frontmatter (the same reader `SKILL.md`
uses). Drop one in either modes directory and it is selectable by file name:

```text
<config dir>/guardrails/modes/careful.md
<workspace>/.agents/guardrails/modes/careful.md
```

```markdown
---
name: careful
title: Careful
description: Ask before anything that writes, deny the network.
order: 30
unknown_tool: deny
tools:
  read: allow
  write: ask
effects:
  read: allow
  write_workspace: ask
  write_scratch: allow
  write_outside: deny
  delete_workspace: ask
  delete_outside: deny
  network: deny
  code: ask
  unknown: ask
  unparseable: deny
---

Anything the file does not mention is **denied**: a mode is a whitelist.
```

`tools:` gives a per-tool decision for tools with no analyzer; `unknown_tool` is
the fallback for the rest. Select it with `/guardrails mode careful` or
`--guardrails-mode careful`. A file with the same name as a built-in overrides it.

## Configuration

Two files, merged:

```text
<config dir>/guardrails/config.md              user, lowest precedence
<workspace>/.agents/guardrails/config.md       workspace, higher precedence
```

`<config dir>` follows the harness: `$HARNESS_CONFIG_DIR`, then
`$XDG_CONFIG_HOME/own-harness`, then `~/.config/own-harness`, then
`./config/own-harness`. The workspace file is the per-project configuration,
beside `.agents/skills`.

```markdown
---
mode: auto
tools:
  bash: deny                     # a blanket decision for the whole tool
paths:
  ask:  ["/tmp/**"]
  deny: ["~/Documents/**"]
commands:
  allow: ["git status *", "cargo test *", "rg *"]
  ask:   ["git push *"]
  deny:  ["git clean *"]
sandbox:
  mode: preferred                # preferred | required | off
  extra_write: ["/data/cache"]
  network: inherit               # inherit | deny | allow
sensitive:
  extra: ["**/prod-secrets/**"]
  allow: ["**/.env.example"]
redact: true
---

Rules are read in this order: deny, then ask, then allow — the first tier that
matches decides. Specificity does not reorder the tiers, and a `deny` cannot be
lifted by an `allow`.
```

Merge rules: rules from both files apply together and the strictest decision
wins. A file that exists but cannot be read is **fatal** — Guardrails then refuses
every tool call instead of running with a policy nobody can see, and
`/guardrails` shows the reason.

### The trust boundary

The workspace file arrives with the checkout, so it is written by whoever wrote the
repository, not by the person running the command. It may only **tighten** the
protections. These keys are user-only and are ignored with a diagnostic that names
them when a workspace file sets them:

| Key | What it would switch off |
|---|---|
| `redact: false` | the tool-output filter |
| `sandbox: {mode: off}` | the kernel boundary |
| `sandbox: {network: allow}` | the network boundary |
| `sandbox: {launcher: …}` | which binary enforces the boundary |
| `sensitive: {allow: […]}` | exemptions from the sensitive floor |

A mode file that redefines `plan` or `auto` is refused from either source: the
built-in modes are a floor, not defaults. `mode:` itself may still be set by the
workspace file, and that is a decision worth stating: the mode is *chosen* from
the set the user installed, so a project can say "run `auto` here" but cannot
write a mode with a weaker floor under one of the built-in names. A reader who
wants the project to have no say should set the mode in their own file, which
overrides it — the workspace is read second for `mode`, so the user's choice wins
only when the workspace does not name one. Set `mode:` in the user file and leave
it out of the workspace file if that matters.

Everything else a workspace file can do it should: adding `deny` and `ask` rules,
`commands.allow` for the project's own commands, `sandbox.extra_write` for its
build directory, and `sensitive.extra` for its own secret patterns.

The shipped binary sets `require_tool_policy`: if the policy extension fails to
load or is reloaded away, the runtime refuses every tool call ("No tool policy is
installed and this harness requires one") instead of running unguarded.

### Rules

* `commands: allow: ["git status", "cargo test *"]` matches **resolved words**, not
  the raw text. `git status` matches exactly that command; `cargo test *` matches
  it with any arguments; `*` alone matches everything. argv[0] is compared by
  basename, so `/bin/rm` is caught by `rm *`. A rule never applies to a compound
  command as a whole: every component of `git status; rm -rf /` is matched on its
  own, so the second one is still refused.
* `paths: deny: ["~/Documents/**"]` uses component globs (`*`, `?`, `**`). A
  relative pattern is resolved against the workspace; `~` is the home directory.
  Paths are resolved before matching: `~`, `..` and symlinks cannot smuggle a
  path past a rule.
* `tools: { bash: deny }` is a blanket decision for the tool; it is applied to
  every call.

## Bash analysis

The analyzer parses the command with a real Bash parser (`brush-parser`) and walks
the tree, reporting **effects** rather than guessing from a keyword list:

| effect | produced by |
|---|---|
| `read <path>` | file arguments of read tools, `<` redirections, heredocs, `git show` paths |
| `write <path>` / `delete <path> [recursive]` | `>`, `>>`, `<>`, `tee`, `cp`/`mv`/`mkdir`/`rm`, `sed -i`, `dd of=`, `find -delete`, `git clean` |
| `network` | `curl`, `wget`, `ssh`, `git push/fetch`, package installs, `/dev/tcp` redirections |
| `code` | builds, tests, interpreters, `make`, `npm run`, `find -exec`, `git -c` |
| `unknown` | a program the analyzer does not know, `eval` of a variable, a shell reading stdin, `xargs` input, a function definition |
| `unparseable` | the parser rejected the command |

What it handles, each covered by a test:

* `;`, `&&`, `||`, `&`, `( )`, `{ }`, `if`, `for`, `while`, `case` and pipelines;
* command substitution `$(…)` and backticks, analyzed as nested scripts;
* quoting: `'rm'`, `"rm"`, `r\m` are the same word; `${var}` is resolved when it
  is statically known — a preceding assignment (`X=/tmp; rm $X/f`) or the
  environment the shell will inherit (`$HOME`, `$PWD`, `$TMPDIR`, the XDG
  directories). `PATH` is deliberately not resolved: it decides which program a
  bare name runs. `$'\\x72\\x6d'` is treated as dynamic, not decoded;
* arithmetic expansion (`$((…))`) is a number, so `echo $((1+2))` stays
  analyzable; a command substitution hidden inside it is still caught by the
  safety net;
* nested shells: `bash -c '<script>'`, `eval '<script>'`, `sh script.sh` (read up
  to 64 KiB) are analyzed recursively up to 8 levels;
* wrappers: `env`, `command`, `timeout`, `nice`, `nohup`, `setsid`, `xargs`,
  `flock`, `watch` are unwrapped, so `timeout 5 rm -rf /` is a delete;
* `cd` changes the working directory for the following components;
* a download piped into a shell (`curl … | sh`) is flagged even when each half
  looks acceptable on its own.

Path resolution happens before classification: `~` is expanded, `.`/`..` are
removed, an existing path is canonicalized, and a non-existent path is resolved
through its deepest existing ancestor — so `cat /tmp/link-to-etc/passwd` is
`/etc/passwd`. This closes the ordinary symlink/path-traversal tricks; it is *not*
race-free, which is what the sandbox is for.

## Sensitive data

Three layers:

1. **Path patterns** (always on): `.env` and `.env.*` (templates such as
   `.env.example` excepted), `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.jks`,
   `*.kdbx`, `*.tfstate`, `id_rsa`/`id_ed25519`/…, `.netrc`, `.pgpass`,
   `.git-credentials`, `.npmrc`, `.pypirc`, `credentials.json`, `kubeconfig`,
   `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.azure`, `~/.docker`, `~/.kube`,
   `~/.config/gcloud`, `.git/hooks/`, `/etc/shadow`, `/etc/sudoers*`,
   `/etc/ssh/*_key`. Add your own with `sensitive.extra`; exempt a false positive
   with `sensitive.allow`.
2. **Content sniffing** for a file that is about to be read: the first 16 KiB are
   checked for a private-key header or a high-confidence token shape, so a secret
   stored under an innocent name is still refused.
   The harness's own credential store is named `credentials.json` for exactly
   this reason: `/login` writes it behind `0600` permissions, and layer 1 is what
   stops a tool call from reading it back into the transcript. The vendor CLI's
   `~/.commandcode/auth.json` is outside that floor — a shell can read it — which
   is why the harness prefers its own store once `/login` has been used.

3. **Output redaction** after the tool ran (`redact: true`): private-key blocks,
   token shapes and `password=…`-style assignments are replaced with
   `[redacted: …]` and the model sees a line saying values were removed.

Layers 1 and 2 are heuristics, and layer 3 is a filter. A secret with no
recognisable shape, split across lines, or encoded can still reach the model. The
documentation says so rather than implying otherwise.

### The child's environment

The `bash` tool does not hand the harness's environment to the shell. It runs with
`env_clear()` and passes on an allowlist only:

```text
PATH HOME USER LOGNAME TERM TMPDIR PWD SHELL LANG LC_ALL LC_CTYPE
```

plus `PAGER`, `GIT_PAGER` and `GIT_TERMINAL_PROMPT` so a command cannot hang on a
pager or a credential prompt. The provider key, `CMD_ALLOW_PAID` and every other
variable the harness holds are therefore invisible to a command — the shortest
exfiltration path (`printenv | base64 -w0`, whose output has no token shape) has
nothing to read. The Landlock launcher applies the same rule when it builds the
command it execs.

Printing the environment is still not treated as harmless: `printenv` and `env`
with no command report an `environment` effect, which the shipped modes answer
with `ask` in `auto` and `deny` in `plan`.

That effect recognises two spellings, and this is the honest limit of it: a
command can print the environment through something the analyzer classifies as
code (`bash -c env`, a `set` builtin, `declare -x`), and that is judged as code,
not as environment. The defence there is the constructed environment itself — the
command prints an allowlist, so there is nothing to find. The effect exists to
make `printenv | base64` visible in `plan`, not to be a complete enumeration of
ways to read a variable.

## Session and temporary isolation

The engine owns it (`SessionWorkspace` in
`crates/harness-core/src/sessions/workspace.rs`):

```text
/tmp/own-harness-<uid>/                  mode 0700
├── <session-id>/                        mode 0700, the scratch directory
├── <session-id>.lock/                   ownership marker (pid inside)
└── <session-id>~<pid>-<nonce>/          a concurrent peer with the same id
```

* A session id is one safe path segment; anything else is refused.
* The runtime keeps one workspace per session in a process-local map; creating or
  resuming a session installs that workspace and rebuilds the policy gateway, so
  no call or temporary file crosses sessions.
* Every directory is created `0700`, an existing symlink in its place is refused,
  and the canonical path must stay inside the base.
* Opening the same id while the owner is alive gives the second process its own
  `~<pid>-<nonce>` directory: two live sessions never share files.
* Re-opening after the owner is gone reclaims `<session-id>` **with its files**, so
  a resumed session keeps its scratch directory; only a dead owner's lock is
  taken over (rename-based, so two processes cannot both win).
* Dropping a workspace removes only what it owns; a peer left by a crashed process
  is cleaned when the lock is reclaimed, and a live peer is never touched.

The model is told both paths in the `workspace` prompt section, so `plan` mode's
scratch directory is discoverable. `--session-id` names the session (and is
forwarded to providers); without it the id is generated per process.

## OS-level boundary

A permission decision is not a sandbox. Guardrails asks for one boundary and
reports honestly whether it got it:

```
own-harness-sandbox [--write PATH]… [--env K=V]… [--no-network] -- program args…
  --probe   prints "landlock fully enforced" and exits 0, or 125
```

The launcher sits beside the harness binary in a checkout (`target/debug/`)
and at `/usr/lib/own-harness/own-harness-sandbox` in an installed package; it is
a helper the runtime spawns, not a command a user runs. `HARNESS_SANDBOX_BIN`
overrides both. It:

1. queries the kernel's Landlock support and refuses without it,
2. grants **read and execute everywhere**, **write only** under the workspace,
   the session scratch directory, the configured extras and the package caches
   (`~/.cargo/registry`, `~/.cargo/git`, `~/.rustup`, `~/.cache`, `~/.npm`),
   plus `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/tty`, `/dev/pts`, `/dev/shm`,
3. handles `Scope::AbstractUnixSocket | Scope::Signal` (ABI 6+), so the child
   cannot signal or connect to processes outside the sandbox,
4. adds the directory of a path the user **just approved** for this one call
   (an approved write outside the workspace), so the kernel boundary follows the
   decision instead of contradicting it,
5. with `--no-network`, handles TCP (ABI 4+) and UDP (ABI 10+) with no rules,
   which denies them,
6. sets `no_new_privs` (done by the Landlock crate), refuses to continue unless
   the kernel enforced the **full** ruleset, and `exec`s the command.

`TMPDIR` is set to the scratch directory, so a build's temporary files land where
writes are allowed. If the launcher is missing or the kernel refuses, the policy
says so; `sandbox.mode: required` turns that into a refusal instead of a silent
downgrade, and the tool reports `sandbox` in its result details.

What it does **not** do: reads are unrestricted at the kernel level (Landlock
cannot subtract a subtree from a read grant), so reading a secret is stopped by
the static analysis and redaction, not by the kernel. Already-open file
descriptors are not covered. The harness process itself, and any tool that runs
in-process (a future `read`/`write` tool), are not sandboxed by this launcher —
an in-process Rust extension is never a sandbox for arbitrary code.

## `/guardrails`

```
/guardrails                     mode, effects, sandbox, rules, grants, paths
/guardrails modes               every mode and where it came from
/guardrails mode <name>         switch for this session (grants are cleared)
/guardrails explain <command>   what the policy would decide, without running it
/guardrails reload              re-read config.md and modes/ (also on /reload)
```

`explain` is the important one: a decision can be inspected before it is enforced,
by the user and by the end-to-end test.

## Extending with another analyzer

A tool with different arguments does not need a core change; it needs an
analyzer next to `bash`:

1. add a module that maps the tool's arguments to `Vec<Effect>` (the enum in
   `extensions/guardrails/src/rules.rs`), reporting `Effect::Unknown` when it
   cannot decide;
2. dispatch on `request.tool` in `Guardrails::evaluate` (or in `policy.rs`'s
   `decide`) and send its effects through `apply_effect`;
3. add the tool to the modes' `tools:` map with the decision it should default to;
4. add tests next to the analyzer, plus one policy test for allow/ask/deny.

Until that exists, a tool with no analyzer gets `unknown_tool` (deny by default):
a new capability is never silently unrestricted. The built-in modes make one
explicit exception — `tools: { skill: allow }` — because the core's `skill` tool
only reads a bounded skill package and never executes anything itself.

## Tests

```bash
cargo test -p guardrails            # modes, config, rules, analyzer, sensitive, sandbox, redaction
cargo test -p harness-core --test policy_gateway   # the gateway through the public API
cargo test -p harness-core --lib policy            # session workspace + decision merge
cargo test -p guardrails --test sandbox            # the real Landlock launcher
cargo test --workspace             # everything
./scripts/check.sh                 # fmt, clippy -D warnings, tests, build, boundaries
./scripts/e2e-zellij.sh            # the real TUI in a throwaway zellij session
```

## Known limitations

* Static analysis cannot know what an arbitrary program does with its arguments
  (`kill`, `dd`, a compiled binary), what a script does beyond 64 KiB, or what an
  environment value the analyzer did not see will expand to. Those become `unknown`
  (ask in `auto`, deny in `plan`).
* The analyzer follows `bash`; POSIX `sh`, `zsh`, `fish` differences in the
  payloads are analyzed with Bash rules, which is conservative, not exact.
* A command that is not valid Bash is refused.
* Sensitive detection and redaction are pattern-based heuristics; a secret with an
  unknown shape can pass. Kernel-level read restriction is not implemented.
* The static check and the execution are separated by time: a symlink swapped
  between them (TOCTOU) is not stopped by the policy. The write-confining sandbox
  and read-only analysis limit the damage, but nothing here is a proof.
* Landlock needs Linux 5.13+ at boot; without it the sandbox is unavailable and
  the configuration decides whether that is fatal (`required`) or reported
  (`preferred`).
* One policy per decision: a `deny` is final. To allow a subtree, do not deny its
  parent — a carve-out cannot reopen what a deny closed.
* Session grants are in memory only: they do not survive `/reload` or a restart,
  and they are never written to disk.
