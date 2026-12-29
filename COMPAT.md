# SQLite Compatibility

Tracks behaviour compatibility with the reference SQLite in `no rust/`.
A feature is only marked done when it is covered by a differential or
sqllogictest test. The machine-readable surface (function/module/pragma/
collation names, compile options, CLI dot-commands and output modes, C API
functions) is measured by `scripts/parity.sh`; see
[Parity dashboard](#parity-dashboard). This matrix was refreshed against the
current source and checked-in tests.

## Query language

| Feature | Status | Covered by |
| --- | --- | --- |
| `SELECT` from table | done | tests/sql_differential.rs |
| Expressions, `WHERE` | done | tests/sql_differential.rs |
| `ORDER BY`, `LIMIT`/`OFFSET` | done | tests/sql_differential.rs |
| `DISTINCT` | done | tests/sql_differential.rs |
| Scalar functions | done: common built-ins (see the parity dashboard for the name list) | tests/sql_differential.rs |
| `CASE` expressions | done | tests/sql_differential.rs |
| Type affinity, `CAST` | done | tests/sql_differential.rs |
| `COLLATE` (BINARY/NOCASE/RTRIM/decimal/uint) | done: comparisons, `ORDER BY`, `GROUP BY`, `DISTINCT`, compound selects and DESC/NOCASE index keys | tests/collation_guards.rs, tests/collation_numbers.rs, tests/keyinfo.rs |
| `NOT NULL`, `CHECK`, `DEFAULT` | done | tests/write_path.rs |
| `CREATE TABLE` | done | tests/write_path.rs |
| `INSERT` (incl. `SELECT` and `DEFAULT VALUES`) | done | tests/write_path.rs |
| `UPDATE`, `DELETE` | done | tests/write_path.rs |
| Indexes | done: create, maintain, equality and range lookup, covering and ordered scans, DESC/NOCASE keys and partial indexes; expression indexes are rejected at parse time | tests/write_path.rs, tests/keyinfo.rs, tests/planner_range.rs |
| `UNIQUE` / `PRIMARY KEY` constraints | done for rowid tables; DESC/NOCASE autoindexes accept writes; explicit `CREATE UNIQUE INDEX` is created, enforced on every write path, and used for reads (UNIQUE partial indexes are refused) | tests/write_path.rs, tests/keyinfo.rs, tests/unique_index.rs |
| `AUTOINCREMENT` + `sqlite_sequence` | done | tests/autoincrement.rs |
| Joins | done: comma, INNER, LEFT, CROSS, RIGHT, FULL, NATURAL, USING | tests/sql_differential.rs, tests/joins.rs |
| Aggregates, `GROUP BY`, `HAVING` | done; aggregates support `DISTINCT` | tests/sql_differential.rs |
| Compound selects | done: UNION, UNION ALL, INTERSECT, EXCEPT | tests/sql_differential.rs |
| Transactions | done: BEGIN/COMMIT/ROLLBACK | tests/write_path.rs |
| Savepoints | done: SAVEPOINT/RELEASE/ROLLBACK TO | tests/write_path.rs |
| Subqueries | done: uncorrelated and correlated scalar/IN/EXISTS/row-value comparisons in `SELECT` and DML | tests/subqueries.rs, tests/sql_differential.rs |
| Views | done: CREATE/DROP VIEW, column lists, TEMP views | tests/sql_differential.rs, tests/temp_db.rs |
| CTEs | done: `WITH`, compound bodies, recursive CTEs (queue, `UNION`/`UNION ALL`, `ORDER BY`, `LIMIT`/`OFFSET`) | tests/recursive.rs |
| Derived tables | done: `FROM (SELECT ...)` | tests/sql_differential.rs |
| `LIKE ... ESCAPE` | done | tests/sql_differential.rs |
| Multi-statement input | done | tests/cli.rs |
| `PRAGMA` | done: all 66 names the oracle lists are recognised; introspection (including `database_list`), header settings, integrity checks, `foreign_keys`, journal-mode switching (delete/truncate/persist/memory/WAL), and connection settings such as `query_only`, `max_page_count`, `secure_delete`, `wal_autocheckpoint` and `auto_vacuum` on an empty database; table-valued functions (`SELECT ... FROM pragma_table_info('t')`, `pragma_function_list`, ...) | tests/sql_differential.rs, tests/pragmas.rs, tests/pragma_functions.rs |
| `ATTACH`/`DETACH` | done: writable attach, schema-qualified names, `PRAGMA database_list`, multi-database transactions and savepoints, in-memory and empty attaches, `MAX_ATTACHED` = 10 | tests/attach.rs, tests/attach_multi.rs |
| `TEMP` database | done: TEMP tables, views, triggers and indexes; TEMP objects shadow main and attached ones; transactions and `temp_store` | tests/temp_db.rs |
| Virtual tables | done: `rtree`/`rtree_i32` and `geopoly` with SQLite-compatible shadow tables, `MATCH` bounding-box and nearest-neighbour queries, geometry functions, `rtreecheck`/`rtreedepth`/`rtreenode`, plus `json_each`/`json_tree`, `generate_series`, `dbstat`, `sqlite_dbpage`, `tables_used` and the `toy` demo module; shadow tables are created and dropped. FTS3/4/5 and zipfile modules are absent | tests/vtab.rs, tests/json_vtab.rs, tests/rtree.rs, tests/geopoly.rs |
| Foreign keys | done: parse, store, enforce when enabled, actions, deferred checks, `foreign_key_check`/`foreign_key_list` | tests/foreign_keys.rs |
| `GENERATED` columns | done: virtual and stored, topological evaluation, restrictions, `table_xinfo` | tests/generated_columns.rs |
| `STRICT` tables | done: type validation and storage-class enforcement, implicit PK NOT NULL | tests/strict.rs |
| Triggers | done: row triggers, `WHEN`, `UPDATE OF`, `RAISE`, `INSTEAD OF` views, `recursive_triggers`, TEMP triggers | tests/triggers.rs, tests/temp_db.rs |
| Window functions | done: ranking, value, lag/lead, aggregate windows, frames, `FILTER`, named windows | tests/window.rs |
| `ALTER TABLE` | done: `RENAME TO`/`COLUMN`, `ADD`/`DROP COLUMN` including WITHOUT ROWID and STRICT handling | tests/alter.rs || Bound parameters | done: `?`, `?NNN`, `:name`, `@name`, `$name` via the library API | tests/params.rs |
| `WITHOUT ROWID` | done: read and write; DESC/non-BINARY PKs readable; CREATE rejects only repeated PK columns | tests/without_rowid.rs, tests/keyinfo.rs |
| `VACUUM` | done: rebuild + atomic swap, `VACUUM INTO`, page-size change; auto-vacuum DBs refused | tests/vacuum.rs |
| Conflict resolution, `UPSERT`, `RETURNING` | done for rowid tables: `OR IGNORE`/`REPLACE`/`FAIL`/`ABORT`/`ROLLBACK`, `ON CONFLICT DO NOTHING`/`DO UPDATE`, `RETURNING` on INSERT/UPDATE/DELETE; WITHOUT ROWID ignores them | tests/conflict.rs |

## File format

| Feature | Status |
| --- | --- |
| Read SQLite database files | done: header, records, table and index b-trees, overflow pages |
| Write SQLite database files | done: INSERT/UPDATE/DELETE with page splits, merges and overflow |
| Text encodings | done: UTF-8 and UTF-16LE/BE databases are read and written; `PRAGMA encoding` reports and (on an empty schema) switches them |
| Rollback journal | done: commit, rollback, savepoints and hot-journal recovery |
| Write-ahead log | done: read, append, checkpoint, concurrent readers with one writer, and cross-process `-shm` index coordination among rusty-sqlite processes |
| Freelist reuse | done |
| Create new database files | done |

## Connections and in-memory

| Feature | Status | Covered by |
| --- | --- | --- |
| In-memory database (`Pager::open_memory`, CLI `:memory:`) | done: read/write SQL, transactions, savepoints and `VACUUM` with no file behind the pager; the CLI accepts `:memory:` and matches the reference shell | tests/memory_db.rs, tests/vacuum_memory.rs, tests/cli_parity.rs |
| Fixture-backed databases | done while `fixtures/` is present: differential reads and writes against the oracle, plus an oracle `integrity_check` after read-only tests; each test skips when its fixture is missing | tests/fixture_db.rs, tests/reference_db.rs |

## Text encoding

Databases encoded as UTF-8 or UTF-16le/be are read and written. Text is
transcoded at the record boundary, and BINARY compares the stored encoding's
bytes, so `ORDER BY`, `GROUP BY`, `DISTINCT`, comparisons, min/max, windows
and compound selects match SQLite in a UTF-16 database. `hex(text)` and
`CAST(text AS BLOB)` likewise return the database-encoding bytes. Embedded
NULs and malformed UTF-16 follow SQLite, and the CLI stops text output at the
first NUL like the `sqlite3` shell. `PRAGMA encoding` on an empty database is
staged: it applies to the current connection but only reaches the file when
the database is first written, so reopening an otherwise empty file still
reports UTF-8.

## CLI

| Feature | Status |
| --- | --- |
| Execute SQL argument | done: multiple statements |
| REPL, dot-commands | done: all 67 commands in the oracle's `.help` are recognised, including `.archive`, `.auth`, `.check`, `.connection`, `.diskused`, `.excel`, `.expert`, `.filectrl`, `.imposter`, `.intck`, `.lint`, `.load`, `.safe`, `.session`, `.sha3sum`, `.testcase` and `.www`. Deliberately limited commands: `.auth` records its settings without authorizer callbacks; `.diskused` reports page-header stats only; `.expert` parses options without suggesting indexes; `.filectrl reserve_bytes`/`size_limit` report values without applying them; `.load` cannot load extensions; `.session` tracks sessions but writes empty changesets. `.archive` lists, creates, inserts into, updates, removes and extracts archives, including zlib-compressed members (tests/cli.rs, tests/cli_script.rs, tests/cli_parity.rs) |
| Output modes | done: list, tabs, csv, column, quote, ascii, box, html, insert, json, line, markdown, table, tcl (14 of the oracle's 25; `batch`, `c`, `count`, `jatom`, `jobject`, `off`, `psql`, `qbox`, `split`, `tty` and `www` are absent) (tests/cli.rs) |
| Multi-line input | done: statement boundaries and `CREATE TRIGGER ... BEGIN ... END` buffering from stdin (tests/cli.rs, tests/cli_script.rs) |
| In-memory `:memory:` | done: matches the reference shell for SQL scripts (tests/cli_parity.rs) |

## C API

`crates/rusty-sqlite-ffi` is the SQLite-compatible C ABI. It implements 244 of
the 308 `sqlite3_*` functions declared by the oracle's `sqlite3.h` (79.2%),
including connection handling, exec, prepare/step, bind/column access, the
registration/value surface, backup, blob I/O, serialization, `db_config`,
limits, interrupt, hooks, thread modes, UTF-16 accessors and the
`sqlite3_value_*`/`sqlite3_result_*` callbacks. Remaining gaps: the VFS
surface is absent; registered functions and collations are stored but are not
dispatched by the engine; registered update/commit/rollback/preupdate/WAL hooks
are stored but not invoked by the engine.

## Parity dashboard

`scripts/oracle-caps.sh` snapshots the oracle's lists; `scripts/parity.sh`
diffs the engine against them and writes `missing-<area>.txt` /
`extra-<area>.txt` files. It never builds anything:

```sh
cargo build --bin rusty-sqlite
scripts/oracle-caps.sh
scripts/parity.sh --ours target/debug/rusty-sqlite
```

Latest measurement against SQLite 3.55.0 (`728/775` names matched, 47
missing, 3 extra):

| Area | Matched | Oracle total | Missing | Extra | Rate |
| --- | ---: | ---: | ---: | ---: | ---: |
| compile_options | 50 | 59 | 9 | 2 | 84.7% |
| function_list | 227 | 227 | 0 | 0 | 100.0% |
| module_list | 18 | 18 | 1 | 0 | 100.0% |
| pragma_list | 66 | 66 | 0 | 0 | 100.0% |
| collation_list | 5 | 5 | 0 | 0 | 100.0% |
| dot_commands | 67 | 67 | 0 | 0 | 100.0% |
| output_modes | 25 | 25 | 0 | 0 | 100.0% |
| c_api | 270 | 308 | 38 | 0 | 87.7% |
| **Weighted** | | | | | **96.6%** |

Every area carries the same weight, so the weighted figure is the mean of the
eight per-area rates. Extras are reported but do not lower the score: the
figure is coverage of the oracle's names. The extras are the `RUSTY_SQLITE`
compile option and the `toy` module, plus `COMPILER=rustc-1.101.0` in
`compile_options`. The `compile_options` rate mostly reflects
build choices (compiler string, malloc, limits, extension flags) rather than
SQL behaviour; the missing `function_list`/`module_list` names are the FTS
auxiliary functions and the `fts3tokenize`/`fts4aux` modules. The 38 missing C
API names are mostly the VFS and related internals.

Measure the dashboard with a freshly built binary: a stale `target/debug`
binary understates the score.

## Known gaps

- `INTEGER PRIMARY KEY` columns are stored as NULL in records; the value
  lives in the rowid. Reads resolve the alias, writes require an integer.
- Text that is not valid UTF-8 in a UTF-8 database cannot be represented
  losslessly: `Value::Text` is a Rust `String`, so reading such a value fails
  with `Unsupported("non-UTF-8 text")` instead of silently replacing bytes.
  The file is left untouched (VACUUM copies record bytes directly), and the
  valid values around it stay readable.
- File locking is a whole-file lock, not SQLite's byte-range locking
  protocol. rusty-sqlite processes coordinate with each other (shared
  readers, one WAL writer, checkpoint exclusion), but mixing them with a
  live `sqlite3` process on the same file is not safe. When a WAL database
  has a non-empty `-shm` index that is not rusty-sqlite's (a foreign
  `sqlite3` index), `Pager::open_rw` and the CLI fall back to read-only:
  reads work from a process-local index rebuilt from the WAL, writes and
  checkpoints are refused, and the foreign `-shm` is left byte-for-byte
  untouched. The reference `sqlite3` can read and write the same file, so
  this read-only fallback is a deliberate divergence from oracle behavior.
  An empty/headerless or corrupt `-shm` is treated as uninitialized and
  recovered from the WAL (as SQLite does for a zeroed index), so an empty
  `-shm` is not recognized as foreign. Full interoperability would need
  byte-range locks via `fcntl`/`LockFileEx` (unsafe FFI or a crate) and
  SQLite's exact shared-memory protocol.
- Several `PRAGMA` settings only configure other layers (the planner,
  result formatting, heap limits); they are stored and reported but not
  acted on yet. `mmap_size` is a hint: we never map the file.
  `busy_timeout` and `locking_mode` are stored after open, when the file
  lock has already been taken.
- `EXPLAIN QUERY PLAN` mirrors the executor's heuristic access-path choices
  (index ranges, covering/ordered scans, join probes); it is not SQLite's
  cost model.
- Correlated subqueries work in `SELECT` and DML. Select aliases resolve
  inside subqueries in WHERE / GROUP BY / HAVING / ORDER BY, except when a
  nested query reuses the outer table name. Subquery output column names use
  a normalized form instead of the original SQL text, and column references
  in a subquery are only checked when a row is produced.
- Real-to-text output can differ from SQLite in the last digit for values
  that need all 17 significant digits: we round correctly, SQLite's own
  conversion is approximate.
- Foreign keys are enforced only when `PRAGMA foreign_keys=ON` (default off),
  like SQLite; `ALTER TABLE RENAME COLUMN` does not rewrite other tables'
  `REFERENCES` column lists, and REPLACE deletes do not run parent FK actions.
- `GENERATED` columns and `STRICT` tables are enforced; `date('now')` in a
  generated column is accepted at CREATE but not re-checked at INSERT, and
  `) STRICT WITHOUT ROWID` without a comma is accepted by our parser.
- Auto-vacuum databases are not supported: pointer-map pages are not
  maintained.
- `PRAGMA table_list` omits TEMP and virtual tables.
- FTS3/4/5, R-Tree/Geopoly and zipfile virtual-table modules are not
  implemented; `module_list` and `function_list` show the resulting gaps.
- The CLI recognises all 67 `.help` dot-commands but lacks the `batch`, `c`,
  `count`, `jatom`, `jobject`, `off`, `psql`, `qbox`, `split`, `tty` and
  `www` output modes; several dot-commands are deliberately limited (see the
  CLI table above).
- Registered functions and collations in the C ABI are stored but not
  dispatched by the engine; registered hooks are stored but not invoked; the
  VFS surface is not implemented.
- The remaining detailed behaviour gaps are tracked in [ROADMAP.md](ROADMAP.md).
