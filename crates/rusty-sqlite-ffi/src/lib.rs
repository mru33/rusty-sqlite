//! SQLite-compatible C ABI for the `rusty-sqlite` engine.
//!
//! This crate is the only place in the project that is allowed to use
//! `unsafe`: it turns the safe Rust engine into the C functions that a
//! `sqlite3.h` caller expects. The engine crate itself keeps
//! `unsafe_code = "forbid"`.
//!
//! # Scope
//!
//! Implemented for real: connection and statement lifecycle (including
//! deferred close and the statement registry), diagnostics with extended
//! result codes, byte offsets and OS error numbers, UTF-8/UTF-16 accessors,
//! bindings, result values, scalar user-defined functions, custom collations
//! and collation-needed callbacks, update/commit/rollback/pre-update/WAL/
//! trace/authorizer hooks, progress handlers and mid-statement interrupts,
//! per-connection limits, backup, incremental blob I/O, serialize/deserialize
//! for file and in-memory pagers, filename objects, file controls, db status,
//! autovacuum page callbacks, heap accounting, real mutexes, and a session
//! extension that records and applies changesets.
//!
//! Deliberately *not* faked: unsupported calls and impossible states return
//! `SQLITE_MISUSE`, `SQLITE_ERROR` or another specific error code with a
//! message on the connection instead of pretending to succeed. Dynamic
//! aggregate/window function dispatch, the VFS extension surface and the
//! session diff/streaming APIs are documented limitations in the crate
//! README; the header exposes exactly the implemented surface.
//!
//! # Memory model
//!
//! Handles are heap-allocated (`Box`) and handed to C as raw pointers.
//! `sqlite3_close`/`sqlite3_finalize` take ownership back. Pointers returned
//! by `sqlite3_errmsg` and the `sqlite3_column_*` family are borrowed and
//! stay valid until the next call that changes the same object (or until the
//! object is closed/finalized), matching SQLite's contract.

#![allow(non_camel_case_types)]
#![deny(unsafe_op_in_unsafe_fn)]

mod api;
mod authorize;
mod backup;
mod blob;
mod compat;
mod config;
mod db;
mod error;
mod exec;
mod extension;
mod filename;
mod func;
mod hooks;
mod limits;
mod memory;
mod serialize;
mod session;
mod stmt;
mod str;
mod thread;
mod util;
mod value;
mod version;

