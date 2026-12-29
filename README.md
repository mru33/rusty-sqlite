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
process is not. See [Behavioral parity](#behavioral-parity) below for the current parity picture and gap notes.

## Parity status

`scripts/parity.sh` measures **name-surface parity** against the reference
`./no rust/sqlite3` (SQLite 3.55.0): it compares compile options, SQL function
names, module names, pragma names, collations, dot-commands, output modes, and
exported C API symbols (mean of per-area match rates).

Current measured result: **98.7% weighted (769/775 names matched, 6 missing, 2 extra)**.

| Area | Matched | Total | % |
|---|---:|---:|---:|
| compile_options | 53 | 59 | 89.8% |
| function_list | 227 | 227 | 100.0% |
| module_list | 18 | 18 | 100.0% |
| pragma_list | 66 | 66 | 100.0% |
| collation_list | 5 | 5 | 100.0% |
| dot_commands | 67 | 67 | 100.0% |
| output_modes | 25 | 25 | 100.0% |
| c_api | 308 | 308 | 100.0% |

### Why not 100%

The remaining 6 missing names are compile-option names.

The 6 compile-option gaps are intentionally not reported because they are not
truthful for this engine/build:

| Option | Verdict | Evidence / reason |
|---|---|---|
| `COMPILER=gcc-13.3.0` | Absent | This build is compiled by Rust (`rustc`), not gcc; `build.rs` reports `COMPILER=rustc-<version>`. |
| `ENABLE_CARRAY` | Absent | No carray virtual table or pointer value: the engine `Value` has no pointer type, `sqlite3_bind_pointer` binds `Value::Null`, `sqlite3_carray_bind`/`_v2` return `SQLITE_ERROR`, and the vtab registry is a static Rust list. |
| `ENABLE_EXPLAIN_COMMENTS` | Absent | No VDBE with per-opcode comments; plain `EXPLAIN` returns `Unsupported("EXPLAIN")` and `bytecode()` is a pseudo-plan. |
| `MALLOC_SOFT_LIMIT=1024` | Absent | No SQLite-style hash-table/allocator soft limit; the FFI heap-limit values are advisory atomics only. |
| `MAX_VDBE_OP=250000000` | Absent | No VDBE op array to count; only the `.limit` display slot exists. |
| `MUTEX_PTHREADS` | Absent | Synchronization uses Rust/std primitives (`std::sync::Mutex`/`Condvar`), not pthread mutexes. |

`STRICT_SUBTYPE` is now implemented and reported by `PRAGMA compile_options`:
calling `sqlite3_result_subtype()` from a function not registered with
`SQLITE_RESULT_SUBTYPE` raises an error.

There are also 2 non-scoring extras: `COMPILER=rustc-...` (truthful compiler
identity) and `toy` (an extra module name).

### What this means

- **High compatibility, not a proof of exact equivalence.** The parity score is a
  name-surface dashboard, not a formal proof that every SQLite behavior matches.
- **C API name parity is complete (308/308), but not every C API entry point has
  full SQLite behavior.** Some recently added symbols are compatibility stubs
  that return documented errors for unsupported subsystems (e.g. loadable
  extensions/VFS registration/snapshot/rtree geometry callback surfaces).
- **SQL behavior is validated by differential tests where covered.** The project
  uses the reference SQLite build as oracle; features are accepted when
  differential tests pass. Some behavioral differences may still exist outside
  covered cases.
- **Known limitation examples:** WAL byte-range locking interoperable with a
  live `sqlite3` process is not implemented; some C ABI surfaces are partial by
  design (see the C ABI crate below).

So: rusty-sqlite is intended to be functionally close to SQLite on supported
surfaces, but it should **not** be assumed to behave exactly like SQLite in
every edge case until parity/gate coverage proves it.

### Behavioral parity

Name-surface parity is only the API ceiling; behavioral parity is validated separately by differential tests against `./no rust/sqlite3` (SQLite 3.55.0).

- **There is no proven 100% behavioral parity percentage yet.** An engineering estimate (not a gate result) is ~90-95% for covered common SQL semantics and ~80-90% when including the long tail of edge cases, C ABI semantics and storage interop.
- **`scripts/gate.sh` is a local quality gate** (fmt, clippy, tests, optional SLT corpus), not a 100% name-surface parity check. Six SQLite compile options remain intentionally absent because their real subsystems do not exist; `scripts/parity.sh` reports the current truthful surface (98.7%).
- **Coverage exists for every area:** >2,000 integration tests plus 400+ unit tests, differential fuzzing, oracle-backed write tests, and the SQLLogicTest harness.
- **Known remaining gaps:**
  - `CAST(blob AS TEXT)` and `BLOB || TEXT` cannot represent invalid UTF-8 text losslessly because `Value::Text` is a Rust `String` (tracked by one ignored differential test).
  - Live-process WAL byte-range lock interoperability with a `sqlite3` process is not implemented. Foreign `-shm` files are left untouched and opened read-only; see Locking and WAL interop below.
  - Some C ABI symbols are compatibility stubs or partial surfaces (e.g. VFS registration, loadable extensions, snapshot hooks, rtree geometry callbacks, nonzero subtype propagation).
  - Long-tail SQLite edge cases may still differ; differential tests are the acceptance mechanism.
- **SQLLogicTest corpus:** the official corpus is optional (`scripts/fetch-slt.sh`; run with `SLT_CORPUS=1`). See Testing below.

## Build and test

Requires Rust 1.89 or newer (edition 2024).

```sh
cargo build --release
cargo test
```

Differential and oracle-backed tests use `no rust/sqlite3` and skip cleanly when it is absent. There is no CI workflow by project rule; the same checks run locally with `cargo test` or the compose wrappers below.

```sh
CARGO_BUILD_JOBS=2 bash scripts/check-no-deps.sh   # enforce zero dependencies
CARGO_BUILD_JOBS=2 bash scripts/parity.sh          # name-surface parity report
CARGO_BUILD_JOBS=2 bash scripts/bench.sh           # performance benchmark
```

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

## C ABI crate

`crates/rusty-sqlite-ffi` exposes the engine as a SQLite-compatible C ABI (rlib, cdylib, staticlib; header: `crates/rusty-sqlite-ffi/include/rusty_sqlite3.h`). It is the only crate in the repository allowed to use `unsafe`; the engine crate sets `unsafe_code = "forbid"`.

It exports all **308/308** `sqlite3_*` function names from SQLite 3.55.0's `sqlite3.h`, covering connections, prepare/step, bindings, values/results, backup, blob I/O, serialization, db_config/limits, interrupt/hooks, mutexes, printf helpers and UTF-16 accessors.

Known C ABI limits:
- Column metadata is available after the first `sqlite3_step`; declared types and per-column origin are not tracked.
- Dynamic user-defined aggregates/window functions are registered but not driven by the executor; built-in aggregates are used.
- Pointer values do not cross into the engine (`sqlite3_bind_pointer` stores a side-channel, `sqlite3_value_pointer` returns NULL).
- There is no VFS registration surface; some exported symbols are documented compatibility stubs.
- The heap-limit APIs are advisory atomics only (no SQLite memsys).
- Session/backup/blob features cover documented subsets; see source doc comments in the crate.

## Performance (baseline)

Measured 2026-12-29 with `CARGO_BUILD_JOBS=2 bash scripts/bench.sh` (release build, 100k rows, same process-per-query model as oracle; both on same machine, load average 1.89). Storage measured by building the same 100k-row table in each engine.

| Benchmark (100k rows) | sqlite3 3.55.0 | rusty-sqlite (release) |
|---|---:|---:|
| aggregate count/sum/avg | 16 ms | **11 ms** |
| full scan (text column) | 22 ms | **15 ms** |
| filter (no index) | 12 ms | **11 ms** |
| primary key range | 6 ms | 7 ms |
| group by value % 100 | 29 ms | **12 ms** |
| order by text limit 10 | 13 ms | **11 ms** |
| join on rowid | 8 ms | **7 ms** |
| group by with 4 aggregates | 45 ms | **18 ms** |
| join + group by | 9 ms | **8 ms** |
| wide filter + aggregate | 12 ms | 13 ms |
| order by with offset | 42 ms | **21 ms** |
| **Total** | **214 ms** | **134 ms** |

9 of 11 benchmarks are faster than sqlite3; primary key range (7 ms vs 6 ms) and wide filter + aggregate (13 ms vs 12 ms) remain slightly behind in this run.

Performance work, grouped by area:

- **Query execution:** ORDER BY with LIMIT keeps only the best rows instead of sorting everything; ORDER BY keys are compared directly from stored values; GROUP BY uses direct hash keys and dense buckets for `value % n`; vectorized aggregates compile keys and aggregate arguments; rowid joins feed matches into the vector aggregate; keyless aggregates (`count`, `sum`, `avg`, `total`) fold directly from the raw scan without building intermediate rows.
- **Scanning and filtering:** table scans stream rows and decode only referenced columns; vector scans build output columns directly; exact raw-record prefilters skip non-matching rows and filter-only columns before decoding; non-indexed equality joins use a hash join; expression and LIKE evaluation use allocation-light fast paths.
- **Storage and I/O:** shared b-tree page reads, validation caching and cached table-cell metadata; borrowed record payloads and single-target decoding; adaptive pager read-ahead and WAL page caching; WAL-index header caching and faster recovery; direct file reads for overflow pages (`DIRECT_OVERFLOW_READ`).
- **Output and CLI:** vector list-mode output streams rows to the CLI; output is written into reusable buffers; the single-statement CLI path reuses its parsed statement; duplicated CLI column validation was removed.
- **Correctness and parity:** join-condition columns stay in projected scans; projected record decoding avoids unnecessary copies; REAL formatting matches SQLite; and a batch of engine-gap fixes covering ANALYZE on UTF-16 databases, aggregate `ALL`, JSONB/JSON paths, correlated table-valued functions, three-table rowid joins, CLI partial output on errors, CHECK error text, quoted virtual-table renames, FTS5 auxiliary functions, and non-hot journals.



WAL-specific measurements (debug test profile, synthetic 67.5 MB WAL with 16,384 frames / 1,024 pages, not part of the CLI table above): `Wal::read` median **1.892 s → 0.358 s**; `WalIndex::recovered` median **4.727 ms → 2.767 ms**; 200,000 `WalIndex::lookup` calls **3.1049 s → 0.6235 s**.

| Storage (100k-row bench table) | pages | page_size | file size |
|---|---:|---:|---:|
| sqlite3 3.55.0 | 530 | 4096 | 2,170,880 B |
| rusty-sqlite | 530 | 4096 | 2,170,880 B |

Notes:
- This is a **baseline snapshot**, not a claim of parity/performance. Re-run and update after meaningful changes.
- DB size must remain **SQLite file-format compatible** (same page/record format). Size improvements are only valid when they remove real over-allocation without breaking compatibility.
- Performance work must be behavior-neutral (differential tests/oracle still pass).

```sh
CARGO_BUILD_JOBS=2 bash scripts/bench.sh
```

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
## Architecture

### Layering

```
src/main.rs            CLI: argument handling, REPL, dot-commands, output modes
src/exec/              query executor
  executor.rs           core types and module wiring
  dispatch.rs           execute/execute_all entry points, statement framing
  query/                 SELECT: from, join, group, window, order, compound,
                          limits, subquery, names, collation, expr
  dml/                    INSERT/UPDATE/DELETE, conflict/UPSERT, FK actions
  ddl/                    CREATE/DROP table, index, view, trigger; ALTER
  eval.rs                 expression evaluation (SubqueryHooks, RowContext)
  eval/functions/       scalar functions: string, math, json, geopoly, rtree, date, misc
  vtab/                   virtual tables: json_each/json_tree, generate_series,
                          dbstat, tables_used, rtree/rtree_i32, geopoly
  vector/                 batch operators: scan, filter, project, aggregate
  batch.rs                Batch: columnar rows + selection vector
  accumulator.rs        incremental aggregate state
  trigger.rs params.rs pragma.rs vacuum.rs alter.rs sequence.rs datetime.rs values.rs
src/sql/               SQL front end
  lexer.rs               tokenize() -> tokens with byte offsets
  parser.rs              statement/table/index/view/trigger parsers
  ast.rs                  Statement, Query, Select, Expr, TableDef, ...
src/storage/           file format
  pager/                  Pager core + header, cache, journal, wal_index,
                          locks, attach, vacuum, memory, ptrmap
  vfs/                    whole-file locking and std file backend
  wal.rs                  write-ahead log reader/appender
  btree.rs btree_write.rs  b-tree read cursors and mutation
  record.rs varint.rs keyinfo.rs  record encoding, varints, key comparison
  table.rs schema.rs free.rs  table scans, sqlite_schema, page freeing
```

Dependency direction: `main -> exec -> sql/storage`, `exec -> storage`, and `storage` depends only on `error` and std. `crates/rusty-sqlite-ffi` sits above the engine and is the only crate allowed to use `unsafe`.

### File format and storage

- **Pages/header:** fixed-size pages 512..65536 (power of two); page 1 starts with SQLite's 100-byte header (`pager::Header::parse`). UTF-8 and UTF-16LE/BE databases are decoded on read and encoded on write; values stay UTF-8 in memory.
- **Pager:** owns the file, header, page cache, dirty set, optional rollback journal and optional WAL. Cache entries are `Rc<Vec<u8>>` with clock eviction; dirty pages are never evicted. Writes are journaled, staged and reach the file on commit. Hot rollback journals are recovered on open.
- **WAL:** `Wal::read` snapshots committed frames (checksum chain, salts, database-size field); `Wal::append` writes frames and auto-checkpoints. The WAL-index (`-shm`) is coordinated between rusty-sqlite processes with whole-file locks and an ownership marker. A foreign/non-owned valid `-shm` is left untouched: opens fall back to read-only, and writes/checkpoints are refused.
- **B-tree:** `Cursor`/`TableCursor`/`IndexCursor` read table and index pages, assembling local and overflow payloads with cycle detection and borrowing cached page slices for local cells. `BtreeWriter` performs inserts/deletes, splits and merges.
- **Records/schema:** `Value` is NULL/INTEGER/REAL/TEXT/BLOB; `record.rs` implements SQLite serial-type encoding, affinities, collations, projected decoding and raw-field access. `schema.rs` reads `sqlite_schema` through a cookie-keyed cache.
- **Transactions:** statement isolation uses implicit transactions or the hidden `__rusty_statement__` savepoint; explicit `BEGIN`/`COMMIT`/`ROLLBACK` and savepoints snapshot the cache, dirty set, header and pending FK checks.
- **Attach/TEMP/memory:** up to 10 attached databases with multi-database transactions; a TEMP schema that shadows main/attached; `Pager::open_memory` databases with no file, journal or WAL.

### SQL pipeline

1. **Lex and parse:** `lexer::tokenize` produces tokens with byte offsets; `parser::parse_statement(s)` builds the AST.
2. **Bind parameters:** `params::Params` and `bind_parameters` substitute literals for `?`, `?NNN`, `:name`, `@name`, `$name`.
3. **Statement framing:** transaction control runs directly; other statements get an implicit transaction or the hidden statement savepoint.
4. **Normalize:** expand views, resolve CTEs, and resolve select-list aliases for GROUP BY/HAVING/ORDER BY.
5. **Subqueries:** `eval::SubqueryHooks` plus `RowContext` outer scopes; uncorrelated subqueries are memoized in `SUBQUERY_CACHE`.
6. **Plan:** `rowid_bounds` pushes rowid ranges into `TableCursor::seek`; `best_index_range`, `equality_probe`, `order_index` and join probe planning choose access paths (using `ANALYZE` statistics when present); `EXPLAIN QUERY PLAN` reports the same choices.
7. **Execute (scalar):** load/filter/join/group/window/sort/limit, including compound selects.
8. **Vectorized fast path:** `try_vector_select` accepts safe single-table plans and builds `TableScan -> optional exact/conservative prefilter and Filter -> Project or HashAggregate` pipelines (`src/exec/vector/`). `RUSTY_VECTOR=off` disables it; both paths must produce identical results. Fused rowid-join aggregate and streaming list output use strict guards with scalar fallback.
9. **Writes:** DML paths apply affinity, generated columns, STRICT checks, constraints, indexes, b-tree maintenance, conflict/UPSERT/RETURNING, triggers and foreign keys. DDL handles CREATE/DROP/ALTER, schemas, indexes, views, triggers and virtual-table shadows.

### Invariants

- **SQLite file compatibility:** files we write must pass the reference `PRAGMA integrity_check` and remain readable by `sqlite3`.
- **Oracle-validated behavior:** the reference `sqlite3` in `no rust/` is the judge; differential tests skip cleanly if it is missing.
- **No dependencies, no engine `unsafe`:** enforced by `Cargo.toml` lints and `scripts/check-no-deps.sh`; the FFI crate is the only `unsafe` boundary.
- **Robustness:** arbitrary input must return an error, never panic or corrupt a file.

### Locking and WAL interoperability

Rust std exposes whole-file advisory locks (`File::lock`/`lock_shared`), not SQLite's fcntl byte-range locks.
Rusty-sqlite coordinates its own processes with whole-file locks on the database, WAL and `-shm` files.
Mixing with a live `sqlite3` process is therefore still not supported for writes/checkpoints.
A valid foreign `-shm` is never claimed or modified: read access is allowed (in-memory WAL index rebuild), writes/checkpoints are refused.
Full live-interop would need an audited unsafe VFS implementing SQLite's byte-range and shared-memory locking protocol.

### Extending and testing

- **New statement:** add an `ast::Statement` variant, parse it in `parser::parse_statement`, dispatch in `executor::execute_statement`, and update `may_write`/`is_transaction_control` (+ `params::bind_statement` if parameterized).
- **New scalar function:** add to `eval::scalar_function` and `executor::is_scalar_function`.
- **New aggregate:** update `eval::is_aggregate`, `parser::is_aggregate_function`, `accumulator::Accumulator`, and route through `executor::aggregate`/`aggregate_values`; vector paths reuse canonical aggregate state.
- **New window function:** add a `WindowKind`, register in `WINDOW_ONLY_FUNCTIONS`, validate in `window_kind`, compute in `WindowRun::compute_partition`.

Tests:
- **Unit tests:** `#[cfg(test)]` modules in storage, SQL and exec files.
- **Differential/oracle tests:** `tests/sql_differential.rs`, `tests/reference_db.rs`, `tests/differential_fuzz.rs`, `tests/write_path.rs`.
- **Topic suites:** `tests/*.rs` (joins, window, triggers, foreign keys, WITHOUT ROWID, STRICT, generated columns, ALTER, vacuum, WAL/journal, pragmas, encoding, CLI, planner, vector, aggregate, JSON, rtree, geopoly, etc.).
- **Fuzz:** `tests/fuzz.rs` (seeded random SQL + parser token soup, checking no panics, integrity, in-memory model); `FUZZ_SEED`/`FUZZ_ROUNDS` control scope.
- **SQLLogicTest:** bundled `tests/slt/*.test` run with `cargo test --test sqllogictest`; the official corpus (`scripts/fetch-slt.sh`, `tests/slt/corpus/`) is run with `SLT_CORPUS=1` (lenient) or `SLT_CORPUS_STRICT=1` (strict). `SLT_CORPUS_FILTER=<path>` restricts files; `SLT_CORPUS_DONE=<file>` resumes a long run. The harness renders `I` integer conversion, `R` three-decimal real, `T` text, and `NULL`, and supports `rowsort`, `valuesort`, `nosort`, labels, `hash-threshold` and MD5 lines.
- **C ABI tests:** Rust ABI suites under `crates/rusty-sqlite-ffi/tests/` plus `tests/smoke.c`; run with `cargo test --manifest-path crates/rusty-sqlite-ffi/Cargo.toml`.

