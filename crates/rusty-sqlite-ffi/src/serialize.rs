//! `sqlite3_serialize` / `sqlite3_deserialize`: the database image in memory.
//!
//! Serialization reads every page through the pager, so the result is a valid
//! SQLite file image including the header, freelist and (for WAL databases)
//! the latest committed frames. Deserialization replaces the connection's
//! pager: an in-memory connection gets a fresh in-memory pager built from the
//! image, and a file-backed connection has the image written to its file and
//! the pager reopened.

use core::ffi::{c_char, c_int};
use std::path::{Path, PathBuf};

use rusty_sqlite::storage::pager::Pager;

use crate::{
    SQLITE_ERROR, SQLITE_MISUSE, SQLITE_NOTADB, SQLITE_OK, db::sqlite3, memory::alloc_bytes,
};

/// `sqlite3_serialize` flag: return a pointer to internal memory instead of a
/// copy. Not supported (the engine has no stable single-buffer image).
pub const SQLITE_SERIALIZE_NOCOPY: u32 = 0x0000_0001;

/// `sqlite3_deserialize` flag: the input buffer is released with
/// `sqlite3_free` when the connection closes.
pub const SQLITE_DESERIALIZE_FREEONCLOSE: u32 = 0x0000_0001;
/// `sqlite3_deserialize` flag: the input buffer may grow. Accepted; the image
/// is copied so the original buffer is never resized.
pub const SQLITE_DESERIALIZE_RESIZEABLE: u32 = 0x0000_0002;
/// `sqlite3_deserialize` flag: open the database read-only.
pub const SQLITE_DESERIALIZE_READONLY: u32 = 0x0000_0004;

const MAGIC: &[u8] = b"SQLite format 3\0";

/// Whether a schema name addresses the main database.
///
/// # Safety
///
/// `name` must be NULL or a valid NUL-terminated string.
unsafe fn is_main(name: *const c_char) -> bool {
    if name.is_null() {
        return true;
    }
    // SAFETY: name is a valid C string per the caller contract.
    unsafe { core::ffi::CStr::from_ptr(name) }
        .to_bytes()
        .eq_ignore_ascii_case(b"main")
}

/// Sidecar files removed when a database image is installed.
fn remove_sidecars(path: &Path) {
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

unsafe fn sqlite3_serialize_inner(
    db: *mut sqlite3,
    z_schema: *const c_char,
    pi_size: *mut i64,
    m_flags: u32,
) -> *mut u8 {
    if !pi_size.is_null() {
        // SAFETY: writable per the caller contract.
        unsafe { *pi_size = 0 };
    }
    if db.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: z_schema is NULL or a valid C string.
    if !unsafe { is_main(z_schema) } {
        return core::ptr::null_mut();
    }
    if m_flags & SQLITE_SERIALIZE_NOCOPY != 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    let Some(pager) = db.pager.as_mut() else {
        return core::ptr::null_mut();
    };
    let page_count = pager.db_size_pages();
    if page_count == 0 {
        return core::ptr::null_mut();
    }
    let mut image = Vec::new();
    for page in 1..=page_count {
        match pager.read_page(page) {
            Ok(bytes) => image.extend_from_slice(&bytes),
            Err(err) => {
                db.set_error(
                    crate::error::code_for(&err),
                    crate::error::message_for(&err),
                );
                return core::ptr::null_mut();
            }
        }
    }
    let size = image.len();
    let buffer = alloc_bytes(&image);
    if buffer.is_null() {
        return core::ptr::null_mut();
    }
    if !pi_size.is_null() {
        // SAFETY: writable per the caller contract.
        unsafe { *pi_size = i64::try_from(size).unwrap_or(i64::MAX) };
    }
    buffer.cast::<u8>()
}

/// Returns the database image as a byte buffer (`sqlite3_serialize`).
///
/// The buffer is allocated by this crate and released with
/// [`crate::sqlite3_free`]; `*pi_size` receives its length. Only the `main`
/// schema is available. `SQLITE_SERIALIZE_NOCOPY` is not supported and
/// returns NULL, as SQLite allows. Returns NULL on error.
///
/// # Safety
///
/// `db` must be NULL or a live connection, `z_schema` must be NULL or a valid
/// NUL-terminated string, and `pi_size` must be NULL or writable for an
/// `sqlite3_int64`.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_serialize(
    db: *mut sqlite3,
    z_schema: *const c_char,
    pi_size: *mut i64,
    m_flags: u32,
) -> *mut u8 {
    crate::ffi_catch_unwind(core::ptr::null_mut(), || unsafe { sqlite3_serialize_inner(db, z_schema, pi_size, m_flags) })
}

