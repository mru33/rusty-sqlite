# Functional parity report (rusty-sqlite vs SQLite 3.55.0)

Date: 2026-12-28 (workspace snapshot)
Reference oracle: `./no rust/sqlite3` (SQLite 3.55.0)  
Scope: practical estimate of behavioral parity and a work plan to close gaps, respecting project constraints (no external deps, no `unsafe` in engine; FFI crate is the sanctioned unsafe boundary).

## 1) What we can measure today

| Signal | What it measures | Current result | Notes |
|---|---|---:|---|
| `scripts/parity.sh` | **Name-surface parity** (compile options, function names, modules, pragmas, collations, dot-commands, output modes, C API symbol names). Mean of per-area match rates. | **98.6% weighted (767/775 matched, 8 missing, 2 extra)** | Good for surface area; **not** behavioral correctness. |
| `COMPAT.md` | Coarse feature checklist (done/partial/open) backed by tests named in matrix. | **53 done / 0 partial / 0 open** | Coarse; a "done" row can still have edge-case gaps. |
| Differential tests (`cargo test ...`) | Behavior compared to oracle/reference expectations for covered cases. | Many pass (targeted runs only in this session) | No single aggregated behavioral pass-rate reported. |
| `scripts/gate.sh` | Full parity gate (intended for 100% parity claim). | **Not run** | Project rule: run only when 100% parity is reached; also expensive. |

### Current name-surface breakdown (`scripts/parity.sh`)

| Area | Matched | Total | Missing | Extra | % |
|---|---:|---:|---:|---:|---:|
| compile_options | 53 | 59 | 6 | 1 | 89.8% |
| function_list | 227 | 227 | 0 | 0 | 100.0% |
| module_list | 18 | 18 | 0 | 1 | 100.0% |
| pragma_list | 66 | 66 | 0 | 0 | 100.0% |
| collation_list | 5 | 5 | 0 | 0 | 100.0% |
| dot_commands | 67 | 67 | 0 | 0 | 100.0% |
| output_modes | 25 | 25 | 0 | 0 | 100.0% |
| c_api | 306 | 308 | 2 | 0 | 99.4% |
| **TOTAL** | **767** | **775** | **8** | **2** | **98.6%** |

## 2) Honest behavioral estimate

There is **no proven single behavioral parity percentage** yet. Based on evidence:

- **Surface/name parity:** 98.6% (measured).
- **Coarse feature coverage:** 53/53 matrix rows marked done (coarse).
- **Behavioral parity (estimate, not a gate result):**
  - **Core SQL semantics (covered areas): ~90-95%** confidence for common paths (SELECT/DML/DDL/transactions/indexes/triggers/views/CTEs/window basics/functions), because these have differential tests and active fixes.
  - **Full SQLite behavioral parity including edge cases + C ABI semantics + storage interop: ~80-90%**. Lower because of known gaps and unmeasured long tail.

This is an engineering estimate, not a certification. The only defensible "100%" claim requires a passing parity gate/differential campaign.

## 3) Known gaps (behavioral / functional)

### A. Name-surface gaps that should *not* be "fixed" by lying

Compile options were re-investigated one by one against this engine. Six remain intentionally not reported because they are not truthful for this build; `DIRECT_OVERFLOW_READ` is now implemented and reported.

