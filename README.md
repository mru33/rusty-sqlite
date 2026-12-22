# rusty-sqllite

A SQLite-compatible embedded database engine written in Rust.

The goal is file-format and SQL compatibility with SQLite, validated by
differential testing against the official `sqlite3` (kept in `no rust/`).

## Status

Under active development, with SQLite as the executable specification:
features are accepted only when a differential test against the reference
`sqlite3` passes. See [COMPAT.md](COMPAT.md) for the feature matrix and
[ROADMAP.md](ROADMAP.md) for what is left.

## Layout

```
src/
  storage/   pager (rollback journal + WAL), b-tree, records, schema
  sql/       lexer, parser, AST
  exec/      query execution, pragmas, triggers, sequences
  error.rs
  lib.rs
  main.rs    CLI
no rust/     reference SQLite (oracle)
tests/       integration, differential and sqllogictest suites
```

## Build

Requires a recent stable Rust toolchain. The engine has **zero third-party
dependencies**: only the Rust standard library is used, and
`scripts/check-no-deps.sh` enforces it.

```sh
cargo build
cargo test
```

## Usage

```sh
rusty-sqllite <database.db>        # REPL (or run piped input)
rusty-sqllite <database.db> "SQL"  # run one or more statements
```

The REPL accepts SQL and dot-commands: `.tables`, `.schema [name]`,
`.indexes [pattern]`, `.mode list|csv|column|tabs|quote`, `.headers on|off`,
`.read FILE`, `.dump [table]`, `.help`, `.quit`. The database file is
created when it does not exist.

## Development setup

`scripts/` bootstraps the environment in WSL Ubuntu:

```sh
scripts/setup-rust.sh     # rustup toolchain
scripts/setup-linker.sh   # zig cc as linker (no sudo needed)
scripts/fetch-sqlite.sh   # reference SQLite into "no rust/"
scripts/make-fixture.sh   # fixtures/sample.db for manual testing
scripts/bench.sh          # benchmark against the reference SQLite
scripts/fetch-slt.sh      # optional sqllogictest corpus
```

The integration tests use the reference SQLite as an oracle and are
skipped when it is not present.
