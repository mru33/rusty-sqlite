#!/usr/bin/env bash
# Snapshot the reference oracle's capability lists into plain text files.
#
# The oracle is the pinned SQLite CLI in `no rust/` (override with ORACLE=...).
# Downstream, scripts/parity.sh diffs our engine against this snapshot, so the
# oracle is queried once and the result stays stable across runs.
#
# Usage: scripts/oracle-caps.sh [OUTPUT_DIR]
#   OUTPUT_DIR defaults to tmp/oracle-caps.
#   SQLITE3_H points at a sqlite3.h to use for the C API list; otherwise the
#   header shipped with the oracle amalgamation is used when present.
set -euo pipefail
cd "$(dirname "$0")/.."

ORACLE="${ORACLE:-no rust/sqlite3}"
OUT="${1:-tmp/oracle-caps}"

if [[ ! -x "$ORACLE" ]]; then
  echo "error: oracle not found or not executable at '$ORACLE'" >&2
  echo "hint: run scripts/fetch-sqlite.sh, or set ORACLE=/path/to/sqlite3" >&2
  exit 1
fi

mkdir -p "$OUT"

query() {
  "$ORACLE" :memory: "$1"
}

# Normalise one list: drop CR from CRLF, drop blank lines, sort and dedupe.
normalise() {
  tr -d '\r' | sed '/^[[:space:]]*$/d' | LC_ALL=C sort -u
}

{
  echo "path=$ORACLE"
  query "SELECT 'version=' || sqlite_version();"
  query "SELECT 'source_id=' || sqlite_source_id();"
} >"$OUT/oracle.txt"

query "PRAGMA compile_options;" | normalise >"$OUT/compile_options.txt"

# Names only: SQLite lists a function once per argument-count/variant, which
# makes the raw list noisy for a parity dashboard.
query "SELECT DISTINCT name FROM pragma_function_list;" | normalise >"$OUT/function_list.txt"
# Use the PRAGMA form: pragma_module_list also lists itself, module_list does not.
query "PRAGMA module_list;" | normalise >"$OUT/module_list.txt"
query "SELECT DISTINCT name FROM pragma_pragma_list;" | normalise >"$OUT/pragma_list.txt"
query "SELECT DISTINCT name FROM pragma_collation_list;" | normalise >"$OUT/collation_list.txt"

# CLI surface: the dot-commands named by `.help`, and the output modes named by
# `.mode --list` (both are what a user can discover from the shell itself).
query ".help" | sed -n 's/^\.\([a-z0-9_]*\).*/\1/p' | normalise >"$OUT/dot_commands.txt"
query ".mode --list" | sed -n 's/^available modes:[[:space:]]*//p' |
  tr ' ' '\n' | normalise >"$OUT/output_modes.txt"

# C API reference: every sqlite3_* function declared by sqlite3.h (the
# declaration lines start with SQLITE_API, so prose mentions in comments do
# not count). The amalgamation ships the header next to the CLI, so the list
# normally exists.
HEADER="${SQLITE3_H:-}"
if [[ -z "$HEADER" ]]; then
  for candidate in "no rust/sqlite3.h" "no rust"/sqlite-amalgamation-*/sqlite3.h; do
    if [[ -f "$candidate" ]]; then
      HEADER="$candidate"
      break
    fi
  done
fi
if [[ -n "$HEADER" && -f "$HEADER" ]]; then
  grep -E '^SQLITE_API' "$HEADER" |
    grep -oE 'sqlite3_[a-zA-Z0-9_]+[[:space:]]*\(' |
    sed -E 's/[[:space:]]*\($//' | normalise >"$OUT/c_api.txt"
  echo "header=$HEADER" >>"$OUT/oracle.txt"
else
  rm -f "$OUT/c_api.txt"
  echo "c_api: no sqlite3.h found (set SQLITE3_H to measure it)" >&2
fi

echo "oracle snapshot: $OUT ($(query 'SELECT sqlite_version();'))"
for area in compile_options function_list module_list pragma_list collation_list \
  dot_commands output_modes c_api; do
  [[ -f "$OUT/$area.txt" ]] || continue
  printf '  %-18s %s\n' "$area" "$(wc -l <"$OUT/$area.txt")"
done
