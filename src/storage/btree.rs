//! B-tree page traversal for table and index pages.
//!
//! SQLite stores tables in B-trees whose leaves hold records in rowid
//! order and whose interior pages hold keys and child page pointers.
//! Index B-trees hold records without a separate rowid.
//! See <https://sqlite.org/fileformat2.html#b_tree_pages>.

use std::{
    borrow::Cow, cell::RefCell, cmp::Ordering, collections::HashSet, rc::Rc,
};

use crate::{
    error::{Error, Result},
    storage::{
        keyinfo::KeyInfo,
        pager::{PageData, Pager},
        record, varint,
    },
};

/// Interior index b-tree page.
pub const PAGE_INTERIOR_INDEX: u8 = 0x02;
/// Interior table b-tree page.
pub const PAGE_INTERIOR_TABLE: u8 = 0x05;
/// Leaf index b-tree page.
pub const PAGE_LEAF_INDEX: u8 = 0x0a;
/// Leaf table b-tree page.
pub const PAGE_LEAF_TABLE: u8 = 0x0d;

#[inline]
pub(crate) fn read_be_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or(Error::InvalidDatabase("truncated u16"))?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

#[inline]
pub(crate) fn read_be_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or(Error::InvalidDatabase("truncated u32"))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Reads a cell varint, inlining the common one-, two- and three-byte cases
/// while keeping the exact error behavior of [`varint::read`] for longer or
/// truncated input.
#[inline]
fn read_cell_varint(buf: &[u8]) -> Result<(u64, usize)> {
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
        return Ok((
            (u64::from(first & 0x7f) << 7) | u64::from(second),
            2,
        ));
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

/// The 8- or 12-byte header at the start of a b-tree page.
#[derive(Debug, Clone, Copy)]
pub struct PageHeader {
    /// Page type, one of the `PAGE_*` constants.
    pub kind: u8,
    /// Number of cells on the page.
    pub n_cells: usize,
    /// Offset of the header within the page (100 on page 1).
    pub header_offset: usize,
    /// Offset of the first slot in the cell pointer array.
    pub(crate) cell_pointers: usize,
    /// Offset just past the cell pointer array (the first legal cell offset).
    pub(crate) cell_first: usize,
    /// Start of the cell content area, with the 64 KiB zero encoding resolved.
    pub(crate) content_start: usize,
    /// Offset of the first freeblock, or 0 when there is none.
    pub(crate) first_freeblock: usize,
}

impl PageHeader {
    pub(crate) fn parse(page: &[u8], pgno: u32) -> Result<Self> {
        let header_offset = if pgno == 1 { 100 } else { 0 };
        let kind = *page
            .get(header_offset)
            .ok_or(Error::InvalidDatabase("page too small for b-tree header"))?;
        let header_size = match kind {
            PAGE_INTERIOR_INDEX | PAGE_INTERIOR_TABLE => 12,
            PAGE_LEAF_INDEX | PAGE_LEAF_TABLE => 8,
            _ => return Err(Error::InvalidDatabase("invalid b-tree page type")),
        };
        let header_end = header_offset
            .checked_add(header_size)
            .ok_or(Error::InvalidDatabase("b-tree header overflow"))?;
        if header_end > page.len() {
            return Err(Error::InvalidDatabase("page too small for b-tree header"));
        }
        let n_cells = usize::from(read_be_u16(page, header_offset + 3)?);
        let cell_first = header_end
            .checked_add(n_cells * 2)
            .ok_or(Error::InvalidDatabase("cell pointer array overflow"))?;
        if cell_first > page.len() {
            return Err(Error::InvalidDatabase(
                "cell pointer array exceeds the page",
            ));
        }
        // A zero offset means 65536, as in SQLite, regardless of page size.
        let content_start = match read_be_u16(page, header_offset + 5)? {
            0 => 65536,
            offset => usize::from(offset),
        };
        if content_start > page.len() {
            return Err(Error::InvalidDatabase(
                "cell content area starts past the page",
            ));
        }
        if n_cells > 0 && content_start < cell_first {
            return Err(Error::InvalidDatabase(
                "cell content area overlaps the cell pointer array",
            ));
        }
        let first_freeblock = usize::from(read_be_u16(page, header_offset + 1)?);
        if first_freeblock != 0 && first_freeblock >= page.len() {
            return Err(Error::InvalidDatabase("freeblock offset out of range"));
        }
        Ok(Self {
            kind,
            n_cells,
            header_offset,
            cell_pointers: header_end,
            cell_first,
            content_start,
            first_freeblock,
        })
    }

    #[inline]
    pub(crate) fn cell_pointer(self, page: &[u8], index: usize) -> Result<usize> {
        if index >= self.n_cells {
            return Err(Error::InvalidDatabase("cell index out of range"));
        }
        let pointer = self.cell_pointer_raw(page, index)?;
        if pointer < self.cell_first {
            return Err(Error::InvalidDatabase(
                "cell pointer overlaps the page header",
            ));
        }
        if pointer >= page.len() {
            return Err(Error::InvalidDatabase("cell pointer out of range"));
        }
        Ok(pointer)
    }

    /// Reads a cell pointer without structural validation.
    ///
    /// The caller must ensure `index < n_cells` and that the page has been
    /// validated; bounds checks on the 2-byte pointer read still apply.
    #[inline]
    fn cell_pointer_raw(self, page: &[u8], index: usize) -> Result<usize> {
        debug_assert!(index < self.n_cells);
        let offset = self.cell_pointers + index * 2;
        Ok(usize::from(read_be_u16(page, offset)?))
    }

    /// Checks the freeblock chain and that no two cells overlap.
    ///
    /// Every check is bounded, so a corrupt page always yields an error
    /// rather than a panic or an unbounded walk.
    pub(crate) fn validate(self, page: &[u8], usable: u32) -> Result<()> {
        self.validate_impl(page, usable)
    }

/// Validates the ordering and bounds of a page's freeblock chain.
fn validate_freeblock_chain(
    page: &[u8],
    first_freeblock: usize,
    cell_first: usize,
    usable_len: usize,
) -> Result<()> {
    let mut freeblock = first_freeblock;
    while freeblock != 0 {
        if freeblock < cell_first || freeblock + 4 > usable_len {
            return Err(Error::InvalidDatabase("freeblock out of range"));
        }
        let next = usize::from(read_be_u16(page, freeblock)?);
        let size = usize::from(read_be_u16(page, freeblock + 2)?);
        if size < 4 || freeblock + size > usable_len {
            return Err(Error::InvalidDatabase("freeblock size out of range"));
        }
        if next != 0 && (next <= freeblock || next + 4 > usable_len) {
            return Err(Error::InvalidDatabase("freeblock chain is not ordered"));
        }
        freeblock = next;
    }
    Ok(())
}

/// Marks every validated cell's byte range and rejects overlapping cells.
fn check_cell_overlap(
    page: &[u8],
    cells: &[TableCell],
    usable: u32,
    usable_len: usize,
    max_local: usize,
) -> Result<()> {
    let words = usable_len.div_ceil(64);
    let mut stack_bitmap = [0_u64; 64];
    let mut heap_bitmap = Vec::new();
    let occupied: &mut [u64] = if words <= stack_bitmap.len() {
        &mut stack_bitmap[..words]
    } else {
        heap_bitmap.resize(words, 0);
        &mut heap_bitmap
    };
    let mut overlap = false;
    for cell in cells {
        let start = cell.data_offset() - cell.header_len();
        let payload_len = if cell.payload_len == u32::MAX {
            let bytes = page
                .get(start..)
                .ok_or(Error::InvalidDatabase("cell pointer out of range"))?;
            let (length, length_len) = read_cell_varint(bytes)?;
            let rest = bytes
                .get(length_len..)
                .ok_or(Error::InvalidDatabase("truncated cell"))?;
            let _ = read_cell_varint(rest)?;
            usize::try_from(length)
                .map_err(|_| Error::InvalidDatabase("payload length does not fit in memory"))?
        } else {
            cell.payload_len as usize
        };
        let local = if payload_len <= max_local {
            payload_len
        } else {
            local_payload_size(usable, payload_len)
        };
        let overflow = if local < payload_len { 4 } else { 0 };
        let end = cell.data_offset() + local + overflow;
        if mark_occupied(occupied, start, end) {
            overlap = true;
        }
    }
    if overlap {
        return Err(Error::InvalidDatabase("b-tree cells overlap"));
    }
    Ok(())
}


/// Validates one cell pointer's position within a table leaf page.
fn validate_cell_pointer(
    pointer: usize,
    cell_first: usize,
    page_len: usize,
    content_start: usize,
) -> Result<()> {
    if pointer < cell_first {
        return Err(Error::InvalidDatabase(
            "cell pointer overlaps the page header",
        ));
    }
    if pointer >= page_len {
        return Err(Error::InvalidDatabase("cell pointer out of range"));
    }
    if pointer < content_start {
        return Err(Error::InvalidDatabase(
            "cell starts before the content area",
        ));
    }
    Ok(())
}

    /// Like [`PageHeader::validate`], also returning the parsed cells of a
    /// table leaf page so the cursor can read them without parsing twice.
    ///
    /// This is the table leaf specialization of [`Self::validate_impl`]: it
    /// performs the same checks in the same order, with the page constants
    /// hoisted out of the per-cell loop and the cell metadata built directly.
    fn validate_table_leaf_cells(
        self,
        page: &[u8],
        usable: u32,
    ) -> Result<Vec<TableCell>> {
        let usable_len = usize::try_from(usable)
            .map_err(|_| Error::InvalidDatabase("usable size does not fit in memory"))?;
        if usable_len > page.len() || usable_len < 4 {
            return Err(Error::InvalidDatabase("usable size out of range"));
        }
        Self::validate_freeblock_chain(page, self.first_freeblock, self.cell_first, usable_len)?;
        if self.n_cells == 0 {
            return Ok(Vec::new());
        }
        let mut cells = take_cell_buffer(self.n_cells);
        let max_local = usable.saturating_sub(35) as usize;
        let page_len = page.len();
        let cell_first = self.cell_first;
        let content_start = self.content_start;
        // `PageHeader::parse` checked that the whole pointer array fits.
        let pointer_start = self.cell_pointers;
        let pointer_end = pointer_start
            .checked_add(self.n_cells * 2)
            .ok_or(Error::InvalidDatabase("cell pointer array overflow"))?;
        let pointer_array = page
            .get(pointer_start..pointer_end)
            .ok_or(Error::InvalidDatabase("cell pointer array exceeds the page"))?;
        // Overlap detection tracks whether cells are laid out in monotonic
        // address order as they are walked. Ordinary pages are strictly
        // descending (SQLite appends cells from the end of the page), which
        // needs no bitmap at all; only pages whose cells are not monotonic
        // fall back to marking the occupied bytes.
        let mut monotonic = true;
        let mut ordered = false;
        // 0 until two cells have been seen, then 1 for ascending address
        // order and -1 for descending.
        let mut direction = 0i8;
        let mut prev_start = 0usize;
        let mut prev_end = 0usize;
        for slot in pointer_array.as_chunks::<2>().0 {
            let pointer = usize::from(u16::from_be_bytes([slot[0], slot[1]]));
            Self::validate_cell_pointer(pointer, cell_first, page_len, content_start)?;
            let cell = &page[pointer..];
            let (payload_len, len_len) = read_cell_varint(cell)?;
            let (rowid, rowid_len) = read_cell_varint(&cell[len_len..])?;
            let payload_len = usize::try_from(payload_len)
                .map_err(|_| Error::InvalidDatabase("payload length does not fit in memory"))?;
            let local = if payload_len <= max_local {
                payload_len
            } else {
                local_payload_size(usable, payload_len)
            };
            let overflow = if local < payload_len { 4 } else { 0 };
            let header_len = len_len + rowid_len;
            let len = len_len
                .checked_add(rowid_len)
                .and_then(|total| total.checked_add(local))
                .and_then(|total| total.checked_add(overflow))
                .ok_or(Error::InvalidDatabase("cell too large"))?;
            let data_offset = pointer + header_len;
            debug_assert!(data_offset <= CELL_DATA_MASK as usize);
            debug_assert!(header_len <= 0x1f);
            cells.push(TableCell {
                rowid: rowid.cast_signed(),
                packed: (data_offset as u32) | ((header_len as u32) << CELL_DATA_BITS),
                payload_len: u32::try_from(payload_len).unwrap_or(u32::MAX),
            });
            let end = pointer
                .checked_add(len)
                .ok_or(Error::InvalidDatabase("cell too large"))?;
            if end > usable_len {
                return Err(Error::InvalidDatabase("cell extends past the usable page"));
            }
            if monotonic {
                if !ordered {
                    ordered = true;
                    prev_start = pointer;
                    prev_end = end;
                } else if direction == 0 {
                    if end <= prev_start {
                        direction = -1;
                    } else if pointer >= prev_end {
                        direction = 1;
                    } else {
                        monotonic = false;
                    }
                    prev_start = pointer;
                    prev_end = end;
                } else if direction < 0 {
                    if end <= prev_start {
                        prev_start = pointer;
                        prev_end = end;
                    } else {
                        monotonic = false;
                    }
                } else if pointer >= prev_end {
                    prev_start = pointer;
                    prev_end = end;
                } else {
                    monotonic = false;
                }
            }
        }
        if !monotonic {
            Self::check_cell_overlap(page, &cells, usable, usable_len, max_local)?;
        }
        Ok(cells)
    }

    fn validate_impl(self, page: &[u8], usable: u32) -> Result<()> {
        let usable_len = usize::try_from(usable)
            .map_err(|_| Error::InvalidDatabase("usable size does not fit in memory"))?;
        if usable_len > page.len() || usable_len < 4 {
            return Err(Error::InvalidDatabase("usable size out of range"));
        }
        // Walk the freeblock chain, rejecting blocks that leave the usable
        // part of the page. The chain is required to be strictly increasing,
        // so a bounded walk can neither loop nor revisit a block.
        let mut freeblock = self.first_freeblock;
        while freeblock != 0 {
            if freeblock < self.cell_first || freeblock + 4 > usable_len {
                return Err(Error::InvalidDatabase("freeblock out of range"));
            }
            let next = usize::from(read_be_u16(page, freeblock)?);
            let size = usize::from(read_be_u16(page, freeblock + 2)?);
            if size < 4 || freeblock + size > usable_len {
                return Err(Error::InvalidDatabase("freeblock size out of range"));
            }
            if next != 0 && (next <= freeblock || next + 4 > usable_len) {
                return Err(Error::InvalidDatabase("freeblock chain is not ordered"));
            }
            freeblock = next;
        }

        if self.n_cells == 0 {
            return Ok(());
        }
        // A byte bitmap detects overlapping cells in one pass without
        // allocating or sorting a span list. The overlap error is reported
        // only after every cell has been checked structurally, matching the
        // order of the structural checks above.
        let words = usable_len.div_ceil(64);
        let mut stack_bitmap = [0_u64; 64];
        let mut heap_bitmap = Vec::new();
        let occupied: &mut [u64] = if words <= stack_bitmap.len() {
            &mut stack_bitmap[..words]
        } else {
            heap_bitmap.resize(words, 0);
            &mut heap_bitmap
        };
        let kind = self.kind;
        let max_local = usable.saturating_sub(35) as usize;
        let mut overlap = false;
        for index in 0..self.n_cells {
            // `PageHeader::parse` already checked that the whole cell pointer
            // array lies within the page, so read it defensively anyway.
            let offset = self.cell_pointers + index * 2;
            let pointer = usize::from(read_be_u16(page, offset)?);
            if pointer < self.cell_first {
                return Err(Error::InvalidDatabase(
                    "cell pointer overlaps the page header",
                ));
            }
            if pointer >= page.len() {
                return Err(Error::InvalidDatabase("cell pointer out of range"));
            }
            if pointer < self.content_start {
                return Err(Error::InvalidDatabase(
                    "cell starts before the content area",
                ));
            }
            let cell = &page[pointer..];
            let len = match kind {
                // Inline the table cell shapes so validation does not repeat
                // the payload-size formula for ordinary local cells.
                PAGE_LEAF_TABLE => {
                    let (payload_len, len_len) = read_cell_varint(cell)?;
                    let rest = &cell[len_len..];
                    let (_, rowid_len) = read_cell_varint(rest)?;
                    let payload_len = usize::try_from(payload_len).map_err(|_| {
                        Error::InvalidDatabase("payload length does not fit in memory")
                    })?;
                    let local = if payload_len <= max_local {
                        payload_len
                    } else {
                        local_payload_size(usable, payload_len)
                    };
                    let overflow = if local < payload_len { 4 } else { 0 };
                    
                    len_len
                        .checked_add(rowid_len)
                        .and_then(|total| total.checked_add(local))
                        .and_then(|total| total.checked_add(overflow))
                        .ok_or(Error::InvalidDatabase("cell too large"))?
                }
                PAGE_INTERIOR_TABLE => {
                    let rest = cell
                        .get(4..)
                        .ok_or(Error::InvalidDatabase("truncated interior cell"))?;
                    let (_, rowid_len) = read_cell_varint(rest)?;
                    4 + rowid_len
                }
                _ => cell_len(kind, cell, usable)?,
            };
            let end = pointer
                .checked_add(len)
                .ok_or(Error::InvalidDatabase("cell too large"))?;
            if end > usable_len {
                return Err(Error::InvalidDatabase("cell extends past the usable page"));
            }
            if !overlap && mark_occupied(occupied, pointer, end) {
                overlap = true;
            }
        }
        if overlap {
            return Err(Error::InvalidDatabase("b-tree cells overlap"));
        }
        Ok(())
    }
}

/// Validated pages remembered by buffer identity.
///
/// The pager hands out shared, immutable page buffers, and scans such as the
/// vector table scan open a fresh cursor (and revalidate the same interior
/// pages) for every batch. Keeping a few strong `Rc`s makes pointer identity
/// stable while cached, so a modified page, which the pager installs as a new
/// `Rc`, can never hit a stale validation result.
const VALIDATED_PAGE_CACHE_LEN: usize = 16;

/// Number of low bits in [`TableCell::packed`] reserved for the payload
/// offset. SQLite pages are at most 64 KiB, so 27 bits hold any offset while
/// the remaining 5 bits hold the cell header length (two varints, at most 18
/// bytes).
const CELL_DATA_BITS: u32 = 27;
const CELL_DATA_MASK: u32 = (1 << CELL_DATA_BITS) - 1;

/// Parsed location and value of one table leaf cell, produced while the page
/// is validated so the cursor does not parse the cell header twice.
///
/// Kept to 16 bytes so a full page of cells stays compact in the validation
/// cache and is cheap to build.
#[derive(Debug, Clone, Copy)]
struct TableCell {
    rowid: i64,
    /// Low bits: offset of the local payload bytes within the page.
    /// High bits: length of the cell header preceding those bytes.
    packed: u32,
    /// Payload length, saturated to `u32::MAX` when it does not fit; the
    /// overflow slow path re-reads it from the cell header.
    payload_len: u32,
}

impl TableCell {
    #[inline]
    fn data_offset(self) -> usize {
        (self.packed & CELL_DATA_MASK) as usize
    }

    #[inline]
    fn header_len(self) -> usize {
        (self.packed >> CELL_DATA_BITS) as usize
    }

    #[inline]
    fn payload_len(self) -> usize {
        self.payload_len as usize
    }
}

struct ValidatedPage {
    page: PageData,
    pgno: u32,
    usable: u32,
    cells: Option<Rc<Vec<TableCell>>>,
}

thread_local! {
    static VALIDATED_PAGES: RefCell<Vec<ValidatedPage>> = const { RefCell::new(Vec::new()) };
    static CELL_BUFFERS: RefCell<Vec<Vec<TableCell>>> = const { RefCell::new(Vec::new()) };
}

/// Number of recycled cell metadata buffers kept per thread.
const CELL_BUFFER_POOL_LEN: usize = 4;

fn take_cell_buffer(capacity: usize) -> Vec<TableCell> {
    let mut buffer = CELL_BUFFERS
        .with(|pool| pool.borrow_mut().pop())
        .unwrap_or_default();
    buffer.clear();
    if buffer.capacity() < capacity {
        buffer.reserve(capacity);
    }
    buffer
}

fn recycle_cell_buffer(mut buffer: Vec<TableCell>) {
    buffer.clear();
    CELL_BUFFERS.with(|pool| {
        let mut pool = pool.borrow_mut();
        if pool.len() < CELL_BUFFER_POOL_LEN {
            pool.push(buffer);
        }
    });
}

/// Returns an evicted cache entry's cell buffer to the pool when this entry
/// still owns it.
fn recycle_validated_entry(entry: ValidatedPage) {
    if let Some(cells) = entry.cells
        && let Ok(buffer) = Rc::try_unwrap(cells)
    {
        recycle_cell_buffer(buffer);
    }
}

fn validate_page(page: &PageData, pgno: u32, header: PageHeader, usable: u32) -> Result<()> {
    let cached = VALIDATED_PAGES.with(|cache| {
        let mut cache = cache.borrow_mut();
        let Some(position) = cache.iter().position(|entry| {
            entry.pgno == pgno && entry.usable == usable && entry.page.is_same_page(page)
        }) else {
            return false;
        };
        // Refresh on use so pages revisited by every batch stay cached.
        let entry = cache.remove(position);
        cache.push(entry);
        true
    });
    if cached {
        return Ok(());
    }
    header.validate(page.as_slice(), usable)?;
    VALIDATED_PAGES.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= VALIDATED_PAGE_CACHE_LEN {
            let evicted = cache.remove(0);
            recycle_validated_entry(evicted);
        }
        cache.push(ValidatedPage {
            page: page.clone(),
            pgno,
            usable,
            cells: None,
        });
    });
    Ok(())
}

