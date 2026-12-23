//! The pager: reads and writes fixed-size pages of a database file.
//!
//! The first 100 bytes of page 1 form the database header, documented in
//! <https://sqlite.org/fileformat2.html#the_database_header>.
//!
//! Writes follow SQLite's rollback-journal protocol: the original content
//! of every modified page is saved to `<db>-journal` first, pages are
//! written to the database at commit, and the journal is deleted only after
//! the database file has been synced. A crash at any point leaves either the
//! old database or a hot journal that the next open rolls back.

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    rc::Rc,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    error::{Error, Result},
    sql::ast::TableDef,
};

use super::{
    record::Value,
    schema::{self, SchemaEntry},
    wal::{self, Wal},
};

/// Magic string at the start of every SQLite 3 database file.
pub const MAGIC: &[u8; 16] = b"SQLite format 3\0";

const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
const JOURNAL_HEADER_SIZE: usize = 28;
const JOURNAL_SECTOR_SIZE: u32 = 512;
/// Checkpoint automatically once the WAL holds this many frames.
const AUTO_CHECKPOINT_FRAMES: u32 = 1000;

/// Text encoding of the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    /// UTF-8.
    Utf8,
    /// UTF-16 little endian.
    Utf16Le,
    /// UTF-16 big endian.
    Utf16Be,
}

/// The 100-byte database header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Page size in bytes, a power of two between 512 and 65536.
    pub page_size: u32,
    /// File format write version (1 = rollback journal, 2 = WAL).
    pub write_version: u8,
    /// File format read version (1 = rollback journal, 2 = WAL).
    pub read_version: u8,
    /// Bytes reserved at the end of every page.
    pub reserved_space: u8,
    /// Maximum embedded payload fraction (always 64).
    pub max_payload_fraction: u8,
    /// Minimum embedded payload fraction (always 32).
    pub min_payload_fraction: u8,
    /// Leaf payload fraction (always 32).
    pub leaf_payload_fraction: u8,
    /// File change counter.
    pub change_counter: u32,
    /// Size of the database in pages.
    pub database_size_pages: u32,
    /// First freelist trunk page, or 0.
    pub freelist_trunk: u32,
    /// Number of freelist pages.
    pub freelist_pages: u32,
    /// Schema cookie, bumped whenever the schema changes.
    pub schema_cookie: u32,
    /// Schema format number.
    pub schema_format: u32,
    /// Suggested page cache size.
    pub default_cache_size: u32,
    /// Largest root B-tree page when auto-vacuum is enabled.
    pub largest_root_btree: u32,
    /// Text encoding.
    pub text_encoding: TextEncoding,
    /// User version (`PRAGMA user_version`).
    pub user_version: u32,
    /// Non-zero for incremental vacuum mode.
    pub incremental_vacuum: u32,
    /// Application id.
    pub application_id: u32,
    /// Version-valid-for number.
    pub version_valid_for: u32,
    /// SQLite version that last wrote the file, as `X.Y.Z`.
    pub sqlite_version: u32,
}

fn be_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn be_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

impl Header {
    /// Parses and validates the 100-byte header.
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < 100 {
            return Err(Error::InvalidDatabase("header is shorter than 100 bytes"));
        }
        if &buf[0..16] != MAGIC {
            return Err(Error::InvalidDatabase("bad magic string"));
        }

        // A page size of 1 encodes 65536.
        let page_size = match be_u16(buf, 16) {
            1 => 65536,
            size => u32::from(size),
        };
        if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
            return Err(Error::InvalidDatabase("page size is not a power of two"));
        }

        let text_encoding = match be_u32(buf, 56) {
            // 0 means unset (empty database); SQLite treats it as UTF-8.
            0 | 1 => TextEncoding::Utf8,
            2 => TextEncoding::Utf16Le,
            3 => TextEncoding::Utf16Be,
            _ => return Err(Error::InvalidDatabase("unknown text encoding")),
        };

        Ok(Self {
            page_size,
            write_version: buf[18],
            read_version: buf[19],
            reserved_space: buf[20],
            max_payload_fraction: buf[21],
            min_payload_fraction: buf[22],
            leaf_payload_fraction: buf[23],
            change_counter: be_u32(buf, 24),
            database_size_pages: be_u32(buf, 28),
            freelist_trunk: be_u32(buf, 32),
            freelist_pages: be_u32(buf, 36),
            schema_cookie: be_u32(buf, 40),
            schema_format: be_u32(buf, 44),
            default_cache_size: be_u32(buf, 48),
            largest_root_btree: be_u32(buf, 52),
            text_encoding,
            user_version: be_u32(buf, 60),
            incremental_vacuum: be_u32(buf, 64),
            application_id: be_u32(buf, 68),
            version_valid_for: be_u32(buf, 92),
            sqlite_version: be_u32(buf, 96),
        })
    }

    /// Usable bytes per page (page size minus reserved space).
    #[must_use]
    pub fn usable_size(&self) -> u32 {
        self.page_size - u32::from(self.reserved_space)
    }
}

/// SQLite's journal checksum: the nonce plus selected page bytes.
fn checksum(nonce: u32, page: &[u8]) -> u32 {
    let mut sum = nonce;
    let mut offset = page.len();
    while offset > 200 {
        offset -= 200;
        sum = sum.wrapping_add(u32::from(page[offset]));
    }
    sum
}

fn journal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-journal");
    PathBuf::from(name)
}

