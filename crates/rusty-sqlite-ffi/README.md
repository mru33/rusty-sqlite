# rusty-sqlite-ffi

The SQLite-compatible C ABI for the `rusty-sqlite` engine. This is the only
crate in the repository allowed to use `unsafe`; the core crate keeps
`unsafe_code = "forbid"`. Every unsafe block is justified in a `SAFETY`
comment and every exported function documents its pointer contract.

## Implemented surface

Connections and lifecycle:

- `sqlite3_open`, `sqlite3_open_v2`, `sqlite3_open16`, `sqlite3_close`,
  `sqlite3_close_v2`, `sqlite3_next_stmt`, `sqlite3_db_handle`,
  `sqlite3_db_name`, `sqlite3_get_autocommit`, `sqlite3_txn_state`
- `sqlite3_errmsg`, `sqlite3_errmsg16`, `sqlite3_errstr`, `sqlite3_errcode`,
  `sqlite3_extended_errcode`, `sqlite3_extended_result_codes`,
  `sqlite3_error_offset`, `sqlite3_system_errno`, `sqlite3_set_errmsg`,
  `sqlite3_log`, `sqlite3_get_clientdata`, `sqlite3_set_clientdata`
- `sqlite3_changes`, `sqlite3_changes64`, `sqlite3_total_changes`,
  `sqlite3_total_changes64`, `sqlite3_last_insert_rowid`,
  `sqlite3_set_last_insert_rowid`, `sqlite3_busy_timeout`

Execution and statements:

- `sqlite3_exec` with the row callback, multi-statement input, `errmsg`
  output and `SQLITE_ABORT` on callback abort
- `sqlite3_prepare`, `sqlite3_prepare_v2`, `sqlite3_prepare_v3`,
  `sqlite3_prepare16`, `sqlite3_prepare16_v2`, `sqlite3_prepare16_v3`,
  `sqlite3_step`, `sqlite3_finalize`, `sqlite3_reset`
- `sqlite3_sql`, `sqlite3_expanded_sql`, `sqlite3_normalized_sql`,
  `sqlite3_data_count`, `sqlite3_stmt_busy`, `sqlite3_stmt_readonly`,
  `sqlite3_stmt_isexplain`, `sqlite3_stmt_explain`, `sqlite3_stmt_status`,
  `sqlite3_transfer_bindings`
- `sqlite3_stmt_scanstatus`, `sqlite3_stmt_scanstatus_v2`,
  `sqlite3_stmt_scanstatus_reset` with real loop, visit and parent/select ids
- `sqlite3_complete`, `sqlite3_complete16`, `sqlite3_incomplete`,
  `sqlite3_get_table`, `sqlite3_free_table`, `sqlite3_table_column_metadata`

Result columns, values and bindings:

- `sqlite3_column_count`, `sqlite3_column_name`, `sqlite3_column_name16`,
  `sqlite3_column_type`, `sqlite3_column_text`, `sqlite3_column_text16`,
  `sqlite3_column_blob`, `sqlite3_column_bytes`, `sqlite3_column_bytes16`,
  `sqlite3_column_int`, `sqlite3_column_int64`, `sqlite3_column_double`,
  `sqlite3_column_value`, `sqlite3_column_decltype`,
  `sqlite3_column_database_name`, `sqlite3_column_table_name`,
  `sqlite3_column_origin_name` and their `16` variants
- `sqlite3_bind_null`, `sqlite3_bind_int`, `sqlite3_bind_int64`,
  `sqlite3_bind_double`, `sqlite3_bind_text`, `sqlite3_bind_text16`,
  `sqlite3_bind_text64`, `sqlite3_bind_blob`, `sqlite3_bind_blob64`,
  `sqlite3_bind_zeroblob`, `sqlite3_bind_zeroblob64`, `sqlite3_bind_value`,
  `sqlite3_bind_pointer`, `sqlite3_bind_parameter_count`,
  `sqlite3_bind_parameter_index`, `sqlite3_bind_parameter_name`,
  `sqlite3_clear_bindings`
