# Roadmap

The single durable backlog (consolidated from the gitignored `tmp/TODO.md`).
One line per item; details in COMPAT.md and PERFORMANCE.md. Every SQLite-parity
claim is checked against the reference `sqlite3` in `no rust/`.

## Completed recently

- Writable `ATTACH`/`DETACH`, schema-qualified access and multi-database
  transactions/savepoints via a super-journal (`tests/attach.rs`,
  `tests/attach_multi.rs`).
- A real `TEMP` database: temp tables, views, triggers and indexes that shadow
  main/attached objects, with transactions and `temp_store` (`tests/temp_db.rs`).
- Virtual-table framework plus the `dbstat`, `sqlite_dbpage`, `generate_series`,
  `tables_used`, `json_each`/`json_tree` and `toy` modules, including shadow
  tables (`tests/vtab.rs`, `tests/json_vtab.rs`).
- UTF-16LE/BE database read and write, validated in both directions by the
  oracle (`tests/encoding_utf16.rs`).
- Planner work: `ANALYZE` statistics, index range and covering scans, ordered
  results, join probes and `EXPLAIN QUERY PLAN` (`tests/planner_*.rs`).
- Sibling redistribution in the b-tree balancer: random-order inserts stay
  within a few percent of SQLite's page count (PERFORMANCE.md).
- Collations applied to `GROUP BY`, `DISTINCT` and compound selects, plus the
  `decimal` and `uint` collations (`tests/collation_guards.rs`,
  `tests/collation_numbers.rs`).
- Every pragma name the oracle lists is recognised (`PRAGMA pragma_list`).
- CLI: all 67 of the oracle's `.help` dot-commands are recognised, including
  archive, session, sha3sum, intck, lint, filectrl, testcase, excel/www and
  safe-mode helpers; all 25 output modes; `:memory:` support (`tests/cli.rs`,
  `tests/cli_script.rs`, `tests/cli_parity.rs`).
- C ABI crate `crates/rusty-sqlite-ffi`: 270 of the oracle header's 308
  `sqlite3_*` functions, including connections, exec, prepare/step,
  bind/column access, the registration/value surface, backup, blob I/O,
  serialization, hooks, limits, thread modes, UTF-16 accessors and the session
  extension.
- Parity dashboard (`scripts/parity.sh`, `scripts/oracle-caps.sh`):
  668/775 names matched across 8 areas, weighted 84.6% against SQLite 3.55.0
  (COMPAT.md).
- Recursive CTEs (`tests/recursive.rs`).
- In-memory databases in the library and CLI: `Pager::open_memory` /
  `open_memory_with`, with transactions and savepoints; the CLI accepts
  `:memory:` (`tests/memory_db.rs`, `tests/cli_parity.rs`).
- Module splits with no behaviour change: `exec/{query,dml,ddl}` plus
  `dispatch.rs`, `eval/functions/`, and `storage/pager/*` plus `storage/vfs/`.
- `STRICT` enforcement (`tests/strict.rs`), generated columns
  (`tests/generated_columns.rs`), foreign keys (`tests/foreign_keys.rs`),
  `ALTER TABLE` (`tests/alter.rs`), bound parameters (`tests/params.rs`),
  window functions (`tests/window.rs`), `AUTOINCREMENT`
  (`tests/autoincrement.rs`, `tests/sequence_parity.rs`) and `WITHOUT ROWID`
  read/write (`tests/without_rowid.rs`, `tests/keyinfo.rs`).
- Savepoints, hot-journal recovery, WAL read/append/checkpoint and multi-process
  WAL coordination among rusty-sqlite processes
  (`tests/wal_multiprocess.rs`).
- Edge-case suites for aggregates, date/time, foreign keys, VACUUM/DDL errors,
  triggers, ALTER, AUTOINCREMENT, WAL recovery, index probes, CLI scripts,
  pragmas, refusals and limits (`tests/*_edges.rs`, `tests/index_probe.rs`,
  `tests/refusals.rs`, `tests/limit_errors.rs`).
- R*Tree (`rtree`, `rtree_i32`) and `geopoly` virtual tables with SQLite-compatible shadow tables, `MATCH`/nearest-neighbour queries, geometry functions and `rtreecheck` (`tests/rtree.rs`, `tests/geopoly.rs`).
The single durable backlog (consolidated from the gitignored `tmp/TODO.md`).
One line per item; details in COMPAT.md and PERFORMANCE.md. Every SQLite-parity
claim is checked against the reference `sqlite3` in `no rust/`.

## Completed recently

- Writable `ATTACH`/`DETACH`, schema-qualified access and multi-database
  transactions/savepoints via a super-journal (`tests/attach.rs`,
  `tests/attach_multi.rs`).
- A real `TEMP` database: temp tables, views, triggers and indexes that shadow
  main/attached objects, with transactions and `temp_store` (`tests/temp_db.rs`).
- Virtual-table framework plus the `dbstat`, `sqlite_dbpage`, `generate_series`,
  `tables_used`, `json_each`/`json_tree` and `toy` modules, including shadow
  tables (`tests/vtab.rs`, `tests/json_vtab.rs`).
