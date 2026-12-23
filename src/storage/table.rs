//! Reading rows from a table b-tree.

use crate::{
    error::{Error, Result},
    storage::{
        btree::TableCursor,
        pager::Pager,
        record::{self, Value},
    },
};

/// Rejects a root page that cannot belong to a table b-tree.
///
/// Page 1 is the schema itself and is a legal table b-tree, so it is allowed
/// here; the schema loader relies on that. Page 0 does not exist and a page
/// past the end of the database cannot be read.
fn check_root_page(pager: &Pager, root_page: u32) -> Result<()> {
    if root_page == 0 {
        return Err(Error::InvalidDatabase("table root page is 0"));
    }
    if root_page > pager.db_size_pages() {
        return Err(Error::InvalidDatabase(
            "table root page is past the end of the database",
        ));
    }
    Ok(())
}

/// Scans every row of the table rooted at `root_page`, in rowid order.
pub fn scan(pager: &mut Pager, root_page: u32) -> Result<Vec<(i64, Vec<Value>)>> {
    check_root_page(pager, root_page)?;
    let encoding = pager.header().text_encoding;
    let mut rows = Vec::new();
    let mut cursor = TableCursor::new(pager, root_page)?;
    while let Some(row) = cursor.next_row() {
        let (rowid, payload) = row?;
        rows.push((rowid, record::parse_with(&payload, encoding)?));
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
    check_root_page(pager, root_page)?;
    if let (Some(start), Some(end)) = (start, end)
        && start > end
    {
        return Ok(Vec::new());
    }
    let encoding = pager.header().text_encoding;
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
        rows.push((rowid, record::parse_with(&payload, encoding)?));
    }
    Ok(rows)
}

/// Fetches one row by rowid.
pub fn lookup(pager: &mut Pager, root_page: u32, rowid: i64) -> Result<Option<Vec<Value>>> {
    check_root_page(pager, root_page)?;
    let encoding = pager.header().text_encoding;
    let mut cursor = TableCursor::seek(pager, root_page, rowid)?;
    match cursor.next_row() {
        Some(Ok((found, payload))) if found == rowid => {
            Ok(Some(record::parse_with(&payload, encoding)?))
        }
        Some(Ok(_)) | None => Ok(None),
        Some(Err(err)) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_pages_are_bounded() {
        let pager = Pager::open_memory().unwrap();
        assert_eq!(pager.db_size_pages(), 1);
        assert!(check_root_page(&pager, 0).is_err());
        assert!(check_root_page(&pager, 1).is_ok());
        assert!(check_root_page(&pager, 2).is_err());
        assert!(check_root_page(&pager, u32::MAX).is_err());
    }

    #[test]
    fn the_empty_schema_page_scans_as_no_rows() {
        let mut pager = Pager::open_memory().unwrap();
        assert_eq!(scan(&mut pager, 1).unwrap(), Vec::new());
        assert_eq!(scan_range(&mut pager, 1, None, None).unwrap(), Vec::new());
        assert!(lookup(&mut pager, 1, 1).unwrap().is_none());
    }

    #[test]
    fn an_empty_range_is_returned_without_touching_the_tree() {
        let mut pager = Pager::open_memory().unwrap();
        assert_eq!(
            scan_range(&mut pager, 1, Some(10), Some(5)).unwrap(),
            Vec::new()
        );
        // An invalid root page is still rejected, even for an empty range.
        assert!(scan_range(&mut pager, 0, Some(10), Some(5)).is_err());
    }
}