pub use authorize::{
    AuthorizerCallback, SQLITE_ALTER_TABLE, SQLITE_ANALYZE, SQLITE_ATTACH, SQLITE_CREATE_INDEX,
    SQLITE_CREATE_TABLE, SQLITE_CREATE_TEMP_INDEX, SQLITE_CREATE_TEMP_TABLE,
    SQLITE_CREATE_TEMP_TRIGGER, SQLITE_CREATE_TEMP_VIEW, SQLITE_CREATE_TRIGGER,
    SQLITE_CREATE_VIEW, SQLITE_CREATE_VTABLE, SQLITE_DENY, SQLITE_DETACH,
    SQLITE_DROP_INDEX, SQLITE_DROP_TABLE, SQLITE_DROP_TEMP_INDEX, SQLITE_DROP_TEMP_TABLE,
    SQLITE_DROP_TEMP_TRIGGER, SQLITE_DROP_TEMP_VIEW, SQLITE_DROP_TRIGGER, SQLITE_DROP_VIEW,
    SQLITE_DROP_VTABLE, SQLITE_FUNCTION, SQLITE_IGNORE, SQLITE_PRAGMA, SQLITE_READ,
    SQLITE_RECURSIVE, SQLITE_REINDEX, SQLITE_SAVEPOINT, SQLITE_SELECT, SQLITE_TRANSACTION,
    sqlite3_set_authorizer,
};
pub use backup::{
    sqlite3_backup, sqlite3_backup_finish, sqlite3_backup_init, sqlite3_backup_pagecount,
    sqlite3_backup_remaining, sqlite3_backup_step,
};
pub use blob::{
    sqlite3_blob, sqlite3_blob_bytes, sqlite3_blob_close, sqlite3_blob_open, sqlite3_blob_read,
    sqlite3_blob_reopen, sqlite3_blob_write,
};
pub use config::{
    AutovacuumCallback, SQLITE_DBSTATUS_CACHE_HIT, SQLITE_DBSTATUS_CACHE_MISS,
    SQLITE_DBSTATUS_CACHE_SPILL, SQLITE_DBSTATUS_CACHE_USED, SQLITE_DBSTATUS_CACHE_USED_SHARED,
    SQLITE_DBSTATUS_CACHE_WRITE, SQLITE_DBSTATUS_DEFERRED_FKS, SQLITE_DBSTATUS_LOOKASIDE_HIT,
    SQLITE_DBSTATUS_LOOKASIDE_MISS_FULL, SQLITE_DBSTATUS_LOOKASIDE_MISS_SIZE,
    SQLITE_DBSTATUS_LOOKASIDE_USED, SQLITE_DBSTATUS_MAX, SQLITE_DBSTATUS_SCHEMA_USED,
    SQLITE_DBSTATUS_STMT_USED, SQLITE_DBSTATUS_TEMPBUF_SPILL, SQLITE_FCNTL_FILE_POINTER,
    SQLITE_FCNTL_LAST_ERRNO, SQLITE_FCNTL_LOCKSTATE, SQLITE_FCNTL_MMAP_SIZE,
    SQLITE_FCNTL_OVERWRITE, SQLITE_FCNTL_PERSIST_WAL, SQLITE_FCNTL_SIZE_HINT, SQLITE_FCNTL_SYNC,
    SQLITE_FCNTL_SYNC_OMITTED, SQLITE_FCNTL_TEMPFILENAME, SQLITE_FCNTL_TEMPNAME,
    SQLITE_FCNTL_VFSNAME, SQLITE_FCNTL_WAL_BLOCK, SQLITE_FCNTL_WAL_BLOCK_SIZE,
    SQLITE_LOCK_EXCLUSIVE, SQLITE_LOCK_NONE, SQLITE_LOCK_PENDING, SQLITE_LOCK_RESERVED,
    SQLITE_LOCK_SHARED, sqlite3_autovacuum_pages, sqlite3_db_cacheflush, sqlite3_db_status,
    sqlite3_db_status64, sqlite3_file_control, sqlite3_setlk_timeout,
};
pub use config::{
    LogCallback, SQLITE_DBCONFIG_DEFENSIVE, SQLITE_DBCONFIG_DQS_DDL, SQLITE_DBCONFIG_DQS_DML,
    SQLITE_DBCONFIG_ENABLE_ATTACH_CREATE, SQLITE_DBCONFIG_ENABLE_ATTACH_WRITE,
    SQLITE_DBCONFIG_ENABLE_COMMENTS, SQLITE_DBCONFIG_ENABLE_FKEY,
    SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER, SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION,
    SQLITE_DBCONFIG_ENABLE_QPSG, SQLITE_DBCONFIG_ENABLE_TRIGGER,
    SQLITE_DBCONFIG_ENABLE_VIEW, SQLITE_DBCONFIG_FP_DIGITS,
    SQLITE_DBCONFIG_LEGACY_ALTER_TABLE, SQLITE_DBCONFIG_LEGACY_FILE_FORMAT,
    SQLITE_DBCONFIG_LOOKASIDE, SQLITE_DBCONFIG_MAINDBNAME, SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
    SQLITE_DBCONFIG_RESET_DATABASE, SQLITE_DBCONFIG_REVERSE_SCANORDER,
    SQLITE_DBCONFIG_STMT_SCANSTATUS, SQLITE_DBCONFIG_TRIGGER_EQP,
    SQLITE_DBCONFIG_TRUSTED_SCHEMA, SQLITE_DBCONFIG_VDBE_TRACE,
    SQLITE_DBCONFIG_WRITABLE_SCHEMA,
    SQLITE_LIMIT_ATTACHED, SQLITE_LIMIT_COLUMN, SQLITE_LIMIT_COMPOUND_SELECT,
    SQLITE_LIMIT_CTES, SQLITE_LIMIT_EXPR_DEPTH, SQLITE_LIMIT_FUNCTION_ARG, SQLITE_LIMIT_LENGTH,
    SQLITE_LIMIT_LIKE_PATTERN_LENGTH, SQLITE_LIMIT_PARSER_DEPTH, SQLITE_LIMIT_SCHEMA,
    SQLITE_LIMIT_SQL_LENGTH, SQLITE_LIMIT_TRIGGER_DEPTH, SQLITE_LIMIT_TRIGGER_STEPS,
    SQLITE_LIMIT_VARIABLE_NUMBER, SQLITE_LIMIT_VDBE_OP, SQLITE_LIMIT_WORKER_THREADS,
    SQLITE_TXN_NONE, SQLITE_TXN_READ, SQLITE_TXN_WRITE, sqlite3_busy_handler, sqlite3_db_config,
    sqlite3_db_filename, sqlite3_db_readonly, sqlite3_error_offset, sqlite3_extended_result_codes,
    sqlite3_get_autocommit, sqlite3_get_clientdata, sqlite3_interrupt, sqlite3_is_interrupted,
    sqlite3_limit, sqlite3_log, sqlite3_progress_handler, sqlite3_set_clientdata,
    sqlite3_set_errmsg, sqlite3_system_errno, sqlite3_txn_state,
};
pub use db::{
    sqlite3, sqlite3_busy_timeout, sqlite3_changes, sqlite3_changes64, sqlite3_close,
    sqlite3_close_v2, sqlite3_db_name, sqlite3_errcode, sqlite3_errmsg, sqlite3_errstr,
    sqlite3_extended_errcode, sqlite3_last_insert_rowid, sqlite3_next_stmt, sqlite3_open,
    sqlite3_open_v2, sqlite3_set_last_insert_rowid, sqlite3_total_changes, sqlite3_total_changes64,
};
pub use db::{sqlite3_errmsg16, sqlite3_open16};
pub use error::{
    SQLITE_ABORT, SQLITE_AUTH, SQLITE_BUSY, SQLITE_CANTOPEN, SQLITE_CONSTRAINT, SQLITE_CONSTRAINT_CHECK,
    SQLITE_CONSTRAINT_FOREIGNKEY, SQLITE_CONSTRAINT_NOTNULL, SQLITE_CONSTRAINT_PRIMARYKEY,
    SQLITE_CONSTRAINT_UNIQUE, SQLITE_CORRUPT, SQLITE_DONE, SQLITE_ERROR, SQLITE_FULL,
    SQLITE_INTERRUPT, SQLITE_IOERR, SQLITE_LOCKED, SQLITE_MISUSE, SQLITE_NOMEM, SQLITE_NOTADB,
    SQLITE_NOTFOUND, SQLITE_OK, SQLITE_PERM, SQLITE_RANGE, SQLITE_READONLY, SQLITE_ROW,
    SQLITE_TOOBIG,
};
pub use exec::{ExecCallback, sqlite3_exec};
pub use filename::{
    sqlite3_create_filename, sqlite3_filename_database, sqlite3_filename_journal,
    sqlite3_filename_wal, sqlite3_free_filename,
};
pub use func::{
    CollationNeededCallback, XCompare, XDestroy, XFinal, XFunc, XStep, sqlite3_collation_needed,
    sqlite3_collation_needed16, sqlite3_create_collation, sqlite3_create_collation_v2,
    sqlite3_create_function, sqlite3_create_function_v2, sqlite3_create_window_function,
    sqlite3_overload_function,
};
pub use func::{sqlite3_create_collation16, sqlite3_create_function16};
pub use hooks::{
    CommitCallback, PreupdateCallback, RollbackCallback, SQLITE_CHECKPOINT_FULL,
    SQLITE_CHECKPOINT_NOOP, SQLITE_CHECKPOINT_PASSIVE, SQLITE_CHECKPOINT_RESTART,
    SQLITE_CHECKPOINT_TRUNCATE, SQLITE_DELETE, SQLITE_INSERT, SQLITE_TRACE_CLOSE,
    SQLITE_TRACE_PROFILE, SQLITE_TRACE_ROW, SQLITE_TRACE_STMT, SQLITE_UPDATE, TraceCallback,
    UpdateCallback, WalCallback, sqlite3_commit_hook, sqlite3_preupdate_blobwrite,
    sqlite3_preupdate_count, sqlite3_preupdate_depth, sqlite3_preupdate_hook,
    sqlite3_preupdate_new, sqlite3_preupdate_old, sqlite3_rollback_hook, sqlite3_trace_v2,
    sqlite3_update_hook, sqlite3_wal_autocheckpoint, sqlite3_wal_checkpoint,
    sqlite3_wal_checkpoint_v2, sqlite3_wal_hook,
};
pub use memory::{
    SQLITE_STATUS_MALLOC_COUNT, SQLITE_STATUS_MALLOC_SIZE, SQLITE_STATUS_MEMORY_USED,
    SQLITE_STATUS_PAGECACHE_OVERFLOW, SQLITE_STATUS_PAGECACHE_SIZE, SQLITE_STATUS_PAGECACHE_USED,
    SQLITE_STATUS_PARSER_STACK, SQLITE_STATUS_SCRATCH_SIZE, sqlite3_free,
    sqlite3_hard_heap_limit64, sqlite3_malloc, sqlite3_malloc64, sqlite3_memory_highwater,
    sqlite3_memory_used, sqlite3_msize, sqlite3_realloc, sqlite3_realloc64, sqlite3_release_memory,
    sqlite3_soft_heap_limit64, sqlite3_status, sqlite3_status64,
};
pub use session::{
    ConflictCallback, SQLITE_CHANGESET_ABORT, SQLITE_CHANGESET_CONFLICT,
    SQLITE_CHANGESET_CONSTRAINT, SQLITE_CHANGESET_DATA, SQLITE_CHANGESET_FOREIGN_KEY,
    SQLITE_CHANGESET_NOTFOUND, SQLITE_CHANGESET_OMIT, SQLITE_CHANGESET_REPLACE,
    SQLITE_CHANGESETSTART_INVERT, SQLITE_SESSION_CONFIG_STRMSIZE, SQLITE_SESSION_OBJCONFIG_ROWID,
    SQLITE_SESSION_OBJCONFIG_SIZE, TableFilterCallback, sqlite3_changeset_iter,
    sqlite3changeset_apply, sqlite3changeset_apply_v2,
    sqlite3changeset_apply_v3, sqlite3changeset_conflict, sqlite3changeset_fk_conflicts,
    sqlite3changeset_finalize, sqlite3changeset_invert, sqlite3changeset_new,
    sqlite3changeset_next, sqlite3changeset_old, sqlite3changeset_op, sqlite3changeset_pk,
    sqlite3changeset_start, sqlite3changeset_start_v2, sqlite3_session, sqlite3session_attach,
    sqlite3session_changeset, sqlite3session_changeset_size, sqlite3session_create,
    sqlite3session_delete, sqlite3session_diff, sqlite3session_enable, sqlite3session_indirect,
    sqlite3session_isempty, sqlite3session_memory_used, sqlite3session_object_config,
    sqlite3session_config, sqlite3session_patchset, sqlite3session_table_filter,
};
pub use serialize::{
    SQLITE_DESERIALIZE_FREEONCLOSE, SQLITE_DESERIALIZE_READONLY, SQLITE_DESERIALIZE_RESIZEABLE,
    SQLITE_SERIALIZE_NOCOPY, sqlite3_deserialize, sqlite3_serialize,
};
pub use stmt::{
    SQLITE_SCANSTAT_COMPLEX, SQLITE_SCANSTAT_EST, SQLITE_SCANSTAT_EXPLAIN, SQLITE_SCANSTAT_NAME,
    SQLITE_SCANSTAT_NCYCLE, SQLITE_SCANSTAT_NLOOP, SQLITE_SCANSTAT_NVISIT,
    SQLITE_SCANSTAT_PARENTID, SQLITE_SCANSTAT_SELECTID, sqlite3_stmt_scanstatus,
    sqlite3_stmt_scanstatus_reset, sqlite3_stmt_scanstatus_v2,
};
pub use stmt::{
    sqlite3_bind_blob, sqlite3_bind_blob64, sqlite3_bind_double, sqlite3_bind_int,
    sqlite3_bind_int64, sqlite3_bind_null, sqlite3_bind_parameter_count,
    sqlite3_bind_parameter_index, sqlite3_bind_parameter_name, sqlite3_bind_pointer,
    sqlite3_bind_text, sqlite3_bind_text16, sqlite3_bind_text64, sqlite3_bind_value,
    sqlite3_bind_zeroblob, sqlite3_bind_zeroblob64, sqlite3_clear_bindings, sqlite3_column_blob,
    sqlite3_column_bytes, sqlite3_column_bytes16, sqlite3_column_count,
    sqlite3_column_database_name, sqlite3_column_decltype, sqlite3_column_double,
    sqlite3_column_int, sqlite3_column_int64, sqlite3_column_name, sqlite3_column_name16,
    sqlite3_column_origin_name, sqlite3_column_table_name, sqlite3_column_text,
    sqlite3_column_text16, sqlite3_column_type, sqlite3_column_value, sqlite3_data_count,
    sqlite3_db_handle, sqlite3_expanded_sql, sqlite3_finalize, sqlite3_normalized_sql,
    sqlite3_prepare_v2, sqlite3_reset, sqlite3_sql, sqlite3_step, sqlite3_stmt, sqlite3_stmt_busy,
    sqlite3_stmt_explain, sqlite3_stmt_isexplain, sqlite3_stmt_readonly, sqlite3_stmt_status,
    sqlite3_table_column_metadata, sqlite3_transfer_bindings,
};
pub use stmt::{
    sqlite3_column_database_name16, sqlite3_column_decltype16, sqlite3_column_origin_name16,
    sqlite3_column_table_name16, sqlite3_prepare, sqlite3_prepare_v3, sqlite3_prepare16,
    sqlite3_prepare16_v2, sqlite3_prepare16_v3,
};
pub use str::*;
pub use thread::{
    SQLITE_CONFIG_LOG, SQLITE_CONFIG_MULTITHREAD, SQLITE_CONFIG_SERIALIZED,
    SQLITE_CONFIG_SINGLETHREAD, SQLITE_MUTEX_FAST, SQLITE_MUTEX_RECURSIVE,
    SQLITE_MUTEX_STATIC_MAIN, sqlite3_config, sqlite3_db_mutex, sqlite3_initialize, sqlite3_mutex,
    sqlite3_mutex_alloc, sqlite3_mutex_enter, sqlite3_mutex_free, sqlite3_mutex_held,
    sqlite3_mutex_leave, sqlite3_mutex_notheld, sqlite3_mutex_try, sqlite3_os_end, sqlite3_os_init,
    sqlite3_shutdown, sqlite3_threadsafe,
};
pub use util::*;
pub use value::*;
pub use version::{
    sqlite3_compileoption_get, sqlite3_compileoption_used, sqlite3_libversion,
    sqlite3_libversion_number, sqlite3_sourceid,
};

