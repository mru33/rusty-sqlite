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
//! | `analysis_limit` | implemented-noop | stored and echoed; ANALYZE is not implemented |
//! | `application_id` | implemented-real | header field 68 |
//! | `auto_vacuum` | implemented-real | header fields 52/64; the setter applies on an empty database and is deferred to VACUUM otherwise |
//! | `automatic_index` | implemented-noop | stored and reported; the planner does not use it yet |
//! | `busy_timeout` | implemented-noop | stored and echoed; lock waits happen at open, before the pragma can matter |
//! | `cache_size` | implemented-real | connection page-cache size |
//! | `cache_spill` | implemented-noop | stored and reported; the page cache never spills early |
//! | `case_sensitive_like` | implemented-noop | stored; LIKE has no per-connection flag yet (setter-only in SQLite) |
//! | `cell_size_check` | implemented-noop | debug-only b-tree check; no effect in release builds |
//! | `checkpoint_fullfsync` | implemented-noop | only meaningful where full fsync exists; no effect on Linux |
//! | `collation_list` | implemented-real | decimal, BINARY, NOCASE, RTRIM, uint, in SQLite's registration order |
//! | `compile_options` | implemented-real | the build options of this engine, from `crate::compile_options` |
//! | `count_changes` | implemented-noop | stored; result formatting lives in the executor |
//! | `data_version` | implemented-real | increments on another connection's commit, never on our own writes; WAL changes are only seen at checkpoint |
//! | `database_list` | implemented-real | main plus attached databases |
//! | `default_cache_size` | implemented-real | header field 48 and the live cache size |
//! | `defer_foreign_keys` | implemented-real | it resets at the end of each statement transaction (documented gap) |
//! | `empty_result_callbacks` | implemented-noop | stored; C-API callback flag |
//! | `encoding` | implemented-real | read from the header; the setter applies only to an empty schema (reopening an empty file still shows UTF-8 in SQLite); UTF-16LE/BE databases are read and written |
//! | `foreign_key_check` | implemented-real | |
//! | `foreign_key_list` | implemented-real | |
//! | `foreign_keys` | implemented-real | |
//! | `freelist_count` | implemented-real | read-only; a setter returns the current value, like SQLite |
//! | `full_column_names` | implemented-noop | stored; result-column naming lives in the executor |
//! | `fullfsync` | implemented-noop | no effect outside macOS |
//! | `function_list` | implemented-real | derived from the function registry; flags only track the deterministic bit |
//! | `hard_heap_limit` | implemented-noop | stored and echoed; no allocator limit hook |
//! | `ignore_check_constraints` | implemented-noop | stored; CHECK evaluation has no bypass flag yet |
//! | `incremental_vacuum` | implemented-real | drives the auto-vacuum page reclaim |
//! | `index_info` | implemented-real | partial and expression indexes report no rows (gap) |
//! | `index_list` | implemented-real | partial indexes report partial=1 |
//! | `index_xinfo` | implemented-real | same gap as `index_info` |
//! | `integrity_check` | implemented-real | |
//! | `journal_mode` | implemented-real | delete/truncate/persist/memory/wal switch for real; OFF is refused like the oracle |
//! | `journal_size_limit` | implemented-real | stored and echoed; a PERSIST-mode journal is truncated to it after commit |
//! | `legacy_alter_table` | implemented-noop | stored; ALTER TABLE always rewrites |
//! | `locking_mode` | implemented-noop | stored and reported; file locks are taken at open |
//! | `max_page_count` | implemented-real | enforced by page allocation |
//! | `mmap_size` | implemented-noop | stored and reported as a hint; no memory-mapped I/O, and an in-memory database reports no row |
//! | `module_list` | implemented-real | the registered virtual-table modules |
//! | `optimize` | implemented-noop | statistics are refreshed by ANALYZE |
//! | `page_count` | implemented-real | the setter returns the current count, like SQLite; an empty file reports 1 page where SQLite reports 0 (pager gap) |
//! | `page_size` | implemented-real | a setter on a non-empty database is a request applied by VACUUM |
//! | `pragma_list` | implemented-real | the 66 oracle names |
//! | `query_only` | implemented-real | every write path refuses with a readonly error |
//! | `quick_check` | implemented-real | |
//! | `read_uncommitted` | implemented-noop | stored; only meaningful with a shared cache |
//! | `recursive_triggers` | implemented-real | |
//! | `reverse_unordered_selects` | implemented-noop | stored; output order lives in the executor |
//! | `schema_version` | implemented-real | the setter is ignored like SQLite 3.55; the read is truncated to i32 |
//! | `secure_delete` | implemented-real | page-level: freed pages are zeroed; deleted cell bytes inside a page are not yet overwritten |
//! | `short_column_names` | implemented-noop | stored; result-column naming lives in the executor |
//! | `shrink_memory` | implemented-noop | frees caches; our cache is already bounded |
//! | `soft_heap_limit` | implemented-noop | stored and echoed; no allocator limit hook |
//! | `synchronous` | implemented-real | names and numbers follow SQLite's `(level+1)&7` mapping |
//! | `table_info` | implemented-real | view columns carry derived types; unqualified lookup searches TEMP, MAIN and attached databases |
//! | `table_list` | implemented-real | lists MAIN, TEMP and attached databases including virtual and shadow tables |
//! | `table_xinfo` | implemented-real | same gap as `table_info` |
//! | `temp_store` | implemented-real | MEMORY uses the in-memory pager, FILE a private temp file |
//! | `temp_store_directory` | implemented-real | where a FILE TEMP database is created |
//! | `threads` | implemented-noop | stored and echoed; the engine is single-threaded |
//! | `trusted_schema` | implemented-noop | stored; schema functions are not guarded yet |
//! | `user_version` | implemented-real | |
//! | `wal_autocheckpoint` | implemented-real | the frame threshold for the automatic checkpoint after a WAL commit |
//! | `wal_checkpoint` | implemented-real | every mode checkpoints and restarts the log; the mode names are not distinguished |
//! | `writable_schema` | implemented-noop | the flag round-trips and resets at transaction end; direct `sqlite_schema` editing is still refused |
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

