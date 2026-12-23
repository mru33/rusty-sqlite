# Roadmap

The single durable backlog (consolidated from the gitignored `tmp/TODO.md`).
One line per item; details in COMPAT.md and PERFORMANCE.md. Every SQLite-parity
claim is checked against the reference `sqlite3` in `no rust/`.

## Completed recently

- Recursive CTEs (`tests/recursive.rs`).
- Read-only `ATTACH`/`DETACH`, schema-qualified names and `PRAGMA database_list`
  (`tests/attach.rs`).
- In-memory databases in the library: `Pager::open_memory` /
  `open_memory_with`, with transactions and savepoints (`tests/memory_db.rs`);
  the CLI still rejects `:memory:`.
- C ABI crate `crates/rusty-sqlite-ffi`: connections, exec, prepare/step,
  bind/column access and the registration/value surface (S1-CAP-1 and
  S2-CAP-1); backup, blob I/O, VFS access and dispatch of registered
  functions remain.
- Module splits with no behaviour change: `exec/{query,dml,ddl}` plus
  `dispatch.rs`, `eval/functions/`, and `storage/pager/*` plus `storage/vfs/`.
- Full CLI output-mode set matched against the reference shell
  (`tests/cli.rs`).
- `STRICT` enforcement: type validation, storage classes, implicit PK NOT NULL (`tests/strict.rs`).
- Generated columns: virtual/stored, topological evaluation, restrictions (`tests/generated_columns.rs`).
- Foreign keys: parse, store, enforce when enabled, actions, deferred checks (`tests/foreign_keys.rs`).
- `ALTER TABLE`: RENAME TO/COLUMN, ADD/DROP COLUMN on rowid tables (`tests/alter.rs`).
- Bound parameters `?`, `?NNN`, `:name`, `@name`, `$name` (`tests/params.rs`).
- Window functions: ranking, value, lag/lead, aggregate windows, frames, FILTER, named windows (`tests/window.rs`).
- `AUTOINCREMENT` + `sqlite_sequence` (`tests/autoincrement.rs`, `tests/autoincrement_edges.rs`).
- `WITHOUT ROWID` read/write, DESC/non-BINARY PKs readable (`tests/without_rowid.rs`, `tests/keyinfo.rs`).
- Savepoints, hot-journal recovery, WAL read/append/checkpoint.
- Multi-process WAL coordination among rusty-sqlite processes: concurrent
  readers with one writer, crash-released locks, `-shm` index ownership and
  checkpoint busy handling (`tests/wal_multiprocess.rs`).
- Edge-case suites for aggregates, date/time, foreign keys, VACUUM/DDL errors,
  triggers, ALTER, AUTOINCREMENT, WAL recovery, index probes, CLI scripts,
  pragmas, refusals and limits (`tests/*_edges.rs`, `tests/index_probe.rs`,
  `tests/refusals.rs`, `tests/limit_errors.rs`).
- Schema caching, first vectorized operators, binary-search seeks, rowid range pushdown, join probe + pushdown, hashed grouping, top-N partition.

## Priority queue

1. Writable `ATTACH`/`DETACH` (read-only attach works today) and
   multi-database transactions (super-journal).
2. `TEMP` tables, views and triggers (a TEMP database; `CREATE TEMP TABLE` currently misroutes to the view parser).
3. Partial and expression indexes (rejected at parse time today).
4. `FTS` / `JSON` extensions.
5. Byte-range locking interoperable with `sqlite3` (needs an audited unsafe VFS
   or a dependency), UTF-16 / non-UTF8 databases, auto-vacuum pointer maps.
6. Finish the C API surface compatible with `libsqlite3` (long-term;
   `crates/rusty-sqlite-ffi` covers the core open/exec/prepare/bind/column
   surface today, but backup, blob I/O, VFS access and dispatch of registered
   functions/collations remain).

## Known correctness gaps

### Subqueries
- Select aliases are not visible inside subqueries in WHERE / GROUP BY / HAVING / ORDER BY.
- Multi-column `IN` subquery is only rejected when a row is returned.
- Output column names change because subqueries are rewritten before naming.
- Eager subquery execution breaks SQLite's laziness (`1 OR (SELECT 1,2)`).
- DML subqueries are eager: UPDATE/DELETE/INSERT/RETURNING/upsert lose affinity and collation, reject multi-column `IN`, cannot correlate.

