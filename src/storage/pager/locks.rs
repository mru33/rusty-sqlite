//! Opening, locking and closing the database file.

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs::File,
    hash::BuildHasherDefault,
    io::Read,
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    error::{Error, Result},
    storage::{
        vfs::{FileLock, LockConfig, LockingMode, OpenFlags, StdVfs, Vfs},
        wal::{self, Wal},
    },
};

use super::{
    MAGIC, Pager,
    header::{Header, clamp_database_size, initialize_database, read_header},
    journal::{journal_is_hot, journal_path, recover_hot_journal},
    wal_index::prepare_wal_index,
};

/// Whether the database header on disk marks the file as WAL mode.
///
/// SQLite keeps the WAL flag in page 1 even when the `-wal` file is absent
/// (for example after the last connection checkpointed and removed it), so
/// the header is consulted as well as the log file's existence.
fn header_is_wal(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut bytes = [0u8; 100];
    if file.read_exact(&mut bytes).is_err() {
        return false;
    }
    if &bytes[0..16] != MAGIC {
        return false;
    }
    bytes[18] == 2 || bytes[19] == 2
}

impl Drop for Pager {
    fn drop(&mut self) {
        if self.writable && !self.started_writing {
            // Discard uncommitted work. If a commit was interrupted, keep
            // the journal so the next open rolls the database back.
            let _ = self.delete_journal();
        }
        if let Some(lock) = &self.wal_lock {
            let _ = StdVfs.unlock(lock);
        }
        let _ = StdVfs.unlock(&self.file);
    }
}

