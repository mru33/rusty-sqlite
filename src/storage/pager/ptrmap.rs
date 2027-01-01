//! Pointer-map pages for auto-vacuum databases.
//!
//! An auto-vacuum database stores, for every page after the first, the page
//! that owns it: a b-tree page names its parent, an overflow page names the
//! b-tree page (first overflow page) or the previous overflow page, a root
//! page has no parent, and a free page is marked as such. The entries live in
//! dedicated *pointer-map* pages, the first of which is page 2. Each map page
//! covers `usable_size / 5 + 1` pages (itself included) and holds 5-byte
//! entries: one type byte and a big-endian parent page number.
//!
//! This module keeps those pages in step with the b-tree: it can rebuild the
//! whole map from the database contents, relocate a page (patching every
//! reference to it) and take an exact page out of the freelist. The
//! auto-vacuum commit and incremental-vacuum drivers live in [`super::vacuum`].

use std::collections::HashMap;

use crate::{
    error::{Error, Result},
    storage::{
        btree::{
            PAGE_INTERIOR_INDEX, PAGE_INTERIOR_TABLE, PAGE_LEAF_INDEX, PAGE_LEAF_TABLE, PageHeader,
            index_local_payload_size, local_payload_size, read_be_u32,
        },
        varint,
    },
};

use super::{Pager, header::be_u32};

/// Pointer-map entry: a b-tree root page (parent is 0).
pub(super) const PTRMAP_ROOTPAGE: u8 = 1;
/// Pointer-map entry: a page on the freelist.
pub(super) const PTRMAP_FREEPAGE: u8 = 2;
/// Pointer-map entry: the first overflow page of a cell.
pub(super) const PTRMAP_OVERFLOW1: u8 = 3;
/// Pointer-map entry: a later overflow page of a chain.
pub(super) const PTRMAP_OVERFLOW2: u8 = 4;
/// Pointer-map entry: an ordinary b-tree page.
pub(super) const PTRMAP_BTREE: u8 = 5;

/// Number of page numbers spanned by one pointer-map page, itself included.
fn pages_per_map_page(usable: u32) -> u32 {
    usable / 5 + 1
}

/// The page at the file-system "pending byte", which is never used.
fn pending_byte_page(page_size: u32) -> u32 {
    0x4000_0000u32 / page_size + 1
}

/// The pointer-map page that holds `pgno`'s entry, or 0 when `pgno` has no
/// entry (page 1 and the pointer-map pages themselves).
pub(super) fn ptrmap_page_number(pgno: u32, usable: u32, page_size: u32) -> u32 {
    if pgno < 2 {
        return 0;
    }
    let per_map = pages_per_map_page(usable);
    let index = (pgno - 2) / per_map;
    let mut map = index * per_map + 2;
    if map == pending_byte_page(page_size) {
        map += 1;
    }
    map
}

/// One cell on a b-tree page, as far as overflow handling cares.
#[derive(Clone, Copy)]
enum CellKind {
    TableLeaf,
    IndexLeaf,
    IndexInterior,
}

impl CellKind {
    fn for_page(kind: u8) -> Option<Self> {
        match kind {
            PAGE_LEAF_TABLE => Some(Self::TableLeaf),
            PAGE_LEAF_INDEX => Some(Self::IndexLeaf),
            PAGE_INTERIOR_INDEX => Some(Self::IndexInterior),
            // Interior table cells carry no payload, so no overflow.
            _ => None,
        }
    }
}

