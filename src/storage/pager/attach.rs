//! Attached databases: additional database files reached through the
//! connection that attached them.
//!
//! Every attached database is a full [`Pager`] of its own, so it keeps its
//! own header, page cache and rollback journal. A transaction started on the
//! connection's main pager is propagated to them, and a commit spanning more
//! than one rollback-journal database goes through a super-journal so the
//! whole transaction is atomic: while the super-journal exists recovery rolls
//! every database back, and deleting it is the commit point.

use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    error::{Error, Result},
    storage::vfs::LockConfig,
};

use super::{Pager, journal::sync_parent_directory};

/// An attached database, reached through the connection that attached it.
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

impl Pager {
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
        let in_transaction = self.in_transaction;
        let database = self.attached.get_mut(index)?;
        if in_transaction {
            database.pager.accessed_in_transaction = true;
        }
        Some(database.pager_mut())
    }

    /// The attached database at `index`.
    #[must_use]
    pub fn attached_ref(&self, index: usize) -> Option<&Pager> {
        self.attached.get(index).map(AttachedDatabase::pager)
    }

    /// The attached database named `name`.
    #[must_use]
    pub fn attached_named_mut(&mut self, name: &str) -> Option<&mut Pager> {
        let index = self.attached_index(name)?;
        self.attached_mut(index)
    }

    /// Marks this database as read or written during the current
    /// transaction, so DETACH refuses while the transaction is active.
    pub(crate) fn mark_accessed(&mut self) {
        self.accessed_in_transaction = true;
    }

    /// The database name this pager had in the user's connection.
    #[must_use]
    pub(crate) fn logical_name(&self) -> &str {
        &self.logical_name
    }

    /// The connection's logical database search order: TEMP first, then MAIN,
    /// then attached databases in attach order.
    #[must_use]
    pub(crate) fn connection_logical_order(&self) -> Vec<String> {
        if !self.logical_order.is_empty() {
            return self.logical_order.clone();
        }
        let mut order = vec!["temp".to_owned(), self.logical_name.clone()];
        for database in &self.attached {
            order.push(database.pager.logical_name.clone());
        }
        order
    }

    /// Records the connection's logical database search order while this
    /// pager is used as the active routed database.
    pub(crate) fn set_connection_logical_order(&mut self, order: Vec<String>) {
        self.logical_order = order;
    }

    /// The name this database has in the current pager's schema namespace,
    /// given the logical name used in SQL.
    #[must_use]
    pub(crate) fn schema_for_logical_name(&self, logical: &str) -> Option<String> {
        if logical.eq_ignore_ascii_case(&self.logical_name) {
            return Some("main".to_owned());
        }
        if logical.eq_ignore_ascii_case("temp") && self.temp.is_some() {
            return Some("temp".to_owned());
        }
        for database in &self.attached {
            if logical.eq_ignore_ascii_case(&database.pager.logical_name)
                || logical.eq_ignore_ascii_case(&database.name)
            {
                return Some(database.name.clone());
            }
        }
        None
    }

    /// Records the target database of a TEMP trigger stored in this pager.
    pub(crate) fn set_trigger_target(&mut self, trigger: &str, target: &str) {
        self.trigger_targets
            .insert(trigger.to_owned(), target.to_owned());
    }

    /// Forgets the target database of a dropped TEMP trigger.
    pub(crate) fn remove_trigger_target(&mut self, trigger: &str) {
        self.trigger_targets.remove(trigger);
    }

    /// The target database of a trigger stored in this pager's schema, when
    /// it is a TEMP trigger that was moved here from the connection's TEMP
    /// database.
    #[must_use]
    pub(crate) fn trigger_target(&self, trigger: &str) -> Option<String> {
        self.trigger_targets.get(trigger).cloned()
    }

    /// The target database of a TEMP trigger in this pager's TEMP schema.
    #[must_use]
    pub(crate) fn temp_trigger_target(&self, trigger: &str) -> Option<String> {
        let temp = self.temp.as_ref()?;
        temp.pager().trigger_targets.get(trigger).cloned()
    }

    /// Checks that `name` may be used for a new attached database.
    fn check_attach_name(&self, name: &str) -> Result<()> {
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
        Ok(())
    }

    /// Attaches the database file at `path`, opening it for reading and
    /// writing (creating it when it does not exist yet).
    ///
    /// A `file:` URI is understood: `mode=ro|rw|rwc|memory` picks the access
    /// mode and other query parameters are accepted (the ones this engine
    /// cannot honour, like `cache` and `immutable`, only affect sharing and
    /// locking, which the whole-file VFS already narrows).
    ///
    /// The name is checked the way SQLite checks it: `main` and `temp` are
    /// reserved, names are case-insensitive, and at most [`MAX_ATTACHED`]
    /// databases may be attached.
    pub fn attach(&mut self, name: &str, path: impl AsRef<Path>) -> Result<()> {
        self.check_attach_name(name)?;
        let original = path.as_ref().to_string_lossy().into_owned();
        let uri = parse_uri(&original)?;
        let is_uri = uri.is_some();
        let spec = match uri {
            Some(spec) => spec,
            None => UriSpec {
                path: original.clone(),
                mode: UriMode::ReadWriteCreate,
                immutable: false,
            },
        };
        if spec.mode == UriMode::Memory {
            return self.attach_memory(name);
        }
        let path = Path::new(&spec.path);
        // This pager locks its files for its whole lifetime with whole-file
        // advisory locks, which conflict even within one process. Attaching
        // the same file twice would deadlock, so refuse it instead.
        if self.shares_file(path) {
            return Err(Error::Message(format!(
                "database {} is already attached",
                path.display()
            )));
        }
        // SQLite's default busy timeout is zero: a locked attached database
        // fails immediately instead of hanging the connection.
        let mut config = LockConfig::default();
        config.set_busy_timeout(Some(Duration::ZERO));
        let opened = if spec.immutable {
            Pager::open_plain_with_config(path, config)
        } else {
            match spec.mode {
                UriMode::ReadOnly => Pager::open_plain_with_config(path, config),
                UriMode::ReadWrite => Pager::open_rw_plain_with_config(path, config),
                UriMode::ReadWriteCreate => {
                    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0) {
                        Pager::open_rw_plain_with_config(path, config)
                    } else {
                        Pager::open_or_create(path)
                    }
                }
                UriMode::Memory => unreachable!("handled above"),
            }
        };
        let pager = match opened {
            Ok(pager) => pager,
            // SQLite names the URI it could not open.
            Err(_) if is_uri => {
                return Err(Error::Message(format!(
                    "unable to open database: {original}"
                )));
            }
            Err(err) => return Err(err),
        };
        self.attach_pager(name, pager)
    }

    /// Attaches a private in-memory database under `name`, for
    /// `ATTACH ':memory:'` and `ATTACH ''`.
    pub fn attach_memory(&mut self, name: &str) -> Result<()> {
        self.check_attach_name(name)?;
        let pager = Pager::open_memory()?;
        self.attach_pager(name, pager)
    }

    /// Whether `path` names a file already used by this connection.
    fn shares_file(&self, path: &Path) -> bool {
        let same = |other: Option<&Path>| other.is_some_and(|other| same_path(other, path));
        same(self.path.as_deref())
            || self
                .attached
                .iter()
                .any(|database| same(database.pager.path.as_deref()))
    }

    /// Removes the attached database at `index`, returning its name and pager.
    ///
    /// Used when a statement routed to an attached database needs to lend the
    /// rest of the connection to that database for the duration of the
    /// statement.
    pub(crate) fn take_attached_database(&mut self, index: usize) -> Option<(String, Pager)> {
        if index >= self.attached.len() {
            return None;
        }
        let database = self.attached.remove(index);
        Some((database.name, database.pager))
    }

    /// Removes and returns every attached database, in attach order.
    pub(crate) fn take_all_attached_databases(&mut self) -> Vec<(String, Pager)> {
        std::mem::take(&mut self.attached)
            .into_iter()
            .map(|database| (database.name, database.pager))
            .collect()
    }

    /// Adds an already open pager to the attached list without name checks.
    pub(crate) fn push_attached_database(&mut self, name: String, pager: Pager) {
        self.attached.push(AttachedDatabase { name, pager });
    }

    /// Inserts an already open pager into the attached list at `index`.
    pub(crate) fn insert_attached_database(&mut self, index: usize, name: String, pager: Pager) {
        let index = index.min(self.attached.len());
        self.attached
            .insert(index, AttachedDatabase { name, pager });
    }

    /// Moves this pager's TEMP database to `target`.
    pub(crate) fn transfer_temp_to(&mut self, target: &mut Pager) {
        target.temp = self.temp.take();
        if let Some(temp) = &mut target.temp {
            "temp".clone_into(&mut temp.pager_mut().logical_name);
        }
    }

    /// Attaches an already opened pager under `name`.
    pub fn attach_pager(&mut self, name: &str, mut pager: Pager) -> Result<()> {
        self.check_attach_name(name)?;
        name.clone_into(&mut pager.logical_name);
        if !self.logical_order.is_empty() {
            self.logical_order.push(name.to_owned());
        }
        // A database attached inside a transaction joins it, and mirrors the
        // open savepoints so ROLLBACK TO can still reach it.
        if self.in_transaction {
            pager.begin()?;
            for savepoint in &self.savepoints {
                if savepoint.name != super::memory::MEMORY_BASELINE {
                    pager.savepoint(&savepoint.name)?;
                }
            }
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
        let Some(database) = self.attached.get_mut(index) else {
            return Err(Error::Message(format!("no such database: {name}")));
        };
        if database.pager.has_uncommitted_changes() || database.pager.accessed_in_transaction {
            return Err(Error::Message(format!("database {name} is locked")));
        }
        // Closing a WAL database checkpoints it, like SQLite's close does.
        if database.pager.wal.is_some() && !database.pager.in_transaction {
            let _ = database.pager.checkpoint();
        }
        self.attached.remove(index);
        if !self.logical_order.is_empty() {
            self.logical_order
                .retain(|database| !database.eq_ignore_ascii_case(name));
        }
        Ok(())
    }

    /// The rows of `PRAGMA database_list`: `(seq, name, file)`.
    ///
    /// Sequence 1 is reserved for the TEMP database, so attached databases
    /// start at 2 even when no temp database exists.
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
        // Sequence 1 is the TEMP database; it only appears once it exists,
        // and its file name is reported as empty (SQLite does the same).
        if self.temp.is_some() {
            rows.push((1, "temp".to_owned(), String::new()));
        }
        for (index, database) in self.attached.iter().enumerate() {
            rows.push((
                (index + 2) as i64,
                database.name.clone(),
                absolute(database.pager.path()),
            ));
        }
        rows
    }
}

