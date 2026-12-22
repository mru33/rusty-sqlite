//! `sqlite_sequence`: the high-water marks for AUTOINCREMENT tables.

use crate::{
    error::{Error, Result},
    storage::{
        btree::max_rowid,
        btree_write::{BtreeWriter, TreeKind, create_empty_tree},
        pager::Pager,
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
    let payload = record::encode(&[
        Value::Text("table".to_owned()),
        Value::Text(TABLE.to_owned()),
        Value::Text(TABLE.to_owned()),
        Value::Integer(i64::from(root)),
        Value::Text(TABLE_SQL.to_owned()),
    ]);
    BtreeWriter::table(pager, 1).insert_row(rowid, &payload)?;
    Ok(())
}

/// Deletes every sequence row belonging to `table` (case-sensitive, like
/// SQLite).
pub(crate) fn delete_rows_for(pager: &mut Pager, table: &str) -> Result<()> {
    let Some(entry) = find_table(pager)? else {
        return Ok(());
    };
    let doomed: Vec<i64> = table::scan(pager, entry.root_page)?
        .into_iter()
        .filter(|(_, values)| matches!(values.first(), Some(Value::Text(name)) if name == table))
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
            let payload = record::encode(&[
                Value::Text(new.to_owned()),
                values.get(1).cloned().unwrap_or(Value::Null),
            ]);
            let mut writer = BtreeWriter::table(pager, entry.root_page);
            writer.delete_row(rowid)?;
            writer.insert_row(rowid, &payload)?;
        }
    }
    Ok(())
}

/// One table's sequence row while an INSERT runs.
pub(crate) struct Sequence {
    root: Option<u32>,
    /// Rowid of the existing sequence row, reused if a trigger deletes it.
    rowid: Option<i64>,
    numeric: i64,
    raw: Value,
    name: String,
}

fn numeric_rowid(value: &Value) -> i64 {
    match value {
        Value::Integer(integer) => *integer,
        Value::Real(real) => *real as i64,
        // SQLite reads the sequence with OP_AddImm, i.e. an integer prefix.
        Value::Text(text) => integer_prefix(text),
        _ => 0,
    }
}

/// SQLite's `sqlite3Atoi64`: optional sign and digits, saturating.
fn integer_prefix(text: &str) -> i64 {
    let trimmed = text.trim_start();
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

/// Reads the current sequence value for `name`.
pub(crate) fn begin(pager: &mut Pager, name: &str) -> Result<Sequence> {
    let mut sequence = Sequence {
        root: None,
        rowid: None,
        numeric: 0,
        raw: Value::Integer(0),
        name: name.to_owned(),
    };
    let Some(entry) = find_table(pager)? else {
        return Ok(sequence);
    };
    sequence.root = Some(entry.root_page);
    for (rowid, values) in table::scan(pager, entry.root_page)? {
        if matches!(values.first(), Some(Value::Text(found)) if found == name) {
            let raw = values.get(1).cloned().unwrap_or(Value::Null);
            sequence.rowid = Some(rowid);
            sequence.numeric = numeric_rowid(&raw);
            sequence.raw = raw;
            break;
        }
    }
    Ok(sequence)
}

impl Sequence {
    /// The current high-water mark.
    pub(crate) fn numeric(&self) -> i64 {
        self.numeric
    }

    /// Raises the high-water mark to `rowid` if it is larger.
    pub(crate) fn step(&mut self, rowid: i64) {
        if rowid > self.numeric {
            self.numeric = rowid;
            self.raw = Value::Integer(rowid);
        }
    }

    /// Writes the sequence row back (inserting it if missing).
    ///
    /// Never lowers the stored value: a trigger may already have raised it.
    pub(crate) fn finish(self, pager: &mut Pager) -> Result<()> {
        let Some(root) = self.root else {
            return Ok(());
        };
        let existing = find_row(pager, root, &self.name)?;
        if let Some((rowid, current)) = existing {
            if numeric_rowid(&current) > self.numeric {
                return Ok(());
            }
            if self.raw == current {
                return Ok(());
            }
            let payload = record::encode(&[Value::Text(self.name), self.raw]);
            let mut writer = BtreeWriter::table(pager, root);
            writer.delete_row(rowid)?;
            writer.insert_row(rowid, &payload)?;
        } else {
            let payload = record::encode(&[Value::Text(self.name), self.raw]);
            // Prefer the row's original rowid, like SQLite, when a trigger
            // deleted the row during this statement.
            let rowid = match self.rowid {
                Some(rowid) if table::lookup(pager, root, rowid)?.is_none() => rowid,
                _ => max_rowid(pager, root)?
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or(Error::Full)?,
            };
            BtreeWriter::table(pager, root).insert_row(rowid, &payload)?;
        }
        Ok(())
    }
}

/// First sequence row for `name`, in rowid order.
fn find_row(pager: &mut Pager, root: u32, name: &str) -> Result<Option<(i64, Value)>> {
    for (rowid, values) in table::scan(pager, root)? {
        if matches!(values.first(), Some(Value::Text(found)) if found == name) {
            return Ok(Some((rowid, values.get(1).cloned().unwrap_or(Value::Null))));
        }
    }
    Ok(None)
}
