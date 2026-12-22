//! B-tree page traversal for table and index pages.
//!
//! SQLite stores tables in B-trees whose leaves hold records in rowid
//! order and whose interior pages hold keys and child page pointers.
//! Index B-trees hold records without a separate rowid.
//! See <https://sqlite.org/fileformat2.html#b_tree_pages>.

use std::{cmp::Ordering, collections::HashSet};

use crate::{
    error::{Error, Result},
    storage::{keyinfo::KeyInfo, pager::Pager, record, varint},
};

/// Interior index b-tree page.
pub const PAGE_INTERIOR_INDEX: u8 = 0x02;
/// Interior table b-tree page.
pub const PAGE_INTERIOR_TABLE: u8 = 0x05;
/// Leaf index b-tree page.
pub const PAGE_LEAF_INDEX: u8 = 0x0a;
/// Leaf table b-tree page.
pub const PAGE_LEAF_TABLE: u8 = 0x0d;

pub(crate) fn read_be_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or(Error::InvalidDatabase("truncated u16"))?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

pub(crate) fn read_be_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or(Error::InvalidDatabase("truncated u32"))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// The 8- or 12-byte header at the start of a b-tree page.
#[derive(Debug, Clone, Copy)]
pub struct PageHeader {
    /// Page type, one of the `PAGE_*` constants.
    pub kind: u8,
    /// Number of cells on the page.
    pub n_cells: usize,
    /// Offset of the header within the page (100 on page 1).
    pub header_offset: usize,
}

impl PageHeader {
    pub(crate) fn parse(page: &[u8], pgno: u32) -> Result<Self> {
        let header_offset = if pgno == 1 { 100 } else { 0 };
        let kind = *page
            .get(header_offset)
            .ok_or(Error::InvalidDatabase("page too small for b-tree header"))?;
        let n_cells = usize::from(read_be_u16(page, header_offset + 3)?);
        Ok(Self {
            kind,
            n_cells,
            header_offset,
        })
    }

    pub(crate) fn cell_pointer(self, page: &[u8], index: usize) -> Result<usize> {
        if index >= self.n_cells {
            return Err(Error::InvalidDatabase("cell index out of range"));
        }
        let header_size = if matches!(self.kind, PAGE_INTERIOR_INDEX | PAGE_INTERIOR_TABLE) {
            12
        } else {
            8
        };
        let offset = self.header_offset + header_size + index * 2;
        let pointer = usize::from(read_be_u16(page, offset)?);
        if pointer >= page.len() {
            return Err(Error::InvalidDatabase("cell pointer out of range"));
        }
        Ok(pointer)
    }
}

/// Child page number at `index` (0 through `n_cells`) of an interior page.
fn child_at(page: &[u8], header: PageHeader, index: usize) -> Result<u32> {
    match index.cmp(&header.n_cells) {
        Ordering::Less => {
            let cell = header.cell_pointer(page, index)?;
            read_be_u32(page, cell)
        }
        Ordering::Equal => read_be_u32(page, header.header_offset + 8),
        Ordering::Greater => Err(Error::InvalidDatabase("child index out of range")),
    }
}

/// Number of payload bytes stored directly in the cell (the rest spills
/// to overflow pages), for table leaf cells.
pub(crate) fn local_payload_size(usable: u32, payload_len: usize) -> usize {
    let usable = usable as usize;
    let max_local = usable - 35;
    if payload_len <= max_local {
        return payload_len;
    }
    let min_local = ((usable - 12) * 32 / 255) - 23;
    let surplus = min_local + ((payload_len - min_local) % (usable - 4));
    if surplus <= max_local {
        surplus
    } else {
        min_local
    }
}

/// Like [`local_payload_size`], for index page cells.
pub(crate) fn index_local_payload_size(usable: u32, payload_len: usize) -> usize {
    let usable = usable as usize;
    let max_local = ((usable - 12) * 64 / 255) - 23;
    if payload_len <= max_local {
        return payload_len;
    }
    let min_local = ((usable - 12) * 32 / 255) - 23;
    let surplus = min_local + ((payload_len - min_local) % (usable - 4));
    if surplus <= max_local {
        surplus
    } else {
        min_local
    }
}

