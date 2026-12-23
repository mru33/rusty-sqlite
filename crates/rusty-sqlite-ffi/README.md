# rusty-sqlite-ffi

The SQLite-compatible C ABI for the `rusty-sqlite` engine. This is the only
crate in the repository allowed to use `unsafe`; the core crate keeps
`unsafe_code = "forbid"`. Every unsafe block is justified in a `SAFETY`
comment and every exported function documents its pointer contract.

Tasks: **S1-CAP-1** (scaffold), **S2-CAP-1** (exec, remaining bind/column
variants, user-function/collation registration, change counters) and
**S5-CAP-1** (backup, blob I/O, serialize/deserialize, configuration, limits,
interrupt, busy handler, hooks, thread modes and UTF-16 variants).

## Implemented surface

Connections:

- `sqlite3_open`, `sqlite3_open_v2`, `sqlite3_close`
- `sqlite3_errmsg`, `sqlite3_errstr`, `sqlite3_errcode`,
  `sqlite3_extended_errcode`
- `sqlite3_changes`, `sqlite3_changes64`, `sqlite3_total_changes`,
  `sqlite3_total_changes64`, `sqlite3_last_insert_rowid`,
  `sqlite3_set_last_insert_rowid`, `sqlite3_busy_timeout`

Execution:

- `sqlite3_exec` with the row callback, multi-statement input, `errmsg`
  output and `SQLITE_ABORT` on callback abort
- `sqlite3_free` for the strings this crate hands out

Statements:

- `sqlite3_prepare_v2`, `sqlite3_step`, `sqlite3_finalize`, `sqlite3_reset`
- `sqlite3_sql`, `sqlite3_expanded_sql`, `sqlite3_data_count`

Columns:

- `sqlite3_column_count`, `sqlite3_column_name`, `sqlite3_column_type`
- `sqlite3_column_text`, `sqlite3_column_blob`, `sqlite3_column_bytes`
- `sqlite3_column_int`, `sqlite3_column_int64`, `sqlite3_column_double`
- `sqlite3_column_value`, `sqlite3_column_decltype`,
  `sqlite3_column_database_name`, `sqlite3_column_table_name`,
  `sqlite3_column_origin_name`

Bindings:

- `sqlite3_bind_null`, `sqlite3_bind_int`, `sqlite3_bind_int64`,
  `sqlite3_bind_double`, `sqlite3_bind_text`, `sqlite3_bind_text64`,
  `sqlite3_bind_blob`, `sqlite3_bind_blob64`, `sqlite3_bind_zeroblob`,
  `sqlite3_bind_zeroblob64`, `sqlite3_bind_value`
- `sqlite3_bind_parameter_count`, `sqlite3_bind_parameter_index`,
  `sqlite3_bind_parameter_name`, `sqlite3_clear_bindings`

Callbacks and registration:

- `sqlite3_create_function`, `sqlite3_create_function_v2`
- `sqlite3_create_collation`, `sqlite3_create_collation_v2`
- `sqlite3_value_type`, `sqlite3_value_numeric_type`, `sqlite3_value_int`,
  `sqlite3_value_int64`, `sqlite3_value_double`, `sqlite3_value_text`,
  `sqlite3_value_blob`, `sqlite3_value_bytes`, `sqlite3_value_pointer`,
  `sqlite3_value_subtype`, `sqlite3_value_dup`, `sqlite3_value_free`
- `sqlite3_result_null`, `sqlite3_result_int`, `sqlite3_result_int64`,
  `sqlite3_result_double`, `sqlite3_result_text`, `sqlite3_result_text64`,
  `sqlite3_result_blob`, `sqlite3_result_blob64`, `sqlite3_result_zeroblob`,
  `sqlite3_result_zeroblob64`, `sqlite3_result_value`,
  `sqlite3_result_error`, `sqlite3_result_error_code`,
  `sqlite3_result_error_nomem`, `sqlite3_result_error_toobig`,
  `sqlite3_result_subtype`, `sqlite3_result_pointer`
- `sqlite3_aggregate_context`, `sqlite3_user_data`,
  `sqlite3_context_db_handle`

S5-CAP-1 additions:

- Memory: `sqlite3_malloc`, `sqlite3_malloc64`, `sqlite3_realloc`,
  `sqlite3_realloc64`, `sqlite3_msize` (all released with `sqlite3_free`)
- Backup: `sqlite3_backup_init`, `sqlite3_backup_step`, `sqlite3_backup_finish`,
  `sqlite3_backup_remaining`, `sqlite3_backup_pagecount` (a real page copy
  through the pager)
- Blob I/O: `sqlite3_blob_open`, `sqlite3_blob_read`, `sqlite3_blob_write`,
  `sqlite3_blob_bytes`, `sqlite3_blob_close`, `sqlite3_blob_reopen`
