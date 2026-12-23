//! Threading and process-wide initialisation.
//!
//! The engine and this ABI have no internal mutexes: a connection, statement
//! or backup handle must not be used from two threads at once. SQLite models
//! that as single-thread mode, so [`sqlite3_threadsafe`] returns 0 and the
//! mutex entry points are the no-ops SQLite provides in that mode. Callers
//! that need serialized access must synchronize themselves.
//!
//! `sqlite3_config` is variadic in SQLite. This implementation takes the
//! option id plus the two pointer-sized arguments the supported options use,
//! and supports the three thread-mode options and `SQLITE_CONFIG_LOG`;
//! options that need other arguments return `SQLITE_ERROR`.

use core::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicI32, Ordering};

/// An opaque mutex handle (`sqlite3_mutex`).
pub struct sqlite3_mutex {
    _private: u8,
}

/// The single no-op mutex handed out in single-thread mode.
static NOOP_MUTEX: sqlite3_mutex = sqlite3_mutex { _private: 0 };

/// Last requested thread mode: 0 single, 1 multi, 2 serialized.
static THREAD_MODE: AtomicI32 = AtomicI32::new(0);

/// Mutex id: a fast (non-recursive) mutex.
pub const SQLITE_MUTEX_FAST: c_int = 0;
/// Mutex id: a recursive mutex.
pub const SQLITE_MUTEX_RECURSIVE: c_int = 1;
/// Mutex id: first static mutex id.
pub const SQLITE_MUTEX_STATIC_MAIN: c_int = 2;

/// Configuration option: single-thread mode.
pub const SQLITE_CONFIG_SINGLETHREAD: c_int = 1;
/// Configuration option: multi-thread mode.
pub const SQLITE_CONFIG_MULTITHREAD: c_int = 2;
/// Configuration option: serialized mode.
pub const SQLITE_CONFIG_SERIALIZED: c_int = 3;
/// Configuration option: global error-log callback.
pub const SQLITE_CONFIG_LOG: c_int = 16;

/// Whether SQLite was compiled thread-safe (`sqlite3_threadsafe`).
///
/// Returns 0: no internal mutexes protect the engine or this ABI.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_threadsafe() -> c_int {
    0
}

/// Configures the library (`sqlite3_config`).
///
/// Accepts the thread-mode options (recording them) and
/// `SQLITE_CONFIG_LOG` (with the callback in `arg1` and its argument in
/// `arg2`). Because the real function is variadic, this fixed-arity
/// definition reads the option id and two pointer-sized arguments; options
/// that need other arguments return `SQLITE_ERROR`.
///
/// # Safety
///
/// The real function is variadic. For `SQLITE_CONFIG_LOG`, `arg1` must be
/// NULL or a valid `void(*)(void*,int,const char*)` function pointer and
/// `arg2` must remain valid while the callback is installed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_config(op: c_int, arg1: *mut c_void, arg2: *mut c_void) -> c_int {
    let mode = match op {
        SQLITE_CONFIG_SINGLETHREAD => 0,
        SQLITE_CONFIG_MULTITHREAD => 1,
        SQLITE_CONFIG_SERIALIZED => 2,
        SQLITE_CONFIG_LOG => {
            let callback = if arg1.is_null() {
                None
            } else {
                // SAFETY: arg1 is a valid log callback per the caller contract.
                Some(unsafe {
                    core::mem::transmute::<
                        *mut c_void,
                        unsafe extern "C" fn(*mut c_void, c_int, *const core::ffi::c_char),
                    >(arg1)
                })
            };
            crate::config::set_log(callback, arg2);
            return crate::SQLITE_OK;
        }
        _ => return crate::SQLITE_ERROR,
    };
    THREAD_MODE.store(mode, Ordering::Relaxed);
    crate::SQLITE_OK
}

/// Initializes the library (`sqlite3_initialize`); always succeeds.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_initialize() -> c_int {
    crate::SQLITE_OK
}

/// Shuts the library down (`sqlite3_shutdown`); nothing to release.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_shutdown() -> c_int {
    crate::SQLITE_OK
}

/// OS-layer initialisation (`sqlite3_os_init`); returns the sub-initializer
/// count (0 here).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_os_init() -> c_int {
    0
}

/// OS-layer shutdown (`sqlite3_os_end`).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_os_end() -> c_int {
    crate::SQLITE_OK
}

/// Returns a no-op mutex (`sqlite3_mutex_alloc`).
///
/// Every valid id maps to the same static no-op mutex, as in SQLite's
/// single-thread mode. A negative id returns NULL.
///
/// # Safety
///
/// The returned pointer is only valid for the mutex functions in this
/// module; it must not be dereferenced or freed by the caller.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_alloc(id: c_int) -> *mut sqlite3_mutex {
    if id < 0 {
        return core::ptr::null_mut();
    }
    (&raw const NOOP_MUTEX).cast_mut()
}

/// Releases a mutex (`sqlite3_mutex_free`); the no-op mutex is static.
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_free(mutex: *mut sqlite3_mutex) {
    let _ = mutex;
}

/// Enters a mutex (`sqlite3_mutex_enter`); no-op.
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_enter(mutex: *mut sqlite3_mutex) {
    let _ = mutex;
}

/// Tries to enter a mutex (`sqlite3_mutex_try`); always succeeds.
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_try(mutex: *mut sqlite3_mutex) -> c_int {
    let _ = mutex;
    crate::SQLITE_OK
}

/// Leaves a mutex (`sqlite3_mutex_leave`); no-op.
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_leave(mutex: *mut sqlite3_mutex) {
    let _ = mutex;
}

/// Whether a mutex is held (`sqlite3_mutex_held`); the no-op mutex always is.
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_held(mutex: *const sqlite3_mutex) -> c_int {
    let _ = mutex;
    1
}

/// Whether a mutex is not held (`sqlite3_mutex_notheld`); always false.
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_notheld(mutex: *const sqlite3_mutex) -> c_int {
    let _ = mutex;
    0
}

/// The mutex associated with a connection (`sqlite3_db_mutex`).
///
/// # Safety
///
/// `db` must be NULL or a live connection.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_mutex(db: *mut crate::sqlite3) -> *mut sqlite3_mutex {
    let _ = db;
    (&raw const NOOP_MUTEX).cast_mut()
}
