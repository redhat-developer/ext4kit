#!/usr/bin/env bash
# The library never writes to the terminal or exits the process: warnings
# and progress go through `api::Events` and the returned reports. Only the
# `ext4kit` binary (src/main.rs) may print. Clippy enforces the print
# macros (lib.rs denies print_stdout/print_stderr); this script adds the
# escape hatches and keeps a terminal or progress crate out of the
# library's dependencies.
#
# Run from the repository root; no arguments. Exits non-zero on a finding.
set -euo pipefail

if grep -RnE 'io::(stdout|stderr)\(\)|process::(exit|abort)' src \
    --include='*.rs' --exclude='main.rs'; then
    echo "error: library code writes to the terminal or exits the process" >&2
    exit 1
fi

# Any table can declare it (dependencies, target-specific dependencies,
# or a dotted `name.workspace` key); the binary and library share this
# manifest, so the rule covers the whole file.
if grep -Eq '^[[:space:]]*(indicatif|console|crossterm|termcolor)[[:space:]]*[=.]' \
    Cargo.toml; then
    echo "error: the package must not depend on a terminal or progress crate" >&2
    exit 1
fi
