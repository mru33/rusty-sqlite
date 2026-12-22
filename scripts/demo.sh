#!/usr/bin/env bash
# Runs a few queries through the CLI against the sample fixture.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
bash scripts/make-fixture.sh
cargo run --quiet -- fixtures/sample.db "SELECT * FROM apples WHERE color = 'red'"
echo ---
cargo run --quiet -- fixtures/sample.db "INSERT INTO apples(name, color) VALUES ('Gala', 'red')"
cargo run --quiet -- fixtures/sample.db "SELECT * FROM apples ORDER BY id"
echo ---
cargo run --quiet -- fixtures/sample.db "SELECT name, id * 10 AS score FROM apples ORDER BY name DESC"
echo ---
rm -f fixtures/created.db
"./no rust/sqlite3" fixtures/created.db "PRAGMA user_version = 1;"
cargo run --quiet -- fixtures/created.db "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT)"
cargo run --quiet -- fixtures/created.db "INSERT INTO people(name) VALUES ('Ada'), ('Grace')"
cargo run --quiet -- fixtures/created.db "SELECT * FROM people ORDER BY id"
