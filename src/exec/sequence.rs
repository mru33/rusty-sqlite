//! `sqlite_sequence`: the high-water marks for AUTOINCREMENT tables.
//!
//! Counters live on the [`Pager`] for the whole statement, shared with every
//! trigger program it runs, and are written back once when the outermost
//! statement finishes. This mirrors SQLite's `AutoincInfo` registers.

use crate::{
    error::{Error, Result},
    storage::{
        btree::max_rowid,
        btree_write::{BtreeWriter, TreeKind, create_empty_tree},
        pager::{AutoincEntry, Pager},
        record::{self, Value},
        schema, table,
    },
};

/// Name of the sequence table.
pub(crate) const TABLE: &str = "sqlite_sequence";
const TABLE_SQL: &str = "CREATE TABLE sqlite_sequence(name,seq)";

fn find_table(pager: &mut Pager) -> Result<Option<schema::SchemaEntry>> {
    Ok(schema::load(pager)?
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(TABLE))
        .cloned())
}

/// Creates `sqlite_sequence` if it does not exist yet.
pub(crate) fn ensure_table(pager: &mut Pager) -> Result<()> {
    if find_table(pager)?.is_some() {
        return Ok(());
    }
    let root = create_empty_tree(pager, TreeKind::Table)?;
    let rowid = max_rowid(pager, 1)?
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(Error::Full)?;
    let payload = record::encode_with(
        &[
            Value::Text("table".to_owned()),
            Value::Text(TABLE.to_owned()),
            Value::Text(TABLE.to_owned()),
            Value::Integer(i64::from(root)),
            Value::Text(TABLE_SQL.to_owned()),
        ],
        pager.header().text_encoding,
    );
    BtreeWriter::table(pager, 1).insert_row(rowid, &payload)?;
    Ok(())
}

/// Deletes every sequence row belonging to `table` (case-sensitive, like
/// SQLite).
pub(crate) fn delete_rows_for(pager: &mut Pager, table_name: &str) -> Result<()> {
    let Some(entry) = find_table(pager)? else {
        return Ok(());
    };
    let doomed: Vec<i64> = table::scan(pager, entry.root_page)?
        .into_iter()
        .filter(
            |(_, values)| matches!(values.first(), Some(Value::Text(name)) if name == table_name),
        )
        .map(|(rowid, _)| rowid)
        .collect();
    if !doomed.is_empty() {
        let mut writer = BtreeWriter::table(pager, entry.root_page);
        for rowid in doomed {
            writer.delete_row(rowid)?;
        }
    }
    Ok(())
}

/// Renames the sequence row of `old` to `new`, keeping its value.
pub(crate) fn rename_rows_for(pager: &mut Pager, old: &str, new: &str) -> Result<()> {
    let Some(entry) = find_table(pager)? else {
        return Ok(());
    };
    let rows = table::scan(pager, entry.root_page)?;
    for (rowid, values) in rows {
        if matches!(values.first(), Some(Value::Text(name)) if name == old) {
            let payload = record::encode_with(
                &[
                    Value::Text(new.to_owned()),
                    values.get(1).cloned().unwrap_or(Value::Null),
                ],
                pager.header().text_encoding,
            );
            let mut writer = BtreeWriter::table(pager, entry.root_page);
            writer.delete_row(rowid)?;
            writer.insert_row(rowid, &payload)?;
        }
    }
    Ok(())
}

fn numeric_rowid(value: &Value) -> i64 {
    match value {
        Value::Integer(integer) => *integer,
        Value::Real(real) => *real as i64,
        // SQLite reads the sequence with OP_AddImm, i.e. an integer prefix.
        Value::Text(text) => integer_prefix(text),
        Value::Blob(bytes) => integer_prefix(&String::from_utf8_lossy(bytes)),
        Value::Null => 0,
    }
}

/// SQLite's `sqlite3Atoi64`: optional sign and digits, saturating.
fn integer_prefix(text: &str) -> i64 {
    // Match SQLite's sqlite3Isspace(): ASCII space and control whitespace only.
    let trimmed = text.trim_start_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r'));
    let bytes = trimmed.as_bytes();
    let mut end = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        end = 1;
    }
    let digits_start = end;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == digits_start {
        return 0;
    }
    trimmed[..end].parse::<i64>().unwrap_or_else(|_| {
        if trimmed.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        }
    })
}