/// Makes directory entry changes (journal create/delete) durable.
fn sync_parent_directory(path: &Path) {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent()
            && let Ok(directory) = File::open(parent)
        {
            let _ = directory.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

struct Journal {
    file: File,
    path: PathBuf,
    nonce: u32,
    count: u32,
    pages: HashSet<u32>,
}

/// An attached database, reached through the connection that attached it.
///
/// Attached databases are opened read-only in this phase: they are never
/// written and take no part in the main database's journal or savepoints.
pub struct AttachedDatabase {
    name: String,
    pager: Pager,
}

impl AttachedDatabase {
    /// The name the database was attached under.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The attached database's pager.
    #[must_use]
    pub fn pager(&self) -> &Pager {
        &self.pager
    }

    /// The attached database's pager.
    #[must_use]
    pub fn pager_mut(&mut self) -> &mut Pager {
        &mut self.pager
    }
}

/// Maximum number of attached databases, matching SQLite's default.
pub const MAX_ATTACHED: usize = 10;

/// Reads and writes pages of a database file.
#[allow(clippy::struct_excessive_bools)]
pub struct Pager {
    file: File,
    path: Option<PathBuf>,
    header: Header,
    cache: HashMap<u32, Rc<Vec<u8>>>,
    /// Clock ring of cached page numbers, used for eviction.
    cache_ring: VecDeque<u32>,
    /// Reference bits for the clock eviction algorithm.
    cache_ref: HashMap<u32, bool>,
    /// Change counter and schema cookie the caches were built from, so a
    /// read-only connection notices an external writer.
    cache_stamp: Option<(u32, u32)>,
    dirty: BTreeSet<u32>,
    journal: Option<Journal>,
    /// Database size when the pager was opened, in pages.
    original_pages: u32,
    /// Current database size, in pages.
    db_size_pages: u32,
    writable: bool,
    /// Committed pages from a write-ahead log, when one exists.
    wal: Option<Wal>,
    /// Set once commit starts writing the database file, so a failed commit
    /// keeps its journal for recovery.
    started_writing: bool,
    /// Set when a failed commit may have left the database half written;
    /// the pager must not be used again until reopened.
    poisoned: bool,
    /// Whether an explicit transaction is open.
    in_transaction: bool,
    /// Snapshots for `SAVEPOINT`, outermost first.
    savepoints: Vec<Savepoint>,
    /// Whether triggers may fire recursively (`PRAGMA recursive_triggers`).
    recursive_triggers: bool,
    /// Whether foreign key constraints are enforced (`PRAGMA foreign_keys`).
    foreign_keys: bool,
    /// Whether every foreign key check waits for COMMIT
    /// (`PRAGMA defer_foreign_keys`).
    defer_foreign_keys: bool,
    /// Foreign key checks waiting for the end of the statement or COMMIT.
    pending_foreign_keys: Vec<PendingForeignKeyCheck>,
    /// Whether an explicit `BEGIN` opened the transaction.
    explicit_transaction: bool,
    /// Nesting depth of foreign key action programs, to stop runaway
    /// recursion between tables.
    foreign_key_depth: usize,
    /// Names of the trigger programs currently executing, outermost first.
    trigger_stack: Vec<String>,
    /// Names of the views currently being expanded, outermost first.
    view_stack: Vec<String>,
    /// `PRAGMA synchronous` for this connection.
    synchronous: u8,
    /// `PRAGMA cache_size` override for this connection.
    cache_size: Option<i64>,
    /// `PRAGMA journal_mode` override for this connection.
    journal_mode: Option<String>,
    /// Page size requested by `PRAGMA page_size`, applied by `VACUUM`.
    pending_page_size: Option<u32>,
    /// `sqlite_schema` rows, keyed by the schema cookie they were read at.
    schema_cache: Option<(u32, Rc<Vec<SchemaEntry>>)>,
    /// Parsed `CREATE TABLE` definitions, keyed by lowercased table name.
    table_def_cache: HashMap<String, Rc<TableDef>>,
    /// Databases attached to this connection, in attach order, read-only.
    attached: Vec<AttachedDatabase>,
}

/// One foreign key check that still has to be verified, at the end of the
/// statement for immediate constraints or at COMMIT for deferred ones.
#[derive(Debug, Clone)]
pub struct PendingForeignKeyCheck {
    /// Child table the constraint belongs to.
    pub child_table: String,
    /// Position of the constraint in the child's [`TableDef::foreign_keys`].
    pub fk_index: usize,
    /// Child key values with the parent key's affinity applied.
    pub key: Vec<Value>,
    /// Whether the check waits for COMMIT.
    pub deferred: bool,
}

/// A `SAVEPOINT` snapshot of the uncommitted state.
struct Savepoint {
    name: String,
    /// Whether this savepoint opened the transaction.
    started_transaction: bool,
    /// The page cache at savepoint time. Pages are shared through `Rc`, so
    /// taking a snapshot only copies pointers.
    cache: HashMap<u32, Rc<Vec<u8>>>,
    dirty: BTreeSet<u32>,
    db_size_pages: u32,
    header: Header,
    /// Pending foreign key checks at savepoint time.
    pending_foreign_keys: Vec<PendingForeignKeyCheck>,
}

impl Pager {
    /// Opens a database file read-only.
    ///
    /// Takes a shared file lock. A hot journal is refused: only a read-write
    /// connection can roll it back.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut file = File::open(&path)?;
        file.lock_shared()?;
        let journal = journal_path(&path);
        if let Ok(metadata) = std::fs::metadata(&journal)
            && metadata.len() > u64::from(JOURNAL_SECTOR_SIZE)
        {
            return Err(Error::Unsupported(
                "database has a hot journal; open it read-write to recover",
            ));
        }

        let wal = Wal::read(&path, None)?;
        let mut header = match wal.as_ref().and_then(|wal| wal.page(1)) {
            // The WAL's page 1 is authoritative: the main file may be
            // frozen at the last checkpoint.
            Some(page) => Header::parse(page)?,
            None => read_header(&mut file)?,
        };
        if let Some(wal) = &wal {
            if wal.page_size() != header.page_size {
                return Err(Error::InvalidDatabase(
                    "WAL page size does not match the database",
                ));
            }
            // The WAL is authoritative for the database size.
            header.database_size_pages = wal.db_size();
        }

        if wal.is_none() {
            clamp_database_size(&mut header, &file)?;
        }

        let db_size_pages = header.database_size_pages;
        let cache_stamp = Some((header.change_counter, header.schema_cookie));
        Ok(Self {
            file,
            path: Some(path),
            header,
            cache: HashMap::new(),
            cache_ring: VecDeque::new(),
            cache_ref: HashMap::new(),
            cache_stamp,
            dirty: BTreeSet::new(),
            journal: None,
            original_pages: db_size_pages,
            db_size_pages,
            writable: false,
            wal,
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
            synchronous: 2,
            cache_size: None,
            journal_mode: None,
            pending_page_size: None,
            schema_cache: None,
            table_def_cache: HashMap::new(),
            attached: Vec::new(),
        })
    }

    /// Opens a database for reading and writing, creating it if it is
    /// missing or empty.
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_or_create_with(path, 4096, 0)
    }

    /// Opens a database for reading and writing, creating it with the given
    /// page size and reserved space if it is missing or empty.
    pub fn open_or_create_with(
        path: impl AsRef<Path>,
        page_size: u32,
        reserved_space: u8,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        // A WAL can hold the whole database, including page 1.
        let wal_has_data =
            std::fs::metadata(wal::wal_path(&path)).is_ok_and(|metadata| metadata.len() > 0);

        match OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(mut file) => {
                // We created the file: initialize it under the lock so a
                // second connection cannot race us.
                file.lock()?;
                if !wal_has_data {
                    initialize_database(&mut file, page_size, reserved_space)?;
                }
                file.unlock()?;
                drop(file);
                Self::open_rw(path)
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                // An existing empty file (created by another tool) is
                // initialized too, under the lock.
                if !wal_has_data && std::fs::metadata(&path)?.len() == 0 {
                    let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
                    file.lock()?;
                    if file.metadata()?.len() == 0 {
                        initialize_database(&mut file, page_size, reserved_space)?;
                    }
                    file.unlock()?;
                }
                Self::open_rw(path)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Opens a database file for reading and writing.
    ///
    /// Takes an exclusive file lock and rolls back a hot journal left by a
    /// previous crash before reading the header. When a write-ahead log
    /// exists, writes are appended to it and the main database is left
    /// alone (a checkpoint is the only operation that copies it back).
    pub fn open_rw(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let has_wal = std::fs::metadata(wal::wal_path(&path)).is_ok();
        // Updating the WAL-index in a -shm file correctly is out of scope;
        // refuse rather than corrupt SQLite's shared state.
        if has_wal && std::fs::metadata(wal::shm_path(&path)).is_ok() {
            return Err(Error::Unsupported(
                "writing to a WAL database with a shared-memory index",
            ));
        }

        let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
        file.lock()?;
        if !has_wal {
            recover_hot_journal(&mut file, &path)?;
        }

        let mut wal = if has_wal {
            Wal::open_for_write(&path, None)?
        } else {
            None
        };
        let mut header = match wal.as_ref().and_then(|log| log.page(1)) {
            // The WAL's page 1 is authoritative: the main file may be
            // frozen at the last checkpoint.
            Some(page) => Header::parse(page)?,
            None => read_header(&mut file)?,
        };
        if let Some(log) = &wal {
            if log.page_size() != header.page_size {
                return Err(Error::InvalidDatabase(
                    "WAL page size does not match the database",
                ));
            }
            if log.mx_frame() > 0 {
                // The WAL is authoritative for the database size.
                header.database_size_pages = log.db_size();
            }
        } else if has_wal {
            // The log header is unusable; start a fresh log on commit.
            wal = Some(Wal::empty(header.page_size));
        }
        if wal.is_none() {
            clamp_database_size(&mut header, &file)?;
        }

        let db_size_pages = header.database_size_pages;
        let cache_stamp = Some((header.change_counter, header.schema_cookie));
        Ok(Self {
            file,
            path: Some(path),
            header,
            cache: HashMap::new(),
            cache_ring: VecDeque::new(),
            cache_ref: HashMap::new(),
            cache_stamp,
            dirty: BTreeSet::new(),
            journal: None,
            original_pages: db_size_pages,
            db_size_pages,
            writable: true,
            wal,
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
            synchronous: 2,
            cache_size: None,
            journal_mode: None,
            pending_page_size: None,
            schema_cache: None,
            table_def_cache: HashMap::new(),
            attached: Vec::new(),
        })
    }

    /// The parsed database header.
    #[must_use]
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The current database size in pages, including uncommitted growth.
    #[must_use]
    pub fn db_size_pages(&self) -> u32 {
        self.db_size_pages
    }

    /// Reads a single page by number (1-based).
    pub fn read_page(&mut self, page_number: u32) -> Result<Vec<u8>> {
        if page_number == 0 {
            return Err(Error::InvalidDatabase("page numbers are 1-based"));
        }
        // Staged or cached pages are newer than the WAL snapshot.
        if let Some(page) = self.cache.get(&page_number) {
            let page = page.as_ref().clone();
            self.touch_cached(page_number);
            return Ok(page);
        }
        // Committed WAL frames take precedence over the main file.
        if let Some(wal) = &self.wal
            && let Some(page) = wal.page(page_number)
        {
            return Ok(page.to_vec());
        }
        let offset = u64::from(page_number - 1) * u64::from(self.header.page_size);
        let mut page = vec![0u8; self.header.page_size as usize];
        match self.read_page_at(offset, &mut page) {
            Ok(()) => {}
            // Pages allocated but not written yet read as zeros.
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                if page_number > self.db_size_pages {
                    return Err(Error::InvalidDatabase(
                        "page number is past the end of the database",
                    ));
                }
                page.fill(0);
            }
            Err(err) => return Err(err.into()),
        }
        self.insert_cached(page_number, Rc::new(page.clone()));
        Ok(page)
    }

    /// Reads exactly `buffer.len()` bytes at `offset`.
    ///
    /// Unix uses a positioned read, avoiding a seek and the shared file
    /// position; other platforms fall back to seek plus read.
    fn read_page_at(&mut self, offset: u64, buffer: &mut [u8]) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(buffer, offset)
        }
        #[cfg(not(unix))]
        {
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.read_exact(buffer)
        }
    }

    /// Stages a page write. The page reaches the file at commit.
    pub fn write_page(&mut self, page_number: u32, data: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::Unsupported("writing to a read-only database"));
        }
        if page_number == 0 {
            return Err(Error::InvalidDatabase("page numbers are 1-based"));
        }
        if data.len() != self.header.page_size as usize {
            return Err(Error::InvalidDatabase("page has the wrong size"));
        }
        self.journal_page(page_number)?;
        // Mark the page dirty before it enters the cache so eviction can
        // never drop the just-written page.
        self.dirty.insert(page_number);
        self.insert_cached(page_number, Rc::new(data.to_vec()));
        Ok(())
    }

    /// Marks a cached page as recently used.
    fn touch_cached(&mut self, page_number: u32) {
        if let Some(referenced) = self.cache_ref.get_mut(&page_number) {
            *referenced = true;
        }
    }

    /// Adds a page to the cache and evicts clean pages beyond the limit.
    fn insert_cached(&mut self, page_number: u32, data: Rc<Vec<u8>>) {
        let is_new = self.cache.insert(page_number, data).is_none();
        self.cache_ref.insert(page_number, true);
        if is_new {
            self.cache_ring.push_back(page_number);
        }
        self.evict_to_limit();
    }

    /// The page cache limit from `PRAGMA cache_size`.
    ///
    /// A positive value is a page count; a negative value is KiB of cache,
    /// like SQLite. The default is SQLite's -2000 (2000 KiB).
    fn cache_limit_pages(&self) -> usize {
        let configured = self.cache_size.or_else(|| {
            (self.header.default_cache_size != 0)
                .then_some(i64::from(self.header.default_cache_size))
        });
        let value = configured.unwrap_or(-2000);
        let pages = if value >= 0 {
            value
        } else {
            value
                .saturating_neg()
                .saturating_mul(1024)
                .checked_div(i64::from(self.header.page_size))
                .unwrap_or(0)
        };
        usize::try_from(pages.max(1)).unwrap_or(usize::MAX)
    }

    /// Evicts clean pages until the cache fits its limit.
    fn evict_to_limit(&mut self) {
        let limit = self.cache_limit_pages();
        while self.cache.len() > limit {
            if !self.evict_one() {
                break;
            }
        }
    }

    /// Evicts one clean page with the clock algorithm. Returns whether a
    /// page was evicted.
    fn evict_one(&mut self) -> bool {
        // Two passes are enough: the first clears reference bits, the
        // second evicts a clean page. Dirty pages are always skipped.
        let mut budget = self.cache_ring.len().saturating_mul(2).max(1);
        while budget > 0 {
            budget -= 1;
            let Some(page_number) = self.cache_ring.pop_front() else {
                return false;
            };
            if !self.cache.contains_key(&page_number) {
                self.cache_ref.remove(&page_number);
                continue;
            }
            if self.cache_ref.get(&page_number).copied().unwrap_or(false) {
                self.cache_ref.insert(page_number, false);
                self.cache_ring.push_back(page_number);
                continue;
            }
            if self.dirty.contains(&page_number) {
                // Never evict an uncommitted page: the journal may not hold
                // it yet. Clean pages named by a savepoint snapshot are safe
                // to evict: the snapshot owns its own `Rc` to the bytes.
                self.cache_ring.push_back(page_number);
                continue;
            }
            self.cache.remove(&page_number);
            self.cache_ref.remove(&page_number);
            return true;
        }
        false
    }

    /// Rebuilds the clock ring after the cache was replaced wholesale.
    fn reset_cache_ring(&mut self) {
        self.cache_ring.clear();
        self.cache_ref.clear();
        let mut pages: Vec<u32> = self.cache.keys().copied().collect();
        pages.sort_unstable();
        for page_number in pages {
            self.cache_ref.insert(page_number, true);
            self.cache_ring.push_back(page_number);
        }
    }

    /// Number of pages currently held in the page cache.
    #[cfg(test)]
    fn cached_page_count(&self) -> usize {
        self.cache.len()
    }

    /// Appends a new page or reuses one from the freelist.
    pub fn allocate_page(&mut self) -> Result<u32> {
        if !self.writable {
            return Err(Error::Unsupported(
                "allocating pages in a read-only database",
            ));
        }
        if self.header.freelist_pages > 0
            && let Some(page) = self.allocate_from_freelist()?
        {
            // Reused pages may still hold old rows; never expose them.
            self.write_page(page, &vec![0u8; self.header.page_size as usize])?;
            return Ok(page);
        }
        self.db_size_pages = self
            .db_size_pages
            .checked_add(1)
            .ok_or(Error::InvalidDatabase("database is full"))?;
        let page_number = self.db_size_pages;
        if page_number == 1 {
            return Err(Error::InvalidDatabase("cannot allocate page 1"));
        }
        self.write_page(page_number, &vec![0u8; self.header.page_size as usize])?;
        Ok(page_number)
    }

    fn allocate_from_freelist(&mut self) -> Result<Option<u32>> {
        let trunk_number = self.header.freelist_trunk;
        if trunk_number == 0 || trunk_number > self.db_size_pages {
            // Inconsistent freelist metadata: ignore it rather than leak.
            self.header.freelist_trunk = 0;
            self.header.freelist_pages = 0;
            return Ok(None);
        }
        let mut trunk = self.read_page(trunk_number)?;
        let next_trunk = be_u32(&trunk, 0);
        let count = be_u32(&trunk, 4) as usize;
        let max_entries = self.header.usable_size() as usize / 4 - 2;
        if count > max_entries {
            return Err(Error::InvalidDatabase("freelist count out of range"));
        }

        if count > 0 {
            let leaf = be_u32(&trunk, 8 + (count - 1) * 4);
            trunk[4..8].copy_from_slice(&(count as u32 - 1).to_be_bytes());
            self.write_page(trunk_number, &trunk)?;
            self.header.freelist_pages -= 1;
            Ok(Some(leaf))
        } else {
            self.header.freelist_trunk = next_trunk;
            self.header.freelist_pages -= 1;
            Ok(Some(trunk_number))
        }
    }

    /// Adds a page to the freelist so a later allocation can reuse it.
    pub fn free_page(&mut self, page_number: u32) -> Result<()> {
        if !self.writable {
            return Err(Error::Unsupported("freeing pages in a read-only database"));
        }
        if page_number == 0 || page_number > self.db_size_pages {
            return Err(Error::InvalidDatabase("cannot free an out-of-range page"));
        }
        if page_number == 1 || page_number == self.header.freelist_trunk {
            return Err(Error::InvalidDatabase(
                "cannot free the database header or the freelist trunk",
            ));
        }
        let max_entries = self.header.usable_size() as usize / 4 - 2;

        if self.header.freelist_trunk != 0 {
            let trunk_number = self.header.freelist_trunk;
            let mut trunk = self.read_page(trunk_number)?;
            let count = be_u32(&trunk, 4) as usize;
            if count < max_entries {
                let offset = 8 + count * 4;
                trunk[offset..offset + 4].copy_from_slice(&page_number.to_be_bytes());
                trunk[4..8].copy_from_slice(&(count as u32 + 1).to_be_bytes());
                self.write_page(trunk_number, &trunk)?;
                self.header.freelist_pages += 1;
                return Ok(());
            }
        }

        // The page becomes a new trunk (or the only freelist page).
        let mut page = vec![0u8; self.header.page_size as usize];
        page[0..4].copy_from_slice(&self.header.freelist_trunk.to_be_bytes());
        page[4..8].copy_from_slice(&0u32.to_be_bytes());
        self.write_page(page_number, &page)?;
        self.header.freelist_trunk = page_number;
        self.header.freelist_pages += 1;
        Ok(())
    }

    /// Increments the schema cookie, signalling a schema change.
    pub fn bump_schema_cookie(&mut self) {
        self.header.schema_cookie = self.header.schema_cookie.wrapping_add(1);
        self.invalidate_schema_cache();
    }

    /// Drops every cached schema entry and parsed table definition.
    ///
    /// Called from every path that can change the schema: the cookie
    /// setters, rollback/discard, savepoint rollback, VACUUM and checkpoint.
    fn invalidate_schema_cache(&mut self) {
        self.schema_cache = None;
        self.table_def_cache.clear();
    }

    /// The change counter and schema cookie currently stored in the file.
    fn file_stamp(&mut self) -> Option<(u32, u32)> {
        let mut buf = [0u8; 100];
        if self.file.seek(SeekFrom::Start(0)).is_err() || self.file.read_exact(&mut buf).is_err() {
            return None;
        }
        if &buf[0..16] != MAGIC {
            return None;
        }
        Some((be_u32(&buf, 24), be_u32(&buf, 40)))
    }

    /// Re-checks the database header on a read-only connection.
    ///
    /// A read-only connection keeps its page and schema caches across
    /// statements, but another process may have committed changes since
    /// they were filled. At each statement boundary the 100-byte header is
    /// re-read; when its change counter or schema cookie moved, every cache
    /// built from the old snapshot is dropped instead of being served
    /// silently.
    ///
    /// In WAL mode the log is snapshotted when it is read, so this is a
    /// point-in-time view: frames appended by a concurrent writer are not
    /// visible here (reopen to see them). The header check then only
    /// notices a checkpoint that rewrote the main file; dropping the caches
    /// is still safe because they are refilled from the WAL snapshot.
    pub fn revalidate_external_changes(&mut self) -> Result<()> {
        if self.writable {
            return Ok(());
        }
        let Some(stamp) = self.file_stamp() else {
            return Ok(());
        };
        if self.cache_stamp == Some(stamp) {
            return Ok(());
        }
        self.cache_stamp = Some(stamp);
        self.invalidate_schema_cache();
        self.cache.clear();
        self.reset_cache_ring();
        if self.wal.is_none() {
            // No WAL: the header in the file is authoritative, so refresh
            // the in-memory copy (database size, freelist, encoding, ...).
            let mut header = read_header(&mut self.file)?;
            clamp_database_size(&mut header, &self.file)?;
            self.header = header;
            self.db_size_pages = self.header.database_size_pages;
            self.original_pages = self.db_size_pages;
        }
        Ok(())
    }

    /// The `sqlite_schema` rows, reusing the cached copy while the schema
    /// cookie is unchanged.
    pub fn schema_entries(&mut self) -> Result<Rc<Vec<SchemaEntry>>> {
        self.revalidate_external_changes()?;
        let cookie = self.header.schema_cookie;
        if let Some((cached, entries)) = &self.schema_cache
            && *cached == cookie
        {
            return Ok(Rc::clone(entries));
        }
        let entries = Rc::new(schema::load_uncached(self)?);
        self.schema_cache = Some((cookie, Rc::clone(&entries)));
        self.table_def_cache.clear();
        Ok(entries)
    }

    /// Parses and caches one table's `CREATE TABLE` definition.
    pub fn table_def(&mut self, name: &str) -> Result<Option<Rc<TableDef>>> {
        self.revalidate_external_changes()?;
        let key = name.to_ascii_lowercase();
        // The definition cache is only valid while the schema cache is.
        let cookie = self.header.schema_cookie;
        let schema_valid = matches!(&self.schema_cache, Some((cached, _)) if *cached == cookie);
        if schema_valid && let Some(def) = self.table_def_cache.get(&key) {
            return Ok(Some(Rc::clone(def)));
        }
        let entries = self.schema_entries()?;
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        else {
            return Ok(None);
        };
        let Some(sql) = entry.sql.as_deref() else {
            return Ok(None);
        };
        let def = Rc::new(crate::sql::parser::parse_table_def(sql)?);
        self.table_def_cache.insert(key, Rc::clone(&def));
        Ok(Some(def))
    }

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

    /// The database file path.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The databases attached to this connection, in attach order.
    #[must_use]
    pub fn attached_databases(&self) -> &[AttachedDatabase] {
        &self.attached
    }

    /// The position of an attached database in attach order.
    #[must_use]
    pub fn attached_index(&self, name: &str) -> Option<usize> {
        self.attached
            .iter()
            .position(|database| database.name.eq_ignore_ascii_case(name))
    }

    /// The attached database at `index`.
    #[must_use]
    pub fn attached_mut(&mut self, index: usize) -> Option<&mut Pager> {
        self.attached
            .get_mut(index)
            .map(AttachedDatabase::pager_mut)
    }

    /// The attached database at `index`.
    #[must_use]
    pub fn attached_ref(&self, index: usize) -> Option<&Pager> {
        self.attached.get(index).map(AttachedDatabase::pager)
    }

    /// Attaches the database file at `path` under `name`, read-only.
    ///
    /// The name is checked the way SQLite checks it: `main` and `temp` are
    /// reserved, names are case-insensitive, and at most [`MAX_ATTACHED`]
    /// databases may be attached.
    pub fn attach(&mut self, name: &str, path: impl AsRef<Path>) -> Result<()> {
        let pager = Pager::open(path)?;
        self.attach_pager(name, pager)
    }

    /// Attaches an already opened pager under `name`.
    pub fn attach_pager(&mut self, name: &str, pager: Pager) -> Result<()> {
        if name.eq_ignore_ascii_case("main")
            || name.eq_ignore_ascii_case("temp")
            || self.attached_index(name).is_some()
        {
            return Err(Error::Message(format!("database {name} is already in use")));
        }
        if self.attached.len() >= MAX_ATTACHED {
            return Err(Error::Message(
                "too many attached databases - max 10".to_owned(),
            ));
        }
        self.attached.push(AttachedDatabase {
            name: name.to_owned(),
            pager,
        });
        Ok(())
    }

    /// Detaches the named database.
    ///
    /// Refused while the attached database has uncommitted changes, matching
    /// SQLite's `database <name> is locked`.
    pub fn detach(&mut self, name: &str) -> Result<()> {
        if name.eq_ignore_ascii_case("main") {
            return Err(Error::Message("cannot detach database main".to_owned()));
        }
        let Some(index) = self.attached_index(name) else {
            return Err(Error::Message(format!("no such database: {name}")));
        };
        if self.attached[index].pager.in_transaction() {
            return Err(Error::Message(format!("database {name} is locked")));
        }
        self.attached.remove(index);
        Ok(())
    }

    /// The rows of `PRAGMA database_list`: `(seq, name, file)`.
    ///
    /// The temp database occupies sequence 1, so attached databases start at
    /// 2 even when no temp database has been materialised.
    #[must_use]
    pub fn database_list(&self) -> Vec<(i64, String, String)> {
        let absolute = |path: Option<&Path>| -> String {
            path.map_or_else(String::new, |path| {
                std::path::absolute(path).map_or_else(
                    |_| path.display().to_string(),
                    |path| path.display().to_string(),
                )
            })
        };
        let mut rows = vec![(0, "main".to_owned(), absolute(self.path.as_deref()))];
        for (index, database) in self.attached.iter().enumerate() {
            rows.push((
                (index + 2) as i64,
                database.name.clone(),
                absolute(database.pager.path()),
            ));
        }
        rows
    }

    /// Sets `PRAGMA user_version`.
    pub fn set_user_version(&mut self, value: u32) -> Result<()> {
        self.ensure_writable()?;
        self.header.user_version = value;
        self.write_header_u32(60, value)
    }

    /// Sets `PRAGMA application_id`.
    pub fn set_application_id(&mut self, value: u32) -> Result<()> {
        self.ensure_writable()?;
        self.header.application_id = value;
        self.write_header_u32(68, value)
    }

    /// Sets `PRAGMA schema_version`.
    pub fn set_schema_version(&mut self, value: u32) -> Result<()> {
        self.ensure_writable()?;
        self.header.schema_cookie = value;
        self.invalidate_schema_cache();
        self.write_header_u32(40, value)
    }

    /// Sets the text encoding stored in the header.
    pub fn set_text_encoding(&mut self, encoding: TextEncoding) -> Result<()> {
        self.ensure_writable()?;
        self.header.text_encoding = encoding;
        let code = match encoding {
            TextEncoding::Utf8 => 1,
            TextEncoding::Utf16Le => 2,
            TextEncoding::Utf16Be => 3,
        };
        self.write_header_u32(56, code)
    }

    /// Sets the suggested page cache size stored in the header.
    pub fn set_default_cache_size(&mut self, value: u32) -> Result<()> {
        self.ensure_writable()?;
        self.header.default_cache_size = value;
        self.write_header_u32(48, value)
    }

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
    ///
    /// Pointer-map pages are not maintained by this engine, so operations
    /// that move pages must refuse such databases.
    #[must_use]
    pub fn is_auto_vacuum(&self) -> bool {
        self.header.largest_root_btree != 0 || self.header.incremental_vacuum != 0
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
            self.checkpoint()?;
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
        Ok(())
    }

    /// Fails when the pager cannot write.
    fn ensure_writable(&self) -> Result<()> {
        if self.writable {
            Ok(())
        } else {
            Err(Error::Message(
                "attempt to write a readonly database".to_owned(),
            ))
        }
    }

    /// Sets the schema format number. Format 4 enables descending indexes
    /// and other modern schema features.
    pub fn set_schema_format(&mut self, value: u32) -> Result<()> {
        self.header.schema_format = value;
        self.write_header_u32(44, value)
    }

    /// Stages a big-endian u32 in the database header on page 1.
    fn write_header_u32(&mut self, offset: usize, value: u32) -> Result<()> {
        if !self.writable {
            return Err(Error::Message(
                "attempt to write a readonly database".to_owned(),
            ));
        }
        let mut page = self.read_page(1)?;
        page[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        self.write_page(1, &page)
    }

    /// Whether an explicit transaction is open.
    #[must_use]
    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    /// Whether the pager can write.
    #[must_use]
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Whether recursive trigger firing is enabled.
    #[must_use]
    pub fn recursive_triggers(&self) -> bool {
        self.recursive_triggers
    }

    /// Sets `PRAGMA recursive_triggers`.
    pub fn set_recursive_triggers(&mut self, enabled: bool) {
        self.recursive_triggers = enabled;
    }

    /// Whether foreign key constraints are enforced.
    #[must_use]
    pub fn foreign_keys(&self) -> bool {
        self.foreign_keys
    }

    /// Sets `PRAGMA foreign_keys`.
    pub fn set_foreign_keys(&mut self, enabled: bool) {
        self.foreign_keys = enabled;
    }

    /// Whether every foreign key check waits for COMMIT.
    #[must_use]
    pub fn defer_foreign_keys(&self) -> bool {
        self.defer_foreign_keys
    }

    /// Sets `PRAGMA defer_foreign_keys`.
    pub fn set_defer_foreign_keys(&mut self, enabled: bool) {
        self.defer_foreign_keys = enabled;
    }

    /// Whether an explicit `BEGIN` opened the current transaction.
    #[must_use]
    pub fn explicit_transaction(&self) -> bool {
        self.explicit_transaction
    }

    /// Number of open savepoints.
    #[must_use]
    pub fn savepoint_count(&self) -> usize {
        self.savepoints.len()
    }

    /// Marks the current transaction as explicitly started by `BEGIN`.
    pub fn mark_explicit_transaction(&mut self) {
        self.explicit_transaction = true;
    }

    /// Records a foreign key check to verify later.
    pub fn push_pending_foreign_key(&mut self, check: PendingForeignKeyCheck) {
        self.pending_foreign_keys.push(check);
    }

    /// Takes the foreign key checks recorded so far.
    pub fn take_pending_foreign_keys(&mut self) -> Vec<PendingForeignKeyCheck> {
        std::mem::take(&mut self.pending_foreign_keys)
    }

    /// Puts back checks that still wait for COMMIT.
    pub fn restore_pending_foreign_keys(&mut self, checks: Vec<PendingForeignKeyCheck>) {
        self.pending_foreign_keys = checks;
    }

    /// Forgets every pending foreign key check.
    pub fn clear_pending_foreign_keys(&mut self) {
        self.pending_foreign_keys.clear();
    }

    /// Enters a foreign key action program, refusing runaway recursion.
    pub fn enter_foreign_key(&mut self) -> Result<()> {
        if self.foreign_key_depth >= 100 {
            return Err(Error::Constraint(
                "too many levels of foreign key triggers".to_owned(),
            ));
        }
        self.foreign_key_depth += 1;
        Ok(())
    }

    /// Leaves a foreign key action program.
    pub fn leave_foreign_key(&mut self) {
        self.foreign_key_depth = self.foreign_key_depth.saturating_sub(1);
    }

    /// `PRAGMA synchronous` for this connection.
    #[must_use]
    pub fn synchronous(&self) -> u8 {
        self.synchronous
    }

    /// Sets `PRAGMA synchronous`.
    pub fn set_synchronous(&mut self, value: u8) {
        self.synchronous = value;
    }

    /// `PRAGMA cache_size` override for this connection.
    #[must_use]
    pub fn cache_size(&self) -> Option<i64> {
        self.cache_size
    }

    /// Sets `PRAGMA cache_size`.
    pub fn set_cache_size(&mut self, value: i64) {
        self.cache_size = Some(value);
        self.evict_to_limit();
    }

    /// `PRAGMA journal_mode` override for this connection.
    #[must_use]
    pub fn journal_mode(&self) -> Option<&str> {
        self.journal_mode.as_deref()
    }

    /// Sets `PRAGMA journal_mode`.
    pub fn set_journal_mode(&mut self, mode: String) {
        self.journal_mode = Some(mode);
    }

    /// Number of trigger programs currently executing.
    #[must_use]
    pub fn trigger_depth(&self) -> usize {
        self.trigger_stack.len()
    }

    /// Whether a trigger is already on the execution stack.
    #[must_use]
    pub fn trigger_active(&self, name: &str) -> bool {
        self.trigger_stack
            .iter()
            .any(|active| active.eq_ignore_ascii_case(name))
    }

    /// Marks a trigger program as executing.
    pub fn push_trigger(&mut self, name: String) {
        self.trigger_stack.push(name);
    }

    /// Marks the innermost trigger program as finished.
    pub fn pop_trigger(&mut self) {
        self.trigger_stack.pop();
    }

    /// Whether a view is already being expanded.
    #[must_use]
    pub fn view_active(&self, name: &str) -> bool {
        self.view_stack
            .iter()
            .any(|active| active.eq_ignore_ascii_case(name))
    }

    /// Marks a view as being expanded.
    pub fn push_view(&mut self, name: String) {
        self.view_stack.push(name);
    }

    /// Marks the innermost view as finished.
    pub fn pop_view(&mut self) {
        self.view_stack.pop();
    }

    /// Opens an explicit transaction.
    pub fn begin(&mut self) -> Result<()> {
        if self.in_transaction {
            return Err(Error::Unsupported("nested transactions"));
        }
        self.in_transaction = true;
        Ok(())
    }

    /// Commits an explicit transaction.
    pub fn commit_transaction(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Err(Error::Unsupported("no transaction is active"));
        }
        self.commit()?;
        self.in_transaction = false;
        self.reset_foreign_key_state();
        Ok(())
    }

    /// Discards all changes of the current transaction.
    pub fn rollback(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Err(Error::Unsupported("no transaction is active"));
        }
        self.discard();
        self.in_transaction = false;
        self.reset_foreign_key_state();
        Ok(())
    }

    /// Resets the per-transaction foreign key state after a commit or
    /// rollback.
    fn reset_foreign_key_state(&mut self) {
        self.defer_foreign_keys = false;
        self.explicit_transaction = false;
        self.pending_foreign_keys.clear();
    }

    /// Opens a savepoint, snapshotting the uncommitted state.
    ///
    /// A savepoint outside an explicit transaction starts one.
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        let started_transaction = !self.in_transaction;
        if started_transaction {
            self.begin()?;
        }
        self.savepoints.push(Savepoint {
            name: name.to_owned(),
            started_transaction,
            cache: self.cache.clone(),
            dirty: self.dirty.clone(),
            db_size_pages: self.db_size_pages,
            header: self.header.clone(),
            pending_foreign_keys: self.pending_foreign_keys.clone(),
        });
        Ok(())
    }

    /// Releases a savepoint and every savepoint nested inside it.
    ///
    /// Releasing the savepoint that started the transaction commits it.
    pub fn release(&mut self, name: &str) -> Result<()> {
        let position = self.find_savepoint(name)?;
        let started_transaction = self.savepoints[position].started_transaction;
        self.savepoints.truncate(position);
        if self.savepoints.is_empty() && started_transaction {
            self.commit()?;
            self.in_transaction = false;
            self.reset_foreign_key_state();
        }
        Ok(())
    }

    /// Rolls back to a savepoint, keeping it usable.
    pub fn rollback_to(&mut self, name: &str) -> Result<()> {
        let position = self.find_savepoint(name)?;
        let (cache, dirty, db_size_pages, header, pending_foreign_keys) = {
            let snapshot = &self.savepoints[position];
            (
                snapshot.cache.clone(),
                snapshot.dirty.clone(),
                snapshot.db_size_pages,
                snapshot.header.clone(),
                snapshot.pending_foreign_keys.clone(),
            )
        };
        self.cache = cache;
        self.reset_cache_ring();
        self.dirty = dirty;
        self.db_size_pages = db_size_pages;
        self.header = header;
        self.pending_foreign_keys = pending_foreign_keys;
        self.invalidate_schema_cache();
        self.savepoints.truncate(position + 1);
        Ok(())
    }

    fn find_savepoint(&self, name: &str) -> Result<usize> {
        self.savepoints
            .iter()
            .rposition(|savepoint| savepoint.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| Error::Constraint(format!("no such savepoint: {name}")))
    }

    /// Throws away staged pages and any journal that has not reached the
    /// database file.
    fn discard(&mut self) {
        self.cache.clear();
        self.reset_cache_ring();
        self.dirty.clear();
        self.savepoints.clear();
        self.pending_foreign_keys.clear();
        if !self.started_writing && self.delete_journal().is_err() {
            // A journal we cannot delete would roll back a later commit on
            // reopen; refuse further use.
            self.poisoned = true;
        }
        // In WAL mode the main database may be stale; the last commit in
        // the log is the committed state to return to.
        let committed = self.wal.as_ref().and_then(|wal| {
            if wal.mx_frame() == 0 {
                return None;
            }
            let header = wal.page(1).and_then(|page| Header::parse(page).ok())?;
            Some((header, wal.db_size()))
        });
        if let Some((header, db_size)) = committed {
            self.header = header;
            self.db_size_pages = db_size;
            self.original_pages = db_size;
        } else if let Ok(header) = read_header(&mut self.file) {
            // Reload the header: in-memory values may include discarded changes.
            self.header = header;
            self.db_size_pages = self.header.database_size_pages;
            self.original_pages = self.db_size_pages;
        }
        self.invalidate_schema_cache();
    }

    /// Commits all staged pages, updating the database header.
    pub fn commit(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Unsupported(
                "pager needs crash recovery; reopen the database",
            ));
        }
        if !self.writable {
            return Err(Error::Unsupported("committing a read-only database"));
        }
        if self.wal.is_some() {
            return self.commit_wal();
        }
        if self.dirty.is_empty() && self.journal.is_none() {
            self.savepoints.clear();
            return Ok(());
        }

        self.update_header_page()?;

        if let Some(journal) = &mut self.journal {
            journal.file.seek(SeekFrom::Start(8))?;
            journal.file.write_all(&journal.count.to_be_bytes())?;
            journal.file.sync_all()?;
        }
        // The journal's directory entry must be durable before the database
        // is touched, or a crash can leave a half-written file with no
        // journal to recover from.
        if let Some(path) = &self.path {
            sync_parent_directory(path);
        }

        let order: Vec<u32> = self.dirty.iter().copied().collect();
        self.started_writing = true;
        if let Err(err) = self.write_dirty_pages(&order) {
            // The database may be half written: keep the journal and refuse
            // further use until the file is reopened (recovery happens then).
            self.poisoned = true;
            return Err(err);
        }

        // A transaction may have shrunk the database (e.g. ROLLBACK TO).
        if self.db_size_pages < self.original_pages {
            let size = u64::from(self.db_size_pages) * u64::from(self.header.page_size);
            if let Err(err) = self.file.set_len(size).and_then(|()| self.file.sync_all()) {
                self.poisoned = true;
                return Err(err.into());
            }
        }

        if let Err(err) = self.delete_journal() {
            // A journal that outlives a committed write would roll the
            // commit back on the next open.
            self.poisoned = true;
            return Err(err);
        }
        if let Some(path) = &self.path {
            sync_parent_directory(path);
        }
        self.dirty.clear();
        self.savepoints.clear();
        self.started_writing = false;
        self.original_pages = self.db_size_pages;
        Ok(())
    }

    fn write_dirty_pages(&mut self, order: &[u32]) -> Result<()> {
        for &page_number in order {
            let data = self
                .cache
                .get(&page_number)
                .cloned()
                .ok_or(Error::InvalidDatabase("dirty page missing from cache"))?;
            let data = data.as_slice();
            let offset = u64::from(page_number - 1) * u64::from(self.header.page_size);
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.write_all(data)?;
        }
        self.file.sync_all()?;
        Ok(())
    }

    /// Commits staged pages by appending them to the write-ahead log.
    fn commit_wal(&mut self) -> Result<()> {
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
        if self
            .wal
            .as_ref()
            .is_some_and(|wal| wal.mx_frame() >= AUTO_CHECKPOINT_FRAMES)
        {
            let _ = self.checkpoint();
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
        if !self.writable {
            return Err(Error::Unsupported("checkpointing a read-only database"));
        }
        if self.in_transaction || !self.savepoints.is_empty() {
            return Err(Error::Unsupported("checkpointing with an open transaction"));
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
        if std::fs::metadata(wal::shm_path(&path)).is_ok() {
            return Err(Error::Unsupported(
                "checkpointing a WAL database with a shared-memory index",
            ));
        }
        if !self.dirty.is_empty() {
            return Err(Error::Unsupported("checkpointing with uncommitted changes"));
        }

        if wal.mx_frame() > 0 {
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
        }
        Ok(())
    }

    /// Records the original content of a page in the rollback journal.
    fn journal_page(&mut self, page_number: u32) -> Result<()> {
        // In WAL mode the uncommitted frames of the log are the rollback
        // record; the main database is never written outside a checkpoint.
        if self.wal.is_some() {
            return Ok(());
        }
        // Pages past the original end of file are recreated by truncation
        // during recovery, so they do not need a journal record.
        if page_number > self.original_pages {
            return Ok(());
        }
        if self
            .journal
            .as_ref()
            .is_some_and(|journal| journal.pages.contains(&page_number))
        {
            return Ok(());
        }

        let offset = u64::from(page_number - 1) * u64::from(self.header.page_size);
        let file_len = self.file.metadata()?.len();
        if offset + u64::from(self.header.page_size) > file_len {
            return Ok(());
        }
        self.file.seek(SeekFrom::Start(offset))?;
        let mut original = vec![0u8; self.header.page_size as usize];
        self.file.read_exact(&mut original)?;

        let journal = self.ensure_journal()?;
        if !journal.pages.insert(page_number) {
            return Ok(());
        }
        journal.file.seek(SeekFrom::End(0))?;
        journal.file.write_all(&page_number.to_be_bytes())?;
        journal.file.write_all(&original)?;
        journal
            .file
            .write_all(&checksum(journal.nonce, &original).to_be_bytes())?;
        journal.count += 1;
        Ok(())
    }

    fn ensure_journal(&mut self) -> Result<&mut Journal> {
        if self.journal.is_none() {
            let path = journal_path(
                self.path
                    .as_ref()
                    .ok_or(Error::Unsupported("journal for an unnamed database"))?,
            );
            let mut file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&path)?;

            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    elapsed.subsec_nanos() ^ (elapsed.as_secs() as u32)
                });

            let mut header = Vec::with_capacity(JOURNAL_SECTOR_SIZE as usize);
            header.extend_from_slice(&JOURNAL_MAGIC);
            header.extend_from_slice(&u32::MAX.to_be_bytes()); // nRec unknown
            header.extend_from_slice(&nonce.to_be_bytes());
            header.extend_from_slice(&self.original_pages.to_be_bytes());
            header.extend_from_slice(&JOURNAL_SECTOR_SIZE.to_be_bytes());
            header.extend_from_slice(&self.header.page_size.to_be_bytes());
            header.resize(JOURNAL_SECTOR_SIZE as usize, 0);
            file.write_all(&header)?;

            self.journal = Some(Journal {
                file,
                path,
                nonce,
                count: 0,
                pages: HashSet::new(),
            });
        }
        self.journal
            .as_mut()
            .ok_or(Error::Unsupported("journal unavailable"))
    }

    fn delete_journal(&mut self) -> Result<()> {
        if let Some(journal) = self.journal.take() {
            drop(journal.file);
            std::fs::remove_file(&journal.path)?;
        }
        Ok(())
    }

    /// Patches the header page with the current header state.
    fn update_header_page(&mut self) -> Result<()> {
        let mut page = self.read_page(1)?;
        if page.len() < 100 {
            return Err(Error::InvalidDatabase("page 1 is too small"));
        }
        let change_counter = self.header.change_counter.wrapping_add(1);
        self.header.change_counter = change_counter;
        self.header.database_size_pages = self.db_size_pages;
        self.header.version_valid_for = change_counter;
        page[24..28].copy_from_slice(&change_counter.to_be_bytes());
        page[28..32].copy_from_slice(&self.db_size_pages.to_be_bytes());
        page[32..36].copy_from_slice(&self.header.freelist_trunk.to_be_bytes());
        page[36..40].copy_from_slice(&self.header.freelist_pages.to_be_bytes());
        page[40..44].copy_from_slice(&self.header.schema_cookie.to_be_bytes());
        page[92..96].copy_from_slice(&change_counter.to_be_bytes());
        self.write_page(1, &page)
    }
}

