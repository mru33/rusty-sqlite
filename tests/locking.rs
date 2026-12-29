//! Locking and VFS tests.
//!
//! These exercise the in-process SQLite lock-state machine, whole-file VFS
//! operations, busy timeouts and the hot-journal recovery path. Mixed
//! rusty-sqlite/`sqlite3` process tests are intentionally absent: matching
//! SQLite's byte-range locks is not possible with safe std primitives (see
//! `src/storage/vfs/locking.rs`).

use std::{
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rusty_sqlite::{
    error::Error,
    exec::executor,
    storage::{
        pager::Pager,
        record::Value,
        vfs::{FileLock, LockConfig, LockManager, LockState, LockingMode, OpenFlags, StdVfs, Vfs},
    },
};

fn temp_path(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rusty-sqlite-locking-{}-{tag}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir.join("test.db")
}

fn journal_path(db: &Path) -> PathBuf {
    let mut name = OsString::from(db.as_os_str());
    name.push("-journal");
    PathBuf::from(name)
}

fn cleanup(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}

/// A CLI process reading SQL from stdin, kept alive until the test ends it.
fn spawn_cli(path: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_rusty-sqlite"))
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn the CLI")
}

fn send_sql(child: &mut Child, sql: &str) {
    let stdin = child.stdin.as_mut().expect("stdin is piped");
    stdin.write_all(sql.as_bytes()).unwrap();
    stdin.flush().unwrap();
}

/// A tiny deterministic PRNG so seeded sequences are reproducible without a
/// dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

fn random_state(rng: &mut Rng) -> LockState {
    match rng.below(5) {
        0 => LockState::None,
        1 => LockState::Shared,
        2 => LockState::Reserved,
        3 => LockState::Pending,
        _ => LockState::Exclusive,
    }
}

/// Checks, only through the public API, that the lock registry agrees with the
/// states the managers report: no double grants, no lost locks and no reader
/// slipping past a PENDING/EXCLUSIVE holder.
fn assert_invariants(managers: &[LockManager], probe: &mut LockManager) {
    let reserved = managers
        .iter()
        .filter(|manager| manager.state() >= LockState::Reserved)
        .count();
    let pending = managers
        .iter()
        .filter(|manager| manager.state() >= LockState::Pending)
        .count();
    let exclusive = managers
        .iter()
        .filter(|manager| manager.state() == LockState::Exclusive)
        .count();
    assert!(reserved <= 1, "double RESERVED grant: {reserved}");
    assert!(pending <= 1, "double PENDING grant: {pending}");
    assert!(exclusive <= 1, "double EXCLUSIVE grant: {exclusive}");

    // New readers are refused while a writer is PENDING or EXCLUSIVE.
    let got_shared = probe.try_acquire(LockState::Shared).unwrap();
    assert_eq!(
        got_shared,
        pending == 0 && exclusive == 0,
        "SHARED grant disagrees with PENDING/EXCLUSIVE state"
    );
    probe.release().unwrap();

    // Only one connection may hold the writer reservation.
    let got_reserved = probe.try_acquire(LockState::Reserved).unwrap();
    assert_eq!(
        got_reserved,
        reserved == 0,
        "RESERVED grant disagrees with the held writer state"
    );
    probe.release().unwrap();

    // EXCLUSIVE is only grantable when nobody else holds anything.
    let others_hold = managers
        .iter()
        .any(|manager| manager.state() != LockState::None);
    let got_exclusive = probe.try_acquire(LockState::Exclusive).unwrap();
    assert_eq!(
        got_exclusive, !others_hold,
        "EXCLUSIVE grant disagrees with the held locks"
    );
    probe.release().unwrap();
}

#[test]
fn lock_states_upgrade_and_downgrade() {
    let path = temp_path("states");
    let mut lock = LockManager::open(&path).unwrap();
    assert_eq!(lock.state(), LockState::None);

    lock.acquire(LockState::Shared).unwrap();
    assert_eq!(lock.state(), LockState::Shared);

    // One handle can walk all the way up; the intermediate states are taken
    // in SQLite's order.
    lock.acquire(LockState::Exclusive).unwrap();
    assert_eq!(lock.state(), LockState::Exclusive);

    lock.downgrade(LockState::Shared).unwrap();
    assert_eq!(lock.state(), LockState::Shared);

    lock.release().unwrap();
    assert_eq!(lock.state(), LockState::None);

    drop(lock);
    cleanup(&path);
}

#[test]
fn two_connections_contend_and_busy_timeout_expires() {
    let path = temp_path("contend");
    let mut first = LockManager::open(&path).unwrap();
    first.acquire(LockState::Reserved).unwrap();

    let mut second = LockManager::open(&path).unwrap();
    // Readers stay compatible with a RESERVED writer.
    second.acquire(LockState::Shared).unwrap();
    second.set_busy_timeout_millis(50);

    let start = Instant::now();
    let err = second.acquire(LockState::Reserved).unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        matches!(&err, Error::Message(message) if message == "database is locked"),
        "unexpected error: {err}"
    );
    assert!(
        elapsed >= Duration::from_millis(45),
        "busy timeout returned too early: {elapsed:?}"
    );
    // A failed upgrade leaves the connection at its previous state.
    assert_eq!(second.state(), LockState::Shared);

    // Once the writer drops its reservation the upgrade succeeds.
    first.downgrade(LockState::Shared).unwrap();
    second.set_busy_timeout_millis(1000);
    second.acquire(LockState::Reserved).unwrap();
    assert_eq!(second.state(), LockState::Reserved);

    drop(first);
    drop(second);
    cleanup(&path);
}