/// Offset of the 4-byte first-overflow pointer inside a cell, when the
/// payload spills to overflow pages.
fn overflow_pointer_offset(cell: &[u8], kind: CellKind, usable: u32) -> Result<Option<usize>> {
    let (payload_len, mut offset) = match kind {
        CellKind::IndexInterior => {
            let rest = cell
                .get(4..)
                .ok_or(Error::InvalidDatabase("truncated index cell"))?;
            let (payload_len, len) = varint::read(rest)?;
            (payload_len, 4 + len)
        }
        CellKind::TableLeaf | CellKind::IndexLeaf => varint::read(cell)?,
    };
    if matches!(kind, CellKind::TableLeaf) {
        let rest = cell
            .get(offset..)
            .ok_or(Error::InvalidDatabase("truncated table cell"))?;
        let (_rowid, len) = varint::read(rest)?;
        offset += len;
    }
    let payload_len =
        usize::try_from(payload_len).map_err(|_| Error::InvalidDatabase("payload too large"))?;
    let local = match kind {
        CellKind::TableLeaf => local_payload_size(usable, payload_len),
        CellKind::IndexLeaf | CellKind::IndexInterior => {
            index_local_payload_size(usable, payload_len)
        }
    };
    if local >= payload_len {
        return Ok(None);
    }
    Ok(Some(offset + local))
}

impl Pager {
    /// Whether `pgno` is a pointer-map page for this database.
    pub fn is_pointer_map_page(&self, pgno: u32) -> bool {
        self.is_auto_vacuum()
            && pgno >= 2
            && ptrmap_page_number(pgno, self.ptrmap_usable_size(), self.header.page_size) == pgno
    }

    /// Reads the pointer-map entry for `pgno`: its type and parent page.
    ///
    /// Returns `None` when the page has no entry (page 1, a map page) or the
    /// entry is uninitialised.
    pub fn ptrmap_get(&mut self, pgno: u32) -> Result<Option<(u8, u32)>> {
        if !self.is_auto_vacuum() {
            return Ok(None);
        }
        let map = ptrmap_page_number(pgno, self.ptrmap_usable_size(), self.header.page_size);
        if map == 0 || map == pgno || map > self.db_size_pages {
            return Ok(None);
        }
        let Some(delta) = pgno.checked_sub(map).and_then(|d| d.checked_sub(1)) else {
            return Ok(None);
        };
        let offset = 5 * usize::try_from(delta)
            .map_err(|_| Error::InvalidDatabase("pointer-map offset overflow"))?;
        let page = self.read_page(map)?;
        if offset + 5 > page.len() {
            return Ok(None);
        }
        let kind = page[offset];
        if kind == 0 {
            return Ok(None);
        }
        Ok(Some((kind, be_u32(&page, offset + 1))))
    }

    /// Writes one pointer-map entry.
    fn ptrmap_put(&mut self, pgno: u32, kind: u8, parent: u32) -> Result<()> {
        let map = ptrmap_page_number(pgno, self.ptrmap_usable_size(), self.header.page_size);
        if map == 0 || map == pgno {
            return Ok(());
        }
        if map > self.db_size_pages {
            return Err(Error::InvalidDatabase(
                "pointer-map page is outside the database",
            ));
        }
        let delta = pgno
            .checked_sub(map)
            .and_then(|d| d.checked_sub(1))
            .ok_or(Error::InvalidDatabase("pointer-map entry out of range"))?;
        let offset = 5 * usize::try_from(delta)
            .map_err(|_| Error::InvalidDatabase("pointer-map offset overflow"))?;
        let mut page = self.read_page(map)?;
        if offset + 5 > page.len() {
            return Err(Error::InvalidDatabase("pointer-map entry out of range"));
        }
        page[offset] = kind;
        page[offset + 1..offset + 5].copy_from_slice(&parent.to_be_bytes());
        self.write_page(map, &page)
    }