/// Reassembles a payload from a local prefix and the rest of its overflow
/// chain, starting at page `next` (0 when there is no overflow).
pub(crate) fn assemble_overflow(
    pager: &mut Pager,
    usable: u32,
    local: &[u8],
    mut next: u32,
    payload_len: usize,
) -> Result<Vec<u8>> {
    if local.len() > payload_len {
        return Err(Error::InvalidDatabase("local payload longer than payload"));
    }
    // A payload cannot hold more bytes than every page of the database could
    // store in overflow; reject absurd lengths before growing the buffer.
    let per_page = u64::from(usable.saturating_sub(4));
    let max_payload = u64::from(pager.db_size_pages()).saturating_mul(per_page);
    match u64::try_from(payload_len) {
        Ok(len) if len <= max_payload => {}
        _ => {
            return Err(Error::InvalidDatabase(
                "payload length exceeds the database",
            ));
        }
    }
    let mut payload = Vec::with_capacity(payload_len);
    payload.extend_from_slice(local);
    // Only allocate the cycle-detection set when there is overflow to walk.
    let mut visited: Option<HashSet<u32>> = None;
    while payload.len() < payload_len {
        if next == 0 {
            return Err(Error::InvalidDatabase(
                "overflow chain shorter than payload",
            ));
        }
        if !visited.get_or_insert_with(HashSet::new).insert(next) {
            return Err(Error::InvalidDatabase("overflow chain contains a cycle"));
        }
        let page = pager.read_page(next)?;
        next = read_be_u32(&page, 0)?;
        let available = usable as usize - 4;
        let take = (payload_len - payload.len()).min(available);
        payload.extend_from_slice(&page[4..4 + take]);
    }
    Ok(payload)
}

/// Reassembles a payload from its local part plus any overflow pages.
fn assemble_payload(
    pager: &mut Pager,
    usable: u32,
    data: &[u8],
    payload_len: usize,
    local: usize,
) -> Result<Vec<u8>> {
    if local > data.len() {
        return Err(Error::InvalidDatabase("truncated local payload"));
    }
    let next = if local < payload_len {
        read_be_u32(data, local)?
    } else {
        0
    };
    assemble_overflow(pager, usable, &data[..local], next, payload_len)
}

/// Reads a table leaf cell: payload length, rowid and record payload.
fn read_table_leaf_cell(pager: &mut Pager, usable: u32, cell: &[u8]) -> Result<(i64, Vec<u8>)> {
    let (payload_len, len_len) = varint::read(cell)?;
    let (rowid, rowid_len) = varint::read(&cell[len_len..])?;
    let payload_len =
        usize::try_from(payload_len).map_err(|_| Error::InvalidDatabase("payload too large"))?;
    let data = cell
        .get(len_len + rowid_len..)
        .ok_or(Error::InvalidDatabase("truncated cell"))?;
    let local = local_payload_size(usable, payload_len);
    let payload = assemble_payload(pager, usable, data, payload_len, local)?;
    Ok((rowid.cast_signed(), payload))
}

/// Reads an index leaf cell: payload length and record payload.
fn read_index_leaf_cell(pager: &mut Pager, usable: u32, cell: &[u8]) -> Result<Vec<u8>> {
    let (payload_len, len_len) = varint::read(cell)?;
    let payload_len =
        usize::try_from(payload_len).map_err(|_| Error::InvalidDatabase("payload too large"))?;
    let data = cell
        .get(len_len..)
        .ok_or(Error::InvalidDatabase("truncated cell"))?;
    let local = index_local_payload_size(usable, payload_len);
    assemble_payload(pager, usable, data, payload_len, local)
}

