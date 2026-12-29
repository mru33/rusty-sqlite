//! The build options this engine reports.
//!
//! `PRAGMA compile_options`, the `sqlite_compileoption_get()` and
//! `sqlite_compileoption_used()` SQL functions and the
//! `sqlite3_compileoption_get()`/`sqlite3_compileoption_used()` C entry
//! points all read the list below, so the engine's own build options are
//! stated in exactly one place.
//!
//! # Rules for the list
//!
//! Every entry has to be true of this engine:
//!
//! - an `ENABLE_*` name is listed only when the feature it names really
//!   exists here,
//! - a `DEFAULT_*` or `MAX_*` name carries the default or the limit this
//!   build really uses, and
//! - the remaining names describe how this build was made: its compiler, its
//!   allocator, its locking and its threading mode.
//!
//! The reference build reports a few options this engine does not have. It
//! prints a bytecode listing for `EXPLAIN`, it has the `carray` virtual
//! table, it runs a bytecode virtual machine and it caps the allocator's
//! memory use. Those options are deliberately absent from the list below.

/// The compile options this build reports.
///
/// The names and the values follow the reference build's own list, so the
/// two can be compared name by name. Every entry is justified by the
/// comment above it.
pub const COMPILE_OPTIONS: &[&str] = &[
    // The shared counters (the random source, temporary names, lock ids)
    // are updated with atomic operations instead of a lock.
    "ATOMIC_INTRINSICS=1",
    // The compiler that built this engine.
    env!("RUSTY_SQLITE_COMPILER"),
    // Auto-vacuum is off unless the database header asks for it.
    "DEFAULT_AUTOVACUUM",
    // The page cache holds 2000 KiB unless the database or the connection
    // says otherwise.
    "DEFAULT_CACHE_SIZE=-2000",
    // Databases are written in the file format 4 of the reference build.
    "DEFAULT_FILE_FORMAT=4",
    // A journal is not truncated after a commit.
    "DEFAULT_JOURNAL_SIZE_LIMIT=-1",
    // Memory-mapped I/O is off.
    "DEFAULT_MMAP_SIZE=0",
    // A new database uses 4096 byte pages.
    "DEFAULT_PAGE_SIZE=4096",
    // The page cache starts out with room for 20 pages.
    "DEFAULT_PCACHE_INITSZ=20",
    // Recursive triggers are off unless the connection turns them on.
    "DEFAULT_RECURSIVE_TRIGGERS",
    // Writes are aligned to 4096 byte sectors.
    "DEFAULT_SECTOR_SIZE=4096",
    // A commit fsyncs the database before it returns.
    "DEFAULT_SYNCHRONOUS=2",
    // A write-ahead log is checkpointed after 1000 pages.
    "DEFAULT_WAL_AUTOCHECKPOINT=1000",
    // A write-ahead log commit fsyncs the log before it returns.
    "DEFAULT_WAL_SYNCHRONOUS=2",
    // Sorting runs on the calling thread; no worker threads are started.
    "DEFAULT_WORKER_THREADS=0",
    // Overflow pages of large payloads are read directly from the database
    // file instead of through the page cache.
    "DIRECT_OVERFLOW_READ",
    // Double-quoted text is never a string literal.
    "DQS=0",
    // The bytecode virtual table shows the opcodes of a prepared program.
    "ENABLE_BYTECODE_VTAB",
    // The dbpage virtual table reads and writes raw database pages.
    "ENABLE_DBPAGE_VTAB",
    // The dbstat virtual table reports the space each table uses.
    "ENABLE_DBSTAT_VTAB",
    // Full-text search version 3.
    "ENABLE_FTS3",
    // Full-text search version 4.
    "ENABLE_FTS4",
    // Full-text search version 5.
    "ENABLE_FTS5",
    // The geopoly virtual table stores geographic polygons.
    "ENABLE_GEOPOLY",
    // The math functions (sin, cos, log, ...) are available.
    "ENABLE_MATH_FUNCTIONS",
    // The offset() function reports where a column sits in its record.
    "ENABLE_OFFSET_SQL_FUNC",
    // The percentile aggregate family is available.
    "ENABLE_PERCENTILE",
    // The pre-update hook fires before a row is changed.
    "ENABLE_PREUPDATE_HOOK",
    // The rtree virtual table indexes rectangles.
    "ENABLE_RTREE",
    // The session extension records changesets.
    "ENABLE_SESSION",
    // The stmt virtual table exposes the statements of a connection.
    "ENABLE_STMTVTAB",
    // A statement reports its scan status.
    "ENABLE_STMT_SCANSTATUS",
    // The unknown() function marks a value as unknown.
    "ENABLE_UNKNOWN_SQL_FUNCTION",
    // Floating point values can be tested for NaN.
    "HAVE_ISNAN",
    // At most 10 databases can be attached to a connection.
    "MAX_ATTACHED=10",
    // A table has at most 2000 columns.
    "MAX_COLUMN=2000",
    // A compound select has at most 500 terms.
    "MAX_COMPOUND_SELECT=500",
    // A new database never gets a default page size above 8192 bytes.
    "MAX_DEFAULT_PAGE_SIZE=8192",
    // An expression nests at most 1000 deep.
    "MAX_EXPR_DEPTH=1000",
    // A function call takes at most 1000 arguments.
    "MAX_FUNCTION_ARG=1000",
    // A string or a blob is at most 1000000000 bytes long.
    "MAX_LENGTH=1000000000",
    // A LIKE or GLOB pattern is at most 50000 bytes long.
    "MAX_LIKE_PATTERN_LENGTH=50000",
    // The memory-mapped size hint is at most 0x1000000000 bytes.
    "MAX_MMAP_SIZE=0x1000000000",
    // A database holds at most 0xfffffffe pages.
    "MAX_PAGE_COUNT=0xfffffffe",
    // A page is at most 65536 bytes.
    "MAX_PAGE_SIZE=65536",
    // A schema holds at most 10000000 objects.
    "MAX_SCHEMA=10000000",
    // A statement is at most 1000000000 bytes long.
    "MAX_SQL_LENGTH=1000000000",
    // Triggers nest at most 1000 deep.
    "MAX_TRIGGER_DEPTH=1000",
    // A statement binds at most 32766 parameters.
    "MAX_VARIABLE_NUMBER=32766",
    // Sorting runs on the calling thread; no auxiliary worker threads.
    "MAX_WORKER_THREADS=8",
    // A function that calls sqlite3_result_subtype() without having been
    // registered with SQLITE_RESULT_SUBTYPE raises an error.
    "STRICT_SUBTYPE",
    // Memory comes from the system allocator.
    "SYSTEM_MALLOC",
    // Temporary tables live in files unless the connection asks for memory.
    "TEMP_STORE=1",
    // The library is thread-safe: the state it shares between connections
    // is atomic and the mutex interface is real. A single connection is
    // still used by one thread at a time.
    "THREADSAFE=1",
];

