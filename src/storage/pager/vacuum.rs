//! Auto-vacuum detection and installing a rebuilt database after VACUUM.

use std::{
    fs::File,
    io::{Seek, SeekFrom, Write},
    path::Path,
};

use crate::{
    error::{Error, Result},
    storage::wal::Wal,
};

use super::{
    Pager,
    header::{clamp_database_size, read_header},
    ptrmap::{PTRMAP_BTREE, PTRMAP_FREEPAGE, PTRMAP_OVERFLOW1, PTRMAP_OVERFLOW2, PTRMAP_ROOTPAGE},
};

/// Overwrites `target` with the contents of `source`, keeping the file's
/// identity. In `wal_mode` the header's read/write versions are restored to
/// 2, because the rebuilt file was written with a rollback journal.
fn overwrite_from(target: &mut File, source: &Path, wal_mode: bool) -> std::io::Result<()> {
    let mut source = File::open(source)?;
    let length = source.metadata()?.len();
    target.seek(SeekFrom::Start(0))?;
    std::io::copy(&mut source, target)?;
    target.set_len(length)?;
    if wal_mode {
        // Offsets 18 and 19: file format write and read version.
        target.seek(SeekFrom::Start(18))?;
        target.write_all(&[2, 2])?;
    }
    target.sync_all()
}

impl Pager {
    /// Seeds the change counter so the next commit stores `value + 1`.
    ///
    /// `VACUUM` uses this so the rebuilt database's header continues the
    /// original's counter instead of restarting at 2, which would look like
    /// a stale snapshot to a connection holding an older one.
    pub fn seed_change_counter(&mut self, value: u32) {
        self.header.change_counter = value;
    }

    /// The page size requested by `PRAGMA page_size`, waiting for a VACUUM.
    #[must_use]
    pub fn pending_page_size(&self) -> Option<u32> {
        self.pending_page_size
    }

    /// Requests a page size for the next VACUUM.
    ///
    /// SQLite ignores values that are not a power of two between 512 and
    /// 65536, so the same filter is applied here.
    pub fn set_pending_page_size(&mut self, value: u32) {
        if (512..=65536).contains(&value) && value.is_power_of_two() {
            self.pending_page_size = Some(value);
        }
    }

    /// Clears a pending `PRAGMA page_size`.
    pub fn clear_pending_page_size(&mut self) {
        self.pending_page_size = None;
    }

    /// Whether the database uses auto-vacuum (full or incremental).
    #[must_use]
    pub fn is_auto_vacuum(&self) -> bool {
        self.header.largest_root_btree != 0 || self.header.incremental_vacuum != 0
    }

    /// Whether auto-vacuum is incremental (`auto_vacuum=2`); full
    /// auto-vacuum (`auto_vacuum=1`) truncates at every commit instead.
    #[must_use]
    pub fn is_incremental_auto_vacuum(&self) -> bool {
        self.header.incremental_vacuum != 0
    }

    /// The auto-vacuum mode stored in the header: 0 none, 1 full, 2 incremental.
    #[must_use]
    pub fn auto_vacuum_mode(&self) -> u8 {
        if self.header.incremental_vacuum != 0 {
            2
        } else {
            u8::from(self.header.largest_root_btree != 0)
        }
    }

