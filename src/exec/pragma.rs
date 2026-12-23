//! Implementation of `PRAGMA` statements.
//!
//! # Pragma matrix
//!
//! The reference SQLite 3.55.0 reports 66 pragma names from
//! `PRAGMA pragma_list;`. Every one is tracked here as:
//!
//! * `implemented-real` - it returns engine state and every setter SQLite
//!   honours changes that state.
//! * `implemented-noop` - it is handled on purpose with no effect; the note
//!   says why.
//! * `missing-real` - SQLite has real behaviour we do not implement yet.
//! * `missing-noop` - SQLite has the pragma but it does nothing on this
//!   platform, and we do not implement it either.
//! * `unsupported` - deliberately not supported.
//!
//! | pragma | status | notes |
//! | --- | --- | --- |
//! | `analysis_limit` | missing-real | connection setting used by ANALYZE; ANALYZE is not implemented |
//! | `application_id` | implemented-real | header field 68 |
//! | `auto_vacuum` | missing-real | the read form comes from header fields 52/64; the setter needs `Pager::set_auto_vacuum` |
//! | `automatic_index` | missing-real | no planner flag; automatic indexes are never built |
//! | `busy_timeout` | missing-real | lock retries live in the pager; there is no timeout setting |
//! | `cache_size` | implemented-real | connection page-cache size |
//! | `cache_spill` | missing-real | pager cache setting |
//! | `case_sensitive_like` | missing-real | LIKE has no per-connection flag (setter-only in SQLite) |
//! | `cell_size_check` | missing-noop | debug-only b-tree check; no effect in release builds |
//! | `checkpoint_fullfsync` | missing-noop | only meaningful where full fsync exists; no effect on Linux |
//! | `collation_list` | implemented-real | BINARY, NOCASE, RTRIM; decimal and uint are missing (S4-EXT-8) |
//! | `compile_options` | implemented-real | our own build options, not the oracle's |
//! | `count_changes` | missing-real | result-format flag; no connection state |
//! | `data_version` | missing-real | needs `Pager::data_version`; it must not change on the connection's own writes |
//! | `database_list` | implemented-real | main plus attached databases |
//! | `default_cache_size` | implemented-real | header field 48 and the live cache size |
//! | `defer_foreign_keys` | implemented-real | it resets at the end of each statement transaction (documented gap) |
//! | `empty_result_callbacks` | missing-real | C-API callback flag; no connection state |
//! | `encoding` | implemented-real | read from the header; the setter applies only to an empty schema (reopening an empty file still shows UTF-8 in SQLite); UTF-16 databases are not writable yet (S2-STO-1) |
//! | `foreign_key_check` | implemented-real | |
//! | `foreign_key_list` | implemented-real | |
//! | `foreign_keys` | implemented-real | |
//! | `freelist_count` | implemented-real | read-only; a setter returns the current value, like SQLite |
//! | `full_column_names` | missing-real | result-column naming flag |
//! | `fullfsync` | missing-noop | no effect outside macOS |
//! | `function_list` | implemented-real | derived from the function registry; flags only track the deterministic bit |
//! | `hard_heap_limit` | missing-real | no allocator limit hook |
//! | `ignore_check_constraints` | missing-real | CHECK evaluation has no bypass flag |
//! | `incremental_vacuum` | missing-real | needs incremental vacuum (S2-STO-2) |
//! | `index_info` | implemented-real | partial and expression indexes report no rows (gap) |
//! | `index_list` | implemented-real | the partial flag is always 0 (gap) |
//! | `index_xinfo` | implemented-real | same gap as `index_info` |
//! | `integrity_check` | implemented-real | |
//! | `journal_mode` | implemented-real | switching to or from WAL is refused (pager gap) |
//! | `journal_size_limit` | missing-real | pager journal setting |
//! | `legacy_alter_table` | missing-real | connection flag for ALTER TABLE rewriting |
//! | `locking_mode` | missing-real | pager locking mode |
//! | `max_page_count` | missing-real | needs a pager page limit |
//! | `mmap_size` | implemented-noop | no memory-mapped I/O: both forms report 0 |
//! | `module_list` | implemented-real | empty until virtual tables land (S4-EXT-1) |
//! | `optimize` | implemented-noop | no ANALYZE statistics to refresh yet |
//! | `page_count` | implemented-real | the setter returns the current count, like SQLite; an empty file reports 1 page where SQLite reports 0 (pager gap) |
//! | `page_size` | implemented-real | a setter is a request applied by VACUUM |
//! | `pragma_list` | implemented-real | the 66 oracle names |
//! | `query_only` | missing-real | needs a pager write guard |
//! | `quick_check` | implemented-real | |
//! | `read_uncommitted` | missing-real | pager locking mode |
//! | `recursive_triggers` | implemented-real | |
//! | `reverse_unordered_selects` | missing-real | executor output-order flag |
//! | `schema_version` | implemented-real | values are truncated to i32 (pager gap) |
//! | `secure_delete` | missing-real | pager write behaviour |
//! | `short_column_names` | missing-real | result-column naming flag |
//! | `shrink_memory` | implemented-noop | frees caches; our cache is already bounded |
//! | `soft_heap_limit` | missing-real | no allocator limit hook |
//! | `synchronous` | implemented-real | names and numbers follow SQLite's `(level+1)&7` mapping |
//! | `table_info` | implemented-real | view column types differ (gap) |
//! | `table_list` | implemented-real | temp and virtual tables are missing (gap) |
//! | `table_xinfo` | implemented-real | same gap as `table_info` |
//! | `temp_store` | missing-real | owned by S1-STO-2; no pager setting |
//! | `temp_store_directory` | missing-real | process-global temp directory setting |
//! | `threads` | implemented-noop | single-threaded engine: always 0 |
//! | `trusted_schema` | missing-real | connection flag for schema functions |
//! | `user_version` | implemented-real | |
//! | `wal_autocheckpoint` | missing-real | pager WAL setting |
//! | `wal_checkpoint` | implemented-real | always-busy through SQL is a pager gap |
//! | `writable_schema` | unsupported | direct schema editing is deliberately not exposed |
//!
//! Any pragma not listed above returns no rows, exactly like SQLite's
//! unknown-pragma path.

