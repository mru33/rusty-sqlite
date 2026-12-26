//! Virtual file system (VFS) abstraction over the operating system's file
//! primitives.
//!
//! SQLite's VFS interface exposes byte-range locking (`xLock`/`xUnlock` over
//! `PENDING_BYTE`, `RESERVED_BYTE` and the shared/exclusive ranges). Rust's
//! standard library only offers whole-file advisory locks
//! ([`File::lock`], [`File::lock_shared`], [`File::try_lock`],
//! [`File::try_lock_shared`], [`File::unlock`]) and no descriptor-level byte
//! ranges without `unsafe` FFI or a third-party crate. This project forbids
//! `unsafe` and has no dependencies, so the VFS exposes whole-file locks only
//! and SQLite's five lock states are coordinated in process by
//! [`locking`].
//!
//! Memory mapping is not exposed either: mapping a file safely needs the same
//! `unsafe` FFI or a dependency. [`Vfs::shared_memory`] is an honest
//! placeholder for a future WAL VFS and returns `None` from [`StdVfs`]; it
//! never pretends to provide an index.
//!
//! # Interoperability policy
//!
//! The safe whole-file fallback is the policy for now. Cross-process locking
//! works between rusty-sqlite processes, but mixing rusty-sqlite and the
//! reference `sqlite3` on one file is unsupported. True SQLite byte-range
//! interoperability needs an audited `unsafe` VFS or a third-party
//! dependency, and is out of scope until that rule is relaxed. See the module
//! documentation of [`locking`] for the full reasoning.

use std::{fs::File, path::Path};

use crate::error::Result;

pub mod locking;
pub mod std_vfs;

pub use locking::{LockConfig, LockManager, LockState, LockingMode};
pub use std_vfs::StdVfs;

/// Flags for [`Vfs::open`], the subset of `OpenOptions` the pager needs.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenFlags {
    /// Open for reading.
    pub read: bool,
    /// Open for writing.
    pub write: bool,
    /// Create the file when it is missing.
    pub create: bool,
    /// Require the file to be missing and create it.
    pub create_new: bool,
    /// Truncate the file to zero bytes.
    pub truncate: bool,
}

impl OpenFlags {
    /// Read a file that must already exist.
    pub const READ_ONLY: Self = Self {
        read: true,
        write: false,
        create: false,
        create_new: false,
        truncate: false,
    };
    /// Read and write a file that must already exist.
    pub const READ_WRITE: Self = Self {
        read: true,
        write: true,
        create: false,
        create_new: false,
        truncate: false,
    };
    /// Read and write a file, creating it when missing.
    pub const CREATE: Self = Self {
        read: true,
        write: true,
        create: true,
        create_new: false,
        truncate: false,
    };
    /// Read and write a file that must not exist yet.
    pub const CREATE_NEW: Self = Self {
        read: true,
        write: true,
        create: true,
        create_new: true,
        truncate: false,
    };
}

/// The only lock levels the standard library can express on a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileLock {
    /// Many readers, no writer (`LOCK_SH`).
    Shared,
    /// One writer, no readers or other writers (`LOCK_EX`).
    Exclusive,
}

/// The file operations the storage layer needs from the operating system.
///
/// Methods take a [`File`] because the pager owns the open handle; the VFS
/// supplies the operations on it. [`StdVfs`] is the default implementation.
pub trait Vfs {
    /// Opens `path` with `flags`.
    fn open(&self, path: &Path, flags: OpenFlags) -> Result<File>;
    /// Reads exactly `buffer.len()` bytes at `offset`.
    fn read_at(&self, file: &mut File, offset: u64, buffer: &mut [u8]) -> Result<()>;
    /// Writes all of `data` at `offset`.
    fn write_at(&self, file: &mut File, offset: u64, data: &[u8]) -> Result<()>;
    /// Truncates the file to `length` bytes.
    fn truncate(&self, file: &File, length: u64) -> Result<()>;
    /// Flushes file contents and metadata to durable storage.
    fn sync(&self, file: &File) -> Result<()>;
    /// Deletes a file.
    ///
    /// Succeeds when the file is already absent, matching SQLite's
    /// `xDelete` contract (`ENOENT` is not an error).
    fn delete(&self, path: &Path) -> Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
    /// Takes a whole-file lock, blocking until it is available.
    fn lock(&self, file: &File, level: FileLock) -> Result<()>;
    /// Tries to take a whole-file lock; `false` means it is held elsewhere.
    fn try_lock(&self, file: &File, level: FileLock) -> Result<bool>;
    /// Releases the whole-file lock held through `file`.
    fn unlock(&self, file: &File) -> Result<()>;
    /// Returns the shared-memory (`-shm`) file, when the VFS has one.
    ///
    /// Whole-file locking has no shared-memory index. This is a placeholder
    /// for a future WAL VFS and always returns `None` in [`StdVfs`].
    fn shared_memory(&self, path: &Path) -> Result<Option<File>>;
}
