#!/usr/bin/env bash
# Deterministic verification for Cordata.
#   scripts/verify.sh          # secrets, the layer and size rules, then the whole workspace's tests
#   scripts/verify.sh --all    # the same (kept so existing callers still work)

set -e

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

echo "=== 1. Secrets and credentials ==="
(cd "$ROOT" && cargo run -q -p cordata-guard --bin cordata-secrets)

echo "=== 1b. Layer, environment, file-size and shim rules ==="
(cd "$ROOT" && scripts/check-layers.sh && scripts/check-no-ambient-env.sh && scripts/check-no-acp-core.sh apps && scripts/check-file-sizes.sh 1200 crates apps)

echo "=== 2. Workspace tests (make tui-test) ==="
(cd "$ROOT" && make tui-test)

echo "VERIFICATION PASSED (exit code 0)"
