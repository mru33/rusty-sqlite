# Roadmap

Remaining work, in rough priority order. Each item was investigated
against the reference SQLite in `no rust/`; the notes record the decisions
worth keeping.

## In progress

- **Window functions.** `Expr::Window { function, filter, window }`,
  `WindowSpec { base, partition_by, order_by, frame }`, frame units
  ROWS/RANGE/GROUPS with EXCLUDE, `WINDOW` clause. Computed after
  grouping/HAVING and before ORDER BY/LIMIT over an intermediate
  `EvalRow` list. Ranking/value/lag-lead functions plus aggregate windows.

## Queued

- **Correlated subqueries.** Re-execute a subquery per outer row with the
  outer scope chained into `RowContext`, memoized by the outer values it
  references. Needs a `SubqueryHooks` indirection so `eval` can run a
  query, or resolving the subquery per row in the executor. Also:
  multi-column `IN`, compound subqueries (`Query` enum), `EXISTS`
  short-circuit with an injected `LIMIT 1`.
- **VACUUM.** Rebuild into a temp file, then atomically swap. Physical
  b-tree copy preserves arbitrary indexes and WITHOUT ROWID tables.
  Rowids renumber for tables without INTEGER PRIMARY KEY. Header
  settings (user_version, application id, page size pending) are carried
  over. Auto-vacuum databases are refused until pointer maps exist.
- **ALTER TABLE.** `RENAME TO`, `ADD COLUMN`, `DROP COLUMN`,
  `RENAME COLUMN`. Schema text edits need token spans; ADD COLUMN is a
  text-only change (old rows pad with the default on read); DROP COLUMN
  rewrites every row.
- **Bound parameters.** `?`, `?NNN`, `:name`, `@name`, `$name` with
  SQLite's numbering; bind by substituting literals after parsing.
- **Foreign keys.** Parse and store REFERENCES clauses; enforce when
  `PRAGMA foreign_keys=ON`; end-of-statement checks, deferred checks at
  COMMIT, ON DELETE/UPDATE actions; never create the implicit child index.
- **Date/time functions.** `date/time/datetime/julianday/unixepoch/strftime`
  with modifiers, Julian-day milliseconds, Hinnant's civil-date
  algorithms (no chrono).
- **WAL follow-ups.** `-shm` coordination is refused; WAL writing is
  single-process; `PRAGMA wal_checkpoint` is not wired up.

## Known correctness gaps (see COMPAT.md for the full list)

- Triggers that delete or move the row being processed by an outer
  UPDATE/DELETE can leave the loop working from a stale snapshot.
- OLD/NEW substitution loses the column collation.
- Index keys that overflow compare by their local prefix in the b-tree
  writer, and deleting an entry that lives in an index interior cell is
  not supported.
- Collations are not applied to GROUP BY, DISTINCT, compound operators
  or index ordering.
- Real output can differ from SQLite in the last digit for values that
  need all 17 significant digits.

## Performance (see PERFORMANCE.md)

Measured on the 100k-row benchmark: primary-key range is at parity or
faster; scans, aggregates and filters are 2-5x slower; joins ~7x.

Next steps, in order:
1. `Rc<Vec<u8>>` page handles (removes whole-page clones).
2. Cursors that do not borrow the pager for their lifetime, plus
   `seek_to` cursor reuse and binary search over cell pointers.
3. Streaming execution (`RowStream` whose `next` takes `&mut Pager`),
   single-pass aggregates, hashed DISTINCT.
4. Projected record decoding, schema caching.
