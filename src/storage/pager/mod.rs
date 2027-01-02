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
//!
//! The pager is split by concern so each part can be owned separately:
//! [`header`] (database header and schema cache), [`cache`] (page cache),
//! [`journal`] (rollback journal), [`wal_index`] (write-ahead log),
//! [`locks`] (opening, locking, closing), [`attach`] (attached databases),
//! [`vacuum`] (auto-vacuum and VACUUM installation) and [`memory`] (in-memory
//! databases). This module holds the `Pager` state and the page and
//! transaction core.

mod attach;
mod cache;
mod header;
mod journal;
mod locks;
mod memory;
mod ptrmap;
mod vacuum;
mod wal_index;

pub use attach::{AttachedDatabase, MAX_ATTACHED};
pub use header::{
    Header, MAGIC, MAX_DEFAULT_PAGE_SIZE, MAX_MMAP_SIZE, SECTOR_SIZE, TextEncoding,
    default_page_size,
};

use crate::{
    error::{Error, Result},
    sql::ast::TableDef,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    io::{Seek, SeekFrom, Write},
    ops::Deref,
    path::{Path, PathBuf},
    rc::Rc,
};

use super::{
    record::{Collation, Value},
    schema::SchemaEntry,
    vfs::{FileLock, LockConfig},
    wal::Wal,
};

use self::{
    header::{be_u32, read_header},
    journal::{Journal, sync_parent_directory},
};

/// Shared bytes of one cached page.
///
/// A page is a window (`start..start + len`) into an owned allocation, so
/// readahead can cache a whole multi-page read as several handles onto the
/// single window buffer instead of copying each page again. Single-page
/// reads give the window the whole allocation (`start == 0`).
#[derive(Debug, Clone)]
pub struct PageData {
    buffer: Rc<Vec<u8>>,
    start: usize,
    len: usize,
}

impl PageData {
    /// Wraps an owned single-page buffer without copying it again.
    pub(crate) fn from_owned(data: Vec<u8>) -> Self {
        let len = data.len();
        Self {
            buffer: Rc::new(data),
            start: 0,
            len,
        }
    }

    /// Wraps `len` bytes at `start` of a shared readahead window, copying
    /// no page bytes.
    pub(crate) fn from_window(buffer: Rc<Vec<u8>>, start: usize, len: usize) -> Self {
        debug_assert!(start.checked_add(len).is_some_and(|end| end <= buffer.len()));
        Self { buffer, start, len }
    }

    /// The page bytes.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.buffer[self.start..self.start + self.len]
    }

    /// Whether both handles name the same window of the same allocation.
    ///
    /// This replaces `Rc::ptr_eq` identity checks on page handles: two
    /// readahead pages share one allocation, so allocation identity alone
    /// is not enough — the window must match too.
    pub(crate) fn is_same_page(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.buffer, &other.buffer)
            && self.start == other.start
            && self.len == other.len
    }

    /// Replaces page bytes in place when this page owns its full buffer
    /// exclusively. Returns `true` when updated without allocation.
    fn update_in_place(&mut self, data: &[u8]) -> bool {
        if self.start != 0 || self.len != data.len() {
            return false;
        }
        if let Some(buf) = Rc::get_mut(&mut self.buffer) {
            buf.copy_from_slice(data);
            return true;
        }
        false
    }

    /// Replaces page bytes with an owned buffer, reusing the existing
    /// allocation when this page owns its full buffer exclusively.
    fn replace_owned(&mut self, data: Vec<u8>) {
        if self.start == 0 && self.len == data.len()
            && let Some(buf) = Rc::get_mut(&mut self.buffer)
        {
            *buf = data;
            return;
        }
        *self = Self::from_owned(data);
    }

    /// Swaps this page's owned full buffer with `data` when uniquely owned.
    ///
    /// Returns `true` when swapped without copying bytes. `data` must have
    /// the same length as the page. On success, `data` contains the previous
    /// page buffer contents and can be reused by the caller.
    fn swap_full_buffer(&mut self, data: &mut Vec<u8>) -> bool {
        if self.start != 0 || self.len != data.len() {
            return false;
        }
        if let Some(buf) = Rc::get_mut(&mut self.buffer) {
            std::mem::swap(buf, data);
            return true;
        }
        false
    }
}

