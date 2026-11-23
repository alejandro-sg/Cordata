#!/usr/bin/env bash
# Harness RFC M2a: only `harness-security::env` reads HOME or CORDATA_HOME, or snapshots the environment
# (`std::env::vars`). Everything else asks it
# (`harness_security::env::{cordata_home, user_home, var_home, var_cordata_home, vars, …}`), so the home a binary validated
# at start (`enforce`) is the one every crate uses. A source grep (cargo tree cannot see an env read).
# Exit 0 or fail. Comment lines are ignored; tests are not exempt.
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
cd "$ROOT"

ALLOWED="crates/harness-security/src/env.rs"
PATTERN='env::var(_os)?\(\s*"(HOME|CORDATA_HOME)"\s*\)|std::env::vars(_os)?\(\)|\bhome_dir\(\)'

hits="$(grep -rnE --include='*.rs' "$PATTERN" crates apps | grep -v "^$ALLOWED:" | grep -vE '^[^:]+:[0-9]+:\s*//' || true)"
if [[ -n "$hits" ]]; then
  err "HOME / CORDATA_HOME read outside $ALLOWED:"
  printf '%s\n' "$hits" >&2
  exit 1
fi
ok "ambient env: HOME and CORDATA_HOME are read only in $ALLOWED"
