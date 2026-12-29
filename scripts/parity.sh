#!/usr/bin/env bash
# Parity dashboard: diff our engine's capability lists against the oracle's.
#
# The oracle side comes from scripts/oracle-caps.sh (queried once, cached in
# tmp/oracle-caps). The engine side is queried live through the rusty-sqlite
# CLI (SQL lists, dot-commands, output modes) or read from the C ABI crate
# source (c_api). Per area we report matches, missing names and extra names,
# and write the full gap lists to files so progress is easy to track.
#
# Areas:
#   compile_options  PRAGMA compile_options names
#   function_list    distinct SQL function names
#   module_list      virtual-table module names
#   pragma_list      pragma names
#   collation_list   collation names
#   dot_commands     CLI dot-commands named by the oracle's `.help`
#   output_modes     CLI output modes named by `.mode --list`
#   c_api            sqlite3.h functions implemented by crates/rusty-sqlite-ffi
#
# Weighting: every area carries the same weight (1/n), so the headline
# percentage is the mean of the per-area match rates. Small areas such as
# collations therefore count as much as the 200+ function names. Extras are
# reported but do not lower the score; the score is coverage of the oracle.
#
# Usage: scripts/parity.sh [options]
#   --caps DIR    oracle snapshot directory (default: tmp/oracle-caps)
#   --ours PATH   rusty-sqlite binary (default: $RUSTY_SQLITE_BIN or
#                 target/debug/rusty-sqlite)
#   --out DIR     where to write ours-/missing-/extra- lists (default: tmp/parity)
#   --ffi-src DIR C ABI source for the c_api area
#                 (default: crates/rusty-sqlite-ffi/src; skipped when absent)
#   --skip AREA   drop an area (repeatable or comma-separated)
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
FFI_SRC="crates/rusty-sqlite-ffi/src"
VERBOSE=0
STRICT=0
SKIP=()
PROBE_TIMEOUT="${PROBE_TIMEOUT:-5}"

usage() {
  awk 'NR > 1 { if ($0 !~ /^#/) exit; sub(/^# ?/, ""); print }' "$0"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --caps) CAPS="$2"; shift 2 ;;
    --ours) OURS="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --ffi-src) FFI_SRC="$2"; shift 2 ;;
    --skip)
      IFS=, read -r -a skipped <<<"$2"
      SKIP+=("${skipped[@]}")
      shift 2
      ;;
    -v | --verbose) VERBOSE=1; shift ;;
    --strict) STRICT=1; shift ;;
    -h | --help) usage; exit 0 ;;
    *)
      echo "error: unknown option '$1' (try --help)" >&2
      exit 2
      ;;
  esac
done

if [[ ! -d "$CAPS" || ! -f "$CAPS/compile_options.txt" ]]; then
  echo "oracle snapshot missing, creating $CAPS ..."
  bash scripts/oracle-caps.sh "$CAPS"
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

skipped() {
  local area
  for area in ${SKIP[@]+"${SKIP[@]}"}; do
    [[ "$area" == "$1" ]] && return 0
  done
  return 1
}

AREAS=()
for area in compile_options function_list module_list pragma_list collation_list \
  dot_commands output_modes; do
  skipped "$area" || AREAS+=("$area")
done
if [[ -f "$CAPS/c_api.txt" && -d "$FFI_SRC" ]] && ! skipped c_api; then
  AREAS+=(c_api)
fi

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

# Run a probe with a time limit when the platform has `timeout`.
with_timeout() {
  if command -v timeout >/dev/null 2>&1; then
    timeout "$PROBE_TIMEOUT" "$@"
  else
    "$@"
  fi
}

# Whether --ours behaves like a SQL shell at all (a silent binary such as
# /bin/true would otherwise make every probe look supported).
cli_responds() {
  with_timeout "$OURS" "$WORK/parity.db" ".version" >"$WORK/version.out" 2>&1 || true
  [[ -s "$WORK/version.out" ]]
}

# A dot-command is supported when the binary does not answer "unknown
# command". Other errors mean it was recognised but needs arguments.
probe_dot_commands() {
  local command
  : >"$WORK/ours-dot_commands.txt"
  cli_responds || return 0
  while IFS= read -r command; do
    printf '.%s\n.quit\n' "$command" |
      with_timeout "$OURS" "$WORK/parity.db" >"$WORK/probe.out" 2>&1 || true
    if ! grep -qi 'unknown command' "$WORK/probe.out"; then
      printf '%s\n' "$command" >>"$WORK/ours-dot_commands.txt"
    fi
  done <"$CAPS/dot_commands.txt"
  LC_ALL=C sort -u "$WORK/ours-dot_commands.txt" -o "$WORK/ours-dot_commands.txt"
}

