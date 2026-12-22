# SQLite Compatibility

Tracks behaviour compatibility with the reference SQLite in `no rust/`.
A feature is only marked done when it is covered by a differential or
sqllogictest test.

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
| `COLLATE` (BINARY/NOCASE/RTRIM) | partial: comparisons and ORDER BY | tests/sql_differential.rs |
| `NOT NULL`, `CHECK`, `DEFAULT` | done | tests/write_path.rs |
| `CREATE TABLE` | done | tests/write_path.rs |
| `INSERT` (incl. `SELECT` and `DEFAULT VALUES`) | done | tests/write_path.rs |
| `UPDATE`, `DELETE` | done | tests/write_path.rs |
| Indexes | done: create, maintain, equality lookup | tests/write_path.rs |
| `UNIQUE` / `PRIMARY KEY` constraints | done for rowid tables; DESC/NOCASE autoindexes refuse writes | tests/write_path.rs |
| `AUTOINCREMENT` + `sqlite_sequence` | done | tests/autoincrement.rs |
| Joins | done: comma, INNER, LEFT, CROSS | tests/sql_differential.rs |
| Aggregates, `GROUP BY`, `HAVING` | done; aggregates support `DISTINCT` | tests/sql_differential.rs |
| Compound selects | done: UNION, UNION ALL, INTERSECT, EXCEPT | tests/sql_differential.rs |
| Transactions | done: BEGIN/COMMIT/ROLLBACK | tests/write_path.rs |
| Savepoints | done: SAVEPOINT/RELEASE/ROLLBACK TO | tests/write_path.rs |
| Subqueries | done: uncorrelated scalar, IN, EXISTS; correlated planned | tests/sql_differential.rs |
| Views | done: CREATE/DROP VIEW, column lists | tests/sql_differential.rs |
| CTEs | done: non-recursive `WITH`; `RECURSIVE` rejected | tests/sql_differential.rs |
| Derived tables | done: `FROM (SELECT ...)` | tests/sql_differential.rs |
| `LIKE ... ESCAPE` | done | tests/sql_differential.rs |
| Multi-statement input | done | tests/cli.rs |
| `PRAGMA` | done: introspection, header settings, integrity checks | tests/sql_differential.rs |
| Triggers | done: row triggers, `WHEN`, `UPDATE OF`, `RAISE`, `INSTEAD OF` views, `recursive_triggers`; `TEMP` rejected | tests/triggers.rs |
| Window functions | done: ranking, value, lag/lead, aggregate windows, frames, `FILTER`, named windows | tests/window.rs |
| `ALTER TABLE` | done: `RENAME TO`/`COLUMN`, `ADD`/`DROP COLUMN` (rowid tables) | tests/alter.rs |
| Bound parameters | planned | |
| `WITHOUT ROWID` | done: read and write; DESC/non-BINARY PKs readable, CREATE rejected | tests/without_rowid.rs |
| `VACUUM` | done: rebuild + atomic swap, `VACUUM INTO`, page-size change; auto-vacuum DBs refused | tests/vacuum.rs |
| `JOIN` forms beyond LEFT/INNER/CROSS | planned: RIGHT/FULL/NATURAL | |

## File format

| Feature | Status |
| --- | --- |
| Read SQLite database files | done: header, records, table and index b-trees, overflow pages |
| Write SQLite database files | done: INSERT/UPDATE/DELETE with page splits, merges and overflow |
| Rollback journal | done: commit, rollback, savepoints and hot-journal recovery |
| Write-ahead log | done: read, append, checkpoint (single process); `-shm` coordination refused |
| Freelist reuse | done |
| Create new database files | done |

## Known gaps

- `INTEGER PRIMARY KEY` columns are stored as NULL in records; the value
  lives in the rowid. Reads resolve the alias, writes require an integer.
- Only UTF-8 databases are supported; other encodings are not decoded.
- File locking is a whole-file lock, not SQLite's byte-range locking
  protocol, so mixing our writers with `sqlite3` processes is not safe.
- WAL databases can be read and written by us when no `-shm` file exists;
  we never maintain the WAL-index.
- Index lookups cover equality probes on the first index column; range
  scans and index-ordered results are not planned yet.
- Collations apply to comparisons and ORDER BY, not yet to GROUP BY,
  DISTINCT, compound set operations or index ordering. Indexes on
  non-BINARY collations are refused for writes and ignored for reads.
- Correlated subqueries are not supported; they fail (or, when names
  shadow, can resolve differently).
- Real-to-text output can differ from SQLite in the last digit for values
  that need all 17 significant digits: we round correctly, SQLite's own
  conversion is approximate.
- Bound parameters are not implemented yet.
- `TEMP`/`TEMPORARY` triggers are rejected. The CLI's line buffering does
  not track `BEGIN ... END` trigger bodies, so a multi-line trigger is best
  sent as one SQL argument (a single-line trigger works in the REPL).
- Auto-vacuum databases are not supported: pointer-map pages are not
  maintained.

## CLI

| Feature | Status |
| --- | --- |
| Execute SQL argument | done: multiple statements |
| REPL, dot-commands | done: `.tables`, `.schema`, `.indexes`, `.headers`, `.mode`, `.read`, `.dump`, `.help`, `.quit` |
| Output modes | done: list, tabs, csv, column, quote |
