//! Memory helpers shared by the C ABI.
//!
//! Every buffer handed to C carries a small header with its length, so
//! [`sqlite3_free`] can release it without the caller passing a size. The
//! header is also what lets [`crate::sqlite3_serialize`] return an arbitrary
//! byte image (which may contain NULs) rather than a NUL-terminated string.

use core::ffi::{c_char, c_int, c_void};
use std::alloc::{GlobalAlloc, Layout, System, alloc_zeroed, dealloc};
use std::ptr;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

/// Bytes currently allocated through the Rust allocator.
static MEMORY_USED: AtomicUsize = AtomicUsize::new(0);
/// Peak of [`MEMORY_USED`].
static MEMORY_PEAK: AtomicUsize = AtomicUsize::new(0);
/// Number of live allocations.
static ALLOCATION_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Peak number of live allocations.
static ALLOCATION_PEAK: AtomicUsize = AtomicUsize::new(0);
/// Largest single allocation requested so far.
static MALLOC_SIZE_PEAK: AtomicUsize = AtomicUsize::new(0);
/// Advisory hard heap limit in bytes (0 or negative means none).
static HARD_LIMIT: AtomicI64 = AtomicI64::new(0);
/// Advisory soft heap limit in bytes (0 or negative means none).
static SOFT_LIMIT: AtomicI64 = AtomicI64::new(0);

/// Allocator that tracks the current and peak heap use for
/// `sqlite3_memory_used`/`sqlite3_status`.
pub struct CountingAllocator;

fn note_memory_used(used: usize) {
    let mut peak = MEMORY_PEAK.load(Ordering::Relaxed);
    while used > peak {
        match MEMORY_PEAK.compare_exchange_weak(peak, used, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(current) => peak = current,
        }
    }
}

fn record_allocation(size: usize) {
    let used = MEMORY_USED.fetch_add(size, Ordering::Relaxed) + size;
    let count = ALLOCATION_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    ALLOCATION_PEAK.fetch_max(count, Ordering::Relaxed);
    MALLOC_SIZE_PEAK.fetch_max(size, Ordering::Relaxed);
    note_memory_used(used);
}

fn record_free(size: usize) {
    MEMORY_USED.fetch_sub(size, Ordering::Relaxed);
    ALLOCATION_COUNT.fetch_sub(1, Ordering::Relaxed);
}

// SAFETY: every method forwards to the system allocator and only adds atomic
// bookkeeping around it; the returned pointers have exactly the layout the
// caller asked for.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded to the system allocator with the same layout.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            record_allocation(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded to the system allocator with the same layout.
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            record_allocation(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: pointer/layout came from this allocator per the contract.
        unsafe { System.dealloc(pointer, layout) };
        record_free(layout.size());
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: pointer/layout are live and new_size is valid per the
        // GlobalAlloc contract.
        let fresh = unsafe { System.realloc(pointer, layout, new_size) };
        if !fresh.is_null() {
            MALLOC_SIZE_PEAK.fetch_max(new_size, Ordering::Relaxed);
            let used = if new_size >= layout.size() {
                MEMORY_USED.fetch_add(new_size - layout.size(), Ordering::Relaxed)
                    + (new_size - layout.size())
            } else {
                MEMORY_USED.fetch_sub(layout.size() - new_size, Ordering::Relaxed)
                    - (layout.size() - new_size)
            };
            note_memory_used(used);
        }
        fresh
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Alignment and size of the length header in front of every allocation.
const HEADER: usize = 16;

fn layout_for(size: usize) -> Option<Layout> {
    let total = size.checked_add(HEADER)?;
    Layout::from_size_align(total, HEADER).ok()
}

/// Allocates `size` zeroed bytes owned by the C side.
///
/// The result is released with [`sqlite3_free`]. Returns NULL when the size
/// overflows or the allocator fails.
pub(crate) fn alloc_raw(size: usize) -> *mut c_void {
    if size == 0 {
        // Like malloc(0) in SQLite: no usable buffer.
        return ptr::null_mut();
    }
    let Some(layout) = layout_for(size) else {
        return ptr::null_mut();
    };
    // SAFETY: the layout has non-zero size (the header) and a valid align.
    unsafe {
        let base = alloc_zeroed(layout);
        if base.is_null() {
            return ptr::null_mut();
        }
        base.cast::<usize>().write(size);
        base.add(HEADER).cast::<c_void>()
    }
}

/// Copies `bytes` into a C-owned allocation.
///
/// The bytes are copied verbatim (no terminator is added); use this for both
/// NUL-terminated strings and binary images. Released with [`sqlite3_free`].
pub(crate) fn alloc_bytes(bytes: &[u8]) -> *mut c_char {
    let pointer = alloc_raw(bytes.len()).cast::<c_char>();
    if pointer.is_null() {
        return pointer;
    }
    if !bytes.is_empty() {
        // SAFETY: alloc_raw reserved exactly bytes.len() writable bytes at the
        // returned pointer (page-aligned beyond a 16-byte header).
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len()) };
    }
    pointer
}