# An output mode is supported when `.mode NAME` is not rejected.
probe_output_modes() {
  local mode
  : >"$WORK/ours-output_modes.txt"
  cli_responds || return 0
  while IFS= read -r mode; do
    printf '.mode %s\n.quit\n' "$mode" |
      with_timeout "$OURS" "$WORK/parity.db" >"$WORK/probe.out" 2>&1 || true
    if ! grep -qi 'unknown mode' "$WORK/probe.out"; then
      printf '%s\n' "$mode" >>"$WORK/ours-output_modes.txt"
    fi
  done <"$CAPS/output_modes.txt"
  LC_ALL=C sort -u "$WORK/ours-output_modes.txt" -o "$WORK/ours-output_modes.txt"
}

# The C ABI is measured from its source, independently of --ours.
exported_c_api() {
  {
    grep -rhoE 'fn[[:space:]]+sqlite3_[a-zA-Z0-9_]+' "$FFI_SRC" 2>/dev/null |
      sed -E 's/.*fn[[:space:]]+//'
    # Macro-generated exports such as mprintf_shim!(sqlite3_mprintf).
    grep -rhoE 'mprintf_shim!\([[:space:]]*sqlite3_[a-zA-Z0-9_]+' "$FFI_SRC" 2>/dev/null |
      sed -E 's/.*\([[:space:]]*//'
  } | LC_ALL=C sort -u
}

printf 'oracle: %s\n' "$(sed -n 's/^version=//p' "$CAPS/oracle.txt" 2>/dev/null || true)"
printf 'ours:   %s\n\n' "$OURS"
printf '%-16s %7s %7s %8s %6s %7s\n' area matched total missing extra pct
printf '%-16s %7s %7s %8s %6s %7s\n' ---------------- ------- ------- -------- ------ -------

total_matched=0
total_oracle=0
total_missing=0
total_extra=0
rate_sum=0
rate_count=0
dirty=0

for area in "${AREAS[@]}"; do
  oracle_file="$CAPS/$area.txt"
  [[ -f "$oracle_file" ]] || { echo "error: missing $oracle_file" >&2; exit 2; }
  LC_ALL=C sort -u "$oracle_file" -o "$oracle_file"

  case "$area" in
    dot_commands | output_modes)
      "probe_$area"
      cp "$WORK/ours-$area.txt" "$OUT/ours-$area.txt"
      ;;
    c_api)
      exported_c_api >"$OUT/ours-$area.txt" || true
      ;;
    *)
      sql="$(area_sql "$area")"
      "$OURS" "$WORK/parity.db" "$sql" >"$WORK/$area.raw" 2>"$WORK/$area.err" || true
      extract_names "$area" <"$WORK/$area.raw" >"$OUT/ours-$area.txt"
      ;;
  esac

  comm -12 "$oracle_file" "$OUT/ours-$area.txt" >"$WORK/$area.matched"
  comm -23 "$oracle_file" "$OUT/ours-$area.txt" >"$OUT/missing-$area.txt"
  comm -13 "$oracle_file" "$OUT/ours-$area.txt" >"$OUT/extra-$area.txt"

  matched=$(wc -l <"$WORK/$area.matched")
  total=$(wc -l <"$oracle_file")
  missing=$(wc -l <"$OUT/missing-$area.txt")
  extra=$(wc -l <"$OUT/extra-$area.txt")
  pct=$(awk -v m="$matched" -v t="$total" 'BEGIN { printf "%.1f%%", t ? 100 * m / t : 0 }')

  printf '%-16s %7s %7s %8s %6s %7s\n' "$area" "$matched" "$total" "$missing" "$extra" "$pct"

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
  rate_sum=$(awk -v s="$rate_sum" -v m="$matched" -v t="$total" 'BEGIN { print s + (t ? m / t : 0) }')
  rate_count=$((rate_count + 1))
  ((missing == 0 && extra == 0)) || dirty=1
done

printf '%-16s %7s %7s %8s %6s\n' TOTAL "$total_matched" "$total_oracle" "$total_missing" "$total_extra"
echo
weighted=$(awk -v s="$rate_sum" -v n="$rate_count" 'BEGIN { printf "%.1f%%", n ? 100 * s / n : 0 }')
echo "weighted parity: $weighted (mean of per-area match rates; each area weighs the same)"
# The behaviour matrix is prose, not a name list: report its status counts for
# context without folding them into the weighted score above.
if [[ -f COMPAT.md ]]; then
  awk -F'|' '
    /^\|/ {
      status = $3
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", status)
      if (status == "Status" || status == "Matched" || status ~ /^-[-:]*$/ || status ~ /^[0-9]/) next
      if (status ~ /^done/) done++
      else if (status ~ /^partial/) partial++
      else if (status != "") open++
    }
    END { printf "compat matrix (COMPAT.md): %d done, %d partial, %d open\n", done, partial, open }
  ' COMPAT.md
fi
echo "gap lists written to $OUT/ (missing-<area>.txt, extra-<area>.txt)"

if ((STRICT && dirty)); then
  echo "parity: FAIL (--strict)" >&2
  exit 1
fi
echo "parity: $total_matched/$total_oracle names matched across ${#AREAS[@]} areas"
