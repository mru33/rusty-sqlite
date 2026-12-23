//! Memory helpers shared by the C ABI.
//!
//! Every buffer handed to C carries a small header with its length, so
//! [`sqlite3_free`] can release it without the caller passing a size. The
//! header is also what lets [`crate::sqlite3_serialize`] return an arbitrary
//! byte image (which may contain NULs) rather than a NUL-terminated string.

use core::ffi::{c_char, c_int, c_void};
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ptr;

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
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_free(pointer: *mut c_void) {
    free_raw(pointer);
}

/// Allocates `n` bytes (`sqlite3_malloc`).
///
/// The memory is zeroed and released with [`sqlite3_free`]. A negative size
/// returns NULL.
///
/// # Safety
///
/// The caller owns the returned buffer and must not use it after freeing it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_malloc(n: c_int) -> *mut c_void {
    if n <= 0 {
        return ptr::null_mut();
    }
    alloc_raw(n as usize)
}

/// Allocates `n` bytes with a 64-bit size (`sqlite3_malloc64`).
///
/// # Safety
///
/// See [`sqlite3_malloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_malloc64(n: u64) -> *mut c_void {
    if n == 0 {
        return ptr::null_mut();
    }
    let Ok(n) = usize::try_from(n) else {
        return ptr::null_mut();
    };
    alloc_raw(n)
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
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_realloc(pointer: *mut c_void, n: c_int) -> *mut c_void {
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
}

/// Resizes an allocation with a 64-bit size (`sqlite3_realloc64`).
///
/// # Safety
///
/// See [`sqlite3_realloc`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_realloc64(pointer: *mut c_void, n: u64) -> *mut c_void {
    if pointer.is_null() {
        // SAFETY: forwarded contract.
        return unsafe { sqlite3_malloc64(n) };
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

/// Usable size of an allocation (`sqlite3_msize`); 0 for NULL.
///
/// # Safety
///
/// `pointer` must be NULL or a live allocation from this crate.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_msize(pointer: *mut c_void) -> u64 {
    allocation_size(pointer) as u64
}
