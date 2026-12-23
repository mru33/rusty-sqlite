//! Write-ahead-log bookkeeping for the pager: committing frames, counting
//! them and checkpointing the log back into the database.

use std::{
    fs::OpenOptions,
    io::{Seek, SeekFrom, Write},
};

use crate::{
    error::{Error, Result},
    storage::wal::{self, Wal, WalIndex},
};

use super::{Pager, header::Header};

impl Pager {
    /// Whether a write-ahead log is active for this database.
    #[must_use]
    pub fn has_wal(&self) -> bool {
        self.wal.is_some()
    }

    /// Number of committed frames in the write-ahead log.
    #[must_use]
    pub fn wal_frame_count(&self) -> u32 {
        self.wal.as_ref().map_or(0, Wal::mx_frame)
    }

    /// Commits staged pages by appending them to the write-ahead log.
    pub(super) fn commit_wal(&mut self) -> Result<()> {
        if self.dirty.is_empty() {
            self.savepoints.clear();
            return Ok(());
        }
        self.update_header_page()?;

        let path = self
            .path
            .clone()
            .ok_or(Error::Unsupported("WAL for an unnamed database"))?;
        let db_size = self.db_size_pages;
        // Frames past the committed database size are never read; SQLite
        // drops them before writing too.
        let frames: Vec<(u32, Vec<u8>)> = self
            .dirty
            .iter()
            .filter(|&&page_number| page_number <= db_size)
            .map(|&page_number| {
                self.cache
                    .get(&page_number)
                    .map(|data| (page_number, data.as_ref().clone()))
                    .ok_or(Error::InvalidDatabase("dirty page missing from cache"))
            })
            .collect::<Result<_>>()?;

        // SQLite may have created a shared-memory index since we opened;
        // appending frames behind its back would corrupt its state.
        if std::fs::metadata(wal::shm_path(&path)).is_ok() {
            return Err(Error::Unsupported(
                "writing to a WAL database with a shared-memory index",
            ));
        }

        let appended = self
            .wal
            .as_mut()
            .ok_or(Error::Unsupported("write-ahead log unavailable"))?
            .append(&path, &frames, db_size);
        if let Err(err) = appended {
            // The WAL may hold a partial tail; refuse further use.
            self.poisoned = true;
            return Err(err);
        }

        self.dirty.clear();
        self.savepoints.clear();
        self.original_pages = self.db_size_pages;

        // Bound the log's growth like SQLite's automatic checkpoint. A
        // failed checkpoint keeps the WAL authoritative, so it loses
        // nothing.
        let autocheckpoint = self.settings.wal_autocheckpoint;
        if autocheckpoint != 0
            && self
                .wal
                .as_ref()
                .is_some_and(|wal| wal.mx_frame() >= autocheckpoint)
        {
            // The transaction is still open here, but its changes are already
            // committed to the log, so the checkpoint can run.
            let _ = self.checkpoint_now();
        }
        Ok(())
    }

    /// Copies every committed WAL frame back into the main database and
    /// then restarts the log.
    ///
    /// The main database is only written here, while this pager holds the
    /// exclusive lock. The WAL is truncated afterwards, so the next commit
    /// starts a fresh generation with new salts. Refused while a `-shm`
    /// index exists, because SQLite's shared state would go stale.
    pub fn checkpoint(&mut self) -> Result<()> {
        if self.in_transaction || !self.savepoints.is_empty() {
            return Err(Error::Unsupported("checkpointing with an open transaction"));
        }
        self.checkpoint_now()
    }

    /// The checkpoint itself, without the open-transaction guard: a WAL
    /// commit may call it once its frames are durable.
    fn checkpoint_now(&mut self) -> Result<()> {
        if !self.writable {
            return Err(Error::Unsupported("checkpointing a read-only database"));
        }
        // A checkpoint replaces page 1 and the page cache, so schema-derived
        // state must not survive it.
        self.invalidate_schema_cache();
        let Some(wal) = &self.wal else {
            return Ok(());
        };
        let path = self
            .path
            .clone()
            .ok_or(Error::Unsupported("WAL for an unnamed database"))?;
        // A `-shm` index is usable only when it describes exactly this log.
        // Without byte-range locks on the index we must not rewrite a live
        // one, so a stale or foreign index is refused rather than repaired.
        let mut index = match WalIndex::read(&path, wal.page_size())? {
            None => None,
            Some(index) if index.matches_wal(wal) => Some(index),
            Some(_) => {
                return Err(Error::Unsupported(
                    "checkpointing a WAL database with a foreign shared-memory index",
                ));
            }
        };
        if !self.dirty.is_empty() {
            return Err(Error::Unsupported("checkpointing with uncommitted changes"));
        }

        let checkpointed_frames = wal.mx_frame();
        if checkpointed_frames > 0 {
            // The WAL must be durable before its pages are trusted in the
            // main database.
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(wal::wal_path(&path))?
                .sync_all()?;

            let page_size = wal.page_size();
            let db_size = wal.db_size();
            let pages = wal.committed_pages();
            for (page_number, data) in pages {
                let offset = u64::from(page_number - 1) * u64::from(page_size);
                self.file.seek(SeekFrom::Start(offset))?;
                self.file.write_all(&data)?;
            }
            self.file
                .set_len(u64::from(db_size) * u64::from(page_size))?;
            self.file.sync_all()?;

            // Everything up to the last commit is now in the database; a
            // shared-memory index records that so readers may skip the log.
            if let Some(index) = &mut index {
                index.set_n_backfill(checkpointed_frames);
                index.set_n_backfill_attempted(checkpointed_frames);
                index.write(&path)?;
            }

            // The checkpointed page 1 is now the authoritative header; the
            // in-memory copy must not keep stale freelist/schema fields.
            if let Some(page) = self.wal.as_ref().and_then(|wal| wal.page(1)) {
                self.header = Header::parse(page)?;
                self.header.database_size_pages = db_size;
                self.db_size_pages = db_size;
                self.original_pages = db_size;
            }
            self.cache.clear();
            self.reset_cache_ring();

            // Restart the log: keep the file, drop its frames.
            self.wal
                .as_mut()
                .ok_or(Error::Unsupported("write-ahead log unavailable"))?
                .reset_after_checkpoint();
            // The in-memory generation has already advanced. If the file
            // cannot follow (truncate or sync fails), memory and file would
            // disagree: poison the pager instead of continuing silently.
            let truncated = OpenOptions::new()
                .write(true)
                .open(wal::wal_path(&path))
                .and_then(|wal_file| {
                    wal_file.set_len(0)?;
                    wal_file.sync_all()
                });
            if let Err(err) = truncated {
                self.poisoned = true;
                return Err(err.into());
            }

            // The restarted log has a new salt and no frames. Keep the index
            // consistent with it rather than leaving the old generation.
            if let Some(index) = &mut index
                && let Some(restarted) = &self.wal
            {
                index.set_from_wal(restarted);
                index.reset_checkpoint_info(0);
                let _ = index.write(&path);
            }
        }
        Ok(())
    }
}
