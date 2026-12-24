# rusty-sqlite

A SQLite-compatible embedded database engine in Rust: it reads and writes
ordinary SQLite database files, covers a large subset of SQLite's dialect, and
ships as a library plus a small `rusty-sqlite` CLI. SQLite is the executable
specification: a feature is accepted only when a differential test passes.

## Guarantees

- **Zero third-party dependencies.** Standard library only; `scripts/check-no-deps.sh` enforces it.
- **No `unsafe` in the engine.** `Cargo.toml` sets `unsafe_code = "forbid"`; only the C ABI crate under `crates/rusty-sqlite-ffi` allows it.
- **SQLite file-format compatibility.** Databases we create, read and modify
  use SQLite's page layout, header and record encoding, and files we write pass
  the reference `PRAGMA integrity_check`.

## Features

- **SQL:** `SELECT` with joins (comma, `INNER`, `LEFT`, `RIGHT`, `FULL`,
  `CROSS`, `NATURAL`, `USING`), `WHERE`, `GROUP BY`/`HAVING`, aggregates
  (including `DISTINCT`), `DISTINCT`, `ORDER BY`, `LIMIT`/`OFFSET`, compound
  selects, derived tables, `CASE`, `CAST`, type affinity, `LIKE ... ESCAPE`
  and common scalar functions; correlated and uncorrelated subqueries in `SELECT`.
- **DDL/DML:** `CREATE`/`DROP` tables, indexes and views; `INSERT`, `UPDATE`,
  `DELETE`; `UPSERT`, `RETURNING` and `OR IGNORE/REPLACE/FAIL/ABORT/ROLLBACK`
  on rowid tables; `WITHOUT ROWID` tables.
- **Transactions:** `BEGIN`/`COMMIT`/`ROLLBACK`, `SAVEPOINT`/`RELEASE`/`ROLLBACK TO`.
- **Triggers and views:** row triggers with `WHEN`, `UPDATE OF`, `RAISE`,
  `INSTEAD OF` and `recursive_triggers`; `CREATE`/`DROP VIEW`.
- **CTEs and windows:** `WITH`; window functions with frames, `FILTER` and named windows.
- **Foreign keys:** stored and enforced when enabled, with actions, deferred
  checks and `foreign_key_check`/`foreign_key_list`.
- **STRICT and GENERATED:** type-checked `STRICT` tables; virtual and stored generated columns.
- **VACUUM and ALTER:** `VACUUM` (including `VACUUM INTO` and page-size
  changes); `ALTER TABLE RENAME TO`/`COLUMN` and `ADD`/`DROP COLUMN`, including
  WITHOUT ROWID and STRICT tables.
- **Parameters and pragmas:** `?`, `?NNN`, `:name`, `@name`, `$name` via the
  library API; every pragma name the reference shell lists is recognised, for
  introspection, header settings, integrity checks and `foreign_keys`.
- **Schemas:** writable `ATTACH`/`DETACH` with multi-database transactions and
  savepoints, a real `TEMP` database whose objects shadow main and attached
  ones, and schema-qualified names.
- **Virtual tables:** the framework plus the built-in `dbstat`, `sqlite_dbpage`,
  `generate_series`, `tables_used`, `json_each`/`json_tree`, `sqlite_stmt`,
  `bytecode`, FTS3/FTS4/FTS5, `rtree`/`rtree_i32`/`geopoly` and `zipfile`
  modules.
- **Encodings:** UTF-8 and UTF-16LE/BE databases are read and written.
- **Planner:** `ANALYZE` statistics, index range and covering scans, ordered
  results, join probes and `EXPLAIN QUERY PLAN`.
- **Storage and CLI:** rollback journal with hot-journal recovery, write-ahead
  log, freelist reuse, new database files and in-memory databases
  (`Pager::open_memory`); a REPL with dot-commands, output modes and
  multi-statement SQL arguments.

The FTS, R-Tree/Geopoly, `sqlite_stmt`/`bytecode` and `zipfile` extension
modules are implemented; byte-range locking interoperable with a live `sqlite3`
process is not. [COMPAT.md](COMPAT.md) has the exact matrix, the parity
dashboard and known gaps.

