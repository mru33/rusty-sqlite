# Architecture

rusty-sqlite is a SQLite-compatible embedded engine in Rust with **zero
third-party dependencies** and **no `unsafe` in the engine** (`Cargo.toml` sets
`unsafe_code = "forbid"`; only the C ABI crate under `crates/rusty-sqlite-ffi`
allows it; `scripts/check-no-deps.sh` enforces the dependency rule). SQLite is
the executable specification: features are accepted only when a differential
test against the reference `sqlite3` in `no rust/` passes.

## Layering

```
src/main.rs            CLI: argument handling, REPL, dot-commands, output modes
      |
src/exec/              query execution
  executor.rs            core types and module wiring; declares the feature modules
  dispatch.rs            execute/execute_all entry points, statement framing
  query/                 SELECT: from, join, group, window, order, compound,
                         limits, subquery, names, collation, expr
  dml/                   INSERT/UPDATE/DELETE, conflict/UPSERT, FK actions,
                         WITHOUT ROWID writes
  ddl/                   CREATE/DROP table, index, view, trigger; ALTER
  eval.rs                expression evaluation (SubqueryHooks, RowContext)
  eval/functions/        scalar functions: string, math, json, geopoly, rtree, date, misc
  vtab/                  virtual tables: json_each/json_tree, generate_series,
                         dbstat, tables_used, rtree/rtree_i32, geopoly
  vector/                batch operators: scan, filter, project, aggregate
  batch.rs               Batch: columnar rows + selection vector
  accumulator.rs         incremental aggregate state (single semantics source)
  trigger.rs params.rs pragma.rs vacuum.rs alter.rs sequence.rs datetime.rs values.rs
      |
src/sql/               SQL front end
  lexer.rs               tokenize() -> tokens with byte offsets
  parser.rs              parse_statement(s), parse_table_def/index/view/trigger
  ast.rs                 Statement, Query, Select, Expr, TableDef, ...
      |
src/storage/           file format
  pager/                 Pager core plus header, cache, journal, wal_index,
                         locks, attach, vacuum, memory, ptrmap
  vfs/                   whole-file locking and the std file backend
  wal.rs                 write-ahead log reader/appender
  btree.rs btree_write.rs b-tree read cursors and mutation
  record.rs varint.rs keyinfo.rs    record encoding, varints, key comparison
  table.rs schema.rs free.rs       table scans, sqlite_schema, page freeing
```

`src/lib.rs` re-exports `error`, `exec`, `sql` and `storage`. The dependency
direction is `main -> exec -> sql/storage`, `exec -> storage`, and `storage`
depends on nothing but `error` and the standard library. The C ABI crate under
`crates/rusty-sqlite-ffi` sits above all of this: it depends on the engine
crate and is the only crate allowed to use `unsafe`.

## File format layer

**Pages and header.** A database is fixed-size pages (512..65536, power of two).
Page 1 begins with the 100-byte header parsed by `pager::Header::parse`: magic
`"SQLite format 3\0"`, page size, read/write version, reserved space, payload
fractions, change counter, database size, freelist trunk/count, schema cookie,
schema format, text encoding, user version, application id and the SQLite
version stamp. `Header::usable_size` is the page size minus reserved space.
The header's text-encoding field is honoured: UTF-8 and UTF-16LE/BE databases
are decoded on read and encoded on write, while values stay UTF-8 in memory.

**Pager (`src/storage/pager/`).** `Pager` owns the file, the header, the page
cache, the dirty set, the optional journal and the optional `Wal`. The pager is
split by concern: `mod.rs` holds the `Pager` state and the page/transaction
core, with `header.rs`, `cache.rs`, `journal.rs`, `wal_index.rs`, `locks.rs`,
`attach.rs`, `vacuum.rs`, `memory.rs` and `ptrmap.rs` alongside it.

- *Cache*: `HashMap<u32, Rc<Vec<u8>>>` with a clock eviction ring
  (`cache_ring`, `cache_ref`, `evict_one`). Clean pages are evicted; dirty
  pages are never evicted because their journal entry may not exist yet.
  `read_page` serves staged pages, then committed WAL frames, then the file.
- *Write path*: `write_page` journals the old image (`journal_page`), marks the
  page dirty and stages it in the cache. Nothing reaches the file until
  `commit`.
- *Rollback journal*: `<db>-journal` follows SQLite's protocol. On commit the
  journal count is synced, the directory entry synced, dirty pages written,
  the file truncated if the transaction shrank it, the journal deleted and the
  directory synced again. `recover_hot_journal` rolls a crashed transaction
  back on the next `open_rw`. A read-only `open` refuses a hot journal.
