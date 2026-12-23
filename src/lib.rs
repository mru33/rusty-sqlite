//! rusty-sqlite: a SQLite-compatible embedded database engine.
//!
//! The engine is built in layers:
//!
//! - [`storage`]: pages, b-trees, records and schema
//! - [`sql`]: lexing and parsing
//! - [`exec`]: query execution
//! - [`error`]: shared error types

pub mod error;
pub mod exec;
pub mod ext;
pub mod sql;
pub mod storage;

pub use error::{Error, Result};