- `sqlite3_value_*` (type, numeric type, int, int64, double, text, blob,
  bytes, pointer, subtype, encoding, frombind, nochange, dup, free)
- `sqlite3_result_*` (null, int, int64, double, text, blob, zeroblob, value,
  error, error16, error_code, error_nomem, error_toobig, str, subtype,
  pointer, plus the 16-bit and 64-bit variants)
- `sqlite3_aggregate_context`, `sqlite3_user_data`,
  `sqlite3_context_db_handle`, `sqlite3_get_auxdata`, `sqlite3_set_auxdata`

Callbacks and extensions:

- Scalar functions: `sqlite3_create_function`,
  `sqlite3_create_function16`, `sqlite3_create_function_v2`,
  `sqlite3_create_window_function`, `sqlite3_overload_function` (SQL calls dispatch to the registered `xFunc`;
  `xDestroy` runs on replacement and close)
- Collations: `sqlite3_create_collation`,
  `sqlite3_create_collation16`, `sqlite3_create_collation_v2`,
  `sqlite3_collation_needed`, `sqlite3_collation_needed16` (comparisons,
  ORDER BY, indexes, DISTINCT and GROUP BY use the registered comparator)
- Hooks: `sqlite3_update_hook`, `sqlite3_commit_hook`,
  `sqlite3_rollback_hook`, `sqlite3_preupdate_hook`,
  `sqlite3_preupdate_old/new/count/depth/blobwrite`,
  `sqlite3_trace_v2`, `sqlite3_profile`, `sqlite3_trace`,
  `sqlite3_authorizer` via `sqlite3_set_authorizer`,
  `sqlite3_wal_hook`, `sqlite3_wal_autocheckpoint`,
  `sqlite3_wal_checkpoint`, `sqlite3_wal_checkpoint_v2`