- *WAL* (`src/storage/wal.rs`): `Wal::read` snapshots the log and keeps only
  frames up to the last commit (checksum chain, salts, database-size field).
  `Wal::append` writes frames from `commit_wal`, then auto-checkpoints past
  `AUTO_CHECKPOINT_FRAMES`. `Pager::checkpoint` copies committed frames into
  the main file and restarts the log. The `-shm` WAL index is read and written
  under whole-file locks on the `-shm` file, so several rusty-sqlite processes
  never see a torn index. A writer marks the index as its own in the header's
  unused field; the stored checksum deliberately does not match what SQLite
  would compute, so a `sqlite3` process refuses to trust our index. A
  mismatched index is recovered only when it carries that marker, otherwise
  it is refused as possibly SQLite's.
- *Transactions and savepoints*: `begin`/`commit_transaction`/`rollback`;
  `savepoint`/`release`/`rollback_to` snapshot the cache (shared `Rc`s), dirty
  set, database size, header and pending foreign-key checks. Executor-level
  statement isolation uses the hidden savepoint `__rusty_statement__`.
- *Freelist*: `allocate_page` reuses freelist leaves (zeroing them) before
  growing the file; `free_page` pushes onto a trunk page or starts a new trunk.
  `src/storage/free.rs` walks a b-tree and frees all its pages and overflow
  chains (`free_tree`, `free_children`).
- *Attached databases*: `ATTACH` opens another file through the same
  connection (up to `MAX_ATTACHED` = 10) and `DETACH` drops it. Unqualified
  names search main, then attached databases in attach order (TEMP first);
  schema-qualified queries and writes reach them, `PRAGMA database_list`
  lists them, and multi-database transactions are coordinated by a
  super-journal.
- *TEMP database*: a separate in-connection schema whose objects shadow main
  and attached ones. It participates in transactions and savepoints and is
  torn down with the connection (`temp_store` selects memory or a file).
- *In-memory databases* (`memory.rs`): `Pager::open_memory` /
  `open_memory_with` build a database with no file, journal or WAL. The page
  cache is the database, so every page stays pinned and dirty; the `file`
  field only holds the platform null device. Transactions and savepoints work
  by snapshotting the cache, with a hidden baseline savepoint recording the
  state a `ROLLBACK` returns to. `VACUUM` is refused. Both the library and
  the CLI (`:memory:`) use it.
- *VFS and locks* (`src/storage/vfs/`): `StdVfs` wraps the standard file API
  and `locking` coordinates SQLite's lock states in process, while the pager
  uses whole-file advisory locks across processes: exclusive on the database
  for rollback-journal writers, shared for readers, and exclusive on the WAL
  for WAL writers. In WAL mode a writer therefore excludes other writers but
  not readers; a checkpoint is the one WAL operation that upgrades to an
  exclusive database lock.

**B-tree reads (`src/storage/btree.rs`).** `PageHeader` parses the 8/12-byte
page header (offset 100 on page 1) and cell pointers. `Cursor` descends with a
`Vec<Frame>` stack; `TableCursor` exposes `new`/`seek`/`next_row` and
`IndexCursor` adds `seek_with_key_info`. Index interior pages emit real entries
between children. Payloads are assembled from the local part plus overflow
pages (`assemble_payload`, `assemble_overflow`), with cycle detection.
`KeyInfo` supplies per-field collation and DESC/ASC ordering.

**B-tree writes (`src/storage/btree_write.rs`).** `BtreeWriter::table`/`index`/
`index_with_key_info` provide `insert_row`, `insert_entry`, `append_entry`,
`delete_row`, `delete_entry` and `reset`; `create_empty_tree` allocates a root.
Pages are rebuilt from raw cells on every change, so no freeblocks accumulate.
Splits use a byte-balanced `split_point`, may produce more than two pages
(`SplitPlan` groups plus promoted separators), and a root split keeps the root
page number by copying content into two new children.

**Records (`src/storage/record.rs`).** `Value` is NULL/INTEGER/REAL/TEXT/BLOB;
`parse`/`encode` implement the serial-type header plus bodies with the smallest
integer width. `decode_projected` with `FieldTarget` decodes only wanted fields.
`compare_records`, `Collation` (BINARY/NOCASE/RTRIM/decimal/uint) and
`Affinity` implement SQLite comparison and type affinity. `varint.rs` reads/encodes 1..9-byte
varints. `table.rs` layers `scan`, `scan_range` and `lookup` over cursors.