use crate::{
    error::{Error, Result},
    sql::{
        ast::{Expr, GeneratedKind, IndexOrigin, Pragma, PragmaValue},
        parser,
    },
    storage::{
        btree::IndexCursor,
        pager::{Pager, TextEncoding},
        record::{Collation, Value},
        schema, table,
    },
};

use super::{eval::functions::REGISTRY, executor::QueryResult};

fn result(columns: &[&str], rows: Vec<Vec<Value>>) -> QueryResult {
    QueryResult {
        columns: columns.iter().map(|column| (*column).to_owned()).collect(),
        rows,
    }
}

fn empty() -> QueryResult {
    QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
    }
}

fn collation_name(collation: Collation) -> &'static str {
    match collation {
        Collation::Binary => "BINARY",
        Collation::NoCase => "NOCASE",
        Collation::RTrim => "RTRIM",
    }
}

/// Runs a `PRAGMA` statement. Unknown pragmas return no rows, like SQLite.
pub fn execute(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    if pragma.name.eq_ignore_ascii_case("database_list") {
        return Ok(database_list(pager));
    }
    if let Some(schema_name) = &pragma.schema {
        if schema_name.eq_ignore_ascii_case("main") {
            // Fall through to the main pager.
        } else if schema_name.eq_ignore_ascii_case("temp") {
            // The temp database is not implemented in this phase.
            return Ok(empty());
        } else {
            let Some(index) = pager.attached_index(schema_name) else {
                return Err(Error::Message(format!("unknown database {schema_name}")));
            };
            let sub = pager
                .attached_mut(index)
                .ok_or_else(|| Error::Message(format!("unknown database {schema_name}")))?;
            let mut inner = pragma.clone();
            inner.schema = None;
            return execute(sub, &inner);
        }
    }
    match pragma.name.to_ascii_lowercase().as_str() {
        "table_info" => table_info(pager, pragma, false),
        "table_xinfo" => table_info(pager, pragma, true),
        "index_list" => index_list(pager, pragma),
        "index_info" => index_info(pager, pragma, false),
        "index_xinfo" => index_info(pager, pragma, true),
        "user_version" => integer_pragma(
            pager,
            pragma,
            "user_version",
            |pager| pager.header().user_version,
            Some(Pager::set_user_version),
        ),
        "application_id" => integer_pragma(
            pager,
            pragma,
            "application_id",
            |pager| pager.header().application_id,
            Some(Pager::set_application_id),
        ),
        "schema_version" => integer_pragma(
            pager,
            pragma,
            "schema_version",
            |pager| pager.header().schema_cookie,
            Some(Pager::set_schema_version),
        ),
        "page_size" => Ok(page_size(pager, pragma)),
        "page_count" => integer_pragma(pager, pragma, "page_count", Pager::db_size_pages, None),
        "freelist_count" => integer_pragma(
            pager,
            pragma,
            "freelist_count",
            |pager| pager.header().freelist_pages,
            None,
        ),
        "default_cache_size" => default_cache_size(pager, pragma),
        "auto_vacuum" => auto_vacuum(pager, pragma),
        "incremental_vacuum" => incremental_vacuum(pager, pragma),
        "encoding" => encoding(pager, pragma),
        "journal_mode" => journal_mode(pager, pragma),
        "synchronous" => synchronous(pager, pragma),
        "foreign_keys" => Ok(foreign_keys(pager, pragma)),
        "defer_foreign_keys" => Ok(defer_foreign_keys(pager, pragma)),
        "foreign_key_list" => foreign_key_list(pager, pragma),
        "foreign_key_check" => foreign_key_check(pager, pragma),
        "recursive_triggers" => Ok(recursive_triggers(pager, pragma)),
        "cache_size" => match &pragma.value {
            None => {
                let size = if let Some(size) = pager.cache_size() {
                    size
                } else {
                    let size = pager.header().default_cache_size;
                    if size == 0 {
                        -2000
                    } else {
                        i64::from(size as i32)
                    }
                };
                Ok(result(&["cache_size"], vec![vec![Value::Integer(size)]]))
            }
            Some(value) => {
                pager.set_cache_size(value.integer()?);
                Ok(empty())
            }
        },
        "database_list" => Ok(database_list(pager)),
        "compile_options" => Ok(compile_options()),
        "collation_list" => Ok(collation_list()),
        "module_list" => Ok(module_list()),
        "function_list" => Ok(function_list()),
        "pragma_list" => Ok(pragma_list()),
        "mmap_size" => Ok(mmap_size()),
        "threads" => Ok(threads()),
        "optimize" => Ok(optimize()),
        "integrity_check" => integrity_check(pager, pragma, "integrity_check"),
        "quick_check" => integrity_check(pager, pragma, "quick_check"),
        "wal_checkpoint" => wal_checkpoint(pager),
        "table_list" => Ok(table_list(pager)),
        _ => Ok(empty()),
    }
}

fn table_list(pager: &mut Pager) -> QueryResult {
    // SQLite's own row order follows its schema hash table, so we emit the
    // newest objects first and the schema tables last.
    let columns = ["schema", "name", "type", "ncol", "wr", "strict"];
    let mut rows = Vec::new();
    // Newest object first, like SQLite.
    for entry in schema::load(pager).unwrap_or_default().iter().rev() {
        if !matches!(entry.kind.as_str(), "table" | "view") {
            continue;
        }
        let sql = entry.sql.as_deref();
        let (ncol, wr, strict) = if entry.kind == "view" {
            // Execute the view so wildcards expand.
            (
                super::executor::view_columns(pager, &entry.name)
                    .map_or(0, |columns| columns.len()),
                0,
                0,
            )
        } else {
            match sql.and_then(|sql| parser::parse_table_def(sql).ok()) {
                Some(def) => (
                    def.columns.len(),
                    i64::from(def.without_rowid),
                    i64::from(def.strict),
                ),
                None => (0, 0, 0),
            }
        };
        rows.push(vec![
            Value::Text("main".to_owned()),
            Value::Text(entry.name.clone()),
            Value::Text(entry.kind.clone()),
            Value::Integer(ncol as i64),
            Value::Integer(wr),
            Value::Integer(strict),
        ]);
    }
    // SQLite always lists the schema tables, main then temp.
    for (schema_name, table_name) in [("main", "sqlite_schema"), ("temp", "sqlite_temp_schema")] {
        rows.push(vec![
            Value::Text(schema_name.to_owned()),
            Value::Text(table_name.to_owned()),
            Value::Text("table".to_owned()),
            Value::Integer(5),
            Value::Integer(0),
            Value::Integer(0),
        ]);
    }
    result(&columns, rows)
}