/// Replaces the database content with an image (`sqlite3_deserialize`).
///
/// `sz_db` bytes of `p_data` are installed; `sz_buf` is the buffer capacity
/// and must be at least `sz_db`. With `sz_db == 0` (and NULL `p_data`) the
/// database is reset to an empty file. With
/// `SQLITE_DESERIALIZE_FREEONCLOSE` the buffer is released when the
/// connection closes (it must come from the `sqlite3_malloc` family). With
/// `SQLITE_DESERIALIZE_READONLY` the database is reopened read-only.
///
/// # Safety
///
/// `db` must be NULL or a live connection, `z_schema` must be NULL or a valid
/// NUL-terminated string, and `p_data` must point to at least `sz_db` readable
/// bytes (or be NULL when `sz_db` is 0).
unsafe fn sqlite3_deserialize_inner(
    db: *mut sqlite3,
    z_schema: *const c_char,
    p_data: *mut u8,
    sz_db: i64,
    sz_buf: i64,
    m_flags: u32,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    let result = unsafe { deserialize_impl(db, z_schema, p_data, sz_db, sz_buf, m_flags) };
    if result != SQLITE_OK
        && (m_flags & SQLITE_DESERIALIZE_FREEONCLOSE) != 0
        && !p_data.is_null()
    {
        // SQLite's contract: if deserialization fails for any reason and
        // FREEONCLOSE was requested, sqlite3_free() is invoked on p_data
        // before returning.
        crate::memory::free_raw(p_data.cast());
    }
    result
}

/// Panic-guarded `sqlite3_deserialize` entry point. A Rust panic from the
/// engine is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_deserialize_inner`:
/// `db` must be NULL or a live connection, `z_schema` must be NULL or a valid
/// NUL-terminated string, and `p_data` must point to at least `sz_db` readable
/// bytes (or be NULL when `sz_db` is 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_deserialize(
    db: *mut sqlite3,
    z_schema: *const c_char,
    p_data: *mut u8,
    sz_db: i64,
    sz_buf: i64,
    m_flags: u32,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_deserialize_inner(db, z_schema, p_data, sz_db, sz_buf, m_flags)
    })
}

/// Inner implementation of [`sqlite3_deserialize`]; ownership of `p_data` is
/// only retained here after a successful call.
///
/// # Safety
///
/// Same contract as [`sqlite3_deserialize`].
unsafe fn deserialize_impl(
    db: *mut sqlite3,
    z_schema: *const c_char,
    p_data: *mut u8,
    sz_db: i64,
    sz_buf: i64,
    m_flags: u32,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is a live handle per the caller contract.
    let db = unsafe { &mut *db };
    // SAFETY: z_schema is NULL or a valid C string.
    if !unsafe { is_main(z_schema) } {
        db.set_error(SQLITE_ERROR, "only the main database can be deserialized");
        return SQLITE_ERROR;
    }
    if sz_db < 0 || sz_db > sz_buf || (sz_db > 0 && p_data.is_null()) {
        db.set_error(SQLITE_ERROR, "invalid deserialize buffer size");
        return SQLITE_ERROR;
    }
    let Ok(size) = usize::try_from(sz_db) else {
        db.set_error(SQLITE_ERROR, "deserialize size does not fit in memory");
        return SQLITE_ERROR;
    };
    // SAFETY: p_data holds at least sz_db readable bytes per the caller.
    let image: &[u8] = unsafe {
        if size == 0 {
            &[]
        } else {
            core::slice::from_raw_parts(p_data, size)
        }
    };
    if size != 0 && (image.len() < 100 || &image[..16] != MAGIC) {
        db.set_error(SQLITE_NOTADB, "file is not a database");
        return SQLITE_NOTADB;
    }

    if db.pager.as_ref().is_some_and(Pager::is_memory) {
        match Pager::open_memory_image(image) {
            Ok(pager) => {
                db.pager = Some(pager);
                db.refresh_after_pager_replace();
            }
            Err(err) => {
                let code = if matches!(err, rusty_sqlite::Error::InvalidDatabase(_)) {
                    SQLITE_NOTADB
                } else {
                    crate::error::code_for(&err)
                };
                let message = if code == SQLITE_NOTADB {
                    "file is not a database".to_owned()
                } else {
                    crate::error::message_for(&err)
                };
                db.set_error(code, message);
                return code;
            }
        }
    } else {
        let Some(path) = db.backing_path().map(PathBuf::from) else {
            db.set_error(SQLITE_ERROR, "connection has no backing file");
            return SQLITE_ERROR;
        };
        // Release the pager's file lock before replacing the file.
        drop(db.pager.take());
        remove_sidecars(&path);
        if let Err(err) = std::fs::write(&path, image) {
            let code = crate::error::code_for(&err.into());
            db.set_error(code, "could not write database image");
            return code;
        }
        let readonly = m_flags & SQLITE_DESERIALIZE_READONLY != 0;
        let reopened = if readonly {
            Pager::open(&path)
        } else {
            Pager::open_or_create(&path)
        };
        match reopened {
            Ok(pager) => {
                db.pager = Some(pager);
                db.refresh_after_pager_replace();
            }
            Err(err) => {
                let code = crate::error::code_for(&err);
                db.set_error(code, crate::error::message_for(&err));
                return code;
            }
        }
    }

    if m_flags & SQLITE_DESERIALIZE_FREEONCLOSE != 0 && !p_data.is_null() {
        if !db.deserialize_buffer.is_null() {
            // A previous FREEONCLOSE buffer came from sqlite3_malloc.
            crate::memory::free_raw(db.deserialize_buffer);
        }
        db.deserialize_buffer = p_data.cast();
    }
    let _ = SQLITE_DESERIALIZE_RESIZEABLE;
    SQLITE_OK
}