/// The usable size of an allocation made by [`alloc_raw`].
pub(crate) fn allocation_size(pointer: *mut c_void) -> usize {
    if pointer.is_null() {
        return 0;
    }
    // SAFETY: pointer came from alloc_raw, whose header sits 16 bytes before
    // the data and holds the requested size.
    unsafe { pointer.cast::<u8>().sub(HEADER).cast::<usize>().read() }
}

/// Frees an allocation made by [`alloc_raw`] or [`alloc_bytes`].
pub(crate) fn free_raw(pointer: *mut c_void) {
    if pointer.is_null() {
        return;
    }
    // SAFETY: pointer came from alloc_raw/alloc_bytes; the header stores the
    // exact requested size, so the layout matches the original allocation.
    unsafe {
        let base = pointer.cast::<u8>().sub(HEADER);
        let size = base.cast::<usize>().read();
        let Some(layout) = layout_for(size) else {
            return;
        };
        dealloc(base, layout);
    }
}

/// Releases memory allocated by this crate (`sqlite3_free`).
///
/// Accepts pointers from [`sqlite3_malloc`], [`sqlite3_serialize`],
/// [`crate::sqlite3_expanded_sql`] and the `errmsg` output of
/// [`crate::sqlite3_exec`]. A NULL pointer is ignored, as in SQLite.
///
/// # Safety
///
/// `pointer` must be NULL or a pointer returned by this crate that has not
/// been freed yet.
/// Panic-guarded `sqlite3_free` entry point. A Rust panic from the engine is
/// converted to `ptr::null_mut()` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `pointer` must be NULL or a live allocation from the `sqlite3_malloc`
/// family.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_free(pointer: *mut c_void) {
    crate::ffi_catch_unwind((), || unsafe {
        free_raw(pointer);
    });
}

unsafe fn sqlite3_malloc_inner(n: c_int) -> *mut c_void {
    if n <= 0 {
        return ptr::null_mut();
    }
    alloc_raw(n as usize)
}

/// Allocates `n` bytes (`sqlite3_malloc`).
///
/// The memory is zeroed and released with [`sqlite3_free`]. A negative size
/// returns NULL.
///
/// # Safety
///
/// The caller owns the returned buffer and must not use it after freeing it.
/// Callers must uphold the inner contract; see [`sqlite3_malloc_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_malloc(n: c_int) -> *mut c_void {
    crate::ffi_catch_unwind(ptr::null_mut(), || unsafe { sqlite3_malloc_inner(n) })
}

unsafe fn sqlite3_malloc64_inner(n: u64) -> *mut c_void {
    if n == 0 {
        return ptr::null_mut();
    }
    let Ok(n) = usize::try_from(n) else {
        return ptr::null_mut();
    };
    alloc_raw(n)
}

/// Allocates `n` bytes with a 64-bit size (`sqlite3_malloc64`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_malloc64_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_malloc64(n: u64) -> *mut c_void {
    crate::ffi_catch_unwind(ptr::null_mut(), || unsafe { sqlite3_malloc64_inner(n) })
}

/// Resizes an allocation from [`sqlite3_malloc`] (`sqlite3_realloc`).
///
/// New bytes are zeroed. A NULL pointer behaves like [`sqlite3_malloc`], and
/// a non-positive size frees the buffer and returns NULL.
///
/// # Safety
///
/// `pointer` must be NULL or a live allocation from the `sqlite3_malloc`
/// family.
/// Panic-guarded `sqlite3_realloc` entry point. A Rust panic from the engine is
/// converted to `ptr::null_mut()` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `pointer` must be NULL or a live allocation from the `sqlite3_malloc`
/// family.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_realloc(pointer: *mut c_void, n: c_int) -> *mut c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        if pointer.is_null() {
            // SAFETY: forwarded contract; allocation is independent of a buffer.
            return unsafe { sqlite3_malloc(n) };
        }
        if n <= 0 {
            free_raw(pointer);
            return ptr::null_mut();
        }
        // SAFETY: pointer is a live allocation per the caller contract.
        unsafe { realloc_raw(pointer, n as usize) }
    })
}

