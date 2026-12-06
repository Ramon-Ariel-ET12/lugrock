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

    assert_absent harness-core reqwest eventsource-stream ratatui crossterm provider-protocols command-code-provider-no-official agent-tui guardrails
    # The runtime knows nothing about packages: the process host is an adapter
    # that produces ordinary `Arc<dyn Provider>` values from the outside.
    assert_absent harness-core harness-extensions harness-extension-protocol
    assert_absent harness-api harness-core reqwest ratatui crossterm provider-protocols
    assert_absent harness-api harness-extensions harness-extension-protocol
    # The shared protocol layer is a library, not a second runtime: it may speak
    # HTTP, and it may never learn about the core, an extension or a UI.
    assert_absent provider-protocols harness-core ratatui crossterm command-code-provider-no-official agent-tui guardrails
    # The wire and the host are generic: they speak about capabilities, and they
    # never learn about the runtime, a UI or a concrete extension.
    assert_absent harness-extension-protocol harness-core reqwest ratatui crossterm command-code-provider-no-official agent-tui guardrails
    assert_absent harness-extensions harness-core reqwest ratatui crossterm command-code-provider-no-official agent-tui guardrails
    assert_absent agent-tui harness-core reqwest command-code-provider-no-official
    assert_absent command-code-provider-no-official harness-core ratatui crossterm agent-tui
    # Guardrails is a policy: it must stay a pure extension. It may use the shell
    # parser and the Landlock crate, never the runtime, and never another extension.
    assert_absent guardrails harness-core reqwest ratatui crossterm command-code-provider-no-official agent-tui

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
    printf '  %-42s clean\n' "extensions never reference harness-core"

    # A feature is a dependency edge too: `harness-api` must stay a contract, so it
    # may not inherit a runtime, a process spawner or a signal handler through
    # `tokio`'s feature unification.
    api_features="$(cargo tree -p harness-api -e normal,features --prefix none 2>/dev/null \
        | grep -E '^tokio feature' | sed 's/ (\*)//' | tr -d '"' | awk '{print $3}' | sort -u)"
    for feature in rt rt-multi-thread process signal io-util macros time net; do
        if grep -qx "$feature" <<<"$api_features"; then
            fail "harness-api must not enable tokio's \`$feature\` feature"
        fi
    done
    printf '  %-42s only sync\n' "harness-api tokio features"

    # Look for real constructs, not prose that mentions them.
    if grep -rInE "^[^/]*unsafe[ ({]" crates/ extensions/ app/ --include="*.rs" | grep -v "forbid(unsafe_code)" >/dev/null 2>&1; then
        fail "unsafe code is forbidden"
    fi
    printf '  %-42s clean\n' "no unsafe code"
fi

step "result"
printf 'All checks passed.\n'
