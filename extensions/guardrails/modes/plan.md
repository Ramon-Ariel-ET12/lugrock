---
name: plan
title: Plan
description: Investigate and design without changing the workspace.
order: 10
unknown_tool: deny
tools:
  skill: allow
effects:
  read: allow
  write_workspace: deny
  write_scratch: allow
  write_outside: deny
  delete_workspace: deny
  delete_outside: deny
  network: deny
  code: deny
  unknown: deny
  environment: deny
  unparseable: deny
---

# Plan mode

Investigation, inspection and design. Nothing in the workspace changes.

* Reading files anywhere (outside the sensitive-file floor) is allowed, so the
  agent can inspect the system, the repository and installed toolchains.
* Writing, creating, renaming and deleting inside the workspace are **denied**.
  The workspace is not a scratch pad in this mode.
* The session's own temporary directory (see the `workspace` prompt section) is
  writable: experiments that must create files belong there.
* Network access is denied: a fetch is a side effect, and an exfiltration channel.
* Running code is denied, including `cargo test`, `npm test`, `npm install`,
  `make` and `python script.py`. They execute build scripts and lifecycle hooks,
  so "it looks like a test command" is not a reason to treat it as read-only.
* Anything the analyzer cannot resolve (an unknown program, `eval`, a script on
  stdin, an unsupported syntax) is denied.

Sensitive files, system directories and privilege escalation are denied in every
mode, including modes you write yourself.

To allow a specific read-only command that the analyzer does not know, add a
`commands.allow` rule in `guardrails/config.md`. An allow rule can lift an `ask`,
never a `deny`: in this mode it therefore does not open the workspace for writes.