#[test]
fn busy_timeout_waits_for_a_release() {
    let path = temp_path("wait");
    let mut holder = LockManager::open(&path).unwrap();
    holder.acquire(LockState::Exclusive).unwrap();

    let waiter_path = path.clone();
    let (started_tx, started_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut waiter = LockManager::open(&waiter_path).unwrap();
        waiter.set_busy_timeout_millis(5000);
        started_tx.send(()).unwrap();
        let start = Instant::now();
        waiter.acquire(LockState::Shared).unwrap();
        start.elapsed()
    });

    started_rx.recv().unwrap();
    thread::sleep(Duration::from_millis(100));
    holder.release().unwrap();

    let waited = handle.join().unwrap();
    assert!(
        waited >= Duration::from_millis(80),
        "the waiter did not actually wait: {waited:?}"
    );

    drop(holder);
    cleanup(&path);
}

#[test]
fn exclusive_locking_mode_keeps_the_lock() {
    let path = temp_path("mode");
    let mut lock = LockManager::open(&path).unwrap();
    lock.set_locking_mode(LockingMode::Exclusive);
    lock.acquire(LockState::Exclusive).unwrap();

    // End of transaction in exclusive mode: the lock is kept.
    lock.transaction_end().unwrap();
    assert_eq!(lock.state(), LockState::Exclusive);

    // Back in normal mode the same call drops to SHARED.
    lock.set_locking_mode(LockingMode::Normal);
    lock.transaction_end().unwrap();
    assert_eq!(lock.state(), LockState::Shared);

    drop(lock);
    cleanup(&path);
}

#[test]
fn std_vfs_reads_writes_syncs_and_deletes() {
    let path = temp_path("vfs");
    let vfs = StdVfs;

    let mut file = vfs.open(&path, OpenFlags::CREATE).unwrap();
    vfs.write_at(&mut file, 4, b"hello").unwrap();
    vfs.sync(&file).unwrap();

    let mut buffer = [0u8; 5];
    vfs.read_at(&mut file, 4, &mut buffer).unwrap();
    assert_eq!(&buffer, b"hello");

    vfs.truncate(&file, 6).unwrap();
    assert_eq!(file.metadata().unwrap().len(), 6);

    vfs.lock(&file, FileLock::Shared).unwrap();
    vfs.unlock(&file).unwrap();

    // No shared-memory index is provided by the whole-file VFS.
    assert!(vfs.shared_memory(&path).unwrap().is_none());

    drop(file);
    vfs.delete(&path).unwrap();
    assert!(!path.exists());
    cleanup(&path);
}