/// Validates a table leaf page and returns its parsed cells, reusing the
/// cached result when the same immutable page buffer is validated again.
fn validate_table_leaf_page(
    page: &PageData,
    pgno: u32,
    header: PageHeader,
    usable: u32,
) -> Result<Rc<Vec<TableCell>>> {
    let cached_cells = VALIDATED_PAGES.with(|cache| {
        let mut cache = cache.borrow_mut();
        let position = cache.iter().position(|entry| {
            entry.pgno == pgno && entry.usable == usable && entry.page.is_same_page(page)
        })?;
        // Refresh on use so pages revisited by every batch stay cached.
        let entry = cache.remove(position);
        let cells = entry.cells.clone();
        cache.push(entry);
        Some(cells)
    });
    if let Some(cells) = cached_cells.flatten() {
        return Ok(cells);
    }
    let cells = Rc::new(header.validate_table_leaf_cells(page.as_slice(), usable)?);
    // Compute min/max rowid for this page (cells sorted by rowid in b-tree leaf pages)
    VALIDATED_PAGES.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(entry) = cache.iter_mut().find(|entry| {
            entry.pgno == pgno && entry.usable == usable && entry.page.is_same_page(page)
        }) {
            entry.cells = Some(Rc::clone(&cells));
            return;
        }
        if cache.len() >= VALIDATED_PAGE_CACHE_LEN {
            let evicted = cache.remove(0);
            recycle_validated_entry(evicted);
        }
        cache.push(ValidatedPage {
            page: page.clone(),
            pgno,
            usable,
            cells: Some(Rc::clone(&cells)),
        });
    });
    Ok(cells)
}

