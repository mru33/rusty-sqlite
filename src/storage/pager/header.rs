//! The 100-byte database header, page-1 initialisation and the schema
//! cache derived from the schema cookie.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    rc::Rc,
};

use crate::{
    error::{Error, Result},
    sql::ast::TableDef,
    storage::{
        schema::{self, SchemaEntry},
        vfs::LockingMode,
    },
};

use super::{PageData, Pager, cache::PageMap};

/// The largest memory-mapped size a connection may ask for, 64 GiB.
///
/// The reference build caps `PRAGMA mmap_size` at the same value; a larger
/// request is clamped to it.
pub const MAX_MMAP_SIZE: i64 = 0x0010_0000_0000;

/// The page size a new database gets.
pub const DEFAULT_PAGE_SIZE: u32 = 4096;

/// The largest page size a new database may get by default.
///
/// A page size above this one has to be asked for explicitly with
/// `PRAGMA page_size`.
pub const MAX_DEFAULT_PAGE_SIZE: u32 = 8192;

/// The device sector size the engine assumes.
///
/// Writes are aligned to this size and the rollback journal header occupies
/// one sector, like the reference build does with the sector size of the
/// device it runs on.
pub const SECTOR_SIZE: u32 = 4096;

/// The page size a new database gets.
///
/// The reference build picks the default page size, raises it to the
/// sector size of the device and never goes above the largest default page
/// size the build allows. With the sector size of this engine the result is
/// [`DEFAULT_PAGE_SIZE`].
#[must_use]
pub fn default_page_size() -> u32 {
    let mut size = DEFAULT_PAGE_SIZE;
    if size < SECTOR_SIZE {
        size = if SECTOR_SIZE > MAX_DEFAULT_PAGE_SIZE {
            MAX_DEFAULT_PAGE_SIZE
        } else {
            SECTOR_SIZE
        };
    }
    size
}

/// Connection-local settings controlled by `PRAGMA` statements.
///
/// They live next to the header accessors because almost every one of them
/// either reads or rewrites a header field. Settings that SQLite keeps
/// process-global (the heap limits and the temp directory) are stored per
/// connection here: one connection is the common case and a test process
/// only ever uses one at a time.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct PragmaSettings {
    /// `PRAGMA busy_timeout`, milliseconds.
    pub busy_timeout_ms: u64,
    /// `PRAGMA cache_spill`: the dirty-page threshold, or a boolean.
    pub cache_spill: i32,
    /// `PRAGMA journal_size_limit`, or -1 for no limit.
    pub journal_size_limit: i64,
    /// `PRAGMA mmap_size`: requested memory map, a hint only.
    pub mmap_size: i64,
    /// `PRAGMA query_only`: refuse every write on this connection.
    pub query_only: bool,
    /// `PRAGMA secure_delete`: 0 off, 1 on, 2 fast.
    pub secure_delete: u8,
    /// `PRAGMA temp_store`: 0 default, 1 file, 2 memory.
    pub temp_store: u8,
    /// `PRAGMA wal_autocheckpoint`: frames before an automatic checkpoint.
    pub wal_autocheckpoint: u32,
    /// `PRAGMA locking_mode`.
    pub locking_mode: LockingMode,
    /// `PRAGMA max_page_count`: the page limit, or the default maximum.
    pub max_page_count: u32,
    /// `PRAGMA read_uncommitted`.
    pub read_uncommitted: bool,
    /// `PRAGMA reverse_unordered_selects`.
    pub reverse_unordered_selects: bool,
    /// `PRAGMA automatic_index`.
    pub automatic_index: bool,
    /// `PRAGMA count_changes`.
    pub count_changes: bool,
    /// `PRAGMA full_column_names`.
    pub full_column_names: bool,
    /// `PRAGMA short_column_names`.
    pub short_column_names: bool,
    /// `PRAGMA empty_result_callbacks`.
    pub empty_result_callbacks: bool,
    /// `PRAGMA legacy_alter_table`.
    pub legacy_alter_table: bool,
    /// `PRAGMA trusted_schema`.
    pub trusted_schema: bool,
    /// `PRAGMA ignore_check_constraints`.
    pub ignore_check_constraints: bool,
    /// `PRAGMA case_sensitive_like` (setter-only in SQLite).
    pub case_sensitive_like: bool,
    /// `PRAGMA cell_size_check`.
    pub cell_size_check: bool,
    /// `PRAGMA fullfsync`.
    pub fullfsync: bool,
    /// `PRAGMA checkpoint_fullfsync`.
    pub checkpoint_fullfsync: bool,
    /// `PRAGMA analysis_limit`.
    pub analysis_limit: u32,
    /// `PRAGMA writable_schema`, reset when the transaction ends.
    pub writable_schema: bool,
    /// `PRAGMA temp_store_directory`.
    pub temp_store_directory: Option<String>,
    /// `PRAGMA hard_heap_limit`.
    pub hard_heap_limit: i64,
    /// `PRAGMA soft_heap_limit`.
    pub soft_heap_limit: i64,
    /// `PRAGMA threads`.
    pub threads: i64,
    /// Counter reported by `PRAGMA data_version`.
    pub data_version: u32,
    /// Change counter the data version was last computed against.
    pub data_version_seen: Option<u32>,
}

