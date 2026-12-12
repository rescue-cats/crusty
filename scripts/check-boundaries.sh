#!/usr/bin/env sh
set -eu

# Verify strict crate boundary invariants documented in docs/architecture.md & AGENTS.md.

check_forbidden() {
    crate="$1"
    shift
    tree_out="$(cargo tree -p "$crate" --prefix none)"
    for forbidden in "$@"; do
        if printf '%s\n' "$tree_out" | grep -Eq "^${forbidden} v"; then
            printf 'ERROR: Crate boundary violation! %s transitively depends on forbidden crate %s\n' "$crate" "$forbidden" >&2
            exit 1
        fi
    done
    printf 'OK: %s boundary check passed\n' "$crate"
}

check_forbidden crusty-tui crusty-core crusty-storage crusty-bouncer crusty-daemon rusqlite
check_forbidden crusty-daemon ratatui crossterm
check_forbidden crusty-core crusty-ipc crusty-storage crusty-bouncer crusty-daemon crusty-tui
check_forbidden crusty-ipc crusty-core crusty-storage crusty-bouncer crusty-daemon crusty-tui
check_forbidden crusty-storage crusty-core crusty-ipc crusty-bouncer crusty-daemon crusty-tui
check_forbidden crusty-bouncer crusty-ipc crusty-daemon crusty-tui ratatui crossterm