    /// `PRAGMA auto_vacuum=N`.
    ///
    /// On an empty database the mode is stored in the header immediately.
    /// Switching between full and incremental only flips the incremental flag,
    /// so it also applies to a non-empty database at once. Crossing between
    /// "off" and "auto" needs a page-layout rebuild: like SQLite, the request
    /// is remembered and applied by the next `VACUUM` instead.
    pub fn set_auto_vacuum(&mut self, mode: u8) -> Result<()> {
        if mode > 2 {
            return Err(Error::Message(format!("unknown auto-vacuum mode: {mode}")));
        }
        let current = self.auto_vacuum_mode();
        if self.db_size_pages == 1 {
            let (largest_root, incremental) = match mode {
                0 => (0, 0),
                1 => (1, 0),
                _ => (1, 1),
            };
            self.pending_auto_vacuum = None;
            return self.set_auto_vacuum_fields(largest_root, incremental);
        }
        if mode == current {
            // A request to keep the current mode cancels any pending cross-mode
            // change (e.g. set to 0 then back to 1 before VACUUM).
            self.pending_auto_vacuum = None;
            return Ok(());
        }
        if current != 0 && mode != 0 {
            // Switching between full and incremental applies immediately and
            // also cancels a pending disable/enable.
            self.pending_auto_vacuum = None;
            return self
                .set_auto_vacuum_fields(self.header.largest_root_btree, u32::from(mode == 2));
        }
        self.pending_auto_vacuum = Some(mode);
        Ok(())
    }

    /// The auto-vacuum mode requested for the next VACUUM, if any.
    #[must_use]
    pub fn pending_auto_vacuum(&self) -> Option<u8> {
        self.pending_auto_vacuum
    }

    /// Auto-vacuum maintenance run by [`Pager::commit`] before the pages are
    /// written: rebuilds the pointer map and, in full mode, truncates free
    /// pages from the end of the database.
    pub(super) fn auto_vacuum_commit(&mut self) -> Result<()> {
        if !self.is_auto_vacuum() {
            return Ok(());
        }
        if self.is_incremental_auto_vacuum() {
            // Incremental mode leaves free pages in place; only the pointer
            // map has to follow the b-tree.
            return self.rebuild_pointer_map();
        }
        if self.autovacuum_pages.is_none() {
            // Default behaviour: vacuum every free page.
            return self.vacuum_steps(None).map(|_removed| ());
        }
        let free_pages = self.header.freelist_pages;
        let db_pages = self.db_size_pages;
        let page_size = self.header.page_size;
        let remove = match self.autovacuum_pages.as_mut() {
            Some(callback) => callback.autovacuum_pages("main", db_pages, free_pages, page_size),
            None => free_pages,
        };
        if remove == 0 {
            return Ok(());
        }
        let cap = if remove >= free_pages {
            None
        } else {
            Some(remove)
        };
        self.vacuum_steps(cap).map(|_removed| ())
    }

    /// Removes up to `max_pages` pages from the end of the database,
    /// relocating the last page into a free slot when it is still in use.
    ///
    /// Returns how many pages were removed. The header on page 1 is updated
    /// by the next commit.
    fn vacuum_steps(&mut self, max_pages: Option<u32>) -> Result<u32> {
        self.rebuild_pointer_map()?;
        let mut removed = 0;
        loop {
            if max_pages.is_some_and(|max| removed >= max) {
                break;
            }
            let last = self.db_size_pages;
            if last <= 1 {
                break;
            }
            if self.is_pointer_map_page(last) {
                // A trailing map page covers nothing above it; drop it.
                self.db_size_pages -= 1;
                removed += 1;
                continue;
            }
            match self.ptrmap_get(last)? {
                Some((PTRMAP_FREEPAGE, _)) => {
                    if !self.take_from_freelist_exact(last)? {
                        return Err(Error::InvalidDatabase(
                            "free page is missing from the freelist",
                        ));
                    }
                    self.db_size_pages -= 1;
                    removed += 1;
                }
                Some((PTRMAP_BTREE | PTRMAP_OVERFLOW1 | PTRMAP_OVERFLOW2, _)) => {
                    let Some(free) = self.find_free_page_below(last)? else {
                        break;
                    };
                    self.relocate_page(last, free)?;
                    self.db_size_pages -= 1;
                    removed += 1;
                }
                Some((PTRMAP_ROOTPAGE, _)) => {
                    // A root page has no parent to patch, but its entry in
                    // sqlite_schema has to name its new page. The schema edit
                    // may allocate or release pages, so refresh the map and
                    // let the next iteration reclaim the vacated page.
                    let Some(free) = self.find_free_page_below(last)? else {
                        break;
                    };
                    self.relocate_page(last, free)?;
                    // The vacated page is not on the freelist yet; adding it
                    // lets the next iteration reclaim it (or reuse it) and
                    // keeps the rebuilt map consistent in between.
                    self.free_page(last)?;
                    self.rebuild_pointer_map()?;
                }
                // An unknown entry is not safe to touch.
                _ => break,
            }
        }
        Ok(removed)
    }