    /// Recomputes every pointer-map entry from the database contents and
    /// refreshes the largest-root-page header field.
    ///
    /// Every page must be reachable from a b-tree (as a page, a child or an
    /// overflow page), be a pointer-map page, or be on the freelist; anything
    /// else is reported as corruption instead of being silently overwritten.
    pub(super) fn rebuild_pointer_map(&mut self) -> Result<()> {
        if !self.is_auto_vacuum() {
            return Ok(());
        }
        let usable = self.ptrmap_usable_size();
        let page_size = self.header.page_size;
        let db_size = self.db_size_pages;

        let mut marks: HashMap<u32, (u8, u32)> = HashMap::new();
        // Page 1 is the schema root and takes no pointer-map entry itself.
        mark_tree(self, 1, 0, false, &mut marks)?;
        let entries = self.schema_entries()?;
        let mut largest_root = 1;
        for entry in entries.iter() {
            if entry.root_page == 0 {
                continue;
            }
            largest_root = largest_root.max(entry.root_page);
            mark_tree(self, entry.root_page, 0, true, &mut marks)?;
        }
        self.mark_freelist(&mut marks)?;

        let pending = pending_byte_page(page_size);
        for pgno in 1..=db_size {
            if pgno == 1 || pgno == pending || ptrmap_page_number(pgno, usable, page_size) == pgno {
                continue;
            }
            if !marks.contains_key(&pgno) {
                return Err(Error::InvalidDatabase(
                    "page is not reachable from any b-tree, overflow chain or the freelist",
                ));
            }
        }

        // Group the entries by the map page that stores them.
        let mut by_map: HashMap<u32, Vec<(u32, u8, u32)>> = HashMap::new();
        for (pgno, (kind, parent)) in &marks {
            let map = ptrmap_page_number(*pgno, usable, page_size);
            if map == 0 || map == *pgno {
                continue;
            }
            by_map.entry(map).or_default().push((*pgno, *kind, *parent));
        }

        // Rewrite every existing map page: entries for pages beyond the
        // database (stale after a truncation) are cleared.
        for map in 2..=db_size {
            if ptrmap_page_number(map, usable, page_size) != map {
                continue;
            }
            let mut page = vec![0u8; page_size as usize];
            if let Some(entries) = by_map.get(&map) {
                for (pgno, kind, parent) in entries {
                    let delta = (*pgno)
                        .checked_sub(map)
                        .and_then(|d| d.checked_sub(1))
                        .ok_or(Error::InvalidDatabase("pointer-map entry out of range"))?;
                    let offset = 5 * usize::try_from(delta)
                        .map_err(|_| Error::InvalidDatabase("pointer-map offset overflow"))?;
                    if offset + 5 > page.len() {
                        return Err(Error::InvalidDatabase("pointer-map entry out of range"));
                    }
                    page[offset] = *kind;
                    page[offset + 1..offset + 5].copy_from_slice(&parent.to_be_bytes());
                }
            }
            // Skip the write when the map page is already correct, so a
            // header-only transaction does not journal every map page.
            if self.read_page(map)? == page {
                continue;
            }
            self.write_page(map, &page)?;
        }

        self.header.largest_root_btree = largest_root;
        Ok(())
    }

    fn ptrmap_usable_size(&self) -> u32 {
        self.header
            .page_size
            .saturating_sub(u32::from(self.header.reserved_space))
    }

    fn freelist_max_entries(&self) -> usize {
        let usable = self.ptrmap_usable_size() as usize;
        (usable / 4).saturating_sub(2)
    }