unsafe fn sqlite3_realloc64_inner(pointer: *mut c_void, n: u64) -> *mut c_void {
    if pointer.is_null() {
        // SAFETY: forwarded contract.
        return unsafe { sqlite3_malloc64_inner(n) };
    }
    if n == 0 {
        free_raw(pointer);
        return ptr::null_mut();
    }
    let Ok(n) = usize::try_from(n) else {
        return ptr::null_mut();
    };
    // SAFETY: pointer is a live allocation per the caller contract.
    unsafe { realloc_raw(pointer, n) }
}

/// Resizes an allocation with a 64-bit size (`sqlite3_realloc64`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_realloc64_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_realloc64(pointer: *mut c_void, n: u64) -> *mut c_void {
    crate::ffi_catch_unwind(ptr::null_mut(), || unsafe {
        sqlite3_realloc64_inner(pointer, n)
    })
}

unsafe fn realloc_raw(pointer: *mut c_void, size: usize) -> *mut c_void {
    // SAFETY: pointer is live per the caller contract.
    let old_size = allocation_size(pointer);
    let fresh = alloc_raw(size);
    if fresh.is_null() {
        return ptr::null_mut();
    }
    let copy = old_size.min(size);
    if copy > 0 {
        // SAFETY: both buffers hold at least copy bytes.
        unsafe { ptr::copy_nonoverlapping(pointer.cast::<u8>(), fresh.cast::<u8>(), copy) };
    }
    free_raw(pointer);
    fresh
}

unsafe fn sqlite3_msize_inner(pointer: *mut c_void) -> u64 {
    allocation_size(pointer) as u64
}

/// Usable size of an allocation (`sqlite3_msize`); 0 for NULL.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_msize_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_msize(pointer: *mut c_void) -> u64 {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_msize_inner(pointer) })
}

/// `sqlite3_status` op: bytes of heap in use.
pub const SQLITE_STATUS_MEMORY_USED: c_int = 0;
/// `sqlite3_status` op: page cache slots in use (not tracked).
pub const SQLITE_STATUS_PAGECACHE_USED: c_int = 1;
/// `sqlite3_status` op: page cache overflow (not tracked).
pub const SQLITE_STATUS_PAGECACHE_OVERFLOW: c_int = 2;
/// `sqlite3_status` op: largest single allocation.
pub const SQLITE_STATUS_MALLOC_SIZE: c_int = 5;
/// `sqlite3_status` op: parser stack depth (not tracked).
pub const SQLITE_STATUS_PARSER_STACK: c_int = 6;
/// `sqlite3_status` op: page cache size (not tracked).
pub const SQLITE_STATUS_PAGECACHE_SIZE: c_int = 7;
/// `sqlite3_status` op: scratch memory size (not tracked).
pub const SQLITE_STATUS_SCRATCH_SIZE: c_int = 8;
/// `sqlite3_status` op: number of live allocations.
pub const SQLITE_STATUS_MALLOC_COUNT: c_int = 9;

