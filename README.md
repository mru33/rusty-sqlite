# rusty-sqlite

A SQLite-compatible embedded database engine written in Rust.

The goal is file-format and SQL compatibility with SQLite, validated by
differential testing against the official `sqlite3` (kept in `no rust/`).

## Status

Early development. See [COMPAT.md](COMPAT.md) for the feature matrix.

## Layout

```
src/
  storage/   pager, b-tree, records, schema
  sql/       lexer, parser, AST
  exec/      query execution
  error.rs
  lib.rs
  main.rs    CLI
no rust/     reference SQLite (oracle)
tests/       integration and differential tests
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
rusty-sqlite <database.db>          # list tables
rusty-sqlite <database.db> <table>  # dump rows as pipe-separated values
```

## Development setup

`scripts/` bootstraps the environment in WSL Ubuntu:

```sh
scripts/setup-rust.sh     # rustup toolchain
scripts/setup-linker.sh   # zig cc as linker (no sudo needed)
scripts/fetch-sqlite.sh   # reference SQLite into "no rust/"
scripts/make-fixture.sh   # fixtures/sample.db for manual testing
```

The integration tests in `tests/reference_db.rs` use the reference SQLite
as an oracle and are skipped when it is not present.
