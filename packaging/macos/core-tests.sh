#!/usr/bin/env bash
# Informational unit-test run on the arm64 macOS runner.
#
# The macOS test leg is not a release gate (see docs/dev/macos-deferred.md), so
# this script exits non-zero on failure — the step is marked failed and its log
# lists the failing tests — while the workflow step's `continue-on-error` keeps
# the .dmg upload from being blocked.
#
# Usage: core-tests.sh
#
# Requires RUST_TARGET to be exported (aarch64-apple-darwin in the workflow).

set -uo pipefail

target="${RUST_TARGET:-aarch64-apple-darwin}"
log="${RUNNER_TEMP:-/tmp}/dblocal-core-tests.log"

echo "== cargo test -p dblocal-core --target ${target}"
cargo test -p dblocal-core --target "$target" 2>&1 | tee "$log"
status=${PIPESTATUS[0]}

echo
echo "== summary"
if [ "$status" -eq 0 ]; then
  echo "dblocal-core tests: PASSED"
  exit 0
fi

echo "dblocal-core tests: FAILED (exit ${status})"
echo "Failing tests:"
# `cargo test` prints "test <name> ... FAILED" per failing test.
grep -E '^test .+ \.\.\. FAILED' "$log" | sort -u || true
echo "Full log: ${log}"
exit "$status"
