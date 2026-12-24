# SQLLogicTest suites

`cargo test --test sqllogictest` runs the harness in `tests/sqllogictest.rs`.
It discovers every `*.test` file in this directory (not in `corpus/`).

## Harness semantics

- `query <types> <sort> [label]` converts each value according to the type
  string the way the reference runner does: `I` integer (`sqlite3_column_int64`,
  so `-61.5` becomes `-61` and non-numeric text becomes `0`), `R` real with
  three decimals, `T` text as SQLite renders it. `NULL` always renders as
  `NULL`, regardless of the type character.
- Expected results may be written one space-joined line per row (the older
  hand-written scripts) or one value per line (the official corpus and the
  generated `parity_*.test` files).
- `rowsort`, `valuesort` and `nosort` are supported, as are labels (repeated
  labels must produce identical results), `hash-threshold` and the official
  `N values hashing to MD5` line format (MD5 over each rendered value followed
  by `\n`).
- `skipif`/`onlyif` are evaluated with the engine name `sqlite`.
- `SLT_TRACE=1` prints each record's file, line and SQL before it runs; this
  makes an aborted or hung corpus script easy to identify.
- Each script runs on a worker thread with a 64 MiB stack so deeply nested but
  legal expressions can reach SQLite's expression-depth limit instead of
  overflowing the default test-thread stack.

## Bundled suites (always run)

- The original hand-written scripts (`basic.test`, `joins.test`, ...).
- `parity_*.test`: per-feature suites for the merged lanes:
  - `parity_joins.test`, `parity_window.test`, `parity_triggers.test`,
    `parity_without_rowid.test`, `parity_upsert_returning.test`
  - `parity_collations.test`, `parity_pragmas.test`, `parity_functions.test`,
    `parity_savepoints.test`, `parity_vacuum.test`, `parity_attach.test`
  - `parity_temp.test`, `parity_virtual_tables.test`,
    `parity_encoding_utf16le.test`, `parity_encoding_utf16be.test`,
    `parity_json.test`, `parity_aggregates.test`, `parity_planner.test`

  Their expected results are generated from the reference oracle, not typed by
  hand; see `scripts/gen-slt.sh` below.

The bundled run is strict: any failing record fails `cargo test`.

## The official corpus

`scripts/fetch-slt.sh` downloads the pinned gregrahn/sqllogictest mirror into
`tests/slt/corpus/` (gitignored, ~1 GB). It is only run when asked:

```sh
SLT_CORPUS=1 cargo test --test sqllogictest corpus -- --nocapture
SLT_CORPUS=1 SLT_CORPUS_STRICT=1 cargo test --test sqllogictest corpus -- --nocapture
```

Environment variables:

| variable | meaning |
| --- | --- |
| `SLT_CORPUS=1` | run the corpus (unset/`0`/`false`/`no`/`off` = skip) |
| `SLT_CORPUS_STRICT=1` | turn the lenient report into a failing assertion |
| `SLT_CORPUS_FILTER=<substring>` | only run paths containing the substring |
| `SLT_CORPUS_DONE=<file>` | skip files listed in `<file>`, append each finished file to it |

`SLT_CORPUS_DONE` makes a multi-hour run resumable: after a crash or restart,
point it at the same file and it continues where the previous run stopped.
With `SLT_CORPUS_FILTER` it can also be pointed at one exact file path.

The pinned mirror's scripts create their own schema, and the strict triage
below covers all 622 files. When trying a different corpus or a partial
subset, keep in mind that a script may instead assume a database built by the
mirror's own tooling; "no such table" failures there are a property of the
corpus, not the engine.

## Reproduction of the corpus triage

The checked-in corpus is the pinned commit from `scripts/fetch-slt.sh`.
Each `.test` file was run on its own with `SLT_CORPUS=1 SLT_CORPUS_STRICT=1`
and `SLT_CORPUS_FILTER=<exact relative path>`, which gives every script a
fresh database and captures its full failure list. The triage categories are
documented at the end of this file.

<!-- corpus-triage-start -->
## Official corpus triage (strict)

