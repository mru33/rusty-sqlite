//! `VACUUM` and `VACUUM INTO`: rebuild the database as a fresh file.
//!
//! Every b-tree is copied physically into a new pager, the schema is rebuilt
//! with the new root pages, and (for a plain VACUUM) the new file atomically
//! replaces the old one. This reclaims free pages, compacts rowids and can
//! change the page size, while preserving indexes, WITHOUT ROWID tables,
//! views, triggers and `sqlite_sequence`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    error::{Error, Result},
    sql::{
        ast::{Pragma, Vacuum},
        parser,
    },
    storage::{
        btree::IndexCursor,
        btree_write::{self, BtreeWriter, TreeKind},
        pager::Pager,
        record::{self, Value},
        schema, table,
    },
};

use super::{
    eval::{self, RowContext},
    pragma,
};

/// Runs a VACUUM statement.
pub fn execute(pager: &mut Pager, vacuum: &Vacuum) -> Result<()> {
    if let Some(name) = &vacuum.schema
        && !name.eq_ignore_ascii_case("main")
    {
        return Err(Error::Message(format!("unknown database {name}")));
    }
    if pager.in_transaction() {
        return Err(Error::Message(
            "cannot VACUUM from within a transaction".to_owned(),
        ));
    }
    if !pager.is_writable() {
        return Err(Error::Message(
            "attempt to write a readonly database".to_owned(),
        ));
    }
    if pager.is_auto_vacuum() {
        return Err(Error::Unsupported("auto_vacuum"));
    }

    let into = match &vacuum.into {
        Some(expr) => match eval::eval(expr, &RowContext { tables: &[] })? {
            Value::Text(path) => Some(PathBuf::from(path)),
            _ => return Err(Error::Message("non-text filename".to_owned())),
        },
        None => None,
    };

    let page_size = pager
        .pending_page_size()
        .unwrap_or(pager.header().page_size);
    let reserved_space = pager.header().reserved_space;

    if let Some(target) = into {
        // SQLite only refuses a target that already holds data; an
        // existing empty file is reused.
        if let Ok(metadata) = std::fs::metadata(&target)
            && metadata.len() > 0
        {
            return Err(Error::Message("output file already exists".to_owned()));
        }
        return build(pager, &target, page_size, reserved_space, true);
    }

    let original = pager
        .path()
        .ok_or(Error::Unsupported("VACUUM of an unnamed database"))?
        .to_path_buf();
    let temp = unique_temp_path(&original);
    let _ = std::fs::remove_file(&temp);
    let result = build(pager, &temp, page_size, reserved_space, false).and_then(|()| {
        pager.leave_wal_mode()?;
        pager.install_vacuum(&temp)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// A collision-resistant path next to `original` for the rebuilt file.
fn unique_temp_path(original: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let name = original.file_name().map_or_else(
        || "database".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    original.with_file_name(format!("{name}.vacuum-{}-{nanos}", std::process::id()))
}

/// Builds a fresh database at `target` from the logical contents of
/// `source`.
///
/// `preserve_rowids` keeps every rowid (`VACUUM INTO` always does, and so
/// does a table with an INTEGER PRIMARY KEY or any index). Otherwise a table
/// without a rowid alias is compacted to 1..N in scan order.
#[allow(clippy::too_many_lines)]
fn build(
    source: &mut Pager,
    target: &Path,
    page_size: u32,
    reserved_space: u8,
    preserve_rowids: bool,
) -> Result<()> {
    let source_header = source.header().clone();
    let entries = schema::load(source)?;

    let mut target = Pager::open_or_create_with(target, page_size, reserved_space)?;

    // Old root page -> new root page, for rebuilding sqlite_schema.
    let mut new_roots: HashMap<u32, u32> = HashMap::new();
    // Old rowid -> new rowid, only for tables whose rowids were compacted.
    let mut rowid_maps: HashMap<String, HashMap<i64, i64>> = HashMap::new();

    // Tables first, so an index copied later can rewrite its trailing rowid.
    for entry in entries.iter().filter(|entry| entry.kind == "table") {
        if entry.root_page == 0 {
            continue;
        }
        let def = entry
            .sql
            .as_deref()
            .and_then(|sql| parser::parse_table_def(sql).ok());
        let without_rowid = def.as_ref().is_some_and(|def| def.without_rowid);
        if without_rowid {
            // WITHOUT ROWID tables are stored as index b-trees.
            let root = btree_write::create_empty_tree(&mut target, TreeKind::Index)?;
            new_roots.insert(entry.root_page, root);
            let mut writer = BtreeWriter::index(&mut target, root);
            let mut cursor = IndexCursor::seek(source, entry.root_page, &[])?;
            while let Some(payload) = cursor.next_row() {
                writer.append_entry(&payload?)?;
            }
        } else {
            let root = btree_write::create_empty_tree(&mut target, TreeKind::Table)?;
            new_roots.insert(entry.root_page, root);
            let has_ipk = def
                .as_ref()
                .is_some_and(|def| def.columns.iter().any(|column| column.rowid_alias));
            let has_index = entries.iter().any(|other| {
                other.kind == "index" && other.table_name.eq_ignore_ascii_case(&entry.name)
            });
            let renumber = !preserve_rowids && !has_ipk && !has_index;
            let rows = table::scan(source, entry.root_page)?;
            let mut map = HashMap::new();
            let mut writer = BtreeWriter::table(&mut target, root);
            let mut next_rowid = 1i64;
            for (old_rowid, values) in rows {
                let rowid = if renumber {
                    let rowid = next_rowid;
                    next_rowid += 1;
                    map.insert(old_rowid, rowid);
                    rowid
                } else {
                    old_rowid
                };
                writer.insert_row(rowid, &record::encode(&values))?;
            }
            if renumber {
                rowid_maps.insert(entry.name.to_ascii_lowercase(), map);
            }
        }
    }

    for entry in entries.iter().filter(|entry| entry.kind == "index") {
        if entry.root_page == 0 {
            continue;
        }
        let root = btree_write::create_empty_tree(&mut target, TreeKind::Index)?;
        new_roots.insert(entry.root_page, root);
        let map = rowid_maps.get(&entry.table_name.to_ascii_lowercase());
        let mut writer = BtreeWriter::index(&mut target, root);
        let mut cursor = IndexCursor::seek(source, entry.root_page, &[])?;
        while let Some(payload) = cursor.next_row() {
            let payload = payload?;
            let payload = match map {
                Some(map) => rewrite_rowid(&payload, map)?,
                None => payload,
            };
            writer.append_entry(&payload)?;
        }
    }

    // Rebuild sqlite_schema itself, keeping each row's rowid and position.
    {
        let rows = table::scan(source, 1)?;
        let mut writer = BtreeWriter::table(&mut target, 1);
        for (rowid, mut values) in rows {
            if let Some(Value::Integer(root)) = values.get(3).cloned() {
                let root = u32::try_from(root).unwrap_or(0);
                let new_root = if root == 0 {
                    0
                } else {
                    *new_roots
                        .get(&root)
                        .ok_or(Error::InvalidDatabase("schema root page was not copied"))?
                };
                values[3] = Value::Integer(i64::from(new_root));
            }
            writer.insert_row(rowid, &record::encode(&values))?;
        }
    }

    // Carry over the header settings SQLite preserves across a VACUUM.
    target.set_text_encoding(source_header.text_encoding)?;
    target.set_default_cache_size(source_header.default_cache_size)?;
    target.set_user_version(source_header.user_version)?;
    target.set_application_id(source_header.application_id)?;
    target.set_schema_version(source_header.schema_cookie.wrapping_add(1))?;
    target.commit()?;

    // Refuse to install a database that does not read back cleanly.
    let check = pragma::integrity_check(
        &mut target,
        &Pragma {
            name: "integrity_check".to_owned(),
            value: None,
        },
        "integrity_check",
    )?;
    let clean = matches!(check.rows.as_slice(), [row] if matches!(row.as_slice(), [Value::Text(text)] if text == "ok"));
    if !clean {
        let details = check
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(Value::to_cli_string)
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(Error::Message(format!(
            "integrity check failed after VACUUM: {details}"
        )));
    }
    Ok(())
}

/// Replaces the trailing rowid of an index record with its new value.
fn rewrite_rowid(payload: &[u8], map: &HashMap<i64, i64>) -> Result<Vec<u8>> {
    let mut values = record::parse(payload)?;
    if let Some(Value::Integer(old)) = values.last()
        && let Some(new) = map.get(old)
    {
        let last = values.len() - 1;
        values[last] = Value::Integer(*new);
    }
    Ok(record::encode(&values))
}