fn wal_checkpoint(pager: &mut Pager) -> Result<QueryResult> {
    let columns = ["busy", "log", "checkpointed"];
    if !pager.has_wal() {
        return Ok(result(
            &columns,
            vec![vec![
                Value::Integer(0),
                Value::Integer(-1),
                Value::Integer(-1),
            ]],
        ));
    }
    let log = i64::from(pager.wal_frame_count());
    match pager.checkpoint() {
        Ok(()) => Ok(result(
            &columns,
            vec![vec![
                Value::Integer(0),
                Value::Integer(log),
                Value::Integer(log),
            ]],
        )),
        // A checkpoint that cannot run reports busy.
        Err(Error::Unsupported(_)) => Ok(result(
            &columns,
            vec![vec![
                Value::Integer(1),
                Value::Integer(log),
                Value::Integer(0),
            ]],
        )),
        Err(err) => Err(err),
    }
}

fn integer_pragma(
    pager: &mut Pager,
    pragma: &Pragma,
    column: &str,
    read: impl Fn(&Pager) -> u32,
    write: Option<fn(&mut Pager, u32) -> Result<()>>,
) -> Result<QueryResult> {
    match (&pragma.value, write) {
        (Some(value), Some(write)) => {
            // SQLite stores two's complement within i32 range, else 0.
            let raw = i32::try_from(value.integer()?).map_or(0, |value| value as u32);
            write(pager, raw)?;
            Ok(empty())
        }
        // Reads, and read-only pragmas given an argument, report the value.
        _ => Ok(result(
            &[column],
            vec![vec![Value::Integer(i64::from(read(pager) as i32))]],
        )),
    }
}

/// `PRAGMA page_size`: reading reports the current page size; writing
/// records a pending size that the next VACUUM applies.
fn page_size(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    if let Some(value) = &pragma.value {
        if let Ok(size) = value.integer()
            && let Ok(size) = u32::try_from(size)
        {
            pager.set_pending_page_size(size);
        }
        return empty();
    }
    result(
        &["page_size"],
        vec![vec![Value::Integer(i64::from(pager.header().page_size))]],
    )
}

/// `PRAGMA encoding`: the header's text encoding. Like SQLite, the setter
/// only applies while the database has no schema yet.
fn encoding(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    if let Some(value) = &pragma.value {
        let Some(encoding) = text_encoding(&value.text()) else {
            return Ok(empty());
        };
        if pager.db_size_pages() <= 1 && schema::load(pager)?.is_empty() {
            // The pager writes the header immediately, while SQLite stages
            // the encoding until the database is first written: reopening an
            // otherwise empty file therefore still reports UTF-8 there.
            pager.set_text_encoding(encoding)?;
        }
        return Ok(empty());
    }
    let name = match pager.header().text_encoding {
        TextEncoding::Utf8 => "UTF-8",
        TextEncoding::Utf16Le => "UTF-16le",
        TextEncoding::Utf16Be => "UTF-16be",
    };
    Ok(result(
        &["encoding"],
        vec![vec![Value::Text(name.to_owned())]],
    ))
}

/// Maps the names SQLite accepts for `PRAGMA encoding` to an encoding.
fn text_encoding(name: &str) -> Option<TextEncoding> {
    match name.to_ascii_lowercase().as_str() {
        "utf8" | "utf-8" => Some(TextEncoding::Utf8),
        "utf-16le" | "utf16le" => Some(TextEncoding::Utf16Le),
        "utf-16be" | "utf16be" => Some(TextEncoding::Utf16Be),
        // "UTF-16" means the platform's byte order.
        "utf-16" | "utf16" => Some(if cfg!(target_endian = "little") {
            TextEncoding::Utf16Le
        } else {
            TextEncoding::Utf16Be
        }),
        _ => None,
    }
}

/// `PRAGMA default_cache_size`: the persistent cache size in header field 48.
/// A zero cookie reports the compiled default, and a setter also resizes the
/// live cache, exactly like SQLite.
fn default_cache_size(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    match &pragma.value {
        None => {
            let cookie = pager.header().default_cache_size as i32;
            let size = if cookie > 0 {
                i64::from(cookie)
            } else {
                let positive = cookie.wrapping_neg();
                if positive > 0 {
                    i64::from(positive)
                } else {
                    -2000
                }
            };
            Ok(result(&["cache_size"], vec![vec![Value::Integer(size)]]))
        }
        Some(value) => {
            let size = absolute_i32(atoi(&value.text()));
            pager.set_default_cache_size(size as u32)?;
            pager.set_cache_size(i64::from(size));
            Ok(empty())
        }
    }
}

/// `sqlite3AbsInt32`: the absolute value, with `i32::MIN` mapping to
/// `i32::MAX`.
fn absolute_i32(value: i32) -> i32 {
    if value >= 0 {
        value
    } else if value == i32::MIN {
        i32::MAX
    } else {
        -value
    }
}

/// `sqlite3Atoi`: the leading integer of `text`, or 0 when there is none or
/// it does not fit in an `i32`.
fn atoi(text: &str) -> i32 {
    let text = text.trim_start();
    let bytes = text.as_bytes();
    let signed = matches!(bytes.first(), Some(&b'+' | &b'-'));
    let mut index = usize::from(signed);
    let sign = if bytes.first() == Some(&b'-') { -1 } else { 1 };
    let start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    if index == start {
        return 0;
    }
    match text[start..index].parse::<i64>() {
        Ok(value) => i32::try_from(sign * value).unwrap_or(0),
        Err(_) => 0,
    }
}

