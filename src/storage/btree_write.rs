//! B-tree insertion and deletion for table and index pages.
//!
//! Pages are rebuilt from their raw cells on every modification, so there
//! is no freeblock bookkeeping: a modified page is simply defragmented.
//! Splits propagate up the search path and a root split keeps the root page
//! number stable by copying its content into two new children.

use std::{cell::RefCell, cmp::Ordering, collections::HashSet};

thread_local! {
    static DELETE_BATCH_SCRATCH_PAGE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

use crate::{
    error::{Error, Result},
    storage::{
        btree::{
            PAGE_INTERIOR_INDEX, PAGE_INTERIOR_TABLE, PAGE_LEAF_INDEX, PAGE_LEAF_TABLE, PageHeader,
            assemble_overflow, index_local_payload_size, local_payload_size, read_be_u32,
        },
        free,
        keyinfo::KeyInfo,
        pager::Pager,
        record, varint,
    },
};

/// Which b-tree a writer operates on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKind {
    /// A table b-tree: leaf cells carry a rowid and a record.
    Table,
    /// An index b-tree: leaf cells carry only a record.
    Index,
}

/// Cached mutable state for a hinted append leaf page.
///
/// Used by the sequential bulk-insert fast path to avoid reparsing the page
/// header on every row when appending to the same non-fragmented leaf.
#[derive(Debug, Clone, Copy)]
pub struct AppendLeafState {
    pub n_cells: usize,
    pub content_start: usize,
    pub header_offset: usize,
}

/// One leaf's fixed-size updates, pending a single pager write.
///
/// Callers must exclude observers and pager reads between updates, flush before
/// structural changes/commit, and roll back the statement on any error.
#[derive(Default)]
pub(crate) struct UpdateLeafBatch {
    leaf: Option<(u32, PageHeader)>,
    page: Vec<u8>,
    dirty: bool,
}

impl UpdateLeafBatch {
    pub(crate) fn flush(&mut self, pager: &mut Pager) -> Result<()> {
        if self.dirty {
            let (leaf, _) = self
                .leaf
                .ok_or(Error::InvalidDatabase("missing update leaf"))?;
            pager.write_page_swap(leaf, &mut self.page)?;
        }
        self.leaf = None;
        self.dirty = false;
        Ok(())
    }
}

impl TreeKind {
    fn leaf(self) -> u8 {
        match self {
            Self::Table => PAGE_LEAF_TABLE,
            Self::Index => PAGE_LEAF_INDEX,
        }
    }

    fn interior(self) -> u8 {
        match self {
            Self::Table => PAGE_INTERIOR_TABLE,
            Self::Index => PAGE_INTERIOR_INDEX,
        }
    }
}

/// An index key: the local payload prefix plus what is needed to reassemble
/// the full record through the pager.
#[derive(Clone, Copy)]
struct IndexKey<'a> {
    /// Payload bytes stored directly in the cell.
    local: &'a [u8],
    /// First overflow page, or 0 when the payload is entirely local.
    overflow: u32,
    /// Total record length (the payload-length varint).
    payload_len: usize,
}

impl<'a> IndexKey<'a> {
    /// A key for an in-memory payload that has no overflow.
    fn from_payload(payload: &'a [u8]) -> Self {
        Self {
            local: payload,
            overflow: 0,
            payload_len: payload.len(),
        }
    }
}

/// A cell's ordering key.
#[derive(Clone, Copy)]
enum CellKey<'a> {
    Rowid(i64),
    Record(IndexKey<'a>),
}

#[inline]
fn read_varint_fast(buf: &[u8]) -> Result<(u64, usize)> {
    let Some(&first) = buf.first() else {
        return varint::read(buf);
    };
    if first < 0x80 {
        return Ok((u64::from(first), 1));
    }
    let Some(&second) = buf.get(1) else {
        return varint::read(buf);
    };
    if second < 0x80 {
        return Ok(((u64::from(first & 0x7f) << 7) | u64::from(second), 2));
    }
    let Some(&third) = buf.get(2) else {
        return varint::read(buf);
    };
    if third < 0x80 {
        return Ok((
            (u64::from(first & 0x7f) << 14)
                | (u64::from(second & 0x7f) << 7)
                | u64::from(third),
            3,
        ));
    }
    varint::read(buf)
}

/// Extracts the ordering key of a cell.
///
/// Index keys keep the local payload prefix, the overflow page number and
/// the total payload length so comparisons can reassemble the full record.
fn cell_key(kind: TreeKind, cell: &[u8], interior: bool, usable: u32) -> Result<CellKey<'_>> {
    match kind {
        TreeKind::Table => {
            let offset = if interior { 4 } else { varint::read(cell)?.1 };
            let (rowid, _) = varint::read(
                cell.get(offset..)
                    .ok_or(Error::InvalidDatabase("truncated table cell"))?,
            )?;
            Ok(CellKey::Rowid(rowid.cast_signed()))
        }
        TreeKind::Index => {
            let offset = if interior { 4 } else { 0 };
            let (payload_len, len) = varint::read(
                cell.get(offset..)
                    .ok_or(Error::InvalidDatabase("truncated index cell"))?,
            )?;
            let payload_len = usize::try_from(payload_len)
                .map_err(|_| Error::InvalidDatabase("payload too large"))?;
            let data = cell
                .get(offset + len..)
                .ok_or(Error::InvalidDatabase("truncated index cell"))?;
            let local_len = index_local_payload_size(usable, payload_len);
            let local = data
                .get(..local_len)
                .ok_or(Error::InvalidDatabase("truncated local payload"))?;
            let overflow = if local_len < payload_len {
                read_be_u32(data, local_len)?
            } else {
                0
            };
            Ok(CellKey::Record(IndexKey {
                local,
                overflow,
                payload_len,
            }))
        }
    }
}

/// Compares two cell keys, reassembling index payloads from overflow.
fn compare_keys(
    pager: &mut Pager,
    usable: u32,
    key_info: &KeyInfo,
    left: CellKey<'_>,
    right: CellKey<'_>,
) -> Result<Ordering> {
    match (left, right) {
        (CellKey::Rowid(left), CellKey::Rowid(right)) => Ok(left.cmp(&right)),
        (CellKey::Record(left), CellKey::Record(right)) => {
            let left =
                assemble_overflow(pager, usable, left.local, left.overflow, left.payload_len)?;
            let right = assemble_overflow(
                pager,
                usable,
                right.local,
                right.overflow,
                right.payload_len,
            )?;
            // Index keys are always compared as complete records; there is
            // no raw-byte fallback for malformed or truncated payloads.
            let encoding = pager.header().text_encoding;
            let left = record::parse_with(&left, encoding)?;
            let right = record::parse_with(&right, encoding)?;
            Ok(key_info.compare_values(&left, &right))
        }
        _ => Err(Error::InvalidDatabase(
            "cannot compare a rowid with a record",
        )),
    }
}

/// Position of the first cell whose key is not less than `key`.
fn lower_bound(
    pager: &mut Pager,
    usable: u32,
    kind: TreeKind,
    key_info: &KeyInfo,
    cells: &[Vec<u8>],
    key: CellKey<'_>,
    interior: bool,
) -> Result<usize> {
    let mut low = 0;
    let mut high = cells.len();
    while low < high {
        let mid = low.midpoint(high);
        if compare_keys(
            pager,
            usable,
            key_info,
            cell_key(kind, &cells[mid], interior, usable)?,
            key,
        )? == Ordering::Less
        {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    Ok(low)
}

fn interior_child(cell: &[u8]) -> Result<u32> {
    let bytes = cell
        .get(0..4)
        .ok_or(Error::InvalidDatabase("truncated interior cell"))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Space a cell occupies on a page.
///
/// SQLite never lets a cell be shorter than four bytes, so a tiny cell (for
/// example a one-byte payload with a one-byte rowid) is padded. The reader
/// still only parses the real bytes, but the padding keeps cell boundaries
/// from overlapping once SQLite applies its four-byte minimum.
#[inline]
fn cell_space_len(len: usize) -> usize {
    len.max(4)
}

fn cell_space(cell: &[u8]) -> usize {
    cell_space_len(cell.len())
}

/// Length of a table leaf cell in bytes.
#[inline]
fn table_leaf_cell_len(cell: &[u8], usable: u32) -> Result<usize> {
    let (payload_len, payload_len_len) = read_varint_fast(cell)?;
    let (_rowid, rowid_len) = read_varint_fast(
        cell.get(payload_len_len..)
            .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
    )?;
    let payload_len =
        usize::try_from(payload_len).map_err(|_| Error::InvalidDatabase("payload too large"))?;
    let local = local_payload_size(usable, payload_len);
    let overflow = usize::from(local < payload_len) * 4;
    Ok(payload_len_len + rowid_len + local + overflow)
}

/// Length of a cell in bytes.
fn cell_len(kind: TreeKind, cell: &[u8], interior: bool, usable: u32) -> Result<usize> {
    match (kind, interior) {
        (TreeKind::Table, false) => table_leaf_cell_len(cell, usable),
        (TreeKind::Table, true) => {
            let (_key, key_len) = read_varint_fast(
                cell.get(4..)
                    .ok_or(Error::InvalidDatabase("truncated interior cell"))?,
            )?;
            Ok(4 + key_len)
        }
        (TreeKind::Index, _) => {
            let offset = if interior { 4 } else { 0 };
            let (payload_len, payload_len_len) = read_varint_fast(
                cell.get(offset..)
                    .ok_or(Error::InvalidDatabase("truncated index cell"))?,
            )?;
            let payload_len = usize::try_from(payload_len)
                .map_err(|_| Error::InvalidDatabase("payload too large"))?;
            let local = index_local_payload_size(usable, payload_len);
            let overflow = usize::from(local < payload_len) * 4;
            Ok(offset + payload_len_len + local + overflow)
        }
    }
}

/// Picks the split index that balances the two halves by bytes.
///
/// Keeping both halves reasonably full leaves room for future inserts;
/// greedy packing looks smaller at first but produces many nearly-empty
/// sibling pages under random insertion orders.
///
/// For interior pages the cell at `index - 1` is promoted to the parent,
/// so it counts toward neither half.
fn split_point<T: AsRef<[u8]>>(cells: &[T], kind: u8, header_offset: usize) -> usize {
    let header = if matches!(kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
        12
    } else {
        8
    };
    let total: usize = cells.iter().map(|cell| cell_space(cell.as_ref())).sum();
    let mut best = 1;
    let mut best_cost = usize::MAX;
    let mut prefix = 0;
    for index in 1..cells.len() {
        let prev = cell_space(cells[index - 1].as_ref());
        prefix += prev;
        let (left_count, left_bytes, right_count, right_bytes) =
            if matches!(kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
                (
                    index - 1,
                    prefix - prev,
                    cells.len() - index,
                    total - prefix,
                )
            } else {
                (index, prefix, cells.len() - index, total - prefix)
            };
        let left = header_offset + header + left_count * 2 + left_bytes;
        let right = header_offset + header + right_count * 2 + right_bytes;
        let cost = left.max(right);
        if cost < best_cost {
            best_cost = cost;
            best = index;
        }
    }
    best
}

/// Where a leaf was found: the leaf page plus the child index taken at each
/// interior level, from the root down.
struct LeafPath {
    leaf: u32,
    interior: Vec<(u32, usize)>,
}

/// A page that was split, waiting for separators in its parent.
///
/// A split may produce more than two pages when a few large cells leave no
/// room for a balanced two-way split. Each entry is a new page to the right of
/// the previous one, paired with the interior separator that must precede it.
struct Split {
    rights: Vec<(u32, Vec<u8>)>,
}

/// Outcome of an in-place rowid update attempt on a leaf page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeafRowidUpdateOutcome {
    Updated,
    NotFound,
    FoundNotInPlace,
}

/// Outcome of a hinted rowid delete attempt on a leaf page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeafRowidDeleteOutcome {
    Deleted,
    NotFound,
    NeedsStructuralFallback,
}

fn write_overflow_pages(pager: &mut Pager, rest: &[u8]) -> Result<u32> {
    let (page_size, per_page) = {
        let h = pager.header();
        (h.page_size as usize, h.usable_size() as usize - 4)
    };
    let chunks = rest.chunks(per_page).collect::<Vec<_>>();

    let mut overflow_pages = Vec::with_capacity(chunks.len());
    for _ in &chunks {
        overflow_pages.push(pager.allocate_page()?);
    }

    for (index, chunk) in chunks.iter().enumerate() {
        let next = overflow_pages.get(index + 1).copied().unwrap_or(0);
        let mut page = vec![0u8; page_size];
        page[0..4].copy_from_slice(&next.to_be_bytes());
        page[4..4 + chunk.len()].copy_from_slice(chunk);
        pager.write_page_swap(overflow_pages[index], &mut page)?;
    }

    overflow_pages
        .first()
        .copied()
        .ok_or(Error::InvalidDatabase("empty overflow chain"))
}

#[inline]
fn encode_varint_to_array(value: u64, buf: &mut [u8; 9]) -> usize {
    if value <= 0x7f {
        buf[0] = value as u8;
        return 1;
    }
    if value <= 0x3fff {
        buf[0] = ((value >> 7) as u8) | 0x80;
        buf[1] = (value as u8) & 0x7f;
        return 2;
    }
    if value <= 0x1f_ffff {
        buf[0] = ((value >> 14) as u8) | 0x80;
        buf[1] = (((value >> 7) & 0x7f) as u8) | 0x80;
        buf[2] = (value as u8) & 0x7f;
        return 3;
    }
    if value > 0x00ff_ffff_ffff_ffff {
        let low = (value & 0xff) as u8;
        let v = value >> 8;
        for shift in (0..8).rev() {
            buf[7 - shift] = (((v >> (shift * 7)) & 0x7f) as u8) | 0x80;
        }
        buf[8] = low;
        return 9;
    }
    let bits = 64 - value.leading_zeros() as usize;
    let len = bits.div_ceil(7);
    for index in (0..len).rev() {
        let mut byte = ((value >> (index * 7)) & 0x7f) as u8;
        if index != 0 {
            byte |= 0x80;
        }
        buf[len - 1 - index] = byte;
    }
    len
}

#[inline]
fn build_table_leaf_cell_into_no_overflow(rowid: i64, payload: &[u8], local: usize, out: &mut Vec<u8>) {
    out.clear();
    let needed = local + 18;
    if out.capacity() < needed {
        out.reserve(needed - out.capacity());
    }
    let mut hdr = [0u8; 18];
    let (h1, h2) = hdr.split_at_mut(9);
    let h1: &mut [u8; 9] = h1.try_into().expect("split varint buffer");
    let n1 = encode_varint_to_array(payload.len() as u64, h1);
    let h2: &mut [u8; 9] = (&mut h2[..9]).try_into().expect("split varint buffer");
    let n2 = encode_varint_to_array(rowid.cast_unsigned(), h2);
    if n1 != 9 {
        hdr.copy_within(9..9 + n2, n1);
    }
    let hdr_len = n1 + n2;
    out.extend_from_slice(&hdr[..hdr_len]);
    out.extend_from_slice(&payload[..local]);
}

fn build_table_leaf_cell_into(
    pager: &mut Pager,
    rowid: i64,
    payload: &[u8],
    usable: u32,
    out: &mut Vec<u8>,
) -> Result<()> {
    let local = local_payload_size(usable, payload.len());
    if local == payload.len() {
        build_table_leaf_cell_into_no_overflow(rowid, payload, local, out);
        return Ok(());
    }
    out.clear();
    let needed = local + 22;
    if out.capacity() < needed {
        out.reserve(needed - out.capacity());
    }
    let mut hdr = [0u8; 18];
    let (h1, h2) = hdr.split_at_mut(9);
    let h1: &mut [u8; 9] = h1.try_into().expect("split varint buffer");
    let n1 = encode_varint_to_array(payload.len() as u64, h1);
    let h2: &mut [u8; 9] = (&mut h2[..9]).try_into().expect("split varint buffer");
    let n2 = encode_varint_to_array(rowid.cast_unsigned(), h2);
    if n1 != 9 {
        hdr.copy_within(9..9 + n2, n1);
    }
    let hdr_len = n1 + n2;
    out.extend_from_slice(&hdr[..hdr_len]);
    out.extend_from_slice(&payload[..local]);
    let first_overflow = write_overflow_pages(pager, &payload[local..])?;
    out.extend_from_slice(&first_overflow.to_be_bytes());
    Ok(())
}

/// Patches a table leaf page buffer to append `new_cell` for `new_rowid`.
///
/// On success, `page` is updated in place but is NOT written to the pager.
/// The caller is responsible for persisting the page via the pager when
/// appropriate. This allows batching multiple sequential appends into the
/// same leaf buffer before a single pager write.
///
/// Returns `Ok(Some(state))` when the append was applied, or `Ok(None)` when the
/// caller must use the normal structural insert path.
fn patch_append_table_leaf_page(
    _leaf: u32,
    page: &mut [u8],
    header: &PageHeader,
    new_rowid: i64,
    new_cell: &[u8],
    usable: u32,
) -> Result<Option<AppendLeafState>> {
    if header.kind != PAGE_LEAF_TABLE {
        return Ok(None);
    }
    // Fragmented pages need full rebuild; don't guess.
    if header.first_freeblock != 0 {
        return Ok(None);
    }

    // Verify append-at-end: new rowid must be greater than the last rowid.
    if header.n_cells > 0 {
        let last_ptr = header.cell_pointer(page, header.n_cells - 1)?;
        let last_cell = page
            .get(last_ptr..)
            .ok_or(Error::InvalidDatabase("cell out of range"))?;
        let (_payload_len, payload_len_len) = varint::read(last_cell)?;
        let (last_rowid, _) = varint::read(
            last_cell
                .get(payload_len_len..)
                .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
        )?;
        if new_rowid <= last_rowid.cast_signed() {
            // Not append (or duplicate) - use normal path for correct behavior.
            return Ok(None);
        }
    }

    let mut state = AppendLeafState {
        n_cells: header.n_cells,
        content_start: header.content_start,
        header_offset: header.header_offset,
    };
    if patch_append_table_leaf_page_trusted_with_state(page, &mut state, new_cell, usable)? {
        Ok(Some(state))
    } else {
        Ok(None)
    }
}

#[inline]
fn append_table_leaf_row_trusted_with_state_no_overflow(
    page: &mut [u8],
    state: &mut AppendLeafState,
    rowid: i64,
    payload: &[u8],
    local: usize,
    usable: u32,
) -> Result<bool> {
    let mut hdr = [0u8; 18];
    let (h1, h2) = hdr.split_at_mut(9);
    let h1: &mut [u8; 9] = h1.try_into().expect("split varint buffer");
    let n1 = encode_varint_to_array(payload.len() as u64, h1);
    let h2: &mut [u8; 9] = (&mut h2[..9]).try_into().expect("split varint buffer");
    let n2 = encode_varint_to_array(rowid.cast_unsigned(), h2);
    if n1 != 9 {
        hdr.copy_within(9..9 + n2, n1);
    }
    let hdr_len = n1 + n2;
    let cell_len = hdr_len + local;
    let new_space = cell_space_len(cell_len);

    let n_cells = state.n_cells;
    let header_offset = state.header_offset;
    let content_start = state.content_start;
    let pointer_offset = header_offset + 8 + n_cells * 2;
    let new_ptr_array_end = pointer_offset + 2;
    if new_ptr_array_end > content_start || content_start > usable as usize || content_start < new_space {
        return Ok(false);
    }
    let new_content_start = content_start - new_space;
    if new_content_start < new_ptr_array_end {
        return Ok(false);
    }

    let new_n_cells = u16::try_from(n_cells + 1)
        .map_err(|_| Error::InvalidDatabase("cell count overflow"))?;
    let encoded_start = u16::try_from(new_content_start)
        .map_err(|_| Error::InvalidDatabase("content start overflow"))?;

    page[header_offset + 3..header_offset + 5].copy_from_slice(&new_n_cells.to_be_bytes());
    page[header_offset + 5..header_offset + 7].copy_from_slice(&encoded_start.to_be_bytes());
    page[new_content_start..new_content_start + hdr_len].copy_from_slice(&hdr[..hdr_len]);
    page[new_content_start + hdr_len..new_content_start + cell_len]
        .copy_from_slice(&payload[..local]);
    if new_space > cell_len {
        page[new_content_start + cell_len..new_content_start + new_space].fill(0);
    }
    page[pointer_offset..pointer_offset + 2].copy_from_slice(&encoded_start.to_be_bytes());

    state.n_cells = n_cells + 1;
    state.content_start = new_content_start;
    Ok(true)
}

#[inline]
fn patch_append_table_leaf_page_trusted_with_state(
    page: &mut [u8],
    state: &mut AppendLeafState,
    new_cell: &[u8],
    usable: u32,
) -> Result<bool> {
    let usable_usize = usable as usize;
    let n_cells = state.n_cells;
    let header_offset = state.header_offset;
    let content_start = state.content_start;

    let cell_len = new_cell.len();
    let new_space = cell_space_len(cell_len);
    let pointer_offset = header_offset + 8 + n_cells * 2;
    let new_ptr_array_end = pointer_offset + 2;
    if new_ptr_array_end > content_start || content_start > usable_usize || content_start < new_space {
        return Ok(false);
    }
    let new_content_start = content_start - new_space;
    if new_content_start < new_ptr_array_end {
        return Ok(false);
    }

    let new_n_cells = u16::try_from(n_cells + 1)
        .map_err(|_| Error::InvalidDatabase("cell count overflow"))?;
    let encoded_start = u16::try_from(new_content_start)
        .map_err(|_| Error::InvalidDatabase("content start overflow"))?;

    page[header_offset + 3..header_offset + 5].copy_from_slice(&new_n_cells.to_be_bytes());
    page[header_offset + 5..header_offset + 7].copy_from_slice(&encoded_start.to_be_bytes());
    page[new_content_start..new_content_start + cell_len].copy_from_slice(new_cell);
    if new_space > cell_len {
        page[new_content_start + cell_len..new_content_start + new_space].fill(0);
    }
    page[pointer_offset..pointer_offset + 2].copy_from_slice(&encoded_start.to_be_bytes());

    state.n_cells = n_cells + 1;
    state.content_start = new_content_start;
    Ok(true)
}

fn try_append_table_leaf_page(
    pager: &mut Pager,
    leaf: u32,
    page: &mut [u8],
    header: &PageHeader,
    new_rowid: i64,
    new_cell: &[u8],
    usable: u32,
) -> Result<Option<AppendLeafState>> {
    let Some(state) =
        patch_append_table_leaf_page(leaf, page, header, new_rowid, new_cell, usable)?
    else {
        return Ok(None);
    };
    // Keep page contents intact for callers that reuse the buffer.
    pager.write_page(leaf, page)?;
    Ok(Some(state))
}

/// How the cells of a full page are distributed over the pages of a split.
struct SplitPlan {
    /// Cell range of each page, in order.
    groups: Vec<(usize, usize)>,
    /// Index of the cell promoted into the parent between consecutive groups.
    promoted: Vec<usize>,
}

/// Reads and writes rows in a table or index b-tree.
pub struct BtreeWriter<'p> {
    pager: &'p mut Pager,
    root: u32,
    kind: TreeKind,
    /// Per-field comparison rules for index keys.
    key_info: KeyInfo,
}