pub use compat::{
    sqlite3_activate_cerod, sqlite3_auto_extension, sqlite3_cancel_auto_extension,
    sqlite3_carray_bind, sqlite3_carray_bind_v2, sqlite3_create_module, sqlite3_create_module_v2,
    sqlite3_database_file_object, sqlite3_declare_vtab, sqlite3_drop_modules,
    sqlite3_enable_load_extension, sqlite3_load_extension, sqlite3_reset_auto_extension,
    sqlite3_rtree_geometry_callback, sqlite3_rtree_query_callback, sqlite3_snapshot_cmp,
    sqlite3_snapshot_free, sqlite3_snapshot_get, sqlite3_snapshot_open, sqlite3_snapshot_recover,
    sqlite3_unlock_notify, sqlite3_vfs_find, sqlite3_vfs_register, sqlite3_vfs_unregister,
    sqlite3_vtab_collation, sqlite3_vtab_config, sqlite3_vtab_distinct, sqlite3_vtab_in,
    sqlite3_vtab_in_first, sqlite3_vtab_in_next, sqlite3_vtab_nochange, sqlite3_vtab_on_conflict,
    sqlite3_vtab_rhs_value, sqlite3_win32_set_directory, sqlite3_win32_set_directory16,
    sqlite3_win32_set_directory8,
};

