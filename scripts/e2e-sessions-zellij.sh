#!/usr/bin/env bash
# Live verification of the session selector in a real terminal.
#
# The real binary runs in a throwaway zellij session against real persisted
# sessions, and every selector path is driven with real keys: open, both tabs,
# search, resume in place, the resumed workspace owning the tools, no duplicate
# session, escape, clean exit. Two rows check the same store from the shell
# (`--list-sessions`, `--resume <prefix>`) before the interface starts.
#
# The provider is scripts/mock-provider.py, not the live API: the selector is
# frontend/core behaviour, and a scripted provider makes the test deterministic
# and free. Pass a live provider with LIVE=1 to use the configured one instead.
set -u
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/debug/own-harness"
WORK="$(mktemp -d /tmp/probe-sessions-XXXXXX)"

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

SESSION="harness-probe-$$"
PORT=8917
ROWS=42
COLS=120
PASSED=0
FAILED=0

pass() { printf '  PASS %-38s %s\n' "$1" "$2"; PASSED=$((PASSED + 1)); }
fail() { printf '  FAIL %-38s %s\n' "$1" "$2"; FAILED=$((FAILED + 1)); }

screen() {
    zellij --session "$SESSION" action dump-screen --path "$WORK/screen.txt" >/dev/null 2>&1 || return 1
    sed -e 's/\x1b\][^\a]*\a//g' -e 's/\x1b\[[0-9;?]*[a-zA-Z]//g' "$WORK/screen.txt"
}

wait_for() { # pattern timeout
    local pattern="$1" timeout="${2:-20}" start=$SECONDS
    while (( SECONDS - start < timeout )); do
        if screen | grep -qF -- "$pattern"; then return 0; fi
        sleep 0.4
    done
    return 1
}

