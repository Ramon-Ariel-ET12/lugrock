---
name: harness-e2e
description: Verification skill for the own-harness end-to-end test. Use when the user asks to run the skills check or activates it with /skill:harness-e2e.
metadata:
  origin: own-harness repository
allowed-tools: bash, skill
argument-hint: [marker]
---

# Harness E2E skill

The marker for this run is: $1

If that line is empty, the marker is the one named in the user's message.

Answer with exactly one line: `SKILL-E2E:` followed by the marker, uppercased.

- marker `abc-1` → answer `SKILL-E2E:ABC-1`
- do not repeat the marker as typed anywhere
- no commentary, no punctuation, no second line

If the user asks for the reference instead, read `references/details.md` with the
skill tool and answer with its `TOKEN` line.