unsafe fn sqlite3_status64_inner(
    op: c_int,
    current: *mut i64,
    highwater: *mut i64,
    reset_flag: c_int,
) -> c_int {
    let (now, high) = match op {
        SQLITE_STATUS_MEMORY_USED => (
            MEMORY_USED.load(Ordering::Relaxed) as i64,
            MEMORY_PEAK.load(Ordering::Relaxed) as i64,
        ),
        SQLITE_STATUS_MALLOC_COUNT => (
            ALLOCATION_COUNT.load(Ordering::Relaxed) as i64,
            ALLOCATION_PEAK.load(Ordering::Relaxed) as i64,
        ),
        SQLITE_STATUS_MALLOC_SIZE => (
            0,
            MALLOC_SIZE_PEAK.load(Ordering::Relaxed) as i64,
        ),
        SQLITE_STATUS_PAGECACHE_USED
        | SQLITE_STATUS_PAGECACHE_OVERFLOW
        | SQLITE_STATUS_PARSER_STACK
        | SQLITE_STATUS_PAGECACHE_SIZE
        | SQLITE_STATUS_SCRATCH_SIZE => (0, 0),
        _ => return crate::error::SQLITE_MISUSE,
    };
    if reset_flag != 0 {
        match op {
            SQLITE_STATUS_MEMORY_USED => {
                MEMORY_PEAK.store(MEMORY_USED.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            SQLITE_STATUS_MALLOC_COUNT => {
                ALLOCATION_PEAK.store(ALLOCATION_COUNT.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            SQLITE_STATUS_MALLOC_SIZE => {
                MALLOC_SIZE_PEAK.store(0, Ordering::Relaxed);
            }
            _ => {}
        }
    }
    if !current.is_null() {
        // SAFETY: current is writable per the caller contract.
        unsafe { *current = now };
    }
    if !highwater.is_null() {
        // SAFETY: highwater is writable per the caller contract.
        unsafe { *highwater = high };
    }
    crate::error::SQLITE_OK
}

/// Heap statistics (`sqlite3_status64`).
///
/// `SQLITE_STATUS_MEMORY_USED`, `SQLITE_STATUS_MALLOC_COUNT` and
/// `SQLITE_STATUS_MALLOC_SIZE` report real counters from the crate
/// allocator; the page-cache and scratch ops are recognised but report 0
/// because the engine exposes no such counters. Unknown ops return
/// `SQLITE_MISUSE`, like SQLite.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_status64_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_status64(
    op: c_int,
    current: *mut i64,
    highwater: *mut i64,
    reset_flag: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::error::SQLITE_ERROR, || unsafe {
        sqlite3_status64_inner(op, current, highwater, reset_flag)
    })
}

unsafe fn sqlite3_status_inner(
    op: c_int,
    current: *mut c_int,
    highwater: *mut c_int,
    reset_flag: c_int,
) -> c_int {
    let mut now = 0i64;
    let mut high = 0i64;
    // SAFETY: the outputs are local and writable.
    let code = unsafe { sqlite3_status64_inner(op, &mut now, &mut high, reset_flag) };
    if code == crate::error::SQLITE_OK {
        if !current.is_null() {
            // SAFETY: current is writable per the caller contract.
            unsafe { *current = c_int::try_from(now).unwrap_or(c_int::MAX) };
        }
        if !highwater.is_null() {
            // SAFETY: highwater is writable per the caller contract.
            unsafe { *highwater = c_int::try_from(high).unwrap_or(c_int::MAX) };
        }
    }
    code
}

/// Heap statistics, 32-bit form (`sqlite3_status`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_status_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_status(
    op: c_int,
    current: *mut c_int,
    highwater: *mut c_int,
    reset_flag: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::error::SQLITE_ERROR, || unsafe {
        sqlite3_status_inner(op, current, highwater, reset_flag)
    })
}

fn sqlite3_memory_used_inner() -> i64 {
    MEMORY_USED.load(Ordering::Relaxed) as i64
}

/// Bytes of heap currently in use (`sqlite3_memory_used`).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_memory_used() -> i64 {
    crate::ffi_catch_unwind(0, sqlite3_memory_used_inner)
}

fn sqlite3_memory_highwater_inner(reset_flag: c_int) -> i64 {
    let peak = MEMORY_PEAK.load(Ordering::Relaxed) as i64;
    if reset_flag != 0 {
        MEMORY_PEAK.store(MEMORY_USED.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    peak
}

/// Peak heap use (`sqlite3_memory_highwater`).
///
/// A non-zero `reset_flag` resets the peak to the current value.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_memory_highwater(reset_flag: c_int) -> i64 {
    crate::ffi_catch_unwind(0, || sqlite3_memory_highwater_inner(reset_flag))
}

fn sqlite3_release_memory_inner(_n: c_int) -> c_int {
    0
}

/// Attempts to free `n` bytes of heap (`sqlite3_release_memory`).
///
/// The allocator has no reclaimable caches, so this frees nothing and
/// returns 0.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_release_memory(n: c_int) -> c_int {
    crate::ffi_catch_unwind(0, || sqlite3_release_memory_inner(n))
}

fn sqlite3_hard_heap_limit64_inner(limit: i64) -> i64 {
    if limit < 0 {
        return HARD_LIMIT.load(Ordering::Relaxed);
    }
    HARD_LIMIT.swap(limit, Ordering::Relaxed)
}

/// Sets or queries the hard heap limit (`sqlite3_hard_heap_limit64`).
///
/// A negative argument queries without changing the limit; 0 disables it.
/// Returns the previous limit (0 when none). The limit is advisory: the Rust
/// allocator cannot turn a failed allocation into `SQLITE_NOMEM`.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_hard_heap_limit64(limit: i64) -> i64 {
    crate::ffi_catch_unwind(0, || sqlite3_hard_heap_limit64_inner(limit))
}

fn sqlite3_soft_heap_limit64_inner(limit: i64) -> i64 {
    if limit < 0 {
        return SOFT_LIMIT.load(Ordering::Relaxed);
    }
    SOFT_LIMIT.swap(limit, Ordering::Relaxed)
}

/// Sets or queries the soft heap limit (`sqlite3_soft_heap_limit64`).
///
/// Same argument convention as [`sqlite3_hard_heap_limit64`]. The limit is
/// advisory in this engine.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_soft_heap_limit64(limit: i64) -> i64 {
    crate::ffi_catch_unwind(0, || sqlite3_soft_heap_limit64_inner(limit))
}