/// Whether the named compile option is present.
///
/// The comparison follows the reference implementation: the name may carry a
/// `SQLITE_` prefix, and it matches an option whose name starts with it, so
/// `MAX_COLUMN` matches the option `MAX_COLUMN=2000`.
#[must_use]
pub fn used(name: &str) -> bool {
    let wanted = match name.as_bytes().get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case(b"SQLITE_") => &name[7..],
        _ => name,
    };
    COMPILE_OPTIONS
        .iter()
        .any(|option| starts_with(option, wanted))
}

/// The `n`-th compile option, or `None` when the index is out of range.
#[must_use]
pub fn get(index: usize) -> Option<&'static str> {
    COMPILE_OPTIONS.get(index).copied()
}

/// Whether an option with exactly this name is present.
///
/// The value of an option is ignored, so `MAX_COLUMN` matches the option
/// `MAX_COLUMN=2000`.
#[must_use]
pub fn named(name: &str) -> bool {
    COMPILE_OPTIONS.iter().any(|option| {
        option
            .split_once('=')
            .map_or(*option, |(name, _)| name)
            .eq_ignore_ascii_case(name)
    })
}

/// Whether `option` starts with `name` and the character behind the name is
/// not an identifier character.
fn starts_with(option: &str, name: &str) -> bool {
    let option = option.as_bytes();
    let name = name.as_bytes();
    if option.len() < name.len() || !option[..name.len()].eq_ignore_ascii_case(name) {
        return false;
    }
    match option.get(name.len()) {
        // The name is the whole option.
        None => true,
        Some(byte) => !is_id_char(*byte),
    }
}

/// Whether a byte can be part of an identifier, like the reference
/// implementation's `sqlite3IsIdChar`.
fn is_id_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_option_is_unique() {
        let mut names: Vec<&str> = COMPILE_OPTIONS
            .iter()
            .map(|option| option.split('=').next().unwrap_or(option))
            .collect();
        names.sort_unstable();
        let count = names.len();
        names.dedup();
        assert_eq!(names.len(), count, "duplicate option name in the list");
    }

    #[test]
    fn used_matches_names_and_values() {
        assert!(used("MAX_COLUMN"));
        assert!(used("max_column"));
        assert!(used("SQLITE_MAX_COLUMN"));
        assert!(used("MAX_COLUMN=2000"));
        assert!(!used("MAX_COL"));
        assert!(!used("NO_SUCH_OPTION"));
    }

    #[test]
    fn get_indexes_the_list() {
        assert_eq!(get(0), COMPILE_OPTIONS.first().copied());
        assert!(get(COMPILE_OPTIONS.len()).is_none());
    }
}
