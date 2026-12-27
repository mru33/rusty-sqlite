# Roadmap

Living backlog is tracked in `tmp/todos.md` (gitignored working plan) and the measured parity/status docs:

- [COMPAT.md](COMPAT.md) — behaviour matrix and parity dashboard
- [docs/functional-parity-report.md](docs/functional-parity-report.md) — functional-parity estimate and gap plan
- [README.md](README.md) — current name-surface parity and performance baseline

## Current focus

1. **Behavioral parity** (oracle: `./no rust/sqlite3`, SQLite 3.55.0)
   - C API semantic parity (name parity is 100%; behavior still has partial/stub areas)
   - Remaining SQL/engine edge-case gaps (targeted differential tests)
   - Known blocked/needs-care case: alias resolution in WHERE/subquery (`src/exec/query/names.rs`)
2. **WAL interop** (user-approved scope)
   - Byte-range locking interoperable with a live `sqlite3` process
3. **Performance/size** (behavior- and format-compatible only)
   - Reduce allocations/copies and hot-path overhead (see README perf baseline)
   - Never change SQLite file-format compatibility

## Definition of done

A parity claim is backed by differential tests and/or the gate (`scripts/gate.sh`) when parity is actually at 100%.