**Schema (`src/storage/schema.rs`).** `SchemaEntry` is one `sqlite_schema` row
(kind, name, table name, root page, SQL). `load` goes through the pager's
cookie-keyed cache; `load_uncached` scans page 1 directly.

## SQL pipeline

1. **Lex and parse.** `lexer::tokenize` produces `Token`s (keyword, punctuation,
   parameter, string/number/blob) with spans; `parser::parse_statement(s)`
   builds `ast::Statement`, and `parser::Statements` streams multi-statement
   input one statement at a time. Stored schema SQL is re-parsed with
   `parse_table_def`, `parse_index_def`, `parse_view_def` and
   `parse_trigger_def`.
2. **Bind parameters.** `params::Params` holds positional and named values;
   `bind_parameters` substitutes `Literal`s into the AST, so the executor never
   sees `Expr::Parameter`.
3. **Statement framing.** `executor::execute_parsed` runs transaction control
   directly. Otherwise each statement gets an implicit transaction, or, inside
   an explicit one, the `__rusty_statement__` savepoint, so `ABORT`/`FAIL`/
   `ROLLBACK` conflict actions and `RAISE` can be honored.
4. **Normalize.** `normalize_select`/`normalize_compound` expand views
   (`resolve_views`), CTEs (`CteResolver`), and select aliases in
   `GROUP BY`/`HAVING`/`ORDER BY` (`resolve_aliases`, `resolve_where_aliases`).
5. **Subqueries.** `eval::SubqueryHooks` is the indirection that lets
   expression evaluation run SQL; the executor's `ExecutorHooks` implements it.
   A subquery runs in the enclosing `RowContext` (which chains `outer` scopes),
   so correlation works in `SELECT`. Uncorrelated subqueries are memoized in
   the thread-local `SUBQUERY_CACHE`, keyed by the query's structure and
   `first_row_only`; `query_references_scope` decides cacheability.
   `EXISTS` gets an injected `LIMIT 1` (`inject_first_row_limit`). DML
   subqueries are still eager (see `docs/functional-parity-report.md`).
6. **Plan.** The executor chooses access paths from statistics and provable
   properties: `rowid_bounds` pushes rowid ranges into `TableCursor::seek`,
   `best_index_range` picks an index from equality and range terms (using
   `ANALYZE` counts when present), `equality_probe` handles equality terms,
   `order_index` can satisfy `ORDER BY`, `readable_indexes`/`index_key_info`
   build index metadata, and `join_with_lookup` probes the right table by
   rowid or index for equi-joins. Conjuncts are split (`split_conjuncts`) and
   pushed into the first table (`load_from` receives the filter).
   `EXPLAIN QUERY PLAN` (`plan.rs`) describes the same choices.
7. **Execute.** `execute_select_scalar` loads the FROM scope
   (`load_from`, `load_table`, `scan_table`, `load_derived`), filters, joins
   (`join`, `join_with_lookup`), groups (`group_indices` hashes keys into
   buckets, `eval_group`/`substitute_aggregates` evaluate aggregates), computes
   windows (`compute_window`, `WindowRun::compute_partition`), sorts
   (`sort_rows_by_keys`), dedupes (`dedupe`) and applies LIMIT/OFFSET
   (`row_limits`). Compound selects go through `execute_compound`.
8. **Vectorized fast path.** `try_vector_select` only accepts a single plain
   table scan without `WITH`, `DISTINCT`, `ORDER BY`, windows, LIMIT/OFFSET,
   WITHOUT ROWID, generated columns or unsupported expressions. It builds a
   `TableScan` -> optional `Filter` -> `Project` or `HashAggregate` pipeline
   (`src/exec/vector/`). `Batch` keeps columns dense plus a selection vector,
   so a filter intersects the selection instead of copying data.
   `RUSTY_VECTOR=off` disables the path; it must match the scalar path.