/// Parses a `PRAGMA auto_vacuum` argument.
///
/// SQLite accepts the keywords and 0/1/2; anything else selects `NONE`.
fn auto_vacuum_argument(value: &PragmaValue) -> u8 {
    let mode = |value: i64| match value {
        1 => 1,
        2 => 2,
        _ => 0,
    };
    match value {
        PragmaValue::Integer(value) => mode(*value),
        PragmaValue::Real(value) => mode(*value as i64),
        PragmaValue::Name(name) | PragmaValue::Text(name) => {
            match name.to_ascii_lowercase().as_str() {
                "full" => 1,
                "incremental" => 2,
                "none" => 0,
                other => mode(other.parse().unwrap_or(0)),
            }
        }
        PragmaValue::Blob(_) => 0,
    }
}

/// `PRAGMA auto_vacuum`: read from header fields 52 and 64, or request a mode.
///
/// A change that alters the page layout is applied by the next `VACUUM`.
fn auto_vacuum(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    if let Some(value) = &pragma.value {
        pager.set_auto_vacuum(auto_vacuum_argument(value))?;
        return Ok(empty());
    }
    Ok(result(
        &["auto_vacuum"],
        vec![vec![Value::Integer(i64::from(pager.auto_vacuum_mode()))]],
    ))
}

/// `PRAGMA incremental_vacuum(N)`: reclaim up to `N` free pages, or every free
/// page when the argument is omitted, zero or negative (like SQLite).
fn incremental_vacuum(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    let max_pages = match &pragma.value {
        Some(value) => match value.integer() {
            Ok(value) if value > 0 => Some(u32::try_from(value).unwrap_or(u32::MAX)),
            _ => None,
        },
        None => None,
    };
    pager.incremental_vacuum(max_pages)?;
    Ok(empty())
}

/// `PRAGMA synchronous`: SQLite maps the argument to a safety level with
/// `(level+1)&7` (0 becomes 1) and reports `safety_level-1`.
fn synchronous(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    let Some(value) = &pragma.value else {
        return Ok(result(
            &["synchronous"],
            vec![vec![Value::Integer(i64::from(pager.synchronous()))]],
        ));
    };
    if pager.explicit_transaction() {
        return Err(Error::Message(
            "Safety level may not be changed inside a transaction".to_owned(),
        ));
    }
    let text = value.text();
    let level = if text.starts_with(|c: char| c.is_ascii_digit()) {
        i64::from(atoi(&text))
    } else {
        i64::from(safety_level(&text))
    };
    let mut safety = (level.wrapping_add(1)) & 0x07;
    if safety == 0 {
        safety = 1;
    }
    pager.set_synchronous(u8::try_from(safety - 1).unwrap_or(2));
    Ok(empty())
}

/// `getSafetyLevel` for the `synchronous` names. `on`, `yes`, `true` and
/// unrecognized text are 1.
fn safety_level(text: &str) -> u8 {
    match text.to_ascii_lowercase().as_str() {
        "off" | "no" | "false" => 0,
        "full" => 2,
        "extra" => 3,
        _ => 1,
    }
}

fn journal_mode(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    let current = match pager.journal_mode() {
        Some(mode) => mode.to_owned(),
        None => {
            if pager.has_wal() {
                "wal".to_owned()
            } else {
                "delete".to_owned()
            }
        }
    };
    let mode = match &pragma.value {
        None => current,
        Some(value) => {
            let mode = value.text().to_ascii_lowercase();
            match mode.as_str() {
                "wal" if current != "wal" => {
                    return Err(Error::Unsupported("switching to WAL journal mode"));
                }
                "delete" if current == "wal" => {
                    return Err(Error::Unsupported("leaving WAL journal mode"));
                }
                "wal" | "delete" | "truncate" | "persist" | "memory" | "off" => {
                    pager.set_journal_mode(mode.clone());
                    mode
                }
                other => return Err(Error::Message(format!("unknown journal mode: {other}"))),
            }
        }
    };
    Ok(result(&["journal_mode"], vec![vec![Value::Text(mode)]]))
}

fn recursive_triggers(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    if let Some(value) = &pragma.value {
        pager.set_recursive_triggers(boolean_value(value));
        empty()
    } else {
        result(
            &["recursive_triggers"],
            vec![vec![Value::Integer(i64::from(pager.recursive_triggers()))]],
        )
    }
}

/// SQLite's boolean pragma parsing (`sqlite3GetBoolean`).
fn boolean_value(value: &PragmaValue) -> bool {
    let text = value.text();
    if text.starts_with(|c: char| c.is_ascii_digit()) {
        return atoi(&text) != 0;
    }
    matches!(text.to_ascii_lowercase().as_str(), "on" | "yes" | "true")
}

fn foreign_keys(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    if let Some(value) = &pragma.value {
        // Like SQLite, the setting only changes outside a transaction.
        if !pager.explicit_transaction() && pager.savepoint_count() == 0 {
            pager.set_foreign_keys(boolean_value(value));
        }
        empty()
    } else {
        result(
            &["foreign_keys"],
            vec![vec![Value::Integer(i64::from(pager.foreign_keys()))]],
        )
    }
}

fn defer_foreign_keys(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    if let Some(value) = &pragma.value {
        pager.set_defer_foreign_keys(boolean_value(value));
        empty()
    } else {
        result(
            &["defer_foreign_keys"],
            vec![vec![Value::Integer(i64::from(pager.defer_foreign_keys()))]],
        )
    }
}

