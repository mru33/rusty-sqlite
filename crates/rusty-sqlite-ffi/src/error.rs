//! SQLite result codes and translation from the engine's [`Error`].

use core::ffi::c_int;
use std::ffi::CString;

use rusty_sqlite::Error;

/// Successful completion.
pub const SQLITE_OK: c_int = 0;
/// Generic error.
pub const SQLITE_ERROR: c_int = 1;
/// Internal logic error.
pub const SQLITE_INTERNAL: c_int = 2;
/// Access permission denied.
pub const SQLITE_PERM: c_int = 3;
/// The statement was aborted.
pub const SQLITE_ABORT: c_int = 4;
/// The database file is locked.
pub const SQLITE_BUSY: c_int = 5;
/// A table in the database is locked.
pub const SQLITE_LOCKED: c_int = 6;
/// Out of memory.
pub const SQLITE_NOMEM: c_int = 7;
/// Attempt to write a read-only database.
pub const SQLITE_READONLY: c_int = 8;
/// Operation interrupted.
pub const SQLITE_INTERRUPT: c_int = 9;
/// Disk I/O error.
pub const SQLITE_IOERR: c_int = 10;
/// The database file is corrupt.
pub const SQLITE_CORRUPT: c_int = 11;
/// The object was not found.
pub const SQLITE_NOTFOUND: c_int = 12;
/// The database or disk is full.
pub const SQLITE_FULL: c_int = 13;
/// Unable to open the database file.
pub const SQLITE_CANTOPEN: c_int = 14;
/// The file is not a database.
pub const SQLITE_NOTADB: c_int = 26;
/// A string or blob exceeds a size limit.
pub const SQLITE_TOOBIG: c_int = 18;
/// A constraint was violated.
pub const SQLITE_CONSTRAINT: c_int = 19;
/// Extended code: a CHECK constraint failed.
pub const SQLITE_CONSTRAINT_CHECK: c_int = 275;
/// Extended code: a foreign key constraint failed.
pub const SQLITE_CONSTRAINT_FOREIGNKEY: c_int = 787;
/// Extended code: a NOT NULL constraint failed.
pub const SQLITE_CONSTRAINT_NOTNULL: c_int = 1299;
/// Extended code: a primary key or rowid constraint failed.
pub const SQLITE_CONSTRAINT_PRIMARYKEY: c_int = 1555;
/// Extended code: a UNIQUE constraint failed.
pub const SQLITE_CONSTRAINT_UNIQUE: c_int = 2067;
/// The library was used incorrectly.
pub const SQLITE_MISUSE: c_int = 21;
/// A parameter index is out of range.
pub const SQLITE_RANGE: c_int = 25;
/// The statement was rejected by the authorizer.
pub const SQLITE_AUTH: c_int = 23;
/// `sqlite3_step` produced another row.
pub const SQLITE_ROW: c_int = 100;
/// `sqlite3_step` finished.
pub const SQLITE_DONE: c_int = 101;

/// Whether a constraint error message describes an actual SQL constraint
/// violation (as opposed to a schema/DDL restriction the engine also reports
/// through [`Error::Constraint`]).
fn is_constraint_message(message: &str) -> bool {
    message.starts_with("UNIQUE constraint failed")
        || message.starts_with("NOT NULL constraint failed")
        || message.starts_with("CHECK constraint failed")
        || message.starts_with("FOREIGN KEY constraint failed")
}

/// Maps an engine error onto its closest SQLite primary result code.
pub(crate) fn code_for(err: &Error) -> c_int {
    match err {
        Error::Io(_) => SQLITE_IOERR,
        Error::InvalidDatabase(_) => SQLITE_NOTADB,
        Error::Constraint(message) => {
            if is_constraint_message(message) {
                SQLITE_CONSTRAINT
            } else {
                SQLITE_ERROR
            }
        }
        Error::PrimaryKey(_) | Error::Conflict { .. } => SQLITE_CONSTRAINT,
        Error::Full => SQLITE_FULL,
        Error::Interrupted => SQLITE_INTERRUPT,
        Error::Callback(code) => *code,
        Error::Message(message) if message == "database is locked" => SQLITE_BUSY,
        Error::Unsupported(_)
        | Error::Syntax { .. }
        | Error::TableNotFound(_)
        | Error::NoSuchColumn(_)
        | Error::AmbiguousColumn(_)
        | Error::Function(_)
        | Error::FunctionArity(_)
        | Error::Collation(_)
        | Error::Message(_)
        | Error::Raise { .. } => SQLITE_ERROR,
    }
}