/// Captures the `sqlite_sequence` rows at statement start.
///
/// SQLite initializes every `AutoincInfo` of a statement up front
/// (`sqlite3AutoincrementBegin`), so a counter first touched by a trigger still
/// starts from the value stored before the trigger ran.
pub(crate) fn snapshot(pager: &mut Pager) -> Result<()> {
    if pager.autoinc_snapshot().is_some() {
        return Ok(());
    }
    let mut rows: Vec<AutoincEntry> = Vec::new();
    if let Some(sequence_table) = find_table(pager)? {
        for (rowid, values) in table::scan(pager, sequence_table.root_page)? {
            let Some(Value::Text(name)) = values.first() else {
                continue;
            };
            // SQLite stops at the first row with a matching name.
            if rows.iter().any(|entry| entry.table == *name) {
                continue;
            }
            let stored = values.get(1).cloned().unwrap_or(Value::Null);
            let numeric = numeric_rowid(&stored);
            rows.push(AutoincEntry {
                table: name.clone(),
                counter: numeric,
                rowid: Some(rowid),
                original: Some(numeric),
            });
        }
    }
    pager.set_autoinc_snapshot(rows);
    Ok(())
}

/// Reads the sequence row for `table` into the statement's counter map, if it
/// is not tracked yet.
///
/// Like SQLite's `autoIncBegin`, the stored value and the rowid are captured
/// once: later trigger edits to `sqlite_sequence` do not change them.
pub(crate) fn begin(pager: &mut Pager, table_name: &str) -> Result<()> {
    if pager.autoinc(table_name).is_some() {
        return Ok(());
    }
    let from_snapshot = pager
        .autoinc_snapshot()
        .map(|rows| rows.iter().find(|entry| entry.table == table_name).cloned());
    if let Some(Some(entry)) = from_snapshot {
        pager.push_autoinc(entry);
        return Ok(());
    }
    if from_snapshot.is_some() {
        // The statement-start snapshot had no row for this table.
        pager.push_autoinc(AutoincEntry {
            table: table_name.to_owned(),
            counter: 0,
            rowid: None,
            original: None,
        });
        return Ok(());
    }
    let mut entry = AutoincEntry {
        table: table_name.to_owned(),
        counter: 0,
        rowid: None,
        original: None,
    };
    if let Some(sequence_table) = find_table(pager)? {
        for (rowid, values) in table::scan(pager, sequence_table.root_page)? {
            if matches!(values.first(), Some(Value::Text(found)) if found == table_name) {
                let stored = values.get(1).cloned().unwrap_or(Value::Null);
                entry.counter = numeric_rowid(&stored);
                // OP_AddImm integerizes even NULL, so a stored NULL compares
                // as 0; only a missing row leaves the original unset.
                entry.original = Some(numeric_rowid(&stored));
                entry.rowid = Some(rowid);
                break;
            }
        }
    }
    pager.push_autoinc(entry);
    Ok(())
}

/// Allocates the next rowid for an AUTOINCREMENT table, raising the counter.
///
/// This is SQLite's `OP_NewRowid` with an autoincrement register: the rowid is
/// one above the larger of the counter and the table's current maximum.
pub(crate) fn next(pager: &mut Pager, table_name: &str, max: i64) -> Result<i64> {
    let entry = pager
        .autoinc_mut(table_name)
        .ok_or_else(|| Error::Message("AUTOINCREMENT counter missing".to_owned()))?;
    let candidate = max.max(entry.counter).checked_add(1).ok_or(Error::Full)?;
    entry.counter = candidate;
    Ok(candidate)
}

/// Raises the counter to `rowid`, like SQLite's `autoIncStep` (`OP_MemMax`).
pub(crate) fn step(pager: &mut Pager, table_name: &str, rowid: i64) {
    if let Some(entry) = pager.autoinc_mut(table_name) {
        entry.counter = entry.counter.max(rowid);
    }
}

/// Writes the statement's counters back into `sqlite_sequence`.
///
/// Runs only for the outermost statement. Each counter is written at the
/// sequence rowid seen at the start, or at a fresh `max+1` rowid for a row
/// that did not exist then. Like SQLite's `autoIncrementEnd`, a counter that
/// did not grow past the stored value leaves the row untouched.
pub(crate) fn finish_statement(pager: &mut Pager) -> Result<()> {
    if !pager.is_outermost_statement() {
        return Ok(());
    }
    let entries = pager.take_autoinc();
    if entries.is_empty() {
        return Ok(());
    }
    let Some(sequence_table) = find_table(pager)? else {
        return Ok(());
    };
    let root = sequence_table.root_page;
    // SQLite walks its AutoincInfo list newest first, which decides the rowids
    // when several sequence rows are created by one statement.
    for entry in entries.iter().rev() {
        if entry
            .original
            .is_some_and(|original| original >= entry.counter)
        {
            continue;
        }
        let rowid = match entry.rowid {
            Some(rowid) => rowid,
            None => max_rowid(pager, root)?
                .unwrap_or(0)
                .checked_add(1)
                .ok_or(Error::Full)?,
        };
        let payload = record::encode_with(
            &[
                Value::Text(entry.table.clone()),
                Value::Integer(entry.counter),
            ],
            pager.header().text_encoding,
        );
        let occupied = table::lookup(pager, root, rowid)?.is_some();
        let mut writer = BtreeWriter::table(pager, root);
        if occupied {
            writer.delete_row(rowid)?;
        }
        writer.insert_row(rowid, &payload)?;
    }
    Ok(())
}
