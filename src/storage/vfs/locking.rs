//! SQLite's database locking states, coordinated in process with safe
//! primitives.
//!
//! SQLite moves a connection through five lock states on one database file:
//!
//! | State | Meaning |
//! | --- | --- |
//! | `NONE` | No lock; the connection is not using the file. |
//! | `SHARED` | Reading. Many connections may hold it. |
//! | `RESERVED` | One connection intends to write. Still compatible with `SHARED` readers, but only one `RESERVED` holder exists. |
//! | `PENDING` | The writer wants to commit. New `SHARED` locks are refused while existing readers may finish. |
//! | `EXCLUSIVE` | Writing. No other connection holds any lock. |
//!
//! # Byte-range interoperability
//!
//! The reference `sqlite3` implements these states as byte-range locks at
//! fixed offsets of the database file (`PENDING_BYTE`, `RESERVED_BYTE`, and
//! the shared/exclusive region). Rust's standard library only exposes
//! *whole-file* advisory locks, and only two of them (`SHARED` and
//! `EXCLUSIVE`). Matching SQLite's byte ranges would require either `unsafe`
//! FFI to `fcntl`/`LockFileEx` or a third-party crate, both ruled out by this
//! project's `unsafe_code = "forbid"` and zero-dependency policy.
//!
//! The best safe fallback is therefore split in two:
//!
//! * **Cross-process** safety uses the whole-file locks from
//!   [`StdVfs`](super::StdVfs). That interoperates with other processes that
//!   also take whole-file locks, but *not* with the byte-range protocol of a
//!   real `sqlite3` process. Mixing rusty-sqlite and `sqlite3` on the same
//!   file is therefore **not** guaranteed safe.
//! * **In process** the full five-state machine below is enforced for every
//!   [`LockManager`] on the same canonical path, using a `Mutex`/`Condvar`
//!   registry. This gives SQLite-compatible upgrade/downgrade and busy
//!   handling between connections of this engine in one process.
//!
//! # Multi-process WAL
//!
//! The pager gains the granularity it can from separate files. A WAL writer
//! holds an exclusive whole-file lock on the `-wal` file for its lifetime,
//! while every connection (reader or writer) holds a shared lock on the
//! database file. Readers therefore keep working from their snapshots while
//! one writer appends. A checkpoint is the only WAL operation that writes the
//! main database, so it upgrades to an exclusive database lock and reports
//! `database is locked` while readers are open.
//!
//! The `-shm` WAL index is read under a shared and written under an exclusive
//! whole-file lock on the `-shm` file itself. Our index headers carry an
//! ownership marker whose checksum SQLite will reject, so a `sqlite3` process
//! does not trust them; a mismatched index without the marker is refused
//! rather than repaired because it may be a live SQLite index.
//!
//! # Policy
//!
//! The project keeps the safe whole-file fallback: in-process coordination is
//! SQLite-compatible, cross-process coordination is whole-file only, and
//! mixing rusty-sqlite with `sqlite3` on the same file is **unsupported**.
//! True byte-range interoperability requires either an audited `unsafe` VFS
//! (FFI to `fcntl`/`LockFileEx`) or a third-party crate, plus SQLite's exact
//! shared-memory locking protocol. Until the project explicitly relaxes its
//! `unsafe`/zero-dependency rules, this limitation is deliberate, not a
//! missing implementation.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::error::{Error, Result};

use super::{OpenFlags, StdVfs, Vfs};

/// A connection's lock state on one database file, in SQLite's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LockState {
    /// No lock held.
    None,
    /// Reading; compatible with other readers.
    Shared,
    /// Intending to write; still compatible with readers.
    Reserved,
    /// Waiting to commit; blocks new readers.
    Pending,
    /// Writing; excludes everyone else.
    Exclusive,
}

impl LockState {
    /// The SQLite name of the state.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::Shared => "SHARED",
            Self::Reserved => "RESERVED",
            Self::Pending => "PENDING",
            Self::Exclusive => "EXCLUSIVE",
        }
    }

    /// The next state on the way up to `target`, if `target` is higher.
    #[must_use]
    pub const fn next_toward(self, target: Self) -> Option<Self> {
        if (self as u8) < (target as u8) {
            Some(match self {
                Self::None => Self::Shared,
                Self::Shared => Self::Reserved,
                Self::Reserved => Self::Pending,
                Self::Pending | Self::Exclusive => Self::Exclusive,
            })
        } else {
            None
        }
    }
}

/// `PRAGMA locking_mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LockingMode {
    /// Locks are dropped (down to `SHARED`) at the end of a transaction.
    #[default]
    Normal,
    /// The connection keeps its locks until it closes.
    Exclusive,
}

