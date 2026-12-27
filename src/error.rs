//! Error types shared by the engine.

use std::{fmt, io};

/// Errors returned by the engine.
#[derive(Debug)]
pub enum Error {
    /// An I/O error while reading or writing the database.
    Io(io::Error),
    /// The file is not a valid SQLite database.
    InvalidDatabase(&'static str),
    /// A SQL syntax error.
    Syntax {
        /// Human readable description.
        message: String,
        /// Byte offset of the error in the input.
        offset: usize,
    },
    /// A feature that is not implemented yet.
    Unsupported(&'static str),
    /// A table was not found in the schema.
    TableNotFound(String),
    /// A column could not be resolved.
    NoSuchColumn(String),
    /// A column name matched more than one table.
    AmbiguousColumn(String),
    /// A constraint was violated.
    Constraint(String),
    /// A primary key or rowid constraint was violated.
    PrimaryKey(String),
    /// A constraint was violated under an explicit conflict action.
    Conflict {
        /// How the statement should react.
        action: crate::sql::ast::ConflictAction,
        /// The SQLite-style constraint message.
        message: String,
        /// Whether the conflict was on the primary key or rowid.
        primary_key: bool,
    },
    /// A SQL function does not exist.
    Function(String),
    /// A SQL function was called with the wrong number of arguments.
    FunctionArity(String),
    /// A collation does not exist.
    Collation(String),
    /// A runtime error with a SQLite-style message.
    Message(String),
    /// A `RAISE(...)` from a trigger program, handled by the executor.
    Raise {
        /// What the raise does.
        action: crate::sql::ast::RaiseAction,
        /// The message text.
        message: String,
    },
    /// The database is full (`SQLITE_FULL`).
    Full,
    /// Execution was aborted by `sqlite3_interrupt` or a progress handler
    /// (`SQLITE_INTERRUPT`).
    Interrupted,
    /// A host callback returned an error code (opaque to the engine).
    Callback(i32),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::InvalidDatabase(reason) => write!(f, "invalid database: {reason}"),
            Self::Syntax { message, offset } => {
                let _ = offset;
                write!(f, "{message}")
            }
            Self::Unsupported(what) => write!(f, "not implemented: {what}"),
            Self::TableNotFound(name) => write!(f, "no such table: {name}"),
            Self::NoSuchColumn(name) => write!(f, "no such column: {name}"),
            Self::AmbiguousColumn(name) => write!(f, "ambiguous column name: {name}"),
            Self::Constraint(message)
            | Self::PrimaryKey(message)
            | Self::Conflict { message, .. } => {
                write!(f, "constraint failed: {message}")
            }
            Self::Function(name) => write!(f, "no such function: {name}"),
            Self::FunctionArity(name) => {
                write!(f, "wrong number of arguments to function {name}()")
            }
            Self::Collation(name) => write!(f, "no such collation sequence: {name}"),
            Self::Message(message) => write!(f, "{message}"),
            Self::Raise { action, message } => {
                // Only RAISE(IGNORE) has no message; ABORT/FAIL/ROLLBACK may
                // carry an explicit empty message, which SQLite surfaces as-is.
                if message.is_empty() && matches!(action, crate::sql::ast::RaiseAction::Ignore) {
                    write!(f, "RAISE({})", action.name())
                } else {
                    write!(f, "{message}")
                }
            }
            Self::Full => write!(f, "database or disk is full"),
            Self::Interrupted => write!(f, "interrupted"),
            Self::Callback(code) => write!(f, "callback failed with code {code}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Convenience alias for engine results.
pub type Result<T> = std::result::Result<T, Error>;