#[allow(dead_code)]
impl<'p> BtreeWriter<'p> {
    /// Creates a writer for a table b-tree.
    pub fn table(pager: &'p mut Pager, root: u32) -> Self {
        Self {
            pager,
            root,
            kind: TreeKind::Table,
            key_info: KeyInfo::empty(),
        }
    }

    /// Creates a writer for an index b-tree with plain BINARY ordering.
    ///
    /// Prefer [`Self::index_with_key_info`] when the index has collations or
    /// descending columns.
    pub fn index(pager: &'p mut Pager, root: u32) -> Self {
        let encoding = pager.header().text_encoding;
        Self::index_with_key_info(pager, root, KeyInfo::empty().with_encoding(encoding))
    }

    /// Creates a writer for an index b-tree with the index's key rules.
    pub fn index_with_key_info(pager: &'p mut Pager, root: u32, key_info: KeyInfo) -> Self {
        Self {
            pager,
            root,
            kind: TreeKind::Index,
            key_info,
        }
    }

    /// Inserts a table row. Fails on a duplicate rowid.
    pub fn insert_row(&mut self, rowid: i64, payload: &[u8]) -> Result<()> {
        if self.kind != TreeKind::Table {
            return Err(Error::Unsupported("rowid insert into an index b-tree"));
        }
        let cell = self.build_leaf_cell(Some(rowid), payload)?;
        self.insert_cell(cell)
    }

    /// Inserts an index entry.
    pub fn insert_entry(&mut self, payload: &[u8]) -> Result<()> {
        if self.kind != TreeKind::Index {
            return Err(Error::Unsupported("index entry insert into a table b-tree"));
        }
        let cell = self.build_leaf_cell(None, payload)?;
        self.insert_cell(cell)
    }

    /// Appends an index entry that is already greater than every entry in
    /// the tree.
    ///
    /// This avoids comparing keys, so it works for indexes with descending
    /// columns or non-BINARY collations while copying entries in their
    /// existing order.
    pub fn append_entry(&mut self, payload: &[u8]) -> Result<()> {
        if self.kind != TreeKind::Index {
            return Err(Error::Unsupported("index entry insert into a table b-tree"));
        }
        let cell = self.build_leaf_cell(None, payload)?;
        self.append_cell(&cell)
    }

    /// Deletes the row with `rowid`, returning whether it existed.
    pub fn delete_row(&mut self, rowid: i64) -> Result<bool> {
        if self.kind != TreeKind::Table {
            return Err(Error::Unsupported("rowid delete from an index b-tree"));
        }
        self.delete_key(CellKey::Rowid(rowid))
    }

    /// Updates an existing table row in place when the encoded leaf cell keeps
    /// the same byte length.
    ///
    /// Returns `Ok(true)` when the row was found and overwritten on its leaf
    /// page. Returns `Ok(false)` when the caller should fall back to the normal
    /// delete+insert path (for example: row missing, non-table btree, overflow
    /// payload, or a size-changing replacement that would need page
    /// rebalancing/defragmentation). Returns `Err(...)` only for corruption or
    /// pager I/O errors.
    pub fn update_row_in_place(&mut self, rowid: i64, payload: &[u8]) -> Result<bool> {
        if self.kind != TreeKind::Table {
            return Err(Error::Unsupported("rowid update in a non-table b-tree"));
        }
        let usable = self.pager.header().usable_size();
        let (path, mut page) = self.find_leaf_for(CellKey::Rowid(rowid))?;
        let header = PageHeader::parse(&page, path.leaf)?;
        if header.kind != PAGE_LEAF_TABLE {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }
        Ok(matches!(
            self.try_update_table_leaf_row_in_place(
                path.leaf, &mut page, &header, rowid, payload, usable,
            )?,
            LeafRowidUpdateOutcome::Updated
        ))
    }

    /// Applies one row in evaluation order, batching writes to the same leaf.
    ///
    /// Only wholly local, same-length replacements are buffered. A leaf miss
    /// flushes before descent; a structural fallback flushes and invalidates
    /// the batch before returning false.
    pub(crate) fn update_row_in_leaf_batch(
        &mut self,
        rowid: i64,
        payload: &[u8],
        batch: &mut UpdateLeafBatch,
    ) -> Result<bool> {
        if self.kind != TreeKind::Table {
            return Err(Error::Unsupported("rowid update in a non-table b-tree"));
        }
        let usable = self.pager.header().usable_size();
        if let Some((leaf, header)) = batch.leaf {
            match Self::try_update_table_leaf_row_in_place_buf(
                leaf,
                &mut batch.page,
                &header,
                rowid,
                payload,
                usable,
            ) {
                Ok(LeafRowidUpdateOutcome::Updated) => {
                    batch.dirty = true;
                    return Ok(true);
                }
                Ok(LeafRowidUpdateOutcome::FoundNotInPlace) => {
                    batch.flush(self.pager)?;
                    return Ok(false);
                }
                Ok(LeafRowidUpdateOutcome::NotFound) | Err(_) => batch.flush(self.pager)?,
            }
        }
        let (path, page) = self.find_leaf_for(CellKey::Rowid(rowid))?;
        let header = PageHeader::parse(&page, path.leaf)?;
        if header.kind != PAGE_LEAF_TABLE {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }
        batch.page = page;
        match Self::try_update_table_leaf_row_in_place_buf(
            path.leaf,
            &mut batch.page,
            &header,
            rowid,
            payload,
            usable,
        )? {
            LeafRowidUpdateOutcome::Updated => {
                batch.leaf = Some((path.leaf, header));
                batch.dirty = true;
                Ok(true)
            }
            LeafRowidUpdateOutcome::NotFound | LeafRowidUpdateOutcome::FoundNotInPlace => Ok(false),
        }
    }

    /// Hinted in-place update for an existing table row (rowid unchanged).
    ///
    /// Tries the hinted leaf first when present. On any ambiguity/corruption
    /// risk in the hinted path, falls back to normal root-to-leaf descent.
    /// Updates `*hint` to the resolved leaf page on success or fallback
    /// resolution.
    pub fn update_row_in_place_with_hint(
        &mut self,
        rowid: i64,
        payload: &[u8],
        hint: &mut Option<u32>,
    ) -> Result<bool> {
        if self.kind != TreeKind::Table {
            return Err(Error::Unsupported("rowid update in a non-table b-tree"));
        }
        let usable = self.pager.header().usable_size();

        if let Some(leaf_pgno) = *hint
            && let Ok(mut page) = self.pager.read_page(leaf_pgno)
            && let Ok(header) = PageHeader::parse(&page, leaf_pgno)
            && header.kind == PAGE_LEAF_TABLE
        {
            match self.try_update_table_leaf_row_in_place(
                leaf_pgno,
                &mut page,
                &header,
                rowid,
                payload,
                usable,
            ) {
                Ok(LeafRowidUpdateOutcome::Updated) => {
                    *hint = Some(leaf_pgno);
                    return Ok(true);
                }
                Ok(LeafRowidUpdateOutcome::FoundNotInPlace) => {
                    *hint = Some(leaf_pgno);
                    return Ok(false);
                }
                Ok(LeafRowidUpdateOutcome::NotFound) | Err(_) => {
                    // Hint miss or ambiguous/corrupt hinted page: fall back.
                }
            }
            // Stale/invalid hint: fall back to normal descent.
        }

        let (path, mut page) = self.find_leaf_for(CellKey::Rowid(rowid))?;
        let header = PageHeader::parse(&page, path.leaf)?;
        if header.kind != PAGE_LEAF_TABLE {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }
        match self.try_update_table_leaf_row_in_place(
            path.leaf,
            &mut page,
            &header,
            rowid,
            payload,
            usable,
        )? {
            LeafRowidUpdateOutcome::Updated => {
                *hint = Some(path.leaf);
                Ok(true)
            }
            LeafRowidUpdateOutcome::NotFound | LeafRowidUpdateOutcome::FoundNotInPlace => {
                *hint = Some(path.leaf);
                Ok(false)
            }
        }
    }

    #[allow(clippy::ptr_arg)]
    fn try_update_table_leaf_row_in_place(
        &mut self,
        leaf: u32,
        page: &mut Vec<u8>,
        header: &PageHeader,
        rowid: i64,
        payload: &[u8],
        usable: u32,
    ) -> Result<LeafRowidUpdateOutcome> {
        let outcome =
            Self::try_update_table_leaf_row_in_place_buf(leaf, page, header, rowid, payload, usable)?;
        if matches!(outcome, LeafRowidUpdateOutcome::Updated) {
            self.pager.write_page_swap(leaf, page)?;
        }
        Ok(outcome)
    }

    /// Like [`Self::update_row_in_place_with_hint`], but reuses a caller-provided
    /// page buffer and can defer the pager write while sequential updates hit the
    /// same hinted leaf.
    ///
    /// When `*hint_page_valid` is true, `page_buf` must contain the current
    /// content of `*hint`. On a successful in-place update the buffer is mutated,
    /// `*deferred_dirty` is set, and no pager write is issued. Call
    /// [`Self::flush_deferred_append_hint_page`] before commit or before any
    /// operation that reads this page through the pager outside this protocol.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines, clippy::collapsible_if)]
    pub fn update_row_in_place_with_hint_buf(
        &mut self,
        rowid: i64,
        payload: &[u8],
        hint: &mut Option<u32>,
        hint_page_valid: &mut bool,
        deferred_dirty: &mut bool,
        page_buf: &mut Vec<u8>,
    ) -> Result<bool> {
        if self.kind != TreeKind::Table {
            return Err(Error::Unsupported("rowid update in a non-table b-tree"));
        }
        let usable = self.pager.header().usable_size();
        let page_size = self.pager.header().page_size as usize;

        if let Some(leaf_pgno) = *hint {
            // Fast path: mutate the already-dirty uniquely-owned cached page
            // directly (no page_buf copy, no deferred flush copy).
            if !*deferred_dirty && self.pager.page_is_dirty_unique(leaf_pgno) {
                match Self::try_update_table_leaf_row_in_place_direct(
                    self.pager,
                    leaf_pgno,
                    rowid,
                    payload,
                    usable,
                ) {
                    Ok(LeafRowidUpdateOutcome::Updated) => {
                        *hint = Some(leaf_pgno);
                        *hint_page_valid = false;
                        *deferred_dirty = false;
                        return Ok(true);
                    }
                    Ok(LeafRowidUpdateOutcome::FoundNotInPlace) => {
                        *hint = Some(leaf_pgno);
                        *hint_page_valid = false;
                        *deferred_dirty = false;
                        return Ok(false);
                    }
                    Ok(LeafRowidUpdateOutcome::NotFound) | Err(_) => {
                        // Fall back to normal descent/buffered path.
                        *hint_page_valid = false;
                        *deferred_dirty = false;
                    }
                }
            }

            if *hint_page_valid && page_buf.len() == page_size {
                if let Ok(header) = PageHeader::parse(page_buf, leaf_pgno)
                    && header.kind == PAGE_LEAF_TABLE
                {
                    match Self::try_update_table_leaf_row_in_place_buf(
                        leaf_pgno,
                        page_buf,
                        &header,
                        rowid,
                        payload,
                        usable,
                    ) {
                        Ok(LeafRowidUpdateOutcome::Updated) => {
                            *hint = Some(leaf_pgno);
                            *deferred_dirty = true;
                            return Ok(true);
                        }
                        Ok(LeafRowidUpdateOutcome::FoundNotInPlace) => {
                            // Preserve any deferred updates already in buffer before
                            // caller falls back to structural delete/insert paths.
                            Self::flush_deferred_append_hint_page_buf(
                                self.pager,
                                hint,
                                hint_page_valid,
                                deferred_dirty,
                                page_buf,
                            )?;
                            *hint = Some(leaf_pgno);
                            return Ok(false);
                        }
                        Ok(LeafRowidUpdateOutcome::NotFound) | Err(_) => {
                            // Hint miss/corruption: fall back below.
                        }
                    }
                }
                // Buffer was valid but unusable for this operation; keep pager in sync.
                Self::flush_deferred_append_hint_page_buf(
                    self.pager,
                    hint,
                    hint_page_valid,
                    deferred_dirty,
                    page_buf,
                )?;
                *hint_page_valid = false;
            } else {
                Self::flush_deferred_append_hint_page_buf(
                    self.pager,
                    hint,
                    hint_page_valid,
                    deferred_dirty,
                    page_buf,
                )?;
                *hint_page_valid = false;
            }

            if self.pager.read_page_into(leaf_pgno, page_buf).is_ok() {
                if let Ok(header) = PageHeader::parse(page_buf, leaf_pgno)
                    && header.kind == PAGE_LEAF_TABLE
                {
                    match Self::try_update_table_leaf_row_in_place_buf(
                        leaf_pgno,
                        page_buf,
                        &header,
                        rowid,
                        payload,
                        usable,
                    ) {
                        Ok(LeafRowidUpdateOutcome::Updated) => {
                            *hint = Some(leaf_pgno);
                            *hint_page_valid = true;
                            *deferred_dirty = true;
                            return Ok(true);
                        }
                        Ok(LeafRowidUpdateOutcome::FoundNotInPlace) => {
                            *hint = Some(leaf_pgno);
                            *hint_page_valid = true;
                            *deferred_dirty = false;
                            return Ok(false);
                        }
                        Ok(LeafRowidUpdateOutcome::NotFound) | Err(_) => {
                            // Fall back to descent.
                        }
                    }
                }
            }
            *hint_page_valid = false;
            *deferred_dirty = false;
        }

        // Normal descent fallback. Ensure any deferred hinted page is flushed first.
        Self::flush_deferred_append_hint_page_buf(
            self.pager,
            hint,
            hint_page_valid,
            deferred_dirty,
            page_buf,
        )?;
        *hint_page_valid = false;
        *deferred_dirty = false;

        let (path, mut page) = self.find_leaf_for(CellKey::Rowid(rowid))?;
        let header = PageHeader::parse(&page, path.leaf)?;
        if header.kind != PAGE_LEAF_TABLE {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }
        match Self::try_update_table_leaf_row_in_place_buf(
            path.leaf,
            &mut page,
            &header,
            rowid,
            payload,
            usable,
        )? {
            LeafRowidUpdateOutcome::Updated => {
                // Persist the mutated page and keep the local buffer valid so
                // subsequent sequential updates on the same leaf can defer writes.
                self.pager.write_page(path.leaf, &page)?;
                *hint = Some(path.leaf);
                *page_buf = page;
                *hint_page_valid = true;
                *deferred_dirty = false;
                Ok(true)
            }
            LeafRowidUpdateOutcome::NotFound | LeafRowidUpdateOutcome::FoundNotInPlace => {
                *hint = Some(path.leaf);
                // Reuse this page as a valid cached buffer for subsequent hinted calls.
                *page_buf = page;
                *hint_page_valid = true;
                *deferred_dirty = false;
                Ok(false)
            }
        }
    }

