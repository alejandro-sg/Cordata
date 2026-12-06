#!/usr/bin/env bash
# The harness RFC's layer rules (03-architecture), checked offline with `cargo tree` and a source grep:
#   1. An L0-L2 crate links no multi-thread async runtime, tree-sitter, rusqlite or model2vec, and spawns no process.
#   2. L0 depends on serde and serde_json only.
#   3. Edges between harness crates point down a layer or sideways, never up; an L0-L2 crate depends on no crate that
#      has not been given a layer yet (the pre-harness crates are L3 or L4 until their milestone moves them).
#   4. Every `crates/harness-*` crate has a layer here: a new crate fails until it is placed.
# Exit 0 or fail. `scripts/check-layers.sh` from anywhere in the checkout.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
cd "$ROOT"

# crate -> layer (0-4; "dev" for tools that ship nowhere). Add each crate in the milestone that creates it.
# (A case, not an associative array: macOS ships bash 3.2.)
layer_of() {
  case "$1" in
    harness-protocol) echo 0 ;;
    harness-security) echo 1 ;;
    harness-sandbox) echo 1 ;;
    harness-store) echo 1 ;;
    harness-context) echo 1 ;;
    harness-core) echo 2 ;;
    harness-orchestra) echo 2 ;;
    harness-providers) echo 3 ;;
    harness-tools) echo 3 ;;
    harness-mcp) echo 3 ;;
    harness-checkpoints) echo 3 ;;
    harness-egress) echo 3 ;;
    isolation-cow) echo 3 ;;
    peer-bus) echo 3 ;;
    pipeline-coding) echo 3 ;;
    sandbox-linux) echo 3 ;;
    sandbox-seatbelt) echo 3 ;;
    store-sqlite) echo 3 ;;
    worker-cli) echo 3 ;;
    worker-native) echo 3 ;;
    cordata-evolve) echo 4 ;;
    cordata-quota) echo 4 ;;
    cordata-shunt) echo 4 ;;
    harness-bench) echo dev ;;
    harness) echo 4 ;;
    harness-ui-model) echo 1 ;;
    harness-notify) echo 3 ;;
    harness-repomap) echo 3 ;;
    harness-routing) echo 2 ;;
    shunt-core) echo 2 ;;
    harness-review) echo 2 ;;
    harness-learn) echo 2 ;;
    harness-learner) echo 1 ;;
    remote-ec2) echo 3 ;;
    remote-ssh) echo 3 ;;
    *) echo "" ;;
  esac
}
PLACED=(harness harness-learn harness-learner remote-ec2 remote-ssh harness-review harness-routing shunt-core harness-repomap harness-ui-model harness-notify harness-protocol harness-security harness-store harness-sandbox harness-context harness-core harness-orchestra harness-providers harness-tools harness-mcp harness-checkpoints harness-egress isolation-cow peer-bus pipeline-coding sandbox-linux sandbox-seatbelt store-sqlite worker-cli worker-native cordata-evolve cordata-quota cordata-shunt harness-bench)
# Files allowed to start a process in an L0-L2 crate, each with its reason:
#   harness-security credentials.rs: Keychain reads through /usr/bin/security, which created the items (no prompt).
SPAWN_OK="crates/harness-security/src/credentials.rs"

fail=0
bad() { err "$*"; fail=1; }

for dir in crates/harness-*; do
  name="$(basename "$dir")"
  [[ -n "$(layer_of "$name")" ]] || bad "$name has no layer in scripts/check-layers.sh"
done

# `cargo tree` for one package; a failure stops the check with its message (never a silent pass).
tree() {
  local out
  if ! out="$(cargo tree -q --offline -p "$@" 2>&1)"; then
    err "cargo tree -p $* failed:"; printf '%s\n' "$out" >&2; exit 2
  fi
  printf '%s\n' "$out"
}
# Direct normal dependencies of a package, one name per line.
deps() { tree "$1" -e normal --depth 1 --prefix none --format '{p}' | tail -n +2 | awk '{print $1}' | sort -u; }
# Every package in its normal graph, with features, for rule 1.
graph() { tree "$1" -e normal,features --prefix none --format '{p} {f}'; }

for name in "${PLACED[@]}"; do
  layer="$(layer_of "$name")"
  [[ "$layer" == dev ]] && continue
  [[ -d "crates/$name" || -d "apps/$name" ]] || { bad "$name has a layer but no crates/$name or apps/$name"; continue; }
  if (( layer <= 2 )); then
    g="$(graph "$name")" || exit 2
    grep -Eq '^(tree-sitter[a-z-]*|rusqlite|libsqlite3-sys|model2vec-rs) ' <<<"$g" && bad "$name (L$layer) links a heavy native dependency: $(grep -Eo '^(tree-sitter[a-z-]*|rusqlite|libsqlite3-sys|model2vec-rs) ' <<<"$g" | sort -u | tr '\n' ' ')"
    grep -Eq '^tokio .*rt-multi-thread' <<<"$g" && bad "$name (L$layer) links tokio's multi-thread runtime"
    spawners="$(grep -rEln 'Command::new\(|tokio::process' "crates/$name/src" | grep -vxF "$SPAWN_OK" || true)"
    [[ -z "$spawners" ]] || bad "$name (L$layer) spawns a process: $(tr '\n' ' ' <<<"$spawners")"
  fi
  direct="$(deps "$name")" || exit 2
  for dep in $direct; do
    if (( layer == 0 )); then
      [[ "$dep" == serde || "$dep" == serde_json ]] || bad "$name (L0) depends on $dep; L0 is serde only"
      continue
    fi
    # M10: the gate (validator, grader, adoption log) is for L4 hosts only. A learner below L4 uses
    # harness-learner, so it cannot import the grader.
    if [[ "$dep" == harness-learn ]] && (( layer < 4 )); then
      bad "$name (L$layer) depends on harness-learn; only L4 hosts may (learners use harness-learner)"
    fi
    dl="$(layer_of "$dep")"
    if [[ -n "$dl" ]]; then
      [[ "$dl" == dev ]] && { bad "$name depends on the dev crate $dep"; continue; }
      (( dl <= layer )) || bad "$name (L$layer) depends on $dep (L$dl): edges point down or sideways"
    elif (( layer <= 2 )) && [[ -d "crates/$dep" || -d "apps/$dep" ]]; then
      bad "$name (L$layer) depends on $dep, which has no layer yet"
    fi
  done
done

if (( fail )); then
  err "layer check failed"
  exit 1
fi
ok "layers: ${#PLACED[@]} harness crate(s) placed, rules hold"
