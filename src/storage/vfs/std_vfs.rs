//! The default VFS, backed entirely by [`std::fs`].

use std::{
    fs::{File, OpenOptions},
    path::Path,
};

use crate::error::Result;

use super::{FileLock, OpenFlags, Vfs};

/// A VFS implemented with the standard library only.
#[derive(Clone, Copy, Debug, Default)]
pub struct StdVfs;

impl Vfs for StdVfs {
    fn open(&self, path: &Path, flags: OpenFlags) -> Result<File> {
        let mut options = OpenOptions::new();
        options
            .read(flags.read)
            .write(flags.write)
            .create(flags.create)
            .create_new(flags.create_new)
            .truncate(flags.truncate);
        Ok(options.open(path)?)
    }

    fn read_at(&self, file: &mut File, offset: u64, buffer: &mut [u8]) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;

            file.read_exact_at(buffer, offset)?;
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};

            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(buffer)?;
        }
        Ok(())
    }

    fn write_at(&self, file: &mut File, offset: u64, data: &[u8]) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;

            file.write_all_at(data, offset)?;
        }
        #[cfg(not(unix))]
        {
            use std::io::{Seek, SeekFrom, Write};

            file.seek(SeekFrom::Start(offset))?;
            file.write_all(data)?;
        }
        Ok(())
    }

    fn truncate(&self, file: &File, length: u64) -> Result<()> {
        file.set_len(length)?;
        Ok(())
    }

    fn sync(&self, file: &File) -> Result<()> {
        file.sync_all()?;
        Ok(())
    }

    fn delete(&self, path: &Path) -> Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn lock(&self, file: &File, level: FileLock) -> Result<()> {
        match level {
            FileLock::Shared => file.lock_shared()?,
            FileLock::Exclusive => file.lock()?,
        }
        Ok(())
    }

    fn try_lock(&self, file: &File, level: FileLock) -> Result<bool> {
        let result = match level {
            FileLock::Shared => file.try_lock_shared(),
            FileLock::Exclusive => file.try_lock(),
        };
        match result {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
        }
    }

    fn unlock(&self, file: &File) -> Result<()> {
        file.unlock()?;
        Ok(())
    }

    fn shared_memory(&self, path: &Path) -> Result<Option<File>> {
        // No shared-memory WAL index is mapped by this VFS.
        let _ = path;
        Ok(None)
    }
}