- UTF-16LE/BE database read and write, validated in both directions by the
  oracle (`tests/encoding_utf16.rs`).
- Planner work: `ANALYZE` statistics, index range and covering scans, ordered
  results, join probes and `EXPLAIN QUERY PLAN` (`tests/planner_*.rs`).
- Sibling redistribution in the b-tree balancer: random-order inserts stay
  within a few percent of SQLite's page count (PERFORMANCE.md).
- Collations applied to `GROUP BY`, `DISTINCT` and compound selects, plus the
  `decimal` and `uint` collations (`tests/collation_guards.rs`,
  `tests/collation_numbers.rs`).
- Every pragma name the oracle lists is recognised (`PRAGMA pragma_list`).
- CLI: all 67 of the oracle's `.help` dot-commands are recognised, including
  archive, session, sha3sum, intck, lint, filectrl, testcase, excel/www and
  safe-mode helpers; all 25 output modes; `:memory:` support (`tests/cli.rs`,
  `tests/cli_script.rs`, `tests/cli_parity.rs`).
- C ABI crate `crates/rusty-sqlite-ffi`: 270 of the oracle header's 308
  `sqlite3_*` functions, including connections, exec, prepare/step,
  bind/column access, the registration/value surface, backup, blob I/O,
  serialization, hooks, limits, thread modes, UTF-16 accessors and the session
  extension.
- Parity dashboard (`scripts/parity.sh`, `scripts/oracle-caps.sh`):
  668/775 names matched across 8 areas, weighted 84.6% against SQLite 3.55.0
  (COMPAT.md).
- Recursive CTEs (`tests/recursive.rs`).
- In-memory databases in the library and CLI: `Pager::open_memory` /
  `open_memory_with`, with transactions and savepoints; the CLI accepts
  `:memory:` (`tests/memory_db.rs`, `tests/cli_parity.rs`).
- Module splits with no behaviour change: `exec/{query,dml,ddl}` plus
  `dispatch.rs`, `eval/functions/`, and `storage/pager/*` plus `storage/vfs/`.
- `STRICT` enforcement (`tests/strict.rs`), generated columns
  (`tests/generated_columns.rs`), foreign keys (`tests/foreign_keys.rs`),
  `ALTER TABLE` (`tests/alter.rs`), bound parameters (`tests/params.rs`),
  window functions (`tests/window.rs`), `AUTOINCREMENT`
  (`tests/autoincrement.rs`, `tests/sequence_parity.rs`) and `WITHOUT ROWID`
  read/write (`tests/without_rowid.rs`, `tests/keyinfo.rs`).
- Savepoints, hot-journal recovery, WAL read/append/checkpoint and multi-process
  WAL coordination among rusty-sqlite processes
  (`tests/wal_multiprocess.rs`).
- Edge-case suites for aggregates, date/time, foreign keys, VACUUM/DDL errors,
  triggers, ALTER, AUTOINCREMENT, WAL recovery, index probes, CLI scripts,
  pragmas, refusals and limits (`tests/*_edges.rs`, `tests/index_probe.rs`,
  `tests/refusals.rs`, `tests/limit_errors.rs`).
- R*Tree (`rtree`, `rtree_i32`) and `geopoly` virtual tables with SQLite-compatible shadow tables, `MATCH`/nearest-neighbour queries, geometry functions and `rtreecheck` (`tests/rtree.rs`, `tests/geopoly.rs`).

## Priority queue

1. FTS3/4/5, R-Tree/Geopoly and zipfile virtual-table modules (the framework
   and several built-in modules exist).
2. Expression indexes (partial indexes work).
3. Byte-range locking interoperable with `sqlite3` (needs an audited unsafe VFS
   or a dependency) and auto-vacuum pointer maps.
4. Finish the C API surface compatible with `libsqlite3`: the VFS surface,
   dispatch of functions/collations registered through the ABI, and invocation
   of registered hooks.
5. The remaining correctness gaps below.

## Known correctness gaps

Each item below was re-checked against SQLite 3.55.0; fixed items were removed.

### Subqueries
- Select aliases inside subqueries are skipped when a nested query reuses the outer table name.
- Output column names for subquery expressions use a normalized `(SELECT ...)` form, not the original SQL text (needs source spans).
- Column references inside a subquery are only checked when a row is produced; SQLite resolves them up front.
- Expression depth is enforced at evaluation (limit 1000, `tests/expr_parity.rs`), but very deep input still aborts with a stack overflow before that error in the CLI (for example 1500 `+` terms or 1001 nested parentheses); SQLite rejects it during parsing.

### Joins
- None documented; `tests/joins.rs` and `tests/join_parity.rs` cover the
  `USING`/`NATURAL` affinity and collation rules, index probes, NULL-extended
  rowids, `RIGHT`/`FULL` merged metadata and ambiguity errors.

### Indexes
- Expression indexes are rejected at parse time (partial indexes and unique
  indexes work; UNIQUE partial indexes are refused).

### Triggers
- `new.*` error text differs.

### WITHOUT ROWID
- None observable. No-op statements still rebuild the table (a performance
  detail, not a result difference).

