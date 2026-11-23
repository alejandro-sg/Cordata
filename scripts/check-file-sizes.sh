#!/usr/bin/env bash
# Harness RFC M4a: checks that no `.rs` file in the given directories exceeds the line limit.
# Usage: scripts/check-file-sizes.sh <max-lines> <dir>...
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

if (( $# < 2 )); then
  err "usage: $0 <max-lines> <dir>..."
  exit 2
fi

limit="$1"
shift
if ! [[ "$limit" =~ ^[0-9]+$ ]] || (( limit == 0 )); then
  err "max-lines must be a positive integer, got: $limit"
  exit 2
fi

fail=0
checked=0

for arg in "$@"; do
  target="$arg"
  if [[ ! -e "$target" && -e "$ROOT/$arg" ]]; then
    target="$ROOT/$arg"
  fi
  if [[ ! -e "$target" ]]; then
    err "not found: $arg"
    fail=1
    continue
  fi
  while IFS= read -r -d '' file; do
    checked=$((checked + 1))
    lines="$(wc -l < "$file" | tr -d '[:space:]')"
    if (( lines > limit )); then
      err "$file: $lines lines (limit $limit)"
      fail=1
    fi
  done < <(find "$target" -name target -prune -o -type f -name '*.rs' -print0 | sort -z)
done

if (( checked == 0 )); then
  err "no .rs files found in: $*"
  exit 1
fi

if (( fail )); then
  err "file-size check failed (limit $limit lines)"
  exit 1
fi

ok "file sizes: $checked .rs file(s) <= $limit lines"
