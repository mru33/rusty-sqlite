//! Threading and process-wide initialisation.
//!
//! The engine keeps connection state in each pager and has no process-wide
//! mutable state that would race between independent connections, but
//! connections and statements are `Rc`/`&mut` based with no connection mutex,
//! so each connection (and its statements) must be used by one thread at a
//! time and [`sqlite3_threadsafe`] returns 0 (single-thread mode). The
//! [`sqlite3_mutex`] family provides real fast, recursive and static mutexes
//! for API compatibility, but the mutexes are not wired into connections;
//! callers that need serialized access to a connection must synchronize it
//! themselves.
//!
//! `sqlite3_config` is variadic in SQLite. This implementation takes the
//! option id plus the two pointer-sized arguments the supported options use,
//! and supports the three thread-mode options and `SQLITE_CONFIG_LOG`;
//! options that need other arguments return `SQLITE_ERROR`.

use core::ffi::{c_int, c_void};
use std::{
    sync::{Condvar, LazyLock, Mutex, MutexGuard},
    thread::ThreadId,
};

/// An opaque mutex handle (`sqlite3_mutex`).
pub struct sqlite3_mutex {
    recursive: bool,
    is_static: bool,
    state: Mutex<MutexState>,
    wake: Condvar,
}

#[derive(Default)]
struct MutexState {
    owner: Option<ThreadId>,
    depth: u32,
}

impl sqlite3_mutex {
    fn new(recursive: bool, is_static: bool) -> Self {
        Self {
            recursive,
            is_static,
            state: Mutex::new(MutexState::default()),
            wake: Condvar::new(),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, MutexState> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn enter(&self) {
        let current = std::thread::current().id();
        let mut state = self.lock_state();
        loop {
            match state.owner {
                None => {
                    state.owner = Some(current);
                    state.depth = 1;
                    return;
                }
                Some(owner) if owner == current => {
                    if self.recursive {
                        state.depth = state.depth.saturating_add(1);
                    }
                    return;
                }
                Some(_) => {
                    state = self.wake.wait(state).unwrap_or_else(|err| err.into_inner());
                }
            }
        }
    }

    fn try_enter(&self) -> bool {
        let current = std::thread::current().id();
        let mut state = self.lock_state();
        match state.owner {
            None => {
                state.owner = Some(current);
                state.depth = 1;
                true
            }
            Some(owner) if owner == current && self.recursive => {
                state.depth = state.depth.saturating_add(1);
                true
            }
            Some(_) => false,
        }
    }

    fn leave(&self) {
        let current = std::thread::current().id();
        let mut state = self.lock_state();
        if state.owner != Some(current) {
            return;
        }
        if state.depth > 1 {
            state.depth -= 1;
        } else {
            state.owner = None;
            state.depth = 0;
            self.wake.notify_one();
        }
    }

    fn held(&self) -> bool {
        let current = std::thread::current().id();
        self.lock_state().owner == Some(current)
    }
}

/// Static mutex ids start at [`SQLITE_MUTEX_STATIC_MAIN`] and end at 13.
const STATIC_MUTEX_MIN: c_int = 2;
const STATIC_MUTEX_COUNT: usize = 12;

static STATIC_MUTEXES: LazyLock<[sqlite3_mutex; STATIC_MUTEX_COUNT]> =
    LazyLock::new(|| std::array::from_fn(|_| sqlite3_mutex::new(true, true)));

/// Address of one shared static mutex.
fn static_mutex(index: usize) -> *mut sqlite3_mutex {
    let array: &'static [sqlite3_mutex; STATIC_MUTEX_COUNT] = &STATIC_MUTEXES;
    std::ptr::from_ref(&array[index]).cast_mut()
}

/// Last requested thread mode: 0 single, 1 multi, 2 serialized.
static THREAD_MODE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(2);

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

unsafe fn sqlite3_threadsafe_inner() -> c_int {

    0
}

/// Whether SQLite was compiled thread-safe (`sqlite3_threadsafe`).
///
/// Returns 0 (`SQLITE_THREADSAFE=0`, single-thread mode): each connection and
/// its statements are `Rc`/`&mut` based and must be used from one thread at a
/// time, because the engine has no connection mutex. The standalone
/// [`sqlite3_mutex`] primitives are provided for API compatibility but are not
/// wired into connections.
///
/// # Safety
///
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_threadsafe() -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_threadsafe_inner() })
}

unsafe fn sqlite3_config_inner(op: c_int, arg1: *mut c_void, arg2: *mut c_void) -> c_int {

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
    THREAD_MODE.store(mode, std::sync::atomic::Ordering::Relaxed);
    crate::SQLITE_OK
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
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_config(op: c_int, arg1: *mut c_void, arg2: *mut c_void) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_config_inner(op, arg1, arg2) })
}

unsafe fn sqlite3_initialize_inner() -> c_int {

    crate::SQLITE_OK
}

/// Initializes the library (`sqlite3_initialize`); always succeeds.
///
/// # Safety
///
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_initialize() -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_initialize_inner() })
}

unsafe fn sqlite3_shutdown_inner() -> c_int {

    crate::SQLITE_OK
}

/// Shuts the library down (`sqlite3_shutdown`); nothing to release.
///
/// # Safety
///
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_shutdown() -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_shutdown_inner() })
}

unsafe fn sqlite3_os_init_inner() -> c_int {

    0
}

/// OS-layer initialisation (`sqlite3_os_init`); returns the sub-initializer
/// count (0 here).
///
/// # Safety
///
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_os_init() -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_os_init_inner() })
}