### AUTOINCREMENT
- A DML statement that processes no rows still compiles its triggers in
  SQLite, so it can create `sqlite_sequence` rows (seq 0) for AUTOINCREMENT
  tables those triggers insert into; we only create counters when an insert
  actually runs.

### Window functions
- None documented; the window suite matches the oracle for ranking, value,
  lag/lead, aggregate windows, frames, named windows and `FILTER`
  (`tests/window.rs`, `tests/window_edges.rs`, `tests/window_exclude.rs`).

### Date/time
- Quoted `"current_date"` is treated as the keyword function (lexer loses quoting).
- Non-deterministic date functions in CHECK constraints and generated columns
  are accepted at CREATE by both engines, but SQLite rejects a later INSERT
  while we accept it (the DDL comparison is pinned in `tests/datetime_edges.rs`,
  and `tests/generated_columns.rs` pins `date('now')` at CREATE).
- `date() OVER ()` reports "no such function" instead of "may not be used as a window function".
- Unparenthesized non-CURRENT function calls are accepted in DEFAULT.

### Pager / cache / WAL
Concurrency limits that need a live second process or reader to observe:
- A `-shm` index from a `sqlite3` process that is stale or foreign is refused
  rather than repaired (deliberate: it may be live).
- A checkpoint is all-or-nothing and requires all readers to close; SQLite's
  passive checkpoint can copy the prefix below the oldest reader mark.
- Read-only open can observe a torn main DB during a concurrent checkpoint.

### Name resolution / scope
- Qualified lookup stops at the first same-named source (SQLite: unique match or "ambiguous column name").
- `rowid` pseudo-column has no INTEGER affinity (`WHERE rowid = '1'` misses).
- Views inherit the enclosing query scope (SQLite resolves a view body on its own).

### Collations
- None documented; `BINARY`, `NOCASE`, `RTRIM`, `decimal` and `uint` match the
  oracle across comparisons, ordering, grouping, DISTINCT, compound selects and
  index keys (`tests/collation_guards.rs`, `tests/collation_numbers.rs`).

### Encodings / values
- `i64::MIN` literal parses as unary minus on a REAL: prints a float, `abs()` does not raise overflow, `% -1` is REAL.

### Storage
- None documented; sibling redistribution is in place and random-order
  inserts stay within a few percent of SQLite's page count (see PERFORMANCE.md).

### Misc / CLI
- `sql_complete` counts the `END` of a `CASE` expression as a trigger's `END`.
- `.dump` emits `CREATE TABLE IF NOT EXISTS` where SQLite emits plain `CREATE TABLE`.
- `PRAGMA table_list` omits TEMP and virtual tables; `index_list` reports partial indexes as non-partial.
- The integration tests hardcode `no rust/sqlite3`; the scripts accept `ORACLE`/`SQLITE3_H` overrides.

## Coverage / test gaps

High risk first:
- WITHOUT ROWID writes with DESC/collated PK, secondary indexes and
  PK-changing UPDATE.
- The remaining WAL/`-shm` corners: passive checkpointing with live readers,
  and interop with a real `sqlite3` WAL process.
- `.dump` replay with control characters (needs `unistr()`), and remaining
  option corners of the dot-commands and output modes.
- The remaining PRAGMA introspection corners (`table_list` with TEMP/virtual
  tables).
- RETURNING atomicity; numeric boundaries (`abs(i64::MIN)`, `MIN / -1`);
  BLOB end-to-end.

Lower priority:
- Fetch the official sqllogictest corpus in the local gate (`SLT_CORPUS=1`)
  as a broad regression net.

## Performance plan

100k-row benchmark: PK range near parity; join ~7x; group by ~4x; aggregate/filter/scan 3-4x; ORDER BY ~6.5x; join + group by ~22x. Next steps, in order:

1. `Rc<Vec<u8>>` page handles from `Pager::read_page` (the cache and savepoints already share `Rc`s, but callers still receive cloned `Vec<u8>` pages).
2. Cursors decoupled from the pager and reused across probes (binary search over cell pointers is already in `find_cell`).
3. Streaming execution (`RowStream` whose `next` takes `&mut Pager`), single-pass aggregates, hashed DISTINCT.
4. Extend the vector path: ORDER BY, DISTINCT, joins, views/CTEs, WITHOUT ROWID, index probes, LIMIT/OFFSET.
5. Typed batch columns; CompiledExpr layer (both designed).
6. Encoded-record comparison without a full parse (projected record decoding is already used by the vector scan).
7. Write-path ownership (no double page copy), batched journal.
8. Cache eviction and a cheap hasher; savepoint copy-on-write.
9. Bench-only tooling: PGO release profile, `target-cpu=native`, a profiling step, mutation testing, property tests for record/varint round-trips, CLI snapshot tests.

## Storage / space

- Auto-vacuum pointer-map maintenance (currently refused) — see the priority queue.
- Phase 2: columnar storage inside a valid SQLite file (shadow column tables + view + stats; default-on, opt-out).
- Phase 3: per-column compression and zone-map / bloom pruning.