/// How a URI filename asks the database to be opened.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum UriMode {
    ReadOnly,
    ReadWrite,
    ReadWriteCreate,
    Memory,
}

/// A decoded `file:` URI filename.
pub(crate) struct UriSpec {
    pub(crate) path: String,
    pub(crate) mode: UriMode,
    pub(crate) immutable: bool,
}

/// Parses a `file:` URI, or returns `None` for an ordinary filename.
///
/// SQLite ignores query parameters it does not know; `mode`, `cache` and
/// `vfs` are validated.
pub(crate) fn parse_uri(input: &str) -> Result<Option<UriSpec>> {
    let Some(rest) = input.strip_prefix("file:") else {
        return Ok(None);
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    let (before_query, query) = match rest.split_once('?') {
        Some((path, query)) => (path, query),
        None => (rest, ""),
    };
    // `file://host/path`: only an empty authority or `localhost` is allowed,
    // matching SQLite's Unix VFS.
    let raw_path = match before_query.strip_prefix("//") {
        Some(after) => {
            let (authority, path) = match after.find('/') {
                Some(slash) => (&after[..slash], &after[slash..]),
                None => (after, ""),
            };
            if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
                return Err(Error::Message(format!(
                    "invalid uri authority: {authority}"
                )));
            }
            path
        }
        None => before_query,
    };
    let mut path = percent_decode(raw_path);
    // SQLite paths are C strings: an encoded NUL ends the path.
    if let Some(nul) = path.find('\0') {
        path.truncate(nul);
    }
    let mut mode = UriMode::ReadWriteCreate;
    let mut immutable = false;
    for parameter in query.split('&').filter(|parameter| !parameter.is_empty()) {
        let (key, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        match key {
            "mode" => {
                mode = match value {
                    "ro" => UriMode::ReadOnly,
                    "rw" => UriMode::ReadWrite,
                    "rwc" => UriMode::ReadWriteCreate,
                    "memory" => UriMode::Memory,
                    other => {
                        return Err(Error::Message(format!("no such access mode: {other}")));
                    }
                };
            }
            "cache" => {
                if !matches!(value, "shared" | "private") {
                    return Err(Error::Message(format!("no such cache mode: {value}")));
                }
            }
            "immutable" => {
                immutable = if value.starts_with(|c: char| c.is_ascii_digit()) {
                    value.parse::<i64>().unwrap_or(0) != 0
                } else {
                    matches!(value.to_ascii_lowercase().as_str(), "on" | "yes" | "true")
                };
            }
            "vfs" if !matches!(value, "unix" | "unix-none" | "unix-dotfile" | "unix-excl") => {
                return Err(Error::Message(format!("no such vfs: {value}")));
            }
            _ => {}
        }
    }
    // An empty path is SQLite's temporary in-memory database, whatever mode
    // was requested. `file::memory:` names the same kind of private in-memory
    // database as the plain `:memory:` filename.
    if path.is_empty() || path.eq_ignore_ascii_case(":memory:") {
        mode = UriMode::Memory;
    }
    Ok(Some(UriSpec {
        path,
        mode,
        immutable,
    }))
}

/// Decodes `%XX` escapes in a URI path.
///
/// Malformed escapes are kept literally, like SQLite's URI decoder.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes
                .get(index + 1..index + 3)
                .and_then(|pair| std::str::from_utf8(pair).ok())
                .and_then(|pair| u8::from_str_radix(pair, 16).ok());
            if let Some(value) = hex {
                decoded.push(value);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Whether two paths name the same file, resolving symlinks when they exist.
fn same_path(left: &Path, right: &Path) -> bool {
    let resolve = |path: &Path| {
        std::fs::canonicalize(path)
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    resolve(left) == resolve(right)
}

impl Pager {
    /// Whether this database has staged pages or an open rollback journal.
    pub(super) fn has_pending_write(&self) -> bool {
        !self.dirty.is_empty() || self.journal.is_some()
    }

    /// Whether the uncommitted state differs from the last commit.
    ///
    /// An in-memory database keeps every page dirty for its whole life (the
    /// cache is the database), so its changes are detected by comparing with
    /// the baseline snapshot instead.
    pub fn has_uncommitted_changes(&self) -> bool {
        if self.journal.is_some() {
            return true;
        }
        if !self.is_memory() {
            return !self.dirty.is_empty();
        }
        let Some(baseline) = self.savepoints.first() else {
            return false;
        };
        baseline.db_size_pages != self.db_size_pages
            || baseline.cache.len() != self.cache.len()
            || baseline.cache.iter().any(|(page, data)| {
                self.cache
                    .get(page)
                    .is_none_or(|current| !current.is_same_page(data))
            })
    }

    /// Whether this database needs the rollback-journal commit protocol.
    fn uses_rollback_journal_commit(&self) -> bool {
        self.has_pending_write() && !self.is_memory() && self.wal.is_none()
    }

    /// Starts a transaction on every attached database.
    pub(super) fn begin_attached(&mut self) -> Result<()> {
        for database in &mut self.attached {
            if !database.pager.in_transaction {
                database.pager.begin()?;
            }
        }
        Ok(())
    }

    /// Mirrors a savepoint onto every attached database.
    pub(super) fn savepoint_attached(&mut self, name: &str) -> Result<()> {
        for database in &mut self.attached {
            database.pager.savepoint(name)?;
        }
        Ok(())
    }

    /// Releases a savepoint on every attached database that has it.
    pub(super) fn release_attached(&mut self, name: &str) -> Result<()> {
        for database in &mut self.attached {
            if database.pager.find_savepoint(name).is_ok() {
                database.pager.release(name)?;
            }
        }
        Ok(())
    }

    /// Rolls every attached database back to a savepoint.
    pub(super) fn rollback_to_attached(&mut self, name: &str) -> Result<()> {
        for database in &mut self.attached {
            if database.pager.find_savepoint(name).is_ok() {
                database.pager.rollback_to(name)?;
            }
        }
        Ok(())
    }

    /// Discards the transactions of every attached database.
    pub(super) fn rollback_attached(&mut self) -> Result<()> {
        for database in &mut self.attached {
            if database.pager.in_transaction {
                database.pager.rollback()?;
            } else if database.pager.has_pending_write() {
                database.pager.discard();
            }
            database.pager.accessed_in_transaction = false;
        }
        Ok(())
    }

    /// Commits the main database and every attached database atomically
    /// (through a super-journal when more than one rollback-journal database
    /// is written).
    pub(super) fn commit_multi(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(Error::Unsupported(
                "pager needs crash recovery; reopen the database",
            ));
        }
        let main_simple = self.is_memory() || self.wal.is_some();
        let main_participates = !main_simple && self.has_pending_write();

        // Phase one: make every rollback journal durable before any database
        // page is written.
        let mut journals = Vec::new();
        if main_participates {
            prepare_journal_commit(self)?;
            if let Some(path) = self.journal_path_of() {
                journals.push(path);
            }
        }
        for database in &mut self.attached {
            if database.pager.uses_rollback_journal_commit() {
                prepare_journal_commit(&mut database.pager)?;
                if let Some(path) = database.pager.journal_path_of() {
                    journals.push(path);
                }
            }
        }

        // The super-journal lists every journal of the transaction. While it
        // exists a crash rolls all databases back; deleting it commits.
        let super_path = if journals.len() >= 2 {
            self.create_super_journal(&journals)?
        } else {
            None
        };
        if let Some(super_path) = &super_path {
            let name = super_path.to_string_lossy().into_owned();
            if main_participates {
                self.append_super_journal(&name)?;
            }
            for database in &mut self.attached {
                if database.pager.uses_rollback_journal_commit() {
                    database.pager.append_super_journal(&name)?;
                }
            }
        }

        if main_participates {
            write_participant(self)?;
        }
        for database in &mut self.attached {
            if database.pager.uses_rollback_journal_commit() {
                write_participant(&mut database.pager)?;
            }
        }

        if let Some(super_path) = &super_path {
            std::fs::remove_file(super_path)?;
            sync_parent_directory(super_path);
        }

        if main_participates {
            finish_participant(self)?;
        }
        for database in &mut self.attached {
            if database.pager.uses_rollback_journal_commit() {
                finish_participant(&mut database.pager)?;
            }
        }

        // In-memory and WAL databases are committed outside the super-journal,
        // exactly as SQLite excludes TEMP and WAL from it.
        if main_simple {
            self.commit_single()?;
        }
        for database in &mut self.attached {
            if (database.pager.is_memory() || database.pager.wal.is_some())
                && database.pager.has_uncommitted_changes()
            {
                database.pager.commit_single()?;
            }
        }

        // TEMP is excluded from the super-journal, so it commits on its own.
        self.commit_temp()?;

        // The transaction is over for every attached database.
        for database in &mut self.attached {
            let pager = &mut database.pager;
            pager.savepoints.clear();
            pager.in_transaction = false;
            pager.original_pages = pager.db_size_pages;
        }
        if !main_participates && !main_simple {
            self.savepoints.clear();
        }
        for database in &mut self.attached {
            database.pager.accessed_in_transaction = false;
        }
        Ok(())
    }

    /// Creates the super-journal listing `journals`, returning its path.
    ///
    /// The name ends in `-mj` plus hex digits and a `9`, the pattern SQLite
    /// recognises as a super-journal. `None` means the main database has no
    /// file name (an in-memory or temporary main database), where SQLite also
    /// gives up on atomic multi-file commit.
    fn create_super_journal(&self, journals: &[PathBuf]) -> Result<Option<PathBuf>> {
        let Some(main_path) = &self.path else {
            return Ok(None);
        };
        let main_path = std::path::absolute(main_path)?;
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64)
            ^ u64::from(std::process::id());
        for attempt in 0..100u32 {
            let random = seed.wrapping_add(u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let name = format!(
                "{}-mj{:06X}9{:02X}",
                main_path.display(),
                ((random >> 8) & 0x00ff_ffff) as u32,
                (random & 0xff) as u32
            );
            let path = PathBuf::from(name);
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    for journal in journals {
                        let journal = std::path::absolute(journal)?;
                        file.write_all(journal.as_os_str().as_encoded_bytes())?;
                        file.write_all(&[0])?;
                    }
                    file.sync_all()?;
                    sync_parent_directory(&path);
                    return Ok(Some(path));
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
        Err(Error::Message(
            "unable to create a super-journal file".to_owned(),
        ))
    }
}

/// Writes the journal header's record count, syncs the journal and makes its
/// directory entry durable.
fn prepare_journal_commit(pager: &mut Pager) -> Result<()> {
    if pager.poisoned {
        return Err(Error::Unsupported(
            "pager needs crash recovery; reopen the database",
        ));
    }
    if !pager.writable {
        return Err(Error::Message(
            "attempt to write a readonly database".to_owned(),
        ));
    }
    if !pager.dirty.is_empty() && pager.is_auto_vacuum() {
        pager.auto_vacuum_commit()?;
    }
    pager.update_header_page()?;
    pager.sync_journal_count()?;
    if let Some(path) = &pager.path {
        sync_parent_directory(path);
    }
    Ok(())
}

/// Writes every staged page of one database and syncs it.
fn write_participant(pager: &mut Pager) -> Result<()> {
    let order: Vec<u32> = pager.dirty.iter().copied().collect();
    pager.started_writing = true;
    if let Err(err) = pager.write_dirty_pages(&order) {
        pager.poisoned = true;
        return Err(err);
    }
    if pager.db_size_pages < pager.original_pages {
        let size = u64::from(pager.db_size_pages) * u64::from(pager.header.page_size);
        if let Err(err) = pager
            .file
            .set_len(size)
            .and_then(|()| pager.file.sync_all())
        {
            pager.poisoned = true;
            return Err(err.into());
        }
    }
    Ok(())
}

/// Deletes one database's journal after its pages are durable.
fn finish_participant(pager: &mut Pager) -> Result<()> {
    pager.delete_journal()?;
    if let Some(path) = &pager.path {
        sync_parent_directory(path);
    }
    pager.dirty.clear();
    pager.savepoints.clear();
    pager.started_writing = false;
    pager.original_pages = pager.db_size_pages;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        time::{SystemTime, UNIX_EPOCH},
    };

    use crate::{exec::executor, storage::record::Value};

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusty-sqlite-super-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Main and aux databases with one table each, attached and inside a
    /// transaction that has written one row to each.
    fn pending_transaction(dir: &Path) -> (Pager, PathBuf, PathBuf) {
        let main = dir.join("main.db");
        let aux = dir.join("aux.db");
        {
            let mut seed = Pager::open_or_create(&main).unwrap();
            executor::execute(&mut seed, "CREATE TABLE m(x)").unwrap();
            let mut other = Pager::open_or_create(&aux).unwrap();
            executor::execute(&mut other, "CREATE TABLE a(y)").unwrap();
        }
        let mut pager = Pager::open_or_create(&main).unwrap();
        executor::execute(&mut pager, &format!("ATTACH '{}' AS aux", aux.display())).unwrap();
        executor::execute(&mut pager, "BEGIN").unwrap();
        executor::execute(&mut pager, "INSERT INTO m VALUES (1)").unwrap();
        executor::execute(&mut pager, "INSERT INTO aux.a VALUES (2)").unwrap();
        (pager, main, aux)
    }

    /// Runs the phase-one part of a multi-database commit, returning the
    /// super-journal path.
    fn phase_one(pager: &mut Pager) -> PathBuf {
        prepare_journal_commit(pager).unwrap();
        prepare_journal_commit(pager.attached_mut(0).unwrap()).unwrap();
        let journals = vec![
            pager.journal_path_of().unwrap(),
            pager.attached_ref(0).unwrap().journal_path_of().unwrap(),
        ];
        let super_path = pager.create_super_journal(&journals).unwrap().unwrap();
        let name = super_path.to_string_lossy().into_owned();
        pager.append_super_journal(&name).unwrap();
        pager
            .attached_mut(0)
            .unwrap()
            .append_super_journal(&name)
            .unwrap();
        super_path
    }

    /// Leaves the journals behind, as a killed process would.
    fn crash(pager: Pager) {
        let mut pager = pager;
        pager.started_writing = true;
        pager.attached_mut(0).unwrap().started_writing = true;
        drop(pager);
    }

    #[test]
    fn hot_super_journal_rolls_every_database_back() {
        let dir = temp_dir("rollback");
        let (mut pager, main, aux) = pending_transaction(&dir);
        let super_path = phase_one(&mut pager);
        // The first database reaches disk, the second never does: a crash
        // between the two writes.
        write_participant(&mut pager).unwrap();
        crash(pager);
        assert!(super_path.exists());

        let mut reopened = Pager::open_rw(&main).unwrap();
        let rows = executor::execute(&mut reopened, "SELECT x FROM m")
            .unwrap()
            .rows;
        assert!(rows.is_empty(), "main was not rolled back: {rows:?}");
        // Recovery consumed the super-journal and every listed journal.
        assert!(!super_path.exists());
        drop(reopened);

        let mut other = Pager::open_rw(&aux).unwrap();
        let rows = executor::execute(&mut other, "SELECT y FROM a")
            .unwrap()
            .rows;
        assert!(rows.is_empty(), "aux was not rolled back: {rows:?}");
        drop(other);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_deleted_super_journal_means_the_transaction_committed() {
        let dir = temp_dir("commit");
        let (mut pager, main, aux) = pending_transaction(&dir);
        let super_path = phase_one(&mut pager);
        write_participant(&mut pager).unwrap();
        write_participant(pager.attached_mut(0).unwrap()).unwrap();
        // Deleting the super-journal is the commit point; a crash before the
        // individual journals are removed leaves them cold.
        std::fs::remove_file(&super_path).unwrap();
        crash(pager);
        assert!(!super_path.exists());

        let mut reopened = Pager::open_rw(&main).unwrap();
        let rows = executor::execute(&mut reopened, "SELECT x FROM m")
            .unwrap()
            .rows;
        assert_eq!(rows, vec![vec![Value::Integer(1)]]);
        drop(reopened);

        let mut other = Pager::open_rw(&aux).unwrap();
        let rows = executor::execute(&mut other, "SELECT y FROM a")
            .unwrap()
            .rows;
        assert_eq!(rows, vec![vec![Value::Integer(2)]]);
        drop(other);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
