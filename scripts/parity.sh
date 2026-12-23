#!/usr/bin/env bash
# Parity dashboard: diff our engine's capability lists against the oracle's.
#
# The oracle side comes from scripts/oracle-caps.sh (queried once, cached in
# tmp/oracle-caps). The engine side is queried live through the rusty-sqlite
# CLI. Per area we report matches, missing names and extra names, and write the
# full gap lists to files so progress is easy to track.
#
# Usage: scripts/parity.sh [options]
#   --caps DIR    oracle snapshot directory (default: tmp/oracle-caps)
#   --ours PATH   rusty-sqlite binary (default: $RUSTY_SQLITE_BIN or
#                 target/debug/rusty-sqlite)
#   --out DIR     where to write ours-/missing-/extra- lists (default: tmp/parity)
#   -v, --verbose show the missing names for each area (truncated for large gaps)
#   --strict      exit non-zero if any area is not an exact match
#   -h, --help    show this help
#
# This script never builds anything: build the CLI first with
#   CARGO_BUILD_JOBS=2 cargo build --bin rusty-sqlite
set -euo pipefail
cd "$(dirname "$0")/.."

CAPS="tmp/oracle-caps"
OURS="${RUSTY_SQLITE_BIN:-target/debug/rusty-sqlite}"
OUT="tmp/parity"
VERBOSE=0
STRICT=0

usage() {
  awk 'NR > 2 { if ($0 !~ /^#/) exit; sub(/^# ?/, ""); print }' "$0"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --caps) CAPS="$2"; shift 2 ;;
    --ours) OURS="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    -v | --verbose) VERBOSE=1; shift ;;
    --strict) STRICT=1; shift ;;
    -h | --help) usage; exit 0 ;;
    *)
      echo "error: unknown option '$1' (try --help)" >&2
      exit 2
      ;;
  esac
done

AREAS=(compile_options function_list module_list pragma_list collation_list)

if [[ ! -d "$CAPS" || ! -f "$CAPS/compile_options.txt" ]]; then
  echo "oracle snapshot missing, creating $CAPS ..."
  scripts/oracle-caps.sh "$CAPS"
fi

if [[ ! -x "$OURS" ]]; then
  echo "error: rusty-sqlite binary not found at '$OURS'" >&2
  echo "hint: CARGO_BUILD_JOBS=2 cargo build --bin rusty-sqlite" >&2
  echo "      or pass --ours /path/to/rusty-sqlite" >&2
  exit 2
fi

mkdir -p "$OUT"
WORK="$(mktemp -d)"
trap 'status=$?; rm -rf "$WORK"; exit $status' EXIT
: >"$WORK/parity.db"

# The SQL each area needs from our CLI, and how to pull the name out of a row.
# Our CLI prints list mode: one row per line, cells joined with `|`.
area_sql() {
  case "$1" in
    compile_options) echo "PRAGMA compile_options;" ;;
    function_list) echo "PRAGMA function_list;" ;;
    module_list) echo "PRAGMA module_list;" ;;
    pragma_list) echo "PRAGMA pragma_list;" ;;
    collation_list) echo "PRAGMA collation_list;" ;;
  esac
}

extract_names() {
  case "$1" in
    # collation_list rows are `seq|name`; everything else starts with the name.
    collation_list) awk -F'|' 'NF { print $NF }' ;;
    *) awk -F'|' 'NF { print $1 }' ;;
  esac | tr -d '\r' | sed 's/^[[:space:]]*//; s/[[:space:]]*$//' |
    sed '/^$/d' | LC_ALL=C sort -u
}

printf 'oracle: %s\n' "$(sed -n 's/^version=//p' "$CAPS/oracle.txt" 2>/dev/null || true)"
printf 'ours:   %s\n\n' "$OURS"
printf '%-16s %7s %7s %8s %6s\n' area matched total missing extra
printf '%-16s %7s %7s %8s %6s\n' ---------------- ------- ------- -------- ------

total_matched=0
total_oracle=0
total_missing=0
total_extra=0
dirty=0

for area in "${AREAS[@]}"; do
  oracle_file="$CAPS/$area.txt"
  [[ -f "$oracle_file" ]] || { echo "error: missing $oracle_file" >&2; exit 2; }
  LC_ALL=C sort -u "$oracle_file" -o "$oracle_file"

  sql="$(area_sql "$area")"
  "$OURS" "$WORK/parity.db" "$sql" >"$WORK/$area.raw" 2>"$WORK/$area.err" || true
  extract_names "$area" <"$WORK/$area.raw" >"$OUT/ours-$area.txt"

  comm -12 "$oracle_file" "$OUT/ours-$area.txt" >"$WORK/$area.matched"
  comm -23 "$oracle_file" "$OUT/ours-$area.txt" >"$OUT/missing-$area.txt"
  comm -13 "$oracle_file" "$OUT/ours-$area.txt" >"$OUT/extra-$area.txt"

  matched=$(wc -l <"$WORK/$area.matched")
  total=$(wc -l <"$oracle_file")
  missing=$(wc -l <"$OUT/missing-$area.txt")
  extra=$(wc -l <"$OUT/extra-$area.txt")

  printf '%-16s %7s %7s %8s %6s\n' "$area" "$matched" "$total" "$missing" "$extra"

  if ((VERBOSE)) && ((missing > 0)); then
    local_show=$(sed -n '1,20p' "$OUT/missing-$area.txt" | paste -sd, - | sed 's/,/, /g')
    printf '  missing: %s\n' "$local_show"
    ((missing > 20)) && printf '  ... %s more in %s\n' "$((missing - 20))" "$OUT/missing-$area.txt"
  fi
  if [[ -s "$WORK/$area.err" ]]; then
    printf '  note: %s\n' "$(head -1 "$WORK/$area.err")"
  fi

  total_matched=$((total_matched + matched))
  total_oracle=$((total_oracle + total))
  total_missing=$((total_missing + missing))
  total_extra=$((total_extra + extra))
  ((missing == 0 && extra == 0)) || dirty=1
done

printf '%-16s %7s %7s %8s %6s\n' TOTAL "$total_matched" "$total_oracle" "$total_missing" "$total_extra"
echo
echo "gap lists written to $OUT/ (missing-<area>.txt, extra-<area>.txt)"

if ((STRICT && dirty)); then
  echo "parity: FAIL (--strict)" >&2
  exit 1
fi
echo "parity: $total_matched/$total_oracle names matched across ${#AREAS[@]} areas"