/// `PRAGMA locking_mode` and `PRAGMA busy_timeout` for one connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LockConfig {
    locking_mode: LockingMode,
    busy_timeout: Option<Duration>,
}

impl LockConfig {
    /// The current locking mode.
    #[must_use]
    pub const fn locking_mode(self) -> LockingMode {
        self.locking_mode
    }

    /// Sets the locking mode.
    pub const fn set_locking_mode(&mut self, mode: LockingMode) {
        self.locking_mode = mode;
    }

    /// The busy timeout; `None` means wait forever for a file lock and
    /// `Some(Duration::ZERO)` means fail immediately when it is unavailable.
    #[must_use]
    pub const fn busy_timeout(self) -> Option<Duration> {
        self.busy_timeout
    }

    /// Sets the busy timeout; `None` waits forever.
    pub const fn set_busy_timeout(&mut self, timeout: Option<Duration>) {
        self.busy_timeout = timeout;
    }

    /// The busy timeout in milliseconds, as `PRAGMA busy_timeout` reports it.
    #[must_use]
    pub fn busy_timeout_millis(self) -> u64 {
        self.busy_timeout.map_or(0, |timeout| {
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
        })
    }

    /// Sets the busy timeout in milliseconds, like `PRAGMA busy_timeout`.
    ///
    /// `0` means "do not wait" and is stored as `Some(Duration::ZERO)`, which
    /// is different from [`Self::set_busy_timeout`] with `None` (wait forever).
    pub fn set_busy_timeout_millis(&mut self, millis: u64) {
        self.busy_timeout = Some(Duration::from_millis(millis));
    }

    /// Applies this configuration to `manager` in one call.
    pub fn apply_to(self, manager: &mut LockManager) {
        manager.apply_config(self);
    }
}

/// Process-wide in-process lock registry: one entry per canonical path.
#[derive(Default)]
struct LockRegistry {
    paths: HashMap<PathBuf, PathState>,
}

/// The SQLite lock bookkeeping for one database path.
#[derive(Default)]
struct PathState {
    readers: HashSet<u64>,
    reserved: Option<u64>,
    pending: Option<u64>,
    exclusive: Option<u64>,
}

impl PathState {
    fn can_acquire(&self, id: u64, target: LockState) -> bool {
        match target {
            LockState::None => true,
            LockState::Shared => self.pending.is_none() && self.exclusive.is_none(),
            LockState::Reserved => {
                self.readers.contains(&id)
                    && self.reserved.is_none_or(|holder| holder == id)
                    && self.pending.is_none_or(|holder| holder == id)
                    && self.exclusive.is_none()
            }
            LockState::Pending => {
                self.readers.contains(&id)
                    && self.reserved.is_none_or(|holder| holder == id)
                    && self.pending.is_none_or(|holder| holder == id)
                    && self.exclusive.is_none_or(|holder| holder == id)
            }
            LockState::Exclusive => {
                self.readers.iter().all(|reader| *reader == id)
                    && self.pending.is_none_or(|holder| holder == id)
                    && self.exclusive.is_none_or(|holder| holder == id)
            }
        }
    }

    fn apply(&mut self, id: u64, target: LockState) {
        match target {
            LockState::None => self.release(id),
            LockState::Shared => {
                self.readers.insert(id);
            }
            LockState::Reserved => {
                self.readers.insert(id);
                self.reserved = Some(id);
            }
            LockState::Pending => {
                self.readers.insert(id);
                self.reserved = Some(id);
                self.pending = Some(id);
            }
            LockState::Exclusive => {
                self.readers.insert(id);
                self.reserved = Some(id);
                self.pending = Some(id);
                self.exclusive = Some(id);
            }
        }
    }

    fn downgrade(&mut self, id: u64, target: LockState) {
        if target == LockState::None {
            self.release(id);
            return;
        }
        self.readers.insert(id);
        if target < LockState::Reserved && self.reserved == Some(id) {
            self.reserved = None;
        }
        if target < LockState::Pending && self.pending == Some(id) {
            self.pending = None;
        }
        if target < LockState::Exclusive && self.exclusive == Some(id) {
            self.exclusive = None;
        }
    }

    fn release(&mut self, id: u64) {
        self.readers.remove(&id);
        if self.reserved == Some(id) {
            self.reserved = None;
        }
        if self.pending == Some(id) {
            self.pending = None;
        }
        if self.exclusive == Some(id) {
            self.exclusive = None;
        }
    }

    fn is_empty(&self) -> bool {
        self.readers.is_empty()
            && self.reserved.is_none()
            && self.pending.is_none()
            && self.exclusive.is_none()
    }
}