### Joins
- `USING` / `NATURAL` equality ignores affinity.
- Index-probe path does not preserve ON semantics (affinity, collation, probe for an expression referencing the right table).
- `RIGHT ... USING` overwrites the left column's collation/affinity metadata.
- `rowid` on NULL-extended rows errors instead of returning NULL.
- Missing "ambiguous reference to X in USING()" check for RIGHT/FULL.
- `ORDER BY` ordinal into `*` loses the merged column's collation.

### Triggers
- Runaway recursive triggers abort with a stack overflow instead of "triggers nested too deep".
- `RETURNING` is accepted in a trigger body (SQLite: syntax error).
- `RETURNING` on a view with an INSTEAD OF trigger returns no row.
- `WITHOUT ROWID` UPDATE/DELETE rebuild discards trigger changes; transient conflicts accepted.
- DELETE AFTER / RETURNING see post-BEFORE values.
- INSTEAD OF view triggers and REPLACE delete row images are all-BINARY.
- CTE names shadow NEW/OLD even when unused and inside their own body.
- FROM subquery substituted with sibling FROM names; shadowing too eager when the relation lacks the column.
- OLD/NEW not substituted in upsert clauses or window specs.
- `RAISE(IGNORE)` inside a `WHEN` subquery bypasses handling.
- `new.*` error text differs.

### WITHOUT ROWID
- UPDATE/DELETE rebuild issues (see triggers).
- PK uniqueness key not deduplicated like the stored record.
- Multiple PRIMARY KEY declarations accepted.
- Error precedence PK vs UNIQUE differs.
- REAL affinity not restored in the write loader.
- No-op statements still rebuild everything.
- DML modifiers (conflict clauses, UPSERT, RETURNING) are silently dropped;
  `tests/wr_modifiers.rs` pins the current behaviour.

### AUTOINCREMENT
- CREATE INDEX on `sqlite_sequence` allowed while internal writes bypass it.
- Allocator not refreshed on indirect trigger paths (UPSERT / REPLACE / IGNORE).
- "Never lower" rule differs from SQLite; nested writes are eager.
- Re-inserted sequence row uses max+1 instead of the original rowid.

### Window functions
- `OVER name` on a framed named window wrongly errors.
- Derived named window cannot add a frame over an implicit frame.
- `group_concat(x, sep)` uses the first frame row's separator.
- GROUP BY emits groups in first-seen order, not key order.
- Bare column in a grouped query does not follow the min/max row.
- `min`/`max` window aggregates ignore the argument collation.
- `sum()` reports overflow after a real value arrived.
- An aggregate in ORDER BY wrongly makes the query aggregate.
- Frame offsets accept non-constant expressions; frame errors on empty input.
- ORDER BY alias not visible inside a window.

