# Roadmap

Remaining work, in rough priority order. Each item was investigated
against the reference SQLite in `no rust/`; the notes record the decisions
worth keeping.

## In progress

Nothing queued here: see the sections below.

## Completed recently

- **Window functions.**

## Queued

- **Correlated subqueries.** Re-execute a subquery per outer row with the
  outer scope chained into `RowContext`, memoized by the outer values it
  references. Needs a `SubqueryHooks` indirection so `eval` can run a
  query, or resolving the subquery per row in the executor. Also:
  multi-column `IN`, compound subqueries (`Query` enum), `EXISTS`
  short-circuit with an injected `LIMIT 1`.
- **ALTER TABLE.** `RENAME TO`, `ADD COLUMN`, `DROP COLUMN`,
  `RENAME COLUMN`. Schema text edits need token spans; ADD COLUMN is a
  text-only change (old rows pad with the default on read); DROP COLUMN
  rewrites every row.
- **Bound parameters.** `?`, `?NNN`, `:name`, `@name`, `$name` with
  SQLite's numbering; bind by substituting literals after parsing.
- **Foreign keys.** Parse and store REFERENCES clauses; enforce when
  `PRAGMA foreign_keys=ON`; end-of-statement checks, deferred checks at
  COMMIT, ON DELETE/UPDATE actions; never create the implicit child index.
- **WAL follow-ups.** `-shm` coordination is refused; WAL writing is
  single-process.

## Known correctness gaps (see COMPAT.md for the full list)

- Triggers that delete or move the row being processed by an outer
  UPDATE/DELETE can leave the loop working from a stale snapshot.
- OLD/NEW substitution loses the column collation, and FROM aliases named
  new/old do not shadow the pseudo-tables.
- WITHOUT ROWID: DML on tables whose primary key is DESC or uses a
  non-BINARY collation is refused; UPDATE rebuilds from the final state, so
  it can accept updates SQLite rejects; repeated PK columns are numbered
  wrongly in `table_info`.
- UNIQUE/PK: a deferred integer PK autoindex is not deduped with a matching
  UNIQUE constraint; WITHOUT ROWID conflict clauses are ignored (RETURNING
  dropped, OR actions and UPSERT not applied); a REPLACE on a NOT NULL column
  does not use its DEFAULT; the rowid allocator can be raised by skipped rows.
- Window functions: `OVER name` with a framed named window is wrongly
  rejected; `group_concat(x, sep)` uses the first frame row's separator;
  `min`/`max` windows ignore argument collation; GROUP BY emits groups in
  first-seen order; a bare column in a grouped query does not follow the
  min/max row.
- ALTER TABLE: name rewriting is token-based, so RENAME COLUMN/TABLE can
  rename same-named columns of other tables in views/triggers (and type,
  collation or constraint names in the table's own SQL); self-references in
  the renamed table's SQL are not updated, nor are other tables' FK
  references; DROP COLUMN dependency checks are table-blind and miss
  table-level FOREIGN KEY clauses and unparseable indexes; ADD COLUMN with a
  CHECK is not validated on an empty table.
- Subqueries: DML still resolves subqueries eagerly, so `UPDATE`/`DELETE`/
  `INSERT`/`RETURNING`/upsert lose result affinity and collation, reject
  matching multi-column `IN`, and cannot correlate; an inlined trivial
  subquery ignores its `COLLATE`/`CAST`; compound and nested subquery results
  lose column metadata; a select alias shadows a real column inside a
  subquery; `1 OR (SELECT 1,2)` stays lazy only on the SELECT path.
- Collations are not applied to GROUP BY, DISTINCT, compound operators or
  executor-level index ordering (KeyInfo is threaded through the b-tree;
  the executor does not build it yet).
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