**Write paths.** The write handlers live in `exec/dml/` (DDL in `exec/ddl/`,
the SELECT pipeline in `exec/query/`, and the entry points in
`exec/dispatch.rs`). `execute_insert`, `execute_update` and `execute_delete` (plus
`*_without_rowid` and `*_view` variants for `INSTEAD OF` triggers) load the
table definition, apply affinity, compute generated columns
(`compute_generated`), check STRICT types (`check_strict_types`), constraints
(`check_constraints`), then maintain every index (`insert_index_entries`,
`delete_index_entries`) and the b-tree (`BtreeWriter`). Conflicts are modeled
as `ConflictSource`s (`conflict_sources`, `resolve_upsert_target`,
`matching_upsert`), implement `OR IGNORE/REPLACE/FAIL/ABORT/ROLLBACK`,
`ON CONFLICT DO NOTHING/UPDATE` (`replace_delete_row`, `upsert_update`) and
`RETURNING` (`eval_returning`). Rowid allocation is `RowidAllocator`
(`AUTOINCREMENT` high-water marks live in `sqlite_sequence`, `sequence.rs`).
Triggers (`trigger.rs`: `has`, `fire`, `RowImage`, OLD/NEW substitution, up to
`MAX_DEPTH` = 32 nested trigger programs; SQLite's limit is 1000, but the
debug-build stack budget requires the lower cap to report "triggers nested too
deep" instead of overflowing) run around each row. Foreign keys are checked per row
(`check_child_foreign_keys`), queued for end-of-statement or COMMIT
(`verify_pending_foreign_keys`, `check_commit_foreign_keys`), and parent
actions run in `parent_foreign_key_actions`.

`PRAGMA` goes to `exec::pragma::execute`; `VACUUM` to `exec::vacuum::execute`,
which rebuilds into a fresh pager and swaps it in (`install_vacuum`);
`ALTER TABLE` rewrites stored schema SQL by token spans (`exec/ddl/alter.rs`);
`src/main.rs` renders `QueryResult` in list, tabs, csv, column, quote, ascii,
box, html, insert, json, line, markdown, table or tcl mode and handles
dot-commands.

## Invariants

- **SQLite file compatibility.** Files we read and write use SQLite's page
  layout, header and record format. Databases we write must pass the reference
  `PRAGMA integrity_check` (`tests/integrity.rs`, `tests/write_path.rs`).
- **Oracle-validated writes.** The reference `sqlite3` in `no rust/` is the
  judge for read and write behavior; differential tests skip cleanly when it is
  absent.
- **One writer per file, many readers.** Locks are whole-file
  (`File::lock`/`lock_shared`), not SQLite's byte-range protocol. Several
  rusty-sqlite processes coordinate through them: readers share the database,
  one WAL writer holds the log, and a checkpoint waits for readers. Mixing
  with a `sqlite3` process on the same file is still unsafe, because whole-file
  and byte-range locks do not interact.
- **No unsafe in the engine, no dependencies.** Enforced by the crate lints and
  `scripts/check-no-deps.sh`; the C ABI crate is the only exception for
  `unsafe`.
- **Robustness.** Arbitrary input must return an error, not panic or corrupt
  the file (fuzz suites below).

## Locking and interoperability policy

Rust's standard library exposes only whole-file advisory locks
(`File::lock`/`lock_shared`), while SQLite coordinates through byte-range
locks at fixed offsets (`fcntl` on Unix, `LockFileEx` on Windows). On Unix the
two families do not interact at all. Reaching SQLite's protocol from safe Rust
is impossible: it needs `unsafe` FFI or a dependency, both excluded by the
crate's `unsafe_code = "forbid"` and zero-dependency rule.

The decision is therefore:

1. Coordinate rusty-sqlite processes with whole-file locks, using separate
   files for independent lock domains: the database file (shared readers,
   exclusive checkpoint/rollback writer), the WAL file (one writer), and the
   `-shm` file (read-modify-write of the index).
2. Never claim interoperability with a live `sqlite3` process. A `-shm` index
   is only taken over when it carries rusty-sqlite's ownership marker; an
   unmarked index is refused for writing even when it matches the log.
3. Document the gap instead of hiding it. Full interop would need an audited
   `unsafe` VFS implementing SQLite's exact byte-range and shared-memory lock
   protocol, or a third-party crate for the same.

## Extending the engine

- **New statement**: add a variant to `ast::Statement`, parse it in
  `parser::parse_statement`, dispatch in `executor::execute_statement`, and
  update `may_write`/`is_transaction_control` (and `params::bind_statement` if
  it can contain parameters).
- **New scalar function**: add an arm to `eval::scalar_function`; also list it
  in `executor::is_scalar_function` so window misuse reports the right error.
- **New aggregate**: teach `eval::is_aggregate` and
  `parser::is_aggregate_function`, add a variant and `step`/`finish` logic in
  `exec::accumulator::Accumulator`, and route it through `executor::aggregate`/
  `aggregate_values` (the vectorized `HashAggregate` reuses `Accumulator`).
- **New window function**: add a `WindowKind`, register it in
  `WINDOW_ONLY_FUNCTIONS`, validate it in `window_kind`, and compute it in
  `WindowRun::compute_partition` (frames via `frame_positions`/`frame_value`).

## C ABI crate

`crates/rusty-sqlite-ffi` exposes the engine through a SQLite-compatible C ABI.
It is a separate crate (not a workspace member) that depends on `rusty-sqlite`
by path and builds as `rlib`, `cdylib` and `staticlib`; the C header is
`include/rusty_sqlite3.h`. It is the only crate in the repository allowed to use
`unsafe` (`unsafe_code = "allow"` there, `forbid` in the engine), and every
unsafe block documents its pointer contract. `src/lib.rs` re-exports the API
implemented across `db.rs` (connections), `stmt.rs` (prepare/step/bind/
columns), `exec.rs`, `func.rs` (function and collation registration),
`value.rs`, `memory.rs`, `backup.rs`, `blob.rs`, `serialize.rs`, `config.rs`,
`hooks.rs`, `thread.rs`, `str.rs`, `util.rs`, `version.rs` and `error.rs`.
Tests are the Rust ABI suites (`ffi_smoke`, `ffi_api`, `ffi_config`,
`ffi_encoding`, `ffi_lifecycle`, `ffi_memory`, `ffi_s55`, `ffi_str`,
`ffi_util`) and a C smoke test (`tests/smoke.c`).

The surface covers all 308 `sqlite3_*` function names declared by the
oracle's `sqlite3.h` (see `docs/functional-parity-report.md`): connections, exec,
prepare/step, bind/column access, the value/result callback surface, backup,
blob I/O, `sqlite3_serialize`/`deserialize`, `sqlite3_db_config`, limits,
interrupt, hooks, thread modes and UTF-16 accessors. Remaining limits: there
is no VFS access surface; registered functions and collations are stored but
cannot be dispatched because the engine has no extension hook; registered
update/commit/rollback/preupdate/WAL hooks are stored but not invoked by the
engine.

## Tests

- **Unit tests** live in `#[cfg(test)] mod tests` inside the storage, SQL and
  exec modules, including `pager/mod.rs`, `pager/cache.rs`, `vfs/locking.rs`,
  `btree.rs`, `record.rs`, `varint.rs`, `wal.rs`, `keyinfo.rs`, `free.rs`,
  `lexer.rs`, `parser.rs`, `eval.rs`, `eval/functions/mod.rs`, `datetime.rs`,
  `accumulator.rs`, `batch.rs`, `vector/filter.rs`, `vector/scan.rs` and
  `executor.rs`.
- **Differential vs. `no rust/sqlite3`**: `tests/sql_differential.rs` compares
  rendered SQL output; `tests/reference_db.rs` reads databases built by the
  oracle; `tests/differential_fuzz.rs` replays seeded random programs through
  both engines.
- **Oracle-backed writes**: `tests/write_path.rs` writes with our engine and
  verifies with `sqlite3`.
- **Topic suites** (`tests/*.rs`): joins, window(_exclude), conflict,
  upsert_edges, triggers(_edges), foreign_keys(_edges), without_rowid, wr_modifiers,
  strict, generated_columns, alter(_edges), autoincrement(_edges), vacuum(_edges),
  wal(_recovery), journal, savepoints, pragmas, keyinfo, encoding(_utf16),
  integrity, params, cli(_script), limit_errors, recursive, primitives, refusals,
  index_probe, btree_model, vector, aggregate_edges, datetime_edges, ddl_errors,
  string_functions, row_values, collation_guards, collation_numbers, attach,
  attach_multi, temp_db, vtab, json_vtab, planner_analyze, planner_eqp,
  planner_join, planner_range, grammar_gaps, memory_db, fixture_db, functions,
  subqueries, parity, locking.
- **Fuzz**: `tests/fuzz.rs` runs seeded random SQL programs and parser token
  soup, checking no panic, `integrity_check` = ok and a matching in-memory
  model; `FUZZ_SEED`/`FUZZ_ROUNDS` widen or narrow a run.
- **sqllogictest**: `tests/sqllogictest.rs` executes `tests/slt/*.test`; the
  official corpus (`scripts/fetch-slt.sh`, `tests/slt/corpus/`) runs only with
  `SLT_CORPUS=1` (lenient) or `SLT_CORPUS_STRICT=1`.

## Roadmap

What is done and what is missing is summarized in [README.md](README.md) and
[docs/functional-parity-report.md](docs/functional-parity-report.md).
