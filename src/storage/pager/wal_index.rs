//! Write-ahead-log bookkeeping for the pager: committing frames, counting
//! them and checkpointing the log back into the database.

use std::{
    fs::OpenOptions,
    io::{Seek, SeekFrom, Write},
    path::Path,
};

use crate::{
    error::{Error, Result},
    storage::wal::{self, WALINDEX_OWNER_MAGIC, Wal, WalIndex},
};

use super::{Pager, header::Header};

/// Adopts, recovers or creates the `-shm` index for a WAL whose writer lock
/// this process holds.
///
/// * A valid index that matches the log and carries our ownership marker is
///   adopted.
/// * A mismatched index carrying the marker is recovered from the log: it is
///   ours from a crashed process.
/// * A valid index without the marker is refused, matching or not: it may be a
///   live or stale `sqlite3` index, and guessing could corrupt it.
/// * A missing or corrupt/unreadable index is recovered from the WAL.
///
/// `-shm` accesses take whole-file locks in [`WalIndex`], so readers and this
/// writer never observe a torn index.
pub(super) fn prepare_wal_index(wal: &mut Wal, database: &Path) -> Result<()> {
    let index = match WalIndex::read(database, wal.page_size())? {
        Some(index) if index.matches_wal(wal) && index.owner() == WALINDEX_OWNER_MAGIC => index,
        Some(mut index) if index.owner() == WALINDEX_OWNER_MAGIC => {
            index.recover(wal);
            index.write(database)?;
            index
        }
        Some(index) if index.header().is_some() => {
            return Err(Error::Unsupported(
                "WAL shared-memory index was not written by rusty-sqlite",
            ));
        }
        _ => {
            let mut index = WalIndex::recovered(wal);
            index.claim();
            index.write(database)?;
            index
        }
    };
    wal.set_index(Some(index));
    Ok(())
}

