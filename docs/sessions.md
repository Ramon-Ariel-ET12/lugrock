# Sessions and the session selector

A session is one conversation with everything the harness needs to continue it:
the transcript, the compaction checkpoint, the model it ran with, and the
directory it belongs to. The runtime owns it — the interface only lists and asks
for it.

## What is stored, and where

`HarnessConfig.session_dir` is the root; the shipped binary defaults it to
`<config dir>/sessions` (`--session-dir DIR` changes it, `--no-session-store`
turns persistence off). Each session gets a directory named after its id:

```text
<sessions dir>/<id>/session.json   full transcript, compaction checkpoint, model
<sessions dir>/<id>/meta.json      small record: name, title, workspace, times, count, holder
```

- `session.json` is written atomically (temporary file, fsync, rename): a crash
  or a full disk leaves the previous file intact.
- `meta.json` is rewritten from the file on every save, so listing never reads a
  transcript. It is the session's own record, not a second index.
- Directories are `0700`, files `0600`, and an id must be a single safe path
  segment (`A-Z a-z 0-9 . _ -`, at most 64 characters). An id is never a path.
- The session id is the one providers receive, and it is stable across runs.

A session is written at the end of its first turn: an empty harness does not
create a row. The title is the first user message, one line, at most 80
characters.

### A session's name is not its id

The id (`session-<8 hex>`) is where the transcript is stored, and it is what
providers receive. It is never shown: nobody looks for a conversation called
`session-2082207c`.

What a session is *called* is a separate record in `meta.json`:

| Field | What it is | Who writes it |
|---|---|---|
| `name` | the session's name, three to six words | the `session_name` tool, or `/rename` |
| `title` | the first user message, one line, clamped to 80 characters | the runtime, on every save |
| `id` | the directory name, and the provider cache key | the runtime, once |

`SessionSummary::label()` is the rule every reader uses: the **name**, else the
**title**, else the **id**. The prompt edge, the selector rows and
`--list-sessions` all go through it, so an unnamed session shows what was asked
rather than where it is kept.

The name is set by the model, early: the `session_name` tool carries a prompt
section that tells it to name the work once the subject is clear, in three to
six lowercase words, and to leave an existing name alone. The tool exists only
when the harness has a session store — a tool that always fails is worse than no
tool — and it works against the store directly, so it can name a session created
before the first turn (the save that turn performs keeps the name, because a save
carrying no name never clears one).

`/rename <words>` sets the same field by hand, and `/rename` alone reports it.
Renaming rewrites `meta.json` only: a name never costs a transcript write.

### Concurrent use

`meta.json` records the process holding the session (pid and start time). The
runtime claims a session when it loads or writes it and releases the claim when
the process goes away; a claim whose pid is gone is stale and is taken over.
Two live processes never write the same session, and the selector shows such a
session as *in use* instead of letting a second window resume it.

### The scratch directory

The persisted files are not the only per-session state. Each id owns a `0700`
scratch directory under `/tmp/own-harness-<uid>/`, and the runtime keeps a
per-process map from session id to workspace:

- creating a new session or resuming one **installs** that workspace into the
  execution context and **rebuilds the policy gateway**, so tool calls,
  compaction reads and temporary files never cross sessions;
- a concurrent live process with the same id gets a distinct
  `<id>~<pid>-<nonce>` peer directory rather than sharing one;
- re-opening a session whose previous owner is gone reclaims `<id>` with its
  files; the directory is removed when the runtime drops it, and it is not part
  of the persisted session, so a later process starts that session empty.

## Opening the selector

**`Ctrl+S`** opens it, and so does **`/resume`** with no argument at the prompt.
`/resume` is an alias of the runtime command **`/session`** (which also carries
`sessions` and `switch`); `/session` with no argument describes the current
session instead of opening the picker. `/session <id>` (or any unambiguous
prefix, or `/resume <id>`) skips the list and goes straight to that session; a
prefix that matches several is refused instead of guessing. The other
subcommands are `list`, `new`, `info` and `rename`, and they work without an
interface: a headless run lists instead of opening the picker. `Ctrl+S` is a
keybinding the interface owns, not a second command registration; both paths
call the same `resume_session` operation. Escape with an empty search closes it.
It is a frontend-local picker: the runtime lists
sessions and moves the execution context, the interface renders the shared
interaction component. While it is open it occupies the footer (the bottom of
the screen), so the prompt line is not drawn under it.

```text
────────────────────────────────────────────────────────────────────
 > Resume a session
   left/right switches tabs · type to search · enter resumes

 < All | Workspace >

 search: type to filter

 ❯ Fix the parser in the config loader
   /home/u/project · 5 min ago · mock/main · 12 message(s)
   Refactor the session store
   /home/u/other · 2 h ago · 31 message(s)

 ↑↓ select · ⏎ confirm · esc cancel
────────────────────────────────────────────────────────────────────
```

## Starting a new one: `/clear`

`/clear` (alias `/new`) ends the current session and begins another in the same
workspace. It is a command like any other, so a frontend that knows no sessions
still gets it:

* the session being left is written first — `save_session` runs before anything
  else, so its transcript, model and reasoning level are on disk — and then
  released;
* a fresh id (`session-<8 hex>`, checked against the store) is created and
  claimed by this process; with no store configured the switch still happens, the
  new id just has nowhere to land;
* the conversation is emptied: messages back to the system prompt, usage zeroed,
  the compaction checkpoint dropped, both queues cleared, the error and the
  stream state reset. The model, the reasoning level, the mode, the tools and the
  workspace stay — they describe the environment, not the turn;