    /// Mutates an already-dirty unique cached leaf page in place for a rowid update.
    ///
    /// This avoids the local page buffer copy/flush path when the pager already
    /// owns a dirty, uniquely-owned full page buffer.
    fn try_update_table_leaf_row_in_place_direct(
        pager: &mut Pager,
        leaf: u32,
        rowid: i64,
        payload: &[u8],
        usable: u32,
    ) -> Result<LeafRowidUpdateOutcome> {
        pager.with_dirty_page_mut(leaf, |page| {
            let header = PageHeader::parse(page, leaf)?;
            if header.kind != PAGE_LEAF_TABLE {
                return Ok(LeafRowidUpdateOutcome::NotFound);
            }
            Self::try_update_table_leaf_row_in_place_buf(leaf, page, &header, rowid, payload, usable)
        })
    }

    /// Mutates a table leaf page buffer in place for a rowid update.
    ///
    /// Does not write to pager. Caller is responsible for persisting the buffer.
    fn try_update_table_leaf_row_in_place_buf(
        leaf: u32,
        page: &mut [u8],
        header: &PageHeader,
        rowid: i64,
        payload: &[u8],
        usable: u32,
    ) -> Result<LeafRowidUpdateOutcome> {
        // Cell pointers are ordered by signed rowid, not by their physical
        // offsets. Avoid rescanning the leaf for every row in a bulk update.
        let mut low = 0;
        let mut high = header.n_cells;
        let mut found = None;
        while low < high {
            let index = low + (high - low) / 2;
            let pointer = header.cell_pointer(page, index)?;
            let cell = page
                .get(pointer..)
                .ok_or(Error::InvalidDatabase("cell out of range"))?;
            let (payload_len, payload_len_len) = read_varint_fast(cell)?;
            let (cell_rowid, rowid_len) = read_varint_fast(
                cell.get(payload_len_len..)
                    .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
            )?;
            match cell_rowid.cast_signed().cmp(&rowid) {
                Ordering::Less => low = index + 1,
                Ordering::Equal => {
                    let old_payload_len = usize::try_from(payload_len)
                        .map_err(|_| Error::InvalidDatabase("payload too large"))?;
                    let old_local = local_payload_size(usable, old_payload_len);
                    let new_local = local_payload_size(usable, payload.len());
                    if old_local < old_payload_len || new_local < payload.len() {
                        return Ok(LeafRowidUpdateOutcome::FoundNotInPlace);
                    }
                    found = Some((pointer, payload_len_len + rowid_len + old_local));
                    break;
                }
                Ordering::Greater => high = index,
            }
        }

        let Some((pointer, old_len)) = found else {
            return Ok(LeafRowidUpdateOutcome::NotFound);
        };

        let new_len = varint::encoded_len(payload.len() as u64)
            + varint::encoded_len(rowid.cast_unsigned())
            + payload.len();
        if new_len != old_len {
            return Ok(LeafRowidUpdateOutcome::FoundNotInPlace);
        }

        let mut hdr = [0u8; 18];
        let (h1, h2) = hdr.split_at_mut(9);
        let h1: &mut [u8; 9] = h1.try_into().expect("split varint buffer");
        let n1 = encode_varint_to_array(payload.len() as u64, h1);
        let h2: &mut [u8; 9] = (&mut h2[..9]).try_into().expect("split varint buffer");
        let n2 = encode_varint_to_array(rowid.cast_unsigned(), h2);
        if n1 != 9 {
            hdr.copy_within(9..9 + n2, n1);
        }
        let hdr_len = n1 + n2;

        let end = pointer
            .checked_add(old_len)
            .ok_or(Error::InvalidDatabase("cell too large"))?;
        let slot = page
            .get_mut(pointer..end)
            .ok_or(Error::InvalidDatabase("cell out of range"))?;
        slot[..hdr_len].copy_from_slice(&hdr[..hdr_len]);
        slot[hdr_len..hdr_len + payload.len()].copy_from_slice(payload);
        debug_assert_eq!(hdr_len + payload.len(), new_len);

        let parsed = PageHeader::parse(page, leaf)?;
        if parsed.kind != PAGE_LEAF_TABLE || parsed.n_cells != header.n_cells {
            return Err(Error::InvalidDatabase(
                "internal b-tree page corruption after in-place update",
            ));
        }

        Ok(LeafRowidUpdateOutcome::Updated)
    }

    /// Delete a nonempty prefix of sorted, existing table rowids from one leaf.
    ///
    /// Stops before a deletion requiring rebalancing. If the first deletion
    /// requires it, the ordinary structural delete handles that row instead.
    pub(crate) fn delete_rowid_batch(&mut self, rowids: &[i64]) -> Result<usize> {
        let mut hint = None;
        let mut hint_page_valid = false;
        let mut deferred_dirty = false;
        let mut page_buf = Vec::new();
        let res = self.delete_rowid_batch_with_hint_buf(
            rowids,
            &mut hint,
            &mut hint_page_valid,
            &mut deferred_dirty,
            &mut page_buf,
        );
        let _ = Self::flush_deferred_append_hint_page_buf(
            self.pager,
            &hint,
            &mut hint_page_valid,
            &mut deferred_dirty,
            &mut page_buf,
        );
        res
    }