    /// Marks every page on the freelist as free.
    fn mark_freelist(&mut self, marks: &mut HashMap<u32, (u8, u32)>) -> Result<()> {
        let max_entries = self.freelist_max_entries();
        let mut trunk = self.header.freelist_trunk;
        let mut visited = 0u32;
        while trunk != 0 {
            if trunk > self.db_size_pages || self.is_pointer_map_page(trunk) {
                return Err(Error::InvalidDatabase("invalid freelist trunk page"));
            }
            if marks.insert(trunk, (PTRMAP_FREEPAGE, 0)).is_some() {
                return Err(Error::InvalidDatabase("freelist page is referenced twice"));
            }
            let page = self.read_page(trunk)?;
            let next = be_u32(&page, 0);
            let count = be_u32(&page, 4) as usize;
            if count > max_entries {
                return Err(Error::InvalidDatabase("freelist count out of range"));
            }
            for index in 0..count {
                let leaf = be_u32(&page, 8 + index * 4);
                if leaf == 0 || leaf > self.db_size_pages || self.is_pointer_map_page(leaf) {
                    return Err(Error::InvalidDatabase("invalid freelist leaf page"));
                }
                if marks.insert(leaf, (PTRMAP_FREEPAGE, 0)).is_some() {
                    return Err(Error::InvalidDatabase("freelist page is referenced twice"));
                }
            }
            visited += 1;
            if visited > self.db_size_pages {
                return Err(Error::InvalidDatabase("freelist trunk chain is cyclic"));
            }
            trunk = next;
        }
        Ok(())
    }

    /// Removes exactly `target` from the freelist, keeping the trunk chain
    /// intact: a leaf is dropped from its trunk, an empty trunk is unlinked,
    /// and a non-empty trunk hands its entries to one of its leaves.
    ///
    /// Returns whether the page was found.
    pub(super) fn take_from_freelist_exact(&mut self, target: u32) -> Result<bool> {
        let max_entries = self.freelist_max_entries();
        let mut previous = 0u32;
        let mut trunk = self.header.freelist_trunk;
        let mut visited = 0u32;
        while trunk != 0 {
            if trunk == target {
                let page = self.read_page(trunk)?;
                let next = be_u32(&page, 0);
                let count = be_u32(&page, 4) as usize;
                if count > max_entries {
                    return Err(Error::InvalidDatabase("freelist count out of range"));
                }
                if count == 0 {
                    self.link_previous_trunk(previous, next)?;
                } else {
                    // Move the trunk contents to one of its leaves.
                    let leaf = be_u32(&page, 8 + (count - 1) * 4);
                    let mut promoted = vec![0u8; self.header.page_size as usize];
                    promoted[0..4].copy_from_slice(&next.to_be_bytes());
                    promoted[4..8].copy_from_slice(&(count as u32 - 1).to_be_bytes());
                    promoted[8..8 + (count - 1) * 4].copy_from_slice(&page[8..8 + (count - 1) * 4]);
                    self.write_page(leaf, &promoted)?;
                    self.link_previous_trunk(previous, leaf)?;
                }
                self.header.freelist_pages = self.header.freelist_pages.saturating_sub(1);
                return Ok(true);
            }
            let page = self.read_page(trunk)?;
            let next = be_u32(&page, 0);
            let count = be_u32(&page, 4) as usize;
            if count > max_entries {
                return Err(Error::InvalidDatabase("freelist count out of range"));
            }
            for index in 0..count {
                if be_u32(&page, 8 + index * 4) == target {
                    let mut page = page;
                    let last = be_u32(&page, 8 + (count - 1) * 4);
                    page[8 + index * 4..8 + index * 4 + 4].copy_from_slice(&last.to_be_bytes());
                    page[4..8].copy_from_slice(&(count as u32 - 1).to_be_bytes());
                    self.write_page(trunk, &page)?;
                    self.header.freelist_pages = self.header.freelist_pages.saturating_sub(1);
                    return Ok(true);
                }
            }
            visited += 1;
            if visited > self.db_size_pages {
                return Err(Error::InvalidDatabase("freelist trunk chain is cyclic"));
            }
            previous = trunk;
            trunk = next;
        }
        Ok(false)
    }

    /// Points the freelist at `next` after `previous` (header when 0).
    fn link_previous_trunk(&mut self, previous: u32, next: u32) -> Result<()> {
        if previous == 0 {
            self.header.freelist_trunk = next;
        } else {
            let mut page = self.read_page(previous)?;
            page[0..4].copy_from_slice(&next.to_be_bytes());
            self.write_page(previous, &page)?;
        }
        Ok(())
    }

