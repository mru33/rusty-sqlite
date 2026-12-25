//! `VACUUM` and `VACUUM INTO`: rebuild the database as a fresh file.
//!
//! Every b-tree is copied physically into a new pager and the schema is
//! rebuilt with the new root pages. A plain `VACUUM` then copies that image
//! back over the original file in place, which keeps the file's identity
//! (permissions, ownership, symlinks) and, for a WAL database, its journal
//! mode. This reclaims free pages and compacts rowids, while preserving
//! indexes, WITHOUT ROWID tables, views, triggers and `sqlite_sequence`.
//!
//! Known deviation: `sqlite_schema` rows keep their rowids but are
//! re-inserted in rowid order instead of SQLite's exact ordering.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use crate::{
    error::{Error, Result},
    sql::{ast::Vacuum, parser},
    storage::{
        btree::{IndexCursor, TableCursor},
        btree_write::{self, BtreeWriter, TreeKind},
        pager::Pager,
        record::{self, Value},
        schema,
    },
};

use super::eval::{self, RowContext};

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
    if pager.settings().query_only {
        return Err(Error::Message(
            "attempt to write a readonly database".to_owned(),
        ));
    }

    // Evaluate the INTO expression first: `VACUUM INTO 123` reports a
    // non-text filename even when the source uses auto-vacuum.
    let into = match &vacuum.into {
        Some(expr) => match eval::eval(expr, &RowContext::new(&[]))? {
            Value::Text(path) => Some(PathBuf::from(path)),
            _ => return Err(Error::Message("non-text filename".to_owned())),
        },
        None => None,
    };

    if into.is_none() && !pager.is_writable() {
        return Err(Error::Message(
            "attempt to write a readonly database".to_owned(),
        ));
    }

    // SQLite ignores a pending PRAGMA page_size for a plain VACUUM of a WAL
    // database; VACUUM INTO still honours it.
    let mut page_size = if into.is_none() && pager.has_wal() {
        pager.header().page_size
    } else {
        pager
            .pending_page_size()
            .unwrap_or(pager.header().page_size)
    };
    let reserved_space = pager.header().reserved_space;
    if page_size.saturating_sub(u32::from(reserved_space)) < 480 {
        if page_size == 512 {
            // SQLite coerces 512 with more than 32 reserved bytes to 1024.
            page_size = 1024;
        } else {
            return Err(Error::Message(format!(
                "page size {page_size} leaves too little usable space with {reserved_space} reserved bytes"
            )));
        }
    }

    if let Some(target) = into {
        // SQLite only refuses a target that already holds data; an
        // existing empty file is reused.
        if let Ok(metadata) = std::fs::metadata(&target)
            && metadata.len() > 0
        {
            return Err(Error::Message("output file already exists".to_owned()));
        }
        if let Err(err) = build(pager, &target, page_size, reserved_space, true) {
            // Like SQLite's backup API, a failed VACUUM INTO rolls the
            // target back to an empty database instead of leaving a
            // half-written file that a retry would then refuse.
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&target) {
                let _ = file.set_len(0);
            }
            return Err(err);
        }
        sync_parent_directory(&target);
        return Ok(());
    }

    if pager.is_memory() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!(
            ".rusty-vacuum-{}-{nonce}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&temp);
        let result = build(pager, &temp, page_size, reserved_space, false)
            .and_then(|()| pager.install_vacuum_memory(&temp));
        // The scratch file is removed on success and on every error path.
        let _ = std::fs::remove_file(&temp);
        return result;
    }

    let original = pager
        .path()
        .ok_or(Error::Unsupported("VACUUM of an unnamed database"))?
        .to_path_buf();
    let temp = vacuum_temp_path(&original);
    let _ = std::fs::remove_file(&temp);
    let result = build(pager, &temp, page_size, reserved_space, false)
        .and_then(|()| pager.install_vacuum(&temp));
    // The scratch file is removed on success and on every error path.
    let _ = std::fs::remove_file(&temp);
    result
}

/// A short, fixed scratch name next to the database. A stale file from a
/// crashed run is removed before use.
fn vacuum_temp_path(original: &Path) -> PathBuf {
    original.with_file_name(format!(".rusty-vacuum-{}", std::process::id()))
}

