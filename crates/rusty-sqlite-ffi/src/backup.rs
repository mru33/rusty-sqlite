//! `sqlite3_backup`: copy one open database into another.
//!
//! The engine exposes pages through [`Pager::read_page`], so a backup copies
//! the source image page by page. File destinations stage the image in a
//! temporary file next to the destination and rename it into place when every
//! page is copied; in-memory destinations build the image in memory and
//! install it into a fresh in-memory pager. This is a real page copy, not a
//! SQL dump, so it preserves the schema, the page size and every internal
//! b-tree exactly.
//!
//! Constraints, documented rather than faked:
//! - only the `main` database of each connection is addressable;
//! - source and destination must be different connections (and different files
//!   when both are file-backed);
//! - no statement may be active on the destination while the backup runs,
//!   because the destination pager is replaced at completion;
//! - the destination must be writable.

use core::ffi::{c_char, c_int};
use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use rusty_sqlite::storage::pager::Pager;

use crate::{
    SQLITE_DONE, SQLITE_ERROR, SQLITE_MISUSE, SQLITE_OK,
    db::sqlite3,
    error::{code_for, message_for},
};

/// A backup in progress, the C-side `sqlite3_backup`.
pub struct sqlite3_backup {
    dest: *mut sqlite3,
    source: *mut sqlite3,
    /// Destination file path, or `None` when the destination is in memory.
    dest_path: Option<PathBuf>,
    /// Temporary file for a file destination.
    temp_path: Option<PathBuf>,
    /// Complete source image for an in-memory destination.
    image: Vec<u8>,
    page_count: u32,
    remaining: u32,
    next_page: u32,
    rc: c_int,
    done: bool,
}

impl Drop for sqlite3_backup {
    fn drop(&mut self) {
        // After a successful install the temporary file no longer exists.
        if let Some(temp_path) = &self.temp_path {
            let _ = std::fs::remove_file(temp_path);
        }
    }
}

/// Counter for unique backup temporary names.
static BACKUP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn backup_path(dest: &Path) -> PathBuf {
    let sequence = BACKUP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = dest.as_os_str().to_owned();
    name.push(format!(".backup-{}-{sequence}", std::process::id()));
    PathBuf::from(name)
}

/// Reads a C database name, treating NULL/empty as `main`.
///
/// # Safety
///
/// `name` must be NULL or a valid NUL-terminated string.
unsafe fn database_name(name: *const c_char) -> Option<String> {
    if name.is_null() {
        return Some("main".to_owned());
    }
    // SAFETY: name is a valid C string per the caller contract.
    let bytes = unsafe { core::ffi::CStr::from_ptr(name) }.to_bytes();
    if bytes.is_empty() {
        return Some("main".to_owned());
    }
    std::str::from_utf8(bytes).ok().map(str::to_owned)
}

/// Sidecar files that must be removed when the main database is replaced.
fn remove_sidecars(path: &Path) {
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

unsafe fn sqlite3_backup_init_inner(
    dest: *mut sqlite3,
    dest_name: *const c_char,
    source: *mut sqlite3,
    source_name: *const c_char,
) -> *mut sqlite3_backup {
    if dest.is_null() || source.is_null() {
        return core::ptr::null_mut();
    }
    if dest == source {
        // SAFETY: dest is live per the caller contract.
        unsafe { &mut *dest }.set_error(SQLITE_ERROR, "source and destination must be distinct");
        return core::ptr::null_mut();
    }
    // SAFETY: name pointers are NULL or valid C strings.
    let (dest_db, source_db) = unsafe { (database_name(dest_name), database_name(source_name)) };
    // SAFETY: dest/source are live handles per the caller contract.
    let dest_ref = unsafe { &mut *dest };
    let source_ref = unsafe { &mut *source };
    if dest_db.as_deref() != Some("main") || source_db.as_deref() != Some("main") {
        dest_ref.set_error(
            SQLITE_ERROR,
            "only the main database is supported by the backup API",
        );
        return core::ptr::null_mut();
    }
    let Some(dest_pager) = dest_ref.pager.as_ref() else {
        dest_ref.set_error(SQLITE_MISUSE, "destination connection is not open");
        return core::ptr::null_mut();
    };
    if !dest_pager.is_writable() {
        dest_ref.set_error(SQLITE_ERROR, "destination database is read-only");
        return core::ptr::null_mut();
    }
    let dest_path = dest_pager.path().map(PathBuf::from);
    let Some(source_pager) = source_ref.pager.as_ref() else {
        dest_ref.set_error(SQLITE_MISUSE, "source connection is not open");
        return core::ptr::null_mut();
    };
    if let (Some(dest_path), Some(source_path)) = (&dest_path, source_pager.path())
        && dest_path.as_path() == source_path
    {
        dest_ref.set_error(
            SQLITE_ERROR,
            "source and destination refer to the same file",
        );
        return core::ptr::null_mut();
    }
    let page_count = source_pager.db_size_pages();

    let temp_path = if let Some(dest_path) = &dest_path {
        let temp_path = backup_path(dest_path);
        if let Err(err) = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&temp_path)
        {
            dest_ref.set_error(code_for(&err.into()), "could not create backup file");
            return core::ptr::null_mut();
        }
        Some(temp_path)
    } else {
        None
    };

    let raw = Box::into_raw(Box::new(sqlite3_backup {
        dest,
        source,
        dest_path,
        temp_path,
        image: Vec::new(),
        page_count,
        remaining: page_count,
        next_page: 1,
        rc: SQLITE_OK,
        done: false,
    }));
    dest_ref.backups.push(raw);
    source_ref.backups.push(raw);
    raw
}