### Date/time
- `now` is re-read per call instead of once per statement.
- Quoted `"current_date"` is treated as the keyword function (lexer loses quoting).
- Non-deterministic date functions are not rejected in CHECK constraints.
- `localtime` / `utc` are no-ops (needs a careful port of date.c's state machine).
- `timediff()` is not wired.
- `date() OVER ()` reports "no such function" instead of "may not be used as a window function".
- Unparenthesized non-CURRENT function calls are accepted in DEFAULT.

### Pager / cache / WAL
- `PRAGMA schema_version` truncated to i32.
- `sequence::ensure_table` does not bump the schema cookie.
- Long-lived `Rc<TableDef>` used across trigger phases.
- A `-shm` index from a `sqlite3` process that is stale or foreign is refused
  rather than repaired (deliberate: it may be live).
- A checkpoint is all-or-nothing and requires all readers to close; SQLite's
  passive checkpoint can copy the prefix below the oldest reader mark.
- Read-only open can observe a torn main DB during a concurrent checkpoint.

### Name resolution / scope
- Qualified lookup stops at the first same-named source (SQLite: unique match or "ambiguous column name").
- `rowid` resolution conflates "no rowid" with a NULL-extended rowid (needs a `has_rowid` flag).
- `rowid` pseudo-column has no INTEGER affinity (`WHERE rowid = '1'` misses).
- Join equality probe evaluates its operand without the right table and without comparison affinity.
- Views inherit the enclosing query scope (SQLite resolves a view body on its own).
- GROUP BY / ORDER BY inside a subquery resolve outer columns (SQLite rejects).
- Subquery memo cache is discarded by any top-level FROM subquery; its Debug key is rebuilt per row.

### Collations
- Not applied to GROUP BY, DISTINCT, compound operators or executor-level index ordering (KeyInfo is threaded through the b-tree but not built by the executor).

### Encodings / values
- UTF-16 databases are silently misread (mojibake schema names, table not found) instead of a clear Unsupported error; `length()`/`quote()` count past embedded NULs.
- `i64::MIN` literal parses as unary minus on a REAL: prints a float, `abs()` does not raise overflow, `% -1` is REAL.

### Storage
- Sibling redistribution is not implemented, so random-order inserts use more
  pages than SQLite (218 vs 147 at 20k rows; see PERFORMANCE.md).
- No expression/subquery depth limit: deeply nested input overflows the stack (SQLite errors at depth 1000).

### Misc / CLI
- Compound SELECT ORDER BY on a tied key breaks ties differently (SQLite orders by full row).
- `sql_complete` counts the `END` of a `CASE` expression as a trigger's `END`.
- `PRAGMA synchronous=FULL|OFF|NORMAL` rejected by the parser (numeric levels work).
- `defer_foreign_keys` outside a transaction resets immediately (SQLite keeps it until the next transaction ends).
- `.dump` differences: `unistr()` missing, ordering, `sqlite_stat`, options, IF NOT EXISTS deviation.
- `table_list` misses temp objects/virtual tables; `index_list` partial/expression `unique`; `table_info` view column type text.
- Oracle path hardcoded as `no rust/sqlite3`; make it env-configurable and fail loudly when it is missing.

## Coverage / test gaps

High risk first:
- WITHOUT ROWID DML modifiers: conflict clauses, UPSERT target validation and
  RETURNING are pinned as known gaps in `tests/wr_modifiers.rs`.
- WITHOUT ROWID writes with DESC/collated PK, secondary indexes and
  PK-changing UPDATE.
- The remaining WAL/`-shm` corners: passive checkpointing with live readers,
  and interop with a real `sqlite3` WAL process.
- Trigger recursion limit (`triggers nested too deep`).
- `.dump` replay and the untested dot-commands.
- PRAGMA setters and introspection (schema_version, synchronous, cache_size,
  database_list, table_list, compile_options).
- RETURNING atomicity; numeric boundaries (`abs(i64::MIN)`, `MIN / -1`);
  BLOB end-to-end.

Lower priority:
- Compound-select ORDER BY tie-breaking (documented gap).
- Fetch the official sqllogictest corpus in the local gate (`SLT_CORPUS=1`)
  as a broad regression net.

## Performance plan

100k-row benchmark: PK range at parity or faster; join ~3x; group by ~2x; aggregate/filter/scan 3-7x; ORDER BY is the largest gap. Next steps, in order:

1. `Rc<Vec<u8>>` page handles (removes whole-page clones; also shallow savepoint snapshots).
2. Cursors decoupled from the pager, `seek_to` reuse, binary search over cell pointers.
3. Streaming execution (`RowStream` whose `next` takes `&mut Pager`), single-pass aggregates, hashed DISTINCT.
4. Extend the vector path: ORDER BY, DISTINCT, joins, views/CTEs, WITHOUT ROWID, index probes, LIMIT/OFFSET.
5. Typed batch columns; CompiledExpr layer (both designed).
6. Projected record decoding; encoded-record comparison without a full parse.
7. Write-path ownership (no double page copy), batched journal.
8. Cache eviction and a cheap hasher; savepoint copy-on-write.
9. Sibling redistribution to close the random-insert page gap (218 vs 147 pages at 20k rows).
10. Bench-only tooling: PGO release profile, `target-cpu=native`, a profiling step, mutation testing, property tests for record/varint round-trips, CLI snapshot tests.

## Storage / space

- Auto-vacuum pointer-map maintenance (currently refused) — see the priority queue.
- Phase 2: columnar storage inside a valid SQLite file (shadow column tables + view + stats; default-on, opt-out).
- Phase 3: per-column compression and zone-map / bloom pruning.