/// Reads an index interior cell: a 4-byte child pointer followed by the
/// same payload encoding as a leaf cell. Unlike table interior cells, these
/// carry real index entries.
fn read_index_interior_cell(pager: &mut Pager, usable: u32, cell: &[u8]) -> Result<Vec<u8>> {
    let rest = cell
        .get(4..)
        .ok_or(Error::InvalidDatabase("truncated interior cell"))?;
    let (payload_len, len_len) = varint::read(rest)?;
    let payload_len =
        usize::try_from(payload_len).map_err(|_| Error::InvalidDatabase("payload too large"))?;
    let data = rest
        .get(len_len..)
        .ok_or(Error::InvalidDatabase("truncated cell"))?;
    let local = index_local_payload_size(usable, payload_len);
    assemble_payload(pager, usable, data, payload_len, local)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CursorKind {
    Table,
    Index,
}

impl CursorKind {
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

/// A search target during descent.
enum Probe<'a> {
    Rowid(i64),
    Record(&'a [record::Value]),
}

enum Frame {
    Interior {
        page: Vec<u8>,
        header: PageHeader,
        next: usize,
    },
    Leaf {
        page: Vec<u8>,
        header: PageHeader,
        cell: usize,
    },
}

/// What the cursor should do next after inspecting the top frame.
enum Step {
    /// Nothing to do for this frame; fall through to the generic handling.
    None,
    /// Descend into a child page.
    Descend(u32),
    /// Emit an interior index entry.
    Emit(Vec<u8>),
    /// The frame is exhausted.
    Pop,
}

struct Cursor<'p> {
    pager: &'p mut Pager,
    stack: Vec<Frame>,
    kind: CursorKind,
}

impl<'p> Cursor<'p> {
    fn new(pager: &'p mut Pager, root: u32, kind: CursorKind) -> Result<Self> {
        let mut cursor = Self {
            pager,
            stack: Vec::new(),
            kind,
        };
        cursor.descend(root)?;
        Ok(cursor)
    }

    fn seek(
        pager: &'p mut Pager,
        root: u32,
        kind: CursorKind,
        probe: &Probe<'_>,
        key_info: &KeyInfo,
    ) -> Result<Self> {
        let mut cursor = Self {
            pager,
            stack: Vec::new(),
            kind,
        };
        cursor.descend_seek(root, probe, key_info)?;
        Ok(cursor)
    }

    fn next_cell(&mut self) -> Option<Result<(Option<i64>, Vec<u8>)>> {
        loop {
            if self.kind == CursorKind::Index {
                // Index interior pages hold real entries between their
                // children, so walk them as child0, cell0, child1, ...
                let step =
                    if let Some(Frame::Interior { page, header, next }) = self.stack.last_mut() {
                        if *next % 2 == 0 {
                            let child_index = *next / 2;
                            if child_index <= header.n_cells {
                                match child_at(page, *header, child_index) {
                                    Ok(child) => {
                                        *next += 1;
                                        Step::Descend(child)
                                    }
                                    Err(err) => return Some(Err(err)),
                                }
                            } else {
                                Step::Pop
                            }
                        } else {
                            let cell_index = *next / 2;
                            if cell_index < header.n_cells {
                                match header.cell_pointer(page, cell_index) {
                                    Ok(pointer) => {
                                        let cell = page[pointer..].to_vec();
                                        *next += 1;
                                        Step::Emit(cell)
                                    }
                                    Err(err) => return Some(Err(err)),
                                }
                            } else {
                                Step::Pop
                            }
                        }
                    } else {
                        Step::None
                    };
                match step {
                    Step::Descend(child) => {
                        if let Err(err) = self.descend(child) {
                            return Some(Err(err));
                        }
                        continue;
                    }
                    Step::Emit(cell) => {
                        let usable = self.pager.header().usable_size();
                        return Some(
                            read_index_interior_cell(self.pager, usable, &cell)
                                .map(|payload| (None, payload)),
                        );
                    }
                    Step::Pop => {
                        self.stack.pop();
                        continue;
                    }
                    Step::None => {}
                }
            }

            match self.stack.last_mut()? {
                Frame::Interior { page, header, next } => {
                    if *next <= header.n_cells {
                        let child = match child_at(page, *header, *next) {
                            Ok(child) => child,
                            Err(err) => return Some(Err(err)),
                        };
                        *next += 1;
                        if let Err(err) = self.descend(child) {
                            return Some(Err(err));
                        }
                    } else {
                        self.stack.pop();
                    }
                }
                Frame::Leaf { page, header, cell } => {
                    if *cell >= header.n_cells {
                        self.stack.pop();
                        continue;
                    }
                    let index = *cell;
                    *cell += 1;
                    let usable = self.pager.header().usable_size();
                    let pointer = match header.cell_pointer(page, index) {
                        Ok(pointer) => pointer,
                        Err(err) => return Some(Err(err)),
                    };
                    let cell = &page[pointer..];
                    return Some(match self.kind {
                        CursorKind::Table => read_table_leaf_cell(self.pager, usable, cell)
                            .map(|(rowid, payload)| (Some(rowid), payload)),
                        CursorKind::Index => read_index_leaf_cell(self.pager, usable, cell)
                            .map(|payload| (None, payload)),
                    });
                }
            }
        }
    }

    fn descend(&mut self, pgno: u32) -> Result<()> {
        let page = self.pager.read_page(pgno)?;
        let header = PageHeader::parse(&page, pgno)?;
        if header.kind == self.kind.leaf() {
            self.stack.push(Frame::Leaf {
                page,
                header,
                cell: 0,
            });
        } else if header.kind == self.kind.interior() {
            self.stack.push(Frame::Interior {
                page,
                header,
                next: 0,
            });
        } else {
            return Err(Error::InvalidDatabase("mismatched b-tree page kind"));
        }
        Ok(())
    }

    /// Descends to the first cell `>= probe`, leaving the stack positioned
    /// so later calls keep scanning forward.
    fn descend_seek(&mut self, root: u32, probe: &Probe<'_>, key_info: &KeyInfo) -> Result<()> {
        let mut pgno = root;
        loop {
            let page = self.pager.read_page(pgno)?;
            let header = PageHeader::parse(&page, pgno)?;

            let usable = self.pager.header().usable_size();
            if header.kind == self.kind.leaf() {
                let cell = find_cell(
                    &mut *self.pager,
                    usable,
                    self.kind,
                    probe,
                    &page,
                    header,
                    false,
                    key_info,
                )?;
                self.stack.push(Frame::Leaf { page, header, cell });
                return Ok(());
            }
            if header.kind != self.kind.interior() {
                return Err(Error::InvalidDatabase("mismatched b-tree page kind"));
            }

            let chosen = find_cell(
                &mut *self.pager,
                usable,
                self.kind,
                probe,
                &page,
                header,
                true,
                key_info,
            )?;
            let child = child_at(&page, header, chosen)?;
            let next = if self.kind == CursorKind::Index {
                chosen * 2 + 1
            } else {
                chosen + 1
            };
            self.stack.push(Frame::Interior { page, header, next });
            pgno = child;
        }
    }
}

/// Position of the first cell whose key is not less than the probe.
#[allow(clippy::too_many_arguments)]
fn find_cell(
    pager: &mut Pager,
    usable: u32,
    kind: CursorKind,
    probe: &Probe<'_>,
    page: &[u8],
    header: PageHeader,
    interior: bool,
    key_info: &KeyInfo,
) -> Result<usize> {
    // Both table rowids and assembled index records are totally ordered, so
    // the same binary search finds the first cell not less than the probe for
    // either kind. Index probes reassemble overflowed payloads through the
    // pager, which is why this function takes it.
    let mut low = 0;
    let mut high = header.n_cells;
    while low < high {
        let mid = low + (high - low) / 2;
        let pointer = header.cell_pointer(page, mid)?;
        if compare_probe(
            pager,
            usable,
            kind,
            probe,
            &page[pointer..],
            interior,
            key_info,
        )? == Ordering::Greater
        {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    Ok(low)
}

/// Compares a probe with a cell's key.
#[allow(clippy::too_many_arguments)]
fn compare_probe(
    pager: &mut Pager,
    usable: u32,
    kind: CursorKind,
    probe: &Probe<'_>,
    cell: &[u8],
    interior: bool,
    key_info: &KeyInfo,
) -> Result<Ordering> {
    match (kind, probe) {
        (CursorKind::Table, Probe::Rowid(rowid)) => {
            let offset = if interior { 4 } else { varint::read(cell)?.1 };
            let (key, _) = varint::read(
                cell.get(offset..)
                    .ok_or(Error::InvalidDatabase("truncated table cell"))?,
            )?;
            Ok(rowid.cmp(&key.cast_signed()))
        }
        (CursorKind::Index, Probe::Record(values)) => {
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
            let local = index_local_payload_size(usable, payload_len);
            let payload = assemble_payload(pager, usable, data, payload_len, local)?;
            let cell_values = record::parse(&payload)?;
            Ok(key_info.compare_values(values, &cell_values))
        }
        _ => Err(Error::InvalidDatabase(
            "probe does not match the b-tree kind",
        )),
    }
}

/// Returns the largest rowid in a table b-tree, in `O(depth)`.
pub fn max_rowid(pager: &mut Pager, root: u32) -> Result<Option<i64>> {
    let mut pgno = root;
    loop {
        let page = pager.read_page(pgno)?;
        let header = PageHeader::parse(&page, pgno)?;
        match header.kind {
            PAGE_LEAF_TABLE => {
                if header.n_cells == 0 {
                    return Ok(None);
                }
                let pointer = header.cell_pointer(&page, header.n_cells - 1)?;
                let (_, offset) = varint::read(&page[pointer..])?;
                let (rowid, _) = varint::read(&page[pointer + offset..])?;
                return Ok(Some(rowid.cast_signed()));
            }
            PAGE_INTERIOR_TABLE => pgno = read_be_u32(&page, header.header_offset + 8)?,
            _ => return Err(Error::InvalidDatabase("expected a table b-tree")),
        }
    }
}

/// Iterates over the rows of a table b-tree in rowid order.
pub struct TableCursor<'p> {
    inner: Cursor<'p>,
}

impl<'p> TableCursor<'p> {
    /// Opens a cursor at the first row of the table rooted at `root`.
    pub fn new(pager: &'p mut Pager, root: u32) -> Result<Self> {
        Ok(Self {
            inner: Cursor::new(pager, root, CursorKind::Table)?,
        })
    }

    /// Opens a cursor at the first row with `rowid` or greater.
    pub fn seek(pager: &'p mut Pager, root: u32, rowid: i64) -> Result<Self> {
        Ok(Self {
            inner: Cursor::seek(
                pager,
                root,
                CursorKind::Table,
                &Probe::Rowid(rowid),
                &KeyInfo::empty(),
            )?,
        })
    }

    /// Returns the next row as `(rowid, record payload)`.
    pub fn next_row(&mut self) -> Option<Result<(i64, Vec<u8>)>> {
        match self.inner.next_cell()? {
            Ok((Some(rowid), payload)) => Some(Ok((rowid, payload))),
            Ok((None, _)) => Some(Err(Error::InvalidDatabase("table leaf without a rowid"))),
            Err(err) => Some(Err(err)),
        }
    }
}

/// Iterates over the entries of an index b-tree in key order.
pub struct IndexCursor<'p> {
    inner: Cursor<'p>,
}

impl<'p> IndexCursor<'p> {
    /// Opens a cursor at the first entry whose key is `>= probe`, using
    /// plain ascending BINARY order.
    pub fn seek(pager: &'p mut Pager, root: u32, probe: &[record::Value]) -> Result<Self> {
        Self::seek_with_key_info(pager, root, probe, &KeyInfo::empty())
    }

    /// Opens a cursor at the first entry `>= probe` using the index's own
    /// collation and sort order.
    pub fn seek_with_key_info(
        pager: &'p mut Pager,
        root: u32,
        probe: &[record::Value],
        key_info: &KeyInfo,
    ) -> Result<Self> {
        Ok(Self {
            inner: Cursor::seek(
                pager,
                root,
                CursorKind::Index,
                &Probe::Record(probe),
                key_info,
            )?,
        })
    }

    /// Returns the next entry's record payload.
    pub fn next_row(&mut self) -> Option<Result<Vec<u8>>> {
        match self.inner.next_cell()? {
            Ok((_, payload)) => Some(Ok(payload)),
            Err(err) => Some(Err(err)),
        }
    }
}
