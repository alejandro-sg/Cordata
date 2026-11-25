#!/usr/bin/env bash
# Deterministic verification for Cordata.
#   scripts/verify.sh          # fast: secrets, then the TUI workspace's tests
#   scripts/verify.sh --all    # also the native app's tests

set -e

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

echo "=== 1. Secrets and credentials ==="
(cd "$ROOT" && cargo run -q -p cordata-guard --bin cordata-secrets)

echo "=== 1b. Layer, environment, file-size and shim rules ==="
(cd "$ROOT" && scripts/check-layers.sh && scripts/check-no-ambient-env.sh && scripts/check-no-acp-core.sh apps && scripts/check-file-sizes.sh 1200 crates apps)

echo "=== 2. TUI tests (make tui-test) ==="
(cd "$ROOT" && make tui-test)

if [ "$1" = "--all" ]; then
    echo "=== 3. Native app tests (make app-test) ==="
    (cd "$ROOT" && make app-test)
fi

echo "VERIFICATION PASSED (exit code 0)"