/// Marks the bytes in `start..end` as occupied, returning whether any of
/// them were already marked.
#[inline]
fn mark_occupied(occupied: &mut [u64], start: usize, end: usize) -> bool {
    if start >= end {
        return false;
    }
    let mut word = start >> 6;
    let start_bit = start & 63;
    let last_word = (end - 1) >> 6;
    let end_bit = ((end - 1) & 63) + 1;
    if word == last_word {
        let mask = (u64::MAX >> (64 - (end_bit - start_bit))) << start_bit;
        let overlap = occupied[word] & mask != 0;
        occupied[word] |= mask;
        return overlap;
    }
    let first_mask = u64::MAX << start_bit;
    let mut overlap = occupied[word] & first_mask != 0;
    occupied[word] |= first_mask;
    word += 1;
    while word < last_word {
        overlap |= occupied[word] == u64::MAX;
        occupied[word] = u64::MAX;
        word += 1;
    }
    let last_mask = u64::MAX >> (64 - end_bit);
    overlap |= occupied[word] & last_mask != 0;
    occupied[word] |= last_mask;
    overlap
}

/// Child page number at `index` (0 through `n_cells`) of an interior page.
fn child_at(page: &[u8], header: PageHeader, index: usize) -> Result<u32> {
    match index.cmp(&header.n_cells) {
        Ordering::Less => {
            let cell = header.cell_pointer_raw(page, index)?;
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
    if usable <= 4 {
        return 0;
    }
    let max_local = usable.saturating_sub(35);
    if payload_len <= max_local {
        return payload_len;
    }
    let min_local = ((usable.saturating_sub(12)) * 32 / 255).saturating_sub(23);
    let surplus = min_local + (payload_len.saturating_sub(min_local) % (usable - 4));
    if surplus <= max_local {
        surplus
    } else {
        min_local.min(max_local)
    }
}

/// Like [`local_payload_size`], for index page cells.
pub(crate) fn index_local_payload_size(usable: u32, payload_len: usize) -> usize {
    let usable = usable as usize;
    if usable <= 4 {
        return 0;
    }
    let max_local = ((usable.saturating_sub(12)) * 64 / 255).saturating_sub(23);
    if payload_len <= max_local {
        return payload_len;
    }
    let min_local = ((usable.saturating_sub(12)) * 32 / 255).saturating_sub(23);
    let surplus = min_local + (payload_len.saturating_sub(min_local) % (usable - 4));
    if surplus <= max_local {
        surplus
    } else {
        min_local.min(max_local)
    }
}

/// Length in bytes of the cell starting at `cell`, including its overflow
/// pointer when the payload spills. Used to detect overlapping or oversized
/// cells on a corrupt page.
fn cell_len(kind: u8, cell: &[u8], usable: u32) -> Result<usize> {
    let with_payload = |len: u64, prefix: usize| -> Result<usize> {
        let len = usize::try_from(len)
            .map_err(|_| Error::InvalidDatabase("payload length does not fit in memory"))?;
        let local = if matches!(kind, PAGE_LEAF_INDEX | PAGE_INTERIOR_INDEX) {
            index_local_payload_size(usable, len)
        } else {
            local_payload_size(usable, len)
        };
        let overflow = if local < len { 4 } else { 0 };
        prefix
            .checked_add(local)
            .and_then(|total| total.checked_add(overflow))
            .ok_or(Error::InvalidDatabase("cell too large"))
    };
    match kind {
        PAGE_LEAF_TABLE => {
            let (len, len_len) = varint::read(cell)?;
            let (_, rowid_len) = varint::read(
                cell.get(len_len..)
                    .ok_or(Error::InvalidDatabase("truncated cell"))?,
            )?;
            with_payload(len, len_len + rowid_len)
        }
        PAGE_INTERIOR_TABLE => {
            let rest = cell
                .get(4..)
                .ok_or(Error::InvalidDatabase("truncated interior cell"))?;
            let (_, rowid_len) = varint::read(rest)?;
            Ok(4 + rowid_len)
        }
        PAGE_LEAF_INDEX => {
            let (len, len_len) = varint::read(cell)?;
            with_payload(len, len_len)
        }
        PAGE_INTERIOR_INDEX => {
            let rest = cell
                .get(4..)
                .ok_or(Error::InvalidDatabase("truncated interior cell"))?;
            let (len, len_len) = varint::read(rest)?;
            with_payload(len, 4 + len_len)
        }
        _ => Err(Error::InvalidDatabase("invalid b-tree page type")),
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
    if usable < 5 {
        return Err(Error::InvalidDatabase("usable page size too small"));
    }
    // A payload cannot hold more bytes than every page of the database could
    // store in overflow; reject absurd lengths before growing the buffer.
    let per_page = u64::from(usable - 4);
    let max_payload = u64::from(pager.db_size_pages()).saturating_mul(per_page);
    if payload_len > local.len() {
        match u64::try_from(payload_len) {
            Ok(len) if len <= max_payload => {}
            _ => {
                return Err(Error::InvalidDatabase(
                    "payload length exceeds the database",
                ));
            }
        }
    }
    // Reserve fallibly so a corrupt length can never abort the process.
    let mut payload = Vec::new();
    payload
        .try_reserve(payload_len)
        .map_err(|_| Error::InvalidDatabase("payload too large to allocate"))?;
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
        let available = usable as usize - 4;
        let take = (payload_len - payload.len()).min(available);
        let end = 4_usize
            .checked_add(take)
            .ok_or(Error::InvalidDatabase("overflow page chunk too large"))?;
        // Like SQLite's SQLITE_DIRECT_OVERFLOW_READ, read the overflow page
        // straight from the database file whenever the pager allows it. The
        // first 4 bytes hold the next page number: place them in the last 4
        // bytes of the output so the whole piece is one positioned read,
        // then restore those bytes. When the output holds fewer than 4 bytes
        // there is no such slot, so fall back to the cached read.
        let before = payload.len();
        if before >= 4 {
            let start = before - 4;
            let saved = [
                payload[start],
                payload[start + 1],
                payload[start + 2],
                payload[start + 3],
            ];
            payload.resize(before + take, 0);
            if pager.read_page_prefix_direct(next, &mut payload[start..before + take])? {
                next = u32::from_be_bytes([
                    payload[start],
                    payload[start + 1],
                    payload[start + 2],
                    payload[start + 3],
                ]);
                payload[start..before].copy_from_slice(&saved);
                continue;
            }
            payload.truncate(before);
        }
        let page = pager.read_page_shared(next)?;
        next = read_be_u32(page.as_slice(), 0)?;
        let chunk = page
            .as_slice()
            .get(4..end)
            .ok_or(Error::InvalidDatabase("truncated overflow page"))?;
        payload.extend_from_slice(chunk);
    }
    Ok(payload)
}

/// Returns the record payload borrowing directly from `data` when the whole
/// payload is stored locally, and only allocates when it spills to overflow.
#[inline]
fn assemble_payload_ref<'a>(
    pager: &mut Pager,
    usable: u32,
    data: &'a [u8],
    payload_len: usize,
    local: usize,
) -> Result<Cow<'a, [u8]>> {
    // Almost every payload fits entirely in its cell; borrow it straight
    // from the cached page instead of copying it into a fresh Vec.
    if local == payload_len {
        let local_bytes = data
            .get(..local)
            .ok_or(Error::InvalidDatabase("truncated local payload"))?;
        return Ok(Cow::Borrowed(local_bytes));
    }
    if local > data.len() {
        return Err(Error::InvalidDatabase("truncated local payload"));
    }
    let next = if local < payload_len {
        read_be_u32(data, local)?
    } else {
        0
    };
    assemble_overflow(pager, usable, &data[..local], next, payload_len).map(Cow::Owned)
}

/// Reads a table leaf cell: payload length, rowid and record payload.
#[inline]
fn read_table_leaf_cell_ref<'a>(
    pager: &mut Pager,
    usable: u32,
    max_local: usize,
    cell: &'a [u8],
) -> Result<(i64, Cow<'a, [u8]>)> {
    let (payload_len, len_len) = read_cell_varint(cell)?;
    let (rowid, rowid_len) = read_cell_varint(&cell[len_len..])?;
    let payload_len =
        usize::try_from(payload_len).map_err(|_| Error::InvalidDatabase("payload too large"))?;
    let data_offset = len_len
        .checked_add(rowid_len)
        .ok_or(Error::InvalidDatabase("cell header too long"))?;
    let data = cell
        .get(data_offset..)
        .ok_or(Error::InvalidDatabase("truncated cell"))?;
    // The common case is a small record that fits entirely in the cell;
    // skip the overflow-size arithmetic and borrow from the page directly.
    if payload_len <= max_local {
        let payload = data
            .get(..payload_len)
            .ok_or(Error::InvalidDatabase("truncated local payload"))?;
        return Ok((rowid.cast_signed(), Cow::Borrowed(payload)));
    }
    let local = local_payload_size(usable, payload_len);
    let payload = assemble_payload_ref(pager, usable, data, payload_len, local)?;
    Ok((rowid.cast_signed(), payload))
}

/// Reads a table leaf cell: payload length, rowid and record payload.
#[cfg(test)]
fn read_table_leaf_cell(pager: &mut Pager, usable: u32, cell: &[u8]) -> Result<(i64, Vec<u8>)> {
    let (rowid, payload) =
        read_table_leaf_cell_ref(pager, usable, usable.saturating_sub(35) as usize, cell)?;
    Ok((rowid, payload.into_owned()))
}

/// Reads an index leaf cell: payload length and record payload.
#[inline]
fn read_index_leaf_cell_ref<'a>(
    pager: &mut Pager,
    usable: u32,
    cell: &'a [u8],
) -> Result<Cow<'a, [u8]>> {
    let (payload_len, len_len) = read_cell_varint(cell)?;
    let payload_len =
        usize::try_from(payload_len).map_err(|_| Error::InvalidDatabase("payload too large"))?;
    let data = cell
        .get(len_len..)
        .ok_or(Error::InvalidDatabase("truncated cell"))?;
    let local = index_local_payload_size(usable, payload_len);
    assemble_payload_ref(pager, usable, data, payload_len, local)
}