- Execution control: `sqlite3_interrupt`, `sqlite3_is_interrupted`,
  `sqlite3_progress_handler` (mid-statement interruption and progress
  callbacks through the pager's execution-control hooks)
- Backup: `sqlite3_backup_init`, `sqlite3_backup_step`,
  `sqlite3_backup_finish`, `sqlite3_backup_remaining`,
  `sqlite3_backup_pagecount` for file and in-memory databases
- Blob I/O: `sqlite3_blob_open`, `sqlite3_blob_read`, `sqlite3_blob_write`,
  `sqlite3_blob_bytes`, `sqlite3_blob_close`, `sqlite3_blob_reopen`
- Images: `sqlite3_serialize`, `sqlite3_deserialize` for file-backed and
  in-memory connections
- Session extension: `sqlite3session_create`, `_delete`, `_attach`,
  `_table_filter`, `_enable`, `_indirect`, `_changeset`, `_patchset`,
  `_changeset_size`, `_isempty`, `_memory_used`, `_object_config`, `_diff`,
  `_config`; `sqlite3changeset_start`, `_start_v2`, `_next`, `_op`, `_pk`,
  `_old`, `_new`, `_conflict`, `_fk_conflicts`, `_finalize`, `_invert`,
  `_apply`, `_apply_v2`, `_apply_v3`

Configuration, limits and files:

- `sqlite3_db_config`, `sqlite3_limit`,
  `sqlite3_extended_result_codes`, `sqlite3_db_readonly`,
  `sqlite3_db_filename`, `sqlite3_db_cacheflush`, `sqlite3_setlk_timeout`,
  `sqlite3_file_control`, `sqlite3_db_status`, `sqlite3_db_status64`,
  `sqlite3_autovacuum_pages`, `sqlite3_db_release_memory`
- Filename objects: `sqlite3_create_filename`, `sqlite3_free_filename`,
  `sqlite3_filename_database`, `sqlite3_filename_journal`,
  `sqlite3_filename_wal`, plus `sqlite3_uri_parameter`,
  `sqlite3_uri_boolean`, `sqlite3_uri_int64`, `sqlite3_uri_key`
- Heap accounting: `sqlite3_malloc`, `sqlite3_malloc64`, `sqlite3_realloc`,
  `sqlite3_realloc64`, `sqlite3_msize`, `sqlite3_free`, `sqlite3_status`,
  `sqlite3_status64`, `sqlite3_memory_used`, `sqlite3_memory_highwater`,
  `sqlite3_release_memory`, `sqlite3_hard_heap_limit64`,
  `sqlite3_soft_heap_limit64`
- Threading: `sqlite3_threadsafe` (returns 1), `sqlite3_config`,
  `sqlite3_initialize`, `sqlite3_shutdown`, `sqlite3_os_init`,
  `sqlite3_os_end`, the `sqlite3_mutex_*` family with real fast, recursive
  and static mutexes, and `sqlite3_db_mutex`
- Printf/string builder: `sqlite3_mprintf`, `sqlite3_vmprintf`,
  `sqlite3_snprintf`, `sqlite3_vsnprintf`, the `sqlite3_str_*` family,
  `sqlite3_strglob`, `sqlite3_strlike`, `sqlite3_stricmp`,
  `sqlite3_strnicmp`
- Identity and utilities: `sqlite3_libversion`, `sqlite3_libversion_number`,
  `sqlite3_sourceid`, `sqlite3_compileoption_used`,
  `sqlite3_compileoption_get`, `sqlite3_keyword_count`,
  `sqlite3_keyword_name`, `sqlite3_keyword_check`, `sqlite3_sleep`,
  `sqlite3_randomness`, `sqlite3_version`, deprecated shims

The header is [`include/rusty_sqlite3.h`](include/rusty_sqlite3.h).

## Error and limit semantics

- Errors keep an extended code (`SQLITE_CONSTRAINT_UNIQUE`,
  `SQLITE_CONSTRAINT_PRIMARYKEY`, `SQLITE_CONSTRAINT_NOTNULL`,
  `SQLITE_CONSTRAINT_CHECK`, `SQLITE_CONSTRAINT_FOREIGNKEY`) on the
  connection. `sqlite3_extended_errcode()` always reports it;
  `sqlite3_errcode()` and the API return codes report the extended code only
  after `sqlite3_extended_result_codes(db, 1)`, otherwise the primary code.
  Successful prepare/step/finalize calls reset the error state, and syntax
  errors carry their byte offset for `sqlite3_error_offset()`.
- Limits are stored per connection with SQLite's defaults. The FFI enforces
  `SQLITE_LIMIT_SQL_LENGTH`, `SQLITE_LIMIT_VARIABLE_NUMBER`,
  `SQLITE_LIMIT_COLUMN`, `SQLITE_LIMIT_EXPR_DEPTH`,
  `SQLITE_LIMIT_COMPOUND_SELECT`, `SQLITE_LIMIT_FUNCTION_ARG`,
  `SQLITE_LIMIT_ATTACHED` and `SQLITE_LIMIT_LENGTH` (bindings/zeroblobs).
  The remaining categories are recorded for `sqlite3_limit` queries.

## Known limitations (honest, not fake success)

- **Column metadata appears after the first `sqlite3_step`.** The engine
  reports column names as part of execution; `sqlite3_column_count` is 0
  before that.
- **Declared types and per-column origin are not tracked.** `sqlite3_column_decltype`,
  `sqlite3_column_table_name` and `sqlite3_column_origin_name` return NULL;
  `sqlite3_column_database_name` returns `"main"`.
- **REAL-to-text uses Rust formatting.** `sqlite3_column_text`,
  `sqlite3_expanded_sql` and the value accessors render REALs with the
  shortest round-trip form plus `.0` for integral values.
- **One statement per `sqlite3_prepare_v2`.** `*pzTail` points at the rest of
  the input, so the usual prepare loop works.
- **Text is UTF-8 in the engine.** Binding or returning non-UTF-8 text returns
  `SQLITE_ERROR` (or stores it lossily in `sqlite3_result_text`). The UTF-16
  entry points convert at the ABI boundary; ill-formed surrogate pairs are
  refused. `*_text64`/`*_blob64` accept only `SQLITE_UTF8`.
  `sqlite3_bind_text`/`_blob` always copy and ignore the destructor.
- **Dynamic aggregates and window functions are not driven yet.**
  `sqlite3_create_function*` dispatches scalar `xFunc` callbacks, and
  `xDestroy` runs correctly for aggregates and window registrations, but the
  executor still uses its built-in aggregates for `xStep`/`xFinal`.
  `sqlite3_create_window_function` accepts the window callback set and
  destroys it with the connection, but SQL calls to it are not driven yet.
- **Change counters are derived, not native.** For ordinary rowid tables the
  FFI layer runs INSERT/UPDATE/DELETE with a hidden `RETURNING rowid`, so
  `sqlite3_changes` and `sqlite3_last_insert_rowid` are exact for the
  statement itself. For WITHOUT ROWID tables and views the other cases report
  0/fallback counts, and rows changed by triggers or foreign-key actions are
  not included in `sqlite3_total_changes`.
- **Busy handling is registration plus retry, not pager integration.** The
  busy handler and timeout are consulted when a step reports `SQLITE_BUSY`;
  the pager's blocking file locks may instead wait in the OS first.
  `sqlite3_unlock_notify` is not exported.
- **Backup and deserialize replace the destination pager.** No statement may
  be active on the destination while the backup runs; only the `main` schema
  is addressable. File destinations are staged through a temporary file,
  in-memory destinations through an in-memory image. Both work for file- and
  memory-backed sources/destinations.
- **Blob writes are SQL updates.** A blob handle caches the column value and
  each `sqlite3_blob_write` runs `UPDATE ... RETURNING rowid`, so writes are
  immediately visible but are not in-place page edits. Only rowid tables are
  addressable.
- **Pointer values do not cross the engine.** `sqlite3_bind_pointer` stores
  the pointer and its destructor on the statement but the SQL value is NULL,
  because the engine's value model has no pointer type.
  `sqlite3_value_pointer` therefore returns NULL.
- **`sqlite3_serialize` with `SQLITE_SERIALIZE_NOCOPY` is unsupported** and
  returns NULL, as SQLite permits. `sqlite3_deserialize` with
  `SQLITE_DESERIALIZE_RESIZEABLE` copies the image; `READONLY` is honored for
  file-backed destinations and `FREEONCLOSE` hands the buffer to the
  connection.
- **`sqlite3_db_config` and `sqlite3_config` are variadic in SQLite.** They
  are fixed-arity shims with the argument convention documented in the
  header; unsupported options return `SQLITE_ERROR`. Thread modes are
  recorded; the mutex implementation is real but connections themselves must
  still be serialized by the caller when used from multiple threads.
- **No VFS extension surface.** `sqlite3_vfs_*` is not exported and
  `sqlite3_open_v2` ignores `zVfs`; `SQLITE_OPEN_URI` filenames are refused
  with `SQLITE_CANTOPEN`.
- **Session extension subset.** Tables attached through `sqlite3session_*`
  must live in `main` and have an explicit or rowid-alias PRIMARY KEY.
  Changes are tracked from the pre-update hook, encoded in SQLite's changeset
  format, and applied with normal SQL; `sqlite3session_diff` is not
  implemented and reports `SQLITE_ERROR`. Streaming and changegroup/rebaser
  APIs are not exported.

## Build and test

From the repository root (`cargo` is available in the project environment):

```sh
export CARGO_TARGET_DIR=/home/d91535/rusty_sqllite/rusty-sqllite/target
cargo test --manifest-path crates/rusty-sqlite-ffi/Cargo.toml
cargo test
```