| Option | Verdict | Evidence / reason |
|---|---|---|
| `COMPILER=gcc-13.3.0` | Absent (not truthful) | The engine is compiled by `rustc`; `build.rs` runs `rustc --version` and sets `COMPILER=rustc-<version>`, which `src/compile_options.rs` reports via `env!("RUSTY_SQLITE_COMPILER")`. Reporting `gcc-13.3.0` would be false. |
| `DIRECT_OVERFLOW_READ` | Reported (implemented) | Equivalent direct overflow reads implemented: `Pager::read_page_prefix_direct` in `src/storage/pager/mod.rs` reads from the database file with `read_page_at` (positioned read) without consulting or populating the page cache when the database is file-backed, the page is uncached, there are no dirty pages, and the page is not in the WAL; it otherwise returns `false` and the cached path is used. `assemble_overflow` in `src/storage/btree.rs` reads overflow pages through it (using the 4-byte next-page slot like SQLite's `SQLITE_DIRECT_OVERFLOW_READ` path) and falls back when fewer than 4 output bytes exist. Covered by `storage::btree::tests::direct_overflow_read_bypasses_the_page_cache`, `storage::btree::tests::dirty_overflow_page_reads_from_the_cache`, `storage::pager::tests::direct_page_read_conditions_match_the_file_state`, and `tests/direct_overflow_read.rs`. |
| `ENABLE_CARRAY` | Absent (not feasible cleanly) | SQLite's `carray` is an eponymous virtual table over C pointers (`sqlite3_value_pointer(argv[0], "carray")` / `"carray-bind"`; amalgamation `carray.c` around lines 239371+). In this engine: `Value` has only `Null/Integer/Real/Text/Blob` (`src/storage/record.rs`); `sqlite3_bind_pointer` in `crates/rusty-sqlite-ffi/src/stmt.rs` stores the pointer side-channel but binds `Value::Null` because the value model has no pointer type; `sqlite3_carray_bind`/`sqlite3_carray_bind_v2` in `crates/rusty-sqlite-ffi/src/compat.rs` return `SQLITE_ERROR`; the vtab registry is a per-thread static Rust list (`static REGISTRY: RefCell<Vec<&'static dyn Module>>` in `src/ext/mod.rs`) and `ensure_builtins` (`src/exec/vtab/mod.rs`) has no carray module. A real implementation needs a pointer-carrying value/runtime subsystem across the engine, not a clean small addition. |
| `ENABLE_EXPLAIN_COMMENTS` | Absent (not applicable) | SQLite stores `zComment` on every `VdbeOp` and prints it in `EXPLAIN` output (`sqlite3VdbeList`; amalgamation lines ~17861 and ~90715-90841). This engine has no VDBE/opcode program: plain `EXPLAIN` returns `Err(Error::Unsupported("EXPLAIN"))` in `src/exec/dispatch.rs`, and `bytecode()` in `src/exec/vtab/bytecode.rs` is a pseudo-plan built from the AST, not VDBE comments. |
| `MALLOC_SOFT_LIMIT=1024` | Absent (not applicable) | SQLite's `SQLITE_MALLOC_SOFT_LIMIT` caps its internal hash-table bucket allocation in `rehash()` (`new_size*sizeof(struct _ht)>SQLITE_MALLOC_SOFT_LIMIT`; amalgamation lines 15426-15431 and 40391-40395). This engine uses Rust standard collections/allocator with no SQLite hash table or allocator soft-limit hook. The FFI `sqlite3_hard_heap_limit64`/`sqlite3_soft_heap_limit64` in `crates/rusty-sqlite-ffi/src/memory.rs` only store advisory atomic values, and `PRAGMA soft_heap_limit`/`hard_heap_limit` in `src/exec/pragma.rs` are documented as no-op storage. |
| `MAX_VDBE_OP=250000000` | Absent (not applicable) | SQLite defines `SQLITE_MAX_VDBE_OP` as the default for `SQLITE_LIMIT_VDBE_OP` and enforces it in `growOpArray()` when the VDBE op array grows (`sqlite3OomFault`/`SQLITE_NOMEM`; amalgamation lines 15004-15006, 89155-89158, 195603). This engine has no VDBE op array or opcode counter; only the `.limit vdbe_op` display/default slot exists in `src/main.rs` (`LIMITS`). |
| `MUTEX_PTHREADS` | Absent (not truthful) | SQLite selects `SQLITE_MUTEX_PTHREADS` for Unix builds and implements `sqlite3_mutex_*` with `pthread_mutex_*` (amalgamation lines 18710-18720 and 31259-31649). This engine's locking uses Rust `std::sync::{Mutex, Condvar}` (`src/storage/vfs/locking.rs`, `crates/rusty-sqlite-ffi/src/thread.rs`), and the build links no pthread mutex symbols. Claiming pthread mutexes would be false. |

`STRICT_SUBTYPE` is implemented and reported by `PRAGMA compile_options`: calling `sqlite3_result_subtype()` from a function not registered with `SQLITE_RESULT_SUBTYPE` raises an error.

C API names missing from the scan (2): `sqlite3_mprintf` and `sqlite3_vmprintf`. Both are exported via the `mprintf_shim!` macro in `crates/rusty-sqlite-ffi/src/str.rs`, which `scripts/parity.sh`'s `fn sqlite3_...` source grep does not match; this is a name-scan limitation, not an absent export.

Extras (non-scoring): `COMPILER=rustc-...` (truthful), `toy` (extra module name).

**Action:** keep truthful. `DIRECT_OVERFLOW_READ` is reported only because the direct file-read path is implemented and tested; the other six stay absent until their real underlying mechanisms exist. Accept the name-surface ceiling unless behavior is truly implemented.

### B. SQL behavior gaps (real)

Known example (confirmed earlier): alias resolution in WHERE/subquery contexts.

- Repro (oracle accepts): `SELECT a AS x FROM t WHERE (SELECT x)=1;` (and `WHERE x=1` alias case)
- rusty-sqlite: `no such column: x`
- Suspected location: `src/exec/query/names.rs` (`resolve_where_aliases` / `alias_captured`)
- Status: **not fixed** (file is explicitly avoid-listed/frequently regressed by agents)

**Action:** fix in `src/exec/query/names.rs` with targeted differential tests; requires careful, minimal change and review.

### C. C API: names complete, behavior partial

`scripts/parity.sh` reports the C API area as 306/308 (99.4%) by symbol name. The two missing names (`sqlite3_mprintf`, `sqlite3_vmprintf`) are exported via the `mprintf_shim!` macro, which the script's source grep does not match. Beyond the name scan, some symbols are compatibility stubs.

Stub/limited surfaces (by design/current state): loadable extensions (`sqlite3_load_extension`, auto-extension), VFS registration/find, snapshot APIs, unlock notify, rtree geometry/query callbacks, carray bind, win32 directory setters, virtual-table helper APIs, `mprintf/vmprintf` limited behavior, etc.

**Action (to improve functional parity):**
1. Inventory each exported C API symbol as `implemented / partial / stub`.
2. Prioritize by real-world usage: lifecycle/prepare/step/bind/column/value/errors (mostly strong), then collations/hooks/backup/blob/serialize, then extension/VFS/snapshot APIs.
3. Add differential C API tests against SQLite 3.55.0 amalgamation for semantics (not just symbol presence).

### D. Storage / interop gaps

- WAL byte-range locking interoperable with a live `sqlite3` process is **not implemented** (documented limitation).
- File-format read/write and core journaling/WAL modes have substantial coverage, but cross-process WAL interop is a known gap.

**Action:** only pursue if required; needs careful design (and likely platform-specific locking work).

### E. Extension / vtab behavior gaps

- Many vtab modules exist (FTS3/4/5, rtree/geopoly, json_each/tree, generate_series, dbstat, dbpage, etc.). Name presence is good; behavioral edge cases may remain.
- `toy` module is an extra name (non-scoring).

**Action:** add oracle differential tests per module edge case; avoid touching avoid-listed vtab internals unless explicitly allowed.

### F. Planner/optimizer / SQL edge-case long tail

Even where matrix rows are "done", SQLite has many edge cases (name resolution, coercion, NULL/affinity corners, trigger/alter rewrite edge cases, schema change semantics, function arg edge behavior). Recent fixes were exactly this class.

**Action:** continue targeted differential tests, but focus on non-avoided files or get explicit permission for core files.

## 4) How to measure behavioral parity better (recommended)

### Quick (safe, repeatable)
```bash
scripts/parity.sh                 # name-surface (measured now)
CARGO_BUILD_JOBS=2 cargo test --test <targeted>   # targeted differential/behavior tests
```

### Better behavioral measurement (to build)
1. **Behavioral SQL differential suite score**: run curated SQL differential tests and report pass/fail/skip count.
2. **C API semantic score**: run FFI tests + add oracle-amalgamation differential tests for key APIs; classify stub vs real.
3. **Gate score**: run `scripts/gate.sh` only when close to 100%; record category pass rates.
4. **Known-gap ledger**: maintain a list of confirmed behavioral mismatches with repro SQL/C API calls, expected oracle result, actual result, file owner.

Suggested metric to publish:
- `Name-surface parity`: 98.6% (measured)
- `Feature-matrix rows`: 53/53 done (coarse)
- `Behavioral differential suites`: X/Y passing (needs aggregation)
- `Known confirmed behavioral gaps`: N (tracked list)

## 5) Prioritized plan to reach higher functional parity

### P0 (truthful / high value)
- Fix confirmed SQL alias-resolution gap (`names.rs`) with differential test. **(blocked by avoid-list policy unless allowed)**
- Keep compile-options truthful; do not fake. `DIRECT_OVERFLOW_READ` is the only one of the seven whose real mechanism now exists; the other six remain absent.

### P1 (C API semantics)
- Add oracle differential tests for C API behavior (not just names) for: errors/reset/finalize/changes/hooks/collation/backup/blob/serialize/stmt metadata.
- Replace stubs with real behavior where feasible (highest-use APIs first).

### P2 (engine edge cases)
- Continue targeted differential fixes in allowed files (CLI/FFI/extensions/metadata). Core parser/exec/storage fixes require relaxing avoid-list.

### P3 (interop / hard limitations)
- WAL live-process byte-range locking interop (large).
- Extension/VFS/snapshot/load_extension full behavior (large; may conflict with no-external-deps / platform constraints).

## 6) Bottom line

rusty-sqlite is **highly compatible on measured surfaces** and has substantial oracle-differential coverage, but it should **not** be claimed as exactly functionally identical to SQLite in every case yet. The main blockers to a credible 100% behavioral claim are: unmeasured behavioral gate pass rate, known SQL edge-case gap(s), partial C API semantics behind some name-complete surfaces, and WAL interop limitations.
