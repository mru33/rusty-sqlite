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

Measured so far (20,000 rows `(id INTEGER PRIMARY KEY, a TEXT, b INTEGER)`
inserted in a deterministic shuffled order, 4 KiB pages):

- SQLite 108 pages, ours 109 (about 1% larger); the oracle reports
  `integrity_check` ok on our file.

Sibling redistribution is in place, so the old random-order gap is closed;
only a small difference remains, and it varies with the data distribution.

## Where speed can improve

- **Streaming execution** for aggregates instead of materializing rows.
- **ORDER BY / sorting** and the **join + group by** pipeline: the largest
  measured gaps; top-N and index-ordered results are in place, but the general
  sort still materializes and compares whole rows.
- **Row materialization** dominates the scan, filter and aggregate workloads.
- **No page copies.** The pager cache stores `Rc<Vec<u8>>` and savepoints
  share those `Rc`s, but `Pager::read_page` still clones the page into a
  `Vec<u8>` for callers; returning the `Rc` or lending a slice removes that
  copy.
- **Metadata caching.** The schema is re-read for every statement.
- **Fewer allocations** in record decoding and row materialization.

Success metric: wall time relative to `sqlite3` on the benchmark workloads,
reported honestly. SQLite is extraordinarily optimized; the goal is parity
or better on our workloads, with storage efficiency tracked alongside.

## Benchmark workloads

See `scripts/bench.sh`: aggregate, full scan, unindexed filter, primary-key
range, group by, order by, and a join. Both engines run as separate
processes with the same release settings, so startup cost is included for
both.

## Measured results

100,000-row benchmark table, 4 KiB pages, release builds, same machine
(representative run; wall-clock times and ratios vary with machine load):

| Workload | SQLite | rusty-sqlite |
| --- | --- | --- |
| aggregate count/sum/avg | 30 ms | 107 ms |
| full scan (text column) | 39 ms | 134 ms |
| filter (no index) | 23 ms | 91 ms |
| primary key range | 11 ms | 13 ms |
| group by value % 100 | 63 ms | 267 ms |
| order by text limit 10 | 36 ms | 235 ms |
| join on rowid | 17 ms | 123 ms |
| 4-aggregate group by | 79 ms | 492 ms |
| join + group by | 33 ms | 715 ms |
| wide filter + aggregate | 25 ms | 218 ms |
| order by offset | 107 ms | 281 ms |

- Primary-key range is at parity (11 vs 13 ms; rowid range pushdown into the
  b-tree seek, binary search over cell pointers).
- Join on rowid is ~7x SQLite (17 vs 123 ms) even with index probing, WHERE
  pushdown into the first join table and binary-search seeks; join + group by
  is the largest ratio (33 vs 715 ms).
- Group by is ~4x (63 vs 267 ms; hashed grouping), the aggregate, filter and
  scan workloads are 3-4x, and ORDER BY is ~6.5x for text limit 10
  (36 vs 235 ms). These are dominated by row materialization and whole-page
  copies.
- The remaining items in the hotspot audit (Rc page handles, projected
  decoding, streaming execution, cursor reuse) target these.

## Planned refactors (designed, not yet implemented)

**Zero-copy page handles.** The cache already holds `Rc<Vec<u8>>` and
savepoint snapshots clone the map of `Rc`s, but `Pager::read_page` returns
`Vec<u8>` and clones the page on every hit (a miss also copies before caching).
The plan: `type Page = Rc<Vec<u8>>`, `read_page -> Page` (a refcount bump on a
hit, zero-copy on a miss), and `write_page_owned`/`write_page_shared` so
writers insert a new `Rc` and any cursor holding the old one keeps its
snapshot. Expected win is largest on the join workload (two descents per outer
row).

**Cursor reuse.** Cursors borrow `&mut Pager` for their whole lifetime, which
prevents reusing a probe cursor while also reading the table; the b-tree seek
already uses binary search over cell pointers (`find_cell`). The plan decouples
the cursor from the pager (`next_row(&mut Pager)`, `seek_to`) so a single probe
cursor can be reused.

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
