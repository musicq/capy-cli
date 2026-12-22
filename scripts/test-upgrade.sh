#!/bin/sh
# Test the daemon's switch to another version with two real binaries (docs/testing.md, "Daemon upgrades").
#
# The second one is built from the same source with CAPY_VERSION_OVERRIDE, so it calls itself 0.99.0. It has a target
# directory of its own, or the two builds would replace each other. Arguments go to the test binary:
#   scripts/test-upgrade.sh --test-threads 4
set -eu
cd "$(dirname "$0")/.."

version=0.99.0
next_dir="${CARGO_TARGET_DIR:-target}/next"
CAPY_VERSION_OVERRIDE=$version cargo build --bin capy --target-dir "$next_dir"
next="$(cd "$next_dir/debug" && pwd)/capy"
[ "$("$next" --version)" = "capy $version" ] || {
    echo "test-upgrade: $next is not capy $version" >&2
    exit 1
}
# `cargo test --test` doesn't build the examples
cargo build --example fake_mcp_server
CAPY_TEST_NEXT="$next" cargo test --test daemon upgrade:: -- --include-ignored "$@"
# The same from the TUI's side
CAPY_TEST_NEXT="$next" cargo test --test thin_client -- upgraded taking_over an_update "$@"