/// Brings the `-shm` index up to date after frames were appended to the log.
///
/// When the previous snapshot is a prefix of the new log, only the new frames
/// are hashed and the checkpoint info survives; otherwise the index is rebuilt
/// from the log. The ownership marker is always kept.
pub(super) fn sync_wal_index_after_append(
    wal: &mut Wal,
    database: &Path,
    previous: Option<WalIndex>,
) -> Result<()> {
    // Never overwrite an index we did not write: it may belong to a live
    // `sqlite3` process that appeared after this connection opened.
    if WalIndex::read(database, wal.page_size())?
        .is_some_and(|index| index.owner() != WALINDEX_OWNER_MAGIC && index.header().is_some())
    {
        return Err(Error::Unsupported(
            "WAL shared-memory index was not written by rusty-sqlite",
        ));
    }
    let mut index = match previous {
        Some(mut index) if index.is_prefix_of(wal) => {
            let start = index.mx_frame();
            let end = wal.mx_frame();
            if start < end {
                for frame in (start + 1)..=end {
                    let pgno = *wal.frame_pages().get(frame as usize - 1).ok_or(
                        Error::InvalidDatabase("WAL index frame missing from WAL snapshot"),
                    )?;
                    index.append(frame, pgno)?;
                }
            }
            index
        }
        _ => WalIndex::recovered(wal),
    };
    index.set_from_wal(wal);
    index.claim();
    index.write(database)?;
    wal.set_index(Some(index));
    Ok(())
}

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
        let frames: Vec<(u32, &[u8])> = self
            .dirty
            .iter()
            .filter(|&&page_number| page_number <= db_size)
            .map(|&page_number| {
                self.cache
                    .get(&page_number)
                    .map(|data| (page_number, data.as_slice()))
                    .ok_or(Error::InvalidDatabase("dirty page missing from cache"))
            })
            .collect::<Result<_>>()?;

        let previous_index = self.wal.as_ref().and_then(|wal| wal.index().cloned());
        let appended = self
            .wal
            .as_mut()
            .ok_or(Error::Unsupported("write-ahead log unavailable"))?
            .append_borrowed(&path, &frames, db_size);
        if let Err(err) = appended {
            // The WAL may hold a partial tail; refuse further use.
            self.poisoned = true;
            return Err(err);
        }
        // Publish the new frames in the shared index while the WAL writer
        // lock is still held. The commit itself is already durable in the
        // log, so a failure here must not be retried: refuse further use of
        // this connection instead.
        if let Some(wal) = &mut self.wal
            && let Err(err) = sync_wal_index_after_append(wal, &path, previous_index)
        {
            self.poisoned = true;
            return Err(err);
        }

        self.dirty.clear();
        self.savepoints.clear();
        self.original_pages = self.db_size_pages;

        // A registered WAL hook replaces the automatic checkpoint policy,
        // as SQLite documents. Its error code propagates even though the
        // commit already happened.
        let frames = self.wal.as_ref().map_or(0, Wal::mx_frame);
        let hook_code = self
            .change_hooks
            .as_mut()
            .and_then(|hooks| hooks.wal("main", frames));
        if let Some(code) = hook_code {
            if code != 0 {
                return Err(Error::Callback(code));
            }
            return Ok(());
        }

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
            let _ = self.checkpoint_now(false);
        }
        Ok(())
    }

    /// Copies every committed WAL frame back into the main database and
    /// then restarts the log.
    ///
    /// The checkpoint needs the exclusive database lock, because it writes
    /// the main file that readers may be reading. It already holds the WAL
    /// writer lock; if readers are active the upgrade fails with `database is
    /// locked` (or waits for the configured busy timeout), and the checkpoint
    /// can be retried once they finish. The WAL is truncated afterwards, so
    /// the next commit starts a fresh generation with new salts.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.checkpoint_impl(false)
    }

    /// Checkpoints while keeping the exclusive database lock afterwards.
    ///
    /// `VACUUM` uses this because it overwrites the main database file right
    /// after the checkpoint; the caller must finish with
    /// [`Self::end_checkpoint`].
    pub(super) fn checkpoint_holding_lock(&mut self) -> Result<()> {
        self.checkpoint_impl(true)
    }

    fn checkpoint_impl(&mut self, hold: bool) -> Result<()> {
        if !self.writable {
            return Err(Error::Unsupported("checkpointing a read-only database"));
        }
        // The executor wraps every statement in an implicit transaction; a
        // checkpoint with no pending changes is still safe there. An explicit
        // BEGIN or any savepoint means user-visible work could be lost.
        if (self.in_transaction && self.explicit_transaction) || !self.savepoints.is_empty() {
            return Err(Error::Unsupported("checkpointing with an open transaction"));
        }
        self.checkpoint_now(hold)
    }

    /// The checkpoint itself, without the open-transaction guard: a WAL
    /// commit may call it once its frames are durable. `hold` keeps the
    /// exclusive database lock for the caller.
    fn checkpoint_now(&mut self, hold: bool) -> Result<()> {
        if !self.writable {
            return Err(Error::Unsupported("checkpointing a read-only database"));
        }
        // A checkpoint replaces page 1 and the page cache, so schema-derived
        // state must not survive it.
        self.invalidate_schema_cache();
        let Some(wal) = &self.wal else {
            if hold {
                self.begin_checkpoint()?;
            }
            return Ok(());
        };
        let path = self
            .path
            .clone()
            .ok_or(Error::Unsupported("WAL for an unnamed database"))?;
        let page_size = wal.page_size();
        let db_size = wal.db_size();
        let checkpointed_frames = wal.mx_frame();
        let pages = wal.committed_pages();
        // A matching index is used as-is. A mismatched one is recovered only
        // when it carries our ownership marker; anything else may belong to
        // a live `sqlite3` and is refused rather than rewritten.
        let index = match WalIndex::read(&path, page_size)? {
            None => None,
            Some(index) if index.matches_wal(wal) && index.owner() == WALINDEX_OWNER_MAGIC => {
                Some(index)
            }
            Some(mut index) if index.owner() == WALINDEX_OWNER_MAGIC => {
                index.recover(wal);
                Some(index)
            }
            Some(_) => {
                return Err(Error::Unsupported(
                    "checkpointing a WAL database with a foreign shared-memory index",
                ));
            }
        };
        if !self.dirty.is_empty() {
            return Err(Error::Unsupported("checkpointing with uncommitted changes"));
        }
        if checkpointed_frames == 0 {
            if hold {
                self.begin_checkpoint()?;
            }
            return Ok(());
        }

        // Page 1 of the checkpointed log becomes the authoritative header;
        // capture it before the log is restarted.
        let new_header = self
            .wal
            .as_ref()
            .and_then(|wal| wal.page(1))
            .map(Header::parse)
            .transpose()?;

        self.begin_checkpoint()?;
        let result = self.checkpoint_frames(
            &path,
            index,
            checkpointed_frames,
            page_size,
            db_size,
            &pages,
            new_header,
        );
        let unlocked = if hold { Ok(()) } else { self.end_checkpoint() };
        result.and(unlocked)
    }

    /// The database-writing half of [`Self::checkpoint`], run while the
    /// exclusive database lock is held.
    #[allow(clippy::too_many_arguments)]
    fn checkpoint_frames(
        &mut self,
        path: &Path,
        mut index: Option<WalIndex>,
        checkpointed_frames: u32,
        page_size: u32,
        db_size: u32,
        pages: &[(u32, Vec<u8>)],
        new_header: Option<Header>,
    ) -> Result<()> {
        // The WAL must be durable before its pages are trusted in the main
        // database.
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(wal::wal_path(path))?
            .sync_all()?;

        for (page_number, data) in pages {
            let offset = u64::from(page_number - 1) * u64::from(page_size);
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.write_all(data)?;
        }
        self.file
            .set_len(u64::from(db_size) * u64::from(page_size))?;
        self.file.sync_all()?;

        // Everything up to the last commit is now in the database; the
        // shared-memory index records that.
        if let Some(index) = &mut index {
            index.set_n_backfill(checkpointed_frames);
            index.set_n_backfill_attempted(checkpointed_frames);
            index.write(path)?;
        }

        if let Some(mut header) = new_header {
            header.database_size_pages = db_size;
            self.header = header;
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
        // The in-memory generation has already advanced. If the file cannot
        // follow (truncate or sync fails), memory and file would disagree:
        // poison the pager instead of continuing silently.
        let truncated = OpenOptions::new()
            .write(true)
            .open(wal::wal_path(path))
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
            let _ = index.write(path);
        }
        Ok(())
    }
}