/// Starts a backup from `source` into `dest` (`sqlite3_backup_init`).
///
/// `dest_name` and `source_name` must be NULL/empty or `"main"`.
///
/// Returns NULL on error, after storing the reason on the destination
/// connection. Release the handle with [`sqlite3_backup_finish`].
///
/// # Safety
///
/// `dest` and `source` must be NULL or live connections; the name pointers
/// must be NULL or valid NUL-terminated strings.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_backup_init(
    dest: *mut sqlite3,
    dest_name: *const c_char,
    source: *mut sqlite3,
    source_name: *const c_char,
) -> *mut sqlite3_backup {
    crate::ffi_catch_unwind(core::ptr::null_mut(), || unsafe { sqlite3_backup_init_inner(dest, dest_name, source, source_name) })
}

impl sqlite3_backup {
    /// Moves the completed image into place and reopens the destination.
    fn install(&mut self) -> rusty_sqlite::Result<()> {
        // SAFETY: dest is a live connection for the lifetime of the backup
        // per the C API contract.
        let dest = unsafe { &mut *self.dest };
        if let Some(dest_path) = &self.dest_path {
            let temp_path = self
                .temp_path
                .as_ref()
                .expect("file backup has a temporary file");
            // Dropping the pager releases its file lock before we replace the file.
            drop(dest.pager.take());
            remove_sidecars(dest_path);
            std::fs::rename(temp_path, dest_path)?;
            dest.pager = Some(Pager::open_or_create(dest_path)?);
        } else {
            dest.pager = Some(Pager::open_memory_image(&self.image)?);
        }
        dest.refresh_after_pager_replace();
        Ok(())
    }
}

/// Copies up to `n_page` pages (`sqlite3_backup_step`).
///
/// `n_page` < 0 copies everything that is left. Returns `SQLITE_DONE` when the
/// backup is complete, `SQLITE_OK` when more pages remain, or an error code.
///
/// # Safety
///
/// `backup` must be NULL or a handle from [`sqlite3_backup_init`] that has not
/// been finished.
unsafe fn sqlite3_backup_step_inner(backup: *mut sqlite3_backup, n_page: c_int) -> c_int {
    if backup.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: backup is a live handle per the caller contract.
    let backup = unsafe { &mut *backup };
    if backup.done {
        return if backup.rc == SQLITE_DONE {
            SQLITE_DONE
        } else {
            backup.rc
        };
    }
    let wanted = if n_page < 0 {
        backup.remaining
    } else {
        u32::try_from(n_page).unwrap_or(0).min(backup.remaining)
    };
    if wanted == 0 && backup.remaining != 0 {
        return SQLITE_OK;
    }

    // SAFETY: source is a live connection for the backup's lifetime.
    let source = unsafe { &mut *backup.source };
    let Some(source_pager) = source.pager.as_mut() else {
        backup.rc = SQLITE_MISUSE;
        backup.done = true;
        return SQLITE_MISUSE;
    };
    let mut file = if let Some(temp_path) = &backup.temp_path {
        match OpenOptions::new().append(true).open(temp_path) {
            Ok(file) => Some(file),
            Err(err) => {
                let code = code_for(&err.into());
                // SAFETY: dest is live for the backup's lifetime.
                unsafe { &mut *backup.dest }.set_error(code, "could not open backup file");
                backup.rc = code;
                backup.done = true;
                return code;
            }
        }
    } else {
        None
    };
    for _ in 0..wanted {
        match source_pager.read_page(backup.next_page) {
            Ok(page) => {
                let written = match file.as_mut() {
                    Some(file) => file.write_all(&page),
                    None => {
                        backup.image.extend_from_slice(&page);
                        Ok(())
                    }
                };
                if let Err(err) = written {
                    let code = code_for(&err.into());
                    // SAFETY: dest is live for the backup's lifetime.
                    unsafe { &mut *backup.dest }.set_error(code, "could not write backup file");
                    backup.rc = code;
                    backup.done = true;
                    return code;
                }
            }
            Err(err) => {
                let code = code_for(&err);
                // SAFETY: dest is live for the backup's lifetime.
                unsafe { &mut *backup.dest }.set_error(code, message_for(&err));
                backup.rc = code;
                backup.done = true;
                return code;
            }
        }
        backup.next_page += 1;
        backup.remaining -= 1;
    }

    if backup.remaining == 0 {
        if let Err(err) = backup.install() {
            let code = code_for(&err);
            // SAFETY: dest is live for the backup's lifetime.
            unsafe { &mut *backup.dest }.set_error(code, message_for(&err));
            backup.rc = code;
            backup.done = true;
            return code;
        }
        backup.done = true;
        backup.rc = SQLITE_DONE;
        return SQLITE_DONE;
    }
    SQLITE_OK
}

