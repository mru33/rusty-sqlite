//! Returning the pages of a b-tree to the pager's freelist.
//!
//! The walk is deliberately defensive: a database file can be corrupt or
//! hostile, so every page number is range checked, every page is visited at
//! most once and the traversal keeps its own stack instead of recursing. A
//! corrupt tree therefore yields an [`Error`] instead of a panic, a stack
//! overflow or an endless loop.

use std::collections::HashSet;

use crate::{
    error::{Error, Result},
    storage::{
        btree::{
            PAGE_INTERIOR_INDEX, PAGE_INTERIOR_TABLE, PAGE_LEAF_INDEX, PAGE_LEAF_TABLE, PageHeader,
            index_local_payload_size, local_payload_size, read_be_u32,
        },
        pager::Pager,
        varint,
    },
};

/// Frees every page of the b-tree rooted at `root`, including overflow pages.
pub fn free_tree(pager: &mut Pager, root: u32) -> Result<()> {
    if root == 1 {
        return Err(Error::InvalidDatabase(
            "cannot free the database header page",
        ));
    }
    let mut freed = Freed::new(pager.db_size_pages());
    collect(pager, root, &mut freed, true)?;
    ensure_not_on_freelist(pager, freed.pages.iter().copied())?;
    for pgno in freed.pages {
        pager.free_page(pgno)?;
    }
    Ok(())
}

/// Frees every page below `root`, keeping the root page itself.
pub fn free_children(pager: &mut Pager, root: u32) -> Result<()> {
    let mut freed = Freed::new(pager.db_size_pages());
    collect(pager, root, &mut freed, false)?;
    ensure_not_on_freelist(pager, freed.pages.iter().copied())?;
    for pgno in freed.pages {
        pager.free_page(pgno)?;
    }
    Ok(())
}

/// Frees the overflow pages of one table leaf cell.
pub fn free_table_leaf_overflow(pager: &mut Pager, cell: &[u8]) -> Result<()> {
    let usable = pager.header().usable_size();
    let mut freed = Freed::new(pager.db_size_pages());
    collect_overflow(pager, cell, CellKind::TableLeaf, usable, &mut freed)?;
    for pgno in freed.pages {
        pager.free_page(pgno)?;
    }
    Ok(())
}

/// Frees the overflow pages of one index leaf cell.
pub fn free_index_leaf_overflow(pager: &mut Pager, cell: &[u8]) -> Result<()> {
    let usable = pager.header().usable_size();
    let mut freed = Freed::new(pager.db_size_pages());
    collect_overflow(pager, cell, CellKind::IndexLeaf, usable, &mut freed)?;
    for pgno in freed.pages {
        pager.free_page(pgno)?;
    }
    Ok(())
}

/// Pages collected for freeing, in visit order, with O(1) duplicate
/// detection (a page reached twice means corruption).
struct Freed {
    pages: Vec<u32>,
    seen: HashSet<u32>,
    /// Highest page number that exists in the database when the walk starts.
    limit: u32,
}

impl Freed {
    fn new(limit: u32) -> Self {
        Self {
            pages: Vec::new(),
            seen: HashSet::new(),
            limit,
        }
    }

    fn push(&mut self, pgno: u32) -> Result<()> {
        if pgno < 2 || pgno > self.limit {
            return Err(Error::InvalidDatabase("page number out of range"));
        }
        if !self.seen.insert(pgno) {
            return Err(Error::InvalidDatabase(
                "page is referenced twice while freeing",
            ));
        }
        self.pages.push(pgno);
        Ok(())
    }
}

