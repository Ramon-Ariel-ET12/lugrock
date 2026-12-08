#!/usr/bin/env bash
# Full verification gate: formatting, lints, tests, build, and the architecture
# boundaries the design depends on.
#
#   ./scripts/check.sh                 # everything
#   ./scripts/check.sh --quick         # skip cargo build (tests already build)
#   ./scripts/check.sh fmt clippy      # just those steps, in this order
#
# Steps: fmt, clippy, test, build, boundaries. CI runs one step per job so a
# failure says which gate broke without paying for the whole suite; the same
# commands run here, so a green CI means a green `check.sh` and the reverse.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
QUICK=0
REQUESTED=()
for argument in "$@"; do
    case "$argument" in
        --quick) QUICK=1 ;;
        fmt|clippy|test|build|boundaries) REQUESTED+=("$argument") ;;
        *)
            printf 'unknown step `%s` (use fmt, clippy, test, build or boundaries)\n' "$argument" >&2
            exit 2
            ;;
    esac
done
if [[ ${#REQUESTED[@]} -eq 0 ]]; then
    REQUESTED=(fmt clippy test build boundaries)
fi
wanted() {
    local step
    for step in "${REQUESTED[@]}"; do [[ "$step" == "$1" ]] && return 0; done
    return 1
}

step() { printf '\n\033[1m== %s\033[0m\n' "$1"; }
fail() { printf '\033[31mFAIL\033[0m %s\n' "$1"; exit 1; }

if wanted fmt; then
    step "cargo fmt --check"
    cargo fmt --all --check
fi

if wanted clippy; then
    step "cargo clippy --workspace --all-targets -- -D warnings"
    cargo clippy --workspace --all-targets -- -D warnings
fi

if wanted test; then
    step "cargo test --workspace"
    cargo test --workspace
fi

if wanted build && [[ $QUICK -eq 0 ]]; then
    step "cargo build --workspace"
    cargo build --workspace
fi

if wanted boundaries; then
    step "architecture boundaries"

    tree_of() { cargo tree -p "$1" --prefix none | sed 's/ (\*)//' | awk '{print $1}' | sort -u; }

    # Every dependency edge that could carry a forbidden crate, including the
    # ones `cargo tree` hides by default: dev- and build-dependencies, target
    # specific tables, and optional dependencies that a feature could enable.
    tree_of_all() { # crate
        # No `"$@"` here: it would be forwarded to `cargo tree` as a filter, and a
        # crate name is not a filter. Each invocation names its own flags.
        {
            cargo tree -p "$1" --prefix none -e normal,build,dev 2>/dev/null
            cargo tree -p "$1" --prefix none -e normal,build,dev --all-features 2>/dev/null
            cargo tree -p "$1" --prefix none -e normal,build,dev --target all 2>/dev/null
        } | sed 's/ (\*)//' | awk '{print $1}' | sort -u
    }

    assert_absent() { # crate forbidden...
        local crate="$1"; shift
        local tree
        tree="$(tree_of_all "$crate")"
        for dependency in "$@"; do
            if grep -qx -- "${dependency}" <<<"$tree"; then
                fail "${crate} must not depend on ${dependency}"
            fi
        done
        printf '  %-42s no %s\n' "$crate" "$*"
    }

    # The engine owns the whole implementation: runtime, providers and their
    # transport/protocol adapters, tools, sessions, commands, configuration,
    # extension packages and the wire. It may speak HTTP because provider
    # protocols are its responsibility; it must stay free of a user interface and
    # of every extension.
    assert_absent harness-core ratatui crossterm command-code-provider-no-official agent-tui guardrails
    # The engine must not depend on the SDK: the SDK is a facade over the engine,
    # and the reverse edge would be a cycle.
    assert_absent harness-core harness-sdk
    # The SDK is the extension-facing facade. It may depend on the engine (that is
    # how a provider reuses the shared transport and adapters) and nothing else in
    # this workspace.
    assert_absent harness-sdk ratatui crossterm command-code-provider-no-official agent-tui guardrails
    # Extensions build against the SDK only. They never name the engine in a
    # manifest or a source file (checked below); the SDK itself links the engine,
    # so `cargo tree` necessarily shows it here.
    assert_absent agent-tui command-code-provider-no-official
    assert_absent command-code-provider-no-official ratatui crossterm agent-tui
    # (reqwest arrives transitively through the SDK's shared provider transport,
    # which is the point: a policy does not reimplement it and does not use it.)
    assert_absent guardrails ratatui crossterm command-code-provider-no-official agent-tui

    # Case-insensitive, and matching the identifier forms a Rust file would
    # contain (`command_code_provider_no_official`, `CommandCodeProvider`, …).
    if grep -rIniE "command.code.provider|agent.tui|guardrails|harness_sandbox" crates/ >/dev/null 2>&1; then
        fail "the harness sources must not name an extension"
    fi
    printf '  %-42s clean\n' "no extension names in crates/"

    # Code-level only: documentation may name the crate it deliberately avoids.
    if grep -rIn "harness_core" extensions/ --include="*.rs" >/dev/null 2>&1; then
        fail "extensions must not reference harness-core"
    fi
    # Both the inline and the table form of a dependency entry, indented or not.
    if grep -nE "^[[:space:]]*(harness-core[[:space:]]*[.=]|\[dependencies\.harness-core\]|\[dev-dependencies\.harness-core\]|\[build-dependencies\.harness-core\])" extensions/*/Cargo.toml >/dev/null 2>&1; then
        fail "extensions must not depend on harness-core"
    fi
    printf '  %-42s clean\n' "extensions never depend on harness-core"

    # Obsolete crates must not creep back in as names or dependencies.
    for stale in harness-api provider-protocols harness-extensions harness-extension-protocol; do
        # Packaging artifacts (`src/`, `pkg/`, the extracted `own-harness/`) are
        # ignored by git and are not part of the tree's architecture.
        if grep -rIn --include="Cargo.toml" "^[[:space:]]*${stale}[[:space:]]*=" . \
            --exclude-dir=target --exclude-dir=src --exclude-dir=pkg --exclude-dir=own-harness >/dev/null 2>&1; then
            fail "obsolete crate \`${stale}\` is still declared"
        fi
        if [[ -d "crates/${stale}" ]]; then
            fail "obsolete crate directory crates/${stale} still exists"
        fi
    done
    printf '  %-42s clean\n' "no obsolete crates"

    # Look for real constructs, not prose that mentions them.
    if grep -rInE "^[^/]*unsafe[ ({]" crates/ extensions/ app/ --include="*.rs" | grep -v "forbid(unsafe_code)" >/dev/null 2>&1; then
        fail "unsafe code is forbidden"
    fi
    printf '  %-42s clean\n' "no unsafe code"
fi

step "result"
printf 'All checks passed.\n'