The triage run used the pinned mirror from `scripts/fetch-slt.sh`
(commit `c93ac416f05635ff5cc490009add936d9753d01d`) and ran each file on its
own with `SLT_CORPUS=1 SLT_CORPUS_STRICT=1` and
`SLT_CORPUS_FILTER=<exact relative path>`, so every script started from a
fresh database. 622 `.test` files are in the corpus.

- **215 files passed** with zero failed records.
- **396 files failed** strict mode.
- Across the 611 complete reports: **5,677,503 records passed**,
  1,479,962 skipped, **160,667 failed**.
- **10 large index files hit the 1200 s per-file timeout**: `tests/slt/corpus/test/index/between/1000/slt_good_0.test`, `tests/slt/corpus/test/index/commute/1000/slt_good_1.test`, `tests/slt/corpus/test/index/commute/1000/slt_good_2.test`, `tests/slt/corpus/test/index/commute/1000/slt_good_3.test`, `tests/slt/corpus/test/index/in/1000/slt_good_0.test`, `tests/slt/corpus/test/index/in/1000/slt_good_1.test`, `tests/slt/corpus/test/index/orderby/100/slt_good_3.test`, `tests/slt/corpus/test/index/orderby/1000/slt_good_0.test`, `tests/slt/corpus/test/index/orderby_nosort/1000/slt_good_0.test`, `tests/slt/corpus/test/index/view/1000/slt_good_0.test`. They are 1000-row index scripts (plus `orderby/100/slt_good_3.test`). Their completed siblings in `test/index/**` only showed the failure categories below; the slowness itself is an engine performance gap on complex queries (for example the 1000-row query at `test/index/between/1000/slt_good_0.test:3692` takes ~4.8 s in release while SQLite takes ~0.04 s).

Every strict-mode failure falls into one of the categories below:

| Failed records | Files | Failure category | Triage |
| ---: | ---: | --- | --- |
| 131,167 | 277 | `near "ALL": syntax error` in aggregate calls | Engine bug — `tests/parity_engine_gaps.rs::aggregate_all_matches_oracle` (SQLite accepts `MIN(ALL x)`, `COUNT(ALL x)`, `AVG(ALL x)` as the default aggregate mode). |
| 28,749 | 124 | `label ... produced a different result than an earlier query` | Engine bug — `composite_index_non_leading_constraints_match_oracle`: constraints on a non-leading column of a composite index probe the leading column (`test/index/**`). |
| 722 | 2 | `query failed: no such column` | Engine bugs — 721 in `test/select5.test` from `three_table_join_with_non_leading_rowid_alias`; 1 in `test/random/groupby/**` from `having_prefers_input_columns_over_select_aliases` (a select alias shadows a column inside `HAVING`). |
| 26 | 4 | `result mismatch` | Engine bug — `having_prefers_input_columns_over_select_aliases` (`test/random/groupby/**`). |
| 3 | 2 | `query failed: no such function` | Engine bug — `having_prefers_input_columns_over_select_aliases`: alias expansion nests an aggregate in `HAVING` (`test/random/groupby/**`). |

`test/select4.test` did not produce a final report. Its first 2063 records
pass when the file is truncated just before the six-table join at line 29268;
that join materializes the full cartesian product and drove the process past
23 GiB RSS until it was killed. This is an engine memory/scalability gap, not
a result mismatch; it is documented here rather than as an ignored test that
would exhaust the test machine.

This triage was run on the final branch (which includes the `CREATE UNIQUE
INDEX` implementation), so no UNIQUE-index failures remain.

No strict-mode failure was a harness failure after the two harness fixes
(type-string value rendering and the 64 MiB worker stack). The 12
`test/evidence` files pass, including `slt_lang_createview.test` now that
main supports TEMP views; `test/random/select` (127 files) and
`test/select1.test`..`select3.test` also pass completely.
<!-- corpus-triage-end -->

## Adding an oracle-backed suite

1. Write a draft under `tmp/slt-drafts/` with the SQL, `statement ok|error`
   records and `query <types> nosort` records. Leave out the `----` expected
   blocks (or leave stale ones in place). Make the type string match the actual
   result columns (use `printf('%.3f', ...)` for REAL values so the oracle and
   harness agree on formatting; avoid empty-string result lines because a blank
   line terminates an SLT record).
