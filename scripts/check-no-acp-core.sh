#!/usr/bin/env bash
# Harness RFC M8a: no host depends on the old acp-core shim. It became the `harness` facade (crates/harness); a
# dependency, an import or a crate named acp-core anywhere under the given folders fails. Exit 0 or fail.
#   scripts/check-no-acp-core.sh apps        (the gate's form; more folders may follow)
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
cd "$ROOT"
(( $# )) || set -- apps
hits="$(grep -rnE --include='*.rs' --include='Cargo.toml' '\bacp[-_]core\b' "$@" || true)"
[[ -d crates/acp-core ]] && hits+=$'\ncrates/acp-core still exists'
if [[ -n "${hits//[$'\n ']/}" ]]; then
  err "acp-core is still used:"
  printf '%s\n' "$hits" >&2
  exit 1
fi
ok "no acp-core in: $*"
