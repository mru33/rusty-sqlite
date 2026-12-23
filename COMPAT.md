# SQLite Compatibility

Tracks behaviour compatibility with the reference SQLite in `no rust/`.
A feature is only marked done when it is covered by a differential or
sqllogictest test. The matrix was refreshed against the current source and
checked-in tests, not a fresh test run.

## Query language

| Feature | Status | Covered by |
| --- | --- | --- |
| `SELECT` from table | done | tests/sql_differential.rs |
| Expressions, `WHERE` | done | tests/sql_differential.rs |
| `ORDER BY`, `LIMIT`/`OFFSET` | done | tests/sql_differential.rs |
| `DISTINCT` | done | tests/sql_differential.rs |
| Scalar functions | done: common built-ins | tests/sql_differential.rs |
| `CASE` expressions | done | tests/sql_differential.rs |
| Type affinity, `CAST` | done | tests/sql_differential.rs |
| `COLLATE` (BINARY/NOCASE/RTRIM) | partial: comparisons, `ORDER BY` and DESC/NOCASE index keys; `GROUP BY`, `DISTINCT` and compound selects still compare as BINARY | tests/sql_differential.rs, tests/keyinfo.rs |
| `NOT NULL`, `CHECK`, `DEFAULT` | done | tests/write_path.rs |
| `CREATE TABLE` | done | tests/write_path.rs |
| `INSERT` (incl. `SELECT` and `DEFAULT VALUES`) | done | tests/write_path.rs |
| `UPDATE`, `DELETE` | done | tests/write_path.rs |
| Indexes | done: create, maintain, equality lookup; DESC/NOCASE keys | tests/write_path.rs, tests/keyinfo.rs |
| `UNIQUE` / `PRIMARY KEY` constraints | done for rowid tables; DESC/NOCASE autoindexes accept writes | tests/write_path.rs, tests/keyinfo.rs |
| `AUTOINCREMENT` + `sqlite_sequence` | done | tests/autoincrement.rs |
| Joins | done: comma, INNER, LEFT, CROSS, RIGHT, FULL, NATURAL, USING | tests/sql_differential.rs, tests/joins.rs |
| Aggregates, `GROUP BY`, `HAVING` | done; aggregates support `DISTINCT` | tests/sql_differential.rs |
| Compound selects | done: UNION, UNION ALL, INTERSECT, EXCEPT | tests/sql_differential.rs |
| Transactions | done: BEGIN/COMMIT/ROLLBACK | tests/write_path.rs |
| Savepoints | done: SAVEPOINT/RELEASE/ROLLBACK TO | tests/write_path.rs |
| Subqueries | done: uncorrelated and correlated scalar/IN/EXISTS/row-value comparisons in `SELECT` and DML | tests/subqueries.rs, tests/sql_differential.rs |
| Views | done: CREATE/DROP VIEW, column lists; `TEMP` views rejected | tests/sql_differential.rs |
| CTEs | done: `WITH`, compound bodies, recursive CTEs (queue, `UNION`/`UNION ALL`, `ORDER BY`, `LIMIT`/`OFFSET`) | tests/recursive.rs |
| Derived tables | done: `FROM (SELECT ...)` | tests/sql_differential.rs |
| `LIKE ... ESCAPE` | done | tests/sql_differential.rs |
| Multi-statement input | done | tests/cli.rs |
| `PRAGMA` | done: introspection (including `database_list`), header settings, integrity checks, `foreign_keys`, journal-mode switching (delete/truncate/persist/memory/WAL), and connection settings such as `query_only`, `max_page_count`, `secure_delete`, `wal_autocheckpoint` and `auto_vacuum` on an empty database | tests/sql_differential.rs, tests/pragmas.rs |
| `ATTACH`/`DETACH` | partial: read-only attach, attached schemas queryable by name and listed by `PRAGMA database_list`; writes to them refused | tests/attach.rs, tests/refusals.rs |
| Foreign keys | done: parse, store, enforce when enabled, actions, deferred checks, `foreign_key_check`/`foreign_key_list` | tests/foreign_keys.rs |
| `GENERATED` columns | done: virtual and stored, topological evaluation, restrictions, `table_xinfo` | tests/generated_columns.rs |
| `STRICT` tables | done: type validation and storage-class enforcement, implicit PK NOT NULL | tests/strict.rs |
| Triggers | done: row triggers, `WHEN`, `UPDATE OF`, `RAISE`, `INSTEAD OF` views, `recursive_triggers`; `TEMP` rejected | tests/triggers.rs |
| Window functions | done: ranking, value, lag/lead, aggregate windows, frames, `FILTER`, named windows | tests/window.rs |
| `ALTER TABLE` | done: `RENAME TO`/`COLUMN`, `ADD`/`DROP COLUMN` (rowid tables) | tests/alter.rs |
| Bound parameters | done: `?`, `?NNN`, `:name`, `@name`, `$name` via the library API | tests/params.rs |
| `WITHOUT ROWID` | done: read and write; DESC/non-BINARY PKs readable; CREATE rejects only repeated PK columns | tests/without_rowid.rs, tests/keyinfo.rs |
| `VACUUM` | done: rebuild + atomic swap, `VACUUM INTO`, page-size change; auto-vacuum DBs refused | tests/vacuum.rs |
| Conflict resolution, `UPSERT`, `RETURNING` | done for rowid tables: `OR IGNORE`/`REPLACE`/`FAIL`/`ABORT`/`ROLLBACK`, `ON CONFLICT DO NOTHING`/`DO UPDATE`, `RETURNING` on INSERT/UPDATE/DELETE; WITHOUT ROWID ignores them | tests/conflict.rs |