impl Default for PragmaSettings {
    fn default() -> Self {
        Self {
            busy_timeout_ms: 0,
            cache_spill: 483,
            journal_size_limit: -1,
            mmap_size: 0,
            query_only: false,
            secure_delete: 0,
            temp_store: 0,
            wal_autocheckpoint: 1000,
            locking_mode: LockingMode::Normal,
            max_page_count: 0xffff_fffe,
            read_uncommitted: false,
            reverse_unordered_selects: false,
            automatic_index: true,
            count_changes: false,
            full_column_names: false,
            short_column_names: true,
            empty_result_callbacks: false,
            legacy_alter_table: false,
            trusted_schema: false,
            ignore_check_constraints: false,
            case_sensitive_like: false,
            cell_size_check: false,
            fullfsync: false,
            checkpoint_fullfsync: false,
            analysis_limit: 0,
            writable_schema: false,
            temp_store_directory: None,
            hard_heap_limit: 0,
            soft_heap_limit: 0,
            threads: 0,
            data_version: 1,
            data_version_seen: None,
        }
    }
}

/// Magic string at the start of every SQLite 3 database file.
pub const MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Text encoding of the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextEncoding {
    /// UTF-8.
    #[default]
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

pub(super) fn be_u32(bytes: &[u8], offset: usize) -> u32 {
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

        // SQLite rejects a database whose payload fractions are not 64/32/32.
        if buf[21] != 64 || buf[22] != 32 || buf[23] != 32 {
            return Err(Error::InvalidDatabase("invalid payload fractions"));
        }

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

/// Writes a fresh database into an empty file: header plus an empty schema
/// b-tree on page 1. The caller must hold the file lock.
pub(super) fn initialize_database(
    file: &mut File,
    page_size: u32,
    reserved_space: u8,
) -> Result<()> {
    let page_size = usize::try_from(page_size)
        .map_err(|_| Error::InvalidDatabase("page size does not fit in memory"))?;
    if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
        return Err(Error::InvalidDatabase("page size is not a power of two"));
    }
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
    page[40..44].copy_from_slice(&0u32.to_be_bytes()); // schema cookie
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

/// Resolves the header's page count against the file size, like SQLite's
/// `lockBtree`.
///
/// The in-header size is only trusted when it is self-consistent (the
/// version-valid-for number equals the change counter) and non-zero;
/// otherwise the file size, rounded up to whole pages, is used. A valid
/// in-header size larger than the file is corruption: SQLite rejects it with
/// `SQLITE_CORRUPT` instead of silently hiding the missing pages.
pub(super) fn clamp_database_size(header: &mut Header, file: &File) -> Result<()> {
    let file_bytes = file.metadata()?.len();
    let page_size = u64::from(header.page_size).max(1);
    let file_pages = file_bytes.div_ceil(page_size);
    if header.version_valid_for != header.change_counter || header.database_size_pages == 0 {
        header.database_size_pages = u32::try_from(file_pages).unwrap_or(u32::MAX);
    } else if u64::from(header.database_size_pages) > file_pages {
        return Err(Error::InvalidDatabase("database disk image is malformed"));
    }
    Ok(())
}

pub(super) fn read_header(file: &mut File) -> Result<Header> {
    let mut header_bytes = [0u8; 100];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header_bytes)?;
    Header::parse(&header_bytes)
}

impl Pager {
    /// The parsed database header.
    #[must_use]
    pub fn header(&self) -> &Header {
        &self.header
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
    pub(super) fn invalidate_schema_cache(&mut self) {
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
        // Virtual tables get their columns from their module.
        if crate::storage::schema::is_create_virtual_table(sql) {
            return Ok(None);
        }
        let def = Rc::new(crate::sql::parser::parse_table_def(sql)?);
        self.table_def_cache.insert(key, Rc::clone(&def));
        Ok(Some(def))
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

    /// Stages `PRAGMA encoding` on an empty database: the header reports
    /// the new encoding for this connection, but it only reaches the file
    /// when the database is first written, as in SQLite.
    pub fn stage_text_encoding(&mut self, encoding: TextEncoding) -> Result<()> {
        self.ensure_writable()?;
        self.header.text_encoding = encoding;
        self.pending_text_encoding = Some(encoding);
        Ok(())
    }

    /// Sets the suggested page cache size stored in the header.
    pub fn set_default_cache_size(&mut self, value: u32) -> Result<()> {
        self.ensure_writable()?;
        self.header.default_cache_size = value;
        self.write_header_u32(48, value)
    }

    /// Stores the two auto-vacuum header fields: the largest root b-tree page
    /// (offset 52) and the incremental-vacuum flag (offset 64).
    pub(super) fn set_auto_vacuum_fields(
        &mut self,
        largest_root: u32,
        incremental: u32,
    ) -> Result<()> {
        self.ensure_writable()?;
        self.header.largest_root_btree = largest_root;
        self.header.incremental_vacuum = incremental;
        let mut page = self.read_page(1)?;
        if page.len() < 68 {
            return Err(Error::InvalidDatabase("page 1 is too small for header field"));
        }
        page[52..56].copy_from_slice(&largest_root.to_be_bytes());
        page[64..68].copy_from_slice(&incremental.to_be_bytes());
        self.write_page(1, &page)
    }

    /// Connection-local `PRAGMA` settings.
    #[must_use]
    pub fn settings(&self) -> &PragmaSettings {
        &self.settings
    }

    /// Connection-local `PRAGMA` settings.
    pub fn settings_mut(&mut self) -> &mut PragmaSettings {
        &mut self.settings
    }

    /// Whether the database holds no schema objects yet, so its page size can
    /// still change.
    pub fn is_empty_database(&mut self) -> Result<bool> {
        Ok(self.db_size_pages <= 1 && schema::load(self)?.is_empty())
    }

    /// `PRAGMA page_size=N` on an empty database: rebuilds page 1 with the new
    /// size immediately, like SQLite. A non-empty database or a WAL leaves the
    /// request for VACUUM instead.
    pub fn set_page_size_now(&mut self, page_size: u32) -> Result<()> {
        if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
            return Ok(());
        }
        if page_size == self.header.page_size || self.wal.is_some() || !self.is_empty_database()? {
            return Ok(());
        }
        // The executor wraps this statement in an implicit transaction; the
        // rebuild needs the pager outside it.
        let implicit =
            self.in_transaction && !self.explicit_transaction && self.savepoints.is_empty();
        if implicit {
            self.commit_transaction()?;
        }
        let outcome = self.rebuild_empty_database(page_size);
        if implicit {
            self.begin()?;
        }
        outcome
    }

    /// Rewrites an empty database with a different page size.
    fn rebuild_empty_database(&mut self, page_size: u32) -> Result<()> {
        let reserved = self.header.reserved_space;
        if self.is_memory() {
            let (page, header) = super::memory::initial_page(page_size, reserved)?;
            self.header = header;
            self.cache = PageMap::from_iter([(1u32, PageData::from_owned(page))]);
            self.cache_ring.clear();
            self.cache_ref.clear();
            self.dirty = BTreeSet::from([1u32]);
            self.db_size_pages = 1;
            self.original_pages = 1;
            self.reset_cache_ring();
            self.invalidate_schema_cache();
            return Ok(());
        }
        self.delete_journal()?;
        initialize_database(&mut self.file, page_size, reserved)?;
        let mut header = read_header(&mut self.file)?;
        clamp_database_size(&mut header, &self.file)?;
        self.header = header;
        self.cache.clear();
        self.cache_ring.clear();
        self.cache_ref.clear();
        self.dirty.clear();
        self.db_size_pages = 1;
        self.original_pages = 1;
        self.invalidate_schema_cache();
        Ok(())
    }

    /// `PRAGMA shrink_memory`: drops every clean cached page, keeping only
    /// pages that still have uncommitted changes.
    pub fn shrink_memory(&mut self) {
        let dirty = self.dirty.clone();
        self.cache.retain(|page, _| dirty.contains(page));
        self.reset_cache_ring();
    }

    /// `PRAGMA data_version`: a counter that increments when another
    /// connection commits, but not for this connection's own writes.
    ///
    /// The file's change counter is compared against the one this pager has
    /// in memory. After our own commit both agree (the commit updated the
    /// in-memory header), while another writer moves only the file's copy.
    pub fn data_version(&mut self) -> u32 {
        let current = self
            .file_stamp()
            .map_or(self.header.change_counter, |(counter, _)| counter);
        let seen = self
            .settings
            .data_version_seen
            .unwrap_or(self.header.change_counter);
        if current == self.header.change_counter {
            self.settings.data_version_seen = Some(current);
        } else if current != seen {
            self.settings.data_version = self.settings.data_version.wrapping_add(1);
            self.settings.data_version_seen = Some(current);
        }
        self.settings.data_version
    }

    /// `PRAGMA max_page_count`: the largest database size in pages.
    #[must_use]
    pub fn max_page_count(&self) -> u32 {
        self.settings.max_page_count
    }

    /// `PRAGMA max_page_count=N`: stores a new limit and returns the limit in
    /// force. A limit below the current size is raised to it, and 0 means
    /// "leave the limit alone", both like SQLite.
    pub fn set_max_page_count(&mut self, pages: i64) -> u32 {
        if pages > 0 {
            let requested = u32::try_from(pages).unwrap_or(u32::MAX);
            self.settings.max_page_count = requested.max(self.db_size_pages).min(0xffff_fffe);
        }
        self.settings.max_page_count
    }

    /// Switches this connection into WAL mode.
    ///
    /// The database header's file-format versions are set to 2 (WAL) and
    /// committed through the rollback journal first; a fresh write-ahead log
    /// is then created so the mode survives reopening.
    pub fn enter_wal_mode(&mut self) -> Result<()> {
        if self.is_memory() || self.wal.is_some() {
            return Ok(());
        }
        if self.in_transaction || !self.savepoints.is_empty() {
            return Err(Error::Message(
                "cannot change into wal mode from within a transaction".to_owned(),
            ));
        }
        let path = self
            .path
            .clone()
            .ok_or(Error::Unsupported("WAL for an unnamed database"))?;
        if std::fs::metadata(crate::storage::wal::shm_path(&path)).is_ok() {
            return Err(Error::Unsupported(
                "switching to WAL with a shared-memory index",
            ));
        }
        self.delete_journal()?;
        self.header.write_version = 2;
        self.header.read_version = 2;
        let mut page = self.read_page(1)?;
        if page.len() < 20 {
            return Err(Error::InvalidDatabase("page 1 is too small for header field"));
        }
        page[18] = 2;
        page[19] = 2;
        self.write_page(1, &page)?;
        self.commit()?;

        let page1 = self.read_page(1)?;
        let mut wal = crate::storage::wal::Wal::empty(self.header.page_size);
        wal.append(&path, &[(1u32, page1)], self.db_size_pages)?;
        self.wal = Some(wal);
        self.journal_mode = Some("wal".to_owned());
        Ok(())
    }

    /// Leaves WAL mode for a rollback-journal mode.
    ///
    /// The log is checkpointed into the main database, the `-wal`/`-shm`
    /// files are removed, and the header's file-format versions are set back
    /// to 1.
    pub fn leave_wal_mode(&mut self, target: &str) -> Result<()> {
        if self.wal.is_none() {
            self.journal_mode = Some(target.to_owned());
            return Ok(());
        }
        if self.in_transaction || !self.savepoints.is_empty() {
            return Err(Error::Message(
                "cannot change out of wal mode from within a transaction".to_owned(),
            ));
        }
        self.checkpoint()?;
        let path = self
            .path
            .clone()
            .ok_or(Error::Unsupported("WAL for an unnamed database"))?;
        self.wal = None;
        let _ = std::fs::remove_file(crate::storage::wal::wal_path(&path));
        let _ = std::fs::remove_file(crate::storage::wal::shm_path(&path));

        self.header.write_version = 1;
        self.header.read_version = 1;
        let mut page = self.read_page(1)?;
        if page.len() < 20 {
            return Err(Error::InvalidDatabase("page 1 is too small for header field"));
        }
        page[18] = 1;
        page[19] = 1;
        self.write_page(1, &page)?;
        self.commit()?;
        self.journal_mode = Some(target.to_owned());
        Ok(())
    }

    /// The journal mode currently in force for this connection.
    #[must_use]
    pub fn effective_journal_mode(&self) -> &str {
        if self.is_memory() {
            return "memory";
        }
        if self.wal.is_some() {
            return "wal";
        }
        self.journal_mode.as_deref().unwrap_or("delete")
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
        let end = offset
            .checked_add(4)
            .filter(|&end| end <= page.len())
            .ok_or(Error::InvalidDatabase("page 1 is too small for header field"))?;
        page[offset..end].copy_from_slice(&value.to_be_bytes());
        self.write_page(1, &page)
    }
}