/// The process-wide registry plus the condition variable waiters sleep on.
struct LockWaiter {
    registry: Mutex<LockRegistry>,
    wake: Condvar,
}

fn registry() -> &'static LockWaiter {
    static REGISTRY: OnceLock<LockWaiter> = OnceLock::new();
    REGISTRY.get_or_init(|| LockWaiter {
        registry: Mutex::new(LockRegistry::default()),
        wake: Condvar::new(),
    })
}

fn lock_registry(waiter: &LockWaiter) -> MutexGuard<'_, LockRegistry> {
    waiter
        .registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn locked_error() -> Error {
    Error::Message("database is locked".to_owned())
}

/// One connection's in-process lock on a database file.
///
/// [`LockManager`]s on the same canonical path contend through the SQLite
/// state machine; the file handle keeps the path anchored for the lifetime of
/// the manager. See the module documentation for the cross-process limit.
pub struct LockManager {
    id: u64,
    path: PathBuf,
    file: File,
    state: LockState,
    config: LockConfig,
}

impl LockManager {
    /// Opens (creating if needed) the database file and joins the lock
    /// registry for its canonical path.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = StdVfs.open(path, OpenFlags::CREATE)?;
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        Ok(Self {
            id: next_id(),
            path: key,
            file,
            state: LockState::None,
            config: LockConfig::default(),
        })
    }

    /// The canonical path this manager locks.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The current lock state.
    #[must_use]
    pub fn state(&self) -> LockState {
        self.state
    }

    /// The underlying file handle.
    #[must_use]
    pub fn file(&self) -> &File {
        &self.file
    }

    /// The current lock configuration.
    #[must_use]
    pub fn config(&self) -> LockConfig {
        self.config
    }

    /// Replaces the whole lock configuration without touching the current
    /// lock state.
    ///
    /// This is the one-line hook a pager uses after `PRAGMA busy_timeout` or
    /// `PRAGMA locking_mode` changes, so both settings persist after open.
    pub fn apply_config(&mut self, config: LockConfig) {
        self.config = config;
    }

    /// Sets the busy timeout for later acquisitions.
    pub fn set_busy_timeout(&mut self, timeout: Option<Duration>) {
        self.config.set_busy_timeout(timeout);
    }

    /// The busy timeout for later acquisitions.
    #[must_use]
    pub fn busy_timeout(&self) -> Option<Duration> {
        self.config.busy_timeout()
    }

    /// Sets the busy timeout in milliseconds (`PRAGMA busy_timeout`).
    pub fn set_busy_timeout_millis(&mut self, millis: u64) {
        self.config.set_busy_timeout_millis(millis);
    }

    /// The busy timeout in milliseconds (`PRAGMA busy_timeout`).
    #[must_use]
    pub fn busy_timeout_millis(&self) -> u64 {
        self.config.busy_timeout_millis()
    }

    /// Sets `PRAGMA locking_mode`.
    pub fn set_locking_mode(&mut self, mode: LockingMode) {
        self.config.set_locking_mode(mode);
    }

    /// `PRAGMA locking_mode`.
    #[must_use]
    pub fn locking_mode(&self) -> LockingMode {
        self.config.locking_mode()
    }

    /// Acquires `target`, stepping through the intermediate states.
    ///
    /// When the lock is unavailable this honours the busy timeout: `None`
    /// waits until the lock is free, while `Some(timeout)` gives up after it
    /// with a `database is locked` error. The deadline is computed once for
    /// the whole upgrade, so walking through intermediate states cannot reset
    /// the budget. A failed upgrade drops back to the state it started from,
    /// so a timeout never leaves `PENDING` (or any other intermediate state)
    /// held.
    pub fn acquire(&mut self, target: LockState) -> Result<()> {
        let deadline = self
            .config
            .busy_timeout()
            .and_then(|timeout| Instant::now().checked_add(timeout));
        let start = self.state;
        while self.state != target {
            let next = self.state.next_toward(target).ok_or_else(|| {
                Error::Message(format!(
                    "cannot change lock state from {} to {}; downgrade instead",
                    self.state.name(),
                    target.name()
                ))
            })?;
            if let Err(err) = self.acquire_step(next, deadline) {
                self.downgrade(start)?;
                return Err(err);
            }
        }
        Ok(())
    }

    /// Tries to acquire `target` without waiting.
    ///
    /// Returns `false` when a state on the way is held elsewhere; the manager
    /// is left at the state it started from.
    pub fn try_acquire(&mut self, target: LockState) -> Result<bool> {
        let start = self.state;
        while self.state != target {
            let next = self.state.next_toward(target).ok_or_else(|| {
                Error::Message(format!(
                    "cannot change lock state from {} to {}; downgrade instead",
                    self.state.name(),
                    target.name()
                ))
            })?;
            let waiter = registry();
            let mut registry = lock_registry(waiter);
            if !try_take(&mut registry, &self.path, self.id, next) {
                drop(registry);
                self.downgrade(start)?;
                return Ok(false);
            }
            self.state = next;
            waiter.wake.notify_all();
        }
        Ok(true)
    }

    fn acquire_step(&mut self, target: LockState, deadline: Option<Instant>) -> Result<()> {
        let waiter = registry();
        let mut guard = lock_registry(waiter);
        loop {
            if try_take(&mut guard, &self.path, self.id, target) {
                self.state = target;
                waiter.wake.notify_all();
                return Ok(());
            }
            let Some(deadline) = deadline else {
                // No busy timeout: wait for the lock, matching the whole-file
                // lock behaviour this engine had before.
                guard = waiter
                    .wake
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let now = Instant::now();
            if now >= deadline {
                return Err(locked_error());
            }
            let (next, _) = waiter
                .wake
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
    }

    /// Drops locks down to `target`, which must not be higher than the
    /// current state.
    pub fn downgrade(&mut self, target: LockState) -> Result<()> {
        if target > self.state {
            return Err(Error::Message(format!(
                "cannot downgrade lock state from {} to {}",
                self.state.name(),
                target.name()
            )));
        }
        if target == self.state {
            return Ok(());
        }
        let waiter = registry();
        {
            let mut registry = lock_registry(waiter);
            if let Some(entry) = registry.paths.get_mut(&self.path) {
                entry.downgrade(self.id, target);
                if entry.is_empty() {
                    registry.paths.remove(&self.path);
                }
            }
            waiter.wake.notify_all();
        }
        self.state = target;
        Ok(())
    }

    /// Releases every lock.
    pub fn release(&mut self) -> Result<()> {
        self.downgrade(LockState::None)
    }

    /// End of a transaction: in normal mode locks drop back to `SHARED`, in
    /// exclusive locking mode they are kept until the connection closes.
    pub fn transaction_end(&mut self) -> Result<()> {
        match self.config.locking_mode() {
            LockingMode::Normal => {
                if self.state != LockState::None {
                    self.downgrade(LockState::Shared)?;
                }
            }
            LockingMode::Exclusive => {}
        }
        Ok(())
    }
}

impl Drop for LockManager {
    fn drop(&mut self) {
        let waiter = registry();
        let mut registry = lock_registry(waiter);
        if let Some(entry) = registry.paths.get_mut(&self.path) {
            entry.release(self.id);
            if entry.is_empty() {
                registry.paths.remove(&self.path);
            }
        }
        waiter.wake.notify_all();
    }
}

fn try_take(registry: &mut LockRegistry, path: &Path, id: u64, target: LockState) -> bool {
    if let Some(entry) = registry.paths.get_mut(path) {
        if !entry.can_acquire(id, target) {
            return false;
        }
        entry.apply(id, target);
        return true;
    }
    let mut entry = PathState::default();
    if !entry.can_acquire(id, target) {
        return false;
    }
    entry.apply(id, target);
    registry.paths.insert(path.to_path_buf(), entry);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_states_are_ordered_like_sqlite() {
        assert!(LockState::None < LockState::Shared);
        assert!(LockState::Shared < LockState::Reserved);
        assert!(LockState::Reserved < LockState::Pending);
        assert!(LockState::Pending < LockState::Exclusive);
    }

    #[test]
    fn next_toward_walks_the_upgrade_path() {
        assert_eq!(
            LockState::None.next_toward(LockState::Exclusive),
            Some(LockState::Shared)
        );
        assert_eq!(
            LockState::Reserved.next_toward(LockState::Exclusive),
            Some(LockState::Pending)
        );
        assert_eq!(LockState::Exclusive.next_toward(LockState::Shared), None);
    }

    #[test]
    fn busy_timeout_millis_round_trips() {
        let mut config = LockConfig::default();
        assert_eq!(config.busy_timeout_millis(), 0);
        config.set_busy_timeout_millis(250);
        assert_eq!(config.busy_timeout(), Some(Duration::from_millis(250)));
        assert_eq!(config.busy_timeout_millis(), 250);
        config.set_busy_timeout_millis(0);
        assert_eq!(config.busy_timeout(), Some(Duration::ZERO));
        config.set_busy_timeout(None);
        assert_eq!(config.busy_timeout(), None);
    }
}