/// The destructor argument of `sqlite3_bind_text`/`sqlite3_bind_blob`.
///
/// This implementation copies the bytes during the call, then invokes a
/// custom destructor immediately afterwards (as SQLite does once it is done
/// with the buffer). `SQLITE_STATIC` (NULL) and `SQLITE_TRANSIENT` (`-1`) are
/// both accepted and never invoked.
pub type sqlite3_destructor_type = Option<unsafe extern "C" fn(*mut core::ffi::c_void)>;

/// Invokes a caller-provided destructor once, following SQLite's rules:
/// NULL and the `SQLITE_TRANSIENT` sentinel (`(sqlite3_destructor_type)-1`)
/// are not callable destructors, and a NULL pointer is not destroyed.
///
/// # Safety
///
/// `pointer` must be valid for `destructor` when it is a real callback, and
/// the caller must not use `pointer` after this returns.
pub(crate) unsafe fn invoke_destructor(
    pointer: *mut core::ffi::c_void,
    destructor: sqlite3_destructor_type,
) {
    if pointer.is_null() {
        return;
    }
    let Some(destructor) = destructor else {
        return;
    };
    if destructor as usize == usize::MAX {
        return;
    }
    // SAFETY: the pointer is valid for the callback per the caller contract,
    // and the sentinel was excluded above.
    unsafe { destructor(pointer) };
}