#[test]
fn pager_open_respects_busy_timeout() {
    let path = temp_path("pager-busy");
    let writer = Pager::open_or_create(&path).unwrap();

    let mut config = LockConfig::default();
    config.set_busy_timeout_millis(50);
    let start = Instant::now();
    let Err(err) = Pager::open_with_config(&path, config) else {
        panic!("the writer holds an exclusive lock, the reader must not open");
    };
    let elapsed = start.elapsed();
    assert!(
        matches!(&err, Error::Message(message) if message == "database is locked"),
        "unexpected error: {err}"
    );
    assert!(
        elapsed >= Duration::from_millis(45),
        "busy timeout returned too early: {elapsed:?}"
    );

    // Releasing the writer lets the reader in.
    drop(writer);
    let reader = Pager::open(&path).unwrap();
    drop(reader);
    cleanup(&path);
}

#[test]
fn hot_journal_is_safe_across_reopen() {
    let path = temp_path("hot");
    {
        let mut pager = Pager::open_or_create(&path).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(x INTEGER)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();
    }

    let mut pager = Pager::open_rw(&path).unwrap();
    executor::execute(&mut pager, "BEGIN").unwrap();
    executor::execute(&mut pager, "INSERT INTO t VALUES (2)").unwrap();

    let journal = journal_path(&path);
    assert!(
        fs::metadata(&journal).unwrap().len() > 512,
        "the uncommitted write should have journaled the original pages"
    );

    // Copy the database and its hot journal while the writer is still open:
    // exactly the state a crash would leave behind.
    let crashed = path.with_file_name("crashed.db");
    fs::copy(&path, &crashed).unwrap();
    fs::copy(&journal, journal_path(&crashed)).unwrap();

    executor::execute(&mut pager, "ROLLBACK").unwrap();
    drop(pager);

    // A read-only open refuses the hot journal instead of reading a
    // half-written database.
    let Err(err) = Pager::open(&crashed) else {
        panic!("a read-only open must refuse a hot journal");
    };
    // The refusal matches the oracle's SQLITE_READONLY_ROLLBACK message.
    assert!(
        matches!(&err, Error::Message(message) if message == "attempt to write a readonly database"),
        "unexpected error: {err}"
    );

    // A read-write open rolls the uncommitted transaction back.
    let mut recovered = Pager::open_rw(&crashed).unwrap();
    let rows = executor::execute(&mut recovered, "SELECT x FROM t ORDER BY x")
        .unwrap()
        .rows;
    assert_eq!(rows, vec![vec![Value::Integer(1)]]);
    assert!(
        !journal_path(&crashed).exists(),
        "recovery should delete the journal"
    );

    drop(recovered);
    cleanup(&path);
}

#[test]
fn killed_writer_leaves_a_hot_journal_for_the_next_process() {
    let path = temp_path("crash-journal");
    {
        let mut pager = Pager::open_or_create(&path).unwrap();
        executor::execute(&mut pager, "CREATE TABLE t(x INTEGER)").unwrap();
        executor::execute(&mut pager, "INSERT INTO t VALUES (1)").unwrap();
    }

    let mut child = spawn_cli(&path);
    send_sql(&mut child, "BEGIN;\nINSERT INTO t VALUES (2);\n");

    // The uncommitted insert journals the original pages before touching the
    // database. Wait until the journal is durable enough to be a hot journal.
    let journal = journal_path(&path);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if fs::metadata(&journal).is_ok_and(|metadata| metadata.len() > 512) {
            break;
        }
        assert!(Instant::now() < deadline, "no hot journal appeared");
        thread::sleep(Duration::from_millis(20));
    }

    // SIGKILL: no destructor, no rollback; only the next process can recover.
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(journal.exists(), "the killed writer must leave its journal");

    let mut pager = Pager::open_rw(&path).unwrap();
    let rows = executor::execute(&mut pager, "SELECT x FROM t ORDER BY x")
        .unwrap()
        .rows;
    assert_eq!(rows, vec![vec![Value::Integer(1)]]);
    assert!(!journal.exists(), "recovery should delete the journal");
    drop(pager);
    cleanup(&path);
}