/// Whether a pragma is connection-wide, so a schema prefix is ignored.
fn connection_wide_pragma(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "foreign_keys"
            | "recursive_triggers"
            | "defer_foreign_keys"
            | "query_only"
            | "case_sensitive_like"
            | "read_uncommitted"
            | "reverse_unordered_selects"
            | "ignore_check_constraints"
            | "legacy_alter_table"
            | "trusted_schema"
            | "writable_schema"
            | "full_column_names"
            | "short_column_names"
            | "count_changes"
            | "empty_result_callbacks"
            | "checkpoint_fullfsync"
            | "fullfsync"
            | "threads"
            | "soft_heap_limit"
            | "hard_heap_limit"
    )
}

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

fn collation_name(collation: Collation) -> std::borrow::Cow<'static, str> {
    collation.name()
}

/// Runs a table-valued pragma function such as `pragma_table_info('u','aux')`.
///
/// Returns `None` when `function_name` is not a known pragma name.
pub(in crate::exec) fn table_valued(
    pager: &mut Pager,
    function_name: &str,
    args: &[Value],
) -> Result<Option<QueryResult>> {
    let Some(pragma_name) = function_name
        .get("pragma_".len()..)
        .filter(|_| function_name.len() >= "pragma_".len())
        .filter(|_| function_name[.."pragma_".len()].eq_ignore_ascii_case("pragma_"))
    else {
        return Ok(None);
    };
    if !PRAGMA_NAMES
        .iter()
        .any(|known| known.eq_ignore_ascii_case(pragma_name))
    {
        return Ok(None);
    }
    let to_value = |value: &Value| match value {
        Value::Null => None,
        Value::Integer(number) => Some(PragmaValue::Integer(*number)),
        Value::Real(number) => Some(PragmaValue::Real(*number)),
        Value::Text(text) => Some(PragmaValue::Text(text.clone())),
        Value::Blob(bytes) => Some(PragmaValue::Blob(bytes.clone())),
    };
    let value = args.first().and_then(to_value);
    let schema = args.get(1).and_then(|arg| match arg {
        Value::Null => None,
        other => Some(other.to_cli_string()),
    });
    let pragma = Pragma {
        schema,
        name: pragma_name.to_owned(),
        value,
    };
    execute(pager, &pragma).map(Some)
}