* the interface follows: the prompt edge drops the old name, the prompt history
  is emptied with it (it belongs to the session that sent it), notices of the
  previous session are dropped, and the transcript falls back to the landing
  panel. The new session has no name yet — the model names it on its first
  reply;
* `/session list` (or `/resume`, or `Ctrl+S`) still shows the session that was
  left, and resuming it brings its transcript and its own history back.

It is refused while a run is active (`AlreadyRunning`): a session is never reset
under a turn that is still writing to it.

## Renaming: `/rename`

`/rename <words>` names the session in force, `/rename` with no argument reports
the name, and a blank name clears it so the title shows again. The command asks
the runtime (`CommandApi::rename_session`), which writes `meta.json` — the same
record the model's tool writes, so both routes end in the same place and neither
needs the other to know it exists.

## What a session remembers

A session file carries the transcript, the compaction checkpoint, **the model and
the reasoning level**. Entering it restores all four, so a session comes back the
way it was left:

* the model is re-resolved through the provider registry on entry; a model the
  catalog no longer offers keeps the current one and logs a warning instead of
  failing the resume;
* `/model` asks for the model *and* the reasoning effort (one picker each) and
  writes both to the session immediately, so closing the interface without
  sending a prompt still keeps the choice;
* the footer shows `Model: <name> · thinking <level>` while a level is set;
* **`↑`/`↓`** recall the prompts this session already sent — seeded from the
  transcript on entry, so a resumed session can repeat an earlier line without
  retyping it. `↓` past the newest entry restores whatever was being typed.

## The two tabs

| Tab | Rows |
|---|---|
| **All** | every persisted session, whatever its directory |
| **Workspace** | only sessions whose recorded workspace is *this* directory |

`Workspace` compares **canonical absolute paths**: the session records the
directory it ran in (canonicalized when it was created), and the interface
compares its own root the same way. A shared folder name, a common parent or a
matching suffix is not a match — `/work/a/api` and `/work/b/api` are two
workspaces. Symlinks resolve to their target on both sides, so a session started
through a symlink belongs to the same workspace as one started directly.

The tabs never change the list; they narrow what is shown. Switching tabs keeps
the search text, and the highlight moves to the first visible row of the new tab.

## Search

Typing filters the rows of the current tab by title, directory, message count
text and session id, case-insensitively. `Backspace` edits the query, the first
`Esc` clears it, the second closes the picker. A query with no matches shows
`nothing matches "…"` and nothing can be submitted.

## Keys

| Key | Effect |
|---|---|
| `↑` / `↓` | move the highlight (disabled rows are skipped) |
| `←` / `→`, `Tab` / `Shift+Tab` | switch tab (`Tab` only when the picker has no notes field) |
| printable characters | search the current tab |
| `Backspace` | delete a search character |
| `Enter` | resume the highlighted session |
| `Esc` | clear the search, then close |

`Ctrl+C`/`Ctrl+Q` keep their global meaning and leave the interface.

## Resuming

`Enter` calls `FrontendApi::resume_session(id)`. The runtime:

1. refuses while a run is active (`agent is already running`);
2. refuses when another live process holds the session, naming its pid;
3. canonicalizes the session's recorded workspace and **refuses** if it is gone
   — a session is never redirected to the current directory;
4. writes the current session first, so switching loses nothing;
5. keeps the **same session id**, restores the stored transcript (the leading
   system message is the current one: tools, skills and instructions may have
   changed since the file was written), restores the model when the provider
   still offers it, and continues writing to the same session file;
6. moves the execution context — and therefore the tools' working directory,
   the policy's workspace and the `workspace` prompt section — to the session's
   own directory;
7. installs that session's **own scratch directory** and rebuilds the policy
   gateway, so a tool call or temporary file from the session just left is not
   visible in the resumed one;
8. re-runs the prompt-section provider with the new root, so `AGENTS.md`
   discovery follows the session;
9. claims the session, and releases the one it left.

The interface follows: its root (used for `@path` references and the displayed
directory) becomes the resumed workspace, the transcript is re-rendered, and a
notice names what was resumed. A resumed session's tools and file writes land in
*its* directory — that is asserted end to end in `scripts/e2e-zellij.sh`.

Resuming the session this harness is already running is refused by the selector
(it is marked *the session this harness is running*), and a session whose
workspace no longer exists is disabled with that reason.

## Empty states

| Situation | What is shown |
|---|---|
| no session has been persisted yet | `No sessions yet — a session is saved when its first answer finishes` |
| this directory has no sessions | `No sessions in this workspace`, naming the exact directory it matched |
| the search matches nothing | `nothing matches "…"` |
| a session is held by another process | the row is disabled with `in use by process N` |
| a session's workspace is gone | the row is disabled with `the workspace no longer exists` |

## Limits

- The list shows the newest 200 sessions; there is no pagination.
- A session's title is its first user message and is never edited; the name is
  the field to change, and `/rename` changes it.
- Each session has its own `0700` scratch directory (the temporary workspace
  tools are told about), keyed by session id and kept in a per-process map.
  Switching to another session installs *its* directory and rebuilds the policy
  gateway; switching back during the same run reuses it. The directory is
  removed when the runtime drops it, and scratch files are not part of the
  persisted session, so a later process starts that session with an empty one.
- Skill packages are discovered from the workspace the process started in;
  resuming another workspace does not rescan them (the skill menu and `skill`
  tool keep the startup set until `/reload`).
- Compaction checkpoints travel with the session; the project instructions are
  re-read, the transcript is not re-summarized.
- A session file that cannot be parsed is reported and never replaced: the
  runtime keeps running and the row stays in the list (it cannot be resumed).
