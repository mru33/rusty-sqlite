//! In-memory databases (`:memory:`) and `PRAGMA temp_store`.
//!
//! An in-memory database keeps its pages in the pager's page cache and has no
//! file, no journal and no WAL. Every page is pinned in the cache (it is never
//! evicted) because the cache *is* the database. The `file` field still holds
//! a handle to the platform's null device so the shared pager plumbing has
//! something to own, but no data ever goes through it.
//!
//! Transactions and savepoints work exactly as for a file database because
//! they snapshot the page cache. A hidden baseline savepoint, opened by
//! [`Pager::begin`] and never exposed through the savepoint API, records the
//! state a `ROLLBACK` returns to.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs::{File, OpenOptions},
    rc::Rc,
};

use crate::{
    error::{Error, Result},
    storage::vfs::{FileLock, LockConfig},
};

use super::{Header, MAGIC, Pager, Savepoint};

/// Name of the hidden savepoint that holds the committed state of an
/// in-memory transaction. The leading NUL can never be part of a SQL
/// identifier, so a user savepoint cannot collide with it.
pub(super) const MEMORY_BASELINE: &str = "\0rusty-memory-baseline";

/// Opens the platform's null device, which stands in for the absent database
/// file. It is never read or written for data.
fn null_file() -> Result<File> {
    let path = if cfg!(windows) { "NUL" } else { "/dev/null" };
    Ok(OpenOptions::new().read(true).write(true).open(path)?)
}

/// Builds a fresh page 1 (database header plus an empty schema b-tree) and
/// parses its header. This mirrors the on-disk initialisation but keeps the
/// bytes in memory.
pub(super) fn initial_page(page_size: u32, reserved_space: u8) -> Result<(Vec<u8>, Header)> {
    if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
        return Err(Error::InvalidDatabase(
            "page size is not a power of two between 512 and 65536",
        ));
    }
    let page_size = usize::try_from(page_size)
        .map_err(|_| Error::InvalidDatabase("page size does not fit in memory"))?;
    let usable =
        page_size
            .checked_sub(usize::from(reserved_space))
            .ok_or(Error::InvalidDatabase(
                "reserved space exceeds the page size",
            ))?;

    let mut page = vec![0u8; page_size];
    page[0..16].copy_from_slice(MAGIC);
    // A page size of 65536 is stored as 1.
    let encoded_page_size = if page_size == 65536 {
        1u16
    } else {
        page_size as u16
    };
    page[16..18].copy_from_slice(&encoded_page_size.to_be_bytes());
    page[18] = 1; // write version: rollback journal
    page[19] = 1; // read version
    page[20] = reserved_space;
    page[21] = 64;
    page[22] = 32;
    page[23] = 32;
    page[24..28].copy_from_slice(&1u32.to_be_bytes()); // change counter
    page[28..32].copy_from_slice(&1u32.to_be_bytes()); // database size in pages
    page[40..44].copy_from_slice(&0u32.to_be_bytes()); // schema cookie
    page[44..48].copy_from_slice(&4u32.to_be_bytes()); // schema format
    page[56..60].copy_from_slice(&1u32.to_be_bytes()); // UTF-8
    page[92..96].copy_from_slice(&1u32.to_be_bytes()); // version valid for
    page[96..100].copy_from_slice(&3_055_000u32.to_be_bytes()); // sqlite version

    // Page 1 is an empty table leaf after the 100-byte database header.
    page[100] = 0x0d;
    let encoded_start = if usable == 65536 { 0 } else { usable as u16 };
    page[105..107].copy_from_slice(&encoded_start.to_be_bytes());

    let header = Header::parse(&page[..100])?;
    Ok((page, header))
}

impl Pager {
    /// Opens an empty in-memory database, like SQLite's `:memory:`.
    ///
    /// The database has no file and no journal, is read-write, and is private
    /// to this pager: two calls produce two independent databases.
    pub fn open_memory() -> Result<Self> {
        Self::open_memory_with(4096, 0)
    }

    /// Opens an empty in-memory database with the given page size and
    /// reserved space.
    pub fn open_memory_with(page_size: u32, reserved_space: u8) -> Result<Self> {
        let (page, header) = initial_page(page_size, reserved_space)?;
        Ok(Self {
            file: null_file()?,
            path: None,
            header,
            cache: HashMap::from([(1u32, Rc::new(page))]),
            cache_ring: VecDeque::from([1u32]),
            cache_ref: HashMap::from([(1u32, true)]),
            cache_stamp: None,
            // Every in-memory page stays dirty so the clock eviction never
            // drops a page: the cache is the only copy of the database.
            dirty: BTreeSet::from([1u32]),
            journal: None,
            original_pages: 1,
            db_size_pages: 1,
            writable: true,
            db_lock: FileLock::Shared,
            wal_lock: None,
            lock_config: LockConfig::default(),
            wal: None,
            started_writing: false,
            poisoned: false,
            in_transaction: false,
            savepoints: Vec::new(),
            recursive_triggers: false,
            foreign_keys: false,
            defer_foreign_keys: false,
            pending_foreign_keys: Vec::new(),
            explicit_transaction: false,
            foreign_key_depth: 0,
            trigger_stack: Vec::new(),
            view_stack: Vec::new(),
            autoinc: Vec::new(),
            statement_depth: 0,
            autoinc_snapshot: None,
            synchronous: 2,
            // The reported default matches SQLite; every in-memory page is
            // dirty, so the clock never evicts it whatever the limit says.
            cache_size: None,
            journal_mode: None,
            pending_page_size: None,
            pending_auto_vacuum: None,
            schema_cache: None,
            table_def_cache: HashMap::new(),
            attached: Vec::new(),
            settings: super::header::PragmaSettings::default(),
            virtual_tables: HashMap::new(),
        })
    }

    /// Whether this pager is an in-memory database.
    #[must_use]
    pub fn is_memory(&self) -> bool {
        self.path.is_none()
    }

    /// Records the committed state when a transaction starts.
    pub(super) fn push_memory_baseline(&mut self) {
        self.savepoints.push(Savepoint {
            name: MEMORY_BASELINE.to_owned(),
            started_transaction: false,
            cache: self.cache.clone(),
            dirty: self.dirty.clone(),
            db_size_pages: self.db_size_pages,
            header: self.header.clone(),
            pending_foreign_keys: self.pending_foreign_keys.clone(),
        });
    }

    /// Commits an in-memory transaction: the page cache already holds the
    /// new state, so only the header page is refreshed.
    pub(super) fn memory_commit(&mut self) -> Result<()> {
        self.update_header_page()?;
        self.savepoints.clear();
        self.started_writing = false;
        self.original_pages = self.db_size_pages;
        Ok(())
    }

    /// Rolls an in-memory transaction back to its baseline.
    pub(super) fn memory_rollback(&mut self) {
        if let Some(snapshot) = self.savepoints.first() {
            self.cache = snapshot.cache.clone();
            self.dirty = snapshot.dirty.clone();
            self.db_size_pages = snapshot.db_size_pages;
            self.header = snapshot.header.clone();
            self.pending_foreign_keys = snapshot.pending_foreign_keys.clone();
        }
        self.reset_cache_ring();
        self.savepoints.clear();
        self.pending_foreign_keys.clear();
        self.original_pages = self.db_size_pages;
        self.invalidate_schema_cache();
    }
}