#[test]
fn seeded_lock_model_preserves_invariants() {
    let path = temp_path("model");
    let mut probe = LockManager::open(&path).unwrap();
    probe.set_busy_timeout_millis(1000);

    for seed in [1_u64, 7, 42, 0x5eed] {
        let mut managers: Vec<LockManager> =
            (0..4).map(|_| LockManager::open(&path).unwrap()).collect();
        let mut rng = Rng(seed);
        for _ in 0..400 {
            let index = rng.below(managers.len() as u64) as usize;
            let manager = &mut managers[index];
            match rng.below(6) {
                0 | 1 => {
                    // A zero timeout makes acquire non-blocking in this
                    // single-threaded model while still exercising the real
                    // upgrade path.
                    let target = random_state(&mut rng);
                    manager.set_busy_timeout(Some(Duration::ZERO));
                    let _ = manager.acquire(target);
                }
                2 => {
                    let target = random_state(&mut rng);
                    if target <= manager.state() {
                        manager.downgrade(target).unwrap();
                    }
                }
                3 => manager.release().unwrap(),
                4 => manager.transaction_end().unwrap(),
                _ => {
                    let target = random_state(&mut rng);
                    let _ = manager.try_acquire(target);
                }
            }
            assert_invariants(&managers, &mut probe);
        }
        for manager in &mut managers {
            manager.release().unwrap();
        }
    }

    probe.acquire(LockState::Exclusive).unwrap();
    drop(probe);
    cleanup(&path);
}