    /// `PRAGMA incremental_vacuum(N)`: remove up to `max_pages` free pages
    /// (all of them when `None`), committing when no transaction is open.
    ///
    /// A no-op on databases without auto-vacuum, like SQLite. Returns the
    /// number of pages removed.
    pub fn incremental_vacuum(&mut self, max_pages: Option<u32>) -> Result<u32> {
        if !self.writable {
            return Err(Error::Message(
                "attempt to write a readonly database".to_owned(),
            ));
        }
        if !self.is_auto_vacuum() {
            return Ok(0);
        }
        let own_transaction = !self.in_transaction;
        if own_transaction {
            self.begin()?;
        }
        match self.vacuum_steps(max_pages) {
            Ok(removed) => {
                if own_transaction {
                    self.commit_transaction()?;
                }
                Ok(removed)
            }
            Err(err) => {
                if own_transaction {
                    let _ = self.rollback();
                }
                Err(err)
            }
        }
    }

    /// Copies a rebuilt database over the open file in place.
    ///
    /// The rebuilt file must already be closed (its pager dropped). Writing
    /// through the existing file handle keeps the file's identity: its
    /// permissions, ownership and any symlink pointing at it survive, and a
    /// WAL database stays in WAL mode (the log is checkpointed first and the
    /// header's read/write versions are restored afterwards). A failure in
    /// the middle of the copy poisons the pager, because the file is then
    /// neither the old nor the new database.
    pub fn install_vacuum(&mut self, rebuilt: &Path) -> Result<()> {
        if !self.writable {
            return Err(Error::Message(
                "attempt to write a readonly database".to_owned(),
            ));
        }
        if self.in_transaction || !self.savepoints.is_empty() {
            return Err(Error::Message(
                "cannot VACUUM from within a transaction".to_owned(),
            ));
        }
        if self.poisoned {
            return Err(Error::Unsupported(
                "pager needs crash recovery; reopen the database",
            ));
        }
        if !self.dirty.is_empty() {
            return Err(Error::Unsupported("VACUUM with uncommitted changes"));
        }

        let wal_mode = self.wal.is_some();
        if wal_mode {
            // Move the log's committed frames into the main file before it
            // is overwritten, and keep the log (and thus WAL mode) in place.
            // The exclusive database lock is kept until the overwrite below
            // finishes, so no reader can see the half-replaced file.
            self.checkpoint_holding_lock()?;
        }
        if self.journal.is_some() {
            // A leftover journal would roll back the new content on reopen.
            self.delete_journal()?;
        }

        if let Err(err) = overwrite_from(&mut self.file, rebuilt, wal_mode) {
            self.poisoned = true;
            return Err(err.into());
        }

        // The file now holds a different database: every cache built from
        // the old one must go.
        self.invalidate_schema_cache();
        self.cache.clear();
        self.reset_cache_ring();
        self.dirty.clear();
        self.savepoints.clear();
        self.journal = None;
        let mut header = read_header(&mut self.file)?;
        clamp_database_size(&mut header, &self.file)?;
        self.db_size_pages = header.database_size_pages;
        self.original_pages = self.db_size_pages;
        if wal_mode {
            // The checkpoint emptied the log; restart it with the (possibly
            // changed) page size so the next commit writes a matching header.
            self.wal = Some(Wal::empty(header.page_size));
        }
        self.header = header;
        self.cache_stamp = Some((self.header.change_counter, self.header.schema_cookie));
        self.started_writing = false;
        self.pending_page_size = None;
        if wal_mode {
            self.end_checkpoint()?;
        }
        self.pending_auto_vacuum = None;
        Ok(())
    }
}