/// Reads an index interior cell: a 4-byte child pointer followed by the
/// same payload encoding as a leaf cell. Unlike table interior cells, these
/// carry real index entries.
#[inline]
fn read_index_interior_cell_ref<'a>(
    pager: &mut Pager,
    usable: u32,
    cell: &'a [u8],
) -> Result<Cow<'a, [u8]>> {
    let rest = cell
        .get(4..)
        .ok_or(Error::InvalidDatabase("truncated interior cell"))?;
    let (payload_len, len_len) = read_cell_varint(rest)?;
    let payload_len =
        usize::try_from(payload_len).map_err(|_| Error::InvalidDatabase("payload too large"))?;
    let data = rest
        .get(len_len..)
        .ok_or(Error::InvalidDatabase("truncated cell"))?;
    let local = index_local_payload_size(usable, payload_len);
    assemble_payload_ref(pager, usable, data, payload_len, local)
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
        page: PageData,
        header: PageHeader,
        next: usize,
    },
    Leaf {
        page: PageData,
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
    /// Emit an interior index entry starting at this offset.
    Emit(usize),
    /// The frame is exhausted.
    Pop,
}

/// What the top frame has for the cursor next.
enum Top {
    Descend(u32),
    Leaf { pointer: usize },
}

/// Pages already entered by a cursor.
///
/// A seek or short scan visits only a handful of pages, so the first pages
/// live in an inline array and no hash table is allocated. Longer scans spill
/// into a `HashSet` once the inline array is full, keeping lookups constant
/// time for large trees.
struct VisitedPages {
    inline: [u32; 8],
    len: u8,
    overflow: Option<HashSet<u32>>,
}

impl VisitedPages {
    fn new() -> Self {
        Self {
            inline: [0; 8],
            len: 0,
            overflow: None,
        }
    }

    #[inline]
    fn insert(&mut self, page: u32) -> bool {
        if let Some(overflow) = &mut self.overflow {
            return overflow.insert(page);
        }
        let len = usize::from(self.len);
        if self.inline[..len].contains(&page) {
            return false;
        }
        if len < self.inline.len() {
            self.inline[len] = page;
            self.len += 1;
            return true;
        }
        let mut overflow = HashSet::with_capacity(32);
        overflow.extend(self.inline);
        let inserted = overflow.insert(page);
        self.overflow = Some(overflow);
        inserted
    }
}

struct Cursor<'p> {
    pager: &'p mut Pager,
    root: u32,
    usable: u32,
    /// Largest payload that fits in a table leaf cell without spilling to
    /// overflow pages.
    max_local: usize,
    stack: Vec<Frame>,
    kind: CursorKind,
    /// Page and parsed cells of the current table leaf, shared with the
    /// validation cache so they are only decoded once per page.
    table_page: Option<PageData>,
    table_cells: Option<Rc<Vec<TableCell>>>,
    /// Next cell index in the current table leaf.
    table_index: usize,
    /// Pages already entered, so a corrupt tree cannot loop forever.
    visited: VisitedPages,
    /// Depth of the first leaf seen; every other leaf must match it.
    leaf_depth: Option<usize>,
}

impl<'p> Cursor<'p> {
    fn new(pager: &'p mut Pager, root: u32, kind: CursorKind) -> Result<Self> {
        let usable = pager.header().usable_size();
        let mut cursor = Self {
            pager,
            root,
            usable,
            max_local: usable.saturating_sub(35) as usize,
            stack: Vec::new(),
            kind,
            table_page: None,
            table_cells: None,
            table_index: 0,
            visited: VisitedPages::new(),
            leaf_depth: None,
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
        let usable = pager.header().usable_size();
        let mut cursor = Self {
            pager,
            root,
            usable,
            max_local: usable.saturating_sub(35) as usize,
            stack: Vec::new(),
            kind,
            table_page: None,
            table_cells: None,
            table_index: 0,
            visited: VisitedPages::new(),
            leaf_depth: None,
        };
        cursor.descend_seek(root, probe, key_info)?;
        Ok(cursor)
    }

    /// Counts table rows with rowid at most `end`, starting at the cursor's
    /// current position, without reading any cell payload.
    fn count_table_range(&mut self, end: i64) -> Result<i64> {
        let mut count = 0i64;
        'outer: loop {
            if self.table_cells.is_some() {
                let (matched, done) = {
                    let cells = self.table_cells.as_deref().expect("checked above");
                    let remaining = &cells[self.table_index..];
                    if remaining.is_empty() {
                        (0usize, false)
                    } else if remaining.last().is_some_and(|last| last.rowid <= end) {
                        (remaining.len(), false)
                    } else if remaining[0].rowid > end {
                        (0usize, true)
                    } else {
                        (remaining.partition_point(|cell| cell.rowid <= end), true)
                    }
                };
                if matched > 0 {
                    count = count.saturating_add(matched as i64);
                    if done {
                        self.table_index += matched;
                        return Ok(count);
                    }
                } else if done {
                    return Ok(count);
                }
                self.table_page = None;
                self.table_cells = None;
                self.table_index = 0;
            }

            loop {
                let child = match self.stack.last_mut() {
                    None => return Ok(count),
                    Some(Frame::Interior { page, header, next }) => {
                        if *next <= header.n_cells {
                            let child = child_at(page.as_slice(), *header, *next)?;
                            *next += 1;
                            child
                        } else {
                            self.stack.pop();
                            continue;
                        }
                    }
                    Some(Frame::Leaf { .. }) => {
                        self.stack.pop();
                        continue;
                    }
                };
                self.descend(child)?;
                if self.table_cells.is_some() {
                    continue 'outer;
                }
            }
        }
    }

    /// Collects table rowids at most `end`, starting at the cursor's current
    /// position, without reading any cell payload.
    ///
    /// This batches copies from each leaf's rowid metadata, which is faster
    /// than per-row `next_rowid()` calls for bulk range scans.
    fn collect_table_rowids_until(&mut self, end: i64, out: &mut Vec<i64>) -> Result<()> {
        'outer: loop {
            if self.table_cells.is_some() {
                let (matched, done) = {
                    let cells = self.table_cells.as_deref().expect("checked above");
                    let remaining = &cells[self.table_index..];
                    if remaining.is_empty() {
                        (0usize, false)
                    } else if remaining.last().is_some_and(|last| last.rowid <= end) {
                        (remaining.len(), false)
                    } else if remaining[0].rowid > end {
                        (0usize, true)
                    } else {
                        (remaining.partition_point(|cell| cell.rowid <= end), true)
                    }
                };
                if matched > 0 {
                    let start = self.table_index;
                    let end_idx = start + matched;
                    let cells = self.table_cells.as_deref().expect("checked above");
                    out.reserve(matched);
                    for cell in &cells[start..end_idx] {
                        out.push(cell.rowid);
                    }
                    if done {
                        self.table_index = end_idx;
                        return Ok(());
                    }
                } else if done {
                    return Ok(());
                }
                self.table_page = None;
                self.table_cells = None;
                self.table_index = 0;
            }

            loop {
                let child = match self.stack.last_mut() {
                    None => return Ok(()),
                    Some(Frame::Interior { page, header, next }) => {
                        if *next <= header.n_cells {
                            let child = child_at(page.as_slice(), *header, *next)?;
                            *next += 1;
                            child
                        } else {
                            self.stack.pop();
                            continue;
                        }
                    }
                    Some(Frame::Leaf { .. }) => {
                        self.stack.pop();
                        continue;
                    }
                };
                self.descend(child)?;
                if self.table_cells.is_some() {
                    continue 'outer;
                }
            }
        }
    }

    /// Returns the next table rowid without reading the record payload.
    #[inline]
    fn next_table_rowid(&mut self) -> Option<Result<i64>> {
        if let Some(cells) = self.table_cells.as_deref() {
            let idx = self.table_index;
            if idx < cells.len() {
                let rowid = cells[idx].rowid;
                self.table_index = idx + 1;
                return Some(Ok(rowid));
            }
            self.table_page = None;
            self.table_cells = None;
            self.table_index = 0;
        }
        self.next_table_rowid_slow()
    }

    #[cold]
    fn next_table_rowid_slow(&mut self) -> Option<Result<i64>> {
        loop {
            match self.stack.last_mut() {
                None => return None,
                Some(Frame::Interior { page, header, next }) => {
                    if *next <= header.n_cells {
                        let child = match child_at(page.as_slice(), *header, *next) {
                            Ok(child) => child,
                            Err(err) => return Some(Err(err)),
                        };
                        *next += 1;
                        if let Err(err) = self.descend(child) {
                            return Some(Err(err));
                        }
                        if let Some(cells) = self.table_cells.as_deref() {
                            let idx = self.table_index;
                            if idx < cells.len() {
                                let rowid = cells[idx].rowid;
                                self.table_index = idx + 1;
                                return Some(Ok(rowid));
                            }
                            self.table_page = None;
                            self.table_cells = None;
                            self.table_index = 0;
                        }
                    } else {
                        self.stack.pop();
                    }
                }
                Some(Frame::Leaf { .. }) => {
                    self.stack.pop();
                }
            }
        }
    }

    /// Returns the next table cell's rowid and record payload.
    ///
    /// The payload borrows directly from the cached page when it fits
    /// entirely in the cell, so callers that only decode it avoid a per-row
    /// `Vec` allocation and copy.
    #[inline]
    #[allow(clippy::too_many_lines)]
    fn next_table_cell_ref(&mut self) -> Option<Result<(i64, Cow<'_, [u8]>)>> {
        loop {
            let exhausted = if let Some(cells) = self.table_cells.as_deref() {
                let idx = self.table_index;
                if idx < cells.len() {
                    let cell_info = cells[idx];
                    self.table_index = idx + 1;
                    let Some(table_page) = self.table_page.as_ref() else {
                        return Some(Err(Error::InvalidDatabase(
                            "table leaf cursor state is inconsistent",
                        )));
                    };
                    let page_bytes = table_page.as_slice();
                    let data_offset = cell_info.data_offset();
                    let payload_len = cell_info.payload_len();
                    if payload_len <= self.max_local
                        && let Some(payload) =
                            page_bytes.get(data_offset..data_offset + payload_len)
                        {
                            return Some(Ok((cell_info.rowid, Cow::Borrowed(payload))));
                        }
                    if payload_len == u32::MAX as usize {
                        let start = data_offset - cell_info.header_len();
                        let Some(cell_bytes) = page_bytes.get(start..) else {
                            return Some(Err(Error::InvalidDatabase(
                                "cell pointer out of range",
                            )));
                        };
                        return Some(read_table_leaf_cell_ref(
                            self.pager,
                            self.usable,
                            self.max_local,
                            cell_bytes,
                        ));
                    }
                    let local = local_payload_size(self.usable, payload_len);
                    let Some(data) = page_bytes.get(data_offset..) else {
                        return Some(Err(Error::InvalidDatabase(
                            "cell pointer out of range",
                        )));
                    };
                    return Some(
                        assemble_payload_ref(self.pager, self.usable, data, payload_len, local)
                            .map(|payload| (cell_info.rowid, payload)),
                    );
                }
                true
            } else {
                false
            };
            if exhausted {
                self.table_page = None;
                self.table_cells = None;
                self.table_index = 0;
            }

            let top = match self.stack.last_mut() {
                None => return None,
                Some(Frame::Interior { page, header, next }) => {
                    if *next <= header.n_cells {
                        let child = match child_at(page.as_slice(), *header, *next) {
                            Ok(child) => child,
                            Err(err) => return Some(Err(err)),
                        };
                        *next += 1;
                        Top::Descend(child)
                    } else {
                        self.stack.pop();
                        continue;
                    }
                }
                Some(Frame::Leaf { page, header, cell }) => {
                    if *cell >= header.n_cells {
                        self.stack.pop();
                        continue;
                    }
                    let index = *cell;
                    *cell += 1;
                    let page_bytes = page.as_slice();
                    let pointer = match header.cell_pointer_raw(page_bytes, index) {
                        Ok(pointer) => pointer,
                        Err(err) => return Some(Err(err)),
                    };
                    Top::Leaf { pointer }
                }
            };
            match top {
                Top::Leaf { pointer } => {
                    let page_bytes = match self.stack.last() {
                        Some(Frame::Leaf { page, .. }) => page.as_slice(),
                        _ => unreachable!("table leaf pointer always has a leaf frame"),
                    };
                    let Some(cell_bytes) = page_bytes.get(pointer..) else {
                        return Some(Err(Error::InvalidDatabase(
                            "cell pointer out of range",
                        )));
                    };
                    return Some(read_table_leaf_cell_ref(
                        self.pager,
                        self.usable,
                        self.max_local,
                        cell_bytes,
                    ));
                }
                Top::Descend(child) => {
                    if let Err(err) = self.descend(child) {
                        return Some(Err(err));
                    }
                }
            }
        }
    }