## File format

| Feature | Status |
| --- | --- |
| Read SQLite database files | done: header, records, table and index b-trees, overflow pages |
| Write SQLite database files | done: INSERT/UPDATE/DELETE with page splits, merges and overflow |
| Rollback journal | done: commit, rollback, savepoints and hot-journal recovery |
| Write-ahead log | done: read, append, checkpoint, concurrent readers with one writer, and cross-process `-shm` index coordination among rusty-sqlite processes |
| Freelist reuse | done |
| Create new database files | done |

## Connections and in-memory

| Feature | Status | Covered by |
| --- | --- | --- |
| In-memory database (`Pager::open_memory`) | done in the library: read/write SQL, transactions and savepoints with no file behind the pager; `VACUUM` refused; the CLI still rejects `:memory:` | tests/memory_db.rs |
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
  `sqlite3` process on the same file is not safe. We refuse a `-shm` index we
  cannot recognize as ours and matching the log; full interoperability would
  need byte-range locks via `fcntl`/`LockFileEx` (unsafe FFI or a crate) and
  SQLite's exact shared-memory protocol.
- WAL databases can be read and written by us with `-shm` coordination among
  rusty-sqlite processes. `PRAGMA journal_mode` can switch a database into
  and out of WAL, checkpointing on the way out.
- Several `PRAGMA` settings only configure other layers (the planner,
  result formatting, heap limits); they are stored and reported but not
  acted on yet. `mmap_size` is a hint: we never map the file.
  `busy_timeout` and `locking_mode` are stored after open, when the file
  lock has already been taken.
- Index lookups cover equality probes on the first index column; range
  scans and index-ordered results are not planned yet.
- Collations apply to comparisons, `ORDER BY` and DESC/NOCASE index keys,
  not yet to `GROUP BY`, `DISTINCT` or compound set operations.
- Correlated subqueries work in `SELECT` and DML. Select aliases resolve
  inside subqueries in WHERE / GROUP BY / HAVING / ORDER BY, except when a
  nested query reuses the outer table name. Subquery output column names use
  a normalized form instead of the original SQL text, and column references
  in a subquery are only checked when a row is produced.
- Real-to-text output can differ from SQLite in the last digit for values
  that need all 17 significant digits: we round correctly, SQLite's own
  conversion is approximate.
- `TEMP` triggers and views are rejected.
- Foreign keys are enforced only when `PRAGMA foreign_keys=ON` (default off),
  like SQLite; `ALTER TABLE RENAME COLUMN` does not rewrite other tables'
  `REFERENCES` column lists, and REPLACE deletes do not run parent FK actions.
- `GENERATED` columns and `STRICT` tables are enforced; `date('now')` in a
  generated column is accepted at CREATE but not re-checked at INSERT, and
  `) STRICT WITHOUT ROWID` without a comma is accepted by our parser.
- `ATTACH`/`DETACH` and schema-qualified names work read-only: attached
  databases can be queried and appear in `PRAGMA database_list`, but writes
  to them are refused and there are no multi-database transactions.
  `TEMP` tables and partial or expression indexes are not implemented
  (rejected at parse time).
- Auto-vacuum databases are not supported: pointer-map pages are not
  maintained.

## CLI

| Feature | Status |
| --- | --- |
| Execute SQL argument | done: multiple statements |
| REPL, dot-commands | done: `.tables`, `.schema`, `.indexes`, `.headers`, `.mode`, `.explain`, `.read`, `.dump`, `.help`, `.quit` (tests/cli.rs) |
| Output modes | done: list, tabs, csv, column, quote, ascii, box, html, insert, json, line, markdown, table, tcl (tests/cli.rs) |
| Multi-line input | partial: statement boundaries are tested; `CREATE TRIGGER ... BEGIN ... END` buffering is in `sql_complete` with no dedicated test |
