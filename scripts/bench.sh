#!/usr/bin/env bash
# Benchmarks our engine against the reference SQLite CLI.
# Both run as separate processes, so startup cost is included for both.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

SQLITE="./no rust/sqlite3"
OURS="./target/release/rusty-sqlite"
DB=fixtures/bench.db
ROWS=100000

cargo build --release --quiet

if [ ! -f "$DB" ]; then
  mkdir -p fixtures
  "$SQLITE" "$DB" <<SQL
CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < $ROWS)
INSERT INTO bench(value, text) SELECT i, 'row ' || i FROM n;
SQL
fi

now() { date +%s%N; }

bench() {
  local label=$1 engine=$2 query=$3
  local bin
  if [ "$engine" = sqlite ]; then bin="$SQLITE"; else bin="$OURS"; fi
  local start end
  start=$(now)
  "$bin" "$DB" "$query" > /dev/null
  end=$(now)
  printf "%-7s %-44s %7d ms\n" "$engine" "$label" $(((end - start) / 1000000))
}

run_all() {
  bench "aggregate count/sum/avg" "$1" "SELECT count(*), sum(value), avg(value) FROM bench;"
  bench "full scan (text column)" "$1" "SELECT text FROM bench;"
  bench "filter (no index)" "$1" "SELECT count(*) FROM bench WHERE value BETWEEN 10000 AND 20000;"
  bench "primary key range" "$1" "SELECT count(*) FROM bench WHERE id BETWEEN 1000 AND 2000;"
  bench "group by value % 100" "$1" "SELECT value % 100 AS g, count(*) FROM bench GROUP BY g ORDER BY g;"
  bench "order by text limit 10" "$1" "SELECT text FROM bench ORDER BY text LIMIT 10;"
  bench "join on rowid" "$1" "SELECT count(*) FROM bench a JOIN bench b ON a.id = b.id WHERE a.id < 5000;"
  # Analytical shapes: these are where vectorized/columnar execution pays.
  bench "group by with 4 aggregates" "$1" "SELECT value % 100 AS g, count(*), sum(value), avg(value), max(text) FROM bench GROUP BY g ORDER BY g;"
  bench "join + group by" "$1" "SELECT b.value % 100 AS g, count(*) FROM bench a JOIN bench b ON a.id = b.id WHERE a.id < 20000 GROUP BY g ORDER BY g;"
  bench "wide filter + aggregate" "$1" "SELECT count(*), sum(value) FROM bench WHERE text LIKE 'row 1%' AND value > 500;"
  bench "order by with offset" "$1" "SELECT id FROM bench ORDER BY value DESC LIMIT 100 OFFSET 90000;"
}

run_all sqlite
run_all ours

# Storage: the same table built by each engine.
echo
echo "storage for $ROWS rows:"
printf "%-7s %-44s %7s pages\n" sqlite "(bench.db)" "$("$SQLITE" "$DB" 'PRAGMA page_count;' | tr -d '\r')"

# Opt-in write benchmarks (BENCH_WRITES=1): each run uses a fresh copy of $DB
# in an isolated temp dir, so fixtures/bench.db is never mutated.
bench_write() {
  local label=$1 engine=$2 target_db=$3 sql=$4
  local bin
  if [ "$engine" = sqlite ]; then bin="$SQLITE"; else bin="$OURS"; fi
  local start end
  start=$(now)
  "$bin" "$target_db" "$sql" > /dev/null
  end=$(now)
  printf "%-7s %-44s %7d ms\n" "$engine" "$label" $(((end - start) / 1000000))
}

run_writes() {
  local tmp
  tmp=$(mktemp -d)
  trap "rm -rf -- \"$tmp\"" EXIT
  local sql_insert="BEGIN; INSERT INTO bench(value,text) WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000) SELECT i+1000000, 'w'||i FROM n; COMMIT;"
  local sql_update="UPDATE bench SET value = value + 1 WHERE id BETWEEN 1 AND 10000;"
  local sql_wal="PRAGMA journal_mode=WAL; UPDATE bench SET value = value + 1 WHERE id BETWEEN 1 AND 10000;"
  echo
  echo "write benchmarks (BENCH_WRITES=1):"
  local engine insert_db rollback_db wal_db
  for engine in sqlite ours; do
    insert_db="$tmp/$engine-insert.db"
    rollback_db="$tmp/$engine-rollback.db"
    wal_db="$tmp/$engine-wal.db"
    cp "$DB" "$insert_db"
    bench_write "bulk insert 10k (txn)" "$engine" "$insert_db" "$sql_insert"
    cp "$DB" "$rollback_db"
    bench_write "update 10k (rollback)" "$engine" "$rollback_db" "$sql_update"
    cp "$DB" "$wal_db"
    bench_write "update 10k (wal)" "$engine" "$wal_db" "$sql_wal"
  done
}

if [ "${BENCH_WRITES:-0}" = "1" ]; then
  run_writes
fi