impl Pager {
    /// Opens a database read-only.
    ///
    /// Takes a shared file lock (or an exclusive one under
    /// [`LockingMode::Exclusive`]). A hot journal is refused: only a
    /// read-write connection can roll it back.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_config(path, LockConfig::default())
    }

    /// Opens a database read-only with an explicit lock configuration.
    ///
    /// The busy timeout applies while the file lock is acquired. A reader
    /// keeps a shared database lock for its whole lifetime: that excludes a
    /// checkpoint (which needs the exclusive lock) but not a WAL writer.
    pub fn open_with_config(path: impl AsRef<Path>, config: LockConfig) -> Result<Self> {
        if let Some(text) = path.as_ref().to_str()
            && let Some(spec) = super::attach::parse_uri(text)?
        {
            return match spec.mode {
                super::attach::UriMode::Memory => Self::open_memory(),
                _ => Self::open_plain_with_config(Path::new(&spec.path), config),
            };
        }
        Self::open_plain_with_config(path, config)
    }

    /// Opens a plain filesystem path read-only.
    #[allow(clippy::too_many_lines)]
    pub(super) fn open_plain_with_config(
        path: impl AsRef<Path>,
        config: LockConfig,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let vfs = StdVfs;
        let mut file = vfs.open(&path, OpenFlags::READ_ONLY)?;
        let level = match config.locking_mode() {
            LockingMode::Normal => FileLock::Shared,
            LockingMode::Exclusive => FileLock::Exclusive,
        };
        acquire_file_lock(vfs, &file, level, config)?;
        let journal = journal_path(&path);
        if journal_is_hot(&journal) {
            return Err(Error::Message(
                "attempt to write a readonly database".to_owned(),
            ));
        }

        let mut wal = Wal::read(&path, None)?;
        // A header that says WAL with no frames on disk (the log is absent or
        // empty) is still a WAL-mode database. A non-empty but unusable log
        // keeps the historical fallback to the main database.
        let header_wal = wal.is_none()
            && header_is_wal(&path)
            && match std::fs::metadata(wal::wal_path(&path)) {
                Ok(metadata) => metadata.len() == 0,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                Err(err) => return Err(err.into()),
            };
        let mut header = match wal.as_ref().and_then(|wal| wal.page(1)) {
            // The WAL's page 1 is authoritative: the main file may be
            // frozen at the last checkpoint.
            Some(page) => Header::parse(page)?,
            None => read_header(&mut file)?,
        };
        if header_wal {
            wal = Some(Wal::empty(header.page_size));
        }
        if let Some(wal) = &wal {
            if wal.page_size() != header.page_size {
                return Err(Error::InvalidDatabase(
                    "WAL page size does not match the database",
                ));
            }
            if wal.mx_frame() > 0 {
                // The WAL is authoritative for the database size.
                header.database_size_pages = wal.db_size();
            }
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
            cache: super::cache::PageMap::with_capacity_and_hasher(super::cache::PCACHE_INIT_PAGES, BuildHasherDefault::default()),
            cache_ring: VecDeque::new(),
            cache_ref: super::cache::PageMap::with_capacity_and_hasher(super::cache::PCACHE_INIT_PAGES, BuildHasherDefault::default()),
            cache_stamp,
            dirty: BTreeSet::new(),
            journal: None,
            original_pages: db_size_pages,
            db_size_pages,
            writable: false,
            db_lock: level,
            wal_lock: None,
            lock_config: config,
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
            autoinc: Vec::new(),
            statement_depth: 0,
            autoinc_snapshot: None,
            synchronous: 2,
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

    /// Opens a database for reading and writing, creating it if it is
    /// missing or empty.
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_or_create_with(path, super::default_page_size(), 0)
    }

    /// Opens a database for reading and writing, creating it with the given
    /// page size and reserved space if it is missing or empty.
    pub fn open_or_create_with(
        path: impl AsRef<Path>,
        page_size: u32,
        reserved_space: u8,
    ) -> Result<Self> {
        if let Some(text) = path.as_ref().to_str()
            && let Some(spec) = super::attach::parse_uri(text)?
        {
            let path = Path::new(&spec.path);
            if spec.mode == super::attach::UriMode::Memory {
                return Self::open_memory_with(page_size, reserved_space);
            }
            if spec.immutable {
                return Self::open_plain_with_config(path, LockConfig::default());
            }
            return match spec.mode {
                super::attach::UriMode::Memory => {
                    Err(Error::Message(
                        "internal error: unexpected memory-mode URI".to_owned(),
                    ))
                }
                super::attach::UriMode::ReadOnly => {
                    Self::open_plain_with_config(path, LockConfig::default())
                }
                super::attach::UriMode::ReadWrite => {
                    Self::open_rw_plain_with_config(path, LockConfig::default())
                }
                super::attach::UriMode::ReadWriteCreate => {
                    Self::open_or_create_plain_with(path, page_size, reserved_space)
                }
            };
        }
        Self::open_or_create_plain_with(path, page_size, reserved_space)
    }

    /// Opens a plain filesystem path for reading and writing, creating it with
    /// the given page size and reserved space if it is missing or empty.
    fn open_or_create_plain_with(
        path: impl AsRef<Path>,
        page_size: u32,
        reserved_space: u8,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        // A WAL can hold the whole database, including page 1.
        let wal_has_data = match std::fs::metadata(wal::wal_path(&path)) {
            Ok(metadata) => metadata.len() > 0,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(err.into()),
        };

        let vfs = StdVfs;
        match vfs.open(&path, OpenFlags::CREATE_NEW) {
            Ok(mut file) => {
                // We created the file: initialize it under the lock so a
                // second connection cannot race us.
                vfs.lock(&file, FileLock::Exclusive)?;
                if !wal_has_data {
                    initialize_database(&mut file, page_size, reserved_space)?;
                }
                vfs.unlock(&file)?;
                drop(file);
                Self::open_rw_plain_with_config(path, LockConfig::default())
            }
            Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                // An existing empty file (created by another tool) is
                // initialized too, under the lock.
                if !wal_has_data && std::fs::metadata(&path)?.len() == 0 {
                    let mut file = vfs.open(&path, OpenFlags::READ_WRITE)?;
                    vfs.lock(&file, FileLock::Exclusive)?;
                    if file.metadata()?.len() == 0 {
                        initialize_database(&mut file, page_size, reserved_space)?;
                    }
                    vfs.unlock(&file)?;
                }
                Self::open_rw_plain_with_config(path, LockConfig::default())
            }
            Err(err) => Err(err),
        }
    }

    /// Opens a database file for reading and writing.
    ///
    /// Rolls back a hot journal left by a previous crash before reading the
    /// header. When a write-ahead log exists, writes are appended to it and
    /// the main database is left alone (a checkpoint is the only operation
    /// that copies it back).
    pub fn open_rw(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_rw_with_config(path, LockConfig::default())
    }

    /// Opens a database file for reading and writing with an explicit lock
    /// configuration.
    ///
    /// In rollback-journal mode the connection holds an exclusive lock on the
    /// database file. In WAL mode it holds an exclusive lock on the WAL file
    /// (serializing writers) and only a shared lock on the database file, so
    /// readers in other processes keep running against their WAL snapshots.
    /// The locks are taken in that order, WAL first, so a writer waiting for
    /// the WAL never holds the database lock that a checkpoint needs.
    ///
    /// The busy timeout applies while each lock is acquired.
    #[allow(clippy::too_many_lines)]
    pub fn open_rw_with_config(path: impl AsRef<Path>, config: LockConfig) -> Result<Self> {
        if let Some(text) = path.as_ref().to_str()
            && let Some(spec) = super::attach::parse_uri(text)?
        {
            let path = Path::new(&spec.path);
            if spec.mode == super::attach::UriMode::Memory {
                return Self::open_memory();
            }
            if spec.immutable {
                return Self::open_plain_with_config(path, config);
            }
            return match spec.mode {
                super::attach::UriMode::Memory => {
                    Err(Error::Message(
                        "internal error: unexpected memory-mode URI".to_owned(),
                    ))
                }
                super::attach::UriMode::ReadOnly => Self::open_plain_with_config(path, config),
                super::attach::UriMode::ReadWrite => Self::open_rw_plain_with_config(path, config),
                super::attach::UriMode::ReadWriteCreate => {
                    Self::open_or_create_plain_with(path, super::default_page_size(), 0)
                }
            };
        }
        Self::open_rw_plain_with_config(path, config)
    }

    /// Opens a plain filesystem path for reading and writing.
    #[allow(clippy::too_many_lines)]
    pub(super) fn open_rw_plain_with_config(
        path: impl AsRef<Path>,
        config: LockConfig,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let has_wal = match std::fs::metadata(wal::wal_path(&path)) {
            Ok(_) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(err.into()),
        } || header_is_wal(&path);
        if has_wal {
            // A valid -shm owned by a foreign SQLite process must not be
            // claimed or written: the real WAL/shm lock protocol uses fcntl
            // byte ranges (not available without unsafe), so taking whole-file
            // locks here would not exclude a live sqlite3 writer. Allow
            // read-only access instead by opening without WAL writer locks and
            // rebuilding the WAL index in memory from WAL frames (process-local).
            let shm = wal::shm_path(&path);
            match std::fs::read(&shm) {
                Ok(bytes) if !bytes.is_empty() => {
                    let index = wal::WalIndex::from_bytes(0, &bytes);
                    if index
                        .header()
                        .is_some_and(|header| header.owner != wal::WALINDEX_OWNER_MAGIC)
                    {
                        return Self::open_plain_with_config(&path, config);
                    }
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }

        let vfs = StdVfs;
        // WAL first: only one writer may hold it, and a waiting writer must
        // not hold the database lock a checkpoint needs to upgrade.
        let wal_lock = if has_wal {
            let lock = vfs.open(&wal::wal_path(&path), OpenFlags::CREATE)?;
            acquire_file_lock(vfs, &lock, FileLock::Exclusive, config)?;
            Some(lock)
        } else {
            None
        };

        // WAL writers and readers only need SHARED on the database file:
        // the WAL, not the main file, is where writes land, and a checkpoint
        // is the only operation that needs EXCLUSIVE.
        let db_level = if has_wal && config.locking_mode() == LockingMode::Normal {
            FileLock::Shared
        } else {
            FileLock::Exclusive
        };
        let mut file = vfs.open(&path, OpenFlags::READ_WRITE)?;
        acquire_file_lock(vfs, &file, db_level, config)?;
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
        if let Some(log) = &mut wal {
            // A writer owns the WAL lock here, so the index can be adopted,
            // recovered or created without another writer racing it.
            prepare_wal_index(log, &path)?;
        }

        let db_size_pages = header.database_size_pages;
        let cache_stamp = Some((header.change_counter, header.schema_cookie));
        Ok(Self {
            file,
            path: Some(path),
            header,
            cache: super::cache::PageMap::with_capacity_and_hasher(super::cache::PCACHE_INIT_PAGES, BuildHasherDefault::default()),
            cache_ring: VecDeque::new(),
            cache_ref: super::cache::PageMap::with_capacity_and_hasher(super::cache::PCACHE_INIT_PAGES, BuildHasherDefault::default()),
            cache_stamp,
            dirty: BTreeSet::new(),
            journal: None,
            original_pages: db_size_pages,
            db_size_pages,
            writable: true,
            db_lock: db_level,
            wal_lock,
            lock_config: config,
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
            autoinc: Vec::new(),
            statement_depth: 0,
            autoinc_snapshot: None,
            synchronous: 2,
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
}

impl Pager {
    /// Upgrades the database lock to EXCLUSIVE for a checkpoint.
    ///
    /// A checkpoint writes the main database file, which readers may have
    /// open, so it needs the exclusive lock. The shared lock is dropped
    /// first (a failed `flock` upgrade is not guaranteed to keep it), then
    /// the exclusive lock is retried within the busy timeout. With no busy
    /// timeout configured the attempt is immediate, like SQLite's default,
    /// and reports `database is locked` when readers are active.
    ///
    /// This is only called while the WAL writer lock is held, so no other
    /// writer can slip in while the database lock is momentarily dropped.
    pub(super) fn begin_checkpoint(&mut self) -> Result<()> {
        if self.db_lock == FileLock::Exclusive {
            return Ok(());
        }
        StdVfs.unlock(&self.file)?;
        let mut config = self.lock_config;
        if config.busy_timeout().is_none() {
            config.set_busy_timeout(Some(Duration::ZERO));
        }
        match acquire_file_lock(StdVfs, &self.file, FileLock::Exclusive, config) {
            Ok(()) => {
                self.db_lock = FileLock::Exclusive;
                Ok(())
            }
            Err(err) => {
                // Readers are compatible with SHARED, so restoring it cannot
                // block behind the very holders that refused the upgrade.
                StdVfs.lock(&self.file, FileLock::Shared)?;
                self.db_lock = FileLock::Shared;
                Err(err)
            }
        }
    }

    /// Drops back to the connection's normal database lock after a
    /// checkpoint.
    pub(super) fn end_checkpoint(&mut self) -> Result<()> {
        if self.db_lock != FileLock::Exclusive
            || self.lock_config.locking_mode() == LockingMode::Exclusive
        {
            return Ok(());
        }
        StdVfs.unlock(&self.file)?;
        StdVfs.lock(&self.file, FileLock::Shared)?;
        self.db_lock = FileLock::Shared;
        Ok(())
    }
}

/// Takes a whole-file lock, retrying until the busy timeout expires.
///
/// With no busy timeout the historical pager behaviour is kept: the call
/// blocks until the lock is available. `Some(0)` fails immediately, and
/// `Some(timeout)` retries until the deadline.
fn acquire_file_lock(vfs: StdVfs, file: &File, level: FileLock, config: LockConfig) -> Result<()> {
    let deadline = config
        .busy_timeout()
        .and_then(|timeout| Instant::now().checked_add(timeout));
    loop {
        if vfs.try_lock(file, level)? {
            return Ok(());
        }
        let Some(deadline) = deadline else {
            vfs.lock(file, level)?;
            return Ok(());
        };
        let now = Instant::now();
        if now >= deadline {
            return Err(Error::Message("database is locked".to_owned()));
        }
        std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(5)));
    }
}
