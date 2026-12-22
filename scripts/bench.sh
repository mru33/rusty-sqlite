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
}

run_all sqlite
run_all ours
