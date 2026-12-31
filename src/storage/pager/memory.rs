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
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    error::{Error, Result},
    storage::{
        schema::SchemaEntry,
        vfs::{FileLock, LockConfig},
    },
};

use super::{Header, MAGIC, PageData, Pager, Savepoint};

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

/// Resolves the database size for an in-memory image, matching SQLite's
/// `lockBtree` rule: the in-header size is trusted only when it is
/// self-consistent (version-valid-for equals the change counter) and non-zero;
/// otherwise the image size is used. A trusted size larger than the image is
/// corruption.
fn resolve_image_db_size(header: &mut Header, page_count: u32) -> Result<u32> {
    let file_pages = u64::from(page_count);
    if header.version_valid_for != header.change_counter || header.database_size_pages == 0 {
        header.database_size_pages = page_count;
    } else if u64::from(header.database_size_pages) > file_pages {
        return Err(Error::InvalidDatabase("database disk image is malformed"));
    }
    Ok(header.database_size_pages)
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
        Self::open_memory_with(super::default_page_size(), 0)
    }

    /// Opens an empty in-memory database with the given page size and
    /// reserved space.
    pub fn open_memory_with(page_size: u32, reserved_space: u8) -> Result<Self> {
        let (page, header) = initial_page(page_size, reserved_space)?;
        Ok(Self {
            file: null_file()?,
            path: None,
            header,
            cache: super::cache::PageMap::from_iter([(1u32, PageData::from_owned(page))]),
            cache_ring: VecDeque::from([1u32]),
            cache_ref: super::cache::PageMap::from_iter([(1u32, true)]),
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
            pending_text_encoding: None,
            schema_cache: None,
            table_def_cache: HashMap::new(),
            attached: Vec::new(),
            logical_name: "main".to_owned(),
            accessed_in_transaction: false,
            logical_order: Vec::new(),
            trigger_targets: HashMap::new(),
            temp: None,
            settings: super::header::PragmaSettings::default(),
            virtual_tables: HashMap::new(),
            exec_control: None,
            exec_running: 0,
            change_hooks: None,
            dynamic_functions: None,
            cache_hits: 0,
            cache_misses: 0,
            cache_writes: 0,
            cache_peak_pages: 0,
            autovacuum_pages: None,
            collation_needed: None,
            scan_stats: Vec::new(),
        })
    }

    /// Opens an in-memory database from a SQLite database image.
    ///
    /// The image must contain a whole number of pages and start with a valid
    /// database header. Every page is copied into the pager's cache, so the
    /// resulting pager is independent of `image`. An empty image opens a new
    /// empty database.
    pub fn open_memory_image(image: &[u8]) -> Result<Self> {
        if image.is_empty() {
            return Self::open_memory();
        }
        let mut header = Header::parse(image)?;
        let page_size = usize::try_from(header.page_size)
            .map_err(|_| Error::InvalidDatabase("page size does not fit in memory"))?;
        if image.len() < page_size || !image.len().is_multiple_of(page_size) {
            return Err(Error::InvalidDatabase(
                "database image is not a whole number of pages",
            ));
        }
        let page_count = u32::try_from(image.len() / page_size)
            .map_err(|_| Error::InvalidDatabase("database image is too large"))?;
        let db_size_pages = resolve_image_db_size(&mut header, page_count)?;
        let mut pager = Self::open_memory_with(header.page_size, header.reserved_space)?;
        pager.cache.clear();
        pager.cache_ring.clear();
        pager.cache_ref.clear();
        let mut dirty = BTreeSet::new();
        for index in 0..db_size_pages {
            let start = index as usize * page_size;
            let number = index + 1;
            pager
                .cache
                .insert(number, PageData::from_owned(image[start..start + page_size].to_vec()));
            pager.cache_ring.push_back(number);
            pager.cache_ref.insert(number, true);
            dirty.insert(number);
        }
        pager.dirty = dirty;
        pager.header = header;
        pager.db_size_pages = db_size_pages;
        pager.original_pages = db_size_pages;
        Ok(pager)
    }

    /// Whether this pager is an in-memory database.
    #[must_use]
    pub fn is_memory(&self) -> bool {
        self.path.is_none()
    }

    /// Installs a rebuilt database image over this in-memory pager.
    ///
    /// Used by plain `VACUUM` on a `:memory:` database: the caller builds the
    /// new image in a temporary file, then hands it here.
    pub fn install_vacuum_memory(&mut self, rebuilt: &Path) -> Result<()> {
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

        let image = std::fs::read(rebuilt)?;
        let mut header = Header::parse(&image)?;
        let page_size = usize::try_from(header.page_size)
            .map_err(|_| Error::InvalidDatabase("page size does not fit in memory"))?;
        if image.len() < page_size || !image.len().is_multiple_of(page_size) {
            return Err(Error::InvalidDatabase(
                "database image is not a whole number of pages",
            ));
        }
        let page_count = u32::try_from(image.len() / page_size)
            .map_err(|_| Error::InvalidDatabase("database image is too large"))?;
        let db_size_pages = resolve_image_db_size(&mut header, page_count)?;

        self.invalidate_schema_cache();
        self.cache.clear();
        self.reset_cache_ring();
        self.dirty.clear();
        self.savepoints.clear();
        self.journal = None;

        let mut dirty = BTreeSet::new();
        for index in 0..db_size_pages {
            let start = index as usize * page_size;
            let number = index + 1;
            self.cache
                .insert(number, PageData::from_owned(image[start..start + page_size].to_vec()));
            self.cache_ring.push_back(number);
            self.cache_ref.insert(number, true);
            dirty.insert(number);
        }
        self.dirty = dirty;
        self.header = header;
        self.db_size_pages = db_size_pages;
        self.original_pages = db_size_pages;
        self.cache_stamp = Some((self.header.change_counter, self.header.schema_cookie));
        self.started_writing = false;
        self.pending_page_size = None;
        self.pending_auto_vacuum = None;
        Ok(())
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
            pending_text_encoding: self.pending_text_encoding,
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

    /// The TEMP database, when it has been created.
    #[must_use]
    pub fn temp_pager(&self) -> Option<&Pager> {
        self.temp.as_ref().map(TempDatabase::pager)
    }

    /// The TEMP database, when it has been created.
    #[must_use]
    pub fn temp_pager_mut(&mut self) -> Option<&mut Pager> {
        self.temp.as_mut().map(TempDatabase::pager_mut)
    }

    /// The TEMP database, creating it on first use.
    ///
    /// `PRAGMA temp_store` decides where it lives: `MEMORY` (2) uses the
    /// in-memory pager, everything else a private file in the temp
    /// directory.
    pub fn ensure_temp(&mut self) -> Result<&mut Pager> {
        if self.temp.is_none() {
            let mut database = if self.settings.temp_store == 2 {
                TempDatabase::memory()?
            } else {
                TempDatabase::file(temp_file_path(&self.temp_directory()))?
            };
            "temp".clone_into(&mut database.pager_mut().logical_name);
            self.temp = Some(database);
        }
        Ok(self
            .temp
            .as_mut()
            .expect("temp was just created")
            .pager_mut())
    }

    /// Drops the TEMP database and its file, if any.
    ///
    /// SQLite closes the temp database when `PRAGMA temp_store` changes, so
    /// every temp object disappears.
    pub fn discard_temp(&mut self) {
        self.temp = None;
    }

    /// Takes the TEMP database container out, preserving its file cleanup.
    pub(crate) fn take_temp_database(&mut self) -> Option<TempDatabase> {
        self.temp.take()
    }

    /// Restores the TEMP database container after a routed statement.
    pub(crate) fn restore_temp_database(&mut self, temp: TempDatabase) {
        self.temp = Some(temp);
    }

    /// The TEMP schema entries, when the TEMP database exists.
    pub fn temp_schema_entries(&mut self) -> Result<Option<Rc<Vec<SchemaEntry>>>> {
        match &mut self.temp {
            Some(database) => Ok(Some(database.pager_mut().schema_entries()?)),
            None => Ok(None),
        }
    }

    /// Joins the TEMP database to an already open transaction.
    ///
    /// The TEMP database is created lazily, so a `CREATE TEMP` inside a
    /// transaction may be its first use; it must then join the transaction
    /// and mirror every open savepoint so ROLLBACK reaches it too.
    pub fn sync_temp_transaction(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Ok(());
        }
        let savepoints: Vec<String> = self
            .savepoints
            .iter()
            .filter(|savepoint| savepoint.name != MEMORY_BASELINE)
            .map(|savepoint| savepoint.name.clone())
            .collect();
        if let Some(database) = &mut self.temp {
            let pager = database.pager_mut();
            if !pager.in_transaction {
                pager.begin()?;
            }
            for name in savepoints {
                if pager.find_savepoint(&name).is_err() {
                    pager.savepoint(&name)?;
                }
            }
        }
        Ok(())
    }

    /// Starts a transaction on the TEMP database, if it exists.
    pub(super) fn begin_temp(&mut self) -> Result<()> {
        if let Some(database) = &mut self.temp
            && !database.pager().in_transaction
        {
            database.pager_mut().begin()?;
        }
        Ok(())
    }

    /// Mirrors a savepoint onto the TEMP database.
    pub(super) fn savepoint_temp(&mut self, name: &str) -> Result<()> {
        if let Some(database) = &mut self.temp {
            database.pager_mut().savepoint(name)?;
        }
        Ok(())
    }

    /// Releases a savepoint on the TEMP database when it has it.
    pub(super) fn release_temp(&mut self, name: &str) -> Result<()> {
        if let Some(database) = &mut self.temp
            && database.pager().find_savepoint(name).is_ok()
        {
            database.pager_mut().release(name)?;
        }
        Ok(())
    }

    /// Rolls the TEMP database back to a savepoint.
    pub(super) fn rollback_to_temp(&mut self, name: &str) -> Result<()> {
        if let Some(database) = &mut self.temp
            && database.pager().find_savepoint(name).is_ok()
        {
            database.pager_mut().rollback_to(name)?;
        }
        Ok(())
    }

    /// Discards the TEMP database's transaction.
    pub(super) fn rollback_temp(&mut self) -> Result<()> {
        if let Some(database) = &mut self.temp {
            let pager = database.pager_mut();
            if pager.in_transaction {
                pager.rollback()?;
            } else if pager.has_pending_write() {
                pager.discard();
            }
        }
        Ok(())
    }

    /// Commits the TEMP database outside the multi-database super-journal,
    /// exactly as SQLite excludes TEMP from it.
    pub(super) fn commit_temp(&mut self) -> Result<()> {
        if let Some(database) = &mut self.temp {
            let pager = database.pager_mut();
            if pager.in_transaction || pager.has_uncommitted_changes() {
                pager.commit()?;
            }
            pager.savepoints.clear();
            pager.in_transaction = false;
            pager.original_pages = pager.db_size_pages;
        }
        Ok(())
    }

    /// Directory where a FILE temp database is created.
    fn temp_directory(&self) -> PathBuf {
        self.settings
            .temp_store_directory
            .as_ref()
            .map_or_else(std::env::temp_dir, PathBuf::from)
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

/// The TEMP database of one connection.
///
/// It is a full pager of its own, either in memory or backed by a private
/// file that is removed when the connection closes. Temp objects are never
/// part of the main database file, so they vanish on reopen just as they do
/// in SQLite.
pub(crate) struct TempDatabase {
    pager: Option<Box<Pager>>,
    file: Option<PathBuf>,
}

impl TempDatabase {
    /// An in-memory TEMP database (`PRAGMA temp_store = MEMORY`).
    fn memory() -> Result<Self> {
        Ok(Self {
            pager: Some(Box::new(Pager::open_memory()?)),
            file: None,
        })
    }

    /// A file-backed TEMP database (`PRAGMA temp_store = FILE`).
    fn file(path: PathBuf) -> Result<Self> {
        let pager = Pager::open_or_create(&path)?;
        Ok(Self {
            pager: Some(Box::new(pager)),
            file: Some(path),
        })
    }

    pub(super) fn pager(&self) -> &Pager {
        self.pager.as_ref().expect("temp database is open")
    }

    pub(super) fn pager_mut(&mut self) -> &mut Pager {
        self.pager.as_mut().expect("temp database is open")
    }

    /// Takes the TEMP pager out while a routed statement uses it as the active
    /// database.
    pub(crate) fn take_pager(&mut self) -> Option<Pager> {
        self.pager.take().map(|pager| *pager)
    }

    /// Puts the TEMP pager back after a routed statement finishes.
    pub(crate) fn put_pager(&mut self, pager: Pager) {
        self.pager = Some(Box::new(pager));
    }
}

impl Drop for TempDatabase {
    fn drop(&mut self) {
        // Close the pager first so its locks and journal are released, then
        // remove the private file.
        drop(self.pager.take());
        if let Some(path) = self.file.take() {
            remove_temp_files(&path);
        }
    }
}

/// A unique, private file name for a FILE TEMP database.
fn temp_file_path(directory: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    directory.join(format!(
        "rusty-temp-{}-{nanos}-{counter}.db",
        std::process::id()
    ))
}

/// Removes a temp database and every side file it may have left.
fn remove_temp_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut side = path.as_os_str().to_owned();
        side.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(side));
    }
}