impl Deref for PageData {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsRef<[u8]> for PageData {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

/// Reads and writes pages of a database file.
#[allow(clippy::struct_excessive_bools)]
pub struct Pager {
    file: File,
    path: Option<PathBuf>,
    header: Header,
    cache: cache::PageMap<PageData>,
    /// Clock ring of cached page numbers, used for eviction.
    cache_ring: VecDeque<u32>,
    /// Reference bits for the clock eviction algorithm.
    cache_ref: cache::PageMap<bool>,
    /// Change counter and schema cookie the caches were built from, so a
    /// read-only connection notices an external writer.
    cache_stamp: Option<(u32, u32)>,
    dirty: HashSet<u32>,
    journal: Option<Journal>,
    /// Database size when the pager was opened, in pages.
    original_pages: u32,
    /// Current database size, in pages.
    db_size_pages: u32,
    writable: bool,
    /// Whole-file lock currently held on the database file.
    db_lock: FileLock,
    /// Exclusive writer lock on the WAL, held by read-write WAL
    /// connections. Dropping the handle releases it.
    wal_lock: Option<File>,
    /// Busy timeout and locking mode captured at open.
    lock_config: LockConfig,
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
    /// AUTOINCREMENT counters for the statement currently executing,
    /// shared by trigger programs like SQLite's `AutoincInfo` registers.
    autoinc: Vec<AutoincEntry>,
    /// `sqlite_sequence` rows as they were when the statement started, so a
    /// counter first used by a trigger still sees the statement-start value.
    autoinc_snapshot: Option<Vec<AutoincEntry>>,
    /// Nesting depth of statement execution, so only the outermost statement
    /// writes the AUTOINCREMENT counters back.
    statement_depth: usize,
    /// `PRAGMA synchronous` for this connection.
    synchronous: u8,
    /// `PRAGMA cache_size` override for this connection.
    cache_size: Option<i64>,
    /// `PRAGMA journal_mode` override for this connection.
    journal_mode: Option<String>,
    /// Page size requested by `PRAGMA page_size`, applied by `VACUUM`.
    pending_page_size: Option<u32>,
    /// Text encoding requested by `PRAGMA encoding` on an empty database.
    /// SQLite only writes it when the database is first written.
    pending_text_encoding: Option<TextEncoding>,
    /// Auto-vacuum mode requested by `PRAGMA auto_vacuum`, applied by `VACUUM`
    /// when the change needs a page-layout rebuild.
    pending_auto_vacuum: Option<u8>,
    /// `sqlite_schema` rows, keyed by the schema cookie they were read at.
    schema_cache: Option<(u32, Rc<Vec<SchemaEntry>>)>,
    /// Parsed `CREATE TABLE` definitions, keyed by lowercased table name.
    table_def_cache: HashMap<String, Rc<TableDef>>,
    /// Databases attached to this connection, in attach order, read-only.
    attached: Vec<AttachedDatabase>,
    /// The name this database had in the user's connection (`main`, `temp`
    /// or its ATTACH name), kept across temporary connection bridges.
    logical_name: String,
    /// Whether this database was read or written during the current
    /// transaction, which makes DETACH refuse with `database is locked`.
    accessed_in_transaction: bool,
    /// The connection's logical database order while this pager is lent to a
    /// routed statement, so name resolution still matches the root connection.
    logical_order: Vec<String>,
    /// Target database of each TEMP trigger stored in this database's TEMP
    /// schema, by trigger name.
    trigger_targets: HashMap<String, String>,
    /// The TEMP database, created on first use and discarded when
    /// `PRAGMA temp_store` changes or the connection closes.
    temp: Option<memory::TempDatabase>,
    /// Connection-local `PRAGMA` settings.
    settings: header::PragmaSettings,
    /// Live virtual-table instances, keyed by table name.
    virtual_tables: HashMap<String, Box<dyn crate::ext::Table>>,
    /// Host callbacks consulted while a statement runs (`sqlite3_interrupt`
    /// and `sqlite3_progress_handler`).
    exec_control: Option<ExecControl>,
    /// Nesting depth of statement execution, so the callbacks are consulted
    /// for execution only (not while preparing, which also reads pages).
    exec_running: u32,
    /// Host notifications for row changes and transaction end
    /// (`sqlite3_update_hook`, `sqlite3_commit_hook`, `sqlite3_rollback_hook`).
    change_hooks: Option<Box<dyn ChangeHooks>>,
    /// Functions registered by the host at run time
    /// (`sqlite3_create_function*`).
    dynamic_functions: Option<Box<dyn DynamicFunctions>>,
    /// Page-cache statistics for `sqlite3_db_status`.
    cache_hits: i64,
    cache_misses: i64,
    cache_writes: i64,
    cache_peak_pages: i64,
    /// Host callback deciding how much auto-vacuum removes
    /// (`sqlite3_autovacuum_pages`).
    autovacuum_pages: Option<Box<dyn AutovacuumPages>>,
    /// Host callback that supplies unknown collations
    /// (`sqlite3_collation_needed`).
    collation_needed: Option<Box<dyn CollationNeeded>>,
    /// Loops recorded for `sqlite3_stmt_scanstatus`.
    scan_stats: Vec<ScanStat>,
}

/// One executor loop recorded for `sqlite3_stmt_scanstatus`.
#[derive(Debug, Clone, Default)]
pub struct ScanStat {
    /// Name of the table or subquery the loop scans.
    pub name: String,
    /// Number of times the loop was entered.
    pub n_loop: i64,
    /// Number of rows visited through the loop.
    pub n_visit: i64,
    /// Index of the enclosing loop.
    pub parent: Option<usize>,
}

/// Host callback that supplies a collation the engine does not know.
///
/// Installed through [`Pager::set_collation_needed`]; the C API layer maps it
/// to `sqlite3_collation_needed`.
pub trait CollationNeeded {
    /// Called with the database name and the unknown collation name. The
    /// host is expected to register the collation before returning.
    fn collation_needed(&mut self, database: &str, name: &str);
}

/// Host callback that decides how many free pages auto-vacuum removes.
///
/// Installed through [`Pager::set_autovacuum_pages`].
pub trait AutovacuumPages {
    /// Returns the number of free pages to remove.
    ///
    /// `0` keeps every free page (no auto-vacuum) and a value greater than or
    /// equal to `free_pages` removes them all, matching SQLite.
    fn autovacuum_pages(
        &mut self,
        database: &str,
        db_pages: u32,
        free_pages: u32,
        page_size: u32,
    ) -> u32;
}

/// Host-registered SQL functions, consulted before the built-in registry.
///
/// Installed through [`Pager::set_dynamic_functions`] by the C API layer.
pub trait DynamicFunctions {
    /// Calls a function registered by the host.
    ///
    /// Returns None when no function matches the name and argument count, so
    /// the engine falls back to its built-in registry.
    fn call(&mut self, name: &str, args: &[Value]) -> Option<Result<Value>>;
}

/// The kind of row change reported to [`ChangeHooks::update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeOp {
    /// A row was inserted.
    Insert,
    /// A row was updated.
    Update,
    /// A row was deleted.
    Delete,
}

/// One about-to-change row, passed to [`ChangeHooks::preupdate`].
///
/// `old` holds the row before the change (update, delete) and `new` the row
/// after it (insert, update); `depth` counts the triggers and foreign key
/// actions on the stack. `key1` is the initial rowid and `key2` the final
/// rowid where SQLite defines them.
pub struct PreupdateEvent<'a> {
    /// The kind of change.
    pub op: ChangeOp,
    /// Database name (`main` for this pager).
    pub database: &'a str,
    /// Table being changed.
    pub table: &'a str,
    /// Initial rowid.
    pub key1: i64,
    /// Final rowid.
    pub key2: i64,
    /// Trigger and foreign-key nesting depth.
    pub depth: usize,
    /// Row image before the change.
    pub old: Option<&'a [Value]>,
    /// Row image after the change.
    pub new: Option<&'a [Value]>,
}