/// `PRAGMA foreign_key_list(table)`: one row per foreign key column, with the
/// newest declared constraint numbered 0.
fn foreign_key_list(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    let columns = [
        "id",
        "seq",
        "table",
        "from",
        "to",
        "on_update",
        "on_delete",
        "match",
    ];
    let Some(table_name) = pragma.value.as_ref().map(PragmaValue::text) else {
        return Ok(empty());
    };
    let entries = schema::load(pager)?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&table_name))
        .cloned()
    else {
        return Ok(empty());
    };
    drop(entries);
    let Some(def) = pager.table_def(&entry.name)? else {
        return Ok(empty());
    };
    let mut rows = Vec::new();
    let count = def.foreign_keys.len();
    for (index, foreign) in def.foreign_keys.iter().enumerate().rev() {
        let id = count - 1 - index;
        for (seq, &column) in foreign.columns.iter().enumerate() {
            rows.push(vec![
                Value::Integer(id as i64),
                Value::Integer(seq as i64),
                Value::Text(foreign.parent_table.clone()),
                Value::Text(def.columns[column].name.clone()),
                foreign
                    .parent_columns
                    .get(seq)
                    .map_or(Value::Null, |name| Value::Text(name.clone())),
                Value::Text(foreign.on_update.name().to_owned()),
                Value::Text(foreign.on_delete.name().to_owned()),
                // SQLite parses MATCH but reports NONE and never enforces it.
                Value::Text("NONE".to_owned()),
            ]);
        }
    }
    Ok(result(&columns, rows))
}

/// `PRAGMA foreign_key_check[(table)]`: reports child rows whose parent key
/// is missing, even when enforcement is off.
fn foreign_key_check(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    let only = pragma.value.as_ref().map(PragmaValue::text);
    let rows = super::executor::foreign_key_check(pager, only.as_deref())?;
    Ok(result(&["table", "rowid", "parent", "fkid"], rows))
}

fn database_list(pager: &Pager) -> QueryResult {
    result(
        &["seq", "name", "file"],
        pager
            .database_list()
            .into_iter()
            .map(|(seq, name, file)| {
                vec![Value::Integer(seq), Value::Text(name), Value::Text(file)]
            })
            .collect(),
    )
}

fn compile_options() -> QueryResult {
    let options = [
        "DEFAULT_CACHE_SIZE=-2000",
        "DEFAULT_PAGE_SIZE=4096",
        "DEFAULT_SYNCHRONOUS=2",
        "RUSTY_SQLITE",
    ];
    result(
        &["compile_options"],
        options
            .iter()
            .map(|option| vec![Value::Text((*option).to_owned())])
            .collect(),
    )
}

/// `PRAGMA collation_list`: the collations this engine implements.
fn collation_list() -> QueryResult {
    let collations = [Collation::Binary, Collation::NoCase, Collation::RTrim];
    result(
        &["seq", "name"],
        collations
            .iter()
            .enumerate()
            .map(|(seq, collation)| {
                vec![
                    Value::Integer(seq as i64),
                    Value::Text(collation_name(*collation).to_owned()),
                ]
            })
            .collect(),
    )
}

/// `PRAGMA module_list`: virtual table modules registered on this connection.
fn module_list() -> QueryResult {
    // No module exists until the virtual table framework lands (S4-EXT-1).
    result(&["name"], Vec::new())
}

/// `PRAGMA function_list`: every function in the engine's registry.
fn function_list() -> QueryResult {
    let mut rows = Vec::new();
    for def in REGISTRY {
        // Only the deterministic bit (2048) is tracked; the oracle also sets
        // innocuous and function-class bits we do not model.
        let flags = if def.deterministic { 2048 } else { 0 };
        if def.aggregate {
            // `w` is a window-capable aggregate.
            let (min, max) = if def.handler.is_some() {
                (1, 1)
            } else {
                (def.min_args, def.max_args)
            };
            for narg in function_arities(min, max) {
                rows.push(function_row(def.name, "w", narg, flags));
            }
            // `min`/`max` are also variadic scalars from two arguments up.
            if def.handler.is_some() {
                for narg in function_arities(2, -1) {
                    rows.push(function_row(def.name, "s", narg, flags));
                }
            }
        } else {
            // `s` is a scalar handler, `w` a window-only function.
            let kind = if def.handler.is_some() { "s" } else { "w" };
            for narg in function_arities(def.min_args, def.max_args) {
                rows.push(function_row(def.name, kind, narg, flags));
            }
        }
    }
    result(&["name", "builtin", "type", "enc", "narg", "flags"], rows)
}

/// The `narg` values SQLite lists for a function: every arity when the maximum
/// is known, or a single `-1` (variadic) entry.
fn function_arities(min_args: i32, max_args: i32) -> Vec<i64> {
    if max_args < 0 {
        vec![-1]
    } else {
        (min_args..=max_args).map(i64::from).collect()
    }
}

fn function_row(name: &str, kind: &str, narg: i64, flags: i64) -> Vec<Value> {
    vec![
        Value::Text(name.to_owned()),
        Value::Integer(1),
        Value::Text(kind.to_owned()),
        Value::Text("utf8".to_owned()),
        Value::Integer(narg),
        Value::Integer(flags),
    ]
}

/// The pragma names the reference SQLite 3.55.0 reports, in its order.
const PRAGMA_NAMES: &[&str] = &[
    "analysis_limit",
    "application_id",
    "auto_vacuum",
    "automatic_index",
    "busy_timeout",
    "cache_size",
    "cache_spill",
    "case_sensitive_like",
    "cell_size_check",
    "checkpoint_fullfsync",
    "collation_list",
    "compile_options",
    "count_changes",
    "data_version",
    "database_list",
    "default_cache_size",
    "defer_foreign_keys",
    "empty_result_callbacks",
    "encoding",
    "foreign_key_check",
    "foreign_key_list",
    "foreign_keys",
    "freelist_count",
    "full_column_names",
    "fullfsync",
    "function_list",
    "hard_heap_limit",
    "ignore_check_constraints",
    "incremental_vacuum",
    "index_info",
    "index_list",
    "index_xinfo",
    "integrity_check",
    "journal_mode",
    "journal_size_limit",
    "legacy_alter_table",
    "locking_mode",
    "max_page_count",
    "mmap_size",
    "module_list",
    "optimize",
    "page_count",
    "page_size",
    "pragma_list",
    "query_only",
    "quick_check",
    "read_uncommitted",
    "recursive_triggers",
    "reverse_unordered_selects",
    "schema_version",
    "secure_delete",
    "short_column_names",
    "shrink_memory",
    "soft_heap_limit",
    "synchronous",
    "table_info",
    "table_list",
    "table_xinfo",
    "temp_store",
    "temp_store_directory",
    "threads",
    "trusted_schema",
    "user_version",
    "wal_autocheckpoint",
    "wal_checkpoint",
    "writable_schema",
];

