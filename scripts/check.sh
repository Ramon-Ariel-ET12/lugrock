#!/usr/bin/env bash
# Full verification gate: formatting, lints, tests, build, and the architecture
# boundaries the design depends on.
#
#   ./scripts/check.sh            # everything
#   ./scripts/check.sh --quick    # skip cargo build (tests already build)

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
QUICK=0
[[ "${1:-}" == "--quick" ]] && QUICK=1

step() { printf '\n\033[1m== %s\033[0m\n' "$1"; }
fail() { printf '\033[31mFAIL\033[0m %s\n' "$1"; exit 1; }

step "cargo fmt --check"
cargo fmt --all --check

step "cargo clippy --workspace --all-targets -- -D warnings"
cargo clippy --workspace --all-targets -- -D warnings

step "cargo test --workspace"
cargo test --workspace

if [[ $QUICK -eq 0 ]]; then
    step "cargo build --workspace"
    cargo build --workspace
fi

step "architecture boundaries"

tree_of() { cargo tree -p "$1" --prefix none | sed 's/ (\*)//' | awk '{print $1}' | sort -u; }

assert_absent() { # crate forbidden...
    local crate="$1"; shift
    local tree
    tree="$(tree_of "$crate")"
    for dependency in "$@"; do
        if grep -qx "  *${dependency}" <<<"$tree" || grep -qE "(^| )${dependency} " <<<"$(cargo tree -p "$crate")"; then
            fail "${crate} must not depend on ${dependency}"
        fi
    done
    printf '  %-42s no %s\n' "$crate" "$*"
}

assert_absent harness-core reqwest eventsource-stream ratatui crossterm command-code-provider-no-official agent-tui
assert_absent harness-api harness-core reqwest ratatui crossterm
assert_absent agent-tui harness-core reqwest command-code-provider-no-official
assert_absent command-code-provider-no-official harness-core ratatui crossterm agent-tui
# Guardrails is a policy: it must stay a pure extension. It may use the shell
# parser and the Landlock crate, never the runtime, and never another extension.
assert_absent guardrails harness-core reqwest ratatui crossterm command-code-provider-no-official agent-tui

if grep -rInE "command_code_provider_no_official|tool_bash|agent_tui|guardrails" crates/ >/dev/null 2>&1; then
    fail "the harness sources must not name an extension"
fi
printf '  %-42s clean\n' "no extension names in crates/"

# Code-level only: documentation may name the crate it deliberately avoids.
if grep -rIn "harness_core" extensions/ --include="*.rs" >/dev/null 2>&1; then
    fail "extensions must not reference harness-core"
fi
if grep -nE "^harness-core" extensions/*/Cargo.toml >/dev/null 2>&1; then
    fail "extensions must not depend on harness-core"
fi
printf '  %-42s clean\n' "extensions never reference harness-core"

# Look for real constructs, not prose that mentions them.
if grep -rInE "^[^/]*unsafe[ ({]" crates/ extensions/ app/ --include="*.rs" | grep -v "forbid(unsafe_code)" >/dev/null 2>&1; then
    fail "unsafe code is forbidden"
fi
printf '  %-42s clean\n' "no unsafe code"

step "result"
printf 'All checks passed.\n'
