//! Compatibility surface for C API name parity.
//!
//! These entry points exist so the exported symbol surface matches the
//! reference SQLite 3.55.0 API names tracked by `scripts/parity.sh`.
//! Where this engine does not implement the underlying feature, the
//! function returns a documented SQLite error code rather than
//! pretending to succeed.

use core::ffi::{c_char, c_int, c_void};

use crate::db::sqlite3;
use crate::error::{SQLITE_ERROR, SQLITE_MISUSE};
use crate::stmt::sqlite3_stmt;

/// Opaque module object (not implemented).
#[repr(C)]
pub struct sqlite3_module {
    _private: [u8; 0],
}

/// Opaque virtual-table handle (not implemented).
#[repr(C)]
pub struct sqlite3_vtab {
    _private: [u8; 0],
}

/// Opaque index-info object (not implemented).
#[repr(C)]
pub struct sqlite3_index_info {
    _private: [u8; 0],
}

/// Opaque snapshot object (not implemented).
#[repr(C)]
pub struct sqlite3_snapshot {
    _private: [u8; 0],
}

/// Auto-extension entry point type.
pub type AutoExtensionCallback = Option<unsafe extern "C" fn()>;

/// Register an auto-extension (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_auto_extension(_x_entry_point: AutoExtensionCallback) -> c_int {
    SQLITE_ERROR
}

/// Cancel an auto-extension (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_cancel_auto_extension(
    _x_entry_point: AutoExtensionCallback,
) -> c_int {
    0
}

/// Reset auto-extensions (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_reset_auto_extension() {
}

/// Load an extension (not supported; no dynamic loader).
///
/// # Safety
/// Pointers must be valid C strings when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_load_extension(
    _db: *mut sqlite3,
    _z_file: *const c_char,
    _z_proc: *const c_char,
    _pz_err_msg: *mut *mut c_char,
) -> c_int {
    SQLITE_ERROR
}

/// Enable or disable extension loading (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_enable_load_extension(_db: *mut sqlite3, _onoff: c_int) -> c_int {
    SQLITE_ERROR
}

/// Create a virtual-table module (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_module(
    _db: *mut sqlite3,
    _z_name: *const c_char,
    _p: *const sqlite3_module,
    _p_client_data: *mut c_void,
) -> c_int {
    SQLITE_MISUSE
}

/// Create a virtual-table module with destructor (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_module_v2(
    _db: *mut sqlite3,
    _z_name: *const c_char,
    _p: *const sqlite3_module,
    _p_client_data: *mut c_void,
    _x_destroy: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    SQLITE_MISUSE
}

/// Drop virtual-table modules (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_drop_modules(
    _db: *mut sqlite3,
    _az_keep: *mut *const c_char,
) -> c_int {
    SQLITE_MISUSE
}

/// Declare a virtual-table schema (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_declare_vtab(_db: *mut sqlite3, _z_sql: *const c_char) -> c_int {
    SQLITE_MISUSE
}

/// Return virtual-table ON CONFLICT mode.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_on_conflict(_db: *mut sqlite3) -> c_int {
    SQLITE_ERROR
}

/// Test whether a virtual-table column is unchanged.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_nochange(_ctx: *mut c_void) -> c_int {
    0
}

/// Return virtual-table DISTINCT mode.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_distinct(_info: *mut sqlite3_index_info) -> c_int {
    0
}

/// Return a virtual-table IN constraint value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_in(
    _info: *mut sqlite3_index_info,
    _i_cons: c_int,
    _b_handle: c_int,
) -> c_int {
    SQLITE_ERROR
}

/// Iterate virtual-table IN values (first).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_in_first(
    _p_val: *mut crate::value::sqlite3_value,
    _pp_out: *mut *mut crate::value::sqlite3_value,
) -> c_int {
    SQLITE_ERROR
}

/// Iterate virtual-table IN values (next).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_in_next(
    _p_val: *mut crate::value::sqlite3_value,
    _pp_out: *mut *mut crate::value::sqlite3_value,
) -> c_int {
    SQLITE_ERROR
}

/// Return RHS value for a virtual-table constraint.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_rhs_value(
    _info: *mut sqlite3_index_info,
    _i_cons: c_int,
    _pp_val: *mut *mut crate::value::sqlite3_value,
) -> c_int {
    SQLITE_ERROR
}

/// Configure a virtual table (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_config(_db: *mut sqlite3, _op: c_int) -> c_int {
    SQLITE_MISUSE
}

