# Performance and storage

Current measured baseline lives in [README.md](README.md#performance-baseline) (bench command + numbers). Re-run and update README after meaningful changes.

## Rules

1. **Same semantics.** Optimizations must not change observable SQL/C API behavior (oracle differential tests still pass).
2. **Same file format.** Databases must remain SQLite-compatible (`PRAGMA integrity_check=ok`, readable by `sqlite3`).
3. **Measure first.** No optimization lands without a before/after number.

## Commands

```bash
CARGO_BUILD_JOBS=2 bash scripts/bench.sh
scripts/parity.sh
CARGO_BUILD_JOBS=2 cargo test --test <targeted_differential_test>
```

## Baseline snapshot (2026-12-27)

- Storage (100k-row bench table): same as oracle in this case (530 pages, 4096 page size, 2,170,880 B).
- Runtime: rusty-sqlite is slower than oracle on scan/group/order/join workloads; see README table for exact numbers.

Actionable performance TODOs are tracked in `tmp/todos.md` (gitignored).