    /// Picks and removes the highest freelist page below `limit`.
    pub(super) fn find_free_page_below(&mut self, limit: u32) -> Result<Option<u32>> {
        let max_entries = self.freelist_max_entries();
        let mut best = None;
        let mut trunk = self.header.freelist_trunk;
        let mut visited = 0u32;
        while trunk != 0 {
            let page = self.read_page(trunk)?;
            let count = be_u32(&page, 4) as usize;
            if count > max_entries {
                return Err(Error::InvalidDatabase("freelist count out of range"));
            }
            if trunk < limit && !self.is_pointer_map_page(trunk) {
                best = Some(best.map_or(trunk, |current: u32| current.max(trunk)));
            }
            for index in 0..count {
                let leaf = be_u32(&page, 8 + index * 4);
                if leaf < limit && !self.is_pointer_map_page(leaf) {
                    best = Some(best.map_or(leaf, |current: u32| current.max(leaf)));
                }
            }
            visited += 1;
            if visited > self.db_size_pages {
                return Err(Error::InvalidDatabase("freelist trunk chain is cyclic"));
            }
            trunk = be_u32(&page, 0);
        }
        if let Some(page) = best {
            if !self.take_from_freelist_exact(page)? {
                return Err(Error::InvalidDatabase(
                    "freelist page disappeared during vacuum",
                ));
            }
            return Ok(Some(page));
        }
        Ok(None)
    }

    /// Moves the content of `from` to the (already free) page `to`, patching
    /// every reference and keeping the pointer map consistent.
    pub(super) fn relocate_page(&mut self, from: u32, to: u32) -> Result<()> {
        let Some((kind, parent)) = self.ptrmap_get(from)? else {
            return Err(Error::InvalidDatabase(
                "cannot relocate a page without a pointer-map entry",
            ));
        };
        if kind == PTRMAP_FREEPAGE {
            return Err(Error::Unsupported("relocating a free page"));
        }
        let data = self.read_page(from)?;
        match kind {
            PTRMAP_ROOTPAGE => {}
            PTRMAP_BTREE => self.patch_btree_child(parent, from, to)?,
            PTRMAP_OVERFLOW1 => self.patch_overflow_first(parent, from, to)?,
            PTRMAP_OVERFLOW2 => self.patch_overflow_next(parent, from, to)?,
            _ => {
                return Err(Error::InvalidDatabase("unknown pointer-map entry type"));
            }
        }
        self.write_page(to, &data)?;
        self.ptrmap_put(to, kind, parent)?;
        // A root's children are ordinary b-tree pages below it.
        let child_kind = if kind == PTRMAP_ROOTPAGE {
            PTRMAP_BTREE
        } else {
            kind
        };
        self.reparent_children(to, child_kind, &data)?;
        self.ptrmap_put(from, PTRMAP_FREEPAGE, 0)?;
        if kind == PTRMAP_ROOTPAGE {
            self.update_schema_root(from, to)?;
        }
        Ok(())
    }

    /// Rewrites the `sqlite_schema` row whose root page moved from `from` to
    /// `to`. The schema b-tree is rebuilt through its writer, so a payload
    /// that changes size is handled like any other table edit.
    fn update_schema_root(&mut self, from: u32, to: u32) -> Result<()> {
        let rows = crate::storage::table::scan(self, 1)?;
        let Some((rowid, mut values)) = rows.into_iter().find(|(_, values)| {
            matches!(values.get(3), Some(crate::storage::record::Value::Integer(root)) if *root == i64::from(from))
        }) else {
            return Err(Error::InvalidDatabase(
                "relocated root has no sqlite_schema row",
            ));
        };
        values[3] = crate::storage::record::Value::Integer(i64::from(to));
        let payload = crate::storage::record::encode(&values);
        let mut writer = crate::storage::btree_write::BtreeWriter::table(self, 1);
        writer.delete_row(rowid)?;
        writer.insert_row(rowid, &payload)?;
        self.invalidate_schema_cache();
        Ok(())
    }

