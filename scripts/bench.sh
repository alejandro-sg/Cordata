#!/usr/bin/env bash
# Cordata's hot paths, in release builds, offline: `scripts/bench.sh` (or `make bench`). Prints `BENCH` lines.
#   redaction throughput · a transcript frame's draw cost · session save/list · MCP server start · repo map vs grep ·
#   cold starts · git
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

ms() { # median wall time of 11 runs of "$@", in ms (harness-bench: no Python, AGENTS.md invariant 1)
  "$ROOT/target/release/harness-bench" --time --runs 11 -- "$@"
}

log "=== baseline (hermetic: scripted provider, synthetic fixtures; bench/baseline.json)"
(cd "$ROOT" && cargo run -q --release -p harness-bench -- --check bench/baseline.json)

log "=== micro (release, hermetic)"
(cd "$ROOT" && cargo test -q --release -p harness-security bench_ -- --ignored --nocapture 2>/dev/null | grep BENCH)
(cd "$ROOT" && cargo test -q --release -p acp-core bench_ -- --ignored --nocapture 2>/dev/null | grep BENCH)
(cd "$ROOT" && cargo test -q --release -p cordata-repomap --features embed bench_ -- --ignored --nocapture 2>/dev/null | grep BENCH)
(cd "$ROOT" && cargo test -q --profile app-release -p cordata-view --features crossterm bench_ -- --ignored --nocapture 2>/dev/null | grep BENCH)
(cd "$ROOT" && cargo test -q --profile app-release -p cordata-app bench_ -- --ignored --nocapture 2>/dev/null | grep BENCH)

log "=== process"
(cd "$ROOT" && cargo build -q --release -p acp-tui -p cordata-run -p cordata-doctor -p harness-bench)
for bin in acp-tui cordata-run cordata-doctor; do
  exe="$ROOT/target/release/$bin"
  [[ -x "$exe" ]] && log "BENCH cold start $bin --help $(ms "$exe" --help)ms · $(du -h "$exe" | cut -f1) on disk"
done
log "BENCH git refresh, sequential: status $(ms git -C "$ROOT" status --porcelain=v2 --branch)ms + worktree list $(ms git -C "$ROOT" worktree list --porcelain)ms"
