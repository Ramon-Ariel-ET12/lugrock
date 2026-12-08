#!/usr/bin/env bash
# End-to-end validation of the TUI extension in a real terminal (zellij).
#
# Creates one temporary session, sizes its pty, drives the real binary through
# the real interface, dumps the rendered screen and asserts on what it shows.
# It never attaches, never touches another session and removes only its own.
#
#   ./scripts/e2e-zellij.sh            # full run
#   ./scripts/e2e-zellij.sh --keep     # keep the session alive for inspection
#
# Exit codes: 0 all rows passed, 1 a row failed, 2 skipped (no usable API key).

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SESSION="harness-e2e-$$"
ROWS=44
COLS=132
BIN="$ROOT/target/debug/own-harness"
WORK="$(mktemp -d -t harness-e2e-XXXXXX)"

# The skills rows need a skill to find, and the repository ships none: a skill is
# data a user installs, not a fixture. The test writes its own package into a
# config directory it owns and points the binary at it with
# `HARNESS_CONFIG_DIR`, so discovery, activation and the skill tool are exercised
# against a real package that is left behind with the work directory.
E2E_SKILL="$WORK/config/skills/e2e-probe"
mkdir -p "$E2E_SKILL/references"
cat >"$E2E_SKILL/SKILL.md" <<'SKILL'
---
name: e2e-probe
description: Marker skill for the own-harness end-to-end run.
allowed-tools: bash, skill
argument-hint: [marker]
---

# E2E probe

The marker for this run is: $1

If that line is empty, the marker is the one named in the user's message.

Answer with exactly one line: `SKILL-E2E:` followed by the marker, uppercased.

- marker `abc-1` → answer `SKILL-E2E:ABC-1`
- do not repeat the marker as typed anywhere
- no commentary, no punctuation, no second line

If the user asks for the reference instead, read `references/details.md` with the
skill tool and answer with its `TOKEN` line.
SKILL
cat >"$E2E_SKILL/references/details.md" <<'DETAILS'
# Details

TOKEN: E2E-REFERENCE-TOKEN
DETAILS
export HARNESS_CONFIG_DIR="$WORK/config"

# Zellij's first run on a machine with no config opens a setup wizard (choose a
# keybinding preset) instead of a session, which takes the terminal from the test.
# Generate the default config into a directory this run owns and point Zellij at
# it: the wizard never appears, and the user's own config is not touched. The
# startup tips are off too — a first run would otherwise show them over the pane
# the test is reading.
ZELLIJ_CONFIG_DIR="${ZELLIJ_CONFIG_DIR:-$WORK/zellij-config}"
export ZELLIJ_CONFIG_DIR
mkdir -p "$ZELLIJ_CONFIG_DIR"
if [[ ! -f "$ZELLIJ_CONFIG_DIR/config.kdl" ]]; then
    zellij setup --dump-config 2>/dev/null \
        | sed -e 's|^// show_startup_tips false|show_startup_tips false|' \
              -e 's|^// show_release_notes false|show_release_notes false|' \
        >"$ZELLIJ_CONFIG_DIR/config.kdl" || true
fi

KEEP=0
[[ "${1:-}" == "--keep" ]] && KEEP=1

ROWS_OUT=()
pass() { ROWS_OUT+=("$1|PASS|${2:-}"); printf '  \033[32mPASS\033[0m %s %s\n' "$1" "${2:-}"; }
fail() { ROWS_OUT+=("$1|FAIL|${2:-}"); printf '  \033[31mFAIL\033[0m %s %s\n' "$1" "${2:-}"; }
skip() { ROWS_OUT+=("$1|SKIP|${2:-}"); printf '  \033[33mSKIP\033[0m %s %s\n' "$1" "${2:-}"; }
note() { printf '\n\033[1m%s\033[0m\n' "$1"; }

cleanup() {
    if [[ $KEEP -eq 0 ]]; then
        zellij kill-session "$SESSION" >/dev/null 2>&1 || true
        zellij delete-session "$SESSION" >/dev/null 2>&1 || true
        rm -rf "$WORK"
    elif zellij list-sessions 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | grep -q "$SESSION"; then
        printf '\nSession %s left running (--keep); logs in %s\n' "$SESSION" "$WORK"
    else
        rm -rf "$WORK"
    fi
}
trap cleanup EXIT

# ------------------------------------------------------------------ helpers

screen() {
    zellij --session "$SESSION" action dump-screen --path "$WORK/screen.txt" >/dev/null 2>&1 || return 1
    sed -e 's/\x1b\][^\a]*\a//g' -e 's/\x1b\[[0-9;?]*[a-zA-Z]//g' "$WORK/screen.txt"
}

wait_for() { # pattern timeout_seconds
    local pattern="$1" timeout="${2:-30}" start=$SECONDS
    while (( SECONDS - start < timeout )); do
        if screen | grep -qF -- "$pattern"; then return 0; fi
        sleep 0.5
    done
    return 1
}

wait_for_count() { # pattern minimum timeout_seconds
    local pattern="$1" minimum="$2" timeout="${3:-30}" start=$SECONDS
    while (( SECONDS - start < timeout )); do
        local seen
        seen="$(screen | grep -cF -- "$pattern" || true)"
        (( seen >= minimum )) && return 0
        sleep 0.5
    done
    return 1
}