/// Maps a constraint message onto its extended result code.
fn constraint_code(message: &str) -> c_int {
    if message.starts_with("UNIQUE constraint failed") {
        SQLITE_CONSTRAINT_UNIQUE
    } else if message.starts_with("NOT NULL constraint failed") {
        SQLITE_CONSTRAINT_NOTNULL
    } else if message.starts_with("CHECK constraint failed") {
        SQLITE_CONSTRAINT_CHECK
    } else if message.starts_with("FOREIGN KEY constraint failed") {
        SQLITE_CONSTRAINT_FOREIGNKEY
    } else {
        SQLITE_CONSTRAINT
    }
}

/// Maps an engine error onto its SQLite extended result code.
pub(crate) fn extended_code_for(err: &Error) -> c_int {
    match err {
        Error::PrimaryKey(_) => SQLITE_CONSTRAINT_PRIMARYKEY,
        Error::Conflict {
            message,
            primary_key: true,
            ..
        } => {
            let _ = message;
            SQLITE_CONSTRAINT_PRIMARYKEY
        }
        Error::Conflict { message, .. } | Error::Constraint(message) => constraint_code(message),
        other => code_for(other),
    }
}

/// The human-readable message for an engine error.
pub(crate) fn message_for(err: &Error) -> String {
    match err {
        Error::Constraint(message)
        | Error::PrimaryKey(message)
        | Error::Conflict { message, .. } => message.clone(),
        Error::Callback(code) => {
            let bytes = errstr_bytes(*code);
            String::from_utf8_lossy(&bytes[..bytes.len().saturating_sub(1)]).into_owned()
        }
        other => other.to_string(),
    }
}

/// Builds a NUL-terminated C string, replacing embedded NULs with spaces.
///
/// The engine's messages are Rust strings and may in principle contain a NUL;
/// C strings cannot. Replacing is preferable to truncating silently.
pub(crate) fn cstring(text: impl AsRef<str>) -> CString {
    CString::new(text.as_ref().replace('\0', " ")).unwrap_or_default()
}

/// A static NUL-terminated description for a result code (`sqlite3_errstr`).
///
/// Matches SQLite's `sqlite3ErrStr`: a few extended codes have their own
/// message, then the primary code (`code & 0xff`) selects the table entry.
pub(crate) fn errstr_bytes(code: c_int) -> &'static [u8] {
    match code {
        // Extended codes with a distinct message.
        516 => b"abort due to ROLLBACK\0", // SQLITE_ABORT_ROLLBACK
        SQLITE_ROW => b"another row available\0",
        SQLITE_DONE => b"no more rows available\0",
        _ => match code & 0xff {
            SQLITE_OK => b"not an error\0",
            SQLITE_ERROR => b"SQL logic error\0",
            SQLITE_INTERNAL => b"unknown error\0",
            SQLITE_PERM => b"access permission denied\0",
            SQLITE_ABORT => b"query aborted\0",
            SQLITE_BUSY => b"database is locked\0",
            SQLITE_LOCKED => b"database table is locked\0",
            SQLITE_NOMEM => b"out of memory\0",
            SQLITE_READONLY => b"attempt to write a readonly database\0",
            SQLITE_INTERRUPT => b"interrupted\0",
            SQLITE_IOERR => b"disk I/O error\0",
            SQLITE_CORRUPT => b"database disk image is malformed\0",
            SQLITE_NOTFOUND => b"unknown operation\0",
            SQLITE_FULL => b"database or disk is full\0",
            SQLITE_CANTOPEN => b"unable to open database file\0",
            15 => b"locking protocol\0",            // SQLITE_PROTOCOL
            17 => b"database schema has changed\0", // SQLITE_SCHEMA
            SQLITE_TOOBIG => b"string or blob too big\0",
            SQLITE_CONSTRAINT => b"constraint failed\0",
            20 => b"datatype mismatch\0",           // SQLITE_MISMATCH
            SQLITE_MISUSE => b"bad parameter or other API misuse\0",
            SQLITE_AUTH => b"authorization denied\0",
            SQLITE_RANGE => b"column index out of range\0",
            SQLITE_NOTADB => b"file is not a database\0",
            27 => b"notification message\0", // SQLITE_NOTICE
            28 => b"warning message\0",      // SQLITE_WARNING
            _ => b"unknown error\0",
        },
    }
}