/// Computes the next walk step for an interior index page frame.
#[inline]
fn interior_index_step(frame: &mut Frame) -> Result<Step> {
    let Frame::Interior { page, header, next } = frame else {
        return Ok(Step::None);
    };
    if *next % 2 == 0 {
        let child_index = *next / 2;
        if child_index <= header.n_cells {
            let child = child_at(page.as_slice(), *header, child_index)?;
            *next += 1;
            Ok(Step::Descend(child))
        } else {
            Ok(Step::Pop)
        }
    } else {
        let cell_index = *next / 2;
        if cell_index < header.n_cells {
            let pointer = header.cell_pointer_raw(page.as_slice(), cell_index)?;
            *next += 1;
            Ok(Step::Emit(pointer))
        } else {
            Ok(Step::Pop)
        }
    }
}

    /// Returns the next index cell's record payload, borrowing from the
    /// cached page when it fits entirely in the cell.
    #[inline]
    fn next_index_cell_ref(&mut self) -> Option<Result<Cow<'_, [u8]>>> {
        loop {
            // Index interior pages hold real entries between their children,
            // so walk them as child0, cell0, child1, ...
            let step = match self.stack.last_mut() {
                Some(frame) => match Self::interior_index_step(frame) {
                    Ok(step) => step,
                    Err(err) => return Some(Err(err)),
                },
                None => Step::None,
            };
            match step {
                Step::Descend(child) => {
                    if let Err(err) = self.descend(child) {
                        return Some(Err(err));
                    }
                    continue;
                }
                Step::Emit(pointer) => {
                    let cell = match self.stack.last() {
                        Some(Frame::Interior { page, .. }) => &page.as_slice()[pointer..],
                        // INVARIANT: `Step::Emit` is returned only after
                        // `interior_index_step`'s `Frame::Interior` destructure
                        // succeeds; it only advances `next` and cannot pop the
                        // stack, and no pop/descend runs before this re-borrow.
                        _ => unreachable!("interior index step always has an interior frame"),
                    };
                    return Some(read_index_interior_cell_ref(
                        self.pager,
                        self.usable,
                        cell,
                    ));
                }
                Step::Pop => {
                    self.stack.pop();
                    continue;
                }
                Step::None => {}
            }

            let top = match self.stack.last_mut() {
                None => return None,
                Some(Frame::Interior { page, header, next }) => {
                    if *next <= header.n_cells {
                        let child = match child_at(page.as_slice(), *header, *next) {
                            Ok(child) => child,
                            Err(err) => return Some(Err(err)),
                        };
                        *next += 1;
                        Top::Descend(child)
                    } else {
                        self.stack.pop();
                        continue;
                    }
                }
                Some(Frame::Leaf { page, header, cell }) => {
                    if *cell >= header.n_cells {
                        self.stack.pop();
                        continue;
                    }
                    let index = *cell;
                    *cell += 1;
                    match header.cell_pointer_raw(page.as_slice(), index) {
                        Ok(pointer) => Top::Leaf { pointer },
                        Err(err) => return Some(Err(err)),
                    }
                }
            };
            match top {
                Top::Leaf { pointer, .. } => {
                    let cell_bytes = match self.stack.last() {
                        Some(Frame::Leaf { page, .. }) => &page.as_slice()[pointer..],
                        // INVARIANT: `Top::Leaf` is constructed only by the
                        // `Frame::Leaf` arm of the `stack.last_mut()` match
                        // above (exhausted cells pop and `continue`), and the
                        // stack is not mutated before this re-borrow.
                        _ => unreachable!("index leaf pointer always has a leaf frame"),
                    };
                    return Some(read_index_leaf_cell_ref(
                        self.pager,
                        self.usable,
                        cell_bytes,
                    ));
                }
                Top::Descend(child) => {
                    if let Err(err) = self.descend(child) {
                        return Some(Err(err));
                    }
                }
            }
        }
    }

    fn descend(&mut self, pgno: u32) -> Result<()> {
        let page = self.pager.read_page_shared(pgno)?;
        let header = PageHeader::parse(page.as_slice(), pgno)?;
        let table_cells = if self.kind == CursorKind::Table && header.kind == PAGE_LEAF_TABLE {
            Some(validate_table_leaf_page(
                &page, pgno, header, self.usable,
            )?)
        } else {
            validate_page(&page, pgno, header, self.usable)?;
            None
        };
        if header.kind == self.kind.leaf() {
            if !self.visited.insert(pgno) {
                return Err(Error::InvalidDatabase("b-tree page referenced twice"));
            }
            let depth = self.stack.len() + 1;
            match self.leaf_depth {
                Some(expected) if expected != depth => {
                    return Err(Error::InvalidDatabase(
                        "b-tree leaves are at different depths",
                    ));
                }
                Some(_) => {}
                None => self.leaf_depth = Some(depth),
            }
            if let Some(cells) = table_cells {
                self.table_page = Some(page);
                self.table_cells = Some(cells);
                self.table_index = 0;
                return Ok(());
            }
            self.stack.push(Frame::Leaf {
                page,
                header,
                cell: 0,
            });
            return Ok(());
        }
        if header.kind == self.kind.interior() {
            if !self.visited.insert(pgno) {
                return Err(Error::InvalidDatabase("b-tree page referenced twice"));
            }
            self.stack.push(Frame::Interior {
                page,
                header,
                next: 0,
            });
            return Ok(());
        }
        Err(Error::InvalidDatabase("mismatched b-tree page kind"))
    }

    fn reset_for_seek(&mut self) {
        self.stack.clear();
        self.table_page = None;
        self.table_cells = None;
        self.table_index = 0;
        self.visited = VisitedPages::new();
        self.leaf_depth = None;
    }

    /// Positions a table cursor at the first row with rowid >= `target`.
    ///
    /// For ascending targets this scans forward from the current position.
    /// Otherwise it restarts from the root.
    fn seek_table_rowid(&mut self, target: i64) -> Result<()> {
        if self.kind != CursorKind::Table {
            self.reset_for_seek();
            return self.descend_seek(self.root, &Probe::Rowid(target), &KeyInfo::empty());
        }

        let leaf_state = self.table_cells.as_deref().map(|cells| {
            let idx = self.table_index;
            let current = cells.get(idx).map(|cell| cell.rowid);
            let last = cells.last().map(|cell| cell.rowid);
            (idx, current, last)
        });

        if let Some((idx, Some(current), last)) = leaf_state {
            if target == current {
                return Ok(());
            }
            if target < current {
                self.reset_for_seek();
                return self.descend_seek(self.root, &Probe::Rowid(target), &KeyInfo::empty());
            }
            // target > current: ascending. Try same leaf first.
            if let Some(last) = last
                && target <= last
            {
                let cells = self.table_cells.as_deref().expect("table leaf cells present");
                let remaining = &cells[idx..];
                // Contiguous ascending seeks usually advance by only a few rows.
                let mut off = 0usize;
                let linear_limit = remaining.len().min(4);
                while off < linear_limit && remaining[off].rowid < target {
                    off += 1;
                }
                if off == linear_limit && linear_limit < remaining.len() {
                    off = remaining.partition_point(|cell| cell.rowid < target);
                }
                self.table_index = idx + off;
                return Ok(());
            }
            // target > last in this leaf: scan forward across leaves.
            self.table_page = None;
            self.table_cells = None;
            self.table_index = 0;
            loop {
                let child = match self.stack.last_mut() {
                    None => return Ok(()),
                    Some(Frame::Interior { page, header, next }) => {
                        if *next <= header.n_cells {
                            let child = child_at(page.as_slice(), *header, *next)?;
                            *next += 1;
                            Some(child)
                        } else {
                            self.stack.pop();
                            None
                        }
                    }
                    Some(Frame::Leaf { .. }) => {
                        self.stack.pop();
                        None
                    }
                };
                if let Some(child) = child {
                    self.descend(child)?;
                    let leaf = self.table_cells.as_deref().map(|cells| {
                        let last = cells.last().map(|cell| cell.rowid);
                        let empty = cells.is_empty();
                        (empty, last)
                    });
                    match leaf {
                        Some((true, _)) => {
                            self.table_page = None;
                            self.table_cells = None;
                            self.table_index = 0;
                        }
                        Some((false, Some(last))) if target > last => {
                            self.table_page = None;
                            self.table_cells = None;
                            self.table_index = 0;
                        }
                        Some((false, Some(_))) => {
                            let cells = self
                                .table_cells
                                .as_deref()
                                .expect("table leaf cells present");
                            // Contiguous ascending seeks usually land near the leaf start.
                            let mut off = 0usize;
                            let linear_limit = cells.len().min(4);
                            while off < linear_limit && cells[off].rowid < target {
                                off += 1;
                            }
                            if off == linear_limit && linear_limit < cells.len() {
                                off = cells.partition_point(|cell| cell.rowid < target);
                            }
                            self.table_index = off;
                            return Ok(());
                        }
                        Some((false, None)) | None => {
                            self.reset_for_seek();
                            return self.descend_seek(self.root, &Probe::Rowid(target), &KeyInfo::empty());
                        }
                    }
                }
            }
        }

        // No current cell known (exhausted leaf / EOF / mid-state): restart from root.
        self.reset_for_seek();
        self.descend_seek(self.root, &Probe::Rowid(target), &KeyInfo::empty())
    }

    /// Descends to the first cell `>= probe`, leaving the stack positioned
    /// so later calls keep scanning forward.
    fn descend_seek(&mut self, root: u32, probe: &Probe<'_>, key_info: &KeyInfo) -> Result<()> {
        let mut pgno = root;
        loop {
            if !self.visited.insert(pgno) {
                return Err(Error::InvalidDatabase("b-tree page referenced twice"));
            }
            let page = self.pager.read_page_shared(pgno)?;
            let header = PageHeader::parse(page.as_slice(), pgno)?;

            let usable = self.usable;
            let table_cells = if self.kind == CursorKind::Table && header.kind == PAGE_LEAF_TABLE {
                Some(validate_table_leaf_page(&page, pgno, header, usable)?)
            } else {
                validate_page(&page, pgno, header, usable)?;
                None
            };
            if header.kind == self.kind.leaf() {
                let depth = self.stack.len() + 1;
                match self.leaf_depth {
                    Some(expected) if expected != depth => {
                        return Err(Error::InvalidDatabase(
                            "b-tree leaves are at different depths",
                        ));
                    }
                    Some(_) => {}
                    None => self.leaf_depth = Some(depth),
                }
                let cell = if let (Some(cells), Probe::Rowid(rowid)) =
                    (table_cells.as_deref(), probe)
                {
                    cells.partition_point(|cell| cell.rowid < *rowid)
                } else {
                    find_cell(
                        &mut *self.pager,
                        usable,
                        self.kind,
                        probe,
                        page.as_slice(),
                        header,
                        false,
                        key_info,
                    )?
                };
                if let Some(cells) = table_cells {
                    self.table_page = Some(page);
                    self.table_cells = Some(cells);
                    // The fast table-leaf path starts at the first cell whose
                    // key is not less than the probe, not at cell zero.
                    self.table_index = cell;
                    return Ok(());
                }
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
                page.as_slice(),
                header,
                true,
                key_info,
            )?;
            let child = child_at(page.as_slice(), header, chosen)?;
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
        let pointer = header.cell_pointer_raw(page, mid)?;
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
            let offset = if interior {
                4
            } else {
                read_cell_varint(cell)?.1
            };
            let (key, _) = read_cell_varint(
                cell.get(offset..)
                    .ok_or(Error::InvalidDatabase("truncated table cell"))?,
            )?;
            Ok(rowid.cmp(&key.cast_signed()))
        }
        (CursorKind::Index, Probe::Record(values)) => {
            let offset = if interior { 4 } else { 0 };
            let (payload_len, len) = read_cell_varint(
                cell.get(offset..)
                    .ok_or(Error::InvalidDatabase("truncated index cell"))?,
            )?;
            let payload_len = usize::try_from(payload_len)
                .map_err(|_| Error::InvalidDatabase("payload too large"))?;
            let data = cell
                .get(offset + len..)
                .ok_or(Error::InvalidDatabase("truncated index cell"))?;
            let local = index_local_payload_size(usable, payload_len);
            let payload = assemble_payload_ref(pager, usable, data, payload_len, local)?;
            let cell_values = record::parse_with(&payload, pager.header().text_encoding)?;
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
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(pgno) {
            return Err(Error::InvalidDatabase("b-tree page referenced twice"));
        }
        let page = pager.read_page_shared(pgno)?;
        let header = PageHeader::parse(page.as_slice(), pgno)?;
        let usable = pager.header().usable_size();
        validate_page(&page, pgno, header, usable)?;
        match header.kind {
            PAGE_LEAF_TABLE => {
                if header.n_cells == 0 {
                    return Ok(None);
                }
                let pointer = header.cell_pointer(page.as_slice(), header.n_cells - 1)?;
                let cell = &page.as_slice()[pointer..];
                let (_, offset) = varint::read(cell)?;
                let rest = cell
                    .get(offset..)
                    .ok_or(Error::InvalidDatabase("truncated table cell"))?;
                let (rowid, _) = varint::read(rest)?;
                return Ok(Some(rowid.cast_signed()));
            }
            PAGE_INTERIOR_TABLE => pgno = read_be_u32(page.as_slice(), header.header_offset + 8)?,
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
        match self.inner.next_table_cell_ref()? {
            Ok((rowid, payload)) => Some(Ok((rowid, payload.into_owned()))),
            Err(err) => Some(Err(err)),
        }
    }

    /// Returns the next row as `(rowid, record payload)`, borrowing from the
    /// cached page whenever the payload is stored locally.
    #[inline]
    pub fn next_row_ref(&mut self) -> Option<Result<(i64, Cow<'_, [u8]>)>> {
        self.inner.next_table_cell_ref()
    }

    /// Returns the next rowid without reading the record payload.
    #[inline]
    pub fn next_rowid(&mut self) -> Option<Result<i64>> {
        self.inner.next_table_rowid()
    }

    /// Positions the cursor at the first row with rowid >= `rowid`.
    ///
    /// For ascending rowids this advances forward without restarting from the root.
    pub fn seek_rowid(&mut self, rowid: i64) -> Result<()> {
        self.inner.seek_table_rowid(rowid)
    }

    /// Counts rows whose rowid is in the inclusive range `start..=end`.
    ///
    /// The tree is still validated along the path to `start` even when the
    /// range is empty or inverted; cell payloads are never read.
    pub fn count_rows_in_range(
        pager: &'p mut Pager,
        root: u32,
        start: i64,
        end: i64,
    ) -> Result<i64> {
        let mut cursor = Self::seek(pager, root, start)?;
        cursor.inner.count_table_range(end)
    }

    /// Collects rowids in the inclusive range `start..=end` into `out`.
    ///
    /// The cursor is positioned at `start` and then scans rowids only, copying
    /// matching rowids from each leaf in batches. This is faster than calling
    /// [`Self::next_rowid`] per row for bulk deletes and range scans.
    pub fn collect_rowids_in_range(
        pager: &'p mut Pager,
        root: u32,
        start: i64,
        end: i64,
        out: &mut Vec<i64>,
    ) -> Result<()> {
        let mut cursor = Self::seek(pager, root, start)?;
        cursor.inner.collect_table_rowids_until(end, out)
    }

    /// Collects rowids from the current position while rowid <= `end`.
    pub fn collect_rowids_until(&mut self, end: i64, out: &mut Vec<i64>) -> Result<()> {
        self.inner.collect_table_rowids_until(end, out)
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
        let key_info = KeyInfo::empty().with_encoding(pager.header().text_encoding);
        Self::seek_with_key_info(pager, root, probe, &key_info)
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
        match self.inner.next_index_cell_ref()? {
            Ok(payload) => Some(Ok(payload.into_owned())),
            Err(err) => Some(Err(err)),
        }
    }

    /// Returns the next entry's record payload, borrowing from the cached
    /// page whenever the payload is stored locally.
    pub fn next_row_ref(&mut self) -> Option<Result<Cow<'_, [u8]>>> {
        self.inner.next_index_cell_ref()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs, path::PathBuf};

    use crate::{
        error::Error,
        storage::{
            btree_write::{BtreeWriter, TreeKind, create_empty_tree},
            keyinfo::{KeyField, KeyInfo},
            pager::Pager,
            record::{self, Collation, Value},
        },
    };

    use super::*;

    fn temp_pager(name: &str) -> (PathBuf, Pager) {
        let dir =
            std::env::temp_dir().join(format!("rusty-btree-unit-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.db");
        let _ = fs::remove_file(&db);
        let pager = Pager::open_or_create_with(&db, 4096, 0).unwrap();
        (dir, pager)
    }

    #[test]
    fn payload_size_helpers_handle_tiny_usable_sizes() {
        for usable in 0..=40 {
            for payload in [0, 1, 7, 100, 1000, usize::MAX] {
                let _ = local_payload_size(usable, payload);
                let _ = index_local_payload_size(usable, payload);
            }
        }
        // Ordinary sizes still follow the SQLite formula.
        assert_eq!(local_payload_size(4096, 100), 100);
        assert_eq!(index_local_payload_size(4096, 100), 100);
    }

    #[test]
    fn parse_rejects_invalid_page_type() {
        let mut page = vec![0_u8; 512];
        page[0] = 0x01;
        assert!(matches!(
            PageHeader::parse(&page, 2),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn parse_rejects_pointer_array_past_the_page() {
        let mut page = vec![0_u8; 512];
        page[0] = PAGE_LEAF_TABLE;
        page[3..5].copy_from_slice(&300_u16.to_be_bytes());
        assert!(matches!(
            PageHeader::parse(&page, 2),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn cell_pointer_cannot_point_into_the_header() {
        let mut page = vec![0_u8; 512];
        page[0] = PAGE_LEAF_TABLE;
        page[3..5].copy_from_slice(&1_u16.to_be_bytes());
        page[5..7].copy_from_slice(&500_u16.to_be_bytes());
        page[8..10].copy_from_slice(&8_u16.to_be_bytes());
        let header = PageHeader::parse(&page, 2).unwrap();
        assert!(matches!(
            header.cell_pointer(&page, 0),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn validate_rejects_overlapping_cells() {
        let mut page = vec![0_u8; 512];
        page[0] = PAGE_LEAF_TABLE;
        page[3..5].copy_from_slice(&2_u16.to_be_bytes());
        page[5..7].copy_from_slice(&400_u16.to_be_bytes());
        page[8..10].copy_from_slice(&400_u16.to_be_bytes());
        page[10..12].copy_from_slice(&401_u16.to_be_bytes());
        // Two table leaf cells of three bytes each, starting one byte apart.
        page[400] = 1;
        page[401] = 1;
        page[402] = 0x41;
        page[403] = 0x42;
        let header = PageHeader::parse(&page, 2).unwrap();
        assert!(matches!(
            header.validate(&page, 512),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn validate_accepts_non_monotonic_non_overlapping_cells() {
        let mut page = vec![0_u8; 512];
        page[0] = PAGE_LEAF_TABLE;
        page[3..5].copy_from_slice(&3_u16.to_be_bytes());
        page[5..7].copy_from_slice(&400_u16.to_be_bytes());
        // Three two-byte cells stored out of pointer order, without overlap:
        // [404..406), [400..402) and [406..408).
        for (slot, pointer) in [404_u16, 400, 406].into_iter().enumerate() {
            page[8 + slot * 2..10 + slot * 2].copy_from_slice(&pointer.to_be_bytes());
        }
        let header = PageHeader::parse(&page, 2).unwrap();
        assert!(header.validate(&page, 512).is_ok());
    }

    fn leaf_page_with_cells(pointers: &[u16]) -> Vec<u8> {
        let mut page = vec![0_u8; 512];
        page[0] = PAGE_LEAF_TABLE;
        page[3..5].copy_from_slice(&u16::try_from(pointers.len()).unwrap().to_be_bytes());
        page[5..7].copy_from_slice(&400_u16.to_be_bytes());
        for (slot, &pointer) in pointers.iter().enumerate() {
            page[8 + slot * 2..10 + slot * 2].copy_from_slice(&pointer.to_be_bytes());
            let start = usize::from(pointer);
            // Three-byte cell: payload length 1, rowid slot+1, one body byte.
            page[start] = 1;
            page[start + 1] = u8::try_from(slot + 1).unwrap();
            page[start + 2] = b'A';
        }
        page
    }

    #[test]
    fn table_leaf_cell_validation_matches_generic_validation() {
        // Descending addresses are SQLite's normal layout, ascending and
        // non-monotonic pages must be accepted too, and overlaps must be
        // rejected with the same message from both validation paths.
        let cases: &[(&[u16], bool)] = &[
            (&[410, 404, 400], true),
            (&[400, 404, 410], true),
            (&[404, 400, 410], true),
            (&[406, 403, 400], true),
            (&[400, 402, 406], false),
            (&[404, 402], false),
            (&[406, 400, 402], false),
        ];
        for &(pointers, expected_ok) in cases {
            let page = leaf_page_with_cells(pointers);
            let header = PageHeader::parse(&page, 2).unwrap();
            let generic = header.validate(&page, 512).map_err(|err| err.to_string());
            let cells = header
                .validate_table_leaf_cells(&page, 512)
                .map(|cells| cells.len())
                .map_err(|err| err.to_string());
            match generic {
                Ok(()) => {
                    assert!(expected_ok, "generic validation unexpectedly accepted {pointers:?}");
                    assert_eq!(cells, Ok(pointers.len()));
                }
                Err(message) => {
                    assert!(!expected_ok, "generic validation rejected {pointers:?}: {message}");
                    assert_eq!(message, "invalid database: b-tree cells overlap");
                    assert_eq!(cells, Err(message));
                }
            }
        }
    }

    #[test]
    fn table_cursor_rejects_overlapping_leaf_cells() {
        let (dir, mut pager) = temp_pager("overlapping-cursor");
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, b"a").unwrap();
            writer.insert_row(2, b"b").unwrap();
        }
        let original = pager.read_page(root).unwrap();
        let header = PageHeader::parse(&original, root).unwrap();
        let first = header.cell_pointer(&original, 0).unwrap();
        let mut corrupt = original;
        let second_offset = header.cell_pointers + 2;
        corrupt[second_offset..second_offset + 2]
            .copy_from_slice(&u16::try_from(first).unwrap().to_be_bytes());
        pager.write_page(root, &corrupt).unwrap();
        assert!(matches!(
            TableCursor::new(&mut pager, root),
            Err(Error::InvalidDatabase("b-tree cells overlap"))
        ));
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn validate_rejects_freeblock_cycles() {
        let mut page = vec![0_u8; 512];
        page[0] = PAGE_LEAF_TABLE;
        page[1..3].copy_from_slice(&100_u16.to_be_bytes());
        page[5..7].copy_from_slice(&500_u16.to_be_bytes());
        // A freeblock whose next pointer is itself.
        page[100..102].copy_from_slice(&100_u16.to_be_bytes());
        page[102..104].copy_from_slice(&4_u16.to_be_bytes());
        let header = PageHeader::parse(&page, 2).unwrap();
        assert!(matches!(
            header.validate(&page, 512),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn validate_rejects_a_cell_past_the_usable_page() {
        let mut page = vec![0_u8; 512];
        page[0] = PAGE_LEAF_TABLE;
        page[3..5].copy_from_slice(&1_u16.to_be_bytes());
        page[5..7].copy_from_slice(&400_u16.to_be_bytes());
        page[8..10].copy_from_slice(&400_u16.to_be_bytes());
        // A 127-byte local payload plus a rowid cannot fit from offset 400.
        page[400] = 0x7f;
        page[401] = 0x01;
        let header = PageHeader::parse(&page, 2).unwrap();
        assert!(matches!(
            header.validate(&page, 512),
            Err(Error::InvalidDatabase(_))
        ));
    }

    #[test]
    fn huge_payload_length_is_rejected_without_panicking() {
        let (dir, mut pager) = temp_pager("huge-payload");
        let mut cell = varint::encode(u64::MAX);
        cell.push(1); // rowid
        cell.extend_from_slice(&[0_u8; 16]);
        assert!(matches!(
            read_table_leaf_cell(&mut pager, 512, &cell),
            Err(Error::InvalidDatabase(_))
        ));
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn overflow_chain_cycles_and_short_chains_are_errors() {
        let (dir, mut pager) = temp_pager("overflow");
        let page_no = pager.allocate_page().unwrap();
        let usable = pager.header().usable_size();
        let page_size = pager.header().page_size as usize;
        let mut page = vec![0_u8; page_size];
        page[0..4].copy_from_slice(&page_no.to_be_bytes());
        pager.write_page(page_no, &page).unwrap();
        assert!(matches!(
            assemble_overflow(&mut pager, usable, &[], page_no, usable as usize),
            Err(Error::InvalidDatabase(_))
        ));
        // A chain that ends before the payload is complete.
        page[0..4].copy_from_slice(&0_u32.to_be_bytes());
        pager.write_page(page_no, &page).unwrap();
        assert!(matches!(
            assemble_overflow(&mut pager, usable, &[], page_no, usable as usize),
            Err(Error::InvalidDatabase(_))
        ));
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn direct_overflow_read_bypasses_the_page_cache() {
        let (dir, mut pager) = temp_pager("direct-overflow");
        let usable = pager.header().usable_size();
        let page_size = pager.header().page_size as usize;
        let first = pager.allocate_page().unwrap();
        let second = pager.allocate_page().unwrap();
        let chunk = usable as usize - 4;
        let local = [1_u8, 2, 3, 4, 5, 6, 7, 8];
        let payload_len = local.len() + chunk + 16;
        let mut page = vec![0_u8; page_size];
        page[0..4].copy_from_slice(&second.to_be_bytes());
        for (index, byte) in page[4..].iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        pager.write_page(first, &page).unwrap();
        let mut overflow_page = vec![0_u8; page_size];
        overflow_page[0..4].copy_from_slice(&0_u32.to_be_bytes());
        for (index, byte) in overflow_page[4..].iter_mut().enumerate() {
            *byte = 255 - (index % 251) as u8;
        }
        pager.write_page(second, &overflow_page).unwrap();
        pager.commit().unwrap();
        drop(pager);

        let db = dir.join("test.db");
        let mut reader = Pager::open(&db).unwrap();
        let before = reader.cache_counters();
        let payload = assemble_overflow(&mut reader, usable, &local, first, payload_len).unwrap();
        assert_eq!(payload.len(), payload_len);
        assert_eq!(&payload[..local.len()], &local);
        assert_eq!(&payload[local.len()..local.len() + chunk], &page[4..4 + chunk]);
        assert_eq!(&payload[local.len() + chunk..], &overflow_page[4..20]);
        // The direct path neither inserts the overflow pages into the cache
        // nor counts a cache hit or miss.
        assert_eq!(reader.cache_counters(), before);
        assert_eq!(reader.cache_counters().3, 0);

        drop(reader);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dirty_overflow_page_reads_from_the_cache() {
        let (dir, mut pager) = temp_pager("dirty-overflow");
        let usable = pager.header().usable_size();
        let page_size = pager.header().page_size as usize;
        let page_no = pager.allocate_page().unwrap();
        let chunk = usable as usize - 4;
        let local = [1_u8, 2, 3, 4];
        let mut page = vec![0_u8; page_size];
        page[0..4].copy_from_slice(&0_u32.to_be_bytes());
        page[4..4 + chunk].fill(0xAB);
        pager.write_page(page_no, &page).unwrap();

        let before = pager.cache_counters();
        let payload =
            assemble_overflow(&mut pager, usable, &local, page_no, local.len() + chunk).unwrap();
        assert_eq!(&payload[..local.len()], &local);
        assert_eq!(&payload[local.len()..], &vec![0xAB; chunk][..]);
        // The staged page is already in the cache, so the cached read serves
        // it and the dirty database is never read directly from the file.
        let after = pager.cache_counters();
        assert_eq!(after.0, before.0 + 1);
        assert_eq!(after.1, before.1);

        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn borrowed_cursor_rows_borrow_local_and_own_overflow() {
        let (dir, mut pager) = temp_pager("borrowed-rows");
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        let small = b"small".to_vec();
        let large = vec![7_u8; 5000];
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, &small).unwrap();
            writer.insert_row(2, &large).unwrap();
        }
        let mut cursor = TableCursor::new(&mut pager, root).unwrap();
        {
            let (rowid, payload) = cursor.next_row_ref().unwrap().unwrap();
            assert_eq!(rowid, 1);
            assert!(matches!(payload, Cow::Borrowed(_)));
            assert_eq!(payload.as_ref(), small.as_slice());
        }
        {
            let (rowid, payload) = cursor.next_row_ref().unwrap().unwrap();
            assert_eq!(rowid, 2);
            assert!(matches!(payload, Cow::Owned(_)));
            assert_eq!(payload.as_ref(), large.as_slice());
        }
        assert!(cursor.next_row_ref().is_none());

        let mut cursor = TableCursor::new(&mut pager, root).unwrap();
        assert_eq!(cursor.next_row().unwrap().unwrap(), (1, small));
        assert_eq!(cursor.next_row().unwrap().unwrap(), (2, large));
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn table_seek_matches_the_model() {
        let (dir, mut pager) = temp_pager("table-seek");
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        let mut model = BTreeMap::new();
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            for rowid in [5_i64, 1, 9, -3, 7, 0] {
                let payload = vec![rowid as u8; 3];
                writer.insert_row(rowid, &payload).unwrap();
                model.insert(rowid, payload);
            }
        }
        for probe in [-10, -3, -2, 0, 1, 6, 7, 9, 10] {
            let mut cursor = TableCursor::seek(&mut pager, root, probe).unwrap();
            let mut got = Vec::new();
            while let Some(row) = cursor.next_row() {
                got.push(row.unwrap());
            }
            let expected: Vec<_> = model.range(probe..).map(|(&k, v)| (k, v.clone())).collect();
            assert_eq!(got, expected, "probe {probe}");
        }
        // Empty trees: both a fresh cursor and a seek find nothing.
        let empty = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        assert!(
            TableCursor::new(&mut pager, empty)
                .unwrap()
                .next_row()
                .is_none()
        );
        assert!(
            TableCursor::seek(&mut pager, empty, 3)
                .unwrap()
                .next_row()
                .is_none()
        );
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    fn drain_index(
        pager: &mut Pager,
        root: u32,
        probe: &[Value],
        key_info: &KeyInfo,
    ) -> Vec<Vec<Value>> {
        let mut cursor = IndexCursor::seek_with_key_info(pager, root, probe, key_info).unwrap();
        let mut rows = Vec::new();
        while let Some(row) = cursor.next_row() {
            rows.push(record::parse(&row.unwrap()).unwrap());
        }
        rows
    }

    #[test]
    fn index_seek_with_key_info_walks_interior_entries() {
        let (dir, mut pager) = temp_pager("index-seek");
        let root = create_empty_tree(&mut pager, TreeKind::Index).unwrap();
        let key_info = KeyInfo::new(vec![
            KeyField::new(Collation::Binary, false),
            KeyField::new(Collation::NoCase, true),
            KeyField::new(Collation::Binary, false),
            KeyField::new(Collation::Binary, false),
        ]);
        let words = ["alpha", "Beta", "gamma", "DELTA", "beta"];
        let mut entries = Vec::new();
        for i in 0..80_i64 {
            entries.push(vec![
                Value::Integer(i % 7),
                Value::Text(words[(i as usize) % words.len()].to_string()),
                Value::Integer(i),
                Value::Blob(vec![(i & 0xff) as u8; 120]),
            ]);
        }
        {
            let mut writer = BtreeWriter::index_with_key_info(&mut pager, root, key_info.clone());
            for offset in 0..entries.len() {
                let index = (offset * 37) % entries.len();
                writer
                    .insert_entry(&record::encode(&entries[index]))
                    .unwrap();
            }
        }
        let mut sorted = entries.clone();
        sorted.sort_by(|a, b| key_info.compare_values(a, b));
        assert_eq!(drain_index(&mut pager, root, &[], &key_info), sorted);
        for probe in [
            vec![],
            vec![Value::Integer(3)],
            vec![Value::Integer(3), Value::Text("BETA".to_string())],
            vec![Value::Integer(10)],
        ] {
            let expected: Vec<_> = sorted
                .iter()
                .filter(|entry| key_info.compare_values(entry, &probe) != Ordering::Less)
                .cloned()
                .collect();
            assert_eq!(
                drain_index(&mut pager, root, &probe, &key_info),
                expected,
                "probe {probe:?}"
            );
        }
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_cycle_is_an_error_and_recovers_after_repair() {
        let (dir, mut pager) = temp_pager("cursor-cycle");
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            for rowid in 0..400 {
                writer.insert_row(rowid, &[0_u8; 40]).unwrap();
            }
        }
        let original = pager.read_page(root).unwrap();
        let header = PageHeader::parse(&original, root).unwrap();
        assert_eq!(header.kind, PAGE_INTERIOR_TABLE);
        let pointer = header.cell_pointer(&original, 0).unwrap();
        let mut corrupt = original.clone();
        corrupt[pointer..pointer + 4].copy_from_slice(&root.to_be_bytes());
        pager.write_page(root, &corrupt).unwrap();
        {
            let mut cursor = TableCursor::new(&mut pager, root).unwrap();
            let first = cursor.next_row().expect("a row or an error");
            assert!(matches!(first, Err(Error::InvalidDatabase(_))));
        }
        // Repairing the page makes a fresh cursor work again.
        pager.write_page(root, &original).unwrap();
        let mut cursor = TableCursor::new(&mut pager, root).unwrap();
        let mut count = 0;
        while let Some(row) = cursor.next_row() {
            row.unwrap();
            count += 1;
        }
        assert_eq!(count, 400);
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cursor_rejects_a_wrong_page_kind_and_recovers() {
        let (dir, mut pager) = temp_pager("cursor-kind");
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, b"one").unwrap();
        }
        let original = pager.read_page(root).unwrap();
        let mut corrupt = original.clone();
        corrupt[0] = PAGE_INTERIOR_INDEX;
        pager.write_page(root, &corrupt).unwrap();
        assert!(matches!(
            TableCursor::new(&mut pager, root),
            Err(Error::InvalidDatabase(_))
        ));
        pager.write_page(root, &original).unwrap();
        assert!(TableCursor::new(&mut pager, root).is_ok());
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn seek_starts_at_the_matching_cell() {
        use crate::{
            exec::executor,
            storage::record::Value,
        };

        // Direct table cursor and range scan over a multi-page b-tree.
        let (dir, mut pager) = temp_pager("seek-leaf");
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            for rowid in 1..=1000_i64 {
                let payload = record::encode(&[
                    Value::Integer(rowid),
                    Value::Text(format!("row {rowid}")),
                ]);
                writer.insert_row(rowid, &payload).unwrap();
            }
        }
        let mut cursor = TableCursor::seek(&mut pager, root, 317).unwrap();
        let (rowid, _) = cursor.next_row_ref().unwrap().unwrap();
        assert_eq!(rowid, 317);
        let mut cursor = TableCursor::seek(&mut pager, root, 1).unwrap();
        let mut rowids = Vec::new();
        while let Some(row) = cursor.next_row_ref() {
            let (rowid, _) = row.unwrap();
            rowids.push(rowid);
        }
        assert_eq!(rowids, (1..=1000).collect::<Vec<_>>());
        let range =
            crate::storage::table::scan_range(&mut pager, root, Some(300), Some(302)).unwrap();
        assert_eq!(
            range.iter().map(|(rowid, _)| *rowid).collect::<Vec<_>>(),
            vec![300, 301, 302]
        );
        drop(pager);
        let _ = fs::remove_dir_all(dir);

        // SQL rowid-range, full scan, join count and ORDER BY deferred rows.
        let (dir, mut pager) = temp_pager("seek-sql");
        executor::execute_all(
            &mut pager,
            "CREATE TABLE bench(id INTEGER PRIMARY KEY, value INTEGER, text TEXT);
             WITH RECURSIVE n(i) AS (
                 SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000
             )
             INSERT INTO bench(value, text) SELECT i, 'row ' || i FROM n;",
        )
        .unwrap();
        let result = executor::execute(
            &mut pager,
            "SELECT count(*) FROM bench WHERE id BETWEEN 250 AND 750;",
        )
        .unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(501)]]);
        let result = executor::execute(&mut pager, "SELECT count(*) FROM bench;").unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(1000)]]);
        let result = executor::execute(
            &mut pager,
            "SELECT count(*) FROM bench a JOIN bench b ON a.id = b.id WHERE a.id < 500;",
        )
        .unwrap();
        assert_eq!(result.rows, vec![vec![Value::Integer(499)]]);
        let result = executor::execute(
            &mut pager,
            "SELECT text FROM bench ORDER BY text LIMIT 10;",
        )
        .unwrap();
        assert_eq!(result.rows.len(), 10);
        assert_eq!(result.rows[0], vec![Value::Text("row 1".to_owned())]);
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn count_rows_in_range_handles_empty_single_full_inverted_and_multi_page_ranges() {
        let (dir, mut pager) = temp_pager("count-range");
        let empty = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        for (start, end) in [
            (i64::MIN, i64::MAX),
            (5, 10),
            (10, 5),
            (0, 0),
        ] {
            assert_eq!(
                TableCursor::count_rows_in_range(&mut pager, empty, start, end).unwrap(),
                0,
                "empty range {start}..={end}"
            );
        }

        let small = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        let mut model = Vec::new();
        {
            let mut writer = BtreeWriter::table(&mut pager, small);
            for rowid in [-7_i64, 42] {
                let payload =
                    record::encode(&[Value::Integer(rowid), Value::Text(format!("row {rowid}"))]);
                writer.insert_row(rowid, &payload).unwrap();
                model.push(rowid);
            }
        }
        for (start, end) in [
            (42, 42),
            (41, 42),
            (43, 100),
            (-7, -7),
            (i64::MIN, i64::MAX),
            (10, 1),
        ] {
            let expected = model
                .iter()
                .filter(|rowid| **rowid >= start && **rowid <= end)
                .count() as i64;
            assert_eq!(
                TableCursor::count_rows_in_range(&mut pager, small, start, end).unwrap(),
                expected,
                "small range {start}..={end}"
            );
        }

        let big = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        {
            let mut writer = BtreeWriter::table(&mut pager, big);
            for rowid in 1..=1000_i64 {
                let payload =
                    record::encode(&[Value::Integer(rowid), Value::Text(format!("row {rowid}"))]);
                writer.insert_row(rowid, &payload).unwrap();
            }
        }
        let root_page = pager.read_page_shared(big).unwrap();
        assert_eq!(
            PageHeader::parse(root_page.as_slice(), big).unwrap().kind,
            PAGE_INTERIOR_TABLE
        );
        drop(root_page);
        for (start, end) in [
            (1, 1),
            (317, 317),
            (250, 750),
            (990, i64::MAX),
            (i64::MIN, i64::MAX),
            (1001, i64::MAX),
            (750, 250),
            (-5, 10),
        ] {
            let expected = (1..=1000_i64)
                .filter(|rowid| *rowid >= start && *rowid <= end)
                .count() as i64;
            assert_eq!(
                TableCursor::count_rows_in_range(&mut pager, big, start, end).unwrap(),
                expected,
                "multi-page range {start}..={end}"
            );
        }
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn count_rows_in_range_rejects_corrupt_pages() {
        let (dir, mut pager) = temp_pager("count-corrupt");
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, b"a").unwrap();
            writer.insert_row(2, b"b").unwrap();
        }
        let original = pager.read_page(root).unwrap();
        let header = PageHeader::parse(&original, root).unwrap();
        let first = header.cell_pointer(&original, 0).unwrap();

        let mut overlapping = original.clone();
        let second_offset = header.cell_pointers + 2;
        overlapping[second_offset..second_offset + 2]
            .copy_from_slice(&u16::try_from(first).unwrap().to_be_bytes());
        pager.write_page(root, &overlapping).unwrap();
        assert!(matches!(
            TableCursor::count_rows_in_range(&mut pager, root, 1, 2),
            Err(Error::InvalidDatabase("b-tree cells overlap"))
        ));

        let mut wrong_kind = original.clone();
        wrong_kind[header.header_offset] = PAGE_INTERIOR_INDEX;
        pager.write_page(root, &wrong_kind).unwrap();
        assert!(matches!(
            TableCursor::count_rows_in_range(&mut pager, root, 1, 2),
            Err(Error::InvalidDatabase(_))
        ));

        pager.write_page(root, &original).unwrap();
        assert_eq!(
            TableCursor::count_rows_in_range(&mut pager, root, 1, 2).unwrap(),
            2
        );

        // Corruption in a later leaf of a multi-page tree is still reported.
        let large = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        {
            let mut writer = BtreeWriter::table(&mut pager, large);
            for rowid in 1..=400_i64 {
                writer.insert_row(rowid, &[0_u8; 40]).unwrap();
            }
        }
        let large_root = pager.read_page(large).unwrap();
        let large_header = PageHeader::parse(&large_root, large).unwrap();
        assert_eq!(large_header.kind, PAGE_INTERIOR_TABLE);
        let leaf_pgno = child_at(large_root.as_slice(), large_header, 0).unwrap();
        let leaf = pager.read_page(leaf_pgno).unwrap();
        let leaf_header = PageHeader::parse(&leaf, leaf_pgno).unwrap();
        let first = leaf_header.cell_pointer(&leaf, 0).unwrap();
        let mut corrupt_leaf = leaf.clone();
        let second_offset = leaf_header.cell_pointers + 2;
        corrupt_leaf[second_offset..second_offset + 2]
            .copy_from_slice(&u16::try_from(first).unwrap().to_be_bytes());
        pager.write_page(leaf_pgno, &corrupt_leaf).unwrap();
        assert!(matches!(
            TableCursor::count_rows_in_range(&mut pager, large, 1, 400),
            Err(Error::InvalidDatabase(_))
        ));
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn descend_rejects_leaves_at_different_depths() {
        let (dir, mut pager) = temp_pager("depth");
        let root = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        let other = create_empty_tree(&mut pager, TreeKind::Table).unwrap();
        let mut cursor = Cursor::new(&mut pager, root, CursorKind::Table).unwrap();
        cursor.leaf_depth = Some(3);
        assert!(matches!(
            cursor.descend(other),
            Err(Error::InvalidDatabase(_))
        ));
        drop(pager);
        let _ = fs::remove_dir_all(dir);
    }
}