    /// Like [`Self::delete_rowid_batch`], but keeps leaf hint/buffer state
    /// across batches for contiguous ranges.
    ///
    /// On a successful non-structural batch delete the target leaf page is left
    /// rebuilt in `page_buf` with `deferred_dirty` set, avoiding an immediate
    /// pager write and allowing the next batch on the same leaf to continue
    /// without root descent or a pager read. Call
    /// [`Self::flush_deferred_append_hint_page_buf`] before commit or before
    /// any operation that reads this page through the pager outside this
    /// protocol.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(crate) fn delete_rowid_batch_with_hint_buf(
        &mut self,
        rowids: &[i64],
        hint: &mut Option<u32>,
        hint_page_valid: &mut bool,
        deferred_dirty: &mut bool,
        page_buf: &mut Vec<u8>,
    ) -> Result<usize> {
        if self.kind != TreeKind::Table || rowids.is_empty() {
            return Err(Error::InvalidDatabase("invalid table delete batch"));
        }
        let usable = self.pager.header().usable_size();
        let page_size = self.pager.header().page_size as usize;

        if let Some(leaf_pgno) = *hint {
            if *hint_page_valid && page_buf.len() == page_size {
                if let Ok(header) = PageHeader::parse(page_buf, leaf_pgno)
                    && header.kind == PAGE_LEAF_TABLE
                {
                    match self.try_delete_rowid_batch_on_leaf_page(
                        leaf_pgno,
                        page_buf,
                        &header,
                        rowids,
                        usable,
                    ) {
                        Ok(Some(count)) if count > 0 => {
                            *hint = Some(leaf_pgno);
                            *hint_page_valid = true;
                            *deferred_dirty = true;
                            return Ok(count);
                        }
                        Ok(Some(0)) => {
                            // First rowid is here but needs structural fallback.
                            Self::flush_deferred_append_hint_page_buf(
                                self.pager,
                                hint,
                                hint_page_valid,
                                deferred_dirty,
                                page_buf,
                            )?;
                            *hint = Some(leaf_pgno);
                            *hint_page_valid = false;
                            *deferred_dirty = false;
                            let deleted = self.delete_key(CellKey::Rowid(rowids[0]))?;
                            if !deleted {
                                return Err(Error::InvalidDatabase("missing rowid in delete batch"));
                            }
                            *hint = None;
                            return Ok(1);
                        }
                        Ok(None | Some(_)) => {
                            // Not present on this hinted leaf. Flush and fall back below.
                        }
                        Err(e) => {
                            let _ = Self::flush_deferred_append_hint_page_buf(
                                self.pager,
                                hint,
                                hint_page_valid,
                                deferred_dirty,
                                page_buf,
                            );
                            return Err(e);
                        }
                    }
                }
                Self::flush_deferred_append_hint_page_buf(
                    self.pager,
                    hint,
                    hint_page_valid,
                    deferred_dirty,
                    page_buf,
                )?;
                *hint_page_valid = false;
            } else {
                Self::flush_deferred_append_hint_page_buf(
                    self.pager,
                    hint,
                    hint_page_valid,
                    deferred_dirty,
                    page_buf,
                )?;
                *hint_page_valid = false;
                if self.pager.read_page_into(leaf_pgno, page_buf).is_ok()
                    && let Ok(header) = PageHeader::parse(page_buf, leaf_pgno)
                    && header.kind == PAGE_LEAF_TABLE
                {
                        match self.try_delete_rowid_batch_on_leaf_page(
                            leaf_pgno,
                            page_buf,
                            &header,
                            rowids,
                            usable,
                        ) {
                            Ok(Some(count)) if count > 0 => {
                                *hint = Some(leaf_pgno);
                                *hint_page_valid = true;
                                *deferred_dirty = true;
                                return Ok(count);
                            }
                            Ok(Some(0)) => {
                                *hint = Some(leaf_pgno);
                                *hint_page_valid = false;
                                *deferred_dirty = false;
                                let deleted = self.delete_key(CellKey::Rowid(rowids[0]))?;
                                if !deleted {
                                    return Err(Error::InvalidDatabase("missing rowid in delete batch"));
                                }
                                *hint = None;
                                return Ok(1);
                            }
                            Ok(None | Some(_)) => {
                                // Fall through to normal descent/structural fallback.
                            }
                            Err(e) => return Err(e),
                        }
                    }
                *hint_page_valid = false;
            }
        } else {
            Self::flush_deferred_append_hint_page_buf(
                self.pager,
                hint,
                hint_page_valid,
                deferred_dirty,
                page_buf,
            )?;
            *hint_page_valid = false;
        }

        // Normal descent fallback. Ensure any deferred hinted page is flushed first.
        Self::flush_deferred_append_hint_page_buf(
            self.pager,
            hint,
            hint_page_valid,
            deferred_dirty,
            page_buf,
        )?;
        *hint_page_valid = false;
        *deferred_dirty = false;

        let (path, mut page) = self.find_leaf_for(CellKey::Rowid(rowids[0]))?;
        let header = PageHeader::parse(&page, path.leaf)?;
        if header.kind != PAGE_LEAF_TABLE {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }

        match self.try_delete_rowid_batch_on_leaf_page(
            path.leaf,
            &mut page,
            &header,
            rowids,
            usable,
        )? {
            Some(count) if count > 0 => {
                *hint = Some(path.leaf);
                *page_buf = page;
                *hint_page_valid = true;
                *deferred_dirty = true;
                Ok(count)
            }
            Some(0) => {
                // First rowid is on this leaf but requires structural fallback.
                *hint = Some(path.leaf);
                *page_buf = page;
                *hint_page_valid = true;
                *deferred_dirty = false;
                let deleted = self.delete_key(CellKey::Rowid(rowids[0]))?;
                if !deleted {
                    return Err(Error::InvalidDatabase("missing rowid in delete batch"));
                }
                *hint = None;
                *hint_page_valid = false;
                *deferred_dirty = false;
                Ok(1)
            }
            None | Some(_) => {
                // Missing first rowid on this leaf (should be rare/corrupt case) - use normal path.
                *hint = Some(path.leaf);
                *page_buf = page;
                *hint_page_valid = true;
                *deferred_dirty = false;
                let deleted = self.delete_key(CellKey::Rowid(rowids[0]))?;
                if !deleted {
                    return Err(Error::InvalidDatabase("missing rowid in delete batch"));
                }
                *hint = None;
                *hint_page_valid = false;
                *deferred_dirty = false;
                Ok(1)
            }
        }
    }

    /// Tries to delete a contiguous prefix of `rowids` from a single leaf page.
    ///
    /// Returns `Ok(Some(n))` when `n > 0` rowids were removed and the rebuilt
    /// page image was written into `page_buf` (caller is responsible for
    /// persisting/deferring). Returns `Ok(Some(0))` when the first rowid is on
    /// this leaf but deleting it requires structural rebalancing. Returns
    /// `Ok(None)` when the first rowid is not on this leaf.
    #[allow(clippy::too_many_lines)]
    fn try_delete_rowid_batch_on_leaf_page(
        &mut self,
        leaf: u32,
        page_buf: &mut Vec<u8>,
        header: &PageHeader,
        rowids: &[i64],
        usable: u32,
    ) -> Result<Option<usize>> {
        let usable_usize = usable as usize;
        let page_size = self.pager.header().page_size as usize;
        let header_offset = header.header_offset;
        let fragmented = page_buf.get(header_offset + 7).copied().unwrap_or(0);
        let defragmented = header.first_freeblock == 0 && fragmented == 0;

        // For defragmented pages, total live content is the packed tail.
        let total_content = if defragmented {
            if header.content_start > usable_usize {
                return Err(Error::InvalidDatabase("invalid content start"));
            }
            usable_usize - header.content_start
        } else {
            let mut total = 0usize;
            for index in 0..header.n_cells {
                let pointer = header.cell_pointer(page_buf, index)?;
                let cell = page_buf
                    .get(pointer..)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?;
                let len = table_leaf_cell_len(cell, usable)?;
                let end = pointer
                    .checked_add(len)
                    .ok_or(Error::InvalidDatabase("cell too large"))?;
                if end > page_buf.len() {
                    return Err(Error::InvalidDatabase("cell out of range"));
                }
                total += cell_space_len(len);
            }
            total
        };

        // Binary search for the first rowid (no per-cell metadata vec).
        let mut lo = 0usize;
        let mut hi = header.n_cells;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let ptr = header.cell_pointer(page_buf, mid)?;
            let cell = page_buf
                .get(ptr..)
                .ok_or(Error::InvalidDatabase("cell out of range"))?;
            let (_payload_len, payload_len_len) = read_varint_fast(cell)?;
            let (rid, _) = read_varint_fast(
                cell.get(payload_len_len..)
                    .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
            )?;
            if rid.cast_signed() < rowids[0] {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let start = lo;
        if start >= header.n_cells {
            return Ok(None);
        }

        let start_ptr = header.cell_pointer(page_buf, start)?;
        let start_cell = page_buf
            .get(start_ptr..)
            .ok_or(Error::InvalidDatabase("cell out of range"))?;
        let start_len = table_leaf_cell_len(start_cell, usable)?;
        let start_end = start_ptr
            .checked_add(start_len)
            .ok_or(Error::InvalidDatabase("cell too large"))?;
        if start_end > page_buf.len() {
            return Err(Error::InvalidDatabase("cell out of range"));
        }
        let (_payload_len, payload_len_len) = read_varint_fast(start_cell)?;
        let (start_rid, _) = read_varint_fast(
            start_cell
                .get(payload_len_len..)
                .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
        )?;
        if start_rid.cast_signed() != rowids[0] {
            return Err(Error::InvalidDatabase("missing rowid in delete batch"));
        }

        // Determine contiguous removable span.
        let mut remove_count = 1usize;
        let mut removed_content = cell_space_len(start_len);
        let mut next_remaining = header.n_cells - 1;
        let next_used_first = (if leaf == 1 { 100 } else { 0 })
            + 8
            + next_remaining * 2
            + (total_content - removed_content);
        if leaf != self.root && (next_remaining == 0 || next_used_first * 2 < usable as usize) {
            return Ok(Some(0));
        }

        // First cell is removable.
        self.pager.exec_check()?;
        self.free_cell_overflow(&page_buf[start_ptr..start_end])?;

        while remove_count < rowids.len() {
            let idx = start + remove_count;
            if idx >= header.n_cells {
                // Remaining rowids are not in this leaf.
                break;
            }
            let ptr = header.cell_pointer(page_buf, idx)?;
            let cell = page_buf
                .get(ptr..)
                .ok_or(Error::InvalidDatabase("cell out of range"))?;
            let len = table_leaf_cell_len(cell, usable)?;
            let end = ptr
                .checked_add(len)
                .ok_or(Error::InvalidDatabase("cell too large"))?;
            if end > page_buf.len() {
                return Err(Error::InvalidDatabase("cell out of range"));
            }
            let (_payload_len, payload_len_len) = read_varint_fast(cell)?;
            let (rid, _) = read_varint_fast(
                cell.get(payload_len_len..)
                    .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
            )?;
            if rid.cast_signed() != rowids[remove_count] {
                return Err(Error::InvalidDatabase("missing rowid in delete batch"));
            }

            next_remaining = header.n_cells - (remove_count + 1);
            let next_removed_content = removed_content + cell_space_len(len);
            let next_used = (if leaf == 1 { 100 } else { 0 })
                + 8
                + next_remaining * 2
                + (total_content - next_removed_content);
            if leaf != self.root && (next_remaining == 0 || next_used * 2 < usable as usize) {
                break;
            }

            self.pager.exec_check()?;
            self.free_cell_overflow(&page_buf[ptr..end])?;
            removed_content = next_removed_content;
            remove_count += 1;
        }

        let remaining_n = header.n_cells - remove_count;
        let content = total_content - removed_content;
        if header_offset + 8 + remaining_n * 2 + content > usable_usize {
            return Err(Error::InvalidDatabase("b-tree page overflow"));
        }

        // Rebuild into a reusable scratch page, then swap into page_buf.
        DELETE_BATCH_SCRATCH_PAGE.with(|scratch| -> Result<()> {
            let mut scratch = scratch.borrow_mut();
            if scratch.len() == page_size {
                scratch.fill(0);
            } else {
                scratch.clear();
                scratch.resize(page_size, 0);
            }
            let new_page = &mut scratch[..];

            if header_offset > 0 {
                new_page[..header_offset].copy_from_slice(&page_buf[..header_offset]);
            }
            if usable_usize < page_size {
                new_page[usable_usize..].copy_from_slice(&page_buf[usable_usize..]);
            }
            new_page[header_offset] = PAGE_LEAF_TABLE;
            new_page[header_offset + 3..header_offset + 5]
                .copy_from_slice(&(remaining_n as u16).to_be_bytes());
            let content_start = usable_usize - content;
            let encoded_start = if content_start == 65536 {
                0u16
            } else {
                u16::try_from(content_start)
                    .map_err(|_| Error::InvalidDatabase("content start does not fit in u16"))?
            };
            new_page[header_offset + 5..header_offset + 7]
                .copy_from_slice(&encoded_start.to_be_bytes());

            let mut offset = usable_usize;
            let mut ptr_index = 0usize;
            for index in (0..start).chain(start + remove_count..header.n_cells) {
                let ptr = header.cell_pointer(page_buf, index)?;
                let cell = page_buf
                    .get(ptr..)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?;
                let len = table_leaf_cell_len(cell, usable)?;
                let end = ptr
                    .checked_add(len)
                    .ok_or(Error::InvalidDatabase("cell too large"))?;
                if end > page_buf.len() {
                    return Err(Error::InvalidDatabase("cell out of range"));
                }
                let cell_space = cell_space_len(len);
                offset -= cell_space;
                new_page[offset..offset + len].copy_from_slice(&page_buf[ptr..end]);
                let p = u16::try_from(offset)
                    .map_err(|_| Error::InvalidDatabase("cell offset does not fit in u16"))?;
                let p_off = header_offset + 8 + ptr_index * 2;
                new_page[p_off..p_off + 2].copy_from_slice(&p.to_be_bytes());
                ptr_index += 1;
            }
            debug_assert_eq!(ptr_index, remaining_n);
            debug_assert_eq!(offset, content_start);

            std::mem::swap(page_buf, &mut *scratch);
            Ok(())
        })?;

        Ok(Some(remove_count))
    }

    /// Hinted delete for an existing table rowid.
    ///
    /// Tries the hinted leaf first when present. Only handles conservative
    /// cases where deletion does not require leaf rebalancing/merge/unlinking
    /// (or is the root leaf). On any ambiguity/corruption risk or structural
    /// case, falls back to normal root-to-leaf descent. Updates `*hint` to the
    /// resolved leaf page when the row is located.
    pub fn delete_row_with_hint(&mut self, rowid: i64, hint: &mut Option<u32>) -> Result<bool> {
        let mut hint_page_valid = false;
        let mut deferred_dirty = false;
        let mut page_buf = Vec::new();
        let res = self.delete_row_with_hint_buf(
            rowid,
            hint,
            &mut hint_page_valid,
            &mut deferred_dirty,
            &mut page_buf,
        );
        // No deferred writes are produced by delete, but keep the invariant explicit.
        let _ = Self::flush_deferred_append_hint_page_buf(
            self.pager,
            hint,
            &mut hint_page_valid,
            &mut deferred_dirty,
            &mut page_buf,
        );
        res
    }

    /// Like [`Self::delete_row_with_hint`], but reuses a caller-provided page
    /// buffer to avoid per-row page allocations/copies on sequential deletes.
    ///
    /// This method does not defer structural page writes (delete rebuilds the
    /// page). `deferred_dirty` is accepted for API symmetry and is flushed when
    /// needed; it will normally remain false.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines, clippy::collapsible_if)]
    pub fn delete_row_with_hint_buf(
        &mut self,
        rowid: i64,
        hint: &mut Option<u32>,
        hint_page_valid: &mut bool,
        deferred_dirty: &mut bool,
        page_buf: &mut Vec<u8>,
    ) -> Result<bool> {
        if self.kind != TreeKind::Table {
            return Err(Error::Unsupported("rowid delete from an index b-tree"));
        }
        let usable = self.pager.header().usable_size();
        let page_size = self.pager.header().page_size as usize;

        if let Some(leaf_pgno) = *hint {
            if *hint_page_valid && page_buf.len() == page_size {
                if let Ok(header) = PageHeader::parse(page_buf, leaf_pgno)
                    && header.kind == PAGE_LEAF_TABLE
                {
                    match self.try_delete_table_leaf_row_without_rebalance(
                        leaf_pgno,
                        page_buf,
                        &header,
                        rowid,
                        usable,
                    ) {
                        Ok(LeafRowidDeleteOutcome::Deleted) => {
                            *hint = Some(leaf_pgno);
                            // Rebuilt page image is kept in page_buf for sequential deletes.
                            *hint_page_valid = true;
                            *deferred_dirty = true;
                            return Ok(true);
                        }
                        Ok(LeafRowidDeleteOutcome::NeedsStructuralFallback) => {
                            // Correct leaf, but structural change needs full path.
                            Self::flush_deferred_append_hint_page_buf(
                                self.pager,
                                hint,
                                hint_page_valid,
                                deferred_dirty,
                                page_buf,
                            )?;
                            *hint = Some(leaf_pgno);
                            *hint_page_valid = false;
                            *deferred_dirty = false;
                            let deleted = self.delete_key(CellKey::Rowid(rowid))?;
                            if deleted {
                                *hint = None;
                            }
                            return Ok(deleted);
                        }
                        Ok(LeafRowidDeleteOutcome::NotFound) | Err(_) => {
                            // Hint miss or ambiguous/corrupt hinted page: fall back.
                        }
                    }
                }
                // Buffer invalid for this use; flush any deferred dirty state defensively.
                Self::flush_deferred_append_hint_page_buf(
                    self.pager,
                    hint,
                    hint_page_valid,
                    deferred_dirty,
                    page_buf,
                )?;
                *hint_page_valid = false;
                *deferred_dirty = false;
            } else {
                Self::flush_deferred_append_hint_page_buf(
                    self.pager,
                    hint,
                    hint_page_valid,
                    deferred_dirty,
                    page_buf,
                )?;
                *hint_page_valid = false;
                *deferred_dirty = false;
            }

            if self.pager.read_page_into(leaf_pgno, page_buf).is_ok() {
                if let Ok(header) = PageHeader::parse(page_buf, leaf_pgno)
                    && header.kind == PAGE_LEAF_TABLE
                {
                    match self.try_delete_table_leaf_row_without_rebalance(
                        leaf_pgno,
                        page_buf,
                        &header,
                        rowid,
                        usable,
                    ) {
                        Ok(LeafRowidDeleteOutcome::Deleted) => {
                            *hint = Some(leaf_pgno);
                            *hint_page_valid = true;
                            *deferred_dirty = true;
                            return Ok(true);
                        }
                        Ok(LeafRowidDeleteOutcome::NeedsStructuralFallback) => {
                            *hint = Some(leaf_pgno);
                            *hint_page_valid = false;
                            *deferred_dirty = false;
                            let deleted = self.delete_key(CellKey::Rowid(rowid))?;
                            if deleted {
                                *hint = None;
                            }
                            return Ok(deleted);
                        }
                        Ok(LeafRowidDeleteOutcome::NotFound) | Err(_) => {
                            // The hint may be a different leaf or a structural issue; descend from the root.
                        }
                    }
                }
            }
            *hint_page_valid = false;
            *deferred_dirty = false;
        }

        Self::flush_deferred_append_hint_page_buf(
            self.pager,
            hint,
            hint_page_valid,
            deferred_dirty,
            page_buf,
        )?;
        *hint_page_valid = false;
        *deferred_dirty = false;

        let (path, mut page) = self.find_leaf_for(CellKey::Rowid(rowid))?;
        let header = PageHeader::parse(&page, path.leaf)?;
        if header.kind != PAGE_LEAF_TABLE {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }
        match self.try_delete_table_leaf_row_without_rebalance(
            path.leaf,
            &mut page,
            &header,
            rowid,
            usable,
        ) {
            Ok(LeafRowidDeleteOutcome::Deleted) => {
                *hint = Some(path.leaf);
                *page_buf = page;
                *hint_page_valid = true;
                *deferred_dirty = true;
                Ok(true)
            }
            Ok(LeafRowidDeleteOutcome::NotFound) => {
                *hint = Some(path.leaf);
                *page_buf = page;
                *hint_page_valid = true;
                *deferred_dirty = false;
                Ok(false)
            }
            Ok(LeafRowidDeleteOutcome::NeedsStructuralFallback) | Err(_) => {
                *hint = Some(path.leaf);
                *hint_page_valid = false;
                *deferred_dirty = false;
                let deleted = self.delete_key(CellKey::Rowid(rowid))?;
                if deleted {
                    *hint = None;
                }
                Ok(deleted)
            }
        }
    }

    fn try_delete_table_leaf_row_without_rebalance(
        &mut self,
        leaf: u32,
        page_buf: &mut Vec<u8>,
        header: &PageHeader,
        rowid: i64,
        usable: u32,
    ) -> Result<LeafRowidDeleteOutcome> {
        // Table leaf pointers are sorted by signed rowid.
        let mut low = 0;
        let mut high = header.n_cells;
        let mut found_index = None;
        while low < high {
            let index = low + (high - low) / 2;
            let pointer = header.cell_pointer(page_buf, index)?;
            let cell = page_buf
                .get(pointer..)
                .ok_or(Error::InvalidDatabase("cell out of range"))?;
            let (payload_len, payload_len_len) = read_varint_fast(cell)?;
            let (cell_rowid, _) = read_varint_fast(
                cell.get(payload_len_len..)
                    .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
            )?;
            match cell_rowid.cast_signed().cmp(&rowid) {
                Ordering::Less => low = index + 1,
                Ordering::Equal => {
                    // Compute full cell length only for the located candidate.
                    let payload_len = usize::try_from(payload_len)
                        .map_err(|_| Error::InvalidDatabase("payload too large"))?;
                    let (_rowid2, rowid_len) = read_varint_fast(
                        cell.get(payload_len_len..)
                            .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
                    )?;
                    let local = local_payload_size(usable, payload_len);
                    let overflow = usize::from(local < payload_len) * 4;
                    let len = payload_len_len + rowid_len + local + overflow;
                    found_index = Some((index, pointer, len));
                    break;
                }
                Ordering::Greater => high = index,
            }
        }

        let Some((found_index, removed_ptr, removed_len)) = found_index else {
            return Ok(LeafRowidDeleteOutcome::NotFound);
        };

        // Gather cell extents once. This avoids re-parsing lengths for survivors
        // and lets us decide structural fallback before freeing overflow.
        let mut cells: Vec<(usize, usize)> = Vec::with_capacity(header.n_cells);
        let mut total_content = 0usize;
        for index in 0..header.n_cells {
            let pointer = header.cell_pointer(page_buf, index)?;
            let len = if index == found_index {
                removed_len
            } else {
                let cell = page_buf
                    .get(pointer..)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?;
                table_leaf_cell_len(cell, usable)?
            };
            let end = pointer
                .checked_add(len)
                .ok_or(Error::InvalidDatabase("cell too large"))?;
            if end > page_buf.len() {
                return Err(Error::InvalidDatabase("cell out of range"));
            }
            total_content += cell_space_len(len);
            cells.push((pointer, len));
        }

        let remaining = header.n_cells - 1;
        let removed_space = cell_space_len(removed_len);
        let used_after = (if leaf == 1 { 100 } else { 0 }) + 8 + remaining * 2 + (total_content - removed_space);
        if leaf != self.root && (remaining == 0 || used_after * 2 < usable as usize) {
            // Needs rebalance/merge/unlink path (requires interior path context).
            return Ok(LeafRowidDeleteOutcome::NeedsStructuralFallback);
        }

        let removed = page_buf
            .get(removed_ptr..removed_ptr + removed_len)
            .ok_or(Error::InvalidDatabase("cell out of range"))?;
        self.free_cell_overflow(removed)?;

        // Rebuild page image while source bytes are still in page_buf.
        let mut survivors: Vec<&[u8]> = Vec::with_capacity(remaining);
        for (index, (ptr, len)) in cells.iter().copied().enumerate() {
            if index == found_index {
                continue;
            }
            survivors.push(
                page_buf
                    .get(ptr..ptr + len)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?,
            );
        }
        let new_page = self.rebuild_page_image_from(
            leaf,
            self.kind.leaf(),
            &survivors,
            None,
            Some(page_buf.as_slice()),
        )?;
        *page_buf = new_page;
        Ok(LeafRowidDeleteOutcome::Deleted)
    }

    /// Deletes the index entry equal to `payload`.
    pub fn delete_entry(&mut self, payload: &[u8]) -> Result<bool> {
        if self.kind != TreeKind::Index {
            return Err(Error::Unsupported("index entry delete from a table b-tree"));
        }
        self.delete_key(CellKey::Record(IndexKey::from_payload(payload)))
    }

    /// Replaces the page with an empty page of the writer's kind.
    pub fn reset(&mut self) -> Result<()> {
        self.write_cells(self.root, self.kind.leaf(), &[] as &[&[u8]], None)
    }

    fn insert_cell(&mut self, cell: Vec<u8>) -> Result<()> {
        let usable = self.pager.header().usable_size();
        let probe = cell_key(self.kind, &cell, false, usable)?;
        let (path, mut page) = self.find_leaf_for(probe)?;
        let header = PageHeader::parse(&page, path.leaf)?;
        if header.kind != self.kind.leaf() {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }

        if self.kind == TreeKind::Table
            && self.try_append_table_leaf_from_page(&mut page, &header, path.leaf, probe, &cell, usable)?
        {
            return Ok(());
        }

        let mut cells = self.cells_from_page(&page, &header, usable)?;
        let mut low = 0;
        let mut high = cells.len();
        while low < high {
            let mid = low.midpoint(high);
            let key = cell_key(self.kind, &cells[mid], false, usable)?;
            if compare_keys(self.pager, usable, &self.key_info, key, probe)? == Ordering::Less {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        if self.kind == TreeKind::Table
            && let Some(existing) = cells.get(low)
            && compare_keys(
                self.pager,
                usable,
                &self.key_info,
                cell_key(self.kind, existing, false, usable)?,
                probe,
            )? == Ordering::Equal
        {
            // The cell's overflow chain was already written; do not leak it.
            self.free_cell_overflow(&cell)?;
            return Err(Error::Constraint(
                "UNIQUE constraint failed: rowid".to_owned(),
            ));
        }
        cells.insert(low, cell);
        self.finish_insert(&path, &cells)
    }

    /// Fast append for sequential rowid inserts into a table leaf.
    ///
    /// Returns `Ok(true)` when the cell was appended directly to the page
    /// without rebuilding all cells. Returns `Ok(false)` when the caller must
    /// use the normal path (non-append position, no space, fragmented page,
    /// or any ambiguous case).
    fn try_append_table_leaf_from_page(
        &mut self,
        page: &mut [u8],
        header: &PageHeader,
        leaf: u32,
        probe: CellKey<'_>,
        new_cell: &[u8],
        usable: u32,
    ) -> Result<bool> {
        let CellKey::Rowid(new_rowid) = probe else {
            return Ok(false);
        };
        Ok(try_append_table_leaf_page(self.pager, leaf, page, header, new_rowid, new_cell, usable)?
            .is_some())
    }

    fn cells_from_page(&self, page: &[u8], header: &PageHeader, usable: u32) -> Result<Vec<Vec<u8>>> {
        let interior = matches!(header.kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX);
        let mut cells = Vec::with_capacity(header.n_cells);
        for index in 0..header.n_cells {
            let pointer = header.cell_pointer(page, index)?;
            let len = cell_len(
                self.kind,
                page.get(pointer..)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?,
                interior,
                usable,
            )?;
            let end = pointer
                .checked_add(len)
                .ok_or(Error::InvalidDatabase("cell too large"))?;
            let cell = page
                .get(pointer..end)
                .ok_or(Error::InvalidDatabase("cell out of range"))?;
            cells.push(cell.to_vec());
        }
        Ok(cells)
    }

    /// Grows the tree by appending a cell to its rightmost leaf.
    /// Appends a table row whose rowid is strictly greater than all existing rowids.
    pub fn append_row(&mut self, rowid: i64, payload: &[u8]) -> Result<()> {
        if self.kind != TreeKind::Table {
            return Err(Error::Unsupported("rowid insert into an index b-tree"));
        }
        let cell = self.build_leaf_cell(Some(rowid), payload)?;
        self.append_cell(&cell)
    }

    /// Appends a sequential rowid row, reusing a hinted rightmost leaf when possible.
    ///
    /// This is a narrow fast path for monotonic rowid inserts. On success it
    /// leaves `hint` pointing at the current rightmost leaf. On any mismatch or
    /// uncertain case it falls back to the normal append path and updates `hint`
    /// to the leaf used by that path.
    pub fn append_row_with_hint(
        pager: &mut Pager,
        root: u32,
        rowid: i64,
        payload: &[u8],
        hint: &mut Option<u32>,
    ) -> Result<()> {
        let mut cell_buf = Vec::new();
        let mut page_buf = Vec::new();
        Self::append_row_with_hint_buf(pager, root, rowid, payload, hint, &mut cell_buf, &mut page_buf)
    }

    /// Like [`Self::append_row_with_hint`], but reuses caller-provided buffers
    /// to avoid per-row allocations on the hot path.
    pub fn append_row_with_hint_buf(
        pager: &mut Pager,
        root: u32,
        rowid: i64,
        payload: &[u8],
        hint: &mut Option<u32>,
        cell_buf: &mut Vec<u8>,
        page_buf: &mut Vec<u8>,
    ) -> Result<()> {
        let mut hint_page_valid = false;
        Self::append_row_with_hint_buf_cached(
            pager,
            root,
            rowid,
            payload,
            hint,
            &mut hint_page_valid,
            cell_buf,
            page_buf,
        )
    }

    /// Like [`Self::append_row_with_hint_buf`], but also tracks whether
    /// `page_buf` already contains the current content of the hinted leaf.
    ///
    /// This avoids a 4KB pager-cache read + memcpy on the common sequential
    /// insert case where consecutive rows append to the same hinted leaf.
    #[allow(clippy::too_many_arguments)]
    pub fn append_row_with_hint_buf_cached(
        pager: &mut Pager,
        root: u32,
        rowid: i64,
        payload: &[u8],
        hint: &mut Option<u32>,
        hint_page_valid: &mut bool,
        cell_buf: &mut Vec<u8>,
        page_buf: &mut Vec<u8>,
    ) -> Result<()> {
        let mut deferred_dirty = false;
        Self::append_row_with_hint_buf_cached_deferred(
            pager,
            root,
            rowid,
            payload,
            hint,
            hint_page_valid,
            &mut deferred_dirty,
            cell_buf,
            page_buf,
        )?;
        Self::flush_deferred_append_hint_page_buf(pager, hint, hint_page_valid, &mut deferred_dirty, page_buf)
    }

    /// Flushes a hinted leaf page buffer to the pager if a deferred append
    /// left it dirty.
    ///
    /// This is a no-op unless `deferred_dirty` is true and `hint_page_valid`
    /// is true for the current `page_buf`.
    pub fn flush_deferred_append_hint_page(
        pager: &mut Pager,
        hint: &Option<u32>,
        hint_page_valid: bool,
        deferred_dirty: &mut bool,
        page_buf: &[u8],
    ) -> Result<()> {
        if !*deferred_dirty {
            return Ok(());
        }
        let Some(leaf_pgno) = *hint else {
            *deferred_dirty = false;
            return Ok(());
        };
        if !hint_page_valid || page_buf.len() != pager.header().page_size as usize {
            *deferred_dirty = false;
            return Ok(());
        }
        // Compat slice API: cannot swap without ownership, so copy into a
        // temporary buffer. Hot paths should use `flush_deferred_append_hint_page_buf`.
        let mut buf = page_buf.to_vec();
        pager.write_page_from_buf(leaf_pgno, &mut buf)?;
        *deferred_dirty = false;
        Ok(())
    }

    /// Flushes a hinted leaf page buffer to the pager if a deferred append
    /// left it dirty, swapping buffers when possible to avoid a 4KB copy.
    ///
    /// On a successful flush the page buffer contents become stale and
    /// `hint_page_valid` is cleared.
    pub fn flush_deferred_append_hint_page_buf(
        pager: &mut Pager,
        hint: &Option<u32>,
        hint_page_valid: &mut bool,
        deferred_dirty: &mut bool,
        page_buf: &mut Vec<u8>,
    ) -> Result<()> {
        if !*deferred_dirty {
            return Ok(());
        }
        let Some(leaf_pgno) = *hint else {
            *deferred_dirty = false;
            *hint_page_valid = false;
            return Ok(());
        };
        if !*hint_page_valid || page_buf.len() != pager.header().page_size as usize {
            *deferred_dirty = false;
            *hint_page_valid = false;
            return Ok(());
        }
        pager.write_page_from_buf(leaf_pgno, page_buf)?;
        *deferred_dirty = false;
        *hint_page_valid = false;
        Ok(())
    }

    /// Like [`Self::append_row_with_hint_buf_cached`], but defers writing the
    /// mutated hinted leaf page back to the pager while sequential same-leaf
    /// appends continue.
    ///
    /// This reduces per-row pager work on the hot path by patching `page_buf`
    /// in place and only calling [`Pager::write_page`] when the deferred page
    /// must be made visible (leaf change/full-page fallback, invalidation, or
    /// explicit flush).
    ///
    /// Safety/consistency contract:
    /// - Call [`Self::flush_deferred_append_hint_page`] before commit or before
    ///   any operation that may read this hinted page from the pager outside
    ///   this deferred-append protocol.
    /// - This function flushes automatically before falling back to normal
    ///   append paths that read pages through the pager.
    /// - On error, the deferred page may have been flushed; `deferred_dirty`
    ///   reflects whether a flush is still pending.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines, clippy::single_match_else)]
    pub fn append_row_with_hint_buf_cached_deferred(
        pager: &mut Pager,
        root: u32,
        rowid: i64,
        payload: &[u8],
        hint: &mut Option<u32>,
        hint_page_valid: &mut bool,
        deferred_dirty: &mut bool,
        cell_buf: &mut Vec<u8>,
        page_buf: &mut Vec<u8>,
    ) -> Result<()> {
        let mut leaf_state = None;
        Self::append_row_with_hint_buf_cached_deferred_with_state(
            pager,
            root,
            rowid,
            payload,
            hint,
            hint_page_valid,
            deferred_dirty,
            &mut leaf_state,
            cell_buf,
            page_buf,
        )
    }

    /// Like [`Self::append_row_with_hint_buf_cached_deferred`], but keeps
    /// parsed append-leaf state across rows to avoid reparsing the hinted leaf
    /// page header on the trusted sequential fast path.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines, clippy::single_match_else)]
    pub fn append_row_with_hint_buf_cached_deferred_with_state(
        pager: &mut Pager,
        root: u32,
        rowid: i64,
        payload: &[u8],
        hint: &mut Option<u32>,
        hint_page_valid: &mut bool,
        deferred_dirty: &mut bool,
        leaf_state: &mut Option<AppendLeafState>,
        cell_buf: &mut Vec<u8>,
        page_buf: &mut Vec<u8>,
    ) -> Result<()> {
        let (usable, page_size) = {
            let hdr = pager.header();
            (hdr.usable_size(), hdr.page_size as usize)
        };
        let local = local_payload_size(usable, payload.len());
        let no_overflow = local == payload.len();

        if no_overflow {
            if let Some(leaf_pgno) = *hint
                && *hint_page_valid && page_buf.len() == page_size {
                    if leaf_state.is_none()
                        && let Ok(header) = PageHeader::parse(page_buf, leaf_pgno)
                            && header.kind == PAGE_LEAF_TABLE && header.first_freeblock == 0 {
                                *leaf_state = Some(AppendLeafState {
                                    n_cells: header.n_cells,
                                    content_start: header.content_start,
                                    header_offset: header.header_offset,
                                });
                            }
                    if let Some(state) = leaf_state.as_mut() {
                        match append_table_leaf_row_trusted_with_state_no_overflow(
                            page_buf, state, rowid, payload, local, usable,
                        ) {
                            Ok(true) => {
                                *deferred_dirty = true;
                                return Ok(());
                            }
                            Ok(false) => {
                                // Page full on the hinted rightmost leaf. Split directly
                                // from the buffered page (which still contains all
                                // previously deferred appends) to avoid an extra pager
                                // flush/read/append attempt.
                                build_table_leaf_cell_into_no_overflow(rowid, payload, local, cell_buf);
                                let mut writer = BtreeWriter::table(pager, root);
                                let (path, _stale_leaf_page) = writer.find_rightmost_leaf()?;
                                if path.leaf == leaf_pgno {
                                    if leaf_pgno != root {
                                        let new_leaf = writer
                                            .split_rightmost_table_leaf_append_from_buffer(
                                                &path,
                                                leaf_pgno,
                                                page_buf,
                                                cell_buf.as_slice(),
                                                true,
                                            )?;
                                        *hint = Some(new_leaf);
                                        *hint_page_valid = false;
                                        *deferred_dirty = false;
                                        *leaf_state = None;
                                        page_buf.clear();
                                        return Ok(());
                                    }
                                    let header = PageHeader::parse(page_buf, leaf_pgno)?;
                                    let mut cells: Vec<&[u8]> = Vec::with_capacity(header.n_cells + 1);
                                    for index in 0..header.n_cells {
                                        let pointer = header.cell_pointer(page_buf, index)?;
                                        let len = table_leaf_cell_len(
                                            page_buf
                                                .get(pointer..)
                                                .ok_or(Error::InvalidDatabase("cell out of range"))?,
                                            usable,
                                        )?;
                                        let end = pointer
                                            .checked_add(len)
                                            .ok_or(Error::InvalidDatabase("cell too large"))?;
                                        cells.push(
                                            page_buf
                                                .get(pointer..end)
                                                .ok_or(Error::InvalidDatabase("cell out of range"))?,
                                        );
                                    }
                                    cells.push(cell_buf.as_slice());
                                    writer.finish_append_insert(&path, &cells)?;
                                    let (new_path, _) = writer.find_rightmost_leaf()?;
                                    *hint = Some(new_path.leaf);
                                    *hint_page_valid = false;
                                    *deferred_dirty = false;
                                    *leaf_state = None;
                                    page_buf.clear();
                                    return Ok(());
                                }
                                // Hint was stale; make pager see buffered state and fall
                                // back to the normal path below.
                                Self::flush_deferred_append_hint_page_buf(
                                    pager,
                                    hint,
                                    hint_page_valid,
                                    deferred_dirty,
                                    page_buf,
                                )?;
                                *hint_page_valid = false;
                                *leaf_state = None;
                                // cell_buf was already built for the fallback.
                            }
                            Err(e) => {
                                let _ = Self::flush_deferred_append_hint_page_buf(
                                    pager,
                                    hint,
                                    hint_page_valid,
                                    deferred_dirty,
                                    page_buf,
                                );
                                *hint_page_valid = false;
                                *leaf_state = None;
                                return Err(e);
                            }
                        }
                    } else {
                        Self::flush_deferred_append_hint_page_buf(
                            pager,
                            hint,
                            hint_page_valid,
                            deferred_dirty,
                            page_buf,
                        )?;
                        *hint_page_valid = false;
                    }
                }
                // Buffer not valid for this hint: handled by generic path below.

            // Build cell only for fallback/generic paths.
            build_table_leaf_cell_into_no_overflow(rowid, payload, local, cell_buf);
        } else {
            build_table_leaf_cell_into(pager, rowid, payload, usable, cell_buf)?;
        }

        if let Some(leaf_pgno) = *hint {
            if *hint_page_valid && page_buf.len() == page_size {
                // Fast path: reuse cached page buffer (no pager read / memcpy).
                // The caller contract guarantees sequential strictly increasing rowids,
                // so we can skip reading/comparing the last rowid on this trusted path.
                if leaf_state.is_none() {
                    match PageHeader::parse(page_buf, leaf_pgno) {
                        Ok(header)
                            if header.kind == PAGE_LEAF_TABLE && header.first_freeblock == 0 =>
                        {
                            *leaf_state = Some(AppendLeafState {
                                n_cells: header.n_cells,
                                content_start: header.content_start,
                                header_offset: header.header_offset,
                            });
                        }
                        Ok(_) | Err(_) => {
                            *leaf_state = None;
                        }
                    }
                }

                if let Some(state) = leaf_state.as_mut() {
                    match patch_append_table_leaf_page_trusted_with_state(
                        page_buf, state, cell_buf, usable,
                    ) {
                        Ok(true) => {
                            // In-place append succeeded; buffer is current but
                            // pager write is deferred until flush/fallback.
                            *deferred_dirty = true;
                            return Ok(());
                        }
                        Ok(false) => {
                            // Page full on the hinted rightmost leaf. Split directly
                            // from the buffered page (which still contains all
                            // previously deferred appends).
                            let mut writer = BtreeWriter::table(pager, root);
                            let (path, _stale_leaf_page) = writer.find_rightmost_leaf()?;
                            if path.leaf == leaf_pgno {
                                if leaf_pgno != root {
                                    let new_leaf = writer
                                        .split_rightmost_table_leaf_append_from_buffer(
                                            &path,
                                            leaf_pgno,
                                            page_buf,
                                            cell_buf.as_slice(),
                                            true,
                                        )?;
                                    *hint = Some(new_leaf);
                                    *hint_page_valid = false;
                                    *deferred_dirty = false;
                                    *leaf_state = None;
                                    page_buf.clear();
                                    return Ok(());
                                }
                                let header = PageHeader::parse(page_buf, leaf_pgno)?;
                                let mut cells: Vec<&[u8]> = Vec::with_capacity(header.n_cells + 1);
                                for index in 0..header.n_cells {
                                    let pointer = header.cell_pointer(page_buf, index)?;
                                    let len = table_leaf_cell_len(
                                        page_buf
                                            .get(pointer..)
                                            .ok_or(Error::InvalidDatabase("cell out of range"))?,
                                        usable,
                                    )?;
                                    let end = pointer
                                        .checked_add(len)
                                        .ok_or(Error::InvalidDatabase("cell too large"))?;
                                    cells.push(
                                        page_buf
                                            .get(pointer..end)
                                            .ok_or(Error::InvalidDatabase("cell out of range"))?,
                                    );
                                }
                                cells.push(cell_buf.as_slice());
                                writer.finish_append_insert(&path, &cells)?;
                                let (new_path, _) = writer.find_rightmost_leaf()?;
                                *hint = Some(new_path.leaf);
                                *hint_page_valid = false;
                                *deferred_dirty = false;
                                *leaf_state = None;
                                page_buf.clear();
                                return Ok(());
                            }
                            // Hint was stale; make pager see buffered state and fall
                            // back to the normal path below.
                            Self::flush_deferred_append_hint_page_buf(
                                pager,
                                hint,
                                hint_page_valid,
                                deferred_dirty,
                                page_buf,
                            )?;
                            *hint_page_valid = false;
                            *leaf_state = None;
                        }
                        Err(e) => {
                            // Keep pager consistent with any buffered state
                            // before surfacing the error.
                            let _ = Self::flush_deferred_append_hint_page_buf(
                                pager,
                                hint,
                                hint_page_valid,
                                deferred_dirty,
                                page_buf,
                            );
                            *hint_page_valid = false;
                            *leaf_state = None;
                            return Err(e);
                        }
                    }
                } else {
                    Self::flush_deferred_append_hint_page_buf(
                        pager,
                        hint,
                        hint_page_valid,
                        deferred_dirty,
                        page_buf,
                    )?;
                    *hint_page_valid = false;
                    *leaf_state = None;
                }
            } else {
                // Buffer is not valid for this hint; flush any stale deferred
                // state defensively, then reload.
                Self::flush_deferred_append_hint_page_buf(
                    pager,
                    hint,
                    hint_page_valid,
                    deferred_dirty,
                    page_buf,
                )?;
                *hint_page_valid = false;
                *leaf_state = None;
                if pager.read_page_into(leaf_pgno, page_buf).is_ok() {
                    match PageHeader::parse(page_buf, leaf_pgno) {
                        Ok(header) => {
                            match patch_append_table_leaf_page(
                                leaf_pgno,
                                page_buf,
                                &header,
                                rowid,
                                cell_buf,
                                usable,
                            ) {
                                Ok(Some(state)) => {
                                    *hint_page_valid = true;
                                    *deferred_dirty = true;
                                    *leaf_state = Some(state);
                                    return Ok(());
                                }
                                Ok(None) => {
                                    *hint_page_valid = false;
                                    *leaf_state = None;
                                }
                                Err(e) => {
                                    *hint_page_valid = false;
                                    *leaf_state = None;
                                    return Err(e);
                                }
                            }
                        }
                        Err(_) => {
                            *hint_page_valid = false;
                            *leaf_state = None;
                        }
                    }
                }
                // Stale/unreadable hint: fall back to normal append path below.
            }
        } else {
            Self::flush_deferred_append_hint_page_buf(
                pager,
                hint,
                hint_page_valid,
                deferred_dirty,
                page_buf,
            )?;
            *hint_page_valid = false;
            *leaf_state = None;
        }

        // Normal append path. Ensure any deferred hinted page is visible first.
        Self::flush_deferred_append_hint_page_buf(pager, hint, hint_page_valid, deferred_dirty, page_buf)?;
        *hint_page_valid = false;
        *leaf_state = None;
        let mut writer = BtreeWriter::table(pager, root);
        let (path, mut page) = writer.find_rightmost_leaf()?;
        let header = PageHeader::parse(&page, path.leaf)?;
        if header.kind != writer.kind.leaf() {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }
        if let Some(state) = try_append_table_leaf_page(
            writer.pager,
            path.leaf,
            &mut page,
            &header,
            rowid,
            cell_buf,
            usable,
        )? {
            *hint = Some(path.leaf);
            // Reuse buffers: keep the mutated page as the cached hint buffer.
            std::mem::swap(page_buf, &mut page);
            *hint_page_valid = true;
            *deferred_dirty = false;
            *leaf_state = Some(state);
            return Ok(());
        }

        if path.leaf != root {
            let new_leaf = writer.split_rightmost_table_leaf_append_from_buffer(
                &path,
                path.leaf,
                &page,
                cell_buf.as_slice(),
                false,
            )?;
            *hint = Some(new_leaf);
            *hint_page_valid = false;
            *deferred_dirty = false;
            *leaf_state = None;
            page_buf.clear();
            return Ok(());
        }

        let mut cells: Vec<&[u8]> = Vec::with_capacity(header.n_cells + 1);
        for index in 0..header.n_cells {
            let pointer = header.cell_pointer(&page, index)?;
            let len = table_leaf_cell_len(
                page.get(pointer..)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?,
                usable,
            )?;
            let end = pointer
                .checked_add(len)
                .ok_or(Error::InvalidDatabase("cell too large"))?;
            cells.push(
                page.get(pointer..end)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?,
            );
        }
        // append_row contract: rowid is strictly greater than all existing rowids.
        cells.push(cell_buf.as_slice());
        writer.finish_append_insert(&path, &cells)?;
        let (new_path, _) = writer.find_rightmost_leaf()?;
        *hint = Some(new_path.leaf);
        // finish_insert may have split/rebalanced; cached leaf buffer is not valid.
        *hint_page_valid = false;
        *deferred_dirty = false;
        *leaf_state = None;
        page_buf.clear();
        Ok(())
    }

    fn append_cell(&mut self, cell: &[u8]) -> Result<()> {
        let usable = self.pager.header().usable_size();
        let probe = cell_key(self.kind, cell, false, usable)?;
        let (path, mut page) = self.find_rightmost_leaf()?;
        let header = PageHeader::parse(&page, path.leaf)?;
        if header.kind != self.kind.leaf() {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }

        if self.kind == TreeKind::Table
            && self.try_append_table_leaf_from_page(&mut page, &header, path.leaf, probe, cell, usable)?
        {
            return Ok(());
        }

        if self.kind == TreeKind::Table && path.leaf != self.root {
            let _new_rightmost_leaf = self.split_rightmost_table_leaf_append_from_buffer(
                &path,
                path.leaf,
                &page,
                cell,
                false,
            )?;
            return Ok(());
        }

        let mut cells: Vec<&[u8]> = Vec::with_capacity(header.n_cells + 1);
        for index in 0..header.n_cells {
            let pointer = header.cell_pointer(&page, index)?;
            let len = cell_len(
                self.kind,
                page.get(pointer..)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?,
                false,
                usable,
            )?;
            let end = pointer
                .checked_add(len)
                .ok_or(Error::InvalidDatabase("cell too large"))?;
            cells.push(
                page.get(pointer..end)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?,
            );
        }
        cells.push(cell);
        self.finish_append_insert(&path, &cells)
    }

    /// Writes the modified leaf and propagates any split up the tree.
    fn finish_insert(&mut self, path: &LeafPath, cells: &[Vec<u8>]) -> Result<()> {
        if !self.fits(path.leaf, self.kind.leaf(), cells) && self.try_rebalance_leaf(path, cells)? {
            return Ok(());
        }

        let pending = if self.fits(path.leaf, self.kind.leaf(), cells) {
            self.write_cells(path.leaf, self.kind.leaf(), cells, None)?;
            None
        } else {
            self.split_page(path.leaf, self.kind.leaf(), cells, None)?
        };
        self.propagate_split(path, pending, false)
    }

    /// Writes the modified leaf for a rightmost append and propagates any split
    /// up the tree. Rebalancing is skipped because moving cells left is wasted
    /// work for a sequential append workload.
    fn finish_append_insert<T: AsRef<[u8]>>(&mut self, path: &LeafPath, cells: &[T]) -> Result<()> {
        let pending = if self.fits(path.leaf, self.kind.leaf(), cells) {
            self.write_cells(path.leaf, self.kind.leaf(), cells, None)?;
            None
        } else {
            self.split_page_append(path.leaf, self.kind.leaf(), cells, None)?
        };
        self.propagate_split(path, pending, true)
    }

    /// Splits a full rightmost table leaf for a sequential append when the new
    /// cell is known to be the last/rightmost entry.
    ///
    /// The left page buffer already contains all existing leaf cells and is kept
    /// as-is (no rebuild/copy). A new rightmost leaf page is allocated for the
    /// appended cell. Returns the new rightmost leaf page number.
    fn split_rightmost_table_leaf_append_from_buffer(
        &mut self,
        path: &LeafPath,
        leaf: u32,
        left_page: &[u8],
        new_cell: &[u8],
        persist_left: bool,
    ) -> Result<u32> {
        if leaf == self.root {
            // Root splits must keep the root page number stable; fall back to
            // the generic append split path.
            let (kind, mut cells, _) = self.read_cells(leaf)?;
            if kind != self.kind.leaf() {
                return Err(Error::InvalidDatabase("expected a leaf page"));
            }
            cells.push(new_cell.to_vec());
            let cell_refs: Vec<&[u8]> = cells.iter().map(Vec::as_slice).collect();
            self.finish_append_insert(path, &cell_refs)?;
            let (new_path, _) = self.find_rightmost_leaf()?;
            return Ok(new_path.leaf);
        }

        let header = PageHeader::parse(left_page, leaf)?;
        if header.kind != PAGE_LEAF_TABLE || header.n_cells == 0 {
            return Err(Error::InvalidDatabase("expected a non-empty table leaf"));
        }
        let last_ptr = header.cell_pointer(left_page, header.n_cells - 1)?;
        let last_cell = left_page
            .get(last_ptr..)
            .ok_or(Error::InvalidDatabase("cell out of range"))?;
        let last_len = table_leaf_cell_len(last_cell, self.pager.header().usable_size())?;
        let last_end = last_ptr
            .checked_add(last_len)
            .ok_or(Error::InvalidDatabase("cell too large"))?;
        let last_cell = left_page
            .get(last_ptr..last_end)
            .ok_or(Error::InvalidDatabase("cell out of range"))?;
        let separator = self.separator_from_leaf(last_cell, leaf)?;

        let right_page = self.pager.allocate_page()?;
        self.write_cells(right_page, self.kind.leaf(), &[new_cell], None)?;
        // Left page is already a valid full leaf image; persist it directly
        // when the caller's buffer has deferred mutations not yet in pager.
        if persist_left {
            self.pager.write_page(leaf, left_page)?;
        }

        let pending = Some(Split {
            rights: vec![(right_page, separator)],
        });
        self.propagate_split(path, pending, true)?;
        Ok(right_page)
    }

    fn propagate_split(&mut self, path: &LeafPath, mut pending: Option<Split>, append: bool) -> Result<()> {
        for &(parent, child_index) in path.interior.iter().rev() {
            let Some(split) = pending.take() else {
                break;
            };
            let (_, mut cells, mut rightmost) = self.read_cells(parent)?;

            let count = split.rights.len();
            if child_index < cells.len() {
                let old_tail = cells[child_index][4..].to_vec();
                // The first separator replaces the old cell for this child.
                cells[child_index].clone_from(&split.rights[0].1);
                // Later separators each introduce the next new page.
                for (offset, (_, separator)) in split.rights.iter().enumerate().skip(1) {
                    cells.insert(child_index + offset, separator.clone());
                }
                // The final cell keeps the old key for the last new page.
                let last_page = split.rights[count - 1].0;
                let mut new_cell = last_page.to_be_bytes().to_vec();
                new_cell.extend_from_slice(&old_tail);
                cells.insert(child_index + count, new_cell);
            } else {
                for (_, separator) in &split.rights {
                    cells.push(separator.clone());
                }
                rightmost = Some(split.rights[count - 1].0);
            }

            pending = if self.fits(parent, self.kind.interior(), &cells) {
                self.write_cells(parent, self.kind.interior(), &cells, rightmost)?;
                None
            } else if append {
                self.split_page_append(parent, self.kind.interior(), &cells, rightmost)?
            } else {
                self.split_page(parent, self.kind.interior(), &cells, rightmost)?
            };
        }
        Ok(())
    }

    fn delete_key(&mut self, key: CellKey<'_>) -> Result<bool> {
        if self.kind == TreeKind::Index {
            return self.delete_index_key(key);
        }
        let (path, _page) = self.find_leaf_for(key)?;
        self.delete_leaf_key(&path, key, true)
    }

    /// Deletes an index entry, which may live in an interior cell.
    ///
    /// Unlike a table interior cell (a redundant separator), an index
    /// interior cell is a real entry. When the key is found there, the entry
    /// is replaced by its in-order predecessor and the predecessor is then
    /// deleted from its leaf, which may empty it and unlink it.
    fn delete_index_key(&mut self, key: CellKey<'_>) -> Result<bool> {
        let usable = self.pager.header().usable_size();
        let mut pgno = self.root;
        let mut interior = Vec::new();
        loop {
            let (kind, cells, rightmost) = self.read_cells(pgno)?;
            if kind == self.kind.leaf() {
                let path = LeafPath {
                    leaf: pgno,
                    interior,
                };
                return self.delete_leaf_key(&path, key, true);
            }
            if kind != self.kind.interior() {
                return Err(Error::InvalidDatabase("expected an interior page"));
            }
            let index = lower_bound(
                self.pager,
                usable,
                self.kind,
                &self.key_info,
                &cells,
                key,
                true,
            )?;
            if index < cells.len()
                && compare_keys(
                    self.pager,
                    usable,
                    &self.key_info,
                    cell_key(self.kind, &cells[index], true, usable)?,
                    key,
                )? == Ordering::Equal
            {
                let child = interior_child(&cells[index])?;
                // Seed the predecessor path with this page and the cell whose
                // subtree we descend into: if the predecessor leaf empties, it
                // must still know its parent to unlink itself.
                let mut predecessor_interior = interior;
                predecessor_interior.push((pgno, index));
                let (predecessor_path, predecessor) =
                    self.rightmost_leaf_cell(child, predecessor_interior)?;
                // The interior payload layout matches a leaf cell after the
                // 4-byte child pointer, so the predecessor (including any
                // overflow pointer) moves verbatim.
                let mut replacement = child.to_be_bytes().to_vec();
                replacement.extend_from_slice(&predecessor);
                self.free_index_interior_overflow(&cells[index])?;
                let mut new_cells = cells;
                new_cells[index] = replacement;
                self.write_cells(pgno, self.kind.interior(), &new_cells, rightmost)?;
                let predecessor_key = cell_key(self.kind, &predecessor, false, usable)?;
                // The predecessor's overflow chain now belongs to the
                // interior cell, so do not free it here.
                return self.delete_leaf_key(&predecessor_path, predecessor_key, false);
            }
            let child = if index < cells.len() {
                interior_child(&cells[index])?
            } else {
                rightmost.ok_or(Error::InvalidDatabase(
                    "interior page has no rightmost child",
                ))?
            };
            interior.push((pgno, index));
            pgno = child;
        }
    }

    /// Descends the rightmost path below `pgno`, returning the leaf path and
    /// its largest cell.
    ///
    /// `interior` already holds the ancestors of `pgno` (nearest last), so the
    /// returned path is complete all the way up to the root.
    fn rightmost_leaf_cell(
        &mut self,
        mut pgno: u32,
        mut interior: Vec<(u32, usize)>,
    ) -> Result<(LeafPath, Vec<u8>)> {
        loop {
            let (kind, cells, rightmost) = self.read_cells(pgno)?;
            if kind == self.kind.leaf() {
                let cell = cells
                    .last()
                    .ok_or(Error::InvalidDatabase("empty predecessor leaf"))?
                    .clone();
                return Ok((
                    LeafPath {
                        leaf: pgno,
                        interior,
                    },
                    cell,
                ));
            }
            if kind != self.kind.interior() {
                return Err(Error::InvalidDatabase("expected an interior page"));
            }
            let child = rightmost.ok_or(Error::InvalidDatabase(
                "interior page has no rightmost child",
            ))?;
            interior.push((pgno, cells.len()));
            pgno = child;
        }
    }

    /// Frees the overflow chain of an index interior cell's payload.
    fn free_index_interior_overflow(&mut self, cell: &[u8]) -> Result<()> {
        let payload = cell
            .get(4..)
            .ok_or(Error::InvalidDatabase("truncated interior cell"))?;
        free::free_index_leaf_overflow(self.pager, payload)
    }

    /// Removes `key` from the leaf at `path`.
    ///
    /// `free_removed` is false when the removed cell's overflow chain was
    /// moved into an interior cell instead of being freed.
    #[allow(clippy::too_many_lines)]
    fn delete_leaf_key(
        &mut self,
        path: &LeafPath,
        key: CellKey<'_>,
        free_removed: bool,
    ) -> Result<bool> {
        let (kind, mut cells, _) = self.read_cells(path.leaf)?;
        if kind != self.kind.leaf() {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }

        let usable = self.pager.header().usable_size();
        let low = lower_bound(
            self.pager,
            usable,
            self.kind,
            &self.key_info,
            &cells,
            key,
            false,
        )?;
        let Some(found) = cells.get(low) else {
            return Ok(false);
        };
        if compare_keys(
            self.pager,
            usable,
            &self.key_info,
            cell_key(self.kind, found, false, usable)?,
            key,
        )? != Ordering::Equal
        {
            return Ok(false);
        }

        let removed = cells.remove(low);
        if free_removed {
            self.free_cell_overflow(&removed)?;
        }

        if !cells.is_empty() {
            // A half-empty page wastes space: share its cells with a sibling,
            // or merge the pair when it fits on one page.
            if self.underfull(path.leaf, self.kind.leaf(), &cells)
                && self.try_rebalance_leaf(path, &cells)?
            {
                return Ok(true);
            }
            self.write_cells(path.leaf, self.kind.leaf(), &cells, None)?;
            return Ok(true);
        }
        if path.leaf == self.root {
            self.write_cells(path.leaf, self.kind.leaf(), &cells, None)?;
            return Ok(true);
        }

        // The leaf is empty: unlink it from its parent.
        let levels = &path.interior;
        let (parent, child_index) = *levels
            .last()
            .ok_or(Error::InvalidDatabase("empty leaf without a parent"))?;
        let (kind, mut cells, mut rightmost) = self.read_cells(parent)?;
        if kind != self.kind.interior() {
            return Err(Error::InvalidDatabase("expected an interior page"));
        }

        if self.kind == TreeKind::Index {
            // An index separator is a real entry: move it into a sibling
            // instead of dropping it.
            if child_index < cells.len() {
                let separator = cells[child_index].clone();
                let right = if child_index + 1 < cells.len() {
                    interior_child(&cells[child_index + 1])?
                } else {
                    rightmost.ok_or(Error::InvalidDatabase("missing rightmost child"))?
                };
                if !self.merge_separator_into_leaf(right, &separator, true)? {
                    // The sibling cannot absorb the separator. Keep the empty
                    // leaf in place and rebuild the index around it.
                    self.write_cells(path.leaf, self.kind.leaf(), &[] as &[&[u8]], None)?;
                    self.rebuild_index()?;
                    return Ok(true);
                }
                cells.remove(child_index);
            } else if !cells.is_empty() {
                let Some(separator) = cells.pop() else {
                    return Err(Error::InvalidDatabase("interior page lost all children"));
                };
                let left = interior_child(&separator)?;
                if !self.merge_separator_into_leaf(left, &separator, false)? {
                    self.write_cells(path.leaf, self.kind.leaf(), &[] as &[&[u8]], None)?;
                    self.rebuild_index()?;
                    return Ok(true);
                }
                rightmost = Some(left);
            } else {
                return Err(Error::InvalidDatabase("interior page lost all children"));
            }
        } else if child_index < cells.len() {
            cells.remove(child_index);
        } else if !cells.is_empty() {
            let Some(last) = cells.pop() else {
                return Err(Error::InvalidDatabase("interior page lost all children"));
            };
            rightmost = Some(interior_child(&last)?);
        } else {
            return Err(Error::InvalidDatabase("interior page lost all children"));
        }

        if !cells.is_empty() {
            self.write_cells(parent, self.kind.interior(), &cells, rightmost)?;
            self.pager.free_page(path.leaf)?;
            return Ok(true);
        }

        let survivor = rightmost.ok_or(Error::InvalidDatabase("interior page has no children"))?;
        if parent == self.root {
            // The root has a single child left: it becomes that child, keeping
            // the root page number stable.
            self.collapse_root(parent, survivor)?;
            self.pager.free_page(path.leaf)?;
            return Ok(true);
        }

        if self.kind == TreeKind::Index {
            // The parent has no separator left. Replacing it by its only
            // child in the grandparent would put that child one level too
            // high, so rebuild the index from its remaining entries instead.
            self.write_cells(parent, self.kind.interior(), &[] as &[&[u8]], Some(survivor))?;
            self.pager.free_page(path.leaf)?;
            self.rebuild_index()?;
            return Ok(true);
        }

        // The parent has no separator left. Splicing its only child into the
        // grandparent would leave the subtree one level too shallow, so
        // rebuild the table from its remaining rows instead.
        //
        // The emptied leaf still holds the deleted cell on disk (its overflow
        // chain was already released), so it must be unlinked before the
        // rebuild scans the tree: otherwise the rebuild would reinsert that
        // cell and resurrect a freed overflow chain.
        self.write_cells(parent, self.kind.interior(), &[] as &[&[u8]], Some(survivor))?;
        self.pager.free_page(path.leaf)?;
        self.rebuild_table()?;
        Ok(true)
    }

    /// Rebuilds a table tree from its remaining leaf cells.
    ///
    /// Used when a collapsed interior page cannot be removed without
    /// unbalancing the tree. Existing overflow chains are reused, because the
    /// raw leaf cells are reinserted unchanged.
    fn rebuild_table(&mut self) -> Result<()> {
        let mut entries = Vec::new();
        let mut pages = Vec::new();
        let mut seen = HashSet::new();
        let mut stack = vec![self.root];
        while let Some(pgno) = stack.pop() {
            // A page reached twice would be freed twice.
            if !seen.insert(pgno) {
                return Err(Error::InvalidDatabase("b-tree page is referenced twice"));
            }
            let (kind, cells, rightmost) = self.read_cells(pgno)?;
            pages.push(pgno);
            if kind == self.kind.leaf() {
                entries.extend(cells);
            } else if kind == self.kind.interior() {
                for cell in &cells {
                    stack.push(interior_child(cell)?);
                }
                if let Some(rightmost) = rightmost {
                    stack.push(rightmost);
                }
            } else {
                return Err(Error::InvalidDatabase("mismatched b-tree page kind"));
            }
        }

        for page in pages {
            if page != self.root {
                self.pager.free_page(page)?;
            }
        }
        self.write_cells(self.root, self.kind.leaf(), &[] as &[&[u8]], None)?;
        for entry in entries {
            self.insert_cell(entry)?;
        }
        Ok(())
    }

    /// Rebuilds an index tree from its remaining entries.
    ///
    /// Used when unlinking a leaf would leave an interior page without any
    /// separator: promoting its last child into the grandparent would move
    /// that child one level up and unbalance the tree. Reinserting every
    /// entry keeps all pages at their proper level. Existing overflow chains
    /// are reused, because the raw cells are reinserted unchanged.
    fn rebuild_index(&mut self) -> Result<()> {
        let mut entries = Vec::new();
        let mut pages = Vec::new();
        let mut seen = HashSet::new();
        let mut stack = vec![self.root];
        while let Some(pgno) = stack.pop() {
            // A page reached twice would be freed twice.
            if !seen.insert(pgno) {
                return Err(Error::InvalidDatabase("b-tree page is referenced twice"));
            }
            let (kind, cells, rightmost) = self.read_cells(pgno)?;
            pages.push(pgno);
            if kind == self.kind.leaf() {
                entries.extend(cells);
            } else if kind == self.kind.interior() {
                for cell in cells {
                    stack.push(interior_child(&cell)?);
                    // An interior index cell is a real entry in the leaf
                    // cell layout, after its 4-byte child pointer.
                    entries.push(
                        cell.get(4..)
                            .ok_or(Error::InvalidDatabase("truncated interior cell"))?
                            .to_vec(),
                    );
                }
                if let Some(rightmost) = rightmost {
                    stack.push(rightmost);
                }
            } else {
                return Err(Error::InvalidDatabase("mismatched b-tree page kind"));
            }
        }

        for page in pages {
            if page != self.root {
                self.pager.free_page(page)?;
            }
        }
        self.write_cells(self.root, self.kind.leaf(), &[] as &[&[u8]], None)?;
        for entry in entries {
            self.insert_cell(entry)?;
        }
        Ok(())
    }

    /// Moves an index interior separator entry into a sibling leaf.
    ///
    /// Returns false without writing anything when the sibling has no room.
    fn merge_separator_into_leaf(
        &mut self,
        leaf: u32,
        separator: &[u8],
        at_front: bool,
    ) -> Result<bool> {
        let (kind, mut cells, _) = self.read_cells(leaf)?;
        if kind != self.kind.leaf() {
            return Err(Error::InvalidDatabase("expected a leaf page"));
        }
        // Index interior and leaf cells share the same payload layout, so
        // the payload (with its overflow pointer) moves verbatim.
        let cell = separator
            .get(4..)
            .ok_or(Error::InvalidDatabase("truncated interior cell"))?
            .to_vec();
        if at_front {
            cells.insert(0, cell);
        } else {
            cells.push(cell);
        }
        if !self.fits(leaf, self.kind.leaf(), &cells) {
            return Ok(false);
        }
        self.write_cells(leaf, self.kind.leaf(), &cells, None)?;
        Ok(true)
    }

    /// Whether a page uses less than half of the usable space.
    fn underfull(&self, pgno: u32, kind: u8, cells: &[Vec<u8>]) -> bool {
        self.underfull_cells(pgno, kind, cells)
    }

    fn underfull_cells<T: AsRef<[u8]>>(&self, pgno: u32, kind: u8, cells: &[T]) -> bool {
        if pgno == self.root {
            return false;
        }
        let header_offset = if pgno == 1 { 100 } else { 0 };
        let header = if matches!(kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
            12
        } else {
            8
        };
        let content: usize = cells.iter().map(|cell| cell_space(cell.as_ref())).sum();
        let used = header_offset + header + cells.len() * 2 + content;
        used * 2 < self.pager.header().usable_size() as usize
    }

    /// Tries to make room by sharing cells with a sibling page instead of
    /// splitting, or by merging the pair when it fits on one page.
    ///
    /// Returns whether the pages were rewritten.
    fn try_rebalance_leaf(&mut self, path: &LeafPath, cells: &[Vec<u8>]) -> Result<bool> {
        let Some(&(parent, child_index)) = path.interior.last() else {
            return Ok(false);
        };
        let (parent_kind, parent_cells, parent_rightmost) = self.read_cells(parent)?;
        if parent_kind != self.kind.interior() {
            return Err(Error::InvalidDatabase("expected an interior page"));
        }
        let parent_rightmost = parent_rightmost.ok_or(Error::InvalidDatabase(
            "interior page without a rightmost child",
        ))?;
        let n = parent_cells.len();
        let child = |index: usize| -> Result<u32> {
            if index < n {
                interior_child(&parent_cells[index])
            } else {
                Ok(parent_rightmost)
            }
        };

        if child_index < n {
            let right = child(child_index + 1)?;
            let (kind, right_cells, _) = self.read_cells(right)?;
            if kind != self.kind.leaf() {
                return Err(Error::InvalidDatabase("expected a leaf page"));
            }
            if self.rebalance_leaf_pair(
                path.leaf,
                cells,
                right,
                &right_cells,
                parent,
                child_index,
                &parent_cells,
                parent_rightmost,
            )? {
                return Ok(true);
            }
        }
        if child_index > 0 {
            let left = child(child_index - 1)?;
            let (kind, left_cells, _) = self.read_cells(left)?;
            if kind != self.kind.leaf() {
                return Err(Error::InvalidDatabase("expected a leaf page"));
            }
            if self.rebalance_leaf_pair(
                left,
                &left_cells,
                path.leaf,
                cells,
                parent,
                child_index - 1,
                &parent_cells,
                parent_rightmost,
            )? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Merges or redistributes two adjacent leaf siblings.
    ///
    /// For an index tree the interior separator between them is a real entry,
    /// so it takes part in the redistribution. Writes nothing unless every
    /// affected page still fits.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn rebalance_leaf_pair(
        &mut self,
        left_page: u32,
        left_cells: &[Vec<u8>],
        right_page: u32,
        right_cells: &[Vec<u8>],
        parent: u32,
        separator_index: usize,
        parent_cells: &[Vec<u8>],
        parent_rightmost: u32,
    ) -> Result<bool> {
        let separator = parent_cells
            .get(separator_index)
            .ok_or(Error::InvalidDatabase("separator index out of range"))?;
        // Entries of the pair in key order. An index interior separator is a
        // real entry, while a table one is a redundant maximum rowid.
        let mut combined = left_cells.to_vec();
        if self.kind == TreeKind::Index {
            combined.push(
                separator
                    .get(4..)
                    .ok_or(Error::InvalidDatabase("truncated interior cell"))?
                    .to_vec(),
            );
        }
        combined.extend_from_slice(right_cells);
        if combined.is_empty() {
            return Ok(false);
        }

        // Everything fits on one page: keep the right page, drop the left one
        // and the separator. The parent pointer that used to name the right
        // page stays valid, and its key is still the subtree maximum.
        if self.fits(right_page, self.kind.leaf(), &combined)
            && (parent_cells.len() > 1 || parent == self.root)
        {
            self.write_cells(right_page, self.kind.leaf(), &combined, None)?;
            let mut new_parent = parent_cells.to_vec();
            new_parent.remove(separator_index);
            if new_parent.is_empty() {
                // The root lost its last separator: it becomes its only child.
                self.collapse_root(parent, right_page)?;
            } else {
                self.write_cells(
                    parent,
                    self.kind.interior(),
                    &new_parent,
                    Some(parent_rightmost),
                )?;
            }
            self.pager.free_page(left_page)?;
            return Ok(true);
        }

        // Otherwise balance the entries over the two pages, updating the
        // separator to the new boundary.
        let total: usize = combined.iter().map(|cell| cell_space(cell)).sum();
        let mut best: Option<(usize, usize, Vec<u8>)> = None;
        let mut best_cost = usize::MAX;
        let mut prefix = 0;
        if self.kind == TreeKind::Index {
            for index in 1..combined.len().saturating_sub(1) {
                prefix += cell_space(&combined[index - 1]);
                let left = &combined[..index];
                let right = &combined[index + 1..];
                if !self.fits(left_page, self.kind.leaf(), left)
                    || !self.fits(right_page, self.kind.leaf(), right)
                {
                    continue;
                }
                let left_bytes = prefix;
                let right_bytes = total - prefix - cell_space(&combined[index]);
                let cost = (8 + index * 2 + left_bytes)
                    .max(8 + (combined.len() - index - 1) * 2 + right_bytes);
                if cost < best_cost {
                    best_cost = cost;
                    let mut cell = left_page.to_be_bytes().to_vec();
                    cell.extend_from_slice(&combined[index]);
                    best = Some((index, index + 1, cell));
                }
            }
        } else {
            for index in 1..combined.len() {
                prefix += cell_space(&combined[index - 1]);
                let left = &combined[..index];
                let right = &combined[index..];
                if !self.fits(left_page, self.kind.leaf(), left)
                    || !self.fits(right_page, self.kind.leaf(), right)
                {
                    continue;
                }
                let cost = (8 + index * 2 + prefix)
                    .max(8 + (combined.len() - index) * 2 + (total - prefix));
                if cost < best_cost {
                    best_cost = cost;
                    let cell = self.separator_from_leaf(&combined[index - 1], left_page)?;
                    best = Some((index, index, cell));
                }
            }
        }
        let Some((left_end, right_start, separator_cell)) = best else {
            return Ok(false);
        };
        let left = &combined[..left_end];
        let right = &combined[right_start..];
        if left.is_empty() || right.is_empty() {
            return Ok(false);
        }
        let mut new_parent = parent_cells.to_vec();
        new_parent[separator_index] = separator_cell;
        if !self.fits(parent, self.kind.interior(), &new_parent) {
            return Ok(false);
        }

        self.write_cells(left_page, self.kind.leaf(), left, None)?;
        self.write_cells(right_page, self.kind.leaf(), right, None)?;
        self.write_cells(
            parent,
            self.kind.interior(),
            &new_parent,
            Some(parent_rightmost),
        )?;
        Ok(true)
    }

    /// Replaces an interior root by its only child.
    fn collapse_root(&mut self, root: u32, survivor: u32) -> Result<()> {
        let (kind, cells, rightmost) = self.read_cells(survivor)?;
        self.write_cells(root, kind, &cells, rightmost)?;
        self.pager.free_page(survivor)
    }

    fn find_leaf_for(&mut self, key: CellKey<'_>) -> Result<(LeafPath, Vec<u8>)> {
        let usable = self.pager.header().usable_size();
        let mut pgno = self.root;
        let mut interior = Vec::new();
        loop {
            let page = self.pager.read_page(pgno)?;
            let header = PageHeader::parse(&page, pgno)?;
            if header.kind == self.kind.leaf() {
                return Ok((
                    LeafPath {
                        leaf: pgno,
                        interior,
                    },
                    page,
                ));
            }
            if header.kind != self.kind.interior() {
                return Err(Error::InvalidDatabase("mismatched b-tree page kind"));
            }
            let mut child = read_be_u32(&page, header.header_offset + 8)?;
            let mut chosen = header.n_cells;
            for index in 0..header.n_cells {
                let pointer = header.cell_pointer(&page, index)?;
                let cell = page
                    .get(pointer..)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?;
                if compare_keys(
                    self.pager,
                    usable,
                    &self.key_info,
                    key,
                    cell_key(self.kind, cell, true, usable)?,
                )? != Ordering::Greater
                {
                    child = read_be_u32(&page, pointer)?;
                    chosen = index;
                    break;
                }
            }
            interior.push((pgno, chosen));
            pgno = child;
        }
    }

    /// Descends to the rightmost leaf, recording each parent and the index
    /// of the child taken (`n_cells` for the rightmost child).
    fn find_rightmost_leaf(&mut self) -> Result<(LeafPath, Vec<u8>)> {
        let mut pgno = self.root;
        let mut interior = Vec::new();
        loop {
            let page = self.pager.read_page(pgno)?;
            let header = PageHeader::parse(&page, pgno)?;
            if header.kind == self.kind.leaf() {
                return Ok((
                    LeafPath {
                        leaf: pgno,
                        interior,
                    },
                    page,
                ));
            }
            if header.kind != self.kind.interior() {
                return Err(Error::InvalidDatabase("mismatched b-tree page kind"));
            }
            let rightmost = read_be_u32(&page, header.header_offset + 8)?;
            interior.push((pgno, header.n_cells));
            pgno = rightmost;
        }
    }

    fn read_cells(&mut self, pgno: u32) -> Result<(u8, Vec<Vec<u8>>, Option<u32>)> {
        let page = self.pager.read_page(pgno)?;
        let header = PageHeader::parse(&page, pgno)?;
        let usable = self.pager.header().usable_size();
        let interior = matches!(header.kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX);
        let mut cells = Vec::with_capacity(header.n_cells);
        for index in 0..header.n_cells {
            let pointer = header.cell_pointer(&page, index)?;
            let len = cell_len(
                self.kind,
                page.get(pointer..)
                    .ok_or(Error::InvalidDatabase("cell out of range"))?,
                interior,
                usable,
            )?;
            let end = pointer
                .checked_add(len)
                .ok_or(Error::InvalidDatabase("cell too large"))?;
            let cell = page
                .get(pointer..end)
                .ok_or(Error::InvalidDatabase("cell out of range"))?;
            cells.push(cell.to_vec());
        }
        let rightmost = if interior {
            Some(read_be_u32(&page, header.header_offset + 8)?)
        } else {
            None
        };
        Ok((header.kind, cells, rightmost))
    }

    fn fits<T: AsRef<[u8]>>(&self, pgno: u32, kind: u8, cells: &[T]) -> bool {
        let header_offset = if pgno == 1 { 100 } else { 0 };
        self.fits_cells(header_offset, kind, cells)
    }

    fn fits_cells<T: AsRef<[u8]>>(&self, header_offset: usize, kind: u8, cells: &[T]) -> bool {
        let header_size = if matches!(kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX) {
            12
        } else {
            8
        };
        let content: usize = cells.iter().map(|cell| cell_space(cell.as_ref())).sum();
        header_offset + header_size + cells.len() * 2 + content
            <= self.pager.header().usable_size() as usize
    }

    fn write_cells<T: AsRef<[u8]>>(
        &mut self,
        pgno: u32,
        kind: u8,
        cells: &[T],
        rightmost: Option<u32>,
    ) -> Result<()> {
        self.write_cells_impl(pgno, kind, cells, rightmost)
    }

    fn write_cells_impl<T: AsRef<[u8]>>(
        &mut self,
        pgno: u32,
        kind: u8,
        cells: &[T],
        rightmost: Option<u32>,
    ) -> Result<()> {
        let mut page = self.rebuild_page_image_from(pgno, kind, cells, rightmost, None)?;
        self.pager.write_page_swap(pgno, &mut page)
    }

    fn rebuild_page_image<T: AsRef<[u8]>>(
        &mut self,
        pgno: u32,
        kind: u8,
        cells: &[T],
        rightmost: Option<u32>,
    ) -> Result<Vec<u8>> {
        self.rebuild_page_image_from(pgno, kind, cells, rightmost, None)
    }

    fn rebuild_page_image_from<T: AsRef<[u8]>>(
        &mut self,
        pgno: u32,
        kind: u8,
        cells: &[T],
        rightmost: Option<u32>,
        source: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        let page_size = self.pager.header().page_size as usize;
        let usable = self.pager.header().usable_size() as usize;
        let header_offset = if pgno == 1 { 100 } else { 0 };
        let interior = matches!(kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX);
        let header_size = if interior { 12 } else { 8 };
        let content: usize = cells.iter().map(|cell| cell_space(cell.as_ref())).sum();
        if header_offset + header_size + cells.len() * 2 + content > usable {
            return Err(Error::InvalidDatabase("b-tree page overflow"));
        }

        let mut page = if header_offset == 0 && usable == page_size {
            vec![0u8; page_size]
        } else {
            // Preserve the page-1 database header and any reserved tail.
            let owned;
            let existing: &[u8] = if let Some(src) = source {
                src
            } else {
                owned = self.pager.read_page(pgno)?;
                &owned
            };
            let mut page = vec![0u8; page_size];
            page[..header_offset].copy_from_slice(&existing[..header_offset]);
            if usable < page_size {
                page[usable..].copy_from_slice(&existing[usable..]);
            }
            page
        };
        page[header_offset] = kind;
        page[header_offset + 3..header_offset + 5]
            .copy_from_slice(&(cells.len() as u16).to_be_bytes());
        let content_start = usable - content;
        let encoded_start = if content_start == 65536 {
            0
        } else {
            content_start as u16
        };
        page[header_offset + 5..header_offset + 7].copy_from_slice(&encoded_start.to_be_bytes());
        if interior {
            page[header_offset + 8..header_offset + 12]
                .copy_from_slice(&rightmost.unwrap_or(0).to_be_bytes());
        }

        let mut offset = usable;
        for (index, cell) in cells.iter().enumerate() {
            let cell = cell.as_ref();
            // SQLite never lets a cell be shorter than four bytes, so pad
            // tiny cells; the extra byte stays zero.
            offset -= cell_space(cell);
            page[offset..offset + cell.len()].copy_from_slice(cell);
            let pointer = u16::try_from(offset)
                .map_err(|_| Error::InvalidDatabase("cell offset does not fit in u16"))?;
            let pointer_offset = header_offset + header_size + index * 2;
            page[pointer_offset..pointer_offset + 2].copy_from_slice(&pointer.to_be_bytes());
        }

        Ok(page)
    }

    fn build_leaf_cell(&mut self, rowid: Option<i64>, payload: &[u8]) -> Result<Vec<u8>> {
        let usable = self.pager.header().usable_size();
        let local = match self.kind {
            TreeKind::Table => local_payload_size(usable, payload.len()),
            TreeKind::Index => index_local_payload_size(usable, payload.len()),
        };
        let mut cell = Vec::with_capacity(local + 20);
        cell.extend(varint::encode(payload.len() as u64));
        if let Some(rowid) = rowid {
            cell.extend(varint::encode(rowid.cast_unsigned()));
        }
        cell.extend_from_slice(&payload[..local]);
        if local < payload.len() {
            let first_overflow = self.write_overflow(&payload[local..])?;
            cell.extend_from_slice(&first_overflow.to_be_bytes());
        }
        Ok(cell)
    }

    /// Writes a chain of overflow pages and returns the first page number.
    fn write_overflow(&mut self, rest: &[u8]) -> Result<u32> {
        let page_size = self.pager.header().page_size as usize;
        let per_page = self.pager.header().usable_size() as usize - 4;
        let chunks = rest.chunks(per_page).collect::<Vec<_>>();

        let mut pages = Vec::with_capacity(chunks.len());
        for _ in &chunks {
            pages.push(self.pager.allocate_page()?);
        }

        for (index, chunk) in chunks.iter().enumerate() {
            let next = pages.get(index + 1).copied().unwrap_or(0);
            let mut page = vec![0u8; page_size];
            page[0..4].copy_from_slice(&next.to_be_bytes());
            page[4..4 + chunk.len()].copy_from_slice(chunk);
            self.pager.write_page_swap(pages[index], &mut page)?;
        }

        pages
            .first()
            .copied()
            .ok_or(Error::InvalidDatabase("empty overflow chain"))
    }

    fn free_cell_overflow(&mut self, cell: &[u8]) -> Result<()> {
        match self.kind {
            TreeKind::Table => free::free_table_leaf_overflow(self.pager, cell),
            TreeKind::Index => free::free_index_leaf_overflow(self.pager, cell),
        }
    }

    /// Builds the interior separator for a split leaf.
    fn separator_from_leaf(&self, cell: &[u8], left_page: u32) -> Result<Vec<u8>> {
        let mut separator = left_page.to_be_bytes().to_vec();
        match self.kind {
            TreeKind::Table => {
                let (_, offset) = varint::read(cell)?;
                let (rowid, _) = varint::read(
                    cell.get(offset..)
                        .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
                )?;
                separator.extend(varint::encode(rowid));
            }
            TreeKind::Index => {
                let (_, len) = varint::read(cell)?;
                separator.extend_from_slice(
                    cell.get(len..)
                        .ok_or(Error::InvalidDatabase("truncated leaf cell"))?,
                );
            }
        }
        Ok(separator)
    }

    /// Chooses how the cells of a full page are distributed over pages.
    ///
    /// Returns the cell range of each page and, for pages that promote a cell
    /// into their parent (index leaves and interior pages), the index of each
    /// promoted cell. A balanced two-way split is preferred; when the cells
    /// are too large for that, greedy packing uses as many pages as needed.
    fn plan_split<T: AsRef<[u8]>>(&self, cells: &[T], kind: u8, header_offset: usize) -> Result<SplitPlan> {
        let promoting = kind != PAGE_LEAF_TABLE;
        let len = cells.len();
        let mid = split_point(cells, kind, header_offset);
        if promoting {
            if mid >= 2 && mid < len {
                let promoted = mid - 1;
                if self.fits_cells(header_offset, kind, &cells[..promoted])
                    && self.fits_cells(header_offset, kind, &cells[mid..])
                {
                    return Ok(SplitPlan {
                        groups: vec![(0, promoted), (mid, len)],
                        promoted: vec![promoted],
                    });
                }
            }
        } else if mid > 0
            && mid < len
            && self.fits_cells(header_offset, kind, &cells[..mid])
            && self.fits_cells(header_offset, kind, &cells[mid..])
        {
            return Ok(SplitPlan {
                groups: vec![(0, mid), (mid, len)],
                promoted: Vec::new(),
            });
        }

        // Greedy packing: fill each page as far as it goes.
        let mut groups = Vec::new();
        let mut promoted = Vec::new();
        let mut start = 0;
        loop {
            if start >= len {
                // The last cell was promoted, so the final page is empty.
                groups.push((start, start));
                break;
            }
            let mut end = start;
            while end < len && self.fits_cells(header_offset, kind, &cells[start..=end]) {
                end += 1;
            }
            if end == start {
                return Err(Error::InvalidDatabase("a cell does not fit in a page"));
            }
            if end == len {
                groups.push((start, end));
                break;
            }
            if !promoting {
                groups.push((start, end));
                start = end;
                continue;
            }
            // Promote the first cell that does not fit, keeping the final
            // page non-empty when there is a choice.
            let mut promote = end;
            if promote + 1 == len && promote > start + 1 {
                promote -= 1;
            }
            groups.push((start, promote));
            promoted.push(promote);
            start = promote + 1;
        }
        Ok(SplitPlan { groups, promoted })
    }

    /// Chooses a rightmost-append split: keep the left page full and place only
    /// the trailing new cell(s) on the right page.
    ///
    /// This preserves high fill factor for monotonic inserts (bulk append) and
    /// avoids repeatedly rebalancing/splitting half-full rightmost pages.
    fn plan_append_split<T: AsRef<[u8]>>(
        &self,
        cells: &[T],
        kind: u8,
        header_offset: usize,
    ) -> Result<SplitPlan> {
        let promoting = kind != PAGE_LEAF_TABLE;
        let len = cells.len();
        if promoting {
            // Interior/index-leaf: promote the previous last cell so the new
            // rightmost cell is the only entry on the right side.
            if len >= 3 {
                let promoted = len - 2;
                let right_start = len - 1;
                if self.fits_cells(header_offset, kind, &cells[..promoted])
                    && self.fits_cells(header_offset, kind, &cells[right_start..])
                {
                    return Ok(SplitPlan {
                        groups: vec![(0, promoted), (right_start, len)],
                        promoted: vec![promoted],
                    });
                }
            }
        } else if len >= 2 {
            // Table leaf: keep existing cells on the left, append only the new
            // last cell to a fresh rightmost leaf.
            let mid = len - 1;
            if self.fits_cells(header_offset, kind, &cells[..mid])
                && self.fits_cells(header_offset, kind, &cells[mid..])
            {
                return Ok(SplitPlan {
                    groups: vec![(0, mid), (mid, len)],
                    promoted: Vec::new(),
                });
            }
        }
        self.plan_split(cells, kind, header_offset)
    }

    /// Splits a full page. A root split finishes the operation in place.
    fn split_page<T: AsRef<[u8]>>(
        &mut self,
        pgno: u32,
        kind: u8,
        cells: &[T],
        rightmost: Option<u32>,
    ) -> Result<Option<Split>> {
        self.split_page_impl(pgno, kind, cells, rightmost, false)
    }

    /// Splits a full rightmost page during sequential append.
    fn split_page_append<T: AsRef<[u8]>>(
        &mut self,
        pgno: u32,
        kind: u8,
        cells: &[T],
        rightmost: Option<u32>,
    ) -> Result<Option<Split>> {
        self.split_page_impl(pgno, kind, cells, rightmost, true)
    }

    fn split_page_impl<T: AsRef<[u8]>>(
        &mut self,
        pgno: u32,
        kind: u8,
        cells: &[T],
        rightmost: Option<u32>,
        append: bool,
    ) -> Result<Option<Split>> {
        if pgno == self.root {
            self.split_root_impl(pgno, kind, cells, rightmost, append)?;
            return Ok(None);
        }

        let header_offset = if pgno == 1 { 100 } else { 0 };
        let SplitPlan { groups, promoted } = if append {
            self.plan_append_split(cells, kind, header_offset)?
        } else {
            self.plan_split(cells, kind, header_offset)?
        };
        let interior = matches!(kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX);
        let promoting = kind != PAGE_LEAF_TABLE;

        let mut pages = Vec::with_capacity(groups.len());
        pages.push(pgno);
        for _ in 1..groups.len() {
            pages.push(self.pager.allocate_page()?);
        }

        let mut rights = Vec::with_capacity(groups.len() - 1);
        let mut group_rightmost = vec![None; groups.len()];
        for index in 1..groups.len() {
            let separator = if interior {
                let cell = cells[promoted[index - 1]].as_ref();
                group_rightmost[index - 1] = Some(interior_child(cell)?);
                let mut separator = cell.to_vec();
                separator[0..4].copy_from_slice(&pages[index - 1].to_be_bytes());
                separator
            } else if promoting {
                // Index leaf: the promoted entry leaves the leaf for the parent.
                let mut separator = pages[index - 1].to_be_bytes().to_vec();
                separator.extend_from_slice(cells[promoted[index - 1]].as_ref());
                separator
            } else {
                let last = groups[index - 1].1 - 1;
                self.separator_from_leaf(cells[last].as_ref(), pages[index - 1])?
            };
            rights.push((pages[index], separator));
        }
        if interior {
            group_rightmost[groups.len() - 1] = rightmost;
        }
        for (index, &(start, end)) in groups.iter().enumerate() {
            self.write_cells(
                pages[index],
                kind,
                &cells[start..end],
                group_rightmost[index],
            )?;
        }
        Ok(Some(Split { rights }))
    }

    fn split_root<T: AsRef<[u8]>>(
        &mut self,
        root: u32,
        kind: u8,
        cells: &[T],
        rightmost: Option<u32>,
    ) -> Result<()> {
        self.split_root_impl(root, kind, cells, rightmost, false)
    }

    fn split_root_impl<T: AsRef<[u8]>>(
        &mut self,
        root: u32,
        kind: u8,
        cells: &[T],
        rightmost: Option<u32>,
        append: bool,
    ) -> Result<()> {
        // Every group is written to a freshly allocated page, never to page 1,
        // so the 100-byte database header does not reduce their capacity.
        let header_offset = 0;
        let SplitPlan { groups, promoted } = if append {
            self.plan_append_split(cells, kind, header_offset)?
        } else {
            self.plan_split(cells, kind, header_offset)?
        };
        let interior = matches!(kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX);
        let promoting = kind != PAGE_LEAF_TABLE;

        let mut pages = Vec::with_capacity(groups.len());
        for _ in &groups {
            pages.push(self.pager.allocate_page()?);
        }

        let mut separators = Vec::with_capacity(groups.len() - 1);
        let mut group_rightmost = vec![None; groups.len()];
        for index in 1..groups.len() {
            let separator = if interior {
                let cell = cells[promoted[index - 1]].as_ref();
                group_rightmost[index - 1] = Some(interior_child(cell)?);
                let mut separator = cell.to_vec();
                separator[0..4].copy_from_slice(&pages[index - 1].to_be_bytes());
                separator
            } else if promoting {
                let mut separator = pages[index - 1].to_be_bytes().to_vec();
                separator.extend_from_slice(cells[promoted[index - 1]].as_ref());
                separator
            } else {
                let last = groups[index - 1].1 - 1;
                self.separator_from_leaf(cells[last].as_ref(), pages[index - 1])?
            };
            separators.push(separator);
        }
        if interior {
            group_rightmost[groups.len() - 1] = rightmost;
        }
        for (index, &(start, end)) in groups.iter().enumerate() {
            self.write_cells(
                pages[index],
                kind,
                &cells[start..end],
                group_rightmost[index],
            )?;
        }
        let last = pages
            .last()
            .copied()
            .ok_or(Error::InvalidDatabase("a split has no pages"))?;
        self.write_cells(root, self.kind.interior(), &separators, Some(last))
    }
}

/// Allocates a page and initializes it as an empty b-tree of `kind`.
pub fn create_empty_tree(pager: &mut Pager, kind: TreeKind) -> Result<u32> {
    let pgno = pager.allocate_page()?;
    let mut writer = BtreeWriter {
        pager,
        root: pgno,
        kind,
        key_info: KeyInfo::empty(),
    };
    writer.write_cells(pgno, kind.leaf(), &[] as &[&[u8]], None)?;
    Ok(pgno)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use crate::storage::btree::TableCursor;

    use super::*;

    fn temp_pager(name: &str, page_size: u32) -> (PathBuf, Pager) {
        let dir = std::env::temp_dir().join(format!(
            "rusty-btree-write-unit-{}-{name}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.db");
        let _ = fs::remove_file(&db);
        let pager = Pager::open_or_create_with(&db, page_size, 0).unwrap();
        (dir, pager)
    }

    #[test]
    fn cell_space_has_a_four_byte_minimum() {
        assert_eq!(cell_space(&[]), 4);
        assert_eq!(cell_space(&[1, 2]), 4);
        assert_eq!(cell_space(&[1, 2, 3, 4]), 4);
        assert_eq!(cell_space(&[0; 5]), 5);
    }

    #[test]
    fn leaf_update_batch_defers_dirty_page_writes_and_flushes_before_fallback() {
        let dir = std::env::current_dir()
            .unwrap()
            .join(format!(".leaf-update-unit-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let db = dir.join("test.db");
        let mut pager = Pager::open_or_create_with(&db, 512, 0).unwrap();
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            for rowid in -3..=3 {
                writer.insert_row(rowid, &[1; 10]).unwrap();
            }
        }
        let mut batch = UpdateLeafBatch::default();
        for rowid in -3..=2 {
            assert!(
                BtreeWriter::table(&mut pager, root)
                    .update_row_in_leaf_batch(rowid, &[2; 10], &mut batch)
                    .unwrap()
            );
        }
        // Even an already-dirty page is not mutated through the pager per row.
        let mut cursor = TableCursor::new(&mut pager, root).unwrap();
        assert_eq!(cursor.next_row().unwrap().unwrap().1, vec![1; 10]);
        drop(cursor);
        assert!(
            !BtreeWriter::table(&mut pager, root)
                .update_row_in_leaf_batch(3, &[3; 11], &mut batch)
                .unwrap()
        );
        assert!(batch.leaf.is_none());
        assert!(!batch.dirty);
        let mut cursor = TableCursor::new(&mut pager, root).unwrap();
        for rowid in -3..=3 {
            let expected = if rowid == 3 {
                vec![1; 10]
            } else {
                vec![2; 10]
            };
            assert_eq!(cursor.next_row().unwrap().unwrap(), (rowid, expected));
        }
        drop(cursor);
        assert!(
            BtreeWriter::table(&mut pager, root)
                .update_row_in_leaf_batch(3, &[4; 10], &mut batch)
                .unwrap()
        );
        assert!(
            !BtreeWriter::table(&mut pager, root)
                .update_row_in_leaf_batch(4, &[4; 10], &mut batch)
                .unwrap()
        );
        assert!(batch.leaf.is_none());
        let mut cursor = TableCursor::seek(&mut pager, root, 3).unwrap();
        assert_eq!(cursor.next_row().unwrap().unwrap(), (3, vec![4; 10]));
        drop(cursor);
        drop(pager);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn operations_of_the_wrong_tree_kind_are_rejected() {
        let (dir, mut pager) = temp_pager("wrong-kind", 4096);
        let table_root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        let index_root = create_empty_tree(&mut pager, TreeKind::Index).unwrap();

        let mut table = BtreeWriter::table(&mut pager, table_root);
        assert!(matches!(
            table.insert_entry(&[1]),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            table.delete_entry(&[1]),
            Err(Error::Unsupported(_))
        ));
        let mut index = BtreeWriter::index(&mut pager, index_root);
        assert!(matches!(
            index.insert_row(1, &[1]),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(index.delete_row(1), Err(Error::Unsupported(_))));

        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn root_split_on_page_one_keeps_the_database_header() {
        let (dir, mut pager) = temp_pager("page-one-root", 512);
        let header = pager.read_page(1).unwrap()[..100].to_vec();
        let rows: Vec<(i64, Vec<u8>)> = (1..=200)
            .map(|rowid| (rowid, vec![u8::try_from(rowid % 251).unwrap(); 20]))
            .collect();
        {
            let mut writer = BtreeWriter::table(&mut pager, 1);
            for (rowid, payload) in &rows {
                writer.insert_row(*rowid, payload).unwrap();
            }
        }
        // The database header is not b-tree cell content.
        assert_eq!(pager.read_page(1).unwrap()[..100], header);

        let mut seen = Vec::new();
        {
            let mut cursor = TableCursor::new(&mut pager, 1).unwrap();
            while let Some(row) = cursor.next_row() {
                seen.push(row.unwrap());
            }
        }
        assert_eq!(seen, rows);

        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tiny_cells_keep_sqlite_four_byte_spacing() {
        let (dir, mut pager) = temp_pager("tiny-cells", 512);
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            for rowid in 1..=40 {
                writer.insert_row(rowid, &[0x2a]).unwrap();
            }
        }

        let usable = pager.header().usable_size();
        let mut stack = vec![root];
        while let Some(pgno) = stack.pop() {
            let page = pager.read_page(pgno).unwrap();
            let header = PageHeader::parse(&page, pgno).unwrap();
            header.validate(&page, usable).unwrap();
            let interior = matches!(header.kind, PAGE_INTERIOR_TABLE | PAGE_INTERIOR_INDEX);
            let mut spans = Vec::new();
            for index in 0..header.n_cells {
                let pointer = header.cell_pointer(&page, index).unwrap();
                let cell = &page[pointer..];
                let len = cell_len(TreeKind::Table, cell, interior, usable).unwrap();
                spans.push((pointer, pointer + cell_space(&cell[..len])));
                if interior {
                    stack.push(interior_child(cell).unwrap());
                }
            }
            if interior {
                stack.push(read_be_u32(&page, header.header_offset + 8).unwrap());
            }
            spans.sort_unstable();
            for pair in spans.windows(2) {
                assert!(
                    pair[0].1 <= pair[1].0,
                    "page {pgno}: cell ending at {} overlaps the cell at {}",
                    pair[0].1,
                    pair[1].0
                );
            }
        }

        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }
}