- Images: `sqlite3_serialize`, `sqlite3_deserialize`
- Configuration: `sqlite3_db_config`, `sqlite3_limit`, `sqlite3_interrupt`,
  `sqlite3_busy_handler`, `sqlite3_busy_timeout`, `sqlite3_extended_result_codes`,
  `sqlite3_db_readonly`, `sqlite3_db_filename`, `sqlite3_system_errno`,
  `sqlite3_error_offset`
- UTF-16: `sqlite3_bind_text16`, `sqlite3_column_text16`,
  `sqlite3_column_name16`, `sqlite3_column_bytes16`, `sqlite3_value_text16`,
  `sqlite3_value_text16le`, `sqlite3_value_text16be`, `sqlite3_value_bytes16`,
  `sqlite3_result_text16`, `sqlite3_result_text16le`,
  `sqlite3_result_text16be`
- Pointer binding: `sqlite3_bind_pointer` (`sqlite3_result_pointer` already
  existed)
- Hooks: `sqlite3_update_hook`, `sqlite3_commit_hook`, `sqlite3_rollback_hook`,
  `sqlite3_wal_hook`, `sqlite3_preupdate_hook`, `sqlite3_wal_autocheckpoint`,
  `sqlite3_wal_checkpoint`, `sqlite3_wal_checkpoint_v2`
- Threading: `sqlite3_threadsafe`, `sqlite3_config`, `sqlite3_initialize`,
  `sqlite3_shutdown`, `sqlite3_os_init`, `sqlite3_os_end`, the
  `sqlite3_mutex_*` family and `sqlite3_db_mutex`
- Identity: `sqlite3_libversion`, `sqlite3_libversion_number`,
  `sqlite3_sourceid`, `sqlite3_compileoption_used`, `sqlite3_compileoption_get`

The header is [`include/rusty_sqlite3.h`](include/rusty_sqlite3.h).

## Known limitations (honest stubs, not fake success)

- **In-memory databases are emulated with a private temp file.** The engine's
  pager is file-backed, so `:memory:` (or `SQLITE_OPEN_MEMORY`) opens a unique
  file under the system temp directory and deletes it on close.
- **Column metadata appears after the first `sqlite3_step`.** The engine
  reports column names as part of execution; `sqlite3_column_count` is 0
  before that.
- **Declared types and per-column origin are not tracked.** The engine's
  result metadata has column names only, so `sqlite3_column_decltype`,
  `sqlite3_column_table_name` and `sqlite3_column_origin_name` return NULL.
  `sqlite3_column_database_name` returns `"main"` (the only database
  addressable in statement results).
- **REAL-to-text uses Rust formatting.** `sqlite3_column_text`,
  `sqlite3_expanded_sql` and the value accessors render REALs with the
  shortest round-trip form plus `.0` for integral values; this can differ from
  SQLite's exact text conversion at the edges.
- **One statement per `sqlite3_prepare_v2`.** `*pzTail` points at the rest of
  the input, so the usual prepare loop works.
- **Text is UTF-8 in the engine.** Binding or returning non-UTF-8 text returns
  `SQLITE_ERROR` (or stores it lossily in `sqlite3_result_text`) because the
  engine stores text as a Rust `String`. The UTF-16 entry points
  (`*_text16`, `*_text16le`, `*_text16be`, `*_bytes16`) convert at the ABI
  boundary; ill-formed surrogate pairs are refused. `*_text64`/`*_blob64`
  accept only `SQLITE_UTF8`. `sqlite3_bind_text`/`_blob` always copy; the
  destructor argument is ignored.
- **User-defined functions and collations cannot be dispatched yet.** The
  engine has a closed, compile-time function/collation registry with no
  extension hook. `sqlite3_create_function_v2` and
  `sqlite3_create_collation_v2` validate, store and destroy their callbacks
  correctly (and `sqlite3_value_*`/`sqlite3_result_*` are fully implemented),
  but SQL calls to a registered function still report `no such function` and
  registered collations are not consulted. This needs a hook in the core
  engine, which is outside this crate.
- **Change counters are derived, not native.** For ordinary rowid tables the
  FFI layer runs INSERT/UPDATE/DELETE with a hidden `RETURNING rowid`, so
  `sqlite3_changes` and `sqlite3_last_insert_rowid` are exact for the statement
  itself. For WITHOUT ROWID tables and views there is no rowid to return:
  INSERT ... VALUES falls back to its value-row count and the other cases
  report 0. Rows changed by triggers or foreign-key actions are not included
  in `sqlite3_total_changes`.
- **Busy handling is registration plus retry, not pager integration.** The
  busy handler and timeout are stored and consulted when a step reports
  `SQLITE_BUSY`, but the pager's file locks normally block in the OS instead of
  returning busy, so the handler rarely runs.