wait_for_file() { # path timeout
    local path="$1" deadline
    deadline=$(( $(date +%s) + $2 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        [ -f "$path" ] && return 0
        sleep 0.5
    done
    return 1
}

wait_idle() { wait_for " Idle " "${1:-30}" >/dev/null 2>&1 || true; }
type_text() { zellij --session "$SESSION" action write-chars "$1" >/dev/null 2>&1; }
press_enter() { zellij --session "$SESSION" action write 13 >/dev/null 2>&1; }
send_key() { zellij --session "$SESSION" action send-keys "$1" >/dev/null 2>&1; }

MOCK_PID=""
if [[ "${LIVE:-0}" == "1" ]]; then
    # A live run uses the configured provider (and its key/quota). The catalog's
    # first free entry can be an expired model, so name the working one.
    PORT=""
    export CMD_MODEL="${E2E_MODEL:-stealth/glyph-cluster:free}"
fi
cleanup() {
    zellij kill-session "$SESSION" >/dev/null 2>&1
    zellij delete-session "$SESSION" >/dev/null 2>&1
    if [[ -n "$MOCK_PID" ]]; then kill "$MOCK_PID" >/dev/null 2>&1; fi
    if [[ "${KEEP:-0}" != "1" ]]; then rm -rf "$WORK"; fi
}
trap cleanup EXIT

mkdir -p "$WORK/ws-alpha" "$WORK/ws-beta"
if [[ -n "$PORT" ]]; then
    fuser -k "$PORT/tcp" >/dev/null 2>&1 || true
    python3 "$ROOT/scripts/mock-provider.py" --port "$PORT" --log "$WORK/requests.jsonl" \
        --ready-file "$WORK/ready" >"$WORK/mock.log" 2>&1 &
    MOCK_PID=$!
    for _ in $(seq 1 50); do [[ -f "$WORK/ready" ]] && break; sleep 0.1; done
    [[ -f "$WORK/ready" ]] || { echo "mock provider did not start"; exit 1; }
    export CMD_API_BASE="http://127.0.0.1:$PORT"
    export CMD_API_KEY="mock-key"
fi

echo "== seeding two real sessions in two workspaces"
SESSIONS="$WORK/sessions"
(cd "$WORK/ws-alpha" && "$BIN" --no-tui --session-dir "$SESSIONS" --session-id e2e-alpha \
    --prompt "first question alpha" >"$WORK/seed-alpha.log" 2>&1)
(cd "$WORK/ws-beta" && "$BIN" --no-tui --session-dir "$SESSIONS" --session-id e2e-beta \
    --prompt "first question beta" >"$WORK/seed-beta.log" 2>&1)
if [[ -f "$SESSIONS/e2e-alpha/session.json" && -f "$SESSIONS/e2e-beta/session.json" ]]; then
    pass "Session seeding" "two persisted sessions, one per workspace"
else
    fail "Session seeding" "see $WORK/seed-*.log"
    tail -5 "$WORK/seed-alpha.log" "$WORK/seed-beta.log"
    exit 1
fi

echo "== the same two sessions from the command line"
LIST="$("$BIN" --list-sessions --session-dir "$SESSIONS" 2>&1)"
if grep -qF "2 session(s)" <<<"$LIST" && grep -qF "e2e-alpha" <<<"$LIST" \
    && grep -qF "e2e-beta" <<<"$LIST" && grep -qF "$WORK/ws-alpha" <<<"$LIST"; then
    pass "Session list from the shell" "--list-sessions names both workspaces"
else
    fail "Session list from the shell" "see below"
    printf '%s\n' "$LIST"
fi
(cd "$WORK/ws-beta" && "$BIN" --resume e2e-al --session-dir "$SESSIONS" --no-tui \
    --prompt "second question alpha" --log-file "$WORK/resume-cli.log" >/dev/null 2>&1)
if grep -qF "session workspace session=e2e-alpha workspace=$WORK/ws-alpha" "$WORK/resume-cli.log" 2>/dev/null; then
    pass "Resume from the shell" "--resume moved the process to the session's workspace"
else
    fail "Resume from the shell" "see $WORK/resume-cli.log"
    tail -5 "$WORK/resume-cli.log" 2>/dev/null
fi

echo "== launching the real binary in a throwaway zellij session"
setsid script -qfc "stty rows $ROWS cols $COLS; exec zellij attach -c $SESSION" /dev/null \
    >/dev/null 2>&1 &
sleep 2
type_text "cd $WORK/ws-alpha && $BIN --log-file $WORK/harness.log --session-id probe-$$ --session-dir $SESSIONS; echo APP_EXITED"
press_enter
if wait_for "Command Code" 30; then
    pass "TUI started" "in $WORK/ws-alpha"
else
    fail "TUI started" "no interface"
    screen | sed -n '1,20p'
    exit 1
fi

echo "== opening the selector"
wait_idle 20
send_key "Ctrl s"
if wait_for "Resume a session" 20; then
    pass "Session picker opened" "ctrl+s opens the two-tab selector"
else
    fail "Session picker opened" "nothing opened"
fi
if screen | grep -qF "All" && screen | grep -qF "Workspace" \
    && screen | grep -qF "first question alpha" && screen | grep -qF "first question beta"; then
    pass "All lists both workspaces" "both persisted sessions are rows"
else
    fail "All lists both workspaces" "a row or a tab is missing"
    screen | sed -n '1,40p'
fi

echo "== switching to the workspace tab"
send_key "Right"
sleep 0.6
if screen | grep -qF "first question alpha" && ! screen | grep -qF "first question beta"; then
    pass "Workspace tab filters" "only this directory's session remains"
else
    fail "Workspace tab filters" "the workspace tab shows another directory"
    screen | sed -n '1,40p'
fi

echo "== searching"
send_key "Left"
sleep 0.6
type_text "beta"
sleep 0.5
if screen | grep -qF "first question beta" && ! screen | grep -qF "first question alpha"; then
    pass "Session search" "typing narrows the rows"
else
    fail "Session search" "the search did not filter"
    screen | sed -n '1,40p'
fi

echo "== resuming the other workspace"
BEFORE_DIRS="$(find "$SESSIONS" -mindepth 1 -maxdepth 1 -type d | wc -l)"
press_enter
if wait_for "resumed " 20 && wait_for "first question beta" 20; then
    pass "Session resumed" "the selected session resumed in place"
else
    fail "Session resumed" "no resume notice or transcript"
    screen | sed -n '1,40p'
fi
if screen | grep -qF "$WORK/ws-beta"; then
    pass "Resumed workspace shown" "the interface follows the session's directory"
else
    fail "Resumed workspace shown" "the resumed directory is not reported"
    screen | sed -n '1,45p'
fi

echo "== running a tool in the resumed session"
type_text "RUN-BASH: echo resumed-here > where-am-i.txt"
press_enter
if wait_for_file "$WORK/ws-beta/where-am-i.txt" 40; then
    pass "Resumed tools use its workspace" "the command ran in $WORK/ws-beta"
else
    fail "Resumed tools use its workspace" "no file in the resumed workspace"
    screen | sed -n '1,40p'
fi
if [[ -f "$WORK/ws-alpha/where-am-i.txt" ]]; then
    fail "Old workspace untouched" "the command ran in the previous directory"
else
    pass "Old workspace untouched" "nothing was written to $WORK/ws-alpha"
fi

AFTER_DIRS="$(find "$SESSIONS" -mindepth 1 -maxdepth 1 -type d | wc -l)"
if [[ "$AFTER_DIRS" -eq "$BEFORE_DIRS" ]] && grep -q '"id":"e2e-beta"' "$SESSIONS/e2e-beta/session.json"; then
    pass "Session identity preserved" "no duplicate session; the id stayed e2e-beta"
else
    fail "Session identity preserved" "a new session was created instead"
fi
if grep -q 'first question beta' "$SESSIONS/e2e-beta/session.json" \
    && ! grep -q '"id":"probe-' "$SESSIONS/e2e-beta/session.json"; then
    pass "Transcript kept in its file" "the resumed turns went back to e2e-beta"
else
    fail "Transcript kept in its file" "the transcript did not follow the session"
fi

echo "== closing with escape"
send_key "Ctrl s"
wait_for "Resume a session" 20 >/dev/null 2>&1
sleep 0.5
send_key "Esc"
sleep 1
if screen | grep -qF "Resume a session"; then
    fail "Escape closes the selector" "it stayed open"
    screen | sed -n '1,45p'
else
    pass "Escape closes the selector" "esc dismissed it"
fi

echo "== exit"
send_key "Ctrl q"
sleep 2
if wait_for "APP_EXITED" 10; then
    pass "Clean shutdown" "terminal restored"
else
    fail "Clean shutdown" "the pane did not return to a shell"
fi

echo
printf '%d passed, %d failed\n' "$PASSED" "$FAILED"
[[ $FAILED -eq 0 ]]