unsafe fn sqlite3_os_end_inner() -> c_int {

    crate::SQLITE_OK
}

/// OS-layer shutdown (`sqlite3_os_end`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_os_end() -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_os_end_inner() })
}

unsafe fn sqlite3_mutex_alloc_inner(id: c_int) -> *mut sqlite3_mutex {

    match id {
        SQLITE_MUTEX_FAST => Box::into_raw(Box::new(sqlite3_mutex::new(false, false))),
        SQLITE_MUTEX_RECURSIVE => Box::into_raw(Box::new(sqlite3_mutex::new(true, false))),
        id if id >= STATIC_MUTEX_MIN
            && ((id - STATIC_MUTEX_MIN) as usize) < STATIC_MUTEX_COUNT =>
        {
            static_mutex((id - STATIC_MUTEX_MIN) as usize)
        }
        _ => std::ptr::null_mut(),
    }
}

/// Allocates a mutex (`sqlite3_mutex_alloc`).
///
/// `SQLITE_MUTEX_FAST` (0) and `SQLITE_MUTEX_RECURSIVE` (1) allocate a new
/// mutex that must be released with [`sqlite3_mutex_free`]. Static ids 2
/// through 13 return the shared static mutexes. Other ids return NULL.
///
/// # Safety
///
/// The returned pointer is only valid for the mutex functions in this module.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_alloc(id: c_int) -> *mut sqlite3_mutex {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_mutex_alloc_inner(id) })
}

unsafe fn sqlite3_mutex_free_inner(mutex: *mut sqlite3_mutex) {

    if mutex.is_null() {
        return;
    }
    // SAFETY: mutex is live per the caller contract.
    if unsafe { &*mutex }.is_static {
        return;
    }
    // SAFETY: dynamic mutexes came from Box::into_raw and are freed once.
    drop(unsafe { Box::from_raw(mutex) });
}

/// Releases a mutex (`sqlite3_mutex_free`).
///
/// Static mutexes are ignored; dynamic mutexes come from `Box::into_raw`.
///
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`] that
/// has not been freed.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_free(mutex: *mut sqlite3_mutex) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_mutex_free_inner(mutex) })
}

unsafe fn sqlite3_mutex_enter_inner(mutex: *mut sqlite3_mutex) {

    if !mutex.is_null() {
        // SAFETY: mutex is live per the caller contract.
        unsafe { &*mutex }.enter();
    }
}

/// Enters a mutex (`sqlite3_mutex_enter`).
///
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_enter(mutex: *mut sqlite3_mutex) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_mutex_enter_inner(mutex) })
}

unsafe fn sqlite3_mutex_try_inner(mutex: *mut sqlite3_mutex) -> c_int {

    if mutex.is_null() {
        return crate::SQLITE_MISUSE;
    }
    // SAFETY: mutex is live per the caller contract.
    if unsafe { &*mutex }.try_enter() {
        crate::SQLITE_OK
    } else {
        crate::SQLITE_BUSY
    }
}

/// Tries to enter a mutex (`sqlite3_mutex_try`).
///
/// Returns `SQLITE_OK` when acquired and `SQLITE_BUSY` when another thread
/// (or, for a fast mutex, this thread) holds it.
///
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_try(mutex: *mut sqlite3_mutex) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_mutex_try_inner(mutex) })
}

unsafe fn sqlite3_mutex_leave_inner(mutex: *mut sqlite3_mutex) {

    if !mutex.is_null() {
        // SAFETY: mutex is live per the caller contract.
        unsafe { &*mutex }.leave();
    }
}

/// Leaves a mutex (`sqlite3_mutex_leave`).
///
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_leave(mutex: *mut sqlite3_mutex) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3_mutex_leave_inner(mutex) })
}

unsafe fn sqlite3_mutex_held_inner(mutex: *const sqlite3_mutex) -> c_int {

    if mutex.is_null() {
        return 0;
    }
    // SAFETY: mutex is live per the caller contract.
    c_int::from(unsafe { &*mutex }.held())
}

/// Whether a mutex is held by the calling thread (`sqlite3_mutex_held`).
///
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_held(mutex: *const sqlite3_mutex) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_mutex_held_inner(mutex) })
}

unsafe fn sqlite3_mutex_notheld_inner(mutex: *const sqlite3_mutex) -> c_int {

    if mutex.is_null() {
        return 1;
    }
    // SAFETY: mutex is live per the caller contract.
    c_int::from(!unsafe { &*mutex }.held())
}

/// Whether a mutex is not held by the calling thread
/// (`sqlite3_mutex_notheld`).
///
/// # Safety
///
/// `mutex` must be NULL or a pointer returned by [`sqlite3_mutex_alloc`].
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_mutex_notheld(mutex: *const sqlite3_mutex) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_mutex_notheld_inner(mutex) })
}

unsafe fn sqlite3_db_mutex_inner(db: *mut crate::sqlite3) -> *mut sqlite3_mutex {

    if db.is_null() {
        return std::ptr::null_mut();
    }
    static_mutex(0)
}

/// The mutex associated with a connection (`sqlite3_db_mutex`).
///
/// Returns the shared static main mutex, which is never freed.
///
/// # Safety
///
/// `db` must be NULL or a live connection.
/// Callers must uphold the inner contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_mutex(db: *mut crate::sqlite3) -> *mut sqlite3_mutex {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe { sqlite3_db_mutex_inner(db) })
}
