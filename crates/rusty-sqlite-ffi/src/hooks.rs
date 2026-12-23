//! Callback registration: update, commit, rollback, WAL and pre-update hooks.
//!
//! The engine has no callback hooks of its own. These functions therefore
//! implement SQLite's registration contract (store the callback and its
//! argument, return the previous argument, drop the registration when the
//! callback is NULL) but the callbacks are not invoked by statement
//! execution yet. The one exception is [`sqlite3_wal_checkpoint_v2`], which
//! drives the pager's real checkpoint operation.
//!
//! Missing core hooks, precisely:
//! - a notification from the executor when a row is inserted/updated/deleted
//!   (with the operation, table, column and rowid) for `sqlite3_update_hook`;
//! - a pre-commit / post-rollback notification for `sqlite3_commit_hook` and
//!   `sqlite3_rollback_hook` (including implicit transaction commits);
//! - before/after row images for `sqlite3_preupdate_hook`;
//! - a WAL-append notification carrying the database name and frame count for
//!   `sqlite3_wal_hook`.

use core::ffi::{c_char, c_int, c_void};

use crate::{SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK, db::sqlite3, value::sqlite3_value};

/// An update-hook callback (`xUpdate`).
pub type UpdateCallback =
    unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *const c_char, i64);
/// A commit-hook callback (`xCommit`).
pub type CommitCallback = unsafe extern "C" fn(*mut c_void) -> c_int;
/// A rollback-hook callback (`xRollback`).
pub type RollbackCallback = unsafe extern "C" fn(*mut c_void);
/// A WAL-hook callback (`xWal`).
pub type WalCallback =
    unsafe extern "C" fn(*mut c_void, *mut sqlite3, *const c_char, c_int) -> c_int;
/// A pre-update-hook callback (`xPreupdate`).
pub type PreupdateCallback = unsafe extern "C" fn(
    *mut c_void,
    *mut sqlite3,
    c_int,
    *const c_char,
    *const c_char,
    i64,
    *mut sqlite3_value,
    *mut sqlite3_value,
);

/// A registered update hook.
pub struct UpdateHook {
    #[allow(dead_code)]
    pub(crate) callback: UpdateCallback,
    pub(crate) arg: *mut c_void,
}

/// A registered commit hook.
pub struct CommitHook {
    #[allow(dead_code)]
    pub(crate) callback: CommitCallback,
    pub(crate) arg: *mut c_void,
}

/// A registered rollback hook.
pub struct RollbackHook {
    #[allow(dead_code)]
    pub(crate) callback: RollbackCallback,
    pub(crate) arg: *mut c_void,
}

/// A registered WAL hook.
pub struct WalHook {
    #[allow(dead_code)]
    pub(crate) callback: WalCallback,
    pub(crate) arg: *mut c_void,
}

/// A registered pre-update hook.
pub struct PreupdateHook {
    #[allow(dead_code)]
    pub(crate) callback: PreupdateCallback,
    pub(crate) arg: *mut c_void,
}

/// Registers the update hook (`sqlite3_update_hook`).
///
/// Returns the previous hook argument, or NULL. The callback is stored but
/// not invoked yet (see the module documentation).
///
/// # Safety
///
/// `db` must be NULL or a live connection; `callback` must be NULL or a valid
/// function pointer and `arg` must remain valid while registered.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_update_hook(
    db: *mut sqlite3,
    callback: Option<UpdateCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .update_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.update_hook = Some(UpdateHook { callback, arg });
    }
    previous
}

/// Registers the commit hook (`sqlite3_commit_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_commit_hook(
    db: *mut sqlite3,
    callback: Option<CommitCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .commit_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.commit_hook = Some(CommitHook { callback, arg });
    }
    previous
}

/// Registers the rollback hook (`sqlite3_rollback_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_rollback_hook(
    db: *mut sqlite3,
    callback: Option<RollbackCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .rollback_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.rollback_hook = Some(RollbackHook { callback, arg });
    }
    previous
}

/// Registers the WAL hook (`sqlite3_wal_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_hook(
    db: *mut sqlite3,
    callback: Option<WalCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .wal_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.wal_hook = Some(WalHook { callback, arg });
    }
    previous
}

/// Registers the pre-update hook (`sqlite3_preupdate_hook`).
///
/// Returns the previous hook argument, or NULL.
///
/// # Safety
///
/// See [`sqlite3_update_hook`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_preupdate_hook(
    db: *mut sqlite3,
    callback: Option<PreupdateCallback>,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let previous = db
        .preupdate_hook
        .take()
        .map_or(core::ptr::null_mut(), |hook| hook.arg);
    if let Some(callback) = callback {
        db.preupdate_hook = Some(PreupdateHook { callback, arg });
    }
    previous
}

/// Sets the WAL auto-checkpoint threshold in pages (`sqlite3_wal_autocheckpoint`).
///
/// The value is stored; the pager performs its own automatic checkpoint when
/// the log grows, so the FFI threshold is not consulted.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_autocheckpoint(db: *mut sqlite3, n: c_int) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    unsafe { &mut *db }.wal_autocheckpoint = n.max(0);
    SQLITE_OK
}

/// Checkpoints a WAL database (`sqlite3_wal_checkpoint_v2`).
///
/// Calls the pager's real checkpoint. `pn_log` and `pn_ckpt` receive 0 on
/// success because the pager does not report frame counts. The `mode`
/// argument is accepted; TRUNCATE/RESTART behave like PASSIVE.
///
/// # Safety
///
/// `db` must be NULL or a live connection; `z_db` must be NULL or a valid
/// NUL-terminated string; `pn_log` and `pn_ckpt` must be NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_checkpoint_v2(
    db: *mut sqlite3,
    z_db: *const c_char,
    _mode: c_int,
    pn_log: *mut c_int,
    pn_ckpt: *mut c_int,
) -> c_int {
    if !pn_log.is_null() {
        // SAFETY: writable per the caller contract.
        unsafe { *pn_log = -1 };
    }
    if !pn_ckpt.is_null() {
        // SAFETY: writable per the caller contract.
        unsafe { *pn_ckpt = -1 };
    }
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    if !z_db.is_null() {
        // SAFETY: z_db is a valid C string per the caller contract.
        let name = unsafe { core::ffi::CStr::from_ptr(z_db) }.to_bytes();
        if !name.eq_ignore_ascii_case(b"main") {
            db.set_error(SQLITE_ERROR, "unknown database");
            return SQLITE_ERROR;
        }
    }
    let Some(pager) = db.pager.as_mut() else {
        db.set_error(SQLITE_MISUSE, "database connection is not open");
        return SQLITE_MISUSE;
    };
    match pager.checkpoint() {
        Ok(()) => {
            if !pn_log.is_null() {
                // SAFETY: writable per the caller contract.
                unsafe { *pn_log = 0 };
            }
            if !pn_ckpt.is_null() {
                // SAFETY: writable per the caller contract.
                unsafe { *pn_ckpt = 0 };
            }
            SQLITE_OK
        }
        Err(err) => {
            let code = crate::error::code_for(&err);
            db.set_error(code, crate::error::message_for(&err));
            code
        }
    }
}

/// Checkpoints a WAL database (`sqlite3_wal_checkpoint`).
///
/// # Safety
///
/// `db` must be NULL or a live connection and `z_db` must be NULL or a valid
/// NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_wal_checkpoint(db: *mut sqlite3, z_db: *const c_char) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_wal_checkpoint_v2(db, z_db, 0, core::ptr::null_mut(), core::ptr::null_mut()) }
}