/// Rejects pages that are already on the pager's freelist.
///
/// A page freed twice would appear twice in the trunk/leaf chain, so the
/// second free is refused instead of corrupting the freelist. The walk is
/// bounded and gives up quietly on inconsistent freelist metadata, which the
/// pager's allocator already handles by resetting it.
fn ensure_not_on_freelist(pager: &mut Pager, candidates: impl Iterator<Item = u32>) -> Result<()> {
    let wanted: HashSet<u32> = candidates.collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let limit = pager.db_size_pages();
    let max_entries = (pager.header().usable_size() as usize / 4).saturating_sub(2);
    let mut seen = HashSet::new();
    let mut trunk = pager.header().freelist_trunk;
    while trunk != 0 {
        if trunk > limit || !seen.insert(trunk) {
            // Inconsistent metadata: leave it to the pager's allocator.
            return Ok(());
        }
        if wanted.contains(&trunk) {
            return Err(Error::InvalidDatabase("page is already on the freelist"));
        }
        let page = pager.read_page(trunk)?;
        let next = u32::from_be_bytes([page[0], page[1], page[2], page[3]]);
        let count = u32::from_be_bytes([page[4], page[5], page[6], page[7]]) as usize;
        if count > max_entries {
            return Ok(());
        }
        for index in 0..count {
            let at = 8 + index * 4;
            let leaf = u32::from_be_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]]);
            if wanted.contains(&leaf) {
                return Err(Error::InvalidDatabase("page is already on the freelist"));
            }
        }
        trunk = next;
    }
    Ok(())
}

