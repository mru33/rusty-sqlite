# Functional parity report (rusty-sqlite vs SQLite 3.55.0)

Date: 2026-12-28 (workspace snapshot)
Reference oracle: `./no rust/sqlite3` (SQLite 3.55.0)  
Scope: practical estimate of behavioral parity and a work plan to close gaps, respecting project constraints (no external deps, no `unsafe` in engine; FFI crate is the sanctioned unsafe boundary).

## 1) What we can measure today

| Signal | What it measures | Current result | Notes |
|---|---|---:|---|
| `scripts/parity.sh` | **Name-surface parity** (compile options, function names, modules, pragmas, collations, dot-commands, output modes, C API symbol names). Mean of per-area match rates. | **98.4% weighted (766/775 matched, 9 missing, 2 extra)** | Good for surface area; **not** behavioral correctness. |
| `COMPAT.md` | Coarse feature checklist (done/partial/open) backed by tests named in matrix. | **53 done / 0 partial / 0 open** | Coarse; a "done" row can still have edge-case gaps. |
| Differential tests (`cargo test ...`) | Behavior compared to oracle/reference expectations for covered cases. | Many pass (targeted runs only in this session) | No single aggregated behavioral pass-rate reported. |
| `scripts/gate.sh` | Full parity gate (intended for 100% parity claim). | **Not run** | Project rule: run only when 100% parity is reached; also expensive. |

### Current name-surface breakdown (`scripts/parity.sh`)

| Area | Matched | Total | Missing | Extra | % |
|---|---:|---:|---:|---:|---:|
| compile_options | 52 | 59 | 7 | 1 | 88.1% |
| function_list | 227 | 227 | 0 | 0 | 100.0% |
| module_list | 18 | 18 | 0 | 1 | 100.0% |
| pragma_list | 66 | 66 | 0 | 0 | 100.0% |
| collation_list | 5 | 5 | 0 | 0 | 100.0% |
| dot_commands | 67 | 67 | 0 | 0 | 100.0% |
| output_modes | 25 | 25 | 0 | 0 | 100.0% |
| c_api | 306 | 308 | 2 | 0 | 99.4% |
| **TOTAL** | **766** | **775** | **9** | **2** | **98.4%** |

## 2) Honest behavioral estimate

There is **no proven single behavioral parity percentage** yet. Based on evidence:

- **Surface/name parity:** 98.4% (measured).
- **Coarse feature coverage:** 53/53 matrix rows marked done (coarse).
- **Behavioral parity (estimate, not a gate result):**
  - **Core SQL semantics (covered areas): ~90-95%** confidence for common paths (SELECT/DML/DDL/transactions/indexes/triggers/views/CTEs/window basics/functions), because these have differential tests and active fixes.
  - **Full SQLite behavioral parity including edge cases + C ABI semantics + storage interop: ~80-90%**. Lower because of known gaps and unmeasured long tail.

This is an engineering estimate, not a certification. The only defensible "100%" claim requires a passing parity gate/differential campaign.

## 3) Known gaps (behavioral / functional)

### A. Name-surface gaps that should *not* be "fixed" by lying

Compile options missing (7) are intentionally not reported because they are not truthful for this engine:

- `COMPILER=gcc-13.3.0` (real compiler is rustc)
- `DIRECT_OVERFLOW_READ` (not implemented)
- `ENABLE_CARRAY` (no working carray vtab; only C API name stubs)
- `ENABLE_EXPLAIN_COMMENTS` (no VDBE bytecode EXPLAIN comments)
- `MALLOC_SOFT_LIMIT=1024` (no SQLite malloc soft limit)
- `MAX_VDBE_OP=250000000` (no VDBE op-count limit)
- `MUTEX_PTHREADS` (Rust/std sync, not pthread mutexes)

`STRICT_SUBTYPE` is implemented and reported by `PRAGMA compile_options`: calling `sqlite3_result_subtype()` from a function not registered with `SQLITE_RESULT_SUBTYPE` raises an error.

C API names missing from the scan (2): `sqlite3_mprintf` and `sqlite3_vmprintf`. Both are exported via the `mprintf_shim!` macro in `crates/rusty-sqlite-ffi/src/str.rs`, which `scripts/parity.sh`'s `fn sqlite3_...` source grep does not match; this is a name-scan limitation, not an absent export.

Extras (non-scoring): `COMPILER=rustc-...` (truthful), `toy` (extra module name).

**Action:** keep truthful. Do not add fake compile options. Accept name-surface ceiling unless behavior is truly implemented.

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
- `Name-surface parity`: 98.4% (measured)
- `Feature-matrix rows`: 53/53 done (coarse)
- `Behavioral differential suites`: X/Y passing (needs aggregation)
- `Known confirmed behavioral gaps`: N (tracked list)

## 5) Prioritized plan to reach higher functional parity

### P0 (truthful / high value)
- Fix confirmed SQL alias-resolution gap (`names.rs`) with differential test. **(blocked by avoid-list policy unless allowed)**
- Keep compile-options truthful; do not fake.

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