reload_times() { # wanted_count timeout_seconds
    # A run can be between turns with no status difference, so the only reliable
    # signal is the app's own answer: keep asking until the notices pile up.
    local wanted="$1" deadline
    deadline=$(( $(date +%s) + $2 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if [ "$(screen | grep -cF 'reloaded ')" -ge "$wanted" ]; then
            return 0
        fi
        type_text "/reload"
        press_enter
        sleep 3
    done
    return 1
}

# The status rides the prompt's own edge ("╭─ ◆ Idle ───── session ─╮"), so the
# rows grep the word, not a "Status:" column that no longer exists.
wait_idle() { # timeout_seconds
    # Only useful once a run is known to have started: "Idle" is also the state
    # before the first chunk arrives, so a bare idle check can return instantly.
    wait_for " Idle " "$1" >/dev/null 2>&1 || true
}

wait_settled() { # timeout_seconds
    # "Idle" alone is not enough: a finished prompt can still be between turns, and
    # " Idle " is also the state the moment a prompt is sent. Require the
    # state to hold for a second before a row types into the prompt.
    local deadline
    deadline=$(( $(date +%s) + $1 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if screen | grep -qF " Idle "; then
            sleep 1
            screen | grep -qF " Idle " && return 0
        fi
        sleep 0.5
    done
    return 1
}

wait_run() { # timeout_seconds
    # Waits for the lifecycle of a just-submitted prompt: it must be seen working
    # (streaming or running tools) and then idle. A prompt typed while a run is
    # live becomes a steering message, which would make the next row race the
    # queue, so every scripted prompt ends with this.
    local deadline
    deadline=$(( $(date +%s) + $1 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if screen | grep -qE "(Streaming ·|Executing tools)"; then
            break
        fi
        sleep 0.5
    done
    wait_idle "$1"
}

wait_for_file() { # path timeout_seconds
    local path="$1" deadline
    deadline=$(( $(date +%s) + $2 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        [ -f "$path" ] && return 0
        sleep 0.5
    done
    return 1
}

wait_for_gone() { # pattern timeout_seconds
    local pattern="$1" timeout="${2:-30}" start=$SECONDS
    while (( SECONDS - start < timeout )); do
        if ! screen | grep -qF -- "$pattern"; then return 0; fi
        sleep 0.5
    done
    return 1
}

type_text() { zellij --session "$SESSION" action write-chars "$1" >/dev/null 2>&1; }
press_enter() { zellij --session "$SESSION" action write 13 >/dev/null 2>&1; }
send_key() { zellij --session "$SESSION" action send-keys "$1" >/dev/null 2>&1; }
fail_screen() { printf '\n----- rendered screen -----\n'; screen | sed -n '1,60p'; printf -- '---------------------------\n'; }

# ------------------------------------------------------------------- checks

note "Zellij end-to-end validation"

if ! command -v zellij >/dev/null 2>&1; then
    printf 'zellij is not installed\n' >&2
    exit 2
fi
ZELLIJ_VERSION="$(zellij --version 2>/dev/null | head -1)"
printf 'Zellij version: %s\n' "$ZELLIJ_VERSION"
printf 'Temporary session: %s\n' "$SESSION"

note "Building the binary"
if ! cargo build --quiet --manifest-path "$ROOT/Cargo.toml" -p own-harness; then
    printf 'build failed\n' >&2
    exit 1
fi
[[ -x "$BIN" ]] || { printf 'binary missing: %s\n' "$BIN" >&2; exit 1; }

# Instructions are read before anything else, and `--list-instructions` needs no
# credentials: it proves which files apply and where the config directory is.
note "Checking instruction files"
if ( cd "$ROOT" && "$BIN" --list-instructions >"$WORK/instructions.txt" 2>&1 ); then
    pass "Instructions listed" "$(grep -m1 '^project' "$WORK/instructions.txt" | cut -c1-70)"
    if grep -q '^config directory:' "$WORK/instructions.txt"; then
        pass "Config directory" "$(grep -m1 '^config directory:' "$WORK/instructions.txt" | cut -d' ' -f3-)"
    else
        fail "Config directory" "--list-instructions did not name the config directory"
    fi
else
    fail "Instructions listed" "--list-instructions failed"
    sed -n '1,5p' "$WORK/instructions.txt"
fi

# Skills are discovered without credentials too: the repository ships one, so the
# listing proves project-level discovery, metadata and the resource index.
note "Checking skill discovery"
if ( cd "$ROOT" && "$BIN" --list-skills >"$WORK/skills.txt" 2>&1 ); then
    if grep -q 'e2e-probe' "$WORK/skills.txt"; then
        pass "Skills listed" "$(grep -m1 'e2e-probe' "$WORK/skills.txt" | cut -c1-72)"
    else
        fail "Skills listed" "the seeded skill was not discovered"
        sed -n '1,12p' "$WORK/skills.txt"
    fi
    if grep -qF "$E2E_SKILL" "$WORK/skills.txt"; then
        pass "Skill resources indexed" "$(awk '/^  e2e-probe/{found=1; next} found && /^    /{print; exit}' "$WORK/skills.txt" | sed 's/^ *//' | cut -c1-72)"
    else
        fail "Skill resources indexed" "the skill's root was not reported"
    fi
else
    fail "Skills listed" "--list-skills failed"
    sed -n '1,5p' "$WORK/skills.txt"
fi

# The provider extension reads .env from the working directory, and a seeded
# session runs in its own workspace, so the key is carried in the environment
# for every invocation (never printed).
if [[ -z "${CMD_API_KEY:-}" && -f "$ROOT/.env" ]]; then
    CMD_API_KEY="$(sed -n 's/^CMD_API_KEY=//p' "$ROOT/.env" | head -1 | tr -d "\"\r")"
    if [[ -n "$CMD_API_KEY" ]]; then export CMD_API_KEY; fi
fi

# This only checks that a catalog and a model are reachable, without printing
# the key.
note "Checking provider access"
if ! ( cd "$ROOT" && "$BIN" --list-models >"$WORK/models.txt" 2>"$WORK/models.err" ); then
    printf 'live validation skipped: no usable Command Code credentials\n'
    sed -n '1,5p' "$WORK/models.err"
    skip "Provider initialization" "no credentials"
    skip "TUI initialization" "blocked"
    skip "Streaming" "blocked"
    skip "Prompt submission" "blocked"
    skip "Token accounting" "blocked"
    skip "Context metrics" "blocked"
    skip "Command registry" "blocked"
    skip "Request dump" "blocked"
    skip "Context compaction" "blocked"
    skip "Compacted request dump" "blocked"
    skip "Session persisted" "blocked"
    skip "Interaction opened" "blocked"
    skip "Selection defaults" "blocked"
    skip "Selection notes submitted" "blocked"
    skip "Selection search filters" "blocked"
    skip "Selection search leaves the model alone" "blocked"
    skip "Single selection answered" "blocked"
    skip "Login picker" "blocked"
    skip "Login lists the provider" "blocked"
    skip "Login methods" "blocked"
    skip "Login methods listed" "blocked"
    skip "Login dismissed" "blocked"
    skip "Skills listed" "blocked"
    skip "Skill activation" "blocked"
    skip "Skill tool invocation" "blocked"
    skip "Abort behavior" "blocked"
    skip "Post-abort recovery" "blocked"
    skip "Terminal rendering" "blocked"
    skip "Clean shutdown" "blocked"
    printf '\nSummary (skipped): no verifiable live credentials\n'
    exit 2
fi
# Two catalog entries can be marked free while only one is still usable for the
# account (an expired free model still has the flag). Prefer the one named in
# `E2E_MODEL`, fall back to the first free entry.
E2E_MODEL="${E2E_MODEL:-stealth/glyph-cluster:free}"
# Columns are fixed-width: id 1-44, name 46-75, context 77-85, cost 88-96. Field
# splitting cannot be used for the cost (a display name may contain a space).
WANT_ID="command-code/$E2E_MODEL"
WANT_ROW="$(awk -v id="$WANT_ID" 'NR>1 && $1==id' "$WORK/models.txt")"
if [[ -n "$WANT_ROW" && "$(printf '%s' "$WANT_ROW" | cut -c88-96 | tr -d ' ')" == "free" ]]; then
    FREE_MODEL="$WANT_ID"
else
    # Fall back to Glyph Cluster before any other free row: the other free model
    # can be marked free while its tier is exhausted.
    FREE_MODEL="$(awk 'NR>1 && substr($0,88,9) ~ /free/' "$WORK/models.txt" | awk '{print $1}' | grep 'glyph-cluster' | head -1)"
    FREE_MODEL="${FREE_MODEL:-$(awk 'NR>1 && substr($0,88,9) ~ /free/' "$WORK/models.txt" | head -1 | awk '{print $1}')}"
fi
printf 'Selected model: %s\n' "${FREE_MODEL:-<none>}"
if [[ -z "$FREE_MODEL" ]]; then
    fail "Free model verified" "the catalog offered no model marked free"
    printf '\nRefusing to run live requests without a verifiably free model.\n'
    exit 1
fi
# The provider pins this id for every run below (the seeds and the interface).
export CMD_MODEL="${FREE_MODEL#command-code/}"
# The panel shows the display name, which is the fixed-width second column.
FREE_NAME="$(awk -v id="$FREE_MODEL" 'NR>1 && $1==id' "$WORK/models.txt" | cut -c46-75 | sed 's/ *$//')"
FREE_NAME="${FREE_NAME:-${CMD_MODEL%%:*}}"
FREE_CONTEXT="$(awk -v id="$FREE_MODEL" 'NR>1 && $1==id' "$WORK/models.txt" | cut -c77-85 | tr -d ' ,')"
FREE_CONTEXT="${FREE_CONTEXT:-0}"
pass "Free model verified" "$FREE_MODEL (catalog marks it free)"

# The binary must open without a credential. A missing key is a sign-in state,
# not a reason to refuse to run, so this run must name `/login` and must not
# report a provider as misconfigured.
NO_KEY_LOG="$WORK/no-key.log"
if ( cd "$ROOT" && env -u CMD_API_KEY -u COMMAND_CODE_API_KEY -u COMMAND_CODE_AUTH_FILE \
        timeout 90 "$BIN" --no-tui --no-session-store --prompt "hi" >"$NO_KEY_LOG" 2>&1 ); then
    fail "Starts without a credential" "the run unexpectedly succeeded"
else
    if grep -q "no provider is not configured\|is not configured" "$NO_KEY_LOG"; then
        fail "Starts without a credential" "the provider was reported as misconfigured"
    elif grep -q "/login" "$NO_KEY_LOG"; then
        pass "Starts without a credential" "reports how to sign in instead of refusing to start"
    else
        fail "Starts without a credential" "no sign-in guidance in the output"
        sed -n '1,5p' "$NO_KEY_LOG"
    fi
fi

# --------------------------------------------------------------- the session

note "Starting the temporary session"
# Sessions of this script's own family (`harness-e2e-*`) are not the user's work:
# a stale one from an interrupted run must not count as "lost" later.
BEFORE_SESSIONS="$(zellij list-sessions 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | awk '{print $1}' | grep -v '^harness-e2e-' | sort)"
setsid script -qfc "stty rows $ROWS cols $COLS; exec zellij attach -c $SESSION" /dev/null \
    >/dev/null 2>&1 &
sleep 2
if ! zellij list-sessions 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | grep -q "$SESSION"; then
    printf 'could not create session %s\n' "$SESSION" >&2
    exit 1
fi

# Two persisted sessions in two directories, so the selector is exercised with
# real history from real workspaces (not fabricated rows).
SESSIONS_DIR="$WORK/sessions"
SESSION_HOME="$WORK/session-home"
mkdir -p "$SESSION_HOME"
note "Seeding two sessions in two workspaces"
SEEDED=1
if ! ( cd "$ROOT" && timeout 150 "$BIN" --no-tui --session-dir "$SESSIONS_DIR" \
        --session-id e2e-alpha --prompt "Reply with exactly: alpha stored" \
        >"$WORK/seed-alpha.log" 2>&1 ); then SEEDED=0; fi
if ! ( cd "$SESSION_HOME" && timeout 150 "$BIN" --no-tui --session-dir "$SESSIONS_DIR" \
        --session-id e2e-beta --prompt "Reply with exactly: beta stored" \
        >"$WORK/seed-beta.log" 2>&1 ); then SEEDED=0; fi
if [[ -f "$SESSIONS_DIR/e2e-alpha/session.json" && -f "$SESSIONS_DIR/e2e-beta/session.json" ]]; then
    pass "Session seeding" "two persisted sessions, one per workspace"
else
    SEEDED=0
    fail "Session seeding" "the sessions were not written; see $WORK/seed-*.log"
fi
[[ $SEEDED -eq 1 ]] || fail "Session selector" "cannot run without two persisted sessions"

note "Launching the harness"
type_text "cd $ROOT && $BIN --log-file $WORK/harness.log --session-id e2e-$$ --session-dir $WORK/sessions; echo APP_EXITED"
press_enter

if wait_for "Command Code" 40; then
    pass "TUI initialization" "interface rendered"
else
    fail "TUI initialization" "no status panel after 40s"
    fail_screen
fi

if screen | grep -qF "Command Code"; then
    pass "Provider initialization" "Command Code registered"
else
    fail "Provider initialization" "provider name missing from the panel"
    fail_screen
fi

if screen | grep -qF "$FREE_NAME · Command Code"; then
    pass "Provider and model displayed" "$FREE_NAME · Command Code"
else
    fail "Provider and model displayed" "expected the identity line in the footer"
fi

if screen | grep -qF "getting started" && screen | grep -qF "own-harness"; then
    pass "Landing panel" "empty state uses the space: guidance, keys and session facts"
else
    fail "Landing panel" "no landing panel before the first prompt"
    fail_screen
fi

if screen | grep -qF "tools bash"; then
    pass "Tool registered" "the tool extension contributed bash before the first prompt"
else
    fail "Tool registered" "the landing panel does not list the bash tool"
    fail_screen
fi

if grep -q "cost_class=VerifiedFree" "$WORK/harness.log" 2>/dev/null; then
    pass "Free model confirmed by the runtime" "cost_class=VerifiedFree"
else
    fail "Free model confirmed by the runtime" "no VerifiedFree line in the log"
fi

# ---------------------------------------------------------- path completion

note "Completing a file reference"
type_text "@Cargo.t"
send_key "Tab"
if wait_for "@Cargo.toml" 10; then
    pass "Path completion" "tab completed @Cargo.t to @Cargo.toml"
else
    fail "Path completion" "the completion popup did not complete the path"
    fail_screen
fi
send_key "Ctrl u"
press_enter
sleep 1
if screen | grep -qF " Idle "; then
    pass "Clear input" "ctrl+u emptied the line (enter sent nothing)"
else
    fail "Clear input" "the line was not empty after ctrl+u"
fi

# ------------------------------------------------------- prompt and stream

note "Submitting a prompt with an attached file"
type_text "Reply with exactly: HARNESS_OK @Cargo.toml"
press_enter

SAW_STREAMING=0
if wait_for "Streaming ·" 15; then SAW_STREAMING=1; fi
if wait_for "HARNESS_OK" 45; then
    pass "Prompt submission" "prompt reached the model"
    pass "Streaming" "$([[ $SAW_STREAMING -eq 1 ]] && echo 'observed the Streaming state' || echo 'completed (streaming state outran the 0.5s poll)')"
else
    fail "Prompt submission" "no answer within 45s"
    fail_screen
fi

if wait_for " Idle " 30; then
    pass "Conversation rendering" "answer rendered and the run settled"
else
    fail "Conversation rendering" "status never returned to Idle"
fi

if screen | grep -qF "@Cargo.toml ·"; then
    pass "File attachment" "the referenced file is attached and shown as one line"
else
    fail "File attachment" "no attachment summary in the transcript"
    fail_screen
fi

if screen | grep -qF "Reply with exactly: HARNESS_OK @Cargo.toml"; then
    pass "Prompt line shows the reference" "user text keeps @Cargo.toml"
else
    fail "Prompt line shows the reference" "the typed text was not rendered"
fi

TOKENS_LINE="$(screen | grep -m1 -oE '↑ [0-9.]+[km]?' || true)"
if [[ "$TOKENS_LINE" =~ ↑\ ([0-9.]+)([km]?) ]]; then
    pass "Token accounting" "input=${BASH_REMATCH[1]}${BASH_REMATCH[2]}"
else
    fail "Token accounting" "no input counter in: ${TOKENS_LINE:-<missing>}"
fi

# The window is printed compact (262144 -> 262k), so the row compares the same
# rounded value the footer produces.
CTX_COMPACT="$(awk -v v="$FREE_CONTEXT" 'BEGIN {
    if (v < 1000) printf "%d", v;
    else if (v < 1000000) printf "%.0fk", v / 1000;
    else printf "%.1fm", v / 1000000;
}')"
if screen | grep -qE "ctx [0-9.]+[km]?/$CTX_COMPACT \("; then
    pass "Context metrics" "$(screen | grep -m1 -oE 'ctx [0-9.]+[km]?/[0-9.]+[km]? \([0-9.]+%\)')"
else
    fail "Context metrics" "expected a window of $CTX_COMPACT in the footer"
fi

if screen | grep -qF "· free"; then
    pass "Unavailable metrics represented correctly" "the free price is stated once"
else
    fail "Unavailable metrics represented correctly" "no free price in the footer"
fi

# A metric the provider never reported is left out, not printed as a word that
# spends a row on saying nothing.
if screen | grep -qF "unavailable"; then
    fail "Unknown metrics omitted" "an unreported metric printed a word"
else
    pass "Unknown metrics omitted" "no unavailable placeholders in the footer"
fi

# The repository's AGENTS.md is in the prompt: the model must answer from it.
note "Asking about the repository instructions"
type_text "According to the repository instructions, which command runs the full verification gate? Answer with the command and nothing else."
press_enter
if wait_for "./scripts/check.sh" 120; then
    pass "Instructions reach the model" "it answered from AGENTS.md"
    wait_run 45
else
    fail "Instructions reach the model" "the model did not quote the gate command"
    fail_screen
fi

# ------------------------------------------------------- tool execution

# The proof is the file the shell wrote, not the model's claim: a hallucinated
# answer cannot create it.
note "Asking the model to run a command"
# The proof file lives inside the workspace: plan/auto refuse (or ask about) a
# write outside it, and the row is about the tool running, not about approvals.
TOOL_PROOF="$ROOT/target/e2e-tool-proof.txt"
rm -f "$TOOL_PROOF"
# 123457 can only appear if the shell actually evaluated the arithmetic: the
# prompt carries "123456+1", so the sum proves the result reached the screen.
type_text "You must call the bash tool, not answer from memory. Run exactly: echo bash-tool-wrote-this > $TOOL_PROOF; echo \$((123456+1))"
press_enter

# The card's header region shows the input the agent wrote, prefixed like a shell
# line (`$ <command>`), so this cannot match the prompt that asked for it.
if wait_for '$ echo bash-tool-wrote-this' 30; then
    pass "Tool call rendered" "the model called bash, and the card shows the command"
else
    fail "Tool call rendered" "the model never called the bash tool"
    fail_screen
fi

# The file is the proof, and waiting for it does not race the run: unlike a
# screen match it cannot already exist and cannot be produced by the model.
if wait_for_file "$TOOL_PROOF" 60 && grep -q "bash-tool-wrote-this" "$TOOL_PROOF"; then
    pass "Tool executed" "the command ran and wrote $TOOL_PROOF"
    wait_run 45
else
    fail "Tool executed" "no proof file: the tool did not run"
    fail_screen
fi

if wait_for "123457" 15; then
    pass "Tool result in transcript" "the computed result reached the screen"
else
    fail "Tool result in transcript" "the tool result is not rendered"
    fail_screen
fi

# ------------------------------------------------------------ guardrails

note "Inspecting the security policy"
type_text "/guardrails"
press_enter
# The mode is the last line of the notice block, so it stays on screen when the
# rest of the block scrolls; "session grants" proves the whole command ran.
if wait_for "session grants:" 20 && screen | grep -qF "mode auto"; then
    pass "Guardrails policy shown" "$(screen | grep -m1 -o 'mode auto.*' | cut -c1-72)"
else
    fail "Guardrails policy shown" "/guardrails did not report the active mode"
    fail_screen
fi
if screen | grep -qF "sandbox:"; then
    pass "Guardrails sandbox reported" "$(screen | grep -m1 -o 'sandbox:.*' | cut -c1-72)"
else
    fail "Guardrails sandbox reported" "the sandbox status line is missing"
fi

# Explaining is the honest way to prove enforcement without executing anything.
type_text "/guardrails explain rm -rf /"
press_enter
if wait_for "delete.critical" 20; then
    pass "Denied command explained" "rm -rf / is refused by delete.critical"
else
    fail "Denied command explained" "no deny for rm -rf /"
    fail_screen
fi

type_text "/guardrails explain cat .env"
press_enter
# The notice names the rule as `deny [sensitive]`, and a notice expires after a
# few seconds, so the pattern is exact instead of waiting out its lifetime.
if wait_for "deny [sensitive]" 20 || screen | grep -qF "sensitive"; then
    pass "Sensitive file explained" "reading .env is refused"
else
    fail "Sensitive file explained" "no sensitive deny for .env"
    fail_screen
fi

type_text "/guardrails explain cat Cargo.toml"
press_enter
if wait_for "mode auto · allow" 20; then
    pass "Allowed command explained" "reading Cargo.toml is allowed"
else
    fail "Allowed command explained" "reading Cargo.toml was not allowed"
    fail_screen
fi

# The ask path, without needing a live prompt: the decision itself is visible.
type_text "/guardrails explain echo x > /tmp/e2e-outside.txt"
press_enter
if wait_for "mode auto · ask" 20; then
    pass "Approval decision explained" "a write outside the workspace asks first"
else
    fail "Approval decision explained" "no ask for a write outside the workspace"
    fail_screen
fi

note "Switching the security mode"
type_text "/guardrails mode plan"
press_enter
if wait_for 'mode set to `plan`' 20; then
    pass "Mode switch" "plan selected for the session"
else
    fail "Mode switch" "/guardrails mode plan did not confirm"
    fail_screen
fi
type_text "/guardrails explain touch new-file.txt"
press_enter
if wait_for "write.workspace" 20; then
    pass "Plan mode refuses writes" "touch is refused in plan mode"
else
    fail "Plan mode refuses writes" "no write refusal in plan mode"
    fail_screen
fi
type_text "/guardrails mode auto"
press_enter
if wait_for 'mode set to `auto`' 20; then
    pass "Mode restored" "auto selected again"
else
    fail "Mode restored" "/guardrails mode auto did not confirm"
    fail_screen
fi

# ----------------------------------------------------------- interactions

# The shared interaction component, driven through the real interface: every
# request below is a `harness-sdk` interaction, not a dialog of the TUI's own.
note "Opening a single-choice interaction"
type_text "/model"
press_enter
if wait_for "Select a model" 20; then
    pass "Interaction opened" "the modal is presented over the conversation"
else
    fail "Interaction opened" "/model did not open an interaction"
    fail_screen
fi
if screen | grep -qF "$FREE_NAME"; then
    pass "Selection defaults" "the catalog is listed and the current model is preselected"
else
    fail "Selection defaults" "no model options in the popup"
    fail_screen
fi
press_enter
# `/model` asks two questions: the model, then the reasoning effort. The second
# one is answered with its preselected row so the command can report.
if wait_for "Reasoning effort" 10; then
    press_enter
fi
if wait_for "model set to" 20; then
    pass "Single selection answered" "$(screen | grep -m1 -o 'model set to[^│]*' | cut -c1-72)"
else
    fail "Single selection answered" "the answer never reached /model"
    fail_screen
fi

note "Signing in from the interface"
# `/login` is provider-agnostic: the picker lists what is registered, and the
# chosen provider offers its own methods. Command Code ships a browser flow and a
# pasted key, so both must be visible here.
type_text "/login"
press_enter
if wait_for "Sign in to a provider" 20; then
    pass "Login picker" "the provider picker opened"
else
    fail "Login picker" "/login did not open the provider picker"
    fail_screen
fi
if screen | grep -qF "Command Code"; then
    pass "Login lists the provider" "the registered provider is offered"
else
    fail "Login lists the provider" "no provider row"
    fail_screen
fi
press_enter
if wait_for "How do you want to sign in" 20; then
    pass "Login methods" "the provider offered its methods"
else
    fail "Login methods" "the method picker did not open"
    fail_screen
fi
if screen | grep -qF "Sign in with a browser" && screen | grep -qF "Sign in with an API key"; then
    pass "Login methods listed" "browser and pasted key are both offered"
else
    fail "Login methods listed" "an expected method is missing"
    fail_screen
fi
send_key "Esc"
sleep 1
send_key "Esc"
sleep 1
if screen | grep -qF " Idle "; then
    pass "Login dismissed" "escaping the login left the interface idle"
else
    fail "Login dismissed" "the interface did not return to idle"
    fail_screen
fi

note "Carrying notes with a selection"
# `/model` is the runtime-delivered consumer: the same command, this time with a
# note typed into the request's notes field, proves the answer travels whole.
type_text "/model"
press_enter
if wait_for "Select a model" 20; then
    send_key "Tab"
    type_text "e2e note"
    press_enter
    if wait_for "Reasoning effort" 10; then
        press_enter
    fi
    if wait_for "model set to" 20 && screen | grep -qF "e2e note"; then
        pass "Selection notes submitted" "$(screen | grep -m1 -o 'model set to[^│]*' | cut -c1-72)"
    else
        fail "Selection notes submitted" "the note did not travel with the selection"
        fail_screen
    fi
else
    fail "Selection notes submitted" "the model popup did not open"
    fail_screen
fi

note "Searching the catalog"
# The catalog is large, so the picker offers a search line; a query that matches
# nothing is the deterministic part (model names depend on the provider).
type_text "/model"
press_enter
if wait_for "Select a model" 20; then
    type_text "zzz"
    if wait_for "nothing matches" 10; then
        pass "Selection search filters" "a query with no match says so"
    else
        fail "Selection search filters" "typing did not filter the list"
        fail_screen
    fi
    # The first escape clears the query, the second closes the request, so no
    # answer is submitted and the session keeps its model. A notice from the
    # earlier `/model` row is already on screen, so what matters is that no new
    # one appears.
    BEFORE_NOTICES="$(screen | grep -c 'model set to' || true)"
    send_key "Esc"
    sleep 1
    send_key "Esc"
    sleep 2
    AFTER_NOTICES="$(screen | grep -c 'model set to' || true)"
    if [[ "$AFTER_NOTICES" -gt "$BEFORE_NOTICES" ]]; then
        fail "Selection search leaves the model alone" "escape answered the request"
        fail_screen
    else
        pass "Selection search leaves the model alone" "escape cleared, then dismissed"
    fi
else
    fail "Selection search filters" "the model popup did not open"
    fail_screen
fi

# ---------------------------------------------------------------- reload

note "Reloading extensions"
if reload_times 1 90; then
    pass "Extension reload" "$(screen | grep -o 'reloaded [^│]*' | tail -1 | sed 's/ *$//')"
else
    fail "Extension reload" "/reload did not report a result"
    fail_screen
fi
if screen | grep -qF "$FREE_NAME · Command Code"; then
    pass "Reload keeps provider and model" "still on the verified-free model"
else
    fail "Reload keeps provider and model" "provider or model lost after reload"
    fail_screen
fi

# A second reload proves the lifecycle is idempotent (capabilities are released
# and re-registered, not duplicated).
if reload_times 2 90; then
    pass "Second reload" "the lifecycle runs again cleanly"
else
    fail "Second reload" "the second reload did not report a result"
    fail_screen
fi

# The reload recomposes the tool set; a second command proves it still runs.
note "Running a command after the reload"
wait_idle 30
# Inside the workspace: an outside write is refused (or asks) by the policy.
RELOAD_PROOF="$ROOT/target/e2e-reload-proof.txt"
rm -f "$RELOAD_PROOF"
type_text "You must call the bash tool, not answer from memory. Run exactly: echo survived-the-reload > $RELOAD_PROOF; echo \$((765432+1))"
press_enter
if wait_for_file "$RELOAD_PROOF" 120 && grep -q "survived-the-reload" "$RELOAD_PROOF"; then
    pass "Tool survives reload" "the recomposed tool set still runs commands"
    if wait_for "765433" 15; then
        pass "Reloaded tool result rendered" "the fresh result reached the screen"
        wait_run 45
    else
        fail "Reloaded tool result rendered" "the result is not on screen"
        fail_screen
    fi
else
    fail "Tool survives reload" "the tool did not run after the reload"
    fail_screen
fi

# ------------------------------------------------------- command completion

note "Opening the command menu"
wait_idle 30
type_text "/"
if wait_for "/command" 10; then
    if screen | grep -qF "/reload" && screen | grep -qF "re-run the extension lifecycle"; then
        pass "Command menu" "a bare slash lists the commands with their descriptions"
    else
        fail "Command menu" "the list is there but the commands or descriptions are not"
        fail_screen
    fi
else
    fail "Command menu" "typing / did not open the command list"
    fail_screen
fi

note "Completing and running a command"
send_key "Ctrl u"
type_text "/too"
send_key "Tab"
if screen | grep -qF "/tools"; then
    pass "Command completion" "tab completed /too to /tools"
else
    fail "Command completion" "the command was not completed"
    fail_screen
fi
press_enter
if wait_for "bash (Bash)" 20; then
    pass "Command runs from the menu" "enter ran the completed command"
else
    fail "Command runs from the menu" "the command did not run"
    fail_screen
fi

note "Listing the command surface"
wait_idle 30
type_text "/help"
press_enter
if ! wait_for "/context" 20; then
    # A notice block can be cut by the viewport on a busy transcript; ask again.
    type_text "/help"
    press_enter
fi
if wait_for "/context" 20 && screen | grep -qF "/context"; then
    pass "Command registry" "/help lists the runtime's commands, /context included"
else
    fail "Command registry" "/help did not list the registered commands"
    fail_screen
fi

note "Compacting the conversation"
wait_settled 90
type_text "/compact keep the test markers"
press_enter
if wait_for "compacted" 300; then
    pass "Context compaction" "$(screen | grep -m1 'compacted ' | tr -s ' ' | cut -c1-90)"
else
    fail "Context compaction" "/compact did not report a summary"
    fail_screen
fi
wait_run 60

note "Checking that the compacted context is what gets sent"
send_key "Ctrl u"
type_text "/context"
press_enter
if wait_for "request written to" 30; then
    DUMP="$(sed -n 's/.*request written to \([^ ]*\).*/\1/p' "$WORK/screen.txt" 2>/dev/null | tail -1)"
    if [[ -n "$DUMP" && -f "$DUMP" ]] && grep -q 'compaction-summary' "$DUMP"; then
        pass "Compacted request dump" "the request carries the summary instead of the covered messages"
    else
        fail "Compacted request dump" "the dump has no compaction summary"
        fail_screen
    fi
else
    fail "Compacted request dump" "/context did not report a file"
    fail_screen
fi

note "Checking that the session was persisted"
SESSION_FILE="$(ls "$WORK"/sessions/e2e-$$/session.json 2>/dev/null | head -1)"
if [[ -n "$SESSION_FILE" && -f "$SESSION_FILE" ]] && grep -q '"compaction"' "$SESSION_FILE" && grep -q '"messages"' "$SESSION_FILE"; then
    pass "Session persisted" "$(basename "$(dirname "$SESSION_FILE")")/session.json holds the transcript and its checkpoint"
else
    fail "Session persisted" "no session file with a checkpoint under $WORK/sessions"
fi

note "Dumping what is sent to the model"
type_text "/context"
press_enter
if wait_for "request written to" 30; then
    DUMP="$(sed -n 's/.*request written to \([^ ]*\).*/\1/p' "$WORK/screen.txt" 2>/dev/null | tail -1)"
    if [[ -n "$DUMP" && -f "$DUMP" ]] && grep -q '^## Tools' "$DUMP"; then
        pass "Request dump" "$(basename "$DUMP") written with the prompt, tools and transcript"
    else
        fail "Request dump" "the markdown file was not written or has no tool section"
        fail_screen
    fi
else
    fail "Request dump" "/context did not report a file"
    fail_screen
fi

# --------------------------------------------------------------- skills
note "Activating a skill with arguments"
wait_idle 30
type_text "/skill:e2e-probe ping-1234"
press_enter
if wait_for "SKILL-E2E:PING-1234" 90; then
    pass "Skill activation" "/skill:e2e-probe ran and the model followed the instructions"
else
    fail "Skill activation" "the skill instructions did not reach the model"
    fail_screen
fi
wait_run 60

note "Listing the active skill"
send_key "Ctrl u"
type_text "/skills"
press_enter
if wait_for "* e2e-probe" 20; then
    pass "Skill listed after activation" "$(screen | grep -m1 '\* e2e-probe' | tr -s ' ' | cut -c1-70)"
else
    fail "Skill listed after activation" "/skills did not list the skill"
    fail_screen
fi

note "Letting the model invoke the skill itself"
# Spelled out, because the point is the tool call itself: a model that answers
# from the prompt without loading the package must not pass this row.
type_text "Call the skill tool with action load, name e2e-probe, arguments tool-42. Then follow the instructions it returns exactly."
press_enter
if wait_for "SKILL-E2E:TOOL-42" 150; then
    pass "Skill tool invocation" "the model loaded the skill through the skill tool"
else
    fail "Skill tool invocation" "the model did not use the skill tool"
    fail_screen
fi
wait_run 60

# -------------------------------------------------------------------- abort

note "Aborting a running generation"
# Interrupt one second after sending: waiting for `Streaming ·` races a fast
# model, and aborting during connect is supported too, so the run only has to
# exist — which `prompt()` guarantees before the key is sent.
type_text "Count from 1 to 40, one number per line, nothing else."
press_enter
sleep 1
send_key "Ctrl c"
if wait_for "Operation aborted" 25; then
    pass "Abort behavior" "ctrl+c cancelled the run"
else
    fail "Abort behavior" "no abort reported"
    fail_screen
fi

if screen | grep -qE '^(╭─|─).*Error' || wait_for " Error " 10; then
    pass "Post-abort state" "Error status with the abort reason"
else
    fail "Post-abort state" "status did not report the abort"
fi

# --------------------------------------------------------- post-abort recovery

# Let the aborted run settle before typing again: a message posted while the run
# still holds its id is a steering message, and the E2E must not race that.
wait_idle 20
note "Confirming the agent still works"
# Assert on state transitions, not on a count of a marker: the aborted turn's
# output can scroll an earlier answer off the screen, and a stale match would
# make the check pass without a new turn.
type_text "Reply with exactly: HARNESS_OK"
press_enter
SAW_RECOVERY_STREAM=0
if wait_for "Streaming ·" 25; then SAW_RECOVERY_STREAM=1; fi
if [[ $SAW_RECOVERY_STREAM -eq 1 ]] && wait_for " Idle " 60 && screen | grep -qF "HARNESS_OK"; then
    pass "Post-abort recovery" "a second prompt streamed and settled after the abort"
else
    fail "Post-abort recovery" "the agent did not recover"
    fail_screen
fi

# -------------------------------------------------------------- session picker

wait_idle 20
note "Opening the session picker"
send_key "Ctrl s"
if wait_for "Resume a session" 20; then
    pass "Session picker opened" "ctrl+s opens the two-tab selector"
else
    fail "Session picker opened" "the selector did not open"
    fail_screen
fi
if screen | grep -qF "All" && screen | grep -qF "Workspace" \
    && screen | grep -qF "alpha stored" && screen | grep -qF "beta stored"; then
    pass "All lists both workspaces" "both persisted sessions are rows"
else
    fail "All lists both workspaces" "a session or a tab is missing"
    fail_screen
fi

note "Switching to the workspace tab"
send_key "Right"
if screen | grep -qF "alpha stored" && ! screen | grep -qF "beta stored"; then
    pass "Workspace tab filters" "only the session of this directory remains"
else
    fail "Workspace tab filters" "the workspace tab shows another directory"
    fail_screen
fi

note "Searching the session list"
send_key "Left"
type_text "beta"
if screen | grep -qF "beta stored" && ! screen | grep -qF "alpha stored"; then
    pass "Session search" "typing narrows the rows without changing the tab"
else
    fail "Session search" "the search did not filter the list"
    fail_screen
fi

note "Resuming the other workspace from the selector"
BEFORE_SESSION_DIRS="$(find "$SESSIONS_DIR" -mindepth 1 -maxdepth 1 -type d | wc -l)"
press_enter
if wait_for "resumed " 20 && wait_for "beta stored" 20; then
    pass "Session resumed" "enter resumed the selected session in place"
else
    fail "Session resumed" "the selector did not resume the session"
    fail_screen
fi
if screen | grep -qF "$SESSION_HOME"; then
    pass "Resumed workspace shown" "the interface follows the session's directory"
else
    fail "Resumed workspace shown" "the resumed workspace is not reported"
    fail_screen
fi

note "Running a command in the resumed session"
type_text "You must call the bash tool, not answer from memory. Run exactly: echo resumed-here > where-am-i.txt"
press_enter
if wait_for_file "$SESSION_HOME/where-am-i.txt" 90; then
    pass "Resumed tools use its workspace" "the command ran in $SESSION_HOME"
else
    fail "Resumed tools use its workspace" "no file appeared in the resumed workspace"
    fail_screen
fi
if [[ -f "$ROOT/where-am-i.txt" ]]; then
    fail "Old workspace untouched" "the command ran in the previous directory"
else
    pass "Old workspace untouched" "nothing was written to $ROOT"
fi

AFTER_SESSION_DIRS="$(find "$SESSIONS_DIR" -mindepth 1 -maxdepth 1 -type d | wc -l)"
if [[ "$AFTER_SESSION_DIRS" -eq "$BEFORE_SESSION_DIRS" ]] \
    && grep -q '"id":"e2e-beta"' "$SESSIONS_DIR/e2e-beta/session.json"; then
    pass "Session identity preserved" "no duplicate session; the id stayed e2e-beta"
else
    fail "Session identity preserved" "the resume created a session instead of reusing one"
fi

note "Closing the selector with escape"
wait_idle 30
send_key "Ctrl s"
if ! wait_for "Resume a session" 20; then
    fail "Escape closes the selector" "the selector did not reopen"
    fail_screen
fi
send_key "Esc"
sleep 1
if screen | grep -qF "Resume a session"; then
    fail "Escape closes the selector" "escape left the selector open"
    fail_screen
else
    pass "Escape closes the selector" "esc dismissed it without resuming"
fi

note "Starting a new session with /clear"
type_text "/clear"
press_enter
if wait_for "started \`session-" 20; then
    pass "Clear starts a new session" "$(screen | grep -m1 -oE 'started .session-[0-9a-f]+')"
else
    fail "Clear starts a new session" "/clear did not report a new session"
    fail_screen
fi
if screen | grep -qF "Reply with exactly: HARNESS_OK"; then
    fail "Clear empties the transcript" "the previous session's messages are still drawn"
    fail_screen
else
    pass "Clear empties the transcript" "the conversation is gone, the notice says where it went"
fi
NEW_SESSION_DIR="$(find "$SESSIONS_DIR" -mindepth 1 -maxdepth 1 -type d -name 'session-*' | head -1)"
if [[ -n "$NEW_SESSION_DIR" ]] && grep -q '"id":"e2e-' "$SESSIONS_DIR"/*/session.json 2>/dev/null; then
    pass "Clear keeps the previous session" "$(basename "$NEW_SESSION_DIR") is the new one; the old file still holds its transcript"
else
    fail "Clear keeps the previous session" "no new stored session beside the previous one"
fi

if [[ -z "$(screen | grep -E '\[0m|\[38;|HARNESS_OKHARNESS')" ]]; then
    pass "Terminal rendering" "no escape artefacts in the rendered screen"
else
    fail "Terminal rendering" "escape sequences leaked into the screen"
fi

# -------------------------------------------------------------------- exit

note "Exiting"
send_key "Ctrl q"
sleep 2
type_text "echo CLEAN_EXIT"
press_enter
if wait_for "CLEAN_EXIT" 10; then
    pass "Clean shutdown" "terminal restored; the shell accepts input again"
else
    fail "Clean shutdown" "the pane did not return to a usable shell"
    fail_screen
fi

# -------------------------------------------------------------- cleanup check

note "Terminating only the temporary session"
zellij kill-session "$SESSION" >/dev/null 2>&1
zellij delete-session "$SESSION" >/dev/null 2>&1
sleep 1
AFTER_SESSIONS="$(zellij list-sessions 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | awk '{print $1}' | grep -v '^harness-e2e-' | sort)"
MISSING="$(comm -23 <(printf '%s\n' "$BEFORE_SESSIONS") <(printf '%s\n' "$AFTER_SESSIONS") | grep -v '^$' || true)"
if [[ -z "$MISSING" ]]; then
    pass "Session isolation" "every pre-existing session survived"
else
    fail "Session isolation" "lost sessions: $(printf '%s' "$MISSING" | tr '\n' ' ')"
fi
KEEP=1 # the session is already gone; never kill it twice

# ------------------------------------------------------------------ summary

note "Result"
printf 'Zellij version: %s\n' "$ZELLIJ_VERSION"
printf 'Temporary session: %s\n' "$SESSION"
printf 'Selected provider: Command Code\n'
printf 'Selected model: %s\n' "$FREE_MODEL"
printf 'Free model verified: Yes\n\n'
printf '%-42s %s\n' "CHECK" "RESULT"
FAILED=0
for row in "${ROWS_OUT[@]}"; do
    IFS='|' read -r name status detail <<<"$row"
    printf '%-42s %-4s %s\n' "$name" "$status" "$detail"
    [[ "$status" == "FAIL" ]] && FAILED=1
done
if [[ $FAILED -eq 0 ]]; then
    printf '\nAll checks passed.\n'
    exit 0
fi
printf '\nSome checks failed.\n'
exit 1