/// Walks the b-tree rooted at `root` with an explicit stack.
///
/// Iterative rather than recursive so a corrupt tree shaped like a very long
/// chain cannot exhaust the call stack.
fn collect(pager: &mut Pager, root: u32, out: &mut Freed, include_root: bool) -> Result<()> {
    let usable = pager.header().usable_size();
    let mut stack = vec![root];
    let mut root_seen = false;
    while let Some(pgno) = stack.pop() {
        if !include_root && !root_seen && pgno == root {
            root_seen = true;
            if pgno == 0 || pgno > out.limit {
                return Err(Error::InvalidDatabase("page number out of range"));
            }
            if !out.seen.insert(pgno) {
                return Err(Error::InvalidDatabase(
                    "page is referenced twice while freeing",
                ));
            }
        } else {
            out.push(pgno)?;
        }
        let page = pager.read_page(pgno)?;
        let header = PageHeader::parse(&page, pgno)?;

        for index in 0..header.n_cells {
            let pointer = header.cell_pointer(&page, index)?;
            let cell = page
                .get(pointer..)
                .ok_or(Error::InvalidDatabase("cell out of range"))?;
            match header.kind {
                PAGE_LEAF_TABLE => {
                    collect_overflow(pager, cell, CellKind::TableLeaf, usable, out)?;
                }
                PAGE_LEAF_INDEX => {
                    collect_overflow(pager, cell, CellKind::IndexLeaf, usable, out)?;
                }
                PAGE_INTERIOR_TABLE => stack.push(read_be_u32(&page, pointer)?),
                PAGE_INTERIOR_INDEX => {
                    stack.push(read_be_u32(&page, pointer)?);
                    collect_overflow(pager, cell, CellKind::IndexInterior, usable, out)?;
                }
                _ => return Err(Error::InvalidDatabase("unknown b-tree page type")),
            }
        }

        if matches!(header.kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
            let rightmost = read_be_u32(&page, header.header_offset + 8)?;
            stack.push(rightmost);
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellKind {
    TableLeaf,
    IndexLeaf,
    IndexInterior,
}

/// Records the overflow pages of a cell's payload.
fn collect_overflow(
    pager: &mut Pager,
    cell: &[u8],
    kind: CellKind,
    usable: u32,
    out: &mut Freed,
) -> Result<()> {
    let (payload_len, mut offset) = if kind == CellKind::IndexInterior {
        let (payload_len, len) = varint::read(
            cell.get(4..)
                .ok_or(Error::InvalidDatabase("truncated index cell"))?,
        )?;
        (payload_len, 4 + len)
    } else {
        varint::read(cell)?
    };
    if kind == CellKind::TableLeaf {
        let (_rowid, len) = varint::read(
            cell.get(offset..)
                .ok_or(Error::InvalidDatabase("truncated table cell"))?,
        )?;
        offset += len;
    }

    let payload_len =
        usize::try_from(payload_len).map_err(|_| Error::InvalidDatabase("payload too large"))?;
    let local = if kind == CellKind::TableLeaf {
        local_payload_size(usable, payload_len)
    } else {
        index_local_payload_size(usable, payload_len)
    };
    if local >= payload_len {
        return Ok(());
    }

    let pointer = offset
        .checked_add(local)
        .ok_or(Error::InvalidDatabase("overflow pointer offset overflow"))?;
    let mut next = read_be_u32(cell, pointer)?;
    // Every overflow page carries at least one payload byte, so the
    // payload length bounds the chain.
    let step = (usable as usize).saturating_sub(4).max(1);
    let mut remaining = payload_len - local;
    while remaining > 0 {
        if next == 0 {
            return Err(Error::InvalidDatabase(
                "overflow chain is shorter than the payload",
            ));
        }
        out.push(next)?;
        let page = pager.read_page(next)?;
        next = read_be_u32(&page, 0)?;
        remaining = remaining.saturating_sub(step);
    }
    if next != 0 {
        return Err(Error::InvalidDatabase(
            "overflow chain is longer than the payload",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::pager::Pager;

    const PAGE_SIZE: u32 = 512;

    /// A fresh in-memory database at the smallest page size, for compact
    /// hand-built pages.
    fn memory_pager() -> Pager {
        Pager::open_memory_with(PAGE_SIZE, 0).unwrap()
    }

    /// Writes an interior table page whose rightmost child is `child`.
    fn interior(pager: &mut Pager, pgno: u32, child: u32) {
        let mut page = vec![0u8; PAGE_SIZE as usize];
        page[0] = PAGE_INTERIOR_TABLE;
        page[3..5].copy_from_slice(&0u16.to_be_bytes());
        page[5..7].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
        page[8..12].copy_from_slice(&child.to_be_bytes());
        pager.write_page(pgno, &page).unwrap();
    }

    /// Writes a table leaf with one cell whose overflow pointer is `overflow`.
    fn table_leaf_with_overflow(pager: &mut Pager, pgno: u32, payload_len: u64, overflow: u32) {
        let mut cell = varint::encode(payload_len);
        cell.extend(varint::encode(1)); // rowid
        let payload_len = usize::try_from(payload_len).unwrap();
        let local = local_payload_size(PAGE_SIZE, payload_len);
        cell.extend(std::iter::repeat_n(0u8, local));
        cell.extend(overflow.to_be_bytes());

        let mut page = vec![0u8; PAGE_SIZE as usize];
        page[0] = PAGE_LEAF_TABLE;
        page[3..5].copy_from_slice(&1u16.to_be_bytes());
        let cell_offset = PAGE_SIZE as usize - cell.len();
        page[5..7].copy_from_slice(&(cell_offset as u16).to_be_bytes());
        page[8..10].copy_from_slice(&(cell_offset as u16).to_be_bytes());
        page[cell_offset..].copy_from_slice(&cell);
        pager.write_page(pgno, &page).unwrap();
    }

    /// Writes an overflow page whose successor is `next`.
    fn overflow(pager: &mut Pager, pgno: u32, next: u32) {
        let mut page = vec![0u8; PAGE_SIZE as usize];
        page[0..4].copy_from_slice(&next.to_be_bytes());
        pager.write_page(pgno, &page).unwrap();
    }

    #[test]
    fn rejects_a_page_referenced_twice() {
        let mut pager = memory_pager();
        let root = pager.allocate_page().unwrap();
        let child = pager.allocate_page().unwrap();
        let mut page = vec![0u8; PAGE_SIZE as usize];
        page[0] = PAGE_INTERIOR_TABLE;
        page[3..5].copy_from_slice(&1u16.to_be_bytes());
        page[5..7].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
        page[8..12].copy_from_slice(&child.to_be_bytes());
        let cell_offset = PAGE_SIZE as usize - 5;
        page[12..14].copy_from_slice(&(cell_offset as u16).to_be_bytes());
        page[cell_offset..cell_offset + 4].copy_from_slice(&child.to_be_bytes());
        page[cell_offset + 4] = 1; // rowid varint
        pager.write_page(root, &page).unwrap();

        let err = free_tree(&mut pager, root).unwrap_err();
        assert!(matches!(err, Error::InvalidDatabase(_)));
    }

    #[test]
    fn refuses_to_free_a_page_already_on_the_freelist() {
        let mut pager = memory_pager();
        let trunk = pager.allocate_page().unwrap();
        let leaf = pager.allocate_page().unwrap();
        // `leaf` is a valid empty table leaf, then both pages join the
        // freelist: `trunk` becomes the trunk and `leaf` one of its entries.
        let mut page = vec![0u8; PAGE_SIZE as usize];
        page[0] = PAGE_LEAF_TABLE;
        page[5..7].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
        pager.write_page(leaf, &page).unwrap();
        pager.free_page(trunk).unwrap();
        pager.free_page(leaf).unwrap();
        assert_eq!(pager.header().freelist_pages, 2);

        let err = free_tree(&mut pager, leaf).unwrap_err();
        assert!(matches!(err, Error::InvalidDatabase(_)));
        // The duplicate was refused, not appended.
        assert_eq!(pager.header().freelist_pages, 2);
    }

    #[test]
    fn rejects_a_cycle() {
        let mut pager = memory_pager();
        let root = pager.allocate_page().unwrap();
        let child = pager.allocate_page().unwrap();
        interior(&mut pager, root, child);
        interior(&mut pager, child, root);

        let err = free_tree(&mut pager, root).unwrap_err();
        assert!(matches!(err, Error::InvalidDatabase(_)));
    }

    #[test]
    fn rejects_page_zero_and_out_of_range_children() {
        for bad in [0, u32::MAX] {
            let mut pager = memory_pager();
            let root = pager.allocate_page().unwrap();
            interior(&mut pager, root, bad);
            let err = free_tree(&mut pager, root).unwrap_err();
            assert!(matches!(err, Error::InvalidDatabase(_)), "child {bad}");
        }
    }

    #[test]
    fn rejects_an_overflow_cycle() {
        let mut pager = memory_pager();
        let root = pager.allocate_page().unwrap();
        let ovfl = pager.allocate_page().unwrap();
        table_leaf_with_overflow(&mut pager, root, 1000, ovfl);
        overflow(&mut pager, ovfl, ovfl);

        let err = free_tree(&mut pager, root).unwrap_err();
        assert!(matches!(err, Error::InvalidDatabase(_)));
    }

    #[test]
    fn rejects_an_overflow_chain_that_is_too_long_or_too_short() {
        // 1000 bytes needs two overflow pages at this page size.
        let mut pager = memory_pager();
        let root = pager.allocate_page().unwrap();
        let first = pager.allocate_page().unwrap();
        let second = pager.allocate_page().unwrap();
        let third = pager.allocate_page().unwrap();
        table_leaf_with_overflow(&mut pager, root, 1000, first);
        overflow(&mut pager, first, second);
        overflow(&mut pager, second, third);
        overflow(&mut pager, third, 0);
        assert!(matches!(
            free_tree(&mut pager, root).unwrap_err(),
            Error::InvalidDatabase(_)
        ));

        let mut pager = memory_pager();
        let root = pager.allocate_page().unwrap();
        let first = pager.allocate_page().unwrap();
        table_leaf_with_overflow(&mut pager, root, 1000, first);
        overflow(&mut pager, first, 0);
        assert!(matches!(
            free_tree(&mut pager, root).unwrap_err(),
            Error::InvalidDatabase(_)
        ));
    }

    #[test]
    fn frees_a_deep_tree_without_recursing() {
        let mut pager = memory_pager();
        let root = pager.allocate_page().unwrap();
        let mut previous = root;
        for _ in 0..2000 {
            let page = pager.allocate_page().unwrap();
            interior(&mut pager, previous, page);
            previous = page;
        }
        // The last page is an empty leaf.
        let mut leaf = vec![0u8; PAGE_SIZE as usize];
        leaf[0] = PAGE_LEAF_TABLE;
        leaf[5..7].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
        pager.write_page(previous, &leaf).unwrap();

        let total = pager.db_size_pages();
        free_tree(&mut pager, root).unwrap();
        assert_eq!(pager.header().freelist_pages, total - 1);

        // Every freed page appears exactly once on the freelist.
        let mut seen = HashSet::new();
        let mut trunk = pager.header().freelist_trunk;
        while trunk != 0 {
            assert!(seen.insert(trunk));
            let page = pager.read_page(trunk).unwrap();
            let next = u32::from_be_bytes([page[0], page[1], page[2], page[3]]);
            let count = u32::from_be_bytes([page[4], page[5], page[6], page[7]]);
            for index in 0..count as usize {
                let at = 8 + index * 4;
                let leaf = u32::from_be_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]]);
                assert!(seen.insert(leaf));
            }
            trunk = next;
        }
        assert_eq!(seen.len() as u32, total - 1);
    }
}