## Build and test

Requires Rust 1.89 or newer (edition 2024).

```sh
cargo build
cargo test
```

Differential and oracle-backed tests use `no rust/sqlite3` and skip cleanly when it is absent.

There is no CI workflow by project rule; the same checks run locally with
`cargo test` or through the compose wrappers below.

## Usage

```sh
rusty-sqlite app.db                       # REPL (or piped input)
rusty-sqlite app.db "SELECT 1 + 1;"       # one or more statements
rusty-sqlite app.db ".schema" ".dump"     # dot-commands share one session
```

The REPL accepts SQL and dot-commands such as `.tables`, `.schema [name]`,
`.indexes [pattern]`, `.mode MODE`, `.headers on|off`, `.explain on|off|auto`,
`.read FILE`, `.dump [table]`, `.databases`, `.backup`, `.restore`, `.import`,
`.shell`, `.timer`, `.help`, `.quit`. Output modes are `list`, `csv`, `column`,
`tabs`, `quote`, `ascii`, `box`, `html`, `insert`, `json`, `line`, `markdown`,
`table` and `tcl`. The database file is created when missing. `:memory:`
opens an in-memory database in both the CLI and the library
(`Pager::open_memory`).

## Library

```rust
use rusty_sqlite::{exec::executor, storage::pager::Pager};

let mut pager = Pager::open_or_create("app.db")?;
executor::execute(&mut pager, "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)")?;
executor::execute(&mut pager, "INSERT INTO t(name) VALUES ('Ada'), ('Grace')")?;

let result = executor::execute(&mut pager, "SELECT id, name FROM t ORDER BY id")?;
println!("{:?}", result.columns);
for row in &result.rows {
    println!("{row:?}");
}
```

Each statement outside an explicit transaction commits on success; `execute_with_params` binds a `Params` value and `execute_all` runs a script.

`Pager::open_memory()` opens a private in-memory database with no file,
journal or WAL; `Pager::open_memory_with(page_size, reserved_space)` chooses
the page size and reserved space. The CLI uses it for `:memory:`.

## Docker compose experiments

`docker-compose.yml` defines a reproducible dev image (`docker/Dockerfile`) with the toolchain and the SQLite oracle. Two wrappers run inside it:

```sh
scripts/compose-test.sh             # cargo fmt --check, clippy -D warnings, cargo test
scripts/compose-test.sh --test joins # extra args go to cargo test
scripts/compose-bench.sh            # scripts/bench.sh against the reference sqlite3
```

Both match the container user to the host (`HOST_UID`/`HOST_GID`) so bind-mounted files stay writable.

## Repository map

```
src/storage/   pager/ (cache, journal, WAL index, locks, attach, vacuum,
               in-memory, ptrmap), vfs/, b-tree read/write, records, varints,
               key info, schema, table scans
src/sql/       lexer, parser, AST
src/exec/      executor core and dispatch; query/, dml/ and ddl/ modules;
               eval/ functions, pragmas, triggers, parameters, VACUUM, ALTER,
               sequences, datetime, batch/vector operators
src/main.rs    CLI: REPL, dot-commands, output modes
crates/rusty-sqlite-ffi/  SQLite-compatible C ABI (the only crate allowed
               unsafe), with the C header in include/
tests/         integration, differential, fuzz and sqllogictest suites
               (tests/slt/*.test); fixtures/ holds sample databases
examples/      small library examples (query, params, transactions)
scripts/       setup, oracle fetch, fixtures, bench, demos, compose wrappers
docker/        Dockerfile for the compose image
no rust/       reference SQLite (oracle): sqlite3, sqldiff, sqlite3_rsync
```

`no rust/` is the pinned reference SQLite (the compatibility and benchmark judge), never linked into the build; `scripts/fetch-sqlite.sh` fetches it.

## Documentation

- [COMPAT.md](COMPAT.md): feature matrix, test coverage, known gaps.
- [ROADMAP.md](ROADMAP.md): remaining work.
- [PERFORMANCE.md](PERFORMANCE.md): benchmark results and planned speed/storage work.
- [ARCHITECTURE.md](ARCHITECTURE.md): module layering, file format, SQL pipeline.