impl Drop for Pager {
    fn drop(&mut self) {
        if self.writable && !self.started_writing {
            // Discard uncommitted work. If a commit was interrupted, keep
            // the journal so the next open rolls the database back.
            let _ = self.delete_journal();
        }
        let _ = self.file.unlock();
    }
}

/// Writes a fresh database into an empty file: header plus an empty schema
/// b-tree on page 1. The caller must hold the file lock.
fn initialize_database(file: &mut File, page_size: u32, reserved_space: u8) -> Result<()> {
    let page_size = usize::try_from(page_size)
        .map_err(|_| Error::InvalidDatabase("page size does not fit in memory"))?;
    let usable =
        page_size
            .checked_sub(usize::from(reserved_space))
            .ok_or(Error::InvalidDatabase(
                "reserved space exceeds the page size",
            ))?;

    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;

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
    page[40..44].copy_from_slice(&1u32.to_be_bytes()); // schema cookie
    page[44..48].copy_from_slice(&4u32.to_be_bytes()); // schema format
    page[56..60].copy_from_slice(&1u32.to_be_bytes()); // UTF-8
    page[92..96].copy_from_slice(&1u32.to_be_bytes()); // version valid for
    page[96..100].copy_from_slice(&3_055_000u32.to_be_bytes()); // sqlite version

    // Page 1 is an empty table leaf after the 100-byte database header.
    page[100] = 0x0d;
    let encoded_start = if usable == 65536 { 0 } else { usable as u16 };
    page[105..107].copy_from_slice(&encoded_start.to_be_bytes());

    file.write_all(&page)?;
    file.sync_all()?;
    Ok(())
}