/// Return collation for a virtual-table constraint (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vtab_collation(
    _info: *mut sqlite3_index_info,
    _i_cons: c_int,
) -> *const c_char {
    core::ptr::null()
}

/// Find a VFS by name (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vfs_find(_z_vfs_name: *const c_char) -> *mut c_void {
    core::ptr::null_mut()
}

/// Register a VFS (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vfs_register(_p_vfs: *mut c_void, _make_dflt: c_int) -> c_int {
    SQLITE_ERROR
}

/// Unregister a VFS (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vfs_unregister(_p_vfs: *mut c_void) -> c_int {
    SQLITE_ERROR
}

/// Return the database file object for a database (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_database_file_object(
    _db: *mut sqlite3,
    _z_schema: *const c_char,
) -> *mut c_void {
    core::ptr::null_mut()
}

/// Snapshot get (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_snapshot_get(
    _db: *mut sqlite3,
    _z_schema: *const c_char,
    _pp_snapshot: *mut *mut sqlite3_snapshot,
) -> c_int {
    SQLITE_ERROR
}

/// Snapshot open (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_snapshot_open(
    _db: *mut sqlite3,
    _z_schema: *const c_char,
    _p_snapshot: *mut sqlite3_snapshot,
) -> c_int {
    SQLITE_ERROR
}

/// Snapshot free (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_snapshot_free(_p_snapshot: *mut sqlite3_snapshot) {
}

/// Snapshot compare (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_snapshot_cmp(
    _p1: *mut sqlite3_snapshot,
    _p2: *mut sqlite3_snapshot,
) -> c_int {
    0
}

/// Snapshot recover (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_snapshot_recover(_db: *mut sqlite3, _z_db: *const c_char) -> c_int {
    SQLITE_ERROR
}

/// Unlock-notify (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_unlock_notify(
    _p_blocked: *mut sqlite3,
    _x_notify: Option<unsafe extern "C" fn(*mut *mut c_void, c_int)>,
    _p_notify_arg: *mut c_void,
) -> c_int {
    SQLITE_ERROR
}

/// Rtree geometry callback registration (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_rtree_geometry_callback(
    _db: *mut sqlite3,
    _z_geom: *const c_char,
    _x_geom: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut f64, *mut c_int) -> c_int>,
    _p_context: *mut c_void,
) -> c_int {
    SQLITE_ERROR
}

/// Rtree query callback registration (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_rtree_query_callback(
    _db: *mut sqlite3,
    _z_query_func: *const c_char,
    _x_query_func: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    _p_context: *mut c_void,
    _x_destructor: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    SQLITE_ERROR
}

/// Bind a carray value (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_carray_bind(
    _stmt: *mut sqlite3_stmt,
    _i: c_int,
    _a_data: *const c_void,
    _n_data: c_int,
    _m_flags: c_int,
    _x_del: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    SQLITE_ERROR
}

/// Bind a carray value with type (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_carray_bind_v2(
    _stmt: *mut sqlite3_stmt,
    _i: c_int,
    _a_data: *const c_void,
    _n_data: c_int,
    _m_flags: c_int,
    _x_del: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    SQLITE_ERROR
}

/// Activate cerod extension (not supported).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_activate_cerod(
    _z_pass_phrase: *const c_char,
) -> c_int {
    SQLITE_ERROR
}

/// Win32 directory setting (not supported on this platform).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_win32_set_directory(
    _type: c_ulong,
    _z_value: *mut c_void,
) -> c_int {
    SQLITE_ERROR
}

/// Win32 directory setting UTF-8 (not supported on this platform).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_win32_set_directory8(
    _type: c_ulong,
    _z_value: *const c_char,
) -> c_int {
    SQLITE_ERROR
}

/// Win32 directory setting UTF-16 (not supported on this platform).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_win32_set_directory16(
    _type: c_ulong,
    _z_value: *const c_void,
) -> c_int {
    SQLITE_ERROR
}

// Minimal mprintf/vmprintf surface. We expose the names for API parity; the
// implementation returns NULL (allocation/format unsupported in this stub).
/// Formatted string allocation (stub; returns NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mprintf(_z_format: *const c_char) -> *mut c_char {
    core::ptr::null_mut()
}

/// Formatted string allocation with va_list (stub; returns NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_vmprintf(
    _z_format: *const c_char,
    _ap: *mut c_void,
) -> *mut c_char {
    core::ptr::null_mut()
}

#[cfg(target_family = "windows")]
type c_ulong = u32;
#[cfg(not(target_family = "windows"))]
type c_ulong = u64;
