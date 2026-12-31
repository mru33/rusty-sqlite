//! rusty-sqlite: a SQLite-compatible embedded database engine.
//!
//! The engine is built in layers:
//!
//! - [`storage`]: pages, b-trees, records and schema
//! - [`sql`]: lexing and parsing
//! - [`exec`]: query execution
//! - [`compile_options`]: the build options this engine reports
//! - [`error`]: shared error types

use std::sync::atomic::{AtomicBool, Ordering};

pub mod compile_options;
pub mod error;
pub mod exec;
pub mod ext;
pub mod sql;
pub mod storage;

pub use error::{Error, Result};

static HOST_FUNCTIONS_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enables SQL host functions (`readfile`, `writefile`, `edit`,
/// `load_extension`). The CLI calls this for the local trusted user;
/// embedded/FFI callers leave them disabled by default.
pub fn set_host_functions_enabled(enabled: bool) {
    HOST_FUNCTIONS_ENABLED.store(enabled, Ordering::SeqCst);
}

/// Whether SQL host functions are currently enabled.
pub fn host_functions_enabled() -> bool {
    HOST_FUNCTIONS_ENABLED.load(Ordering::SeqCst)
}