/// Trusts the header's page count only when it is self-consistent and fits
/// the file, like SQLite.
fn clamp_database_size(header: &mut Header, file: &File) -> Result<()> {
    let file_pages = file.metadata()?.len() / u64::from(header.page_size);
    if header.version_valid_for != header.change_counter
        || header.database_size_pages == 0
        || u64::from(header.database_size_pages) > file_pages
    {
        header.database_size_pages = u32::try_from(file_pages.max(1)).unwrap_or(u32::MAX);
    }
    Ok(())
}

fn read_header(file: &mut File) -> Result<Header> {
    let mut header_bytes = [0u8; 100];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header_bytes)?;
    Header::parse(&header_bytes)
}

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

/// Rolls back a journal left behind by a crashed writer, on open.
fn recover_hot_journal(file: &mut File, path: &Path) -> Result<()> {
    let journal_path = journal_path(path);
    let Ok(metadata) = std::fs::metadata(&journal_path) else {
        return Ok(());
    };
    if metadata.len() <= u64::from(JOURNAL_SECTOR_SIZE) {
        let _ = std::fs::remove_file(&journal_path);
        return Ok(());
    }

    let mut journal = File::open(&journal_path)?;
    let mut header = [0u8; JOURNAL_HEADER_SIZE];
    if journal.read_exact(&mut header).is_err() || header[0..8] != JOURNAL_MAGIC {
        let _ = std::fs::remove_file(&journal_path);
        return Ok(());
    }

    let n_rec = be_u32(&header, 8);
    let nonce = be_u32(&header, 12);
    let original_pages = be_u32(&header, 16);
    let sector_size = be_u32(&header, 20) as usize;
    let page_size = be_u32(&header, 24) as usize;
    if n_rec == 0 {
        let _ = std::fs::remove_file(&journal_path);
        return Ok(());
    }
    if !page_size.is_power_of_two()
        || !(512..=65536).contains(&page_size)
        || !sector_size.is_power_of_two()
        || sector_size < JOURNAL_HEADER_SIZE
        || original_pages == 0
    {
        // Not a usable journal: leave the database alone and drop it.
        let _ = std::fs::remove_file(&journal_path);
        return Ok(());
    }
    // A journal only applies to a database with the same page size.
    if let Ok(database_header) = read_header(file)
        && database_header.page_size as usize != page_size
    {
        let _ = std::fs::remove_file(&journal_path);
        return Ok(());
    }
    // Never trust the journal to grow the database.
    let file_pages = file.metadata()?.len() / page_size as u64;
    let original_pages = original_pages.min(u32::try_from(file_pages).unwrap_or(u32::MAX));

    journal.seek(SeekFrom::Start(sector_size as u64))?;
    let mut restored: u32 = 0;
    while n_rec == u32::MAX || restored < n_rec {
        let mut page_number_bytes = [0u8; 4];
        if journal.read_exact(&mut page_number_bytes).is_err() {
            break;
        }
        let page_number = u32::from_be_bytes(page_number_bytes);
        let mut page = vec![0u8; page_size];
        if journal.read_exact(&mut page).is_err() {
            break;
        }
        let mut checksum_bytes = [0u8; 4];
        if journal.read_exact(&mut checksum_bytes).is_err() {
            break;
        }
        if page_number == 0
            || page_number > original_pages
            || u32::from_be_bytes(checksum_bytes) != checksum(nonce, &page)
        {
            break;
        }
        file.seek(SeekFrom::Start(
            u64::from(page_number - 1) * page_size as u64,
        ))?;
        file.write_all(&page)?;
        restored += 1;
    }

    file.set_len(u64::from(original_pages) * page_size as u64)?;
    file.sync_all()?;
    std::fs::remove_file(&journal_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_header(page_size: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 100];
        buf[0..16].copy_from_slice(MAGIC);
        buf[16..18].copy_from_slice(&page_size.to_be_bytes());
        buf[18] = 1;
        buf[19] = 1;
        buf[21] = 64;
        buf[22] = 32;
        buf[23] = 32;
        buf[44..48].copy_from_slice(&4u32.to_be_bytes());
        buf[56..60].copy_from_slice(&1u32.to_be_bytes());
        buf[96..100].copy_from_slice(&3_055_000u32.to_be_bytes());
        buf
    }

    #[test]
    fn parses_a_minimal_header() {
        let header = Header::parse(&valid_header(4096)).unwrap();
        assert_eq!(header.page_size, 4096);
        assert_eq!(header.usable_size(), 4096);
        assert_eq!(header.text_encoding, TextEncoding::Utf8);
        assert_eq!(header.schema_format, 4);
        assert_eq!(header.sqlite_version, 3_055_000);
    }

    #[test]
    fn page_size_one_means_65536() {
        let header = Header::parse(&valid_header(1)).unwrap();
        assert_eq!(header.page_size, 65536);
    }

    #[test]
    fn rejects_bad_magic() {
        let mut buf = valid_header(4096);
        buf[0] = b'X';
        assert!(matches!(
            Header::parse(&buf),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn rejects_invalid_page_size() {
        assert!(matches!(
            Header::parse(&valid_header(1000)),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn rejects_short_input() {
        assert!(matches!(
            Header::parse(&[0u8; 10]),
            Err(Error::InvalidDatabase(_))
        ));
    }

    fn temp_database(tag: &str) -> (Pager, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rusty-sqlite-{tag}-{}-{nanos}.db",
            std::process::id()
        ));
        let pager = Pager::open_or_create(&path).unwrap();
        (pager, path)
    }

    #[test]
    fn schema_cache_sees_ddl() {
        use crate::exec::executor;

        let (mut pager, path) = temp_database("schema-cache");
        let before = pager.schema_entries().unwrap();
        assert!(!before.iter().any(|entry| entry.name == "t"));

        executor::execute(&mut pager, "CREATE TABLE t(a INTEGER, b TEXT)").unwrap();

        let after = pager.schema_entries().unwrap();
        assert!(
            after
                .iter()
                .any(|entry| entry.kind == "table" && entry.name == "t")
        );
        let def = pager.table_def("T").unwrap().unwrap();
        assert_eq!(def.columns.len(), 2);

        // A second load is served from the same cached allocation.
        let again = pager.schema_entries().unwrap();
        assert!(Rc::ptr_eq(&after, &again));

        drop(pager);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn savepoint_rollback_invalidates_schema_cache() {
        use crate::exec::executor;

        let (mut pager, path) = temp_database("schema-savepoint");
        executor::execute(&mut pager, "CREATE TABLE base(a INTEGER)").unwrap();
        let _ = pager.schema_entries().unwrap();

        executor::execute(&mut pager, "SAVEPOINT s").unwrap();
        executor::execute(&mut pager, "CREATE TABLE extra(a INTEGER)").unwrap();
        assert!(
            pager
                .schema_entries()
                .unwrap()
                .iter()
                .any(|entry| entry.name == "extra")
        );

        executor::execute(&mut pager, "ROLLBACK TO s").unwrap();
        assert!(
            !pager
                .schema_entries()
                .unwrap()
                .iter()
                .any(|entry| entry.name == "extra")
        );
        assert!(pager.table_def("extra").unwrap().is_none());

        drop(pager);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn readonly_connection_revalidates_after_an_external_write() {
        use crate::exec::executor;

        let (mut first, path) = temp_database("revalidate");
        executor::execute(&mut first, "CREATE TABLE old_table(a INTEGER)").unwrap();
        drop(first);

        let mut reader = Pager::open(&path).unwrap();
        let before = reader.schema_entries().unwrap();
        assert!(before.iter().any(|entry| entry.name == "old_table"));
        // Fill the page cache, too.
        let _ = reader.read_page(1).unwrap();
        assert!(reader.cached_page_count() > 0);

        // Another process replaces the database while the read-only
        // connection is open. Writing through a second `Pager` on the same
        // file would block on the shared lock, so copy a fully built file
        // over it instead (the reader keeps the same file handle).
        let other_path = path.with_extension("other.db");
        std::fs::copy(&path, &other_path).unwrap();
        let mut writer = Pager::open_rw(&other_path).unwrap();
        executor::execute(&mut writer, "CREATE TABLE new_table(a INTEGER)").unwrap();
        executor::execute(&mut writer, "DROP TABLE old_table").unwrap();
        drop(writer);
        std::fs::copy(&other_path, &path).unwrap();

        reader.revalidate_external_changes().unwrap();
        // Both the schema caches and the page cache were dropped.
        assert_eq!(reader.cached_page_count(), 0);

        let after = reader.schema_entries().unwrap();
        assert!(after.iter().any(|entry| entry.name == "new_table"));
        assert!(!after.iter().any(|entry| entry.name == "old_table"));
        assert!(!Rc::ptr_eq(&before, &after));
        assert!(reader.table_def("old_table").unwrap().is_none());
        assert!(reader.table_def("new_table").unwrap().is_some());

        drop(reader);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&other_path);
    }

    #[test]
    fn page_cache_stays_bounded_during_a_full_scan() {
        use crate::{exec::executor, storage::record::Value};

        let (mut pager, path) = temp_database("cache-limit");
        executor::execute(&mut pager, "CREATE TABLE t(x TEXT)").unwrap();
        let payload = "x".repeat(1000);
        for _ in 0..200 {
            executor::execute(&mut pager, &format!("INSERT INTO t VALUES ('{payload}')")).unwrap();
        }
        assert!(pager.db_size_pages() > 8);

        pager.set_cache_size(4);
        let result = executor::execute(&mut pager, "SELECT count(*) FROM t").unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(200)]]);
        assert!(pager.cached_page_count() <= 4);

        // A raw page-by-page scan is bounded as well.
        let total_pages = pager.db_size_pages();
        for page in 1..=total_pages {
            pager.read_page(page).unwrap();
        }
        assert!(pager.cached_page_count() <= 4);

        // A negative cache_size is KiB, not pages: 4 KiB of 4 KiB pages.
        pager.set_cache_size(-4);
        for page in 1..=total_pages {
            pager.read_page(page).unwrap();
        }
        assert!(pager.cached_page_count() <= 1);

        drop(pager);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn savepoint_snapshot_shares_pages_and_rolls_back_exactly() {
        let (mut pager, path) = temp_database("savepoint-cow");
        let page_size = pager.header().page_size as usize;
        let page = pager.allocate_page().unwrap();
        let original = vec![7u8; page_size];
        pager.write_page(page, &original).unwrap();
        let shared = Rc::clone(pager.cache.get(&page).unwrap());

        pager.savepoint("s").unwrap();
        // The snapshot shares the page allocation rather than its bytes.
        let snapshot = &pager.savepoints.last().unwrap().cache;
        assert!(Rc::ptr_eq(snapshot.get(&page).unwrap(), &shared));

        let changed = vec![9u8; page_size];
        pager.write_page(page, &changed).unwrap();
        assert_eq!(pager.read_page(page).unwrap(), changed);

        pager.rollback_to("s").unwrap();
        assert_eq!(pager.read_page(page).unwrap(), original);
        pager.release("s").unwrap();

        drop(pager);
        let _ = std::fs::remove_file(path);
    }
}
