//! Returning the pages of a b-tree to the pager's freelist.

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
    let mut freed = Freed::default();
    collect(pager, root, &mut freed)?;
    for pgno in freed.pages {
        pager.free_page(pgno)?;
    }
    Ok(())
}

/// Frees every page below `root`, keeping the root page itself.
pub fn free_children(pager: &mut Pager, root: u32) -> Result<()> {
    let mut freed = Freed::default();
    collect(pager, root, &mut freed)?;
    for pgno in freed.pages.into_iter().filter(|pgno| *pgno != root) {
        pager.free_page(pgno)?;
    }
    Ok(())
}

/// Frees the overflow pages of one table leaf cell.
pub fn free_table_leaf_overflow(pager: &mut Pager, cell: &[u8]) -> Result<()> {
    let usable = pager.header().usable_size();
    let mut freed = Freed::default();
    collect_overflow(pager, cell, CellKind::TableLeaf, usable, &mut freed)?;
    for pgno in freed.pages {
        pager.free_page(pgno)?;
    }
    Ok(())
}

/// Frees the overflow pages of one index leaf cell.
pub fn free_index_leaf_overflow(pager: &mut Pager, cell: &[u8]) -> Result<()> {
    let usable = pager.header().usable_size();
    let mut freed = Freed::default();
    collect_overflow(pager, cell, CellKind::IndexLeaf, usable, &mut freed)?;
    for pgno in freed.pages {
        pager.free_page(pgno)?;
    }
    Ok(())
}

/// Pages collected for freeing, in visit order, with O(1) duplicate
/// detection (a page reached twice means corruption).
#[derive(Default)]
struct Freed {
    pages: Vec<u32>,
    seen: HashSet<u32>,
}

impl Freed {
    fn push(&mut self, pgno: u32) -> Result<()> {
        if !self.seen.insert(pgno) {
            return Err(Error::InvalidDatabase(
                "page is referenced twice while freeing",
            ));
        }
        self.pages.push(pgno);
        Ok(())
    }
}

fn collect(pager: &mut Pager, pgno: u32, out: &mut Freed) -> Result<()> {
    out.push(pgno)?;
    let page = pager.read_page(pgno)?;
    let header = PageHeader::parse(&page, pgno)?;
    let usable = pager.header().usable_size();

    for index in 0..header.n_cells {
        let pointer = header.cell_pointer(&page, index)?;
        let cell = page
            .get(pointer..)
            .ok_or(Error::InvalidDatabase("cell out of range"))?;
        match header.kind {
            PAGE_LEAF_TABLE => collect_overflow(pager, cell, CellKind::TableLeaf, usable, out)?,
            PAGE_LEAF_INDEX => collect_overflow(pager, cell, CellKind::IndexLeaf, usable, out)?,
            PAGE_INTERIOR_TABLE => collect(pager, read_be_u32(&page, pointer)?, out)?,
            PAGE_INTERIOR_INDEX => {
                collect(pager, read_be_u32(&page, pointer)?, out)?;
                collect_overflow(pager, cell, CellKind::IndexInterior, usable, out)?;
            }
            _ => return Err(Error::InvalidDatabase("unknown b-tree page type")),
        }
    }

    if matches!(header.kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
        let rightmost = read_be_u32(&page, header.header_offset + 8)?;
        collect(pager, rightmost, out)?;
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

    let mut next = read_be_u32(cell, offset + local)?;
    // Every overflow page carries at least one payload byte, so the
    // payload length bounds the chain.
    let mut remaining = payload_len - local;
    while next != 0 && remaining > 0 {
        out.push(next)?;
        let page = pager.read_page(next)?;
        next = read_be_u32(&page, 0)?;
        remaining = remaining.saturating_sub(usable as usize - 4);
    }
    Ok(())
}