    /// Replaces the child pointer `from` with `to` on an interior page.
    fn patch_btree_child(&mut self, parent: u32, from: u32, to: u32) -> Result<()> {
        let mut page = self.read_page(parent)?;
        let header = PageHeader::parse(&page, parent)?;
        if !matches!(header.kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
            return Err(Error::InvalidDatabase(
                "pointer-map parent is not an interior page",
            ));
        }
        let mut patched = false;
        for index in 0..header.n_cells {
            let pointer = header.cell_pointer(&page, index)?;
            if read_be_u32(&page, pointer)? == from {
                page[pointer..pointer + 4].copy_from_slice(&to.to_be_bytes());
                patched = true;
            }
        }
        let rightmost = header.header_offset + 8;
        if read_be_u32(&page, rightmost)? == from {
            page[rightmost..rightmost + 4].copy_from_slice(&to.to_be_bytes());
            patched = true;
        }
        if !patched {
            return Err(Error::InvalidDatabase(
                "parent page does not reference the relocated page",
            ));
        }
        self.write_page(parent, &page)
    }

    /// Replaces the first-overflow pointer `from` with `to` in a b-tree cell.
    fn patch_overflow_first(&mut self, parent: u32, from: u32, to: u32) -> Result<()> {
        let mut page = self.read_page(parent)?;
        let header = PageHeader::parse(&page, parent)?;
        let usable = self.ptrmap_usable_size();
        let mut patched = false;
        for index in 0..header.n_cells {
            let pointer = header.cell_pointer(&page, index)?;
            let cell = &page[pointer..];
            let Some(kind) = CellKind::for_page(header.kind) else {
                continue;
            };
            let Some(offset) = overflow_pointer_offset(cell, kind, usable)? else {
                continue;
            };
            let at = pointer + offset;
            if read_be_u32(&page, at)? == from {
                page[at..at + 4].copy_from_slice(&to.to_be_bytes());
                patched = true;
            }
        }
        if !patched {
            return Err(Error::InvalidDatabase(
                "parent page does not reference the overflow page",
            ));
        }
        self.write_page(parent, &page)
    }

    /// Replaces the next-overflow pointer `from` with `to`.
    fn patch_overflow_next(&mut self, parent: u32, from: u32, to: u32) -> Result<()> {
        let mut page = self.read_page(parent)?;
        if be_u32(&page, 0) != from {
            return Err(Error::InvalidDatabase(
                "overflow page does not reference the relocated page",
            ));
        }
        page[0..4].copy_from_slice(&to.to_be_bytes());
        self.write_page(parent, &page)
    }

