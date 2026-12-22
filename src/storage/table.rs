//! Reading rows from a table b-tree.

use crate::{
    error::Result,
    storage::{
        btree::TableCursor,
        pager::Pager,
        record::{self, Value},
    },
};

/// Scans every row of the table rooted at `root_page`, in rowid order.
pub fn scan(pager: &mut Pager, root_page: u32) -> Result<Vec<(i64, Vec<Value>)>> {
    let mut rows = Vec::new();
    let mut cursor = TableCursor::new(pager, root_page)?;
    while let Some(row) = cursor.next_row() {
        let (rowid, payload) = row?;
        rows.push((rowid, record::parse(&payload)?));
    }
    Ok(rows)
}

/// Scans rows with `start <= rowid <= end` (either bound optional).
pub fn scan_range(
    pager: &mut Pager,
    root_page: u32,
    start: Option<i64>,
    end: Option<i64>,
) -> Result<Vec<(i64, Vec<Value>)>> {
    let mut rows = Vec::new();
    let mut cursor = match start {
        Some(start) => TableCursor::seek(pager, root_page, start)?,
        None => TableCursor::new(pager, root_page)?,
    };
    while let Some(row) = cursor.next_row() {
        let (rowid, payload) = row?;
        if let Some(end) = end
            && rowid > end
        {
            break;
        }
        rows.push((rowid, record::parse(&payload)?));
    }
    Ok(rows)
}

/// Fetches one row by rowid.
pub fn lookup(pager: &mut Pager, root_page: u32, rowid: i64) -> Result<Option<Vec<Value>>> {
    let mut cursor = TableCursor::seek(pager, root_page, rowid)?;
    match cursor.next_row() {
        Some(Ok((found, payload))) if found == rowid => Ok(Some(record::parse(&payload)?)),
        Some(Ok(_)) | None => Ok(None),
        Some(Err(err)) => Err(err),
    }
}