/// `PRAGMA pragma_list`: every pragma the reference SQLite knows.
fn pragma_list() -> QueryResult {
    result(
        &["name"],
        PRAGMA_NAMES
            .iter()
            .map(|name| vec![Value::Text((*name).to_owned())])
            .collect(),
    )
}

/// `PRAGMA mmap_size`: this engine has no memory-mapped I/O, so both forms
/// report that zero bytes are mapped.
fn mmap_size() -> QueryResult {
    result(&["mmap_size"], vec![vec![Value::Integer(0)]])
}

/// `PRAGMA threads`: execution is single-threaded, so no worker threads can
/// be configured.
fn threads() -> QueryResult {
    result(&["threads"], vec![vec![Value::Integer(0)]])
}

/// `PRAGMA optimize`: ANALYZE is not implemented yet, so there are no
/// statistics to refresh.
fn optimize() -> QueryResult {
    result(&["optimize"], Vec::new())
}

/// Renders a default expression the way `table_info` shows it.
fn default_text(expr: &Expr) -> String {
    match expr {
        Expr::Parenthesized(inner) => inner.to_string(),
        // SQLite shows these keyword forms verbatim.
        Expr::Function { name, args, .. }
            if args.is_empty()
                && matches!(
                    name.to_ascii_lowercase().as_str(),
                    "current_date" | "current_time" | "current_timestamp"
                ) =>
        {
            name.to_ascii_uppercase()
        }
        other => other.to_string(),
    }
}

#[allow(clippy::too_many_lines)]
fn table_info(pager: &mut Pager, pragma: &Pragma, extended: bool) -> Result<QueryResult> {
    let mut columns = vec!["cid", "name", "type", "notnull", "dflt_value", "pk"];
    if extended {
        columns.push("hidden");
    }
    let Some(argument) = &pragma.value else {
        return Ok(result(&columns, Vec::new()));
    };
    let name = argument.text();

    if name.eq_ignore_ascii_case("sqlite_schema") || name.eq_ignore_ascii_case("sqlite_master") {
        let column_types = ["TEXT", "TEXT", "TEXT", "INT", "TEXT"];
        let rows = ["type", "name", "tbl_name", "rootpage", "sql"]
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let mut row = vec![
                    Value::Integer(index as i64),
                    Value::Text((*column).to_owned()),
                    Value::Text(column_types[index].to_owned()),
                    Value::Integer(0),
                    Value::Null,
                    Value::Integer(0),
                ];
                if extended {
                    row.push(Value::Integer(0));
                }
                row
            })
            .collect();
        return Ok(result(&columns, rows));
    }

    let entries = schema::load(pager)?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&name))
    else {
        return Ok(result(&columns, Vec::new()));
    };
    let Some(def) = pager.table_def(&entry.name)? else {
        return Ok(result(&columns, Vec::new()));
    };

    // 1-based primary key positions, like SQLite.
    let mut pk = vec![0i64; def.columns.len()];
    if let Some(index) = def.columns.iter().position(|column| column.rowid_alias) {
        pk[index] = 1;
    } else if let Some(auto) = def
        .auto_indexes
        .iter()
        .find(|auto| auto.origin == IndexOrigin::PrimaryKey)
    {
        for (position, indexed) in auto.columns.iter().enumerate() {
            // A repeated primary key column keeps its first position.
            if let Some(slot) = pk.get_mut(indexed.column)
                && *slot == 0
            {
                *slot = (position + 1) as i64;
            }
        }
    }

    let mut rows = Vec::with_capacity(def.columns.len());
    let mut visible = 0i64;
    for (index, column) in def.columns.iter().enumerate() {
        let generated = column.generated.as_ref();
        if generated.is_some() && !extended {
            continue;
        }
        // WITHOUT ROWID primary key columns are implicitly NOT NULL.
        let not_null = def.not_null.contains(&index) || (def.without_rowid && pk[index] > 0);
        let cid = if extended { index as i64 } else { visible };
        visible += 1;
        let mut row = vec![
            Value::Integer(cid),
            Value::Text(column.name.clone()),
            Value::Text(column.type_name.clone().unwrap_or_default()),
            Value::Integer(i64::from(not_null)),
            def.defaults
                .iter()
                .find(|(column, _)| *column == index)
                .map_or(Value::Null, |(_, expr)| Value::Text(default_text(expr))),
            Value::Integer(pk[index]),
        ];
        if extended {
            let hidden = match generated.map(|generated| generated.kind) {
                Some(GeneratedKind::Stored) => 3,
                Some(GeneratedKind::Virtual) => 2,
                None => 0,
            };
            row.push(Value::Integer(hidden));
        }
        rows.push(row);
    }
    Ok(result(&columns, rows))
}

