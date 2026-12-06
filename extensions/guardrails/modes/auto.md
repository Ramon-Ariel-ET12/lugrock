---
name: auto
title: Auto
description: Normal development inside the workspace, with the floor still on.
order: 20
unknown_tool: deny
tools:
  skill: allow
effects:
  read: allow
  write_workspace: allow
  write_scratch: allow
  write_outside: ask
  delete_workspace: allow
  delete_outside: ask
  network: ask
  code: allow
  unknown: ask
  environment: ask
  unparseable: ask
---

# Auto mode

The default for development: create, modify, build and delete inside the
workspace without prompting, and ask before anything that leaves it.

* Reads and writes inside the workspace are allowed, including recursive deletes
  of a path inside it. Deleting the workspace root itself is still refused.
* The session's temporary directory is a second writable area, so throwaway work
  never collides with another session.
* Writes and deletes **outside** the workspace and the temporary directory ask
  for approval; system directories are denied outright.
* Network access asks, because a fetch uploads as easily as it downloads. Add a
  `commands.allow` rule (`git fetch`, `cargo add`) to stop being asked for the
  ones you trust.
* Running code (`cargo test`, `make`, `pytest`, an interpreter) is allowed: that
  is the point of the mode. It is analysed before it runs, and it is confined by
  the OS-level sandbox where one is available.
* Unknown programs and commands the analyzer cannot resolve ask. Say yes once,
  or for the rest of the session, or add a rule.
* Sensitive files, system directories and privilege escalation are denied in
  every mode, and no rule, approval or session grant can lift them.