/// Maximum number of UTF-16 code units a NUL-terminated scan may inspect.
///
/// This is the UTF-16 equivalent of SQLite's default `SQLITE_MAX_LENGTH`
/// (1_000_000_000 bytes / 2). The `*16` entry points scan for a NUL code unit
/// when their length argument is negative; without a cap a missing terminator
/// would read (and, for the filename path, grow a buffer) without bound. Inputs
/// within the cap behave exactly as before.
pub(crate) const MAX_UTF16_UNITS: usize = 500_000_000;

/// Bound check shared by every NUL-terminated UTF-16 scan in the crate.
///
/// A scan that has already inspected `units` code units may inspect another
/// only while `units < limit`. `limit` is normally [`MAX_UTF16_UNITS`]; it is
/// a parameter so the boundary can be unit-tested with a tiny limit instead of
/// allocating a 500-million-unit buffer.
#[inline]
pub(crate) fn utf16_scan_within_limit(units: usize, limit: usize) -> bool {
    units < limit
}

/// Column storage class: 64-bit signed integer.
pub const SQLITE_INTEGER: core::ffi::c_int = 1;
/// Column storage class: IEEE floating point.
pub const SQLITE_FLOAT: core::ffi::c_int = 2;
/// Column storage class: text.
pub const SQLITE_TEXT: core::ffi::c_int = 3;
/// Column storage class: blob.
pub const SQLITE_BLOB: core::ffi::c_int = 4;
/// Column storage class: NULL.
pub const SQLITE_NULL: core::ffi::c_int = 5;