/// Panic-guarded `sqlite3_backup_step` entry point. A Rust panic from the
/// engine is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_backup_step_inner`:
/// `backup` must be NULL or a handle from [`sqlite3_backup_init`] that has not
/// been finished.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_backup_step(backup: *mut sqlite3_backup, n_page: c_int) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_backup_step_inner(backup, n_page)
    })
}

unsafe fn sqlite3_backup_remaining_inner(backup: *mut sqlite3_backup) -> c_int {
    if backup.is_null() {
        return 0;
    }
    // SAFETY: backup is live per the caller contract.
    let remaining = unsafe { &*backup }.remaining;
    c_int::try_from(remaining).unwrap_or(c_int::MAX)
}

/// Number of pages still to copy (`sqlite3_backup_remaining`).
///
/// # Safety
///
/// `backup` must be NULL or a live backup handle.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_backup_remaining(backup: *mut sqlite3_backup) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_backup_remaining_inner(backup) })
}

unsafe fn sqlite3_backup_pagecount_inner(backup: *mut sqlite3_backup) -> c_int {
    if backup.is_null() {
        return 0;
    }
    // SAFETY: backup is live per the caller contract.
    let count = unsafe { &*backup }.page_count;
    c_int::try_from(count).unwrap_or(c_int::MAX)
}

/// Total number of pages in the source (`sqlite3_backup_pagecount`).
///
/// # Safety
///
/// `backup` must be NULL or a live backup handle.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_backup_pagecount(backup: *mut sqlite3_backup) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_backup_pagecount_inner(backup) })
}

unsafe fn sqlite3_backup_finish_inner(backup: *mut sqlite3_backup) -> c_int {
    if backup.is_null() {
        return SQLITE_OK;
    }
    let raw = backup;
    // SAFETY: backup came from Box::into_raw and is finished once.
    let backup = unsafe { Box::from_raw(raw) };
    let dest = backup.dest;
    let source = backup.source;
    let code = if backup.rc == SQLITE_DONE {
        SQLITE_OK
    } else {
        backup.rc
    };
    drop(backup);
    for db in [dest, source] {
        if db.is_null() {
            continue;
        }
        // SAFETY: the connection outlives the backup per the C API contract.
        let handle = unsafe { &mut *db };
        handle.backups.retain(|entry| *entry != raw);
        // A connection closed with sqlite3_close_v2 is freed when its last
        // backup handle goes away.
        // SAFETY: db is still live (zombie) or an ordinary open connection.
        unsafe { crate::db::finish_zombie(db) };
    }
    code
}

/// Releases a backup handle (`sqlite3_backup_finish`).
///
/// Returns `SQLITE_OK` when the backup completed or never started, otherwise
/// the error from the last step. An unfinished backup is abandoned and its
/// temporary file removed.
///
/// # Safety
///
/// `backup` must be NULL or a handle from [`sqlite3_backup_init`] that has not
/// been finished yet.
#[unsafe(no_mangle)]
///
/// Callers must uphold the inner contract.
pub unsafe extern "C" fn sqlite3_backup_finish(backup: *mut sqlite3_backup) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3_backup_finish_inner(backup) })
}
