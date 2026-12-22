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
| Scalar functions | done | tests/sql_differential.rs |
| `CASE` expressions | done | tests/sql_differential.rs |
| Type affinity, `CAST` | done | tests/sql_differential.rs |
| `NOT NULL`, `CHECK`, `DEFAULT` | done | tests/write_path.rs |
| `CREATE TABLE` | done | tests/write_path.rs |
| `INSERT` | done | tests/write_path.rs |
| `UPDATE`, `DELETE` | done | tests/write_path.rs |
| Indexes | done: create, maintain, equality lookup | tests/write_path.rs |
| Joins | done: comma, INNER, LEFT, CROSS | tests/sql_differential.rs |
| Aggregates, `GROUP BY` | done: aggregates, GROUP BY, HAVING, DISTINCT | tests/sql_differential.rs |
| Scalar functions | done: common built-ins | tests/sql_differential.rs |
| Compound selects | done: UNION, UNION ALL, INTERSECT, EXCEPT | tests/sql_differential.rs |
| Transactions | done: BEGIN/COMMIT/ROLLBACK | tests/write_path.rs |
| Savepoints | done: SAVEPOINT/RELEASE/ROLLBACK TO | tests/write_path.rs |
| Subqueries | done: uncorrelated scalar, IN, EXISTS | tests/sql_differential.rs |
| Collations | partial: BINARY/NOCASE/RTRIM in comparisons and ORDER BY | tests/sql_differential.rs | |
| WAL | planned | |

## File format

| Feature | Status |
| --- | --- |
| Read SQLite database files | done: header, records, table b-trees, overflow pages |
| Write SQLite database files | done: INSERT with page splits and overflow |
| Rollback journal | done: commit, rollback and hot-journal recovery |
| Write-ahead log | partial: WAL databases are read (committed frames); writing is refused |

## Known gaps

- `INTEGER PRIMARY KEY` columns are stored as NULL in records; the value
  lives in the rowid. Reads resolve the alias, writes require an integer
  value for it.
- Column affinity is not applied yet, so an integral REAL such as `2.0`
  prints as `2`.
- Only UTF-8 databases and table b-trees are supported so far; index
  b-trees are not traversed or maintained, so INSERT does not update
  indexes (create indexes after loading data for now).
- File locking is a whole-file lock, not SQLite's byte-range locking
  protocol, so mixing our writers with `sqlite3` processes is not yet safe.
- UNIQUE indexes and automatic indexes (from UNIQUE or non-integer
  PRIMARY KEY constraints) are rejected for writes.
- Index lookups cover only equality probes on the first index column;
  range scans and index-ordered results are not planned yet.
- `DROP INDEX` is not implemented; `DROP TABLE` frees its indexes.
- Subqueries, `COLLATE` (NOCASE/RTRIM), savepoints and WITHOUT ROWID
  tables are not implemented yet.
- Collations apply to comparisons and ORDER BY, not yet to GROUP BY,
  DISTINCT, compound set operations or index ordering. Indexes on
  non-BINARY collations are refused for writes and ignored for reads.
- WAL-mode databases: committed WAL frames are read; writing to a database
  with a write-ahead log is refused until WAL writing is implemented.
- `UNIQUE` / non-integer `PRIMARY KEY` constraints are not enforced, and
  `AUTOINCREMENT` is not maintained; `WITHOUT ROWID` tables are rejected.
- Correlated subqueries are not supported; they fail (or, when names
  shadow, can resolve differently).
- Real-to-text output can differ from SQLite in the last digit for values
  that need all 17 significant digits: we round correctly, SQLite's own
  conversion is approximate.
- The freelist is not reused; pages freed by future DELETE/DROP will need it.

## CLI

| Feature | Status |
| --- | --- |
| Execute SQL argument | done |
| REPL, dot-commands | done: `.tables`, `.schema`, `.indexes`, `.headers`, `.help`, `.quit` |
| `.mode` output formats | planned |