/// Text encoding: UTF-8 (the only encoding this ABI supports).
pub const SQLITE_UTF8: core::ffi::c_int = 1;
/// Text encoding: UTF-16 little endian (not supported).
pub const SQLITE_UTF16LE: core::ffi::c_int = 2;
/// Text encoding: UTF-16 big endian (not supported).
pub const SQLITE_UTF16BE: core::ffi::c_int = 3;
/// Text encoding: native UTF-16 (not supported).
pub const SQLITE_UTF16: core::ffi::c_int = 4;
/// Text encoding: any.
pub const SQLITE_ANY: core::ffi::c_int = 5;
/// `sqlite3_create_function_v2` flag: result depends only on arguments.
pub const SQLITE_DETERMINISTIC: core::ffi::c_int = 0x0000_0800;
/// `sqlite3_create_function_v2` flag: only for direct top-level use.
pub const SQLITE_DIRECTONLY: core::ffi::c_int = 0x0008_0000;
/// `sqlite3_create_function_v2` flag: harmless, usable anywhere.
pub const SQLITE_INNOCUOUS: core::ffi::c_int = 0x0020_0000;
/// `sqlite3_create_function_v2` flag: the function may call
/// `sqlite3_result_subtype()`.
pub const SQLITE_RESULT_SUBTYPE: core::ffi::c_int = 0x0100_0000;

