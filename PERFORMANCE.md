# Performance and storage efficiency

A cross-cutting phase: every other phase must ship with measurements, not
assumptions. The reference implementation is the pinned `sqlite3` in
`no rust/`, built by the same compiler settings as ours.

## Ground rules

1. **Same semantics.** Every feature we execute must be executable by the
   reference SQLite, so behaviour can always be diffed against the oracle.
2. **Same file format.** Databases we write stay readable by `sqlite3`
   (`PRAGMA integrity_check` must return `ok`). This rules out a custom
   compressed page format for compatible files.
3. **Measure first.** No optimization lands without a before/after number
   from `scripts/bench.sh` (wall time) or a page-count comparison.

## Where storage can shrink

The page layout is fixed by the format, but the amount of the file we
actually use is ours to decide:

- **Higher page fill.** SQLite balances toward half-full pages. Our
  byte-balanced splits can target ~90% fill, which directly cuts page count
  for the same data.
- **Minimal record widths.** Already done: smallest integer serial type,
  zero-length NULL, no padding.
- **No slack on rewrite.** Pages are rebuilt and defragmented on every
  modification, so freeblocks and fragmentation never accumulate.
- **Reuse before growth.** Freed pages go back to the freelist and are
  reused (done for DROP TABLE).
- **Right-sized overflow thresholds** so large values do not waste the tail
  of a page.

Success metric: `PRAGMA page_count` after loading the same data as SQLite,
per workload (many small rows, wide text, indexed columns).

Measured so far (20,000 rows, 4 KiB pages, same records):

- Sequential inserts: SQLite 133 pages, ours 133 (both near-optimal).
- Random-order inserts: SQLite 147 pages, ours 218.

The random-order gap is the next storage task: SQLite's balancer
redistributes cells across sibling pages, while ours only splits the
overflowing page in half. Sibling redistribution should close most of it.

A greedy "keep the left page as full as possible" split was tried and
rejected: it looks good for appends but produces nearly-empty siblings
under random insertion (1101 pages for the same data).

## Where speed can improve

- **Indexed joins.** Nested loops are O(n*m); probe the right table by
  rowid or index instead. This is the first fix: the benchmark join never
  finished.
- **Predicate pushdown** so filters shrink inputs before joins.
- **Streaming execution** for aggregates instead of materializing rows.
- **Hash grouping** instead of the linear group search (O(n*g) today).
- **No page copies.** The pager cache hands out clones of whole pages; an
  `Rc`-based handle or a borrow-based visitor removes that.
- **Metadata caching.** The schema is re-read for every statement.
- **Fewer allocations** in record decoding and row materialization.

Success metric: wall time relative to `sqlite3` on the benchmark workloads,
reported honestly. SQLite is extraordinarily optimized; the goal is parity
or better on our workloads, with the storage win as the differentiator.

## Benchmark workloads

See `scripts/bench.sh`: aggregate, full scan, unindexed filter, primary-key
range, group by, order by, and a join. Both engines run as separate
processes with the same release settings, so startup cost is included for
both.

## Measured results

100,000-row benchmark table, 4 KiB pages, release builds, same machine
(latest run; wall-clock ratios vary run to run):

| Workload | SQLite | rusty-sqlite |
| --- | --- | --- |
| aggregate count/sum/avg | 17 ms | 57 ms |
| full scan (text column) | 20 ms | 136 ms |
| filter (no index) | 13 ms | 52 ms |
| primary key range | 8 ms | 7 ms |
| group by value % 100 | 27 ms | 59 ms |
| order by text limit 10 | 14 ms | 111 ms |
| join on rowid | 7 ms | 21 ms |

- Primary-key range is at parity or faster (rowid range pushdown into the
  b-tree seek, binary search over cell pointers).
- Join on rowid went from never finishing (nested loop over 100k x 100k)
  to ~3x SQLite after index probing, WHERE pushdown into the first join
  table, and binary-search seeks.
- Group by is ~2x (hashed grouping); the aggregate, filter and scan
  workloads are 3-7x, dominated by row materialization and whole-page
  copies; ORDER BY is the largest remaining gap.
- The remaining items in the hotspot audit (Rc page handles, projected
  decoding, streaming execution, cursor reuse) target these.

## Planned refactors (designed, not yet implemented)

**Zero-copy page handles.** `Pager::read_page` returns a whole-page clone today,
and a cache miss copies the page twice. The plan: `type Page = Rc<Vec<u8>>`,
`read_page -> Page` (a refcount bump on a hit, zero-copy on a miss),
`write_page_owned/shared` so writers insert a new `Rc` and any cursor holding
the old one keeps its snapshot, and savepoints become shallow clones. Expected
win is largest on the join workload (two descents per outer row) and on
savepoint-heavy writes.

**Cursor reuse.** Cursors borrow `&mut Pager` for their whole lifetime, which
prevents reusing a probe cursor while also reading the table. The plan
decouples the cursor from the pager (`next_row(&mut Pager)`, `seek_to`) and
replaces the linear cell scan in `descend_seek` with a binary search.

**Streaming execution.** The executor materializes rows several times per
query. The plan replaces the pipeline with a `RowStream` trait whose `next`
takes `&mut Pager` per call, so a join can hold a left stream open and still
probe the right b-tree. First measurable steps: early-exit `LIMIT` without
ORDER BY/DISTINCT, a single-pass aggregate fold, and a hashed `DISTINCT`.
Expected wins: 2-4x on the aggregate workload, 2-3x on group by, 1.5-3x on the
join, with much lower peak memory.

## Rust practice notes

From a Rust course transcript reviewed for this project, the ideas that
apply here:

- Prefer the type system to comments: newtypes, enums and `Result` instead
  of stringly-typed state (the `TrackingCode` example).
- Make invalid states unrepresentable (status transitions in methods).
- `&str` for reading, owned `String` for keeping.
- Iterators over manual index loops where they express intent; both compile
  to the same code in release builds.
- Generic code is monomorphized, so it is fast but costs compile time and
  binary size; dynamic dispatch trades a table lookup for one copy.
- Measure with a release build; debug builds are unoptimized.
- Zero-cost abstraction means no *runtime* cost, not free: you pay in
  compile time and binary size.
