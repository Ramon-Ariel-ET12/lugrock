# Skills

A skill is a directory of instructions and resources that the agent loads on
demand. Skills follow the open package format used by the ecosystem, so a
package installed by `skills.sh`, Claude Code, Codex or the Playwright CLI is
usable here without conversion.

The harness is deliberately lazy: discovery reads metadata only, `SKILL.md` is
read when a skill is activated, and files under `references/`, `assets/`,
`examples/` and `scripts/` are read only when the model asks for them. A
directory of twenty skills costs a few lines of prompt, not twenty documents.

## Package format

```text
my-skill/
├── SKILL.md            required: YAML frontmatter + instructions
├── scripts/            optional: executables
├── references/         optional: documentation read on demand
├── assets/             optional: templates, images
├── examples/           optional: usage examples
├── agents/             optional: agent-specific metadata (e.g. openai.yaml)
└── …                   any other files, indexed as `other`
```

`SKILL.md` starts with a frontmatter block:

```markdown
---
name: pdf-tools
description: Extract text and tables from PDFs; use when a file ends in .pdf.
license: MIT
compatibility: needs pdftotext
metadata:
  author: someone
  version: 2
allowed-tools: bash, bash(pdftotext:*), read
user-invocable: true
disable-model-invocation: false
argument-hint: [file] [topic]
---

Instructions for the agent…
```

| Key | Meaning |
| --- | --- |
| `name` | Package identity; lowercase letters, digits, `-`, `_`, `.`, at most 64 characters. It must match the directory name — a mismatch is a diagnostic, and the frontmatter wins. |
| `description` | What the skill does and when to use it. This is what the model sees in its menu. |
| `license`, `compatibility`, `version` | Free text, shown by `/skills info`. |
| `metadata` | A mapping of vendor keys; kept verbatim. |
| `allowed-tools` | Tools the skill declares. Accepts `a, b`, a YAML list, or Claude Code's `Bash(git:*)` form (reduced to `bash`). |
| `user-invocable` | `false` refuses `/skill:<name>`; the model may still load it. |
| `disable-model-invocation` | `true` hides the skill from the model's menu and refuses the `skill` tool. |
| `argument-hint` | Shown next to the name in `/skills`. |

Unknown keys are preserved in `SkillMetadata::extra` and shown by `--list-skills`
as diagnostics only when they conflict with something. A package is rejected
(not the whole scan) when `SKILL.md` is missing, unreadable, larger than 512 KiB,
or its frontmatter cannot be parsed.

## Argument substitution

Invoking with arguments renders them into the instructions:

| Placeholder | Value |
| --- | --- |
| `$ARGUMENTS` | everything after the name |
| `$1` … `$9`, `${1}` … `${9}` | positional arguments (quotes keep spaces) |
| `{{key}}` | a `key=value` argument |

A template with no placeholder at all gets `Arguments: …` appended, so a skill
written without placeholders still receives what the user typed.

## Where skills are discovered

Composition names the directories; the runtime does no implicit I/O. From lowest
to highest precedence:

| Level | Directories |
| --- | --- |
| system | `/usr/share/own-harness/skills`, `/etc/own-harness/skills` |
| user | `$HARNESS_CONFIG_DIR/skills` (`~/.config/own-harness/skills`), `~/.agents/skills`, `~/.config/agents/skills`, `~/.claude/skills` |
| project | `.agents/skills/<name>` and `.claude/skills/<name>` in every ancestor of the working directory, nearest last |
| explicit | every `--skills-dir` you pass, searched first |

A name clash resolves by level first (project beats user beats system, an
extension contribution beats all three) and by directory order second. The losing
package is recorded on the winner (`shadowed`), so `/skills info` can explain why
two copies of one name exist. Extensions contribute packages through
`ExtensionContext::register_skill_provider` — either directories or in-memory
skills.

## Progressive disclosure

1. **Discovery** reads `SKILL.md` frontmatter and the file names around it, and
   builds the index (`--list-skills` shows it).