/// Host callbacks for row changes and transaction end.
///
/// Installed through [`Pager::set_change_hooks`] by the C API layer. The
/// callbacks must not modify the connection that is running the statement,
/// matching SQLite's contract for these hooks.
pub trait ChangeHooks {
    /// A row in `table` changed; `rowid` is the rowid after the change.
    fn update(&mut self, op: ChangeOp, database: &str, table: &str, rowid: i64);
    /// A row is about to change.
    fn preupdate(&mut self, event: &PreupdateEvent<'_>);
    /// Data was committed to the WAL; `frames` is the log size after the
    /// commit.
    ///
    /// Returns the callback's result code, or None when no WAL hook is
    /// registered (the pager then applies its automatic checkpoint policy).
    fn wal(&mut self, database: &str, frames: u32) -> Option<i32> {
        let _ = (database, frames);
        None
    }
    /// A transaction is about to commit. Returning false converts the
    /// commit into a rollback.
    fn commit(&mut self) -> bool;
    /// A transaction was rolled back (including a commit aborted by a
    /// commit hook).
    fn rollback(&mut self);
}

/// Host callbacks that can stop a running statement.
///
/// Installed through [`Pager::set_exec_control`] by the C API layer; the
/// executor consults them with [`Pager::exec_check`].
pub struct ExecControl {
    /// Returns true once `sqlite3_interrupt` has been called.
    pub interrupted: Box<dyn Fn() -> bool>,
    /// Progress callback; returns false to abort (`sqlite3_progress_handler`
    /// when the C callback returned non-zero).
    pub progress: Option<Box<dyn FnMut() -> bool>>,
    /// Checks between two progress calls (the `N` of
    /// `sqlite3_progress_handler`).
    pub interval: u32,
    /// Checks left until the next progress call.
    pub countdown: u32,
}

/// One AUTOINCREMENT counter, kept for the duration of a statement.
///
/// Mirrors SQLite's `AutoincInfo`: the counter only ever rises, the rowid of
/// the `sqlite_sequence` row is remembered from the statement's start, and the
/// value stored there at the start decides whether the row is written back.
#[derive(Debug, Clone)]
pub struct AutoincEntry {
    /// Table the counter belongs to.
    pub table: String,
    /// Highest rowid allocated or seen so far.
    pub counter: i64,
    /// Rowid of the sequence row, when one existed at the start.
    pub rowid: Option<i64>,
    /// Stored sequence value integerized like SQLite's `OP_AddImm`, when a row
    /// existed at the start. `None` means the row was missing.
    pub original: Option<i64>,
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
    cache: cache::PageMap<PageData>,
    dirty: HashSet<u32>,
    db_size_pages: u32,
    header: Header,
    /// Pending foreign key checks at savepoint time.
    pending_foreign_keys: Vec<PendingForeignKeyCheck>,
    /// Pending text encoding at savepoint time.
    pending_text_encoding: Option<TextEncoding>,
}

#[allow(clippy::items_after_test_module)]
#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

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
    fn file_reads_ahead_into_the_cache() {
        let (mut pager, path) = temp_database("readahead");
        for _ in 0..8 {
            pager.allocate_page().unwrap();
        }
        pager.commit().unwrap();
        pager.cache.clear();
        pager.reset_cache_ring();

        let first = pager.read_page_shared(2).unwrap();
        assert_eq!(first.len(), pager.header().page_size as usize);
        assert!(pager.cached_page_count() >= 2);

        drop(pager);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn direct_page_read_conditions_match_the_file_state() {
        let (mut pager, path) = temp_database("direct-read");
        let page_size = pager.header().page_size as usize;
        let page = pager.allocate_page().unwrap();
        let mut data = vec![0u8; page_size];
        data[4..].fill(0x5A);
        pager.write_page(page, &data).unwrap();
        let mut buf = [0u8; 8];
        // Dirty and cached: the staged page must come from the cache.
        assert!(!pager.read_page_prefix_direct(page, &mut buf).unwrap());
        pager.commit().unwrap();
        // Cached clean page: served from the cache, not directly.
        assert!(!pager.read_page_prefix_direct(page, &mut buf).unwrap());
        drop(pager);

        // Clean file-backed page with no cache entry: direct read, no cache use.
        let mut reader = Pager::open(&path).unwrap();
        let before = reader.cache_counters();
        assert!(
            reader
                .read_page_prefix_direct(page, &mut buf)
                .unwrap()
        );
        assert_eq!(buf, [0, 0, 0, 0, 0x5A, 0x5A, 0x5A, 0x5A]);
        assert_eq!(reader.cache_counters(), before);
        drop(reader);

        // In-memory databases have no file to read directly.
        let mut memory = Pager::open_memory().unwrap();
        assert!(!memory.read_page_prefix_direct(2, &mut buf).unwrap());

        // A page in the WAL is read from the WAL, not directly from the file.
        let mut wal_pager = Pager::open_rw(&path).unwrap();
        wal_pager.enter_wal_mode().unwrap();
        let wal_page = wal_pager.allocate_page().unwrap();
        let mut wal_data = vec![0u8; page_size];
        wal_data.fill(0x77);
        wal_pager.write_page(wal_page, &wal_data).unwrap();
        wal_pager.commit().unwrap();
        drop(wal_pager);
        let mut wal_reader = Pager::open(&path).unwrap();
        assert!(wal_reader.has_wal());
        assert!(
            !wal_reader
                .read_page_prefix_direct(wal_page, &mut buf)
                .unwrap()
        );
        assert_eq!(
            wal_reader.read_page(wal_page).unwrap()[4],
            0x77
        );
        drop(wal_reader);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn savepoint_snapshot_shares_pages_and_rolls_back_exactly() {
        let (mut pager, path) = temp_database("savepoint-cow");
        let page_size = pager.header().page_size as usize;
        let page = pager.allocate_page().unwrap();
        let original = vec![7u8; page_size];
        pager.write_page(page, &original).unwrap();
        let shared = pager.cache.get(&page).unwrap().clone();

        pager.savepoint("s").unwrap();
        // The snapshot shares the page allocation rather than its bytes.
        let snapshot = &pager.savepoints.last().unwrap().cache;
        assert!(snapshot.get(&page).unwrap().is_same_page(&shared));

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

impl Pager {
    /// A live virtual-table instance, if one is connected.
    pub(crate) fn virtual_table(&mut self, name: &str) -> Option<&mut Box<dyn crate::ext::Table>> {
        self.virtual_tables.get_mut(&name.to_ascii_lowercase())
    }

    /// Connects and caches a virtual-table instance.
    pub(crate) fn connect_virtual_table(
        &mut self,
        name: &str,
        table: Box<dyn crate::ext::Table>,
    ) -> &mut Box<dyn crate::ext::Table> {
        self.virtual_tables
            .entry(name.to_ascii_lowercase())
            .or_insert(table)
    }

    /// Drops a cached virtual-table instance.
    pub(crate) fn disconnect_virtual_table(&mut self, name: &str) {
        self.virtual_tables.remove(&name.to_ascii_lowercase());
    }

    /// Removes a cached virtual-table instance so it can be used together
    /// with a mutable borrow of the pager.
    pub(crate) fn take_virtual_table(&mut self, name: &str) -> Option<Box<dyn crate::ext::Table>> {
        self.virtual_tables.remove(&name.to_ascii_lowercase())
    }

    /// Puts a virtual-table instance back into the cache.
    pub(crate) fn put_virtual_table(&mut self, name: &str, table: Box<dyn crate::ext::Table>) {
        self.virtual_tables.insert(name.to_ascii_lowercase(), table);
    }

    /// Lets cached virtual tables reload state after a rollback.
    fn reset_virtual_tables(&mut self) -> Result<()> {
        let mut tables = std::mem::take(&mut self.virtual_tables);
        let mut outcome = Ok(());
        for (name, mut table) in tables.drain() {
            if outcome.is_ok() {
                outcome = table.reset(self);
            }
            self.virtual_tables.insert(name, table);
        }
        outcome
    }

    /// Renames a cached virtual-table instance, keeping its state.
    pub(crate) fn rename_virtual_table(&mut self, old: &str, new: &str) -> Result<()> {
        if let Some(mut table) = self.virtual_tables.remove(&old.to_ascii_lowercase()) {
            table.rename(new)?;
            self.virtual_tables.insert(new.to_ascii_lowercase(), table);
        }
        Ok(())
    }

    /// The database file path.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The current database size in pages, including uncommitted growth.
    #[must_use]
    pub fn db_size_pages(&self) -> u32 {
        self.db_size_pages
    }

    /// Reads a single page by number (1-based).
    pub fn read_page(&mut self, page_number: u32) -> Result<Vec<u8>> {
        Ok(self.read_page_shared(page_number)?.to_vec())
    }

    /// Reads a single page into `out`, reusing `out`'s allocation.
    ///
    /// This avoids allocating a new Vec like [`Self::read_page`] and lets
    /// callers reuse a scratch buffer across page reads.
    pub fn read_page_into(&mut self, page_number: u32, out: &mut Vec<u8>) -> Result<()> {
        let page = self.read_page_shared(page_number)?;
        out.resize(page.as_slice().len(), 0);
        out.copy_from_slice(page.as_slice());
        Ok(())
    }

    /// Reads a single page by number (1-based), returning a shared handle.
    ///
    /// Read-only hot paths can borrow the bytes without cloning page contents.
    pub fn read_page_shared(&mut self, page_number: u32) -> Result<PageData> {
        if self.exec_control.is_some() {
            self.exec_check()?;
        }
        // Staged or cached pages are newer than the WAL snapshot.
        if let Some(page) = self.cache.get(&page_number) {
            self.cache_hits += 1;
            let page = page.clone();
            self.touch_cached(page_number);
            return Ok(page);
        }
        if page_number == 0 {
            return Err(Error::InvalidDatabase("page numbers are 1-based"));
        }
        self.cache_misses += 1;
        // Committed WAL frames take precedence over the main file. Keep the
        // first read in the cache so later reads share the bytes instead of
        // copying the frame again.
        let wal_page = self
            .wal
            .as_ref()
            .and_then(|wal| wal.page(page_number))
            .map(<[u8]>::to_vec);
        if let Some(data) = wal_page {
            let page = PageData::from_owned(data);
            self.insert_cached(page_number, page.clone());
            return Ok(page);
        }
        // File-backed pages are read in a window so a sequential scan pays
        // one positioned read per window instead of one per page.
        let readahead = self.readahead_pages(page_number);
        if self.path.is_some()
            && self.wal.is_none()
            && page_number <= self.db_size_pages
            && readahead > 1
        {
            return self.read_page_with_readahead(page_number, readahead);
        }
        let page = PageData::from_owned(self.read_file_page(page_number)?);
        self.insert_cached(page_number, page.clone());
        Ok(page)
    }

    /// Reads the first `buffer.len()` bytes of `page_number` directly from
    /// the database file, bypassing the page cache, when SQLite's
    /// `SQLITE_DIRECT_OVERFLOW_READ` conditions hold.
    ///
    /// A direct read is allowed when the database is file-backed, no dirty
    /// pages are staged in the cache, the page is not already cached and the
    /// page is not present in the write-ahead log. Returns `false` when those
    /// conditions do not hold, so the caller falls back to
    /// [`Self::read_page_shared`].
    pub(crate) fn read_page_prefix_direct(
        &mut self,
        page_number: u32,
        buffer: &mut [u8],
    ) -> Result<bool> {
        if page_number == 0
            || self.path.is_none()
            || !self.dirty.is_empty()
            || self.cache.contains_key(&page_number)
            || buffer.len() > self.header.page_size as usize
        {
            return Ok(false);
        }
        if self
            .wal
            .as_ref()
            .is_some_and(|wal| wal.page(page_number).is_some())
        {
            return Ok(false);
        }
        self.exec_check()?;
        let offset = u64::from(page_number - 1) * u64::from(self.header.page_size);
        match self.read_page_at(offset, buffer) {
            Ok(()) => Ok(true),
            // Pages allocated inside the database but not written yet read as
            // zeros; a page past the end is an error, like the cached read.
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                if page_number > self.db_size_pages {
                    return Err(Error::InvalidDatabase(
                        "page number is past the end of the database",
                    ));
                }
                buffer.fill(0);
                Ok(true)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Reads one page from the database file.
    fn read_file_page(&mut self, page_number: u32) -> Result<Vec<u8>> {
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
        Ok(page)
    }

    /// Reads `page_number` and the following pages in one positioned read,
    /// caching the whole window.
    ///
    /// Pages already in the cache are left alone so uncommitted writes are
    /// never replaced by older file contents. If the window read fails, the
    /// requested page is read on its own so errors and truncated files behave
    /// exactly like a single-page read.
    fn read_page_with_readahead(&mut self, page_number: u32, readahead: u32) -> Result<PageData> {
        let page_size = self.header.page_size as usize;
        let remaining = self.db_size_pages - page_number + 1;
        let window = readahead.min(remaining).max(1) as usize;
        let total = window
            .checked_mul(page_size)
            .ok_or(Error::InvalidDatabase("page read is too large"))?;
        let offset = u64::from(page_number - 1) * u64::from(self.header.page_size);
        let mut buffer = vec![0u8; total];
        if self.read_page_at(offset, &mut buffer).is_err() {
            let page = PageData::from_owned(self.read_file_page(page_number)?);
            self.insert_cached(page_number, page.clone());
            return Ok(page);
        }
        if buffer.is_empty() {
            return Err(Error::InvalidDatabase("page read returned no data"));
        }
        // One shared allocation for the whole window: each cached page is a
        // window slice of it, so no chunk bytes are copied again.
        let window_buffer: Rc<Vec<u8>> = Rc::new(buffer);
        let requested = PageData::from_window(Rc::clone(&window_buffer), 0, page_size);
        self.insert_cached(page_number, requested.clone());
        for index in 1..window {
            let number = page_number + index as u32;
            if !self.cache.contains_key(&number) {
                self.insert_cached(
                    number,
                    PageData::from_window(
                        Rc::clone(&window_buffer),
                        index * page_size,
                        page_size,
                    ),
                );
            }
        }
        Ok(requested)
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
            use std::io::Read;

            self.file.seek(SeekFrom::Start(offset))?;
            self.file.read_exact(buffer)
        }
    }

    /// Stages a page write. The page reaches the file at commit.
    pub fn write_page(&mut self, page_number: u32, data: &[u8]) -> Result<()> {
        self.validate_write(page_number, data.len())?;

        // Fast path: a page already dirty in this transaction has already been
        // journaled, and a dirty page is never evicted. Update the cached bytes
        // in place to avoid redundant journal/dirty-set work and per-row
        // allocation/copy for bulk inserts into the same page.
        if self.dirty.contains(&page_number) {
            self.cache_writes += 1;
            if let Some(slot) = self.cache.get_mut(&page_number) {
                if !slot.update_in_place(data) {
                    slot.replace_owned(data.to_vec());
                }
                // Dirty pages are never evicted, so touching the clock ref is
                // unnecessary work on this hot path.
            } else {
                // Defensive: dirty pages are not evictable, but keep maps in step.
                self.insert_cached(page_number, PageData::from_owned(data.to_vec()));
            }
            return Ok(());
        }

        self.journal_new_dirty_page(page_number)?;
        let data = data.to_vec();
        self.cache_writes += 1;
        self.dirty.insert(page_number);
        self.insert_cached(page_number, PageData::from_owned(data));
        Ok(())
    }

    /// Stages an owned page write, avoiding an extra copy by the caller.
    pub fn write_page_owned(&mut self, page_number: u32, data: Vec<u8>) -> Result<()> {
        self.validate_write(page_number, data.len())?;

        if self.dirty.contains(&page_number) {
            self.cache_writes += 1;
            if let Some(slot) = self.cache.get_mut(&page_number) {
                slot.replace_owned(data);
                // Dirty pages are never evicted, so touching the clock ref is
                // unnecessary work on this hot path.
            } else {
                // Defensive: dirty pages are not evictable, but keep maps in step.
                self.insert_cached(page_number, PageData::from_owned(data));
            }
            return Ok(());
        }

        self.journal_new_dirty_page(page_number)?;
        self.cache_writes += 1;
        self.dirty.insert(page_number);
        self.insert_cached(page_number, PageData::from_owned(data));
        Ok(())
    }

    /// Stages a page write, swapping buffers to avoid copying bytes when the
    /// target page is already dirty and uniquely owned by this pager.
    ///
    /// On a successful swap, `data` is replaced with the previous cached
    /// buffer and can be reused by the caller. If the page cannot be swapped
    /// in place (for example because a savepoint snapshot still shares it),
    /// this falls back to copying semantics and leaves `data` usable.
    pub fn write_page_swap(&mut self, page_number: u32, data: &mut Vec<u8>) -> Result<()> {
        self.write_page_from_buf(page_number, data)
    }

    /// Stages a page write from a mutable owned buffer.
    ///
    /// When the target page is already dirty and uniquely owned by this pager,
    /// the buffers are swapped so no page bytes are copied. On swap, `data` is
    /// left with the previous cached buffer contents (stale but reusable).
    ///
    /// If the page is cached but cannot be swapped in place (for example
    /// because a savepoint snapshot still shares it), this copies the new
    /// bytes into the cache and leaves `data` unchanged.
    ///
    /// For a non-dirty page, the original is journaled first. If that page is
    /// already cached and uniquely owned, the buffers are swapped; otherwise
    /// the owned buffer is installed and `data` is replaced with an empty
    /// buffer.
    pub fn write_page_from_buf(&mut self, page_number: u32, data: &mut Vec<u8>) -> Result<()> {
        self.validate_write(page_number, data.len())?;

        if self.dirty.contains(&page_number) {
            self.cache_writes += 1;
            if let Some(slot) = self.cache.get_mut(&page_number) {
                if !slot.swap_full_buffer(data) {
                    // Shared by a savepoint snapshot or not a full owned buffer:
                    // keep the snapshot bytes intact and copy the new contents.
                    slot.replace_owned(data.clone());
                }
                // Dirty pages are never evicted, so touching the clock ref is
                // unnecessary work on this hot path.
            } else {
                // Defensive: dirty pages are not evictable, but keep maps in step.
                let owned = std::mem::take(data);
                self.insert_cached(page_number, PageData::from_owned(owned));
            }
            return Ok(());
        }

        self.journal_new_dirty_page(page_number)?;
        self.cache_writes += 1;
        self.dirty.insert(page_number);
        if let Some(slot) = self.cache.get_mut(&page_number) {
            if !slot.swap_full_buffer(data) {
                slot.replace_owned(data.clone());
            }
        } else {
            let owned = std::mem::take(data);
            self.insert_cached(page_number, PageData::from_owned(owned));
        }
        Ok(())
    }

    /// Returns `true` when `page_number` is dirty and backed by a uniquely
    /// owned full-page buffer that can be mutated in place.
    #[must_use]
    pub fn page_is_dirty_unique(&self, page_number: u32) -> bool {
        if !self.dirty.contains(&page_number) {
            return false;
        }
        let Some(page) = self.cache.get(&page_number) else {
            return false;
        };
        page.start == 0
            && page.len == self.header.page_size as usize
            && Rc::strong_count(&page.buffer) == 1
            && Rc::weak_count(&page.buffer) == 0
    }

    /// Mutates a cached page in place.
    ///
    /// The page is loaded into the cache if needed. If the page is not dirty,
    /// its original content is journaled first (rollback-journal mode) and the
    /// page is marked dirty before mutation, preserving rollback/savepoint
    /// semantics. When the cached page is a uniquely owned full buffer, the
    /// closure receives that buffer directly with no page-byte copy. If the
    /// page is shared (for example by a savepoint snapshot) or windowed, the
    /// bytes are cloned into a unique owned buffer before mutation so snapshots
    /// remain unchanged.
    pub fn with_dirty_page_mut<T>(
        &mut self,
        page_number: u32,
        f: impl FnOnce(&mut [u8]) -> Result<T>,
    ) -> Result<T> {
        self.validate_write(page_number, self.header.page_size as usize)?;
        let page_size = self.header.page_size as usize;

        if self.dirty.contains(&page_number) {
            // Fast path: page is already dirty and cached (dirty pages are not
            // evicted). Skip the extra cache size lookup on the hot path.
            let slot = self
                .cache
                .get_mut(&page_number)
                .ok_or(Error::InvalidDatabase("page missing from cache"))?;

            if slot.start == 0
                && slot.len == page_size
                && let Some(buf) = Rc::get_mut(&mut slot.buffer)
            {
                let result = f(buf.as_mut_slice())?;
                self.cache_writes += 1;
                return Ok(result);
            }

            // Shared (savepoint snapshot) or windowed: clone to a unique buffer.
            let mut owned = slot.as_slice().to_vec();
            let result = f(&mut owned)?;
            *slot = PageData::from_owned(owned);
            self.cache_writes += 1;
            return Ok(result);
        }

        if let Some(len) = self.cache.get(&page_number).map(|p| p.as_slice().len()) {
            if len != page_size {
                return Err(Error::InvalidDatabase("page has the wrong size"));
            }
        } else {
            // Load into cache so we can mutate/journal a real page image.
            let _ = self.read_page_shared(page_number)?;
            let len = self
                .cache
                .get(&page_number)
                .map(|p| p.as_slice().len())
                .ok_or(Error::InvalidDatabase("page missing from cache"))?;
            if len != page_size {
                return Err(Error::InvalidDatabase("page has the wrong size"));
            }
        }

        // Journal original before first mutation.
        self.journal_new_dirty_page(page_number)?;
        self.dirty.insert(page_number);

        let slot = self
            .cache
            .get_mut(&page_number)
            .ok_or(Error::InvalidDatabase("page missing from cache"))?;

        if slot.start == 0
            && slot.len == page_size
            && let Some(buf) = Rc::get_mut(&mut slot.buffer)
        {
            let result = f(buf.as_mut_slice())?;
            self.cache_writes += 1;
            return Ok(result);
        }

        // Shared (savepoint snapshot) or windowed: clone to a unique buffer.
        let mut owned = slot.as_slice().to_vec();
        let result = f(&mut owned)?;
        *slot = PageData::from_owned(owned);
        self.cache_writes += 1;
        Ok(result)
    }

    #[inline]
    fn validate_write(&self, page_number: u32, len: usize) -> Result<()> {
        if self.settings.query_only {
            return Err(Error::Message(
                "attempt to write a readonly database".to_owned(),
            ));
        }
        if !self.writable {
            return Err(Error::Message(
                "attempt to write a readonly database".to_owned(),
            ));
        }
        if page_number == 0 {
            return Err(Error::InvalidDatabase("page numbers are 1-based"));
        }
        if len != self.header.page_size as usize {
            return Err(Error::InvalidDatabase("page has the wrong size"));
        }
        Ok(())
    }

    #[inline]
    fn journal_new_dirty_page(&mut self, page_number: u32) -> Result<()> {
        // In WAL mode the uncommitted frames of the log are the rollback
        // record, and an in-memory database has no rollback journal. Skip the
        // journal module entirely in those cases.
        if self.wal.is_some() || self.is_memory() {
            return Ok(());
        }
        self.journal_page(page_number)
    }

    /// Appends a new page or reuses one from the freelist.
    pub fn allocate_page(&mut self) -> Result<u32> {
        if self.settings.query_only {
            return Err(Error::Message(
                "attempt to write a readonly database".to_owned(),
            ));
        }
        if !self.writable {
            return Err(Error::Message(
                "attempt to write a readonly database".to_owned(),
            ));
        }
        if self.header.freelist_pages > 0
            && let Some(page) = self.allocate_from_freelist()?
        {
            if self.is_pointer_map_page(page) {
                return Err(Error::InvalidDatabase(
                    "freelist contains a pointer-map page",
                ));
            }
            // Reused pages may still hold old rows; never expose them.
            self.write_page_owned(page, vec![0u8; self.header.page_size as usize])?;
            return Ok(page);
        }
        let mut page_number = self
            .db_size_pages
            .checked_add(1)
            .ok_or(Error::InvalidDatabase("database is full"))?;
        if self.is_auto_vacuum() && self.is_pointer_map_page(page_number) {
            // The new page is where a pointer-map page belongs: materialize
            // it and hand out the page after it.
            self.db_size_pages = page_number;
            self.write_page_owned(page_number, vec![0u8; self.header.page_size as usize])?;
            page_number = self
                .db_size_pages
                .checked_add(1)
                .ok_or(Error::InvalidDatabase("database is full"))?;
        }
        if page_number > self.settings.max_page_count {
            return Err(Error::Message("database or disk is full".to_owned()));
        }
        self.db_size_pages = page_number;
        if page_number == 1 {
            return Err(Error::InvalidDatabase("cannot allocate page 1"));
        }
        self.write_page_owned(page_number, vec![0u8; self.header.page_size as usize])?;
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
            self.write_page_owned(trunk_number, trunk)?;
            self.header.freelist_pages -= 1;
            Ok(Some(leaf))
        } else {
            self.header.freelist_trunk = next_trunk;
            self.header.freelist_pages -= 1;
            Ok(Some(trunk_number))
        }
    }

    /// Whether `page_number` is already on the freelist.
    ///
    /// The scan is linear, but it keeps [`Pager::free_page`] idempotent: a
    /// caller that frees a page twice must not put a duplicate entry on the
    /// freelist. The underlying double free still needs to be fixed at its
    /// source.
    fn page_is_on_freelist(&mut self, page_number: u32) -> Result<bool> {
        let max_entries = self.header.usable_size() as usize / 4 - 2;
        let mut trunk = self.header.freelist_trunk;
        let mut visited = 0u32;
        while trunk != 0 {
            if trunk == page_number {
                return Ok(true);
            }
            let page = self.read_page(trunk)?;
            let count = be_u32(&page, 4) as usize;
            if count > max_entries {
                return Err(Error::InvalidDatabase("freelist count out of range"));
            }
            for index in 0..count {
                if be_u32(&page, 8 + index * 4) == page_number {
                    return Ok(true);
                }
            }
            trunk = be_u32(&page, 0);
            visited += 1;
            if visited > self.db_size_pages {
                return Err(Error::InvalidDatabase("freelist trunk chain is cyclic"));
            }
        }
        Ok(false)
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
        if self.is_pointer_map_page(page_number) {
            return Err(Error::InvalidDatabase("cannot free a pointer-map page"));
        }
        if self.page_is_on_freelist(page_number)? {
            return Ok(());
        }
        // `PRAGMA secure_delete` overwrites a freed page so its old rows
        // cannot be read back from the file. The freelist metadata that may
        // be written into it below is not secret.
        if self.settings.secure_delete != 0 {
            self.write_page_owned(page_number, vec![0u8; self.header.page_size as usize])?;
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
                self.write_page_owned(trunk_number, trunk)?;
                self.header.freelist_pages += 1;
                return Ok(());
            }
        }

        // The page becomes a new trunk (or the only freelist page).
        let mut page = vec![0u8; self.header.page_size as usize];
        page[0..4].copy_from_slice(&self.header.freelist_trunk.to_be_bytes());
        page[4..8].copy_from_slice(&0u32.to_be_bytes());
        self.write_page_owned(page_number, page)?;
        self.header.freelist_trunk = page_number;
        self.header.freelist_pages += 1;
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

    /// Installs (or removes) the host execution-control callbacks.
    ///
    /// The C API layer uses this for `sqlite3_interrupt` and
    /// `sqlite3_progress_handler`; `None` removes them.
    pub fn set_exec_control(&mut self, control: Option<ExecControl>) {
        self.exec_control = control;
    }

    /// Whether interrupt/progress callbacks are installed.
    #[must_use]
    pub(crate) fn has_exec_control(&self) -> bool {
        self.exec_control.is_some()
    }

    /// Consults the execution-control callbacks.
    ///
    /// Called by the executor between operations. Returns
    /// [`Error::Interrupted`] when `sqlite3_interrupt` was called or a
    /// progress callback asked to abort.
    pub fn exec_check(&mut self) -> Result<()> {
        if self.exec_running == 0 {
            return Ok(());
        }
        let Some(control) = &mut self.exec_control else {
            return Ok(());
        };
        if (control.interrupted)() {
            return Err(Error::Interrupted);
        }
        let Some(progress) = &mut control.progress else {
            return Ok(());
        };
        if control.countdown == 0 {
            control.countdown = control.interval.max(1) - 1;
            if !progress() {
                return Err(Error::Interrupted);
            }
        } else {
            control.countdown -= 1;
        }
        Ok(())
    }

    /// Marks the start of statement execution, enabling [`Self::exec_check`].
    pub fn begin_exec(&mut self) {
        self.exec_running = self.exec_running.saturating_add(1);
    }

    /// Marks the end of statement execution.
    pub fn end_exec(&mut self) {
        self.exec_running = self.exec_running.saturating_sub(1);
    }

    /// Installs (or removes) the row-change and transaction-end callbacks.
    pub fn set_change_hooks(&mut self, hooks: Option<Box<dyn ChangeHooks>>) {
        self.change_hooks = hooks;
    }

    /// Whether change/preupdate hooks are installed.
    #[must_use]
    pub fn has_change_hooks(&self) -> bool {
        self.change_hooks.is_some()
    }

    /// Installs (or removes) the host-registered SQL functions.
    pub fn set_dynamic_functions(&mut self, functions: Option<Box<dyn DynamicFunctions>>) {
        self.dynamic_functions = functions;
    }

    /// Installs (or removes) the auto-vacuum page-count callback.
    pub fn set_autovacuum_pages(&mut self, callback: Option<Box<dyn AutovacuumPages>>) {
        self.autovacuum_pages = callback;
    }

    /// Installs (or removes) the unknown-collation callback.
    pub fn set_collation_needed(&mut self, callback: Option<Box<dyn CollationNeeded>>) {
        self.collation_needed = callback;
    }

    /// The loops recorded since the last reset
    /// (`sqlite3_stmt_scanstatus`).
    #[must_use]
    pub fn scan_stats(&self) -> &[ScanStat] {
        &self.scan_stats
    }

    /// Clears the recorded loops (`sqlite3_stmt_scanstatus_reset`).
    pub fn reset_scan_stats(&mut self) {
        self.scan_stats.clear();
    }

    /// Records a completed loop, merging with an earlier loop of the same
    /// name and parent; returns its index.
    pub fn record_scan(&mut self, name: &str, parent: Option<usize>, visits: i64) -> usize {
        if let Some(index) = self
            .scan_stats
            .iter()
            .position(|stat| stat.name == name && stat.parent == parent)
        {
            self.scan_stats[index].n_visit += visits;
            return index;
        }
        let index = self.scan_stats.len();
        self.scan_stats.push(ScanStat {
            name: name.to_owned(),
            n_loop: 1,
            n_visit: visits,
            parent,
        });
        index
    }

    /// Resolves a collation name, asking the host for unknown ones.
    ///
    /// Returns None when the name is still unknown after the host callback,
    /// so the caller reports `no such collation sequence`.
    pub fn resolve_collation(&mut self, database: &str, name: &str) -> Option<Collation> {
        if let Some(collation) = Collation::from_name(name) {
            return Some(collation);
        }
        let callback = self.collation_needed.as_mut()?;
        callback.collation_needed(database, name);
        Collation::from_name(name)
    }

    /// Calls a host-registered function, if one matches.
    pub fn call_dynamic(&mut self, name: &str, args: &[Value]) -> Option<Result<Value>> {
        self.dynamic_functions
            .as_mut()
            .and_then(|functions| functions.call(name, args))
    }

    /// Reports one inserted, updated or deleted row to the host.
    ///
    /// Only rowid tables report changes, as SQLite documents; the database
    /// name is `main` for this pager.
    pub fn notify_update(&mut self, op: ChangeOp, table: &str, rowid: i64) {
        if let Some(hooks) = &mut self.change_hooks {
            hooks.update(op, "main", table, rowid);
        }
    }

    /// Whether the open transaction has written anything.
    ///
    /// SQLite only runs the commit hook for write transactions, so a
    /// read-only statement in autocommit mode must not fire it.
    fn has_writes(&self) -> bool {
        self.has_uncommitted_changes()
            || self
                .attached
                .iter()
                .any(|database| database.pager().has_writes())
    }

    /// Page-cache counters: hits, misses, writes, current pages and peak
    /// pages (`sqlite3_db_status`).
    #[must_use]
    pub fn cache_counters(&self) -> (i64, i64, i64, i64, i64) {
        (
            self.cache_hits,
            self.cache_misses,
            self.cache_writes,
            self.cache.len() as i64,
            self.cache_peak_pages,
        )
    }

    /// Resets the cumulative page-cache counters.
    pub fn reset_cache_counters(&mut self) {
        self.cache_hits = 0;
        self.cache_misses = 0;
        self.cache_writes = 0;
        self.cache_peak_pages = self.cache.len() as i64;
    }

    /// Bytes of schema metadata currently cached.
    #[must_use]
    pub fn schema_memory_used(&self) -> i64 {
        let mut total = 0i64;
        if let Some((_, entries)) = &self.schema_cache {
            for entry in entries.iter() {
                let sql = entry.sql.as_ref().map_or(0, String::len);
                total += (entry.kind.len()
                    + entry.name.len()
                    + entry.table_name.len()
                    + sql
                    + std::mem::size_of::<SchemaEntry>()) as i64;
            }
        }
        for definition in self.table_def_cache.values() {
            total += (definition
                .columns
                .iter()
                .map(|column| column.name.len())
                .sum::<usize>()
                + std::mem::size_of::<TableDef>()) as i64;
        }
        total
    }

    /// Database page size in bytes.
    #[must_use]
    pub fn page_size(&self) -> u32 {
        self.header.page_size
    }

    /// Deferred foreign key checks outstanding (`sqlite3_db_status`).
    #[must_use]
    pub fn deferred_foreign_keys(&self) -> usize {
        self.pending_foreign_keys
            .iter()
            .filter(|check| check.deferred)
            .count()
    }

    /// Sets the busy timeout used when waiting for file locks.
    ///
    /// `None` waits forever, `Some(Duration::ZERO)` fails immediately.
    pub fn set_lock_timeout(&mut self, timeout: Option<std::time::Duration>) {
        self.lock_config.set_busy_timeout(timeout);
    }

    /// The current database file lock level, numbered like SQLite's
    /// `SQLITE_LOCK_*` constants (`1` shared, `4` exclusive).
    #[must_use]
    pub fn lock_state(&self) -> i32 {
        match self.db_lock {
            FileLock::Shared => 1,
            FileLock::Exclusive => 4,
        }
    }

    /// Extends the database file to at least `size` bytes.
    ///
    /// Used by `sqlite3_file_control(SQLITE_FCNTL_SIZE_HINT)`: it is only a
    /// hint, so shrinking is not done (the file may hold committed pages).
    pub fn size_hint(&mut self, size: u64) -> Result<()> {
        let current = self.file.metadata()?.len();
        if size > current {
            self.file.set_len(size)?;
        }
        Ok(())
    }

    /// Flushes the database file to durable storage
    /// (`sqlite3_file_control(SQLITE_FCNTL_SYNC)`).
    pub fn sync_file(&self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    /// The OS file descriptor of the database file, when the platform has
    /// one (`sqlite3_file_control(SQLITE_FCNTL_FILE_POINTER)`).
    #[must_use]
    pub fn file_descriptor(&self) -> i32 {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            self.file.as_raw_fd()
        }
        #[cfg(not(unix))]
        {
            -1
        }
    }

    /// Writes every dirty page to the database file without committing.
    ///
    /// The rollback journal already holds the original pages, so a crash
    /// still rolls the transaction back. In WAL mode uncommitted pages are
    /// left in the cache: the log only becomes durable at commit, and
    /// committed data is already on disk.
    pub fn cache_flush(&mut self) -> Result<()> {
        for database in &mut self.attached {
            database.pager_mut().cache_flush()?;
        }
        if self.is_memory() || self.wal.is_some() || self.dirty.is_empty() {
            return Ok(());
        }
        let mut order: Vec<u32> = self.dirty.iter().copied().collect();
        order.sort_unstable();
        self.write_dirty_pages(&order)
    }

    /// Frames in the WAL and already checkpointed frames, when the
    /// connection uses a write-ahead log.
    #[must_use]
    pub fn wal_frames(&self) -> Option<(u32, u32)> {
        let wal = self.wal.as_ref()?;
        let backfilled = wal.index().map_or(0, super::wal::WalIndex::n_backfill);
        Some((wal.mx_frame(), backfilled))
    }

    /// Reports one about-to-change row to the host.
    ///
    /// `key1` is the initial rowid (undefined for inserts) and `key2` the
    /// final one (undefined for deletes).
    pub fn notify_preupdate(
        &mut self,
        op: ChangeOp,
        table: &str,
        key1: i64,
        key2: i64,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
    ) {
        let depth = self.trigger_stack.len() + self.foreign_key_depth;
        if let Some(hooks) = &mut self.change_hooks {
            hooks.preupdate(&PreupdateEvent {
                op,
                database: "main",
                table,
                key1,
                key2,
                depth,
                old,
                new,
            });
        }
    }

    /// Runs the commit hook; returns false when it converted the commit into
    /// a rollback.
    fn notify_commit(&mut self) -> bool {
        if !self.has_writes() {
            return true;
        }
        match &mut self.change_hooks {
            Some(hooks) => hooks.commit(),
            None => true,
        }
    }

    /// Runs the rollback hook after a transaction was rolled back.
    fn notify_rollback(&mut self) {
        if let Some(hooks) = &mut self.change_hooks {
            hooks.rollback();
        }
    }

    /// Opens an explicit transaction.
    pub fn begin(&mut self) -> Result<()> {
        if self.in_transaction {
            return Err(Error::Message(
                "cannot start a transaction within a transaction".to_owned(),
            ));
        }
        self.in_transaction = true;
        if self.is_memory() {
            self.push_memory_baseline();
        }
        self.begin_attached()?;
        self.begin_temp()?;
        Ok(())
    }

    /// Commits an explicit transaction.
    pub fn commit_transaction(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Err(Error::Message(
                "cannot commit - no transaction is active".to_owned(),
            ));
        }
        self.commit()?;
        self.in_transaction = false;
        self.reset_foreign_key_state();
        Ok(())
    }

    /// Discards all changes of the current transaction.
    pub fn rollback(&mut self) -> Result<()> {
        if !self.in_transaction {
            return Err(Error::Message(
                "cannot rollback - no transaction is active".to_owned(),
            ));
        }
        self.rollback_attached()?;
        self.rollback_temp()?;
        self.discard();
        let reset = self.reset_virtual_tables();
        self.in_transaction = false;
        self.reset_foreign_key_state();
        self.notify_rollback();
        reset
    }

    /// Resets the per-transaction foreign key state after a commit or
    /// rollback.
    fn reset_foreign_key_state(&mut self) {
        self.defer_foreign_keys = false;
        self.explicit_transaction = false;
        self.pending_foreign_keys.clear();
        // SQLite resets `PRAGMA writable_schema` when the transaction ends.
        self.settings.writable_schema = false;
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
            pending_text_encoding: self.pending_text_encoding,
        });
        self.savepoint_attached(name)?;
        self.savepoint_temp(name)?;
        Ok(())
    }

    /// Releases a savepoint and every savepoint nested inside it.
    ///
    /// Releasing the savepoint that started the transaction commits it.
    pub fn release(&mut self, name: &str) -> Result<()> {
        let position = self.find_savepoint(name)?;
        let started_transaction = self.savepoints[position].started_transaction;
        // An in-memory database keeps a hidden baseline savepoint, so the
        // list is not empty when the last user savepoint is released.
        let remaining = position;
        let no_user_savepoints_left = remaining == 0
            || (self.is_memory()
                && remaining == 1
                && self.savepoints[0].name == memory::MEMORY_BASELINE);
        let will_commit = no_user_savepoints_left && started_transaction;
        if will_commit {
            crate::exec::executor::check_commit_foreign_keys_for_commit(self)?;
        }
        self.release_attached(name)?;
        self.release_temp(name)?;
        self.savepoints.truncate(position);
        if will_commit {
            self.commit()?;
            self.in_transaction = false;
            self.reset_foreign_key_state();
        }
        Ok(())
    }

    /// Rolls back to a savepoint, keeping it usable.
    pub fn rollback_to(&mut self, name: &str) -> Result<()> {
        let position = self.find_savepoint(name)?;
        let (cache, dirty, db_size_pages, header, pending_foreign_keys, pending_text_encoding) = {
            let snapshot = &self.savepoints[position];
            (
                snapshot.cache.clone(),
                snapshot.dirty.clone(),
                snapshot.db_size_pages,
                snapshot.header.clone(),
                snapshot.pending_foreign_keys.clone(),
                snapshot.pending_text_encoding,
            )
        };
        self.cache = cache;
        self.reset_cache_ring();
        self.dirty = dirty;
        self.db_size_pages = db_size_pages;
        self.header = header;
        self.pending_foreign_keys = pending_foreign_keys;
        self.pending_text_encoding = pending_text_encoding;
        self.invalidate_schema_cache();
        self.savepoints.truncate(position + 1);
        self.rollback_to_attached(name)?;
        self.rollback_to_temp(name)?;
        self.reset_virtual_tables()
    }

    fn find_savepoint(&self, name: &str) -> Result<usize> {
        self.savepoints
            .iter()
            .rposition(|savepoint| {
                savepoint.name.eq_ignore_ascii_case(name)
                    && savepoint.name != memory::MEMORY_BASELINE
            })
            .ok_or_else(|| Error::Message(format!("no such savepoint: {name}")))
    }

    /// Throws away staged pages and any journal that has not reached the
    /// database file.
    fn discard(&mut self) {
        if self.is_memory() {
            self.memory_rollback();
            return;
        }
        self.cache.clear();
        self.reset_cache_ring();
        self.dirty.clear();
        self.savepoints.clear();
        self.pending_foreign_keys.clear();
        self.pending_text_encoding = None;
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
    ///
    /// A commit hook may veto the commit; it is then converted into a
    /// rollback, as SQLite documents, and an error is returned.
    pub fn commit(&mut self) -> Result<()> {
        if !self.notify_commit() {
            if self.in_transaction {
                self.rollback()?;
            } else {
                self.discard();
            }
            return Err(Error::Message("commit aborted by commit hook".to_owned()));
        }
        if !self.attached.is_empty() || self.temp.is_some() {
            return self.commit_multi();
        }
        self.commit_single()
    }

    /// Commits this database alone, without attached databases.
    fn commit_single(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Unsupported(
                "pager needs crash recovery; reopen the database",
            ));
        }
        if !self.writable {
            return Err(Error::Unsupported("committing a read-only database"));
        }
        // Auto-vacuum databases keep pointer maps in step with the b-tree and,
        // in full mode, truncate free pages before the commit is written.
        if !self.dirty.is_empty() && self.is_auto_vacuum() {
            self.auto_vacuum_commit()?;
        }
        if self.is_memory() {
            return self.memory_commit();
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

        let mut order: Vec<u32> = self.dirty.iter().copied().collect();
        order.sort_unstable();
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

        if let Err(err) = self.finish_journal() {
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
        const MAX_RUN: usize = 128;
        let page_size = u64::from(self.header.page_size);
        let mut i = 0;
        while i < order.len() {
            let mut run_end = i + 1;
            while run_end < order.len()
                && run_end - i < MAX_RUN
                && order[run_end] == order[run_end - 1] + 1
            {
                run_end += 1;
            }

            let start_page = order[i];
            let offset = u64::from(start_page - 1) * page_size;
            if run_end == i + 1 {
                let data = self
                    .cache
                    .get(&start_page)
                    .ok_or(Error::InvalidDatabase("dirty page missing from cache"))?;
                Self::write_file_at(&mut self.file, offset, data.as_slice())?;
            } else {
                self.write_contiguous_run_at(offset, order, i, run_end, MAX_RUN)?;
            }
            i = run_end;
        }

        self.file.sync_all()?;
        Ok(())
    }

    fn write_contiguous_run_at(
        &mut self,
        offset: u64,
        order: &[u32],
        start: usize,
        end: usize,
        max_run: usize,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            use std::io::{IoSlice, Write};

            let count = end - start;
            debug_assert!(count <= max_run);
            // Borrow page slices directly and write them with writev to avoid the
            // extra heap allocation and memcpy of a contiguous staging buffer.
            let mut slices: [&[u8]; 128] = [&[]; 128];
            debug_assert!(max_run <= slices.len());
            let file = &mut self.file;
            let cache = &self.cache;
            for (idx, &page_number) in order[start..end].iter().enumerate() {
                let data = cache
                    .get(&page_number)
                    .ok_or(Error::InvalidDatabase("dirty page missing from cache"))?;
                slices[idx] = data.as_slice();
            }

            file.seek(SeekFrom::Start(offset))?;
            let mut cur = 0usize;
            while cur < count {
                let mut iov: [IoSlice<'_>; 128] = [IoSlice::new(&[]); 128];
                let remaining_slices = count - cur;
                for (j, s) in slices[cur..count].iter().enumerate() {
                    iov[j] = IoSlice::new(s);
                }
                let n = match (&*file).write_vectored(&iov[..remaining_slices]) {
                    Ok(0) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WriteZero,
                            "failed to write whole page",
                        )
                        .into());
                    }
                    Ok(n) => n,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err.into()),
                };
                let mut remaining = n;
                while cur < count && remaining >= slices[cur].len() {
                    remaining -= slices[cur].len();
                    cur += 1;
                }
                if remaining > 0 && cur < count {
                    slices[cur] = &slices[cur][remaining..];
                }
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = max_run;
            let page_size = self.header.page_size as usize;
            let mut run_buf: Vec<u8> = Vec::with_capacity((end - start) * page_size);
            for &page_number in &order[start..end] {
                let data = self
                    .cache
                    .get(&page_number)
                    .ok_or(Error::InvalidDatabase("dirty page missing from cache"))?;
                run_buf.extend_from_slice(data.as_slice());
            }
            Self::write_file_at(&mut self.file, offset, &run_buf)
        }
    }

    fn write_file_at(file: &mut File, offset: u64, buf: &[u8]) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            let mut written = 0;
            while written < buf.len() {
                match file.write_at(&buf[written..], offset + written as u64) {
                    Ok(0) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::WriteZero,
                            "failed to write whole page",
                        )
                        .into());
                    }
                    Ok(n) => written += n,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(err.into()),
                }
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            use std::io::Write;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(buf)?;
            Ok(())
        }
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
        if let Some(encoding) = self.pending_text_encoding.take() {
            self.header.text_encoding = encoding;
            let code: u32 = match encoding {
                TextEncoding::Utf8 => 1,
                TextEncoding::Utf16Le => 2,
                TextEncoding::Utf16Be => 3,
            };
            page[56..60].copy_from_slice(&code.to_be_bytes());
        }
        // Largest root b-tree page and incremental-vacuum flag: the two
        // auto-vacuum header fields.
        page[52..56].copy_from_slice(&self.header.largest_root_btree.to_be_bytes());
        page[64..68].copy_from_slice(&self.header.incremental_vacuum.to_be_bytes());
        page[92..96].copy_from_slice(&change_counter.to_be_bytes());
        self.write_page(1, &page)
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
        let hidden = usize::from(
            self.is_memory()
                && self
                    .savepoints
                    .first()
                    .is_some_and(|savepoint| savepoint.name == memory::MEMORY_BASELINE),
        );
        self.savepoints.len() - hidden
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

    /// Enters one level of statement execution.
    pub fn enter_statement(&mut self) {
        self.statement_depth += 1;
    }

    /// Leaves one level of statement execution.
    ///
    /// Discards the statement's AUTOINCREMENT counters.
    pub fn leave_statement(&mut self) {
        self.statement_depth = self.statement_depth.saturating_sub(1);
        if self.statement_depth == 0 {
            self.autoinc.clear();
            self.autoinc_snapshot = None;
        }
    }

    /// Whether this is the outermost statement level.
    #[must_use]
    pub fn is_outermost_statement(&self) -> bool {
        self.statement_depth == 1
    }

    /// The AUTOINCREMENT counter kept for `table` during this statement.
    #[must_use]
    pub fn autoinc(&self, table: &str) -> Option<&AutoincEntry> {
        self.autoinc.iter().find(|entry| entry.table == table)
    }

    /// The mutable AUTOINCREMENT counter kept for `table`.
    pub fn autoinc_mut(&mut self, table: &str) -> Option<&mut AutoincEntry> {
        self.autoinc.iter_mut().find(|entry| entry.table == table)
    }

    /// Starts tracking AUTOINCREMENT for `table` during this statement.
    pub fn push_autoinc(&mut self, entry: AutoincEntry) {
        self.autoinc.push(entry);
    }

    /// Removes every AUTOINCREMENT counter, in creation order.
    pub fn take_autoinc(&mut self) -> Vec<AutoincEntry> {
        std::mem::take(&mut self.autoinc)
    }

    /// The `sqlite_sequence` rows captured when the statement started.
    #[must_use]
    pub fn autoinc_snapshot(&self) -> Option<&[AutoincEntry]> {
        self.autoinc_snapshot.as_deref()
    }

    /// Records the `sqlite_sequence` rows seen at statement start.
    pub fn set_autoinc_snapshot(&mut self, rows: Vec<AutoincEntry>) {
        self.autoinc_snapshot = Some(rows);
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
}