/// Runs a `PRAGMA` statement. Unknown pragmas return no rows, like SQLite.
#[allow(clippy::too_many_lines)]
pub fn execute(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    if pragma.name.eq_ignore_ascii_case("database_list") {
        return Ok(database_list(pager));
    }
    if pragma.name.eq_ignore_ascii_case("table_list") {
        return table_list(pager, pragma);
    }
    // Connection-wide pragmas ignore a schema prefix, like SQLite.
    if pragma.schema.is_some() && connection_wide_pragma(&pragma.name) {
        let mut inner = pragma.clone();
        inner.schema = None;
        return execute(pager, &inner);
    }
    if let Some(schema_name) = &pragma.schema {
        if schema_name.eq_ignore_ascii_case("main") {
            // Fall through to the main pager.
        } else if schema_name.eq_ignore_ascii_case("temp") {
            let metadata_kind = match pragma.name.to_ascii_lowercase().as_str() {
                "table_info" | "table_xinfo" | "foreign_key_list" => Some(&["table", "view"][..]),
                "index_list" | "index_info" | "index_xinfo" => Some(&["index"][..]),
                _ => None,
            };
            if let Some(kinds) = metadata_kind {
                let name = pragma.value.as_ref().map(PragmaValue::text);
                let exists = match (&name, pager.temp_schema_entries()?) {
                    (Some(name), Some(entries)) => entries.iter().any(|entry| {
                        kinds.iter().any(|kind| entry.kind == *kind)
                            && entry.name.eq_ignore_ascii_case(name)
                    }),
                    _ => false,
                };
                let mut inner = pragma.clone();
                inner.schema = None;
                if exists {
                    // Let the root handler find the TEMP object first, so view
                    // expansion sees the whole connection.
                    return execute(pager, &inner);
                }
                inner.value = None;
                return execute(pager, &inner);
            }
            pager.ensure_temp()?;
            let mut inner = pragma.clone();
            inner.schema = None;
            let sub = pager
                .temp_pager_mut()
                .ok_or_else(|| Error::Message("unknown database temp".to_owned()))?;
            return execute(sub, &inner);
        } else {
            let Some(index) = pager.attached_index(schema_name) else {
                return Err(Error::Message(format!("unknown database {schema_name}")));
            };
            let mut inner = pragma.clone();
            inner.schema = None;
            let sub = pager
                .attached_mut(index)
                .ok_or_else(|| Error::Message(format!("unknown database {schema_name}")))?;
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
        // SQLite 3.55 keeps this pragma for compatibility but ignores the
        // setter, so the schema cookie only moves when the schema changes.
        "schema_version" => {
            if pragma.value.is_some() {
                Ok(empty())
            } else {
                Ok(result(
                    &["schema_version"],
                    vec![vec![Value::Integer(i64::from(
                        pager.header().schema_cookie as i32,
                    ))]],
                ))
            }
        }
        "page_size" => page_size(pager, pragma),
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
        "mmap_size" => Ok(mmap_size(pager, pragma)),
        "threads" => Ok(echo_int(
            pager,
            pragma,
            "threads",
            |pager| pager.settings().threads,
            |pager, value| pager.settings_mut().threads = value.max(0),
        )),
        "optimize" => Ok(optimize(pager, pragma)),
        "shrink_memory" => {
            pager.shrink_memory();
            Ok(empty())
        }
        "busy_timeout" => Ok(echo_int(
            pager,
            pragma,
            "timeout",
            |pager| pager.settings().busy_timeout_ms as i64,
            |pager, value| pager.settings_mut().busy_timeout_ms = value.max(0) as u64,
        )),
        "cache_spill" => Ok(silent_int(
            pager,
            pragma,
            "cache_spill",
            |pager| i64::from(pager.settings().cache_spill),
            |pager, value| {
                let spill =
                    i32::try_from(value).unwrap_or(if value < 0 { i32::MIN } else { i32::MAX });
                pager.settings_mut().cache_spill = spill;
            },
        )),
        "journal_size_limit" => Ok(echo_int(
            pager,
            pragma,
            "journal_size_limit",
            |pager| pager.settings().journal_size_limit,
            |pager, value| pager.settings_mut().journal_size_limit = value,
        )),
        "data_version" => Ok(result(
            &["data_version"],
            vec![vec![Value::Integer(i64::from(pager.data_version()))]],
        )),
        "query_only" => Ok(stored_bool(
            pager,
            pragma,
            "query_only",
            |pager| pager.settings().query_only,
            |pager, value| pager.settings_mut().query_only = value,
        )),
        "secure_delete" => Ok(secure_delete(pager, pragma)),
        "temp_store" => Ok(temp_store(pager, pragma)),
        "temp_store_directory" => Ok(temp_store_directory(pager, pragma)),
        "wal_autocheckpoint" => Ok(echo_int(
            pager,
            pragma,
            "wal_autocheckpoint",
            |pager| i64::from(pager.settings().wal_autocheckpoint),
            |pager, value| {
                pager.settings_mut().wal_autocheckpoint = u32::try_from(value.max(0)).unwrap_or(0);
            },
        )),
        "locking_mode" => Ok(locking_mode(pager, pragma)),
        "max_page_count" => Ok(max_page_count(pager, pragma)),
        "read_uncommitted" => Ok(stored_bool(
            pager,
            pragma,
            "read_uncommitted",
            |pager| pager.settings().read_uncommitted,
            |pager, value| pager.settings_mut().read_uncommitted = value,
        )),
        "reverse_unordered_selects" => Ok(stored_bool(
            pager,
            pragma,
            "reverse_unordered_selects",
            |pager| pager.settings().reverse_unordered_selects,
            |pager, value| pager.settings_mut().reverse_unordered_selects = value,
        )),
        "automatic_index" => Ok(stored_bool(
            pager,
            pragma,
            "automatic_index",
            |pager| pager.settings().automatic_index,
            |pager, value| pager.settings_mut().automatic_index = value,
        )),
        "count_changes" => Ok(stored_bool(
            pager,
            pragma,
            "count_changes",
            |pager| pager.settings().count_changes,
            |pager, value| pager.settings_mut().count_changes = value,
        )),
        "full_column_names" => Ok(stored_bool(
            pager,
            pragma,
            "full_column_names",
            |pager| pager.settings().full_column_names,
            |pager, value| pager.settings_mut().full_column_names = value,
        )),
        "short_column_names" => Ok(stored_bool(
            pager,
            pragma,
            "short_column_names",
            |pager| pager.settings().short_column_names,
            |pager, value| pager.settings_mut().short_column_names = value,
        )),
        "empty_result_callbacks" => Ok(stored_bool(
            pager,
            pragma,
            "empty_result_callbacks",
            |pager| pager.settings().empty_result_callbacks,
            |pager, value| pager.settings_mut().empty_result_callbacks = value,
        )),
        "legacy_alter_table" => Ok(stored_bool(
            pager,
            pragma,
            "legacy_alter_table",
            |pager| pager.settings().legacy_alter_table,
            |pager, value| pager.settings_mut().legacy_alter_table = value,
        )),
        "trusted_schema" => Ok(stored_bool(
            pager,
            pragma,
            "trusted_schema",
            |pager| pager.settings().trusted_schema,
            |pager, value| pager.settings_mut().trusted_schema = value,
        )),
        "ignore_check_constraints" => Ok(stored_bool(
            pager,
            pragma,
            "ignore_check_constraints",
            |pager| pager.settings().ignore_check_constraints,
            |pager, value| pager.settings_mut().ignore_check_constraints = value,
        )),
        "cell_size_check" => Ok(stored_bool(
            pager,
            pragma,
            "cell_size_check",
            |pager| pager.settings().cell_size_check,
            |pager, value| pager.settings_mut().cell_size_check = value,
        )),
        "fullfsync" => Ok(stored_bool(
            pager,
            pragma,
            "fullfsync",
            |pager| pager.settings().fullfsync,
            |pager, value| pager.settings_mut().fullfsync = value,
        )),
        "checkpoint_fullfsync" => Ok(stored_bool(
            pager,
            pragma,
            "checkpoint_fullfsync",
            |pager| pager.settings().checkpoint_fullfsync,
            |pager, value| pager.settings_mut().checkpoint_fullfsync = value,
        )),
        "case_sensitive_like" => {
            if let Some(value) = &pragma.value {
                pager.settings_mut().case_sensitive_like = boolean_value(value);
            }
            Ok(empty())
        }
        "analysis_limit" => Ok(echo_int(
            pager,
            pragma,
            "analysis_limit",
            |pager| i64::from(pager.settings().analysis_limit),
            |pager, value| {
                // A negative value leaves the current limit unchanged.
                if value >= 0 {
                    pager.settings_mut().analysis_limit = u32::try_from(value).unwrap_or(u32::MAX);
                }
            },
        )),
        "hard_heap_limit" => Ok(echo_int(
            pager,
            pragma,
            "hard_heap_limit",
            |pager| pager.settings().hard_heap_limit,
            |pager, value| {
                let hard = value.max(0);
                let settings = pager.settings_mut();
                settings.hard_heap_limit = hard;
                // The soft limit never exceeds the hard one; its default
                // follows the hard limit once that is lowered.
                if settings.soft_heap_limit == 0 || settings.soft_heap_limit > hard {
                    settings.soft_heap_limit = hard;
                }
            },
        )),
        "soft_heap_limit" => Ok(echo_int(
            pager,
            pragma,
            "soft_heap_limit",
            |pager| pager.settings().soft_heap_limit,
            |pager, value| pager.settings_mut().soft_heap_limit = value.max(0),
        )),
        "writable_schema" => Ok(stored_bool(
            pager,
            pragma,
            "writable_schema",
            |pager| pager.settings().writable_schema,
            |pager, value| pager.settings_mut().writable_schema = value,
        )),
        "integrity_check" => integrity_check(pager, pragma, "integrity_check"),
        "quick_check" => integrity_check(pager, pragma, "quick_check"),
        "wal_checkpoint" => wal_checkpoint(pager),
        "table_list" => table_list(pager, pragma),
        _ => Ok(empty()),
    }
}

fn table_list(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    let columns = ["schema", "name", "type", "ncol", "wr", "strict"];
    let filter = pragma.value.as_ref().map(PragmaValue::text);
    let mut rows = Vec::new();
    let schema_filter = pragma.schema.as_deref();
    let mut saw_schema = schema_filter.is_none();
    if schema_filter.is_none_or(|name| name.eq_ignore_ascii_case("main")) {
        saw_schema = true;
        rows.extend(table_list_pager(
            pager,
            "main",
            "sqlite_schema",
            filter.as_deref(),
        )?);
    }
    if schema_filter.is_none_or(|name| name.eq_ignore_ascii_case("temp")) {
        saw_schema = true;
        if let Some(temp) = pager.temp_pager_mut() {
            rows.extend(table_list_pager(
                temp,
                "temp",
                "sqlite_temp_schema",
                filter.as_deref(),
            )?);
        } else if filter
            .as_deref()
            .is_none_or(|name| "sqlite_temp_master".eq_ignore_ascii_case(name))
        {
            rows.push(vec![
                Value::Text("temp".to_owned()),
                Value::Text("sqlite_temp_schema".to_owned()),
                Value::Text("table".to_owned()),
                Value::Integer(5),
                Value::Integer(0),
                Value::Integer(0),
            ]);
        }
    }
    for index in 0..pager.attached_databases().len() {
        let name = pager.attached_databases()[index].name().to_owned();
        if let Some(filter_name) = schema_filter
            && !name.eq_ignore_ascii_case(filter_name)
        {
            continue;
        }
        saw_schema = true;
        let sub = pager
            .attached_mut(index)
            .ok_or_else(|| Error::Message(format!("unknown database {name}")))?;
        rows.extend(table_list_pager(
            sub,
            &name,
            "sqlite_schema",
            filter.as_deref(),
        )?);
    }
    if !saw_schema {
        return Err(Error::Message(format!(
            "unknown database {}",
            schema_filter.unwrap_or("")
        )));
    }
    Ok(result(&columns, rows))
}

/// One schema's rows of `PRAGMA table_list`.
fn table_list_pager(
    pager: &mut Pager,
    schema_name: &str,
    schema_table: &str,
    filter: Option<&str>,
) -> Result<Vec<Vec<Value>>> {
    let entries = schema::load(pager)?;
    let mut shadows: Vec<String> = Vec::new();
    for entry in entries.iter() {
        if entry.kind == "table"
            && let Some(sql) = entry.sql.as_deref()
            && schema::is_create_virtual_table(sql)
        {
            shadows.extend(crate::exec::executor::vtab::shadow_names(sql, &entry.name));
        }
    }
    let mut rows = Vec::new();
    // Newest object first, like SQLite.
    for entry in entries.iter().rev() {
        if !matches!(entry.kind.as_str(), "table" | "view") {
            continue;
        }
        if filter.is_some_and(|name| !entry.name.eq_ignore_ascii_case(name)) {
            continue;
        }
        let sql = entry.sql.as_deref();
        let virtual_table =
            entry.kind == "table" && sql.is_some_and(schema::is_create_virtual_table);
        let shadow = entry.kind == "table"
            && shadows
                .iter()
                .any(|shadow| shadow.eq_ignore_ascii_case(&entry.name));
        let (kind, ncol, wr, strict) = if virtual_table {
            let ncol = sql
                .and_then(crate::exec::executor::vtab::parse_virtual_sql)
                .and_then(|create| {
                    crate::exec::executor::vtab::table_schema(
                        pager,
                        &create.module,
                        &entry.name,
                        &crate::exec::executor::vtab::stored_args(&create.args),
                    )
                    .ok()
                })
                .map_or(0, |schema| {
                    schema
                        .columns
                        .iter()
                        .filter(|column| column.hidden != crate::ext::Hidden::NotUsed)
                        .count()
                });
            ("virtual", ncol, 0, 0)
        } else if entry.kind == "view" {
            // Execute the view so wildcards expand.
            let ncol = super::executor::view_columns(pager, &entry.name)
                .map_or(0, |columns| columns.len());
            ("view", ncol, 0, 0)
        } else {
            let (ncol, wr, strict) = match sql.and_then(|sql| parser::parse_table_def(sql).ok()) {
                Some(def) => (
                    def.columns.len(),
                    i64::from(def.without_rowid),
                    i64::from(def.strict),
                ),
                None => (0, 0, 0),
            };
            (if shadow { "shadow" } else { "table" }, ncol, wr, strict)
        };
        rows.push(vec![
            Value::Text(schema_name.to_owned()),
            Value::Text(entry.name.clone()),
            Value::Text(kind.to_owned()),
            Value::Integer(ncol as i64),
            Value::Integer(wr),
            Value::Integer(strict),
        ]);
    }
    // SQLite's table_list(name) filter matches the legacy schema-table name
    // (sqlite_master / sqlite_temp_master), not the canonical sqlite_schema
    // name, even though the row is reported as sqlite_schema.
    let legacy_schema_table = if schema_table.eq_ignore_ascii_case("sqlite_temp_schema") {
        "sqlite_temp_master"
    } else {
        "sqlite_master"
    };
    if filter.is_none_or(|name| legacy_schema_table.eq_ignore_ascii_case(name)) {
        rows.push(vec![
            Value::Text(schema_name.to_owned()),
            Value::Text(schema_table.to_owned()),
            Value::Text("table".to_owned()),
            Value::Integer(5),
            Value::Integer(0),
            Value::Integer(0),
        ]);
    }
    Ok(rows)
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
    match outside_implicit_transaction(pager, Pager::checkpoint) {
        Ok(()) => Ok(result(
            &columns,
            vec![vec![
                Value::Integer(0),
                Value::Integer(log),
                Value::Integer(log),
            ]],
        )),
        // A checkpoint that cannot run (open transaction, foreign index or
        // readers holding the database) reports busy.
        Err(err)
            if matches!(&err, Error::Unsupported(_))
                || matches!(&err, Error::Message(message) if message == "database is locked") =>
        {
            Ok(result(
                &columns,
                vec![vec![
                    Value::Integer(1),
                    Value::Integer(log),
                    Value::Integer(0),
                ]],
            ))
        }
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
fn page_size(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    if let Some(value) = &pragma.value {
        if let Ok(size) = value.integer()
            && let Ok(size) = u32::try_from(size)
        {
            // An empty database changes immediately; otherwise the request
            // waits for VACUUM.
            pager.set_page_size_now(size)?;
            if pager.header().page_size != size {
                pager.set_pending_page_size(size);
            }
        }
        return Ok(empty());
    }
    Ok(result(
        &["page_size"],
        vec![vec![Value::Integer(i64::from(pager.header().page_size))]],
    ))
}

/// `PRAGMA encoding`: the header's text encoding. Like SQLite, the setter
/// only applies while the database has no schema yet.
fn encoding(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    if let Some(value) = &pragma.value {
        let Some(encoding) = text_encoding(&value.text()) else {
            return Ok(empty());
        };
        if pager.db_size_pages() <= 1 && schema::load(pager)?.is_empty() {
            // SQLite stages the encoding until the database is first
            // written: reopening an otherwise empty file still reports
            // UTF-8, while this connection already sees the new one.
            pager.stage_text_encoding(encoding)?;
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

/// The integer value of a pragma argument with SQLite's `atoi` fallback:
/// text that is not a number counts as zero.
fn pragma_i64(value: &PragmaValue) -> i64 {
    match value {
        PragmaValue::Integer(value) => *value,
        PragmaValue::Real(value) => *value as i64,
        _ => i64::from(atoi(&value.text())),
    }
}

/// Stores an integer setting and reports the value afterwards, for pragmas
/// whose setter echoes the resulting value (`busy_timeout`, `analysis_limit`).
fn echo_int(
    pager: &mut Pager,
    pragma: &Pragma,
    column: &str,
    get: impl Fn(&Pager) -> i64,
    set: impl Fn(&mut Pager, i64),
) -> QueryResult {
    if let Some(value) = &pragma.value {
        set(pager, pragma_i64(value));
    }
    result(&[column], vec![vec![Value::Integer(get(pager))]])
}

/// Stores an integer setting whose setter returns no row.
fn silent_int(
    pager: &mut Pager,
    pragma: &Pragma,
    column: &str,
    get: impl Fn(&Pager) -> i64,
    set: impl Fn(&mut Pager, i64),
) -> QueryResult {
    if let Some(value) = &pragma.value {
        set(pager, pragma_i64(value));
        return empty();
    }
    result(&[column], vec![vec![Value::Integer(get(pager))]])
}

/// Stores a boolean setting; the setter returns no row and the read reports
/// the value as 0 or 1.
fn stored_bool(
    pager: &mut Pager,
    pragma: &Pragma,
    column: &str,
    get: impl Fn(&Pager) -> bool,
    set: impl Fn(&mut Pager, bool),
) -> QueryResult {
    if let Some(value) = &pragma.value {
        set(pager, boolean_value(value));
        return empty();
    }
    result(&[column], vec![vec![Value::Integer(i64::from(get(pager)))]])
}

/// `PRAGMA secure_delete`: 0 off, 1 on, 2 fast. A numeric argument is a
/// boolean (2 reports as 1), while the name `FAST` selects mode 2.
fn secure_delete(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    if let Some(value) = &pragma.value {
        let mode = if value.text().eq_ignore_ascii_case("fast") {
            2
        } else {
            u8::from(boolean_value(value))
        };
        pager.settings_mut().secure_delete = mode;
    }
    // The setter reports the mode in force too, like SQLite.
    result(
        &["secure_delete"],
        vec![vec![Value::Integer(i64::from(
            pager.settings().secure_delete,
        ))]],
    )
}

/// `PRAGMA temp_store`: 0 default, 1 file, 2 memory. Unknown values fall back
/// to 0, like SQLite.
fn temp_store(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    if let Some(value) = &pragma.value {
        // The symbolic names are accepted as well as the numbers.
        let store = match value.text().to_ascii_lowercase().as_str() {
            "default" => 0,
            "file" => 1,
            "memory" => 2,
            _ => pragma_i64(value),
        };
        // Out-of-range values fall back to the default, like SQLite.
        let store = if (0..=2).contains(&store) {
            store as u8
        } else {
            0
        };
        if pager.settings().temp_store != store {
            pager.settings_mut().temp_store = store;
            // SQLite closes the TEMP database when the store changes, so
            // every temp object is lost.
            pager.discard_temp();
        }
        return empty();
    }
    result(
        &["temp_store"],
        vec![vec![Value::Integer(i64::from(pager.settings().temp_store))]],
    )
}

/// `PRAGMA temp_store_directory`: a fresh connection reports no row; after a
/// setter the stored directory is reported back.
fn temp_store_directory(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    if let Some(value) = &pragma.value {
        // An empty string resets the directory, like SQLite.
        let directory = value.text();
        pager.settings_mut().temp_store_directory = if directory.is_empty() {
            None
        } else {
            Some(directory)
        };
        return empty();
    }
    match &pager.settings().temp_store_directory {
        Some(directory) => result(
            &["temp_store_directory"],
            vec![vec![Value::Text(directory.clone())]],
        ),
        None => empty(),
    }
}

/// `PRAGMA locking_mode`: NORMAL or EXCLUSIVE, echoed by the setter.
fn locking_mode(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    use crate::storage::vfs::LockingMode;
    if let Some(value) = &pragma.value {
        // Only the two known names change the mode; anything else keeps it.
        let name = value.text();
        if name.eq_ignore_ascii_case("exclusive") {
            pager.settings_mut().locking_mode = LockingMode::Exclusive;
        } else if name.eq_ignore_ascii_case("normal") {
            pager.settings_mut().locking_mode = LockingMode::Normal;
        }
    }
    let name = match pager.settings().locking_mode {
        LockingMode::Normal => "normal",
        LockingMode::Exclusive => "exclusive",
    };
    result(&["locking_mode"], vec![vec![Value::Text(name.to_owned())]])
}

/// `PRAGMA max_page_count`: the setter stores a limit and reports it.
fn max_page_count(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    let limit = match &pragma.value {
        Some(value) => pager.set_max_page_count(pragma_i64(value)),
        None => pager.max_page_count(),
    };
    result(
        &["max_page_count"],
        vec![vec![Value::Integer(i64::from(limit))]],
    )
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

/// `PRAGMA journal_mode`: reads or switches the journal mode.
///
/// Switching to WAL writes the header's file-format versions and creates the
/// log; leaving WAL checkpoints and removes it. The other rollback modes only
/// change how the journal is cleaned up after a commit.
fn journal_mode(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    fn row(pager: &Pager) -> QueryResult {
        result(
            &["journal_mode"],
            vec![vec![Value::Text(pager.effective_journal_mode().to_owned())]],
        )
    }
    let Some(value) = &pragma.value else {
        return Ok(row(pager));
    };
    let target = value.text().to_ascii_lowercase();
    // This SQLite build never accepts OFF: the pragma reports the current
    // mode instead of changing it.
    if target == "off" {
        return Ok(row(pager));
    }
    if !matches!(
        target.as_str(),
        "delete" | "truncate" | "persist" | "memory" | "wal"
    ) {
        return Err(Error::Message(format!("unknown journal mode: {target}")));
    }
    // An in-memory database always uses a memory journal.
    if pager.is_memory() {
        return Ok(row(pager));
    }

    outside_implicit_transaction(pager, |pager| {
        if target == "wal" {
            pager.enter_wal_mode()
        } else {
            pager.leave_wal_mode(&target)
        }
    })?;
    Ok(row(pager))
}

/// Runs `operation` with the pager outside the implicit transaction the
/// executor opened for this statement, then opens a fresh one for it to
/// close. Pager operations that refuse an open transaction (journal mode
/// switches, checkpoints) use this.
fn outside_implicit_transaction<T>(
    pager: &mut Pager,
    operation: impl FnOnce(&mut Pager) -> Result<T>,
) -> Result<T> {
    let implicit =
        pager.in_transaction() && !pager.explicit_transaction() && pager.savepoint_count() == 0;
    if implicit {
        pager.commit_transaction()?;
    }
    let outcome = operation(pager);
    if implicit {
        pager.begin()?;
    }
    outcome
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
    let Some(table_name) = pragma.value.as_ref().map(PragmaValue::text) else {
        return Ok(empty());
    };
    let Some((database, entry)) = find_pragma_object(pager, &table_name, &["table"])? else {
        return Ok(empty());
    };
    with_pragma_database(pager, database, |sub| foreign_key_list_in(sub, &entry.name))
}

fn foreign_key_list_in(pager: &mut Pager, table: &str) -> Result<QueryResult> {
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
    let Some(def) = pager.table_def(table)? else {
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
    let options = crate::compile_options::COMPILE_OPTIONS;
    result(
        &["compile_options"],
        options
            .iter()
            .map(|option| vec![Value::Text((*option).to_owned())])
            .collect(),
    )
}

/// `PRAGMA collation_list`: the collations this engine implements, in the
/// order SQLite registers them.
fn collation_list() -> QueryResult {
    let mut rows: Vec<Vec<Value>> = crate::storage::record::BUILTIN_COLLATIONS
        .iter()
        .enumerate()
        .map(|(seq, collation)| {
            vec![
                Value::Integer(seq as i64),
                Value::Text(collation_name(*collation).into_owned()),
            ]
        })
        .collect();
    // Host-registered collations follow the built-ins.
    for name in crate::storage::record::custom_collation_names() {
        rows.push(vec![
            Value::Integer(rows.len() as i64),
            Value::Text(name),
        ]);
    }
    result(&["seq", "name"], rows)
}

/// `PRAGMA module_list`: virtual table modules registered on this connection.
fn module_list() -> QueryResult {
    crate::exec::executor::vtab::ensure_builtins();
    result(
        &["name"],
        crate::ext::module_names()
            .into_iter()
            .map(|name| vec![Value::Text(name.to_owned())])
            .collect(),
    )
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

/// `PRAGMA mmap_size`: the value round-trips, but this engine does no
/// memory-mapped I/O, so it is only a hint. An in-memory database has no file
/// to map and reports no row at all, like SQLite.
///
/// A value above the largest size the build allows is clamped, like SQLite.
fn mmap_size(pager: &mut Pager, pragma: &Pragma) -> QueryResult {
    if pager.is_memory() {
        return empty();
    }
    if let Some(value) = &pragma.value {
        pager.settings_mut().mmap_size =
            pragma_i64(value).clamp(0, crate::storage::pager::MAX_MMAP_SIZE);
    }
    result(
        &["mmap_size"],
        vec![vec![Value::Integer(pager.settings().mmap_size)]],
    )
}

/// `PRAGMA optimize`: ANALYZE is not implemented yet, so there are no
/// statistics to refresh. It still accepts its optional mask argument.
fn optimize(_pager: &mut Pager, _pragma: &Pragma) -> QueryResult {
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

/// Which database a schema lookup met first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PragmaDatabase {
    Main,
    Temp,
    Attached(usize),
}

/// Runs `f` on the pager of `database`.
fn with_pragma_database<R>(
    pager: &mut Pager,
    database: PragmaDatabase,
    f: impl FnOnce(&mut Pager) -> Result<R>,
) -> Result<R> {
    match database {
        PragmaDatabase::Main => f(pager),
        PragmaDatabase::Temp => f(pager
            .temp_pager_mut()
            .ok_or_else(|| Error::Message("unknown database temp".to_owned()))?),
        PragmaDatabase::Attached(index) => f(pager
            .attached_mut(index)
            .ok_or_else(|| Error::Message("unknown database".to_owned()))?),
    }
}

/// Finds a schema object by name searching TEMP, MAIN and attached databases
/// in that order, matching SQLite's unqualified pragma lookups.
fn find_pragma_object(
    pager: &mut Pager,
    name: &str,
    kinds: &[&str],
) -> Result<Option<(PragmaDatabase, schema::SchemaEntry)>> {
    let matches = |entry: &schema::SchemaEntry| {
        kinds.iter().any(|kind| entry.kind == *kind) && entry.name.eq_ignore_ascii_case(name)
    };
    if let Some(entries) = pager.temp_schema_entries()?
        && let Some(entry) = entries.iter().find(|entry| matches(entry))
    {
        return Ok(Some((PragmaDatabase::Temp, entry.clone())));
    }
    {
        let entries = schema::load(pager)?;
        if let Some(entry) = entries.iter().find(|entry| matches(entry)) {
            return Ok(Some((PragmaDatabase::Main, entry.clone())));
        }
    }
    for index in 0..pager.attached_databases().len() {
        let found = {
            let sub = pager
                .attached_mut(index)
                .ok_or_else(|| Error::Message("unknown database".to_owned()))?;
            let entries = schema::load(sub)?;
            entries.iter().find(|entry| matches(entry)).cloned()
        };
        if let Some(entry) = found {
            return Ok(Some((PragmaDatabase::Attached(index), entry)));
        }
    }
    Ok(None)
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

    if let Some((database, entry)) = find_pragma_object(pager, &name, &["table", "view"])? {
        if entry.kind == "view" {
            let (names, types) = if database == PragmaDatabase::Temp {
                // The TEMP view may reference any database, so expand it on the
                // connection's root pager.
                super::executor::view_column_details(pager, &entry.name)?
            } else {
                with_pragma_database(pager, database, |sub| {
                    super::executor::view_column_details(sub, &entry.name)
                })?
            };
            let rows = names
                .iter()
                .enumerate()
                .map(|(index, column)| {
                    let mut row = vec![
                        Value::Integer(index as i64),
                        Value::Text(column.clone()),
                        Value::Text(types.get(index).cloned().unwrap_or_default()),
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
        return with_pragma_database(pager, database, |sub| {
            table_info_of_table(sub, &entry, &columns, extended)
        });
    }

    // A bare eponymous module name is usable as a table.
    crate::exec::executor::vtab::ensure_builtins();
    let virtual_schema = match crate::ext::find_module(&name) {
        Some(module) if module.eponymous() => Some(crate::exec::executor::vtab::table_schema(
            pager,
            module.name(),
            &name,
            &[],
        )?),
        _ => None,
    };
    if let Some(vtab_schema) = virtual_schema {
        let rows = vtab_schema
            .columns
            .iter()
            .enumerate()
            .filter(|(_, column)| extended || column.hidden == crate::ext::Hidden::No)
            .map(|(index, column)| {
                let mut row = vec![
                    Value::Integer(index as i64),
                    Value::Text(column.name.clone()),
                    Value::Text(column.decl_type.clone()),
                    Value::Integer(i64::from(column.not_null)),
                    Value::Null,
                    Value::Integer(i64::from(column.primary_key)),
                ];
                if extended {
                    row.push(Value::Integer(i64::from(
                        column.hidden != crate::ext::Hidden::No,
                    )));
                }
                row
            })
            .collect();
        return Ok(result(&columns, rows));
    }
    Ok(result(&columns, Vec::new()))
}

/// `table_info`/`table_xinfo` rows for one table entry.
#[allow(clippy::too_many_lines)]
fn table_info_of_table(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    columns: &[&str],
    extended: bool,
) -> Result<QueryResult> {
    let virtual_schema = match entry.sql.as_deref() {
        Some(sql) if schema::is_create_virtual_table(sql) => {
            let create = crate::exec::executor::vtab::parse_virtual_sql(sql)
                .ok_or(Error::Unsupported("this virtual table declaration"))?;
            Some(crate::exec::executor::vtab::table_schema(
                pager,
                &create.module,
                &entry.name,
                &crate::exec::executor::vtab::stored_args(&create.args),
            )?)
        }
        _ => None,
    };
    if let Some(vtab_schema) = virtual_schema {
        let rows = vtab_schema
            .columns
            .iter()
            .enumerate()
            .filter(|(_, column)| match column.hidden {
                crate::ext::Hidden::No => true,
                crate::ext::Hidden::Hidden => extended,
                crate::ext::Hidden::NotUsed => false,
            })
            .map(|(index, column)| {
                let mut row = vec![
                    Value::Integer(index as i64),
                    Value::Text(column.name.clone()),
                    Value::Text(column.decl_type.clone()),
                    Value::Integer(i64::from(column.not_null)),
                    Value::Null,
                    Value::Integer(i64::from(column.primary_key)),
                ];
                if extended {
                    row.push(Value::Integer(i64::from(
                        column.hidden != crate::ext::Hidden::No,
                    )));
                }
                row
            })
            .collect();
        return Ok(result(columns, rows));
    }
    let Some(def) = pager.table_def(&entry.name)? else {
        return Ok(result(columns, Vec::new()));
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
    Ok(result(columns, rows))
}

fn index_list(pager: &mut Pager, pragma: &Pragma) -> Result<QueryResult> {
    let columns = ["seq", "name", "unique", "origin", "partial"];
    let Some(argument) = &pragma.value else {
        return Ok(result(&columns, Vec::new()));
    };
    let table_name = argument.text();
    let Some((database, _entry)) = find_pragma_object(pager, &table_name, &["table"])? else {
        return Ok(result(&columns, Vec::new()));
    };
    with_pragma_database(pager, database, |sub| index_list_in(sub, &table_name))
}

/// `index_list` against one database's schema.
fn index_list_in(pager: &mut Pager, table_name: &str) -> Result<QueryResult> {
    let columns = ["seq", "name", "unique", "origin", "partial"];
    let entries = schema::load(pager)?;
    let def = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(table_name))
        .and_then(|entry| entry.sql.as_deref())
        .map(parser::parse_table_def)
        .transpose()?;

    let mut explicit: Vec<Vec<Value>> = Vec::new();
    let mut automatic: Vec<(usize, Vec<Value>)> = Vec::new();
    // Newest index first, like SQLite.
    for entry in entries
        .iter()
        .rev()
        .filter(|entry| entry.kind == "index" && entry.table_name.eq_ignore_ascii_case(table_name))
    {
        if let Some(sql) = entry.sql.as_deref() {
            let parsed = parser::parse_index_def(sql).ok();
            let unique = parsed.as_ref().is_some_and(|index| index.unique);
            let partial = parsed.as_ref().is_some_and(|index| index.filter.is_some());
            explicit.push(index_row(entry.name.clone(), unique, "c", partial));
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
            automatic.push((number, index_row(entry.name.clone(), true, origin, false)));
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
            .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(table_name))
    {
        let number = position + 1;
        if !automatic.iter().any(|(existing, _)| *existing == number) {
            automatic.push((
                number,
                index_row(
                    format!("sqlite_autoindex_{}_{}", table.name, number),
                    true,
                    "pk",
                    false,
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
fn index_row(name: String, unique: bool, origin: &str, partial: bool) -> Vec<Value> {
    vec![
        Value::Integer(0),
        Value::Text(name),
        Value::Integer(i64::from(unique)),
        Value::Text(origin.to_owned()),
        Value::Integer(i64::from(partial)),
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
    if let Some((database, _entry)) = find_pragma_object(pager, &index_name, &["index"])? {
        return with_pragma_database(pager, database, |sub| {
            index_info_in(sub, &index_name, extended)
        });
    }
    // A WITHOUT ROWID primary key has no schema row, so try each database.
    let mut databases = Vec::new();
    if pager.temp_schema_entries()?.is_some() {
        databases.push(PragmaDatabase::Temp);
    }
    databases.push(PragmaDatabase::Main);
    for index in 0..pager.attached_databases().len() {
        databases.push(PragmaDatabase::Attached(index));
    }
    for database in databases {
        let result = with_pragma_database(pager, database, |sub| {
            index_info_in(sub, &index_name, extended)
        })?;
        if !result.rows.is_empty() {
            return Ok(result);
        }
    }
    Ok(result(columns, Vec::new()))
}

#[allow(clippy::too_many_lines)]
fn index_info_in(pager: &mut Pager, index_name: &str, extended: bool) -> Result<QueryResult> {
    let columns: &[&str] = if extended {
        &["seqno", "cid", "name", "desc", "coll", "key"]
    } else {
        &["seqno", "cid", "name"]
    };
    let entries = schema::load(pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "index" && entry.name.eq_ignore_ascii_case(index_name));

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
            row.push(Value::Text(collation_name(key.collation).into_owned()));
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
                    Value::Text(collation_name(collation).into_owned()),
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
                            .into_owned(),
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
        if entry.kind == "table"
            && let Some(sql) = entry.sql.as_deref()
            && schema::is_create_virtual_table(sql)
            && let Some(create) = crate::exec::executor::vtab::parse_virtual_sql(sql)
        {
            crate::exec::executor::vtab::ensure_builtins();
            if let Some(module) = crate::ext::find_module(&create.module) {
                let args = crate::exec::executor::vtab::stored_args(&create.args);
                if let Some(report) = module.integrity_check(pager, &entry.name, &args)? {
                    problems.push(format!("In RTree main.{}:\n{report}", entry.name));
                }
            }
        }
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
    let encoding = pager.header().text_encoding;
    let mut cursor = IndexCursor::seek(pager, root, &[])?;
    while let Some(entry) = cursor.next_row() {
        let payload = entry?;
        crate::storage::record::parse_with(&payload, encoding)?;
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