/// `sqlite3_open_v2` flag: open read-only.
pub const SQLITE_OPEN_READONLY: core::ffi::c_int = 0x0000_0001;
/// `sqlite3_open_v2` flag: open read-write.
pub const SQLITE_OPEN_READWRITE: core::ffi::c_int = 0x0000_0002;
/// `sqlite3_open_v2` flag: create the database if it is missing.
pub const SQLITE_OPEN_CREATE: core::ffi::c_int = 0x0000_0004;
/// `sqlite3_open_v2` flag: delete the database on close.
pub const SQLITE_OPEN_DELETEONCLOSE: core::ffi::c_int = 0x0000_0008;
/// `sqlite3_open_v2` flag: request an in-memory database.
pub const SQLITE_OPEN_MEMORY: core::ffi::c_int = 0x0000_0080;
/// `sqlite3_open_v2` flag: `file:` URI filenames (not supported yet).
pub const SQLITE_OPEN_URI: core::ffi::c_int = 0x0000_0040;

/// `sqlite3_stmt_status` counter: full table scans.
pub const SQLITE_STMTSTATUS_FULLSCAN_STEP: core::ffi::c_int = 1;
/// `sqlite3_stmt_status` counter: sorts.
pub const SQLITE_STMTSTATUS_SORT: core::ffi::c_int = 2;
/// `sqlite3_stmt_status` counter: automatic index inserts.
pub const SQLITE_STMTSTATUS_AUTOINDEX: core::ffi::c_int = 3;
/// `sqlite3_stmt_status` counter: virtual machine steps.
pub const SQLITE_STMTSTATUS_VM_STEP: core::ffi::c_int = 4;
/// `sqlite3_stmt_status` counter: statement reprepares.
pub const SQLITE_STMTSTATUS_REPREPARE: core::ffi::c_int = 5;
/// `sqlite3_stmt_status` counter: times the statement was stepped.
pub const SQLITE_STMTSTATUS_RUNS: core::ffi::c_int = 6;
/// `sqlite3_stmt_status` counter: rows rejected by a Bloom filter.
pub const SQLITE_STMTSTATUS_FILTER_MISS: core::ffi::c_int = 7;
/// `sqlite3_stmt_status` counter: rows accepted by a Bloom filter.
pub const SQLITE_STMTSTATUS_FILTER_HIT: core::ffi::c_int = 8;
/// `sqlite3_stmt_status` counter: memory currently used.
pub const SQLITE_STMTSTATUS_MEMUSED: core::ffi::c_int = 9;

/// Runs the body of a `#[no_mangle] extern "C"` entry point and converts any
/// Rust panic into the supplied fallback value, so unwinding never crosses the
/// C ABI boundary (which would be undefined behavior / abort).
///
/// The C entry points own raw pointers and handles; asserting unwind safety is
/// acceptable because a caught panic leaves the connection/statement in an
/// error state and callers must treat the call as failed, matching SQLite's
/// own error contract.
pub(crate) fn ffi_catch_unwind<F, R>(fallback: R, body: F) -> R
where
    F: FnOnce() -> R,
{
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(result) => result,
        Err(_) => fallback,
    }
}

#[cfg(test)]
mod ffi_panic_guard_tests {
    use super::ffi_catch_unwind;

    #[test]
    fn returns_body_value_without_panic() {
        assert_eq!(ffi_catch_unwind(99, || 40 + 2), 42);
    }

    #[test]
    fn returns_fallback_when_body_panics() {
        let result = ffi_catch_unwind(super::SQLITE_ERROR, || -> i32 {
            panic!("simulated engine panic across the FFI boundary");
        });
        assert_eq!(result, super::SQLITE_ERROR);
    }
}
