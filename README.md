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
process is not. [COMPAT.md](COMPAT.md) has the exact matrix and the
behaviour-oriented status notes.

## Parity status

`scripts/parity.sh` measures **name-surface parity** against the reference
`./no rust/sqlite3` (SQLite 3.55.0): it compares compile options, SQL function
names, module names, pragma names, collations, dot-commands, output modes, and
exported C API symbols (mean of per-area match rates).

Current measured result: **98.6% weighted (767/775 names matched, 8 missing, 2 extra)**.

| Area | Matched | Total | % |
|---|---:|---:|---:|
| compile_options | 53 | 59 | 89.8% |
| function_list | 227 | 227 | 100.0% |
| module_list | 18 | 18 | 100.0% |
| pragma_list | 66 | 66 | 100.0% |
| collation_list | 5 | 5 | 100.0% |
| dot_commands | 67 | 67 | 100.0% |
| output_modes | 25 | 25 | 100.0% |
| c_api | 306 | 308 | 99.4% |

### Why not 100%

The remaining 8 missing names are 6 compile-option names plus 2 C API symbol
names.

The 6 compile-option gaps are intentionally not reported because they are not
truthful for this engine/build. `DIRECT_OVERFLOW_READ` is now implemented and
reported:

| Option | Verdict | Evidence / reason |
|---|---|---|
| `COMPILER=gcc-13.3.0` | Absent | This build is compiled by Rust (`rustc`), not gcc; `build.rs` reports `COMPILER=rustc-<version>`. |
| `DIRECT_OVERFLOW_READ` | Reported (implemented) | `Pager::read_page_prefix_direct` in `src/storage/pager/mod.rs` reads overflow pages directly from the database file, bypassing the page cache when file-backed, clean, uncached and not in the WAL; `assemble_overflow` in `src/storage/btree.rs` uses it. |
| `ENABLE_CARRAY` | Absent | No carray virtual table or pointer value: the engine `Value` has no pointer type, `sqlite3_bind_pointer` binds `Value::Null`, `sqlite3_carray_bind`/`_v2` return `SQLITE_ERROR`, and the vtab registry is a static Rust list. |
| `ENABLE_EXPLAIN_COMMENTS` | Absent | No VDBE with per-opcode comments; plain `EXPLAIN` returns `Unsupported("EXPLAIN")` and `bytecode()` is a pseudo-plan. |
| `MALLOC_SOFT_LIMIT=1024` | Absent | No SQLite-style hash-table/allocator soft limit; the FFI heap-limit values are advisory atomics only. |
| `MAX_VDBE_OP=250000000` | Absent | No VDBE op array to count; only the `.limit` display slot exists. |
| `MUTEX_PTHREADS` | Absent | Synchronization uses Rust/std primitives (`std::sync::Mutex`/`Condvar`), not pthread mutexes. |

`STRICT_SUBTYPE` is now implemented and reported by `PRAGMA compile_options`:
calling `sqlite3_result_subtype()` from a function not registered with
`SQLITE_RESULT_SUBTYPE` raises an error.

The 2 C API names missing from the parity scan are `sqlite3_mprintf` and
`sqlite3_vmprintf`. Both are exported from `crates/rusty-sqlite-ffi/src/str.rs`
through the `mprintf_shim!` macro, which the script’s `fn sqlite3_...` source
grep does not match; this is a name-scan limitation, not an absent export.

There are also 2 non-scoring extras: `COMPILER=rustc-...` (truthful compiler
identity) and `toy` (an extra module name).

### What this means

- **High compatibility, not a proof of exact equivalence.** The parity score is a
  name-surface dashboard, not a formal proof that every SQLite behavior matches.
- **C API name parity is near-complete, but not every C API entry point has
  full SQLite behavior.** The script reports 306/308 because it does not
  detect the two macro-generated exports `sqlite3_mprintf` and
  `sqlite3_vmprintf`. Some recently added symbols are compatibility stubs that
  return documented errors for unsupported subsystems (e.g. loadable
  extensions/VFS registration/snapshot/rtree geometry callback surfaces).