- **Interrupt is checked between statements and rows.** The engine executes a
  statement in one call with no interruption hook, so `sqlite3_interrupt`
  stops the next step (or the next row of a cached result), not SQL that is
  already inside the executor.
- **Hooks are registered but not called.** The engine exposes no update,
  commit, rollback, pre-update or WAL-append callbacks. Registration stores
  and replaces the callbacks exactly like SQLite (returning the previous
  argument), but they are not invoked. `sqlite3_wal_checkpoint*` does drive
  the pager's real checkpoint.
- **Backup is main-database only.** It copies pages through the pager, so it
  needs two distinct connections to distinct files, a writable destination,
  and no active statement on the destination (the destination pager is
  reopened when the copy completes).
- **Blob writes are SQL updates.** A blob handle caches the column value and
  each `sqlite3_blob_write` runs `UPDATE ... RETURNING rowid`, so writes are
  immediately visible but are not in-place page edits. Only rowid tables are
  addressable (WITHOUT ROWID tables have no `rowid`).
- **Pointer values do not cross the engine.** `sqlite3_bind_pointer` stores
  the pointer and its destructor on the statement (the destructor runs when
  the binding is replaced, cleared or finalized) but the SQL value is NULL,
  because the engine's value model has no pointer type.
  `sqlite3_value_pointer` therefore returns NULL. `sqlite3_result_pointer`
  records the pointer on the context for a future dispatch hook.
- **Deserialize replaces the backing file.** The image is written to the
  connection's file and the pager is reopened. `SQLITE_DESERIALIZE_FREEONCLOSE`
  means the buffer is freed when the connection closes; it must come from this
  crate's `sqlite3_malloc`. `SQLITE_SERIALIZE_NOCOPY` returns NULL.
- **`sqlite3_db_config` and `sqlite3_config` are variadic in SQLite.** They are
  defined here with the fixed arguments the supported options use (see the
  header); unsupported options return `SQLITE_ERROR`. Limits are enforced for
  SQL text length and parameter count, recorded for the rest. Thread mode is
  single-threaded (`sqlite3_threadsafe()` is 0) and the mutex functions are
  no-ops.
- **Unsupported inputs return errors.** URI filenames (`SQLITE_OPEN_URI`) are
  refused with `SQLITE_CANTOPEN`. Out-of-range parameter indexes return
  `SQLITE_RANGE`. NULL handles return `SQLITE_MISUSE` where SQLite does.
- **No VFS access yet.** `sqlite3_open_v2` ignores `zVfs` and the default pager
  is the only file backend; there is no `sqlite3_vfs_find`/`register` surface.

## Build and test

`cargo` is only available inside WSL. From the repository root:

```sh
# Type-check the crate (explicit manifest, since it is not a workspace member)
wsl -d Ubuntu -- bash -lc 'cd $HOME/rusty_sqllite/rusty-sqllite && CARGO_BUILD_JOBS=2 cargo check --manifest-path crates/rusty-sqlite-ffi/Cargo.toml'

# Build the shared library used by the C smoke test
wsl -d Ubuntu -- bash -lc 'cd $HOME/rusty_sqllite/rusty-sqllite && CARGO_BUILD_JOBS=2 cargo build --manifest-path crates/rusty-sqlite-ffi/Cargo.toml'

# Rust-side ABI smoke test (no C compiler required)
wsl -d Ubuntu -- bash -lc 'cd $HOME/rusty_sqllite/rusty-sqllite && CARGO_BUILD_JOBS=2 cargo test --manifest-path crates/rusty-sqlite-ffi/Cargo.toml --test ffi_smoke'

# S2-CAP-1 ABI tests: exec, bind/column variants, counters, registration
wsl -d Ubuntu -- bash -lc 'cd $HOME/rusty_sqllite/rusty-sqllite && CARGO_BUILD_JOBS=2 cargo test --manifest-path crates/rusty-sqlite-ffi/Cargo.toml --test ffi_api'

# S5-CAP-1 ABI tests: backup, blob, serialize, config, limits, UTF-16, hooks
wsl -d Ubuntu -- bash -lc 'cd $HOME/rusty_sqllite/rusty-sqllite && CARGO_BUILD_JOBS=2 cargo test --manifest-path crates/rusty-sqlite-ffi/Cargo.toml --test ffi_s55'

# Compile and run the C smoke test (needs gcc or cc)
wsl -d Ubuntu -- bash -lc 'cd $HOME/rusty_sqllite/rusty-sqllite && gcc crates/rusty-sqlite-ffi/tests/smoke.c -I crates/rusty-sqlite-ffi/include -L crates/rusty-sqlite-ffi/target/debug -lrusty_sqlite_ffi -o /tmp/rusty_smoke && LD_LIBRARY_PATH=crates/rusty-sqlite-ffi/target/debug /tmp/rusty_smoke'
```

The crate deliberately has no dependency other than the core engine and no
build script.