2. Generate the expectations with the reference oracle:

   ```sh
   scripts/gen-slt.sh tmp/slt-drafts/foo.test > tests/slt/parity_foo.test
   ```

   The generator keeps one oracle connection for the whole draft (so
   savepoints, transactions, TEMP objects and connection-scoped PRAGMAs
   behave as in the harness) and emits value-major output. Use `nosort` with an
   explicit `ORDER BY`; `rowsort`/`valuesort` are rejected because the
   generator does not reorder.
3. Run `cargo test --test sqllogictest` and fix or drop any record the engine
   fails; a genuine engine bug belongs in `tests/parity_engine_gaps.rs` as an
   ignored oracle-backed repro instead.

## Differential fuzzer

`cargo test --test differential_fuzz` replays random SQL against the oracle
and our engine. It runs a handful of seeds by default; a long sweep is:

```sh
FUZZ_SEED=0x1,0x2,0x3 FUZZ_ROUNDS=500 cargo test --test differential_fuzz -- --nocapture
```

`FUZZ_SEED` is a comma-separated list (decimal or `0x` hex) and `FUZZ_ROUNDS`
is the statements per program. A mismatch prints the seed and the full
statement log so it can be replayed verbatim.

The generated surface covers joins, CTEs, windows, upserts, triggers, views,
savepoints, `WITHOUT ROWID`, bound parameters, and the newer lanes: TEMP
tables, an attached in-memory database (`ATTACH ':memory:' AS aux`), UTF-16le
and UTF-16be databases, index/range/covering plans with `ANALYZE`, virtual
tables (`generate_series`, `json_each`, `json_tree`), `FILTER` and ordered
aggregates (`group_concat`, `string_agg`, `json_group_array`, `median`,
`percentile*`), JSON arrow operators and JSON functions, explicit collations
(`NOCASE`, `RTRIM`, `BINARY`, `decimal`, `uint`) and introspective PRAGMAs.

## Known engine gaps found here

Repros live in `tests/parity_engine_gaps.rs`. Run them with:

```sh
cargo test --test parity_engine_gaps -- --ignored --nocapture
```

The `RETURNING` on `WITHOUT ROWID`, `CREATE UNIQUE INDEX`, `SAVEPOINT outer`
and `j.key` repros are now unignored because main fixed them; they stay as
regression guards. The still-ignored gaps are:

- `composite_index_non_leading_constraints_match_oracle`: constraints on a
  non-leading column of a composite index probe the leading column.
- `temp_ctas_from_main_table_matches_oracle`: `CREATE TEMP TABLE ... AS
  SELECT ... FROM main_table` resolves the source in the temp schema only.
- `generate_series_hidden_columns_match_oracle`: the hidden `start` column
  follows the current value instead of the original start argument.
- `json_each_accepts_jsonb_input`: `json_each`/`json_tree` return no rows for
  JSONB blobs.
- `json_path_append_index_matches_oracle`: JSON path `$[#]` is rejected.
- `aggregate_order_by_over_table_matches_oracle`: `group_concat` and
  `json_group_array` ignore `ORDER BY` when scanning a table directly (the
  same query over a subquery sorts correctly).
- `temp_table_info_matches_oracle`: `PRAGMA table_info`/`table_xinfo` ignore
  the temp schema and do not honor temp shadowing.
- `aggregate_all_matches_oracle`: aggregate `ALL` (`MIN(ALL x)`) is a syntax
  error.
- `having_prefers_input_columns_over_select_aliases`: `HAVING` resolves a
  select alias before an input column with the same name (which can also turn
  a legitimate aggregate into a nested aggregate error).
- `three_table_join_with_non_leading_rowid_alias`: a join condition between a
  non-leading table's `INTEGER PRIMARY KEY` and a later table's column reports
  the later column as missing.
- `correlated_table_valued_function_matches_oracle`: table-valued function
  arguments cannot reference columns of earlier FROM items.
- `analyze_utf16_matches_oracle`: `ANALYZE` writes a UTF-8 `sqlite_stat1`
  schema row into UTF-16 databases.