- **SQL behavior is validated by differential tests where covered.** The project
  uses the reference SQLite build as oracle; features are accepted when
  differential tests pass. Some behavioral differences may still exist outside
  covered cases.
- **Known limitation examples:** WAL byte-range locking interoperable with a
  live `sqlite3` process is not implemented; some C ABI surfaces are partial by
  design (see `crates/rusty-sqlite-ffi/README.md`).

So: rusty-sqlite is intended to be functionally close to SQLite on supported
surfaces, but it should **not** be assumed to behave exactly like SQLite in
every edge case until parity/gate coverage proves it.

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

## Performance (baseline)

Measured 2026-12-29 with `CARGO_BUILD_JOBS=2 bash scripts/bench.sh` on commit `a2a6da4` (release build, 100k rows, same process-per-query model as oracle; both on same machine, load average 0.49). Storage measured by building the same 100k-row table in each engine.

| Benchmark (100k rows) | sqlite3 3.55.0 | rusty-sqlite (release) |
|---|---:|---:|
| aggregate count/sum/avg | 10 ms | 12 ms |
| full scan (text column) | 16 ms | **15 ms** |
| filter (no index) | 8 ms | 12 ms |
| primary key range | 4 ms | 5 ms |
| group by value % 100 | 22 ms | **12 ms** |
| order by text limit 10 | 11 ms | **11 ms** |
| join on rowid | 8 ms | **5 ms** |
| group by with 4 aggregates | 33 ms | **16 ms** |
| join + group by | 10 ms | **7 ms** |
| wide filter + aggregate | 10 ms | 12 ms |
| order by with offset | 39 ms | **22 ms** |
| **Total** | **171 ms** | **129 ms** |

Recent behavior-neutral wins: bounded ORDER BY+LIMIT top-N (`bd7ec17`), streamed/projected table scans (`1a558bd`), vectorized grouped-aggregate ORDER BY path (`select.rs`), join-condition projection fix (`42aa0f5`), single-key group-by fast path (`e1f30c7`), shared btree page reads (`3391588`), lazy ORDER BY+LIMIT projection (`5f77750`), WAL index header caching/recovery (`5d251aa`), CLI output/statement-splitting reductions (`7823883`), ORDER BY window selection (`d44cb60`), GROUP BY direct hash keys/scope reuse (`4ba8553`), rowid join direct probe with projected decode (`b8d01c7`), btree validation bitmap/payload fast path (`8a4c8d6`), direct vector scan columns/projected column sharing (`c000bad`), expression/LIKE fast paths (`8793ad7`), pager read-ahead/WAL page cache (`4199e92`), compiled vector aggregate keys/arguments (`5c1fec9`), projected record decode without field clones (`1f849e9`), vector ORDER BY LIMIT (`76ace4c`), consuming vector projections (`464ebb3`), fused rowid joins into vector aggregates (`022f749`), hash joins (`933160b`, `0f7044c`), streaming vector list output (`0314745`), single-target record decode fast paths (`aebfe97`), shared grouping/SumState helpers (`cdb51f6`, `7551970`), borrowed ORDER BY/join specialization (`3b5fda8`), CLI open-error parity (`af9b2f1`), btree cell validation/record decode tuning (`0cdb66c`), shared modulo/group hash helpers (`9be849f`), fused scan prefilter validation (`53a4379`), bulk single-column RowSink handoff (`8015490`), DIRECT_OVERFLOW_READ (`19b6264`), missing-trailing-column prefilter regression coverage (`094282d`), and behavioral parity fixes for ANALYZE UTF-16, aggregate ALL, JSONB/JSON paths, correlated TVFs, three-table rowid joins, and CLI partial output (`a2a6da4`).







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

## Documentation

- [COMPAT.md](COMPAT.md): feature matrix, test coverage, known gaps.
- [ROADMAP.md](ROADMAP.md): remaining work.
- [PERFORMANCE.md](PERFORMANCE.md): benchmark results and planned speed/storage work.
- [ARCHITECTURE.md](ARCHITECTURE.md): module layering, file format, SQL pipeline.