fn index_list(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    let columns = ["seq", "name", "unique", "origin", "partial"];
    let Some(argument) = &pragma.value else {
        return Ok(result(&columns, Vec::new()));
    };
    let table_name = argument.text();
    let entries = schema::load(pager)?;
    let def = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&table_name))
        .and_then(|entry| entry.sql.as_deref())
        .map(parser::parse_table_def)
        .transpose()?;

    let mut explicit: Vec<Vec<Value>> = Vec::new();
    let mut automatic: Vec<(usize, Vec<Value>)> = Vec::new();
    // Newest index first, like SQLite.
    for entry in entries
        .iter()
        .rev()
        .filter(|entry| entry.kind == "index" && entry.table_name.eq_ignore_ascii_case(&table_name))
    {
        if let Some(sql) = entry.sql.as_deref() {
            let unique = parser::parse_index_def(sql).is_ok_and(|index| index.unique);
            explicit.push(index_row(entry.name.clone(), unique, "c"));
        } else {
            let number: usize = entry
                .name
                .rsplit('_')
                .next()
                .and_then(|number| number.parse().ok())
                .unwrap_or(0);
            let origin = match def
                .as_ref()
                .and_then(|def| def.auto_indexes.get(number.wrapping_sub(1)))
            {
                Some(auto) if auto.origin == IndexOrigin::PrimaryKey => "pk",
                _ => "u",
            };
            automatic.push((number, index_row(entry.name.clone(), true, origin)));
        }
    }

    // A WITHOUT ROWID primary key is a real index with no schema row.
    if let Some(def) = &def
        && def.without_rowid
        && let Some(position) = def
            .auto_indexes
            .iter()
            .position(|auto| auto.origin == IndexOrigin::PrimaryKey)
        && let Some(table) = entries
            .iter()
            .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&table_name))
    {
        let number = position + 1;
        if !automatic.iter().any(|(existing, _)| *existing == number) {
            automatic.push((
                number,
                index_row(
                    format!("sqlite_autoindex_{}_{}", table.name, number),
                    true,
                    "pk",
                ),
            ));
        }
    }
    automatic.sort_by_key(|entry| std::cmp::Reverse(entry.0));

    let mut rows: Vec<Vec<Value>> = Vec::new();
    for mut row in explicit
        .into_iter()
        .chain(automatic.into_iter().map(|(_, row)| row))
    {
        row[0] = Value::Integer(rows.len() as i64);
        rows.push(row);
    }
    Ok(result(&columns, rows))
}

/// One `index_list` row before sequencing.
fn index_row(name: String, unique: bool, origin: &str) -> Vec<Value> {
    vec![
        Value::Integer(0),
        Value::Text(name),
        Value::Integer(i64::from(unique)),
        Value::Text(origin.to_owned()),
        Value::Integer(0),
    ]
}

struct IndexKey {
    column: Option<usize>,
    collation: Collation,
    descending: bool,
}