    /// Rewrites the pointer-map parents of every child of a page that just
    /// moved from one page number to another.
    fn reparent_children(&mut self, parent: u32, kind: u8, data: &[u8]) -> Result<()> {
        match kind {
            PTRMAP_BTREE => {
                let header = PageHeader::parse(data, parent)?;
                let usable = self.ptrmap_usable_size();
                for index in 0..header.n_cells {
                    let pointer = header.cell_pointer(data, index)?;
                    let cell = &data[pointer..];
                    if matches!(header.kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
                        let child = read_be_u32(data, pointer)?;
                        self.ptrmap_put(child, PTRMAP_BTREE, parent)?;
                    }
                    if let Some(cell_kind) = CellKind::for_page(header.kind)
                        && let Some(offset) = overflow_pointer_offset(cell, cell_kind, usable)?
                    {
                        let overflow = read_be_u32(cell, offset)?;
                        if overflow != 0 {
                            self.ptrmap_put(overflow, PTRMAP_OVERFLOW1, parent)?;
                        }
                    }
                }
                if matches!(header.kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
                    let rightmost = read_be_u32(data, header.header_offset + 8)?;
                    self.ptrmap_put(rightmost, PTRMAP_BTREE, parent)?;
                }
            }
            PTRMAP_OVERFLOW1 | PTRMAP_OVERFLOW2 => {
                let next = be_u32(data, 0);
                if next != 0 {
                    self.ptrmap_put(next, PTRMAP_OVERFLOW2, parent)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Marks one b-tree and all of its descendants, including overflow chains.
fn mark_tree(
    pager: &mut Pager,
    root: u32,
    parent: u32,
    is_root: bool,
    marks: &mut HashMap<u32, (u8, u32)>,
) -> Result<()> {
    let usable = pager.ptrmap_usable_size();
    let mut stack = vec![(
        root,
        if is_root {
            PTRMAP_ROOTPAGE
        } else {
            PTRMAP_BTREE
        },
        parent,
    )];
    while let Some((pgno, kind, parent)) = stack.pop() {
        if pgno == 0 || pgno > pager.db_size_pages {
            return Err(Error::InvalidDatabase(
                "b-tree references a page out of range",
            ));
        }
        if pager.is_pointer_map_page(pgno) {
            return Err(Error::InvalidDatabase(
                "b-tree references a pointer-map page",
            ));
        }
        if pgno == 1 && kind != PTRMAP_ROOTPAGE && kind != PTRMAP_BTREE {
            return Err(Error::InvalidDatabase("page 1 is not a b-tree page"));
        }
        if marks.insert(pgno, (kind, parent)).is_some() {
            // Page 1 has no pointer-map entry, but a second reference to it
            // is corruption (and would loop forever if we kept walking it).
            return Err(Error::InvalidDatabase("page is referenced twice"));
        }

        let page = pager.read_page(pgno)?;
        if kind == PTRMAP_OVERFLOW1 || kind == PTRMAP_OVERFLOW2 {
            // Overflow pages have no b-tree header: just follow the chain.
            let next = be_u32(&page, 0);
            if next != 0 {
                stack.push((next, PTRMAP_OVERFLOW2, pgno));
            }
            continue;
        }

        let header = PageHeader::parse(&page, pgno)?;
        for index in 0..header.n_cells {
            let pointer = header.cell_pointer(&page, index)?;
            let cell = &page[pointer..];
            match header.kind {
                PAGE_INTERIOR_TABLE => {
                    stack.push((read_be_u32(&page, pointer)?, PTRMAP_BTREE, pgno));
                }
                PAGE_INTERIOR_INDEX => {
                    stack.push((read_be_u32(&page, pointer)?, PTRMAP_BTREE, pgno));
                    mark_cell_overflow(cell, CellKind::IndexInterior, usable, pgno, &mut stack)?;
                }
                PAGE_LEAF_TABLE => {
                    mark_cell_overflow(cell, CellKind::TableLeaf, usable, pgno, &mut stack)?;
                }
                PAGE_LEAF_INDEX => {
                    mark_cell_overflow(cell, CellKind::IndexLeaf, usable, pgno, &mut stack)?;
                }
                _ => return Err(Error::InvalidDatabase("unknown b-tree page type")),
            }
        }
        if matches!(header.kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
            let rightmost = read_be_u32(&page, header.header_offset + 8)?;
            stack.push((rightmost, PTRMAP_BTREE, pgno));
        }
    }
    Ok(())
}

/// Pushes the first overflow page of a cell, if any, onto the work stack.
fn mark_cell_overflow(
    cell: &[u8],
    kind: CellKind,
    usable: u32,
    parent: u32,
    stack: &mut Vec<(u32, u8, u32)>,
) -> Result<()> {
    if let Some(offset) = overflow_pointer_offset(cell, kind, usable)? {
        let overflow = read_be_u32(cell, offset)?;
        if overflow != 0 {
            stack.push((overflow, PTRMAP_OVERFLOW1, parent));
        }
    }
    Ok(())
}