/// Makes a new directory entry durable.
fn sync_parent_directory(path: &Path) {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent()
            && let Ok(directory) = std::fs::File::open(parent)
        {
            let _ = directory.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Scans a table b-tree returning each row's raw record payload.
///
/// Records are copied byte for byte: decoding through [`Value`] would reject
/// non-UTF-8 text and normalize encodings.
fn scan_raw(pager: &mut Pager, root_page: u32) -> Result<Vec<(i64, Vec<u8>)>> {
    let mut rows = Vec::new();
    let mut cursor = TableCursor::new(pager, root_page)?;
    while let Some(row) = cursor.next_row() {
        rows.push(row?);
    }
    Ok(rows)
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
    let auto_vacuum = source
        .pending_auto_vacuum()
        .unwrap_or_else(|| source.auto_vacuum_mode());
    let entries = schema::load(source)?;

    let mut target = Pager::open_or_create_with(target, page_size, reserved_space)?;
    // The rebuilt database keeps the source's auto-vacuum mode (a pending
    // PRAGMA auto_vacuum wins). It has to be set while the target is still
    // empty so later allocations materialise the pointer-map pages.
    target.set_auto_vacuum(auto_vacuum)?;
    // Records are copied verbatim, so the target must use the source's text
    // encoding from its very first written page.
    target.set_text_encoding(source_header.text_encoding)?;

    // Old root page -> new root page, for rebuilding sqlite_schema.
    let mut new_roots: HashMap<u32, u32> = HashMap::new();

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
            let rows = scan_raw(source, entry.root_page)?;
            let mut writer = BtreeWriter::table(&mut target, root);
            let mut next_rowid = 1i64;
            for (old_rowid, payload) in rows {
                let rowid = if renumber {
                    let rowid = next_rowid;
                    next_rowid += 1;
                    rowid
                } else {
                    old_rowid
                };
                writer.insert_row(rowid, &payload)?;
            }
        }
    }

    // Index entries are copied verbatim. A table with an index keeps its
    // rowids, so no entry needs rewriting.
    for entry in entries.iter().filter(|entry| entry.kind == "index") {
        if entry.root_page == 0 {
            continue;
        }
        let root = btree_write::create_empty_tree(&mut target, TreeKind::Index)?;
        new_roots.insert(entry.root_page, root);
        let mut writer = BtreeWriter::index(&mut target, root);
        let mut cursor = IndexCursor::seek(source, entry.root_page, &[])?;
        while let Some(payload) = cursor.next_row() {
            writer.append_entry(&payload?)?;
        }
    }

    // Rebuild sqlite_schema itself, keeping each row's rowid.
    {
        let rows = scan_raw(source, 1)?;
        let mut writer = BtreeWriter::table(&mut target, 1);
        for (rowid, payload) in rows {
            let mut values = record::parse_with(&payload, source_header.text_encoding)?;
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
            writer.insert_row(
                rowid,
                &record::encode_with(&values, source_header.text_encoding),
            )?;
        }
    }

    // Carry over the header settings SQLite preserves across a VACUUM.
    target.set_default_cache_size(source_header.default_cache_size)?;
    target.set_user_version(source_header.user_version)?;
    target.set_application_id(source_header.application_id)?;
    target.set_schema_version(source_header.schema_cookie.wrapping_add(1))?;
    // The rebuilt file continues the source's change counter: committing
    // stores source + 1, so an older snapshot never looks current.
    target.seed_change_counter(source_header.change_counter);
    target.commit()?;

    // Refuse to install a database that does not read back cleanly.
    verify_rebuilt(&mut target)
}

/// Walks every b-tree of the rebuilt database.
///
/// Table records are only checked structurally (their header is parsed but
/// values are not decoded), so non-UTF-8 text copied verbatim is accepted.
fn verify_rebuilt(pager: &mut Pager) -> Result<()> {
    let entries = schema::load(pager)?;
    for entry in entries.iter() {
        if entry.root_page == 0 {
            continue;
        }
        let without_rowid = entry.kind == "table"
            && entry
                .sql
                .as_deref()
                .and_then(|sql| parser::parse_table_def(sql).ok())
                .is_some_and(|def| def.without_rowid);
        if entry.kind == "index" || without_rowid {
            let mut cursor = IndexCursor::seek(pager, entry.root_page, &[])?;
            while let Some(payload) = cursor.next_row() {
                payload?;
            }
        } else {
            let mut cursor = TableCursor::new(pager, entry.root_page)?;
            while let Some(row) = cursor.next_row() {
                let (_rowid, payload) = row?;
                record::field_count(&payload)?;
            }
        }
    }
    if pager.header().freelist_pages != 0 {
        return Err(Error::Message(
            "integrity check failed after VACUUM: free pages remain".to_owned(),
        ));
    }
    Ok(())
}