#[allow(clippy::too_many_lines)]
fn index_info(pager: &mut Pager, pragma: &Pragma, extended: bool) -> Result<QueryResult> {
    let columns: &[&str] = if extended {
        &["seqno", "cid", "name", "desc", "coll", "key"]
    } else {
        &["seqno", "cid", "name"]
    };
    let Some(argument) = &pragma.value else {
        return Ok(result(columns, Vec::new()));
    };
    let index_name = argument.text();

    let entries = schema::load(pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "index" && entry.name.eq_ignore_ascii_case(&index_name));

    // A WITHOUT ROWID primary key is a real index without a schema row.
    let mut phantom: Option<(&schema::SchemaEntry, usize)> = None;
    if entry.is_none() {
        'search: for table in entries.iter().filter(|entry| entry.kind == "table") {
            let Some(sql) = table.sql.as_deref() else {
                continue;
            };
            let Ok(table_def) = parser::parse_table_def(sql) else {
                continue;
            };
            for number in 1..=table_def.auto_indexes.len() {
                if index_name
                    .eq_ignore_ascii_case(&format!("sqlite_autoindex_{}_{}", table.name, number))
                {
                    phantom = Some((table, number));
                    break 'search;
                }
            }
        }
    }
    let table_name = match (entry, &phantom) {
        (Some(entry), _) => entry.table_name.clone(),
        (None, Some((table, _))) => table.name.clone(),
        (None, None) => return Ok(result(columns, Vec::new())),
    };
    let def = entries
        .iter()
        .find(|table| table.kind == "table" && table.name.eq_ignore_ascii_case(&table_name))
        .and_then(|table| table.sql.as_deref())
        .map(parser::parse_table_def)
        .transpose()?;

    let keys: Vec<IndexKey> = if let Some((_, number)) = &phantom {
        def.as_ref()
            .and_then(|def| def.auto_indexes.get(number - 1))
            .map(|auto| {
                auto.columns
                    .iter()
                    .map(|indexed| IndexKey {
                        column: Some(indexed.column),
                        collation: indexed
                            .collation
                            .as_deref()
                            .and_then(Collation::from_name)
                            .unwrap_or_default(),
                        descending: indexed.descending,
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else if let Some(sql) = entry.and_then(|entry| entry.sql.as_deref()) {
        match parser::parse_index_def(sql) {
            Ok(create) => create
                .columns
                .iter()
                .map(|term| {
                    let column = def.as_ref().and_then(|def| {
                        def.columns
                            .iter()
                            .position(|candidate| candidate.name.eq_ignore_ascii_case(&term.name))
                    });
                    let collation = term
                        .collation
                        .as_deref()
                        .or_else(|| {
                            def.as_ref().zip(column).and_then(|(def, index)| {
                                def.columns.get(index)?.collation.as_deref()
                            })
                        })
                        .and_then(Collation::from_name)
                        .unwrap_or_default();
                    IndexKey {
                        column,
                        collation,
                        descending: term.descending,
                    }
                })
                .collect(),
            // Partial, expression or COLLATE indexes are not parsed yet.
            Err(_) => Vec::new(),
        }
    } else if let Some(def) = &def {
        let suffix: usize = index_name
            .rsplit('_')
            .next()
            .and_then(|number| number.parse().ok())
            .unwrap_or(0);
        def.auto_indexes
            .get(suffix.wrapping_sub(1))
            .map(|auto| {
                auto.columns
                    .iter()
                    .map(|indexed| IndexKey {
                        column: Some(indexed.column),
                        collation: indexed
                            .collation
                            .as_deref()
                            .and_then(Collation::from_name)
                            .unwrap_or_default(),
                        descending: indexed.descending,
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut rows = Vec::with_capacity(keys.len() + usize::from(extended));
    for (seqno, key) in keys.iter().enumerate() {
        let name = key
            .column
            .and_then(|index| def.as_ref()?.columns.get(index))
            .map_or(Value::Null, |column| Value::Text(column.name.clone()));
        let mut row = vec![
            Value::Integer(seqno as i64),
            Value::Integer(key.column.map_or(-1, |index| index as i64)),
            name,
        ];
        if extended {
            row.push(Value::Integer(i64::from(key.descending)));
            row.push(Value::Text(collation_name(key.collation).to_owned()));
            row.push(Value::Integer(1));
        }
        rows.push(row);
    }
    if extended {
        if let Some(def) = &def
            && def.without_rowid
        {
            // WITHOUT ROWID indexes end with the primary key columns.
            for pk in &def.primary_key {
                if keys.iter().any(|key| key.column == Some(pk.column)) {
                    continue;
                }
                let seqno = rows.len() as i64;
                let collation = pk
                    .collation
                    .as_deref()
                    .or_else(|| {
                        def.columns
                            .get(pk.column)
                            .and_then(|column| column.collation.as_deref())
                    })
                    .and_then(Collation::from_name)
                    .unwrap_or_default();
                rows.push(vec![
                    Value::Integer(seqno),
                    Value::Integer(pk.column as i64),
                    def.columns
                        .get(pk.column)
                        .map_or(Value::Null, |column| Value::Text(column.name.clone())),
                    Value::Integer(i64::from(pk.descending)),
                    Value::Text(collation_name(collation).to_owned()),
                    Value::Integer(0),
                ]);
            }
            // The primary key index also stores the remaining columns.
            if phantom.is_some() {
                for (index, column) in def.columns.iter().enumerate() {
                    if keys.iter().any(|key| key.column == Some(index)) {
                        continue;
                    }
                    let seqno = rows.len() as i64;
                    rows.push(vec![
                        Value::Integer(seqno),
                        Value::Integer(index as i64),
                        Value::Text(column.name.clone()),
                        Value::Integer(0),
                        Value::Text(
                            collation_name(
                                column
                                    .collation
                                    .as_deref()
                                    .and_then(Collation::from_name)
                                    .unwrap_or_default(),
                            )
                            .to_owned(),
                        ),
                        Value::Integer(0),
                    ]);
                }
            }
        } else {
            // The rowid column SQLite appends to index keys.
            rows.push(vec![
                Value::Integer(keys.len() as i64),
                Value::Integer(-1),
                Value::Null,
                Value::Integer(0),
                Value::Text("BINARY".to_owned()),
                Value::Integer(0),
            ]);
        }
    }
    Ok(result(columns, rows))
}

pub(super) fn integrity_check(
    pager: &mut Pager,
    pragma: &Pragma,
    column: &str,
) -> Result<QueryResult> {
    let mut problems = Vec::new();
    let limit = pragma
        .value
        .as_ref()
        .and_then(|value| value.integer().ok())
        .and_then(|limit| usize::try_from(limit).ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(100);

    // With a WAL the main file may be frozen at the last checkpoint, so
    // its length says nothing about the logical database size.
    if !pager.has_wal()
        && let Some(path) = pager.path()
        && let Ok(metadata) = std::fs::metadata(path)
    {
        let page_size = u64::from(pager.header().page_size);
        let file_pages = metadata.len() / page_size;
        if file_pages < u64::from(pager.db_size_pages()) {
            problems.push("database file is shorter than the header says".to_owned());
        }
    }

    let entries = schema::load(pager)?;
    for entry in entries.iter() {
        if entry.root_page == 0 {
            continue;
        }
        // WITHOUT ROWID tables are index b-trees.
        let is_index_tree = entry.kind == "index" || is_without_rowid(entry);
        let check = if is_index_tree {
            check_index(pager, entry.root_page)
        } else {
            table::scan(pager, entry.root_page).map(|_| ())
        };
        if let Err(err) = check {
            problems.push(format!("{} {}: {err}", entry.kind, entry.name));
        }
    }

    if let Err(err) = check_freelist(pager) {
        problems.push(err.to_string());
    }

    problems.truncate(limit);
    if problems.is_empty() {
        Ok(result(&[column], vec![vec![Value::Text("ok".to_owned())]]))
    } else {
        Ok(result(
            &[column],
            problems
                .into_iter()
                .map(|problem| vec![Value::Text(problem)])
                .collect(),
        ))
    }
}

/// Whether a schema entry is a WITHOUT ROWID table (an index b-tree).
fn is_without_rowid(entry: &schema::SchemaEntry) -> bool {
    entry
        .sql
        .as_deref()
        .filter(|sql| {
            sql.trim_start()
                .to_ascii_uppercase()
                .starts_with("CREATE TABLE")
        })
        .and_then(|sql| parser::parse_table_def(sql).ok())
        .is_some_and(|def| def.without_rowid)
}

fn check_index(pager: &mut Pager, root: u32) -> Result<()> {
    let mut cursor = IndexCursor::seek(pager, root, &[])?;
    while let Some(entry) = cursor.next_row() {
        let payload = entry?;
        crate::storage::record::parse(&payload)?;
    }
    Ok(())
}

fn check_freelist(pager: &mut Pager) -> Result<()> {
    let mut trunk = pager.header().freelist_trunk;
    let mut seen = 0u32;
    let mut visited = std::collections::HashSet::new();
    while trunk != 0 {
        if !visited.insert(trunk) {
            return Err(Error::Message("cycle in the freelist".to_owned()));
        }
        if trunk > pager.db_size_pages() {
            return Err(Error::Message("freelist page out of range".to_owned()));
        }
        seen += 1;
        let page = pager.read_page(trunk)?;
        let next = u32::from_be_bytes([page[0], page[1], page[2], page[3]]);
        let count = u32::from_be_bytes([page[4], page[5], page[6], page[7]]);
        seen = seen.saturating_add(count);
        trunk = next;
    }
    if seen != pager.header().freelist_pages {
        return Err(Error::Message(format!(
            "freelist count mismatch: {} != {}",
            seen,
            pager.header().freelist_pages
        )));
    }
    Ok(())
}