#[test]
fn seeded_concurrent_lockers_finish_without_deadlock() {
    let path = temp_path("stress");
    let mut handles = Vec::new();
    for seed in 1..=4_u64 {
        let path = path.clone();
        handles.push(thread::spawn(move || {
            let mut manager = LockManager::open(&path).unwrap();
            // Every wait is bounded, so a lost wake or a deadlock shows up as
            // a timeout instead of a hung test.
            manager.set_busy_timeout_millis(10);
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            for _ in 0..50 {
                match rng.below(5) {
                    0 | 1 => {
                        let target = random_state(&mut rng);
                        let before = manager.state();
                        match manager.acquire(target) {
                            Ok(()) => assert_eq!(manager.state(), target),
                            Err(_) => assert_eq!(
                                manager.state(),
                                before,
                                "a timed-out acquire leaked an intermediate lock"
                            ),
                        }
                    }
                    2 => {
                        let target = random_state(&mut rng);
                        if target <= manager.state() {
                            manager.downgrade(target).unwrap();
                        }
                    }
                    3 => manager.release().unwrap(),
                    _ => manager.transaction_end().unwrap(),
                }
            }
            manager.release().unwrap();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    // Nobody lost a lock: a fresh connection can take the whole file.
    let mut probe = LockManager::open(&path).unwrap();
    probe.set_busy_timeout_millis(2000);
    probe.acquire(LockState::Exclusive).unwrap();
    drop(probe);
    cleanup(&path);
}

#[test]
fn pending_holder_eventually_gets_exclusive() {
    let path = temp_path("pending");
    let mut reader = LockManager::open(&path).unwrap();
    reader.acquire(LockState::Shared).unwrap();

    let mut writer = LockManager::open(&path).unwrap();
    writer.acquire(LockState::Reserved).unwrap();
    // PENDING is compatible with the existing readers but refuses new ones.
    writer.acquire(LockState::Pending).unwrap();
    assert_eq!(writer.state(), LockState::Pending);

    let mut late = LockManager::open(&path).unwrap();
    late.set_busy_timeout_millis(10);
    assert!(
        late.acquire(LockState::Shared).is_err(),
        "a new reader must not pass a PENDING holder"
    );
    assert_eq!(late.state(), LockState::None);

    writer.set_busy_timeout_millis(2000);
    let (started_tx, started_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        started_tx.send(()).unwrap();
        let start = Instant::now();
        writer.acquire(LockState::Exclusive).unwrap();
        start.elapsed()
    });
    // Wait until the writer thread is actually running before timing the
    // release, so a busy scheduler cannot make the wait look instantaneous.
    started_rx.recv().unwrap();
    thread::sleep(Duration::from_millis(50));
    reader.release().unwrap();

    let waited = handle.join().unwrap();
    assert!(
        waited >= Duration::from_millis(40),
        "the PENDING holder did not wait for the reader: {waited:?}"
    );
    cleanup(&path);
}

#[test]
fn busy_timeout_zero_fails_immediately() {
    let path = temp_path("zero");
    let mut holder = LockManager::open(&path).unwrap();
    holder.acquire(LockState::Exclusive).unwrap();

    let mut waiter = LockManager::open(&path).unwrap();
    waiter.set_busy_timeout_millis(0);
    assert_eq!(waiter.busy_timeout(), Some(Duration::ZERO));

    let start = Instant::now();
    let err = waiter.acquire(LockState::Shared).unwrap_err();
    assert!(
        start.elapsed() < Duration::from_millis(50),
        "a zero timeout waited: {:?}",
        start.elapsed()
    );
    assert!(
        matches!(&err, Error::Message(message) if message == "database is locked"),
        "unexpected error: {err}"
    );
    assert_eq!(waiter.state(), LockState::None);

    // A free lock is still taken: the first attempt happens before the
    // deadline is checked.
    holder.release().unwrap();
    waiter.acquire(LockState::Shared).unwrap();
    assert_eq!(waiter.state(), LockState::Shared);

    drop(holder);
    drop(waiter);
    cleanup(&path);
}

#[test]
fn busy_timeout_deadline_does_not_extend_on_wakeups() {
    let path = temp_path("monotonic");
    let mut blocker = LockManager::open(&path).unwrap();
    blocker.acquire(LockState::Reserved).unwrap();

    let mut waiter = LockManager::open(&path).unwrap();
    waiter.acquire(LockState::Shared).unwrap();
    waiter.set_busy_timeout_millis(120);

    // Another connection keeps taking and releasing SHARED, waking every
    // waiter over and over. The deadline must not move.
    let churn_path = path.clone();
    let churn = thread::spawn(move || {
        let mut churn = LockManager::open(&churn_path).unwrap();
        for _ in 0..200 {
            churn.acquire(LockState::Shared).unwrap();
            thread::sleep(Duration::from_millis(2));
            churn.release().unwrap();
        }
    });

    let start = Instant::now();
    let err = waiter.acquire(LockState::Reserved).unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        matches!(&err, Error::Message(message) if message == "database is locked"),
        "unexpected error: {err}"
    );
    assert!(
        elapsed >= Duration::from_millis(100),
        "returned before the deadline: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(350),
        "wakeups extended the deadline: {elapsed:?}"
    );
    assert_eq!(waiter.state(), LockState::Shared);

    churn.join().unwrap();
    blocker.release().unwrap();
    drop(waiter);
    cleanup(&path);
}

#[test]
fn timeout_mid_upgrade_does_not_leave_pending() {
    let path = temp_path("mid-upgrade");
    let mut reader = LockManager::open(&path).unwrap();
    reader.acquire(LockState::Shared).unwrap();

    let mut writer = LockManager::open(&path).unwrap();
    writer.acquire(LockState::Reserved).unwrap();
    writer.set_busy_timeout_millis(50);

    // The upgrade reaches PENDING (which succeeds) and then waits for
    // EXCLUSIVE against the reader. It must time out and roll back.
    let start = Instant::now();
    let err = writer.acquire(LockState::Exclusive).unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        matches!(&err, Error::Message(message) if message == "database is locked"),
        "unexpected error: {err}"
    );
    assert!(
        elapsed >= Duration::from_millis(45),
        "busy timeout returned too early: {elapsed:?}"
    );
    assert_eq!(
        writer.state(),
        LockState::Reserved,
        "a timed-out upgrade leaked PENDING"
    );

    // No PENDING is stuck in the registry: a new reader is still admitted.
    let mut late = LockManager::open(&path).unwrap();
    late.set_busy_timeout_millis(10);
    late.acquire(LockState::Shared).unwrap();

    late.release().unwrap();
    reader.release().unwrap();
    writer.set_busy_timeout_millis(1000);
    writer.acquire(LockState::Exclusive).unwrap();
    assert_eq!(writer.state(), LockState::Exclusive);

    drop(late);
    drop(reader);
    drop(writer);
    cleanup(&path);
}

#[test]
fn locking_mode_normal_drops_to_shared_after_commit_and_rollback() {
    let path = temp_path("mode-normal");
    let mut lock = LockManager::open(&path).unwrap();
    lock.set_locking_mode(LockingMode::Normal);

    // Commit-like end, from EXCLUSIVE.
    lock.acquire(LockState::Exclusive).unwrap();
    lock.transaction_end().unwrap();
    assert_eq!(lock.state(), LockState::Shared);

    // Rollback-like end, from RESERVED.
    lock.acquire(LockState::Reserved).unwrap();
    lock.transaction_end().unwrap();
    assert_eq!(lock.state(), LockState::Shared);

    // A PENDING writer also drains back to SHARED in normal mode.
    lock.acquire(LockState::Pending).unwrap();
    lock.transaction_end().unwrap();
    assert_eq!(lock.state(), LockState::Shared);

    drop(lock);
    cleanup(&path);
}

#[test]
fn locking_mode_exclusive_keeps_locks_until_close() {
    let path = temp_path("mode-exclusive");
    let mut lock = LockManager::open(&path).unwrap();
    lock.set_locking_mode(LockingMode::Exclusive);

    // Commit-like end keeps EXCLUSIVE.
    lock.acquire(LockState::Exclusive).unwrap();
    lock.transaction_end().unwrap();
    assert_eq!(lock.state(), LockState::Exclusive);
    lock.transaction_end().unwrap();
    assert_eq!(lock.state(), LockState::Exclusive);

    // Rollback-like ends keep RESERVED and PENDING too.
    lock.downgrade(LockState::Reserved).unwrap();
    lock.transaction_end().unwrap();
    assert_eq!(lock.state(), LockState::Reserved);
    lock.acquire(LockState::Pending).unwrap();
    lock.transaction_end().unwrap();
    assert_eq!(lock.state(), LockState::Pending);

    let mut other = LockManager::open(&path).unwrap();
    other.set_busy_timeout_millis(10);
    assert!(
        other.acquire(LockState::Shared).is_err(),
        "exclusive locking mode must keep the file locked"
    );

    // Closing the connection releases everything.
    drop(lock);
    other.acquire(LockState::Shared).unwrap();
    drop(other);
    cleanup(&path);
}

#[test]
fn apply_config_updates_timeout_and_locking_mode() {
    let path = temp_path("apply-config");
    let mut lock = LockManager::open(&path).unwrap();

    let mut config = LockConfig::default();
    config.set_busy_timeout_millis(250);
    config.set_locking_mode(LockingMode::Exclusive);
    lock.apply_config(config);

    assert_eq!(lock.config(), config);
    assert_eq!(lock.busy_timeout(), Some(Duration::from_millis(250)));
    assert_eq!(lock.busy_timeout_millis(), 250);
    assert_eq!(lock.locking_mode(), LockingMode::Exclusive);

    // The applied timeout is honoured by the next acquisition.
    let mut holder = LockManager::open(&path).unwrap();
    holder.acquire(LockState::Exclusive).unwrap();
    let start = Instant::now();
    assert!(lock.acquire(LockState::Shared).is_err());
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(200),
        "the applied timeout was not used: {elapsed:?}"
    );

    // The LockConfig helper applies in one call as well.
    let mut config = LockConfig::default();
    config.set_locking_mode(LockingMode::Normal);
    config.apply_to(&mut lock);
    assert_eq!(lock.locking_mode(), LockingMode::Normal);
    assert_eq!(lock.busy_timeout(), None);

    drop(holder);
    drop(lock);
    cleanup(&path);
}

#[test]
fn shared_memory_placeholder_is_honest() {
    let path = temp_path("shm");
    let vfs = StdVfs;
    drop(vfs.open(&path, OpenFlags::CREATE).unwrap());

    assert!(vfs.shared_memory(&path).unwrap().is_none());

    let mut shm = path.as_os_str().to_owned();
    shm.push("-shm");
    assert!(
        !PathBuf::from(shm).exists(),
        "the shared-memory placeholder must not create a -shm file"
    );
    cleanup(&path);
}