2. **The menu** — one line per model-invocable skill, name, source and
   description — is a prompt section named `skills`, so the model knows what
   exists without reading any of it.
3. **Activation** reads the body, renders the arguments, and counts characters
   against the budgets.
4. **Resources** are read one file at a time, under a size cap, only when asked.

Two doors lead to activation:

- the user: `/skill:<name> [arguments]` — the rendered instructions become the
  prompt;
- the model: the `skill` tool, actions `list`, `load` (with `name` and
  `arguments`) and `read` (with `name` and `path`). The tool result carries the
  instructions, so the body enters the conversation exactly once. Loading an
  already-active skill with the same arguments answers "already active" instead
  of repeating the text.

Activation state lives in the runtime and is exposed on every snapshot
(`AgentSnapshot::skills`), so `/skills`, the landing panel and `/skills info` all
read the same truth.

## Commands

| Command | Effect |
| --- | --- |
| `/skill:<name> [args]` | activate and send the instructions to the model |
| `/skills` | list installed skills: name, level, description, `*` when active |
| `/skills <name>` | install from skills.sh into the project (or the configured scope) |
| `/skills search <query>` | search skills.sh |
| `/skills info <name>` | inspect an installed skill, or resolve one on skills.sh |
| `/skills update <name>` | update an installed skill in place |
| `/skills remove <name>` | uninstall a skill |

`/skill:` completes skill names; `/skills` completes its subcommands and the
names of what is installed.

## The marketplace

skills.sh is the only marketplace the harness integrates, through its official
CLI (`npx skills`, package `skills`, Node.js 22.20+). The CLI owns discovery,
download, package layout and the lock file; the harness runs it and verifies the
result landed in a directory it already scans:

```text
/skills search <query>   → npx skills find <query>      (parsed)
/skills info <name>      → npx skills find + add -l     (description, page)
/skills <name>           → npx skills add <owner/repo> --skill <name> -a codex -y [-g]
/skills update <name>    → npx skills update <name> -y [-g]
/skills remove <name>    → npx skills remove <name> -y [-g]
```

Installs land in `.agents/skills/<name>` (project) or `~/.agents/skills/<name>`
(global, `--skills-scope global`), both of which the harness discovers. After any
marketplace operation the runtime rescans and the new skill is usable at once —
no restart. Failures are reported, never traded for a fallback: if skills.sh or
the CLI is unavailable, the command fails with the reason.

There is no second marketplace and no independent GitHub discovery. GitHub only
appears as the repository the marketplace points at.

## Security

- Resource paths are resolved against the canonical skill root; absolute paths,
  `..`, `~` and symlinks that leave the package are refused.
- Files over the resource cap are truncated on a character boundary; binary
  files (a NUL byte in the first 8 KiB) are refused with a hint to use the shell.
- Facts are read as text and handed to the model as data, never executed:
  **activating a skill never runs its scripts**. A script runs only if the model
  calls the shell tool, under the same hooks, timeouts and cancellation as any
  other command.
- `allowed-tools` is metadata, not a permission system. With
  `SkillConfig::enforce_allowed_tools` the runtime narrows the tools the model may
  call while the most recently activated skill declares them; the harness hooks
  and tool runtime stay authoritative either way.
- Budgets: 32 KiB of instructions per skill, 96 KiB across active skills, 256 KiB
  per resource read. Exceeding the active budget is an error that names the fix.

## Configuration

| Field | Default | Meaning |
| --- | --- | --- |
| `HarnessConfig::skill_roots` | empty | directories to scan |
| `HarnessConfig::skill_config.max_instructions_chars` | 32 KiB | one skill's body |
| `…max_active_chars` | 96 KiB | all active skills together |
| `…max_resource_bytes` | 256 KiB | one resource read |
| `…enforce_allowed_tools` | `false` | narrow the tool set to the active skill's declaration |
| `HarnessConfig::marketplace` | `None` | the marketplace the frontend may drive |

CLI flags: `--list-skills`, `--no-skills`, `--skills-dir <DIR>` (repeatable),
`--skills-scope project|global`.
