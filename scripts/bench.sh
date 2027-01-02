#!/usr/bin/env bash
# Benchmarks our engine against the reference SQLite CLI.
# Both run as separate processes, so startup cost is included for both.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

SQLITE="./no rust/sqlite3"
OURS="${BENCH_OURS:-./target/release/rusty-sqlite}"
DB=fixtures/bench.db
ROWS=100000
RUNS="${BENCH_RUNS:-5}"

if [[ ! "$RUNS" =~ ^[1-9][0-9]*$ ]]; then
  echo "BENCH_RUNS must be a positive integer" >&2
  exit 1
fi
if [[ -z "${EPOCHREALTIME-}" ]]; then
  echo "Benchmark timing requires Bash 5 or newer" >&2
  exit 1
fi

if [[ -z "${BENCH_OURS-}" ]]; then
  cargo build --release --quiet
fi

if [ ! -f "$DB" ]; then
  mkdir -p fixtures
  "$SQLITE" "$DB" <<SQL
CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < $ROWS)
INSERT INTO bench(value, text) SELECT i, 'row ' || i FROM n;
SQL
fi

print_median() {
  local engine=$1 label=$2
  shift 2
  local -a sorted
  mapfile -t sorted < <(printf '%s\n' "$@" | sort -n)
  local middle=$((${#sorted[@]} / 2)) median
  median=${sorted[$middle]}
  if ((${#sorted[@]} % 2 == 0)); then
    median=$(((sorted[middle - 1] + median) / 2))
  fi
  printf "%-7s %-44s %7d.%03d ms\n" "$engine" "$label" \
    "$((median / 1000))" "$((median % 1000))"
}

bench() {
  local label=$1 query=$2
  local start end i engine bin
  local -a sqlite_samples=() ours_samples=() order
  for ((i = 0; i < RUNS; i++)); do
    if ((i % 2 == 0)); then order=(sqlite ours); else order=(ours sqlite); fi
    for engine in "${order[@]}"; do
      if [ "$engine" = sqlite ]; then bin="$SQLITE"; else bin="$OURS"; fi
      start=${EPOCHREALTIME/./}
      "$bin" "$DB" "$query" > /dev/null
      end=${EPOCHREALTIME/./}
      if [ "$engine" = sqlite ]; then
        sqlite_samples+=("$((end - start))")
      else
        ours_samples+=("$((end - start))")
      fi
    done
  done
  print_median sqlite "$label" "${sqlite_samples[@]}"
  print_median ours "$label" "${ours_samples[@]}"
}

echo "Median of $RUNS run(s) per benchmark (process startup included)"

run_all() {
  bench "aggregate count/sum/avg" "SELECT count(*), sum(value), avg(value) FROM bench;"
  bench "full scan (text column)" "SELECT text FROM bench;"
  bench "filter (no index)" "SELECT count(*) FROM bench WHERE value BETWEEN 10000 AND 20000;"
  bench "primary key range" "SELECT count(*) FROM bench WHERE id BETWEEN 1000 AND 2000;"
  bench "group by value % 100" "SELECT value % 100 AS g, count(*) FROM bench GROUP BY g ORDER BY g;"
  bench "order by text limit 10" "SELECT text FROM bench ORDER BY text LIMIT 10;"
  bench "join on rowid" "SELECT count(*) FROM bench a JOIN bench b ON a.id = b.id WHERE a.id < 5000;"
  # Analytical shapes: these are where vectorized/columnar execution pays.
  bench "group by with 4 aggregates" "SELECT value % 100 AS g, count(*), sum(value), avg(value), max(text) FROM bench GROUP BY g ORDER BY g;"
  bench "join + group by" "SELECT b.value % 100 AS g, count(*) FROM bench a JOIN bench b ON a.id = b.id WHERE a.id < 20000 GROUP BY g ORDER BY g;"
  bench "wide filter + aggregate" "SELECT count(*), sum(value) FROM bench WHERE text LIKE 'row 1%' AND value > 500;"
  bench "order by with offset" "SELECT id FROM bench ORDER BY value DESC LIMIT 100 OFFSET 90000;"
}

run_all

# Storage: the same table built by each engine.
echo
echo "storage for $ROWS rows:"
printf "%-7s %-44s %7s pages\n" sqlite "(bench.db)" "$("$SQLITE" "$DB" 'PRAGMA page_count;' | tr -d '\r')"

# Opt-in write benchmarks (BENCH_WRITES=1): each run uses a fresh copy of $DB
# in an isolated temp dir, so fixtures/bench.db is never mutated.
bench_write() {
  local label=$1 name=$2 sql=$3
  local start end i engine bin sample_db
  local -a sqlite_samples=() ours_samples=() order
  for ((i = 0; i < RUNS; i++)); do
    if ((i % 2 == 0)); then order=(sqlite ours); else order=(ours sqlite); fi
    for engine in "${order[@]}"; do
      if [ "$engine" = sqlite ]; then bin="$SQLITE"; else bin="$OURS"; fi
      sample_db="$tmp/$engine-$name.$i.db"
      write_files+=("$sample_db" "$sample_db-journal" "$sample_db-wal" "$sample_db-shm")
      cp "$DB" "$sample_db"
      start=${EPOCHREALTIME/./}
      "$bin" "$sample_db" "$sql" > /dev/null
      end=${EPOCHREALTIME/./}
      if [ "$engine" = sqlite ]; then
        sqlite_samples+=("$((end - start))")
      else
        ours_samples+=("$((end - start))")
      fi
      rm -f -- "$sample_db" "$sample_db-journal" "$sample_db-wal" "$sample_db-shm"
    done
  done
  print_median sqlite "$label" "${sqlite_samples[@]}"
  print_median ours "$label" "${ours_samples[@]}"
}

run_writes() (
  local tmp
  tmp=$(mktemp -d)
  local -a write_files=()
  cleanup_writes() {
    if ((${#write_files[@]})); then
      rm -f -- "${write_files[@]}"
    fi
    rmdir -- "$tmp"
  }
  trap cleanup_writes EXIT
  local sql_insert="BEGIN; INSERT INTO bench(value,text) WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000) SELECT i+1000000, 'w'||i FROM n; COMMIT;"
  local sql_update="UPDATE bench SET value = value + 1 WHERE id BETWEEN 1 AND 10000;"
  local sql_wal="PRAGMA journal_mode=WAL; UPDATE bench SET value = value + 1 WHERE id BETWEEN 1 AND 10000;"
  local sql_delete="DELETE FROM bench WHERE id BETWEEN 1 AND 10000;"
  local sql_delete_wal="PRAGMA journal_mode=WAL; DELETE FROM bench WHERE id BETWEEN 1 AND 10000;"
  echo
  echo "write benchmarks (BENCH_WRITES=1):"
  bench_write "bulk insert 10k (txn)" insert "$sql_insert"
  bench_write "update 10k (rollback)" rollback "$sql_update"
  bench_write "update 10k (wal)" wal "$sql_wal"
  bench_write "delete 10k (rollback)" delete "$sql_delete"
  bench_write "delete 10k (wal)" delete-wal "$sql_delete_wal"
)

if [ "${BENCH_WRITES:-0}" = "1" ]; then
  run_writes
fi
