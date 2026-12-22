#!/usr/bin/env bash
# Creates fixtures/sample.db with the reference SQLite for manual testing.
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p fixtures
rm -f fixtures/sample.db
"./no rust/sqlite3" fixtures/sample.db <<'SQL'
CREATE TABLE apples(id INTEGER PRIMARY KEY, name TEXT, color TEXT);
INSERT INTO apples VALUES (1, 'Granny Smith', 'green'), (2, 'Fuji', 'red');
SQL
echo "wrote fixtures/sample.db"
