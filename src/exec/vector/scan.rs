//! Table scans that stream decoded rows in batches.

use crate::{
    error::{Error, Result},
    exec::{
        batch::Batch,
        vector::{
            BatchSource, DEFAULT_BATCH_ROWS,
            aggregate::{HashAggregate, KeylessRawFold, KeylessRawPlan},
            prefilter::{RecordPrefilter, SimpleExactPrefilter, validate_utf8_text},
        },
    },
    storage::{
        btree::{
            PageHeader, TableCursor, PAGE_INTERIOR_TABLE, PAGE_LEAF_TABLE, read_be_u16,
            read_be_u32,
        },
        pager::{PageData, Pager, TextEncoding},
        record::{self, Affinity, FieldTarget, RawField, Value},
        varint,
    },
};

/// What a [`TableScan`] reads.
#[derive(Debug, Clone)]
pub struct ScanSpec {
    /// Table name, for `sqlite3_stmt_scanstatus`.
    pub name: String,
    /// Root page of the table b-tree.
    pub root: u32,
    /// Number of declared columns.
    pub columns: usize,
    /// Declared columns that alias the rowid.
    pub alias_indices: Vec<usize>,
    /// Declared column affinities.
    pub affinities: Vec<Affinity>,
    /// Defaults for columns missing from older records, with affinity applied.
    pub defaults: Vec<(usize, Value)>,
    /// Inclusive lower rowid bound.
    pub start: Option<i64>,
    /// Inclusive upper rowid bound.
    pub end: Option<i64>,
    /// Rows per batch.
    pub batch_rows: usize,
    /// Physical columns to decode, or `None` to decode every column.
    ///
    /// Columns not listed are left as NULL. The batch keeps one column per
    /// declared column so expression column indexes stay aligned.
    pub decode_columns: Option<Vec<usize>>,
    /// Optional conservative predicate evaluated on the raw record payload
    /// before decoding.
    ///
    /// Every column referenced by the prefilter must be a direct stored
    /// column included in the decoded columns; see [`RecordPrefilter`].
    pub prefilter: Option<RecordPrefilter>,
}

impl ScanSpec {
    /// A full scan of a table.
    #[must_use]
    pub fn new(root: u32, columns: usize) -> Self {
        Self {
            name: String::new(),
            root,
            columns,
            alias_indices: Vec::new(),
            affinities: Vec::new(),
            defaults: Vec::new(),
            start: None,
            end: None,
            batch_rows: DEFAULT_BATCH_ROWS,
            decode_columns: None,
            prefilter: None,
        }
    }
}

/// Streams a table b-tree as batches of fully decoded rows.
///
/// Each batch opens a fresh cursor positioned at the next rowid, so no
/// cursor state has to live across batches.
pub struct TableScan {
    spec: ScanSpec,
    targets: Vec<FieldTarget>,
    /// Decoded value index paired with its compact source column.
    decoded_sources: Vec<(usize, usize)>,
    /// Declared column index -> compact source column index.
    ///
    /// Every undecoded column maps to one shared NULL source column, so a
    /// batch only allocates and fills it once.
    column_map: Vec<usize>,
    /// Number of distinct source columns built per batch.
    source_columns: usize,
    /// Whether the compact source columns need remapping to declared order.
    needs_remap: bool,
    /// Union of decoded and prefilter columns when they can be validated and
    /// evaluated in one record walk.
    prefilter_targets: Option<Vec<FieldTarget>>,
    /// Number of physical columns referenced by the prefilter.
    prefilter_column_count: usize,
    /// Reusable per-row decode buffer, always reset to NULL after a row.
    values: Vec<Value>,
    active_defaults: Vec<(usize, Value)>,
    active_aliases: Vec<usize>,
    real_indices: Vec<usize>,
    next_rowid: Option<i64>,
    done: bool,
    /// Whether the decode fields above have been built from `spec`.
    ///
    /// False only for scans from [`TableScan::new_for_count`], whose callers
    /// use [`TableScan::count_rows`] (which reads only `spec`/`done`) and
    /// never build batches; `next_batch` materializes them on demand.
    decode_initialized: bool,
}


/// Builds the merged decode/prefilter field targets when the prefilter is
/// safe to evaluate during the scan; otherwise returns `None`.
fn build_prefilter_targets(
    spec: &ScanSpec,
    targets: &[FieldTarget],
    decoded: &[bool],
) -> Option<Vec<FieldTarget>> {
    let prefilter = spec.prefilter.as_ref()?;
    let all_targets_in_range = targets
        .iter()
        .all(|target| target.out < spec.columns && target.field < spec.columns);
    let prefilter_columns_in_range = prefilter.columns().all(|column| column < spec.columns);
    // An exact prefilter may inspect filter-only columns that are not
    // materialized into the batch; it still validates them from the raw record.
    let prefilter_columns_decoded = prefilter.is_exact()
        || prefilter
            .columns()
            .all(|column| decoded.get(column).copied().unwrap_or(false));
    if !all_targets_in_range || !prefilter_columns_in_range || !prefilter_columns_decoded {
        return None;
    }
    let mut prefilter_slots = vec![NO_PREFILTER; spec.columns];
    for (slot, column) in prefilter.columns().enumerate() {
        prefilter_slots[column] = slot;
    }
    let mut fields: Vec<usize> = targets.iter().map(|target| target.field).collect();
    fields.extend(prefilter.columns());
    fields.sort_unstable();
    fields.dedup();
    Some(
        fields
            .into_iter()
            .map(|field| FieldTarget {
                field,
                out: prefilter_slots[field],
            })
            .collect(),
    )
}

/// Fills defaulted/alias columns for a decoded row and applies REAL
/// affinity to the REAL-typed slots.
fn apply_row_defaults_and_affinity(
    values: &mut [Value],
    active_defaults: &[(usize, Value)],
    active_aliases: &[usize],
    real_indices: &[usize],
    rowid: i64,
    stored: usize,
) {
    for (index, default) in active_defaults {
        if *index >= stored
            && let Some(slot) = values.get_mut(*index)
        {
            *slot = default.clone();
        }
    }
    for &index in active_aliases {
        if let Some(slot) = values.get_mut(index) {
            *slot = Value::Integer(rowid);
        }
    }
    for &index in real_indices {
        if let Some(slot) = values.get_mut(index) {
            *slot = slot.apply_affinity(Affinity::Real);
        }
    }
}

impl TableScan {

    /// Creates a scan with no decode fields built yet.
    fn empty(spec: ScanSpec) -> Self {
        Self {
            spec,
            targets: Vec::new(),
            decoded_sources: Vec::new(),
            column_map: Vec::new(),
            source_columns: 0,
            needs_remap: false,
            prefilter_targets: None,
            prefilter_column_count: 0,
            values: Vec::new(),
            active_defaults: Vec::new(),
            active_aliases: Vec::new(),
            real_indices: Vec::new(),
            next_rowid: None,
            done: false,
            decode_initialized: false,
        }
    }

    /// Builds the decode targets/maps/values/prefilter targets from `spec`.
    fn init_decode_fields(&mut self) {
        let spec = &self.spec;
        let columns = spec.columns;
        let targets: Vec<FieldTarget> = match &spec.decode_columns {
            Some(indices) => indices
                .iter()
                .map(|&field| FieldTarget { field, out: field })
                .collect(),
            None => (0..columns)
                .map(|field| FieldTarget { field, out: field })
                .collect(),
        };
        let mut decoded = vec![false; columns];
        match &spec.decode_columns {
            Some(indices) => {
                for &index in indices {
                    if let Some(slot) = decoded.get_mut(index) {
                        *slot = true;
                    }
                }
            }
            None => decoded.fill(true),
        }
        let mut column_map = vec![0usize; columns];
        let mut source_columns = 0usize;
        let mut null_source = None;
        for (index, &is_decoded) in decoded.iter().enumerate() {
            if is_decoded {
                column_map[index] = source_columns;
                source_columns += 1;
            } else if let Some(null_index) = null_source {
                column_map[index] = null_index;
            } else {
                null_source = Some(source_columns);
                column_map[index] = source_columns;
                source_columns += 1;
            }
        }
        let decoded_sources: Vec<(usize, usize)> = decoded
            .iter()
            .enumerate()
            .filter_map(|(index, &is_decoded)| is_decoded.then_some((index, column_map[index])))
            .collect();
        let needs_remap = column_map
            .iter()
            .enumerate()
            .any(|(index, &source)| index != source);
        let active_defaults: Vec<(usize, Value)> = spec
            .defaults
            .iter()
            .filter(|(index, _)| decoded.get(*index).copied().unwrap_or(false))
            .cloned()
            .collect();
        let active_aliases: Vec<usize> = spec
            .alias_indices
            .iter()
            .copied()
            .filter(|index| decoded.get(*index).copied().unwrap_or(false))
            .collect();
        let real_indices: Vec<usize> = spec
            .affinities
            .iter()
            .enumerate()
            .filter_map(|(index, affinity)| {
                (*affinity == Affinity::Real && decoded.get(index).copied().unwrap_or(false))
                    .then_some(index)
            })
            .collect();
        let values = vec![Value::Null; columns];
        let prefilter_targets = build_prefilter_targets(spec, &targets, &decoded);
        let prefilter_column_count = spec
            .prefilter
            .as_ref()
            .map_or(0, |prefilter| prefilter.columns().count());
        self.targets = targets;
        self.decoded_sources = decoded_sources;
        self.column_map = column_map;
        self.source_columns = source_columns;
        self.needs_remap = needs_remap;
        self.prefilter_targets = prefilter_targets;
        self.prefilter_column_count = prefilter_column_count;
        self.values = values;
        self.active_defaults = active_defaults;
        self.active_aliases = active_aliases;
        self.real_indices = real_indices;
        self.decode_initialized = true;
    }

    /// Builds the decode fields if [`TableScan::new_for_count`] skipped them.
    fn ensure_decode_initialized(&mut self) {
        if !self.decode_initialized {
            self.init_decode_fields();
        }
    }

    /// Creates a scan with decode fields built, ready for batches.
    #[must_use]
    pub fn new(spec: ScanSpec) -> Self {
        let mut scan = Self::empty(spec);
        scan.init_decode_fields();
        scan
    }

    /// Creates a scan for [`TableScan::count_rows`] only.
    ///
    /// `count_rows` (and its callees) read only `spec` and `done` and build
    /// their own prefilter targets locally, so the decode targets/maps/
    /// values are not built. If the scan is unexpectedly used for batches
    /// anyway, `next_batch` builds them on demand.
    #[must_use]
    pub(crate) fn new_for_count(spec: ScanSpec) -> Self {
        Self::empty(spec)
    }

    /// Whether this scan has no row filter beyond an exact raw prefilter.
    pub(crate) fn has_only_exact_prefilter(&self) -> bool {
        self.spec
            .prefilter
            .as_ref()
            .is_none_or(RecordPrefilter::is_exact)
    }

    /// Folds a keyless aggregate directly from raw record payloads.
    ///
    /// Preserves the scan's rowid bounds, exact prefilter, UTF-8/structural
    /// validation order and scan statistics without building batches or
    /// per-row values.
    pub(crate) fn fold_keyless_raw(
        &mut self,
        pager: &mut Pager,
        aggregate: &mut HashAggregate,
        plan: KeylessRawPlan,
    ) -> Result<()> {
        if self.done {
            return Ok(());
        }
        if let (Some(start), Some(end)) = (self.spec.start, self.spec.end)
            && start > end
        {
            self.done = true;
            record_visited_scan(pager, &self.spec.name, 0);
            return Ok(());
        }
        let prefilter = self.spec.prefilter.as_ref();
        if prefilter.is_some_and(|prefilter| !prefilter.is_exact()) {
            return Err(Error::Message(
                "keyless raw fold requires an exact prefilter".into(),
            ));
        }
        let aggregate_column = plan.column();
        if let Some(prefilter) = prefilter
            && prefilter.columns().any(|column| column >= self.spec.columns)
        {
            return Err(Error::Message("prefilter column out of range".into()));
        }
        if let Some(column) = aggregate_column
            && column >= self.spec.columns
        {
            return Err(Error::Message("aggregate column out of range".into()));
        }
        let encoding = pager.header().text_encoding;
        if let Some(simple) = prefilter.and_then(RecordPrefilter::simple_exact) {
            if self.spec.start.is_none()
                && self.spec.end.is_none()
                && let Some((direct_fold, direct_visited)) = fold_direct_simple(
                    pager,
                    self.spec.root,
                    &simple,
                    aggregate_column,
                    encoding,
                    plan,
                )
            {
                direct_fold.apply(aggregate)?;
                record_visited_scan(pager, &self.spec.name, direct_visited);
                return Ok(());
            }
            let mut cursor = match self.spec.start {
                Some(rowid) => TableCursor::seek(pager, self.spec.root, rowid)?,
                None => TableCursor::new(pager, self.spec.root)?,
            };
            let (fold, visited) = fold_simple_cursor_rows(
                &mut cursor,
                self.spec.end,
                &simple,
                aggregate_column,
                encoding,
                plan,
            )?;
            self.done = true;
            fold.apply(aggregate)?;
            record_visited_scan(pager, &self.spec.name, visited);
            return Ok(());
        }
        let (mut targets, prefilter_column_count) =
            build_scan_prefilter_targets(prefilter, self.spec.columns)?;
        if let Some(column) = aggregate_column {
            if column >= self.spec.columns {
                return Err(Error::Message("aggregate column out of range".to_owned()));
            }
            if !targets.iter().any(|target| target.field == column) {
                targets.push(FieldTarget {
                    field: column,
                    out: NO_PREFILTER,
                });
            }
        }

        let encoding = pager.header().text_encoding;
        let mut cursor = open_table_cursor(pager, self.spec.root, self.spec.start)?;
        let validate_text = encoding == TextEncoding::Utf8;
        let (fold, visited) = fold_general_cursor_rows(
            &mut cursor,
            self.spec.end,
            prefilter,
            &targets,
            prefilter_column_count,
            aggregate_column,
            encoding,
            validate_text,
            plan,
        )?;
        self.done = true;
        fold.apply(aggregate)?;
        if !self.spec.name.is_empty() {
            pager.record_scan(
                &self.spec.name,
                None,
                i64::try_from(visited).unwrap_or(i64::MAX),
            );
        }
        Ok(())
    }

    /// Counts rows accepted by the scan's rowid bounds and exact prefilter.
    ///
    /// Preserves record structural validation, exact prefilter evaluation,
    /// scan statistics and error order without building batches or values.
    pub(crate) fn count_rows(&mut self, pager: &mut Pager) -> Result<i64> {
        if self.done {
            return Ok(0);
        }
        if let (Some(start), Some(end)) = (self.spec.start, self.spec.end)
            && start > end
        {
            self.done = true;
            if !self.spec.name.is_empty() {
                pager.record_scan(&self.spec.name, None, 0);
            }
            return Ok(0);
        }
        let prefilter = self.spec.prefilter.as_ref();
        if prefilter.is_some_and(|prefilter| !prefilter.is_exact()) {
            return Err(Error::Message(
                "count scan requires an exact prefilter".to_owned(),
            ));
        }
        let encoding = pager.header().text_encoding;
        if let Some(simple) = prefilter.and_then(RecordPrefilter::simple_exact) {
            if prefilter.is_some_and(|prefilter| {
                prefilter
                    .columns()
                    .any(|column| column >= self.spec.columns)
            }) {
                return Err(Error::Message(
                    "prefilter column out of range".to_owned(),
                ));
            }
            if self.spec.start.is_none() && self.spec.end.is_none() {
                let mut direct_visited = 0usize;
                let mut direct_kept = 0usize;
                let direct = direct_scan_table(pager, self.spec.root, |_rowid, payload| {
                    direct_visited += 1;
                    if simple.matches_record(payload, encoding)? {
                        direct_kept += 1;
                    }
                    Ok(())
                });
                if let Ok(Some(())) = direct {
                    if !self.spec.name.is_empty() {
                        pager.record_scan(
                            &self.spec.name,
                            None,
                            i64::try_from(direct_visited).unwrap_or(i64::MAX),
                        );
                    }
                    return Ok(i64::try_from(direct_kept).unwrap_or(i64::MAX));
                }
            }
            let mut cursor = match self.spec.start {
                Some(rowid) => TableCursor::seek(pager, self.spec.root, rowid)?,
                None => TableCursor::new(pager, self.spec.root)?,
            };
            let (visited, kept) = count_simple_cursor_rows(
                &mut cursor,
                self.spec.end,
                &simple,
                encoding,
            )?;
            self.done = true;
            record_visited_scan(pager, &self.spec.name, visited);
            return Ok(i64::try_from(kept).unwrap_or(i64::MAX));
        }
        let (targets, prefilter_column_count) =
            build_scan_prefilter_targets(prefilter, self.spec.columns)?;

        let mut cursor = open_table_cursor(pager, self.spec.root, self.spec.start)?;
        let (visited, kept) = count_cursor_rows(
            &mut cursor,
            self.spec.end,
            prefilter,
            &targets,
            prefilter_column_count,
            encoding,
        )?;
        self.done = true;
        if !self.spec.name.is_empty() {
            pager.record_scan(
                &self.spec.name,
                None,
                i64::try_from(visited).unwrap_or(i64::MAX),
            );
        }
        Ok(i64::try_from(kept).unwrap_or(i64::MAX))
    }
}

/// Marks a decoded target that has no term in the prefilter.
const NO_PREFILTER: usize = usize::MAX;

/// Reads a cell varint, inlining the common one-, two- and three-byte cases
/// while preserving [`varint::read`]'s error behavior for longer input.
#[inline]
fn read_cell_varint_fast(buf: &[u8]) -> Result<(u64, usize)> {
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

/// One interior frame of the direct table scan.
struct DirectInterior {
    page: PageData,
    header: PageHeader,
    /// Next child index to visit (`0..=n_cells`).
    next: usize,
}

/// Page count at which `VisitedPages` promotes from linear search to a
/// hash set.
///
/// 128 bounds the small-path work tightly — at most 128 comparisons per
/// insert and roughly 8k comparisons in total before promotion, negligible
/// beside the page reads each insert precedes — while keeping tables of up
/// to 128 pages free of hash-table allocation and hashing. Larger (or
/// corrupt/cyclic) trees promote once and stay O(1) per insert, so cycle
/// detection never degrades to quadratic.
const VISITED_PAGES_PROMOTE_THRESHOLD: usize = 128;

/// Visited-page set for `direct_scan_table`'s cycle detection.
///
/// Starts as a `Vec` preallocated for 64 pages (256 bytes: a root/interior
/// path plus a few dozen leaves, one allocation, no hashing — a growing
/// `Vec` at most doubles once before the 128-entry promotion threshold).
/// Promotion collects the `Vec` into a `HashSet`, preserving every entry.
enum VisitedPages {
    Small(Vec<u32>),
    Large(std::collections::HashSet<u32>),
}

impl VisitedPages {
    fn new() -> Self {
        Self::Small(Vec::with_capacity(64))
    }

    /// Inserts `pgno`; returns `true` iff it was not already present,
    /// matching `HashSet::insert` semantics.
    #[inline]
    fn insert(&mut self, pgno: u32) -> bool {
        let mut to_promote: Option<Vec<u32>> = None;
        let inserted = match self {
            Self::Small(pages) => {
                if pages.contains(&pgno) {
                    false
                } else {
                    pages.push(pgno);
                    if pages.len() >= VISITED_PAGES_PROMOTE_THRESHOLD {
                        to_promote = Some(std::mem::take(pages));
                    }
                    true
                }
            }
            Self::Large(set) => set.insert(pgno),
        };
        if let Some(pages) = to_promote {
            *self = Self::Large(pages.into_iter().collect());
        }
        inserted
    }
}

/// Streams every row of a table directly from cached pages, validating leaf
/// pages and extracting local payloads in one pass.
///
/// Returns `Ok(Some(()))` when the whole table was scanned. Any page or cell
/// shape the fast path does not handle (overflow payloads, malformed pages,
/// duplicate pages, mismatched leaf depth) returns `Ok(None)` or `Err` so the
/// caller can fall back to [`TableCursor`] for canonical validation and error
/// behavior.
#[inline]
fn direct_scan_table<F>(pager: &mut Pager, root: u32, mut visit: F) -> Result<Option<()>>
where
    F: FnMut(i64, &[u8]) -> Result<()>,
{
    let usable = pager.header().usable_size();
    let usable_len = direct_usable_len(usable)?;
    let max_local = usable.saturating_sub(35) as usize;
    let mut visited_pages = VisitedPages::new();
    let mut leaf_depth: Option<usize> = None;
    let mut stack: Vec<DirectInterior> = Vec::new();
    let mut pending: Option<u32> = Some(root);
    loop {
        if let Some(pgno) = pending.take() {
            if !visited_pages.insert(pgno) {
                return Ok(None);
            }
            let page = pager.read_page_shared(pgno)?;
            let header = PageHeader::parse(page.as_slice(), pgno)?;
            match header.kind {
                PAGE_LEAF_TABLE => {
                    let depth = stack.len() + 1;
                    if leaf_depth.is_none() {
                        leaf_depth = Some(depth);
                    } else if leaf_depth != Some(depth) {
                        return Ok(None);
                    }
                    let page_bytes = page.as_slice();
                    if usable_len > page_bytes.len() || usable_len < 4 { return Ok(None); }
                    // `PageHeader::parse` already decoded and range-checked
                    // these from the same page bytes; reuse them rather than
                    // re-reading the leaf header on every page.
                    let first_freeblock = header.first_freeblock;
                    let content_start = header.content_start;
                    let cell_pointers = header.cell_pointers;
                    let cell_first = header.cell_first;
                    if !direct_freeblocks_ok(
                        page_bytes,
                        first_freeblock,
                        cell_first,
                        usable_len,
                    )? {
                        return Ok(None);
                    }
                    // Overlap detection: ordinary SQLite leaf pages lay cells
                    // out monotonically (usually descending), so interval
                    // checks alone prove cells are disjoint. Any non-monotonic
                    // or overlapping page falls back to TableCursor, which
                    // runs full validation.
                    let mut cell_order = DirectCellOrder::default();
                    for index in 0..header.n_cells {
                        let offset = cell_pointers + index * 2;
                        let Some(cell_ref) = direct_parse_cell(
                            page_bytes,
                            offset,
                            cell_first,
                            content_start,
                            usable_len,
                            max_local,
                        )?
                        else {
                            return Ok(None);
                        };
                        if !cell_order.observe(cell_ref.pointer, cell_ref.end_abs) {
                            return Ok(None);
                        }
                        let payload = &page_bytes
                            [cell_ref.data_start..cell_ref.data_start + cell_ref.payload_len];
                        if visit(cell_ref.rowid, payload).is_err() {
                            return Ok(None);
                        }
                    }
                }
                PAGE_INTERIOR_TABLE => {
                    header.validate(page.as_slice(), usable)?;
                    stack.push(DirectInterior {
                        page,
                        header,
                        next: 0,
                    });
                }
                _ => return Ok(None),
            }
            continue;
        }
        match stack.last_mut() {
            None => break,
            Some(frame) => {
                if frame.next > frame.header.n_cells {
                    stack.pop();
                    continue;
                }
                let index = frame.next;
                frame.next += 1;
                let child = if index < frame.header.n_cells {
                    let pointer = frame.header.cell_pointer(frame.page.as_slice(), index)?;
                    read_be_u32(frame.page.as_slice(), pointer)?
                } else {
                    read_be_u32(
                        frame.page.as_slice(),
                        frame.header.header_offset + 8,
                    )?
                };
                pending = Some(child);
            }
        }
    }
    Ok(Some(()))
}




/// Converts the page usable size to a host `usize`.
fn direct_usable_len(usable: u32) -> Result<usize> {
    usize::try_from(usable)
        .map_err(|_| Error::InvalidDatabase("usable size does not fit in memory"))
}

/// Parsed location of one direct-scan table cell's payload.
struct DirectCellRef {
    pointer: usize,
    rowid: i64,
    end_abs: usize,
    data_start: usize,
    payload_len: usize,
}

/// Reads and validates one leaf cell pointer and its rowid/payload bounds.
#[allow(clippy::too_many_arguments)]
fn direct_parse_cell(
    page: &[u8],
    pointer_offset: usize,
    cell_first: usize,
    content_start: usize,
    usable_len: usize,
    max_local: usize,
) -> Result<Option<DirectCellRef>> {
    let pointer = usize::from(read_be_u16(page, pointer_offset)?);
    if pointer < cell_first || pointer >= page.len() || pointer < content_start {
        return Ok(None);
    }
    let cell = &page[pointer..];
    let (payload_len, payload_len_size) = read_cell_varint_fast(cell)?;
    let rest = cell
        .get(payload_len_size..)
        .ok_or(Error::InvalidDatabase("truncated table cell"))?;
    let (rowid, rowid_size) = read_cell_varint_fast(rest)?;
    let payload_len = usize::try_from(payload_len)
        .map_err(|_| Error::InvalidDatabase("payload too large"))?;
    if payload_len > max_local {
        return Ok(None);
    }
    let start = payload_len_size + rowid_size;
    let Some(payload_end) = start.checked_add(payload_len) else {
        return Ok(None);
    };
    let Some(end_abs) = pointer.checked_add(payload_end) else {
        return Ok(None);
    };
    if end_abs > usable_len {
        return Ok(None);
    }
    let data_start = pointer + start;
    Ok(Some(DirectCellRef {
        pointer,
        rowid: rowid.cast_signed(),
        end_abs,
        data_start,
        payload_len,
    }))
}

/// Validates the ordering and bounds of a direct-scan leaf page's freeblock chain.
fn direct_freeblocks_ok(
    page: &[u8],
    first_freeblock: usize,
    cell_first: usize,
    usable_len: usize,
) -> Result<bool> {
    let mut freeblock = first_freeblock;
    while freeblock != 0 {
        if freeblock < cell_first || freeblock + 4 > usable_len {
            return Ok(false);
        }
        let next = usize::from(read_be_u16(page, freeblock)?);
        let size = usize::from(read_be_u16(page, freeblock + 2)?);
        if size < 4 || freeblock + size > usable_len {
            return Ok(false);
        }
        if next != 0 && (next <= freeblock || next + 4 > usable_len) {
            return Ok(false);
        }
        freeblock = next;
    }
    Ok(true)
}

/// Tracks whether leaf cells are laid out in a consistent monotonic order,
/// which proves they cannot overlap without a full bitmap check.
#[derive(Default)]
struct DirectCellOrder {
    ordered: bool,
    /// 0 until two cells are seen, then 1 ascending, -1 descending.
    direction: i8,
    prev_start: usize,
    prev_end: usize,
}

impl DirectCellOrder {
    /// Records one cell's absolute byte range; returns `false` on overlap.
    fn observe(&mut self, pointer: usize, end_abs: usize) -> bool {
        if !self.ordered {
            self.ordered = true;
            self.prev_start = pointer;
            self.prev_end = end_abs;
            return true;
        }
        if self.direction == 0 {
            if end_abs <= self.prev_start {
                self.direction = -1;
            } else if pointer >= self.prev_end {
                self.direction = 1;
            } else {
                return false;
            }
            self.prev_start = pointer;
            self.prev_end = end_abs;
            return true;
        }
        if self.direction < 0 {
            if end_abs <= self.prev_start {
                self.prev_start = pointer;
                self.prev_end = end_abs;
                true
            } else {
                false
            }
        } else if pointer >= self.prev_end {
            self.prev_start = pointer;
            self.prev_end = end_abs;
            true
        } else {
            false
        }
    }
}

/// Validates text in every decoded target exactly as eager decode would.
///
/// Only used for UTF-8 databases; UTF-16 decoding never rejects text bytes.
fn validate_decoded_text(payload: &[u8], targets: &[FieldTarget]) -> Result<()> {
    record::visit_fields(payload, targets, |_, raw| {
        if raw.is_text() {
            validate_utf8_text(raw.bytes)?;
        }
        Ok(())
    })
}

/// Validates decoded text and evaluates the prefilter in one record walk.
///
/// `targets` is the union of the decoded and prefilter columns, with
/// `target.out` naming the prefilter column slot (or [`NO_PREFILTER`]).
/// The combined path is only used when every prefilter column is decoded, so
/// every visited target's text is validated here in record order, matching
/// eager decode's error order for UTF-8 databases. Text bytes that were just
/// validated are not validated a second time by `may_match_validated_at`.
fn validate_and_prefilter(
    payload: &[u8],
    targets: &[FieldTarget],
    prefilter: &RecordPrefilter,
    encoding: TextEncoding,
) -> Result<bool> {
    let validate_text = encoding == TextEncoding::Utf8;
    let mut kept = true;
    record::visit_fields(payload, targets, |target, raw| {
        if validate_text && raw.is_text() {
            validate_utf8_text(raw.bytes)?;
        }
        // Validation above still visits later fields after a rejection, so
        // skipping further prefilter terms cannot hide an invalid UTF-8 error.
        if kept
            && target.out != NO_PREFILTER
            && !prefilter.may_match_validated_at(target.out, &raw, encoding)?
        {
            kept = false;
        }
        Ok(())
    })?;
    Ok(kept)
}

/// Validates decoded text and evaluates an exact prefilter in one record
/// walk.
///
/// Every visited text field is validated before evaluation, even after an
/// earlier column rejected the row, so invalid UTF-8 still reports the eager
/// decode error in record order. A prefilter column missing from the record
/// is NULL and never matches a WHERE conjunct, so it stays `false`.
fn validate_and_exact_prefilter(
    payload: &[u8],
    targets: &[FieldTarget],
    prefilter: &RecordPrefilter,
    encoding: TextEncoding,
    prefilter_column_count: usize,
) -> Result<bool> {
    let validate_text = encoding == TextEncoding::Utf8;
    let mut kept = true;
    let mut seen_columns = 0usize;
    record::visit_fields(payload, targets, |target, raw| {
        if validate_text && raw.is_text() {
            validate_utf8_text(raw.bytes)?;
        }
        if target.out != NO_PREFILTER {
            seen_columns += 1;
            if kept && !prefilter.exact_match_validated_at(target.out, &raw, encoding)? {
                kept = false;
            }
        }
        Ok(())
    })?;
    // A prefilter column that is missing from the record is NULL and never
    // satisfies a WHERE conjunct.
    Ok(kept && seen_columns == prefilter_column_count)
}

impl BatchSource for TableScan {
    #[allow(clippy::too_many_lines)]
    fn next_batch(&mut self, pager: &mut Pager) -> Result<Option<Batch>> {
        if self.done {
            return Ok(None);
        }
        if let (Some(start), Some(end)) = (self.spec.start, self.spec.end)
            && start > end
        {
            self.done = true;
            record_visited_scan(pager, &self.spec.name, 0);
            return Ok(None);
        }
        self.ensure_decode_initialized();

        let encoding = pager.header().text_encoding;
        let seek_to = self.next_rowid.or(self.spec.start);
        let batch_rows = self.spec.batch_rows.max(1);
        let end = self.spec.end;
        let prefilter = self.spec.prefilter.as_ref();
        let prefilter_targets = self.prefilter_targets.as_deref();
        let prefilter_column_count = self.prefilter_column_count;
        let targets = &self.targets;
        let has_prefilter = prefilter.is_some();
        let mut cursor = match seek_to {
            Some(rowid) => TableCursor::seek(pager, self.spec.root, rowid)?,
            None => TableCursor::new(pager, self.spec.root)?,
        };
        let mut columns = init_scan_columns(self.source_columns, &self.decoded_sources, batch_rows);
        let has_defaults = !self.active_defaults.is_empty();
        let has_row_adjustments =
            has_defaults || !self.active_aliases.is_empty() || !self.real_indices.is_empty();
        let mut row_count = 0usize;
        let mut visited = 0usize;
        while row_count < batch_rows {
            let Some(row) = cursor.next_row_ref() else {
                self.done = true;
                break;
            };
            let (rowid, payload) = row?;
            if let Some(end) = end
                && rowid > end
            {
                self.done = true;
                break;
            }
            visited += 1;
            let payload = payload.as_ref();
            if let Some(prefilter) = prefilter {
                // Preserve eager decode's first-error behavior, including
                // invalid UTF-8 in decoded text columns the prefilter does
                // not inspect.
                let kept = row_passes_scan_prefilter(
                    payload,
                    prefilter,
                    prefilter_targets,
                    prefilter_column_count,
                    targets,
                    encoding,
                )?;
                if !kept {
                    if let Some(next) = rowid.checked_add(1) {
                        self.next_rowid = Some(next);
                        continue;
                    }
                    self.done = true;
                    break;
                }
            }
            // Every slot was reset to NULL when the previous row moved out.
            let stored = if has_defaults {
                record::field_count(payload)?
            } else {
                0
            };
            // The prefilter walk already validated the complete record, so an
            // empty decode projection has nothing left to check.
            if !(targets.is_empty() && has_prefilter)
                && let Err(error) =
                    record::decode_projected_with(payload, targets, &mut self.values, encoding)
            {
                for &(index, _) in &self.decoded_sources {
                    self.values[index] = Value::Null;
                }
                return Err(error);
            }
            if has_row_adjustments {
                apply_row_defaults_and_affinity(
                    &mut self.values,
                    &self.active_defaults,
                    &self.active_aliases,
                    &self.real_indices,
                    rowid,
                    stored,
                );
            }
            for &(index, source) in &self.decoded_sources {
                let value = std::mem::replace(&mut self.values[index], Value::Null);
                columns[source].push(value);
            }
            row_count += 1;
            if let Some(next) = rowid.checked_add(1) {
                self.next_rowid = Some(next);
            } else {
                self.done = true;
                break;
            }
        }

        record_visited_scan(pager, &self.spec.name, visited);
        if row_count == 0 {
            return Ok(None);
        }
        let batch = assemble_scan_batch(columns, row_count);
        if self.needs_remap {
            Ok(Some(batch.into_project_columns(&self.column_map)))
        } else {
            Ok(Some(batch))
        }
    }
}



/// Records the number of rows visited by a scan when stats collection is on.
fn record_visited_scan(pager: &mut Pager, name: &str, visited: usize) {
    if !name.is_empty() {
        pager.record_scan(name, None, i64::try_from(visited).unwrap_or(i64::MAX));
    }
}

/// Allocates one output column per source column, pre-sizing decoded columns.
fn init_scan_columns(
    source_columns: usize,
    decoded_sources: &[(usize, usize)],
    batch_rows: usize,
) -> Vec<Vec<Value>> {
    let mut columns = vec![Vec::new(); source_columns];
    for &(_, source) in decoded_sources {
        columns[source] = Vec::with_capacity(batch_rows);
    }
    columns
}

/// Pads short columns with NULL and builds the scanned [`Batch`].
fn assemble_scan_batch(
    mut columns: Vec<Vec<Value>>,
    row_count: usize,
) -> Batch {
    if columns.is_empty() {
        return Batch::from_rows(&vec![Vec::new(); row_count]);
    }
    for column in &mut columns {
        if column.len() < row_count {
            column.resize(row_count, Value::Null);
        }
    }
    Batch::from_columns(columns)
}

/// Builds the merged decode/prefilter field targets and the prefilter column
/// count for a scan, validating that every prefilter column is in range.
fn build_scan_prefilter_targets(
    prefilter: Option<&RecordPrefilter>,
    column_count: usize,
) -> Result<(Vec<FieldTarget>, usize)> {
    let Some(prefilter) = prefilter else {
        return Ok((Vec::new(), 0));
    };
    let mut prefilter_slots = vec![NO_PREFILTER; column_count];
    let mut target_fields = Vec::new();
    for (slot, column) in prefilter.columns().enumerate() {
        let Some(entry) = prefilter_slots.get_mut(column) else {
            return Err(Error::Message(
                "prefilter column out of range".to_owned(),
            ));
        };
        *entry = slot;
        target_fields.push(column);
    }
    target_fields.sort_unstable();
    target_fields.dedup();
    let targets = target_fields
        .into_iter()
        .map(|field| FieldTarget {
            field,
            out: prefilter_slots[field],
        })
        .collect();
    Ok((targets, prefilter.columns().count()))
}


/// Evaluates the scan prefilter for one payload, preserving eager-decode
/// validation of decoded text columns the prefilter does not inspect.
fn row_passes_scan_prefilter(
    payload: &[u8],
    prefilter: &RecordPrefilter,
    prefilter_targets: Option<&[FieldTarget]>,
    prefilter_column_count: usize,
    decode_targets: &[FieldTarget],
    encoding: TextEncoding,
) -> Result<bool> {
    if let Some(prefilter_targets) = prefilter_targets {
        if prefilter.is_exact() {
            validate_and_exact_prefilter(
                payload,
                prefilter_targets,
                prefilter,
                encoding,
                prefilter_column_count,
            )
        } else {
            validate_and_prefilter(payload, prefilter_targets, prefilter, encoding)
        }
    } else {
        if encoding == TextEncoding::Utf8 {
            validate_decoded_text(payload, decode_targets)?;
        }
        prefilter.matches(payload, encoding)
    }
}


/// Opens a table cursor at the optional starting rowid (or the first row).
fn open_table_cursor(
    pager: &mut Pager,
    root: u32,
    start: Option<i64>,
) -> Result<TableCursor<'_>> {
    match start {
        Some(rowid) => TableCursor::seek(pager, root, rowid),
        None => TableCursor::new(pager, root),
    }
}

/// Walks a table cursor over the requested rowid range, counting rows that
/// pass the exact prefilter (or validating records when none is present).
fn count_cursor_rows(
    cursor: &mut TableCursor<'_>,
    end: Option<i64>,
    prefilter: Option<&RecordPrefilter>,
    targets: &[FieldTarget],
    prefilter_column_count: usize,
    encoding: TextEncoding,
) -> Result<(usize, usize)> {
    let mut visited = 0usize;
    let mut kept = 0usize;
    while let Some(row) = cursor.next_row_ref() {
        let (rowid, payload) = row?;
        if let Some(end) = end
            && rowid > end
        {
            break;
        }
        visited += 1;
        let payload = payload.as_ref();
        if let Some(prefilter) = prefilter {
            if !validate_and_exact_prefilter(
                payload,
                targets,
                prefilter,
                encoding,
                prefilter_column_count,
            )? {
                continue;
            }
        } else {
            record::visit_fields(payload, &[], |_, _| Ok(()))?;
        }
        kept += 1;
    }
    Ok((visited, kept))
}



/// Walks a cursor counting records accepted by a simple exact prefilter.
fn count_simple_cursor_rows(
    cursor: &mut TableCursor<'_>,
    end: Option<i64>,
    simple: &SimpleExactPrefilter,
    encoding: TextEncoding,
) -> Result<(usize, usize)> {
    let mut visited = 0usize;
    let mut kept = 0usize;
    while let Some(row) = cursor.next_row_ref() {
        let (rowid, payload) = row?;
        if let Some(end) = end
            && rowid > end
        {
            break;
        }
        visited += 1;
        if simple.matches_record(payload.as_ref(), encoding)? {
            kept += 1;
        }
    }
    Ok((visited, kept))
}

/// Attempts a direct page scan fold for a simple exact prefilter.
///
/// Returns `None` when the direct walker rejects the page, in which case the
/// caller falls back to a cursor scan.
fn fold_direct_simple(
    pager: &mut Pager,
    root: u32,
    simple: &SimpleExactPrefilter,
    aggregate_column: Option<usize>,
    encoding: TextEncoding,
    plan: KeylessRawPlan,
) -> Option<(KeylessRawFold, usize)> {
    let mut direct_visited = 0usize;
    let mut direct_fold = KeylessRawFold::new(plan);
    let direct = direct_scan_table(pager, root, |_rowid, payload| {
        direct_visited += 1;
        if let Some(column) = aggregate_column {
            let (kept, raw) = simple.match_record_with_column(payload, column, encoding)?;
            if kept {
                direct_fold.fold(raw.as_ref(), encoding)?;
            }
        } else if simple.matches_record(payload, encoding)? {
            direct_fold.fold(None, encoding)?;
        }
        Ok(())
    });
    if let Ok(Some(())) = direct {
        Some((direct_fold, direct_visited))
    } else {
        None
    }
}

/// Folds rows from a cursor through a simple exact prefilter.
fn fold_simple_cursor_rows(
    cursor: &mut TableCursor<'_>,
    end: Option<i64>,
    simple: &SimpleExactPrefilter,
    aggregate_column: Option<usize>,
    encoding: TextEncoding,
    plan: KeylessRawPlan,
) -> Result<(KeylessRawFold, usize)> {
    let mut visited = 0usize;
    let mut fold = KeylessRawFold::new(plan);
    while let Some(row) = cursor.next_row_ref() {
        let (rowid, payload) = row?;
        if let Some(end) = end
            && rowid > end
        {
            break;
        }
        visited += 1;
        let payload = payload.as_ref();
        if let Some(column) = aggregate_column {
            let (kept, raw) = simple.match_record_with_column(payload, column, encoding)?;
            if kept {
                fold.fold(raw.as_ref(), encoding)?;
            }
        } else if simple.matches_record(payload, encoding)? {
            fold.fold(None, encoding)?;
        }
    }
    Ok((fold, visited))
}



/// Folds rows from a cursor through the general exact-prefilter projection.
#[allow(clippy::too_many_arguments)]
fn fold_general_cursor_rows(
    cursor: &mut TableCursor<'_>,
    end: Option<i64>,
    prefilter: Option<&RecordPrefilter>,
    targets: &[FieldTarget],
    prefilter_column_count: usize,
    aggregate_column: Option<usize>,
    encoding: TextEncoding,
    validate_text: bool,
    plan: KeylessRawPlan,
) -> Result<(KeylessRawFold, usize)> {
    let mut visited = 0usize;
    let mut fold = KeylessRawFold::new(plan);
    while let Some(row) = cursor.next_row_ref() {
        let (rowid, payload) = row?;
        if let Some(end) = end
            && rowid > end
        {
            break;
        }
        visited += 1;
        let payload = payload.as_ref();
        if aggregate_column.is_none() {
            if let Some(prefilter) = prefilter {
                if !validate_and_exact_prefilter(
                    payload,
                    targets,
                    prefilter,
                    encoding,
                    prefilter_column_count,
                )? {
                    continue;
                }
            } else {
                record::visit_fields(payload, &[], |_, _| Ok(()))?;
            }
            fold.fold(None, encoding)?;
            continue;
        }
        let mut kept = true;
        let mut seen_prefilter = 0usize;
        let mut raw: Option<RawField<'_>> = None;
        record::visit_fields(payload, targets, |target, field| {
            if validate_text && field.is_text() {
                validate_utf8_text(field.bytes)?;
            }
            if target.out != NO_PREFILTER {
                seen_prefilter += 1;
                if kept
                    && !prefilter
                        .expect("prefilter slot requires a prefilter")
                        .exact_match_validated_at(target.out, &field, encoding)?
                {
                    kept = false;
                }
            }
            if Some(field.field) == aggregate_column {
                raw = Some(field);
            }
            Ok(())
        })?;
        if prefilter.is_some() && seen_prefilter != prefilter_column_count {
            kept = false;
        }
        if kept {
            fold.fold(raw.as_ref(), encoding)?;
        }
    }
    Ok((fold, visited))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        error::Error,
        exec::{
            executor,
            vector::{
                ColumnLayout, drain,
                aggregate::{AggregateSpec, HashAggregate},
                filter::Filter,
            },
        },
        sql::{
            ast::{BinaryOp, Expr, Statement},
            parser,
        },
        storage::{btree_write::BtreeWriter, record::Collation, table},
    };

    fn layout(columns: &[&str], affinities: &[Affinity]) -> ColumnLayout {
        ColumnLayout {
            table: "t".to_owned(),
            columns: columns.iter().map(|column| (*column).to_owned()).collect(),
            collations: vec![Collation::Binary; columns.len()],
            affinities: affinities.to_vec(),
            has_rowid: true,
        }
    }

    fn filter_for(sql: &str, layout: &ColumnLayout) -> Filter {
        let statement = parser::parse_statement(&format!("SELECT * FROM t WHERE {sql}")).unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected a select");
        };
        Filter::compile(select.filter.as_ref().unwrap(), layout)
    }

    fn temp_db(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rusty-sqlite-vector-scan-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("scan.db");
        let _ = std::fs::remove_file(&db);
        db
    }

    fn root_of(pager: &mut Pager, name: &str) -> u32 {
        pager
            .schema_entries()
            .unwrap()
            .iter()
            .find(|entry| entry.name == name)
            .unwrap()
            .root_page
    }

    #[test]
    fn scan_matches_table_scan() {
        let db = temp_db("plain");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a, b, c); INSERT INTO t VALUES (1, 'x', NULL), (2, 'y', 3.5), (3, 'z', 9);",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let expected: Vec<Vec<Value>> = table::scan(&mut pager, root)
            .unwrap()
            .into_iter()
            .map(|(_, values)| values)
            .collect();

        let mut scan = TableScan::new(ScanSpec {
            batch_rows: 2,
            ..ScanSpec::new(root, 3)
        });
        let actual = drain(&mut scan, &mut pager).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn scan_covers_all_serial_types() {
        let db = temp_db("direct-serial-types");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a,b,c,d,e,f,g,h,i,j,k,l);",
        )
        .unwrap();
        let root = root_of(&mut pager, "t");
        let row1 = record::encode(&[
            Value::Null,
            Value::Integer(-1),
            Value::Integer(-32_768),
            Value::Integer(-8_388_608),
            Value::Integer(i64::from(i32::MIN)),
            Value::Integer(-(1i64 << 39)),
            Value::Integer(i64::MIN),
            Value::Real(1.5),
            Value::Integer(0),
            Value::Integer(1),
            Value::Text("héllo".to_owned()),
            Value::Blob(vec![1, 2, 3]),
        ]);
        // Reserved serial types 10 and 11, plus missing trailing fields.
        let row2 = vec![3, 10, 11];
        // Zero-length TEXT and BLOB bodies.
        let row3 = vec![3, 13, 12];
        // A stored NaN REAL decodes as NULL.
        let mut row4 = vec![2, 7];
        row4.extend_from_slice(&f64::NAN.to_be_bytes());
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, &row1).unwrap();
            writer.insert_row(2, &row2).unwrap();
            writer.insert_row(3, &row3).unwrap();
            writer.insert_row(4, &row4).unwrap();
        }

        let mut spec = ScanSpec::new(root, 12);
        spec.batch_rows = 3;
        let drained = drain(&mut TableScan::new(spec), &mut pager).unwrap();
        let nulls = vec![Value::Null; 12];
        let mut row3_expected = vec![Value::Null; 12];
        row3_expected[0] = Value::Text(String::new());
        row3_expected[1] = Value::Blob(Vec::new());
        assert_eq!(
            drained,
            vec![
                vec![
                    Value::Null,
                    Value::Integer(-1),
                    Value::Integer(-32_768),
                    Value::Integer(-8_388_608),
                    Value::Integer(i64::from(i32::MIN)),
                    Value::Integer(-(1i64 << 39)),
                    Value::Integer(i64::MIN),
                    Value::Real(1.5),
                    Value::Integer(0),
                    Value::Integer(1),
                    Value::Text("héllo".to_owned()),
                    Value::Blob(vec![1, 2, 3]),
                ],
                nulls.clone(),
                row3_expected,
                nulls.clone(),
            ]
        );

        // Projecting only TEXT/BLOB still reports missing fields as NULL.
        let mut spec = ScanSpec::new(root, 12);
        spec.decode_columns = Some(vec![10, 11]);
        spec.batch_rows = 2;
        let drained = drain(&mut TableScan::new(spec), &mut pager).unwrap();
        let mut row1_expected = nulls.clone();
        row1_expected[10] = Value::Text("héllo".to_owned());
        row1_expected[11] = Value::Blob(vec![1, 2, 3]);
        assert_eq!(
            drained,
            vec![row1_expected, nulls.clone(), nulls.clone(), nulls]
        );
    }

    #[test]
    fn scan_applies_defaults_aliases_and_real_affinity() {
        let db = temp_db("direct-fallbacks");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, x REAL, y INTEGER DEFAULT 7); \
             INSERT INTO t(id, x) VALUES (1, 5), (2, 2.5);",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let mut spec = ScanSpec::new(root, 3);
        spec.alias_indices = vec![0];
        spec.affinities = vec![Affinity::Integer, Affinity::Real, Affinity::Integer];
        spec.defaults = vec![(2, Value::Integer(7))];
        spec.batch_rows = 1;
        let rows = drain(&mut TableScan::new(spec), &mut pager).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![
                    Value::Integer(1),
                    Value::Real(5.0),
                    Value::Integer(7),
                ],
                vec![
                    Value::Integer(2),
                    Value::Real(2.5),
                    Value::Integer(7),
                ],
            ]
        );

        // Decoding only the REAL column still takes the fallback path for
        // its affinity conversion.
        let mut spec = ScanSpec::new(root, 3);
        spec.alias_indices = vec![0];
        spec.affinities = vec![Affinity::Integer, Affinity::Real, Affinity::Integer];
        spec.decode_columns = Some(vec![1]);
        spec.batch_rows = 1;
        let rows = drain(&mut TableScan::new(spec), &mut pager).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![Value::Null, Value::Real(5.0), Value::Null],
                vec![Value::Null, Value::Real(2.5), Value::Null],
            ]
        );
    }

    fn raw_scan_error(
        name: &str,
        payload: &[u8],
        decode_columns: Option<Vec<usize>>,
    ) -> Error {
        let db = temp_db(name);
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a, b, c);").unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, payload).unwrap();
        }
        let mut spec = ScanSpec::new(root, 3);
        spec.decode_columns = decode_columns;
        spec.batch_rows = 1;
        let mut scan = TableScan::new(spec);
        drain(&mut scan, &mut pager).unwrap_err()
    }

    #[test]
    fn scan_reports_malformed_records() {
        let cases: &[(&str, &[u8], &str)] = &[
            ("direct-empty", &[], "truncated varint"),
            ("direct-zero-header", &[0], "record header size out of range"),
            ("direct-large-header", &[5, 0], "record header size out of range"),
            ("direct-truncated", &[2, 4], "record body truncated"),
            ("direct-truncated-real", &[2, 7, 0, 0], "record body truncated"),
        ];
        for (name, payload, expected) in cases {
            let error = raw_scan_error(name, payload, Some(vec![0]));
            match error {
                Error::InvalidDatabase(reason) => assert_eq!(reason, *expected, "{name}"),
                other => panic!("{name}: unexpected error {other:?}"),
            }
        }

        let error = raw_scan_error("direct-invalid-utf8", &[2, 15, 0x80], Some(vec![0]));
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );
        let error = raw_scan_error("direct-invalid-utf8-multi", &[3, 0, 15, 0x80], Some(vec![0, 1]));
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );
    }

    #[test]
    fn scan_reads_utf16_text() {
        for (tag, pragma, encoding) in [
            ("le", "UTF-16le", TextEncoding::Utf16Le),
            ("be", "UTF-16be", TextEncoding::Utf16Be),
        ] {
            let db = temp_db(&format!("direct-utf16-{tag}"));
            {
                let mut pager = Pager::open_or_create(&db).unwrap();
                executor::execute_all(
                    &mut pager,
                    &format!(
                        "PRAGMA encoding='{pragma}';
                         CREATE TABLE t(a TEXT, b INTEGER);
                         INSERT INTO t VALUES ('héllo', 7), ('x', 2);"
                    ),
                )
                .unwrap();
            }
            let mut pager = Pager::open(&db).unwrap();
            assert_eq!(pager.header().text_encoding, encoding);
            let root = root_of(&mut pager, "t");
            let mut spec = ScanSpec::new(root, 2);
            spec.batch_rows = 1;
            let rows = drain(&mut TableScan::new(spec), &mut pager).unwrap();
            assert_eq!(
                rows,
                vec![
                    vec![Value::Text("héllo".to_owned()), Value::Integer(7)],
                    vec![Value::Text("x".to_owned()), Value::Integer(2)],
                ]
            );
        }
    }

    #[test]
    fn restores_real_affinity_and_rowid_aliases() {
        let db = temp_db("real");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE r(id INTEGER PRIMARY KEY, x REAL); INSERT INTO r VALUES (7, 5), (8, 2.5);",
        )
        .unwrap();

        let root = root_of(&mut pager, "r");
        let mut spec = ScanSpec::new(root, 2);
        spec.alias_indices = vec![0];
        spec.affinities = vec![Affinity::Integer, Affinity::Real];
        let mut scan = TableScan::new(spec);
        let rows = drain(&mut scan, &mut pager).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![Value::Integer(7), Value::Real(5.0)],
                vec![Value::Integer(8), Value::Real(2.5)],
            ]
        );
    }

    #[test]
    fn honors_rowid_bounds() {
        let db = temp_db("bounds");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(x); INSERT INTO t VALUES (10), (20), (30), (40);",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let mut spec = ScanSpec::new(root, 1);
        spec.start = Some(2);
        spec.end = Some(3);
        spec.batch_rows = 1;
        let mut scan = TableScan::new(spec);
        let rows = drain(&mut scan, &mut pager).unwrap();
        assert_eq!(
            rows,
            vec![vec![Value::Integer(20)], vec![Value::Integer(30)]]
        );
    }

    #[test]
    fn decode_columns_skips_unlisted_defaults_aliases_and_affinity() {
        let db = temp_db("decode-columns");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INTEGER DEFAULT 7); \
             INSERT INTO t(a) VALUES ('x'), ('y');",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let mut spec = ScanSpec::new(root, 3);
        spec.alias_indices = vec![0];
        spec.affinities = vec![Affinity::Integer, Affinity::Text, Affinity::Integer];
        spec.defaults = vec![(2, Value::Integer(7))];
        spec.decode_columns = Some(vec![1]);
        spec.batch_rows = 1;
        let mut scan = TableScan::new(spec);
        let rows = drain(&mut scan, &mut pager).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![Value::Null, Value::Text("x".into()), Value::Null],
                vec![Value::Null, Value::Text("y".into()), Value::Null],
            ]
        );

        let mut spec = ScanSpec::new(root, 3);
        spec.alias_indices = vec![0];
        spec.affinities = vec![Affinity::Integer, Affinity::Text, Affinity::Integer];
        spec.defaults = vec![(2, Value::Integer(7))];
        spec.decode_columns = Some(vec![0, 2]);
        let mut scan = TableScan::new(spec);
        let rows = drain(&mut scan, &mut pager).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![Value::Integer(1), Value::Null, Value::Integer(7)],
                vec![Value::Integer(2), Value::Null, Value::Integer(7)],
            ]
        );
    }

    #[test]
    fn undecoded_columns_share_one_null_source() {
        let db = temp_db("shared-null");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a, b, c); INSERT INTO t VALUES (1, 'x', 'p'), (2, 'y', 'q'), (3, 'z', 'r');",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let mut spec = ScanSpec::new(root, 3);
        spec.decode_columns = Some(vec![1]);
        spec.batch_rows = 2;
        let mut scan = TableScan::new(spec);

        let first = scan.next_batch(&mut pager).unwrap().unwrap();
        assert_eq!(first.width(), 3);
        assert_eq!(first.len(), 2);
        let a = first.physical_column(0).unwrap();
        let b = first.physical_column(1).unwrap();
        let c = first.physical_column(2).unwrap();
        assert_eq!(a, &[Value::Null, Value::Null]);
        assert_eq!(b, &[Value::Text("x".into()), Value::Text("y".into())]);
        assert_eq!(c, &[Value::Null, Value::Null]);
        assert!(std::ptr::eq(a.as_ptr(), c.as_ptr()));
        assert_eq!(
            first.rows(),
            vec![
                vec![Value::Null, Value::Text("x".into()), Value::Null],
                vec![Value::Null, Value::Text("y".into()), Value::Null],
            ]
        );

        let second = scan.next_batch(&mut pager).unwrap().unwrap();
        assert_eq!(second.width(), 3);
        assert_eq!(second.len(), 1);
        assert_eq!(
            second.rows(),
            vec![vec![
                Value::Null,
                Value::Text("z".into()),
                Value::Null
            ]]
        );
        assert!(scan.next_batch(&mut pager).unwrap().is_none());
    }

    #[test]
    fn prefilter_rejects_non_matching_rows_and_matches_full_filter() {
        let db = temp_db("prefilter-matches");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a INTEGER, b TEXT); \
             INSERT INTO t VALUES (1, 'apple'), (2, 'banana'), (3, 'apricot'), \
             (4, 'cherry'), (5, 'avocado'), (6, 'apricot');",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let layout = layout(&["a", "b"], &[Affinity::Integer, Affinity::Text]);
        let filter = filter_for("a > 1 AND b LIKE 'a%'", &layout);
        let prefilter = filter.prefilter(&layout).unwrap();
        assert_eq!(prefilter.columns().collect::<Vec<_>>(), vec![0, 1]);

        let mut expected = Vec::new();
        let mut spec = ScanSpec::new(root, 2);
        spec.batch_rows = 2;
        let mut base = TableScan::new(spec);
        while let Some(batch) = base.next_batch(&mut pager).unwrap() {
            let kept = filter.apply(&batch, &layout).unwrap();
            expected.extend(kept.rows());
        }

        let mut spec = ScanSpec::new(root, 2);
        spec.batch_rows = 2;
        spec.prefilter = Some(prefilter);
        let actual = drain(&mut TableScan::new(spec), &mut pager).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            actual,
            vec![
                vec![Value::Integer(3), Value::Text("apricot".into())],
                vec![Value::Integer(5), Value::Text("avocado".into())],
                vec![Value::Integer(6), Value::Text("apricot".into())],
            ]
        );
    }

    #[test]
    fn prefilter_advances_rowid_across_batches_and_skips() {
        let db = temp_db("prefilter-rowid");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER); \
             INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6);",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_between_int(1, 2, 5, false));
        let mut spec = ScanSpec::new(root, 2);
        spec.alias_indices = vec![0];
        spec.affinities = vec![Affinity::Integer, Affinity::Integer];
        spec.batch_rows = 2;
        spec.prefilter = Some(prefilter);
        let mut scan = TableScan::new(spec);

        // Row 1 is skipped inside the first batch call.
        let first = scan.next_batch(&mut pager).unwrap().unwrap();
        assert_eq!(
            first.rows(),
            vec![
                vec![Value::Integer(2), Value::Integer(2)],
                vec![Value::Integer(3), Value::Integer(3)],
            ]
        );
        assert_eq!(scan.next_rowid, Some(4));

        let second = scan.next_batch(&mut pager).unwrap().unwrap();
        assert_eq!(
            second.rows(),
            vec![
                vec![Value::Integer(4), Value::Integer(4)],
                vec![Value::Integer(5), Value::Integer(5)],
            ]
        );
        assert_eq!(scan.next_rowid, Some(6));

        // Row 6 is skipped, leaving no rows for the final batch.
        assert!(scan.next_batch(&mut pager).unwrap().is_none());
        assert!(scan.done);
    }

    #[test]
    fn scan_stats_count_prefilter_skipped_rows() {
        let db = temp_db("scanstats-skipped");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER); \
             INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6);",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_between_int(1, 2, 5, false));
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        spec.alias_indices = vec![0];
        spec.affinities = vec![Affinity::Integer, Affinity::Integer];
        spec.batch_rows = 2;
        spec.prefilter = Some(prefilter);
        let mut scan = TableScan::new(spec);
        let rows = drain(&mut scan, &mut pager).unwrap();
        assert_eq!(rows.len(), 4);
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 6);
    }

    #[test]
    fn scan_stats_record_prefiltered_batch_with_no_retained_rows() {
        let db = temp_db("scanstats-none-retained");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v INTEGER); \
             INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6);",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_between_int(1, 100, 200, false));
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        spec.alias_indices = vec![0];
        spec.affinities = vec![Affinity::Integer, Affinity::Integer];
        spec.batch_rows = 2;
        spec.prefilter = Some(prefilter);
        let mut scan = TableScan::new(spec);
        assert!(scan.next_batch(&mut pager).unwrap().is_none());
        assert!(scan.done);
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 6);
    }

    #[test]
    fn scan_stats_record_empty_scan() {
        let db = temp_db("scanstats-empty");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(x);").unwrap();

        let root = root_of(&mut pager, "t");
        let mut spec = ScanSpec::new(root, 1);
        spec.name = "t".to_owned();
        let mut scan = TableScan::new(spec);
        assert!(scan.next_batch(&mut pager).unwrap().is_none());
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 0);
    }

    fn corrupt_scan(name: &str, payload: &[u8], prefilter: RecordPrefilter) -> Error {
        let db = temp_db(name);
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a TEXT, b INTEGER);").unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, payload).unwrap();
        }
        let mut spec = ScanSpec::new(root, 2);
        spec.batch_rows = 1;
        spec.prefilter = Some(prefilter);
        let mut scan = TableScan::new(spec);
        drain(&mut scan, &mut pager).unwrap_err()
    }

    #[test]
    fn prefilter_preserves_decode_validation_errors() {
        // Field 0 is invalid UTF-8 text (not referenced by the prefilter),
        // field 1 is integer 5, so the prefilter rejects the row. Eager decode
        // still reports the field-0 text error first.
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_compare_int(1, BinaryOp::Eq, 1, false));
        let error = corrupt_scan(
            "prefilter-utf8-before-reject",
            &[0x03, 15, 1, 0x80, 0x05],
            prefilter,
        );
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );

        // Field 0 is integer 999 (rejected by the prefilter), field 1 is
        // invalid UTF-8 text. Eager decode validates every decoded field.
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_compare_int(0, BinaryOp::Eq, 1, false));
        let error = corrupt_scan(
            "prefilter-utf8-after-reject",
            &[0x03, 2, 15, 0x03, 0xE7, 0x80],
            prefilter,
        );
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );

        // Field 0 is integer 5 (rejected by the prefilter), field 1 is
        // structurally truncated. Structural errors are never hidden.
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_compare_int(0, BinaryOp::Eq, 999, false));
        let error = corrupt_scan(
            "prefilter-structural-after-reject",
            &[0x03, 1, 4, 0x05],
            prefilter,
        );
        assert!(
            matches!(error, Error::InvalidDatabase("record body truncated")),
            "{error:?}"
        );

        // Invalid UTF-8 in field 0 precedes a structural error in field 1,
        // matching eager decode's record-order error.
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_compare_int(1, BinaryOp::Eq, 1, false));
        let error = corrupt_scan("prefilter-error-order", &[0x03, 15, 4, 0x80], prefilter);
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );
    }

    #[test]
    fn validated_like_prefilter_preserves_invalid_utf8_errors() {
        // Field 0 is invalid UTF-8 inspected by a LIKE prefilter term, so the
        // combined prefilter walk evaluates it with text validation disabled.
        let db = temp_db("prefilter-like-invalid-utf8");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a TEXT, b INTEGER);").unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, &[0x03, 15, 1, 0x80, 0x05]).unwrap();
        }
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_like_prefix(0, "row 1"));
        let mut spec = ScanSpec::new(root, 2);
        spec.batch_rows = 1;
        spec.prefilter = Some(prefilter);
        let mut scan = TableScan::new(spec);
        assert!(scan.prefilter_targets.is_some());
        let error = drain(&mut scan, &mut pager).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );

        // Eager decode of the same record reports the identical error.
        let mut spec = ScanSpec::new(root, 2);
        spec.batch_rows = 1;
        let eager = drain(&mut TableScan::new(spec), &mut pager).unwrap_err();
        assert!(
            matches!(eager, Error::Unsupported("non-UTF-8 text")),
            "{eager:?}"
        );

        // An earlier integer rejection must still validate the later text
        // column inspected by the LIKE term.
        let db = temp_db("prefilter-like-invalid-utf8-after-reject");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a INTEGER, b TEXT);").unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, &[0x03, 1, 15, 0x05, 0x80]).unwrap();
        }
        let mut prefilter = RecordPrefilter::new();
        assert!(prefilter.add_compare_int(0, BinaryOp::Eq, 1, false));
        assert!(prefilter.add_like_prefix(1, "row 1"));
        let mut spec = ScanSpec::new(root, 2);
        spec.batch_rows = 1;
        spec.prefilter = Some(prefilter);
        let mut scan = TableScan::new(spec);
        assert!(scan.prefilter_targets.is_some());
        let error = drain(&mut scan, &mut pager).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );
    }

    #[test]
    fn prefilter_on_missing_trailing_column_is_conservative_and_keeps_defaults() {
        // A record with only field 0, while the prefilter inspects field 2.
        let db = temp_db("prefilter-missing-trailing-default");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a INTEGER, b TEXT, c INTEGER DEFAULT 7);",
        )
        .unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer
                .insert_row(1, &record::encode(&[Value::Integer(1)]))
                .unwrap();
        }
        let table_layout = layout(
            &["a", "b", "c"],
            &[Affinity::Integer, Affinity::Text, Affinity::Integer],
        );
        let filter = filter_for("c BETWEEN 0 AND 10", &table_layout);
        let prefilter = filter.prefilter(&table_layout).unwrap();

        // The missing field is kept conservatively by the prefilter, and the
        // default is still applied before the full filter evaluates the row.
        let mut spec = ScanSpec::new(root, 3);
        spec.affinities = vec![Affinity::Integer, Affinity::Text, Affinity::Integer];
        spec.defaults = vec![(2, Value::Integer(7))];
        spec.batch_rows = 1;
        spec.prefilter = Some(prefilter);
        let mut scan = TableScan::new(spec);
        let batch = scan.next_batch(&mut pager).unwrap().unwrap();
        let expected = vec![vec![
            Value::Integer(1),
            Value::Null,
            Value::Integer(7),
        ]];
        assert_eq!(batch.rows(), expected);
        assert_eq!(filter.apply(&batch, &table_layout).unwrap().rows(), expected);

        // Without a default, the missing field is NULL: the prefilter still
        // keeps the row and the full filter is the authority that rejects it.
        let db = temp_db("prefilter-missing-trailing-null");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a INTEGER, b TEXT, c INTEGER);")
            .unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer
                .insert_row(
                    1,
                    &record::encode(&[Value::Integer(1), Value::Text("x".into())]),
                )
                .unwrap();
        }
        let table_layout = layout(
            &["a", "b", "c"],
            &[Affinity::Integer, Affinity::Text, Affinity::Integer],
        );
        let filter = filter_for("c BETWEEN 0 AND 10", &table_layout);
        let prefilter = filter.prefilter(&table_layout).unwrap();
        let mut spec = ScanSpec::new(root, 3);
        spec.affinities = vec![Affinity::Integer, Affinity::Text, Affinity::Integer];
        spec.batch_rows = 1;
        spec.prefilter = Some(prefilter);
        let mut scan = TableScan::new(spec);
        let batch = scan.next_batch(&mut pager).unwrap().unwrap();
        assert_eq!(
            batch.rows(),
            vec![vec![Value::Integer(1), Value::Text("x".into()), Value::Null]]
        );
        assert!(filter.apply(&batch, &table_layout).unwrap().is_empty());
    }

    #[test]
    fn prefilter_none_keeps_existing_decode_and_errors() {
        let db = temp_db("prefilter-none");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a TEXT, b INTEGER); \
             INSERT INTO t VALUES ('x', 1), ('y', 2);",
        )
        .unwrap();

        let root = root_of(&mut pager, "t");
        let spec = ScanSpec::new(root, 2);
        assert!(spec.prefilter.is_none());
        let mut spec = spec;
        spec.batch_rows = 1;
        let rows = drain(&mut TableScan::new(spec), &mut pager).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![Value::Text("x".into()), Value::Integer(1)],
                vec![Value::Text("y".into()), Value::Integer(2)],
            ]
        );

        // Without a prefilter, eager decode still reports corrupt text.
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(3, &[0x02, 15, 0x80]).unwrap();
        }
        let mut spec = ScanSpec::new(root, 2);
        spec.batch_rows = 1;
        let error = drain(&mut TableScan::new(spec), &mut pager).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );
    }
    #[test]
    fn exact_prefilter_decides_undecoded_filter_columns() {
        let db = temp_db("exact-undecoded");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a INTEGER, b TEXT);").unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer
                .insert_row(1, &record::encode(&[Value::Integer(3)]))
                .unwrap();
            writer
                .insert_row(
                    2,
                    &record::encode(&[
                        Value::Integer(3),
                        Value::Text("row 1".into()),
                    ]),
                )
                .unwrap();
            writer
                .insert_row(
                    3,
                    &record::encode(&[
                        Value::Integer(3),
                        Value::Text("row 1\0tail".into()),
                    ]),
                )
                .unwrap();
            writer
                .insert_row(
                    4,
                    &record::encode(&[
                        Value::Integer(3),
                        Value::Blob(b"row 1".to_vec()),
                    ]),
                )
                .unwrap();
            writer
                .insert_row(
                    5,
                    &record::encode(&[Value::Integer(3), Value::Integer(123)]),
                )
                .unwrap();
            writer
                .insert_row(
                    6,
                    &record::encode(&[Value::Integer(3), Value::Text("other".into())]),
                )
                .unwrap();
            writer
                .insert_row(
                    7,
                    &record::encode(&[Value::Integer(3), Value::Text("row 2".into())]),
                )
                .unwrap();
        }
        let table_layout = layout(&["a", "b"], &[Affinity::Integer, Affinity::Text]);
        let filter = filter_for("a = 3 AND b LIKE 'row%'", &table_layout);
        let exact = filter.exact_prefilter(&table_layout).unwrap();
        assert!(exact.is_exact());
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        spec.affinities = table_layout.affinities.clone();
        // Only `a` is materialized; `b` is filter-only and decided from the
        // raw record.
        spec.decode_columns = Some(vec![0]);
        spec.batch_rows = 2;
        spec.prefilter = Some(exact);
        let rows = drain(&mut TableScan::new(spec), &mut pager).unwrap();
        // Rows 2 ("row 1"), 3 ("row 1\0tail"), 4 (blob "row 1") and
        // 7 ("row 2") match; missing b (row 1) is NULL and rejected.
        assert_eq!(
            rows,
            vec![
                vec![Value::Integer(3), Value::Null],
                vec![Value::Integer(3), Value::Null],
                vec![Value::Integer(3), Value::Null],
                vec![Value::Integer(3), Value::Null],
            ]
        );
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 7);
    }

    #[test]
    fn exact_prefilter_validates_undecoded_filter_text() {
        let db = temp_db("exact-undecoded-invalid-utf8");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a INTEGER, b TEXT);").unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            // a = 3 is rejected only after b is inspected; b is invalid UTF-8
            // text and is not an output column.
            writer
                .insert_row(1, &[0x03, 1, 15, 0x03, 0x80])
                .unwrap();
        }
        let table_layout = layout(&["a", "b"], &[Affinity::Integer, Affinity::Text]);
        let filter = filter_for("a = 99 AND b LIKE 'x%'", &table_layout);
        let exact = filter.exact_prefilter(&table_layout).unwrap();
        let mut spec = ScanSpec::new(root, 2);
        spec.affinities = table_layout.affinities.clone();
        spec.decode_columns = Some(vec![0]);
        spec.batch_rows = 1;
        spec.prefilter = Some(exact);
        let error = drain(&mut TableScan::new(spec), &mut pager).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );
    }

    fn raw_spec(name: &str, arg: Expr) -> AggregateSpec {
        AggregateSpec {
            name: name.to_owned(),
            arg,
            separator: None,
        }
    }

    fn star_arg() -> Expr {
        Expr::Column {
            table: None,
            name: "*".to_owned(),
        }
    }

    fn column_arg(name: &str) -> Expr {
        Expr::Column {
            table: None,
            name: name.to_owned(),
        }
    }

    #[test]
    fn fold_keyless_raw_count_only_with_exact_prefilter_matches_batches() {
        let db = temp_db("fold-count-prefilter");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a INTEGER, b TEXT); \
             INSERT INTO t VALUES (1, 'apple'), (2, 'banana'), (3, 'apricot'), \
             (4, 'cherry'), (5, 'avocado'), (6, 'apricot');",
        )
        .unwrap();
        let root = root_of(&mut pager, "t");
        let table_layout = layout(&["a", "b"], &[Affinity::Integer, Affinity::Text]);
        let filter = filter_for("a > 1 AND b LIKE 'a%'", &table_layout);
        let prefilter = filter.exact_prefilter(&table_layout).unwrap();
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        spec.affinities = table_layout.affinities.clone();
        spec.decode_columns = Some(Vec::new());
        spec.prefilter = Some(prefilter);
        let aggregates = || vec![raw_spec("count", star_arg())];

        let mut batch_aggregate = HashAggregate::new(
            Vec::new(),
            aggregates(),
            table_layout.clone(),
            Vec::new(),
            TextEncoding::Utf8,
        );
        let mut scan = TableScan::new(spec.clone());
        while let Some(batch) = scan.next_batch(&mut pager).unwrap() {
            batch_aggregate.push(&batch).unwrap();
        }
        let expected = batch_aggregate.finish().unwrap().rows();
        assert_eq!(expected, vec![vec![Value::Integer(3)]]);

        pager.reset_scan_stats();
        let mut aggregate = HashAggregate::new(
            Vec::new(),
            aggregates(),
            table_layout.clone(),
            Vec::new(),
            TextEncoding::Utf8,
        );
        let plan = aggregate.keyless_raw_plan().unwrap();
        TableScan::new(spec)
            .fold_keyless_raw(&mut pager, &mut aggregate, plan)
            .unwrap();
        assert_eq!(aggregate.finish().unwrap().rows(), expected);
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 6);
    }

    #[test]
    fn fold_keyless_raw_sum_avg_matches_batch_scan() {
        let db = temp_db("fold-sum-avg");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a INTEGER, b TEXT); \
             INSERT INTO t VALUES (1, '1'), (2, 'x'), (NULL, NULL), \
             (4, '4.5'), (-3, '-3');",
        )
        .unwrap();
        let root = root_of(&mut pager, "t");
        let table_layout = layout(&["a", "b"], &[Affinity::Integer, Affinity::Text]);
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        spec.affinities = table_layout.affinities.clone();
        spec.decode_columns = Some(vec![0]);
        let aggregates = || {
            vec![
                raw_spec("count", star_arg()),
                raw_spec("count", column_arg("a")),
                raw_spec("sum", column_arg("a")),
                raw_spec("avg", column_arg("a")),
                raw_spec("total", column_arg("a")),
            ]
        };

        let mut batch_aggregate = HashAggregate::new(
            Vec::new(),
            aggregates(),
            table_layout.clone(),
            Vec::new(),
            TextEncoding::Utf8,
        );
        let mut scan = TableScan::new(spec.clone());
        while let Some(batch) = scan.next_batch(&mut pager).unwrap() {
            batch_aggregate.push(&batch).unwrap();
        }
        let expected = batch_aggregate.finish().unwrap().rows();
        assert_eq!(
            expected,
            vec![vec![
                Value::Integer(5),
                Value::Integer(4),
                Value::Integer(4),
                Value::Real(1.0),
                Value::Real(4.0),
            ]]
        );

        pager.reset_scan_stats();
        let mut aggregate = HashAggregate::new(
            Vec::new(),
            aggregates(),
            table_layout,
            Vec::new(),
            TextEncoding::Utf8,
        );
        let plan = aggregate.keyless_raw_plan().unwrap();
        TableScan::new(spec)
            .fold_keyless_raw(&mut pager, &mut aggregate, plan)
            .unwrap();
        assert_eq!(aggregate.finish().unwrap().rows(), expected);
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 5);
    }

    #[test]
    fn fold_keyless_raw_preserves_prefilter_validation_errors() {
        let db = temp_db("fold-prefilter-error");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a TEXT, b INTEGER);").unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            // Field 0 is invalid UTF-8 text; field 1 makes the exact prefilter
            // reject the row, but eager decoding still reports field 0 first.
            writer
                .insert_row(1, &[0x03, 15, 1, 0x80, 0x05])
                .unwrap();
        }
        let table_layout = layout(&["a", "b"], &[Affinity::Text, Affinity::Integer]);
        let filter = filter_for("b = 1", &table_layout);
        let prefilter = filter.exact_prefilter(&table_layout).unwrap();
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        spec.affinities = table_layout.affinities.clone();
        spec.decode_columns = Some(vec![0]);
        spec.prefilter = Some(prefilter);
        let aggregates = || vec![raw_spec("sum", column_arg("a"))];

        let mut batch_aggregate = HashAggregate::new(
            Vec::new(),
            aggregates(),
            table_layout.clone(),
            Vec::new(),
            TextEncoding::Utf8,
        );
        let mut scan = TableScan::new(spec.clone());
        let batch_error = loop {
            match scan.next_batch(&mut pager) {
                Ok(Some(batch)) => batch_aggregate.push(&batch).unwrap(),
                Ok(None) => panic!("expected invalid UTF-8 error"),
                Err(error) => break error,
            }
        };
        let mut aggregate = HashAggregate::new(
            Vec::new(),
            aggregates(),
            table_layout,
            Vec::new(),
            TextEncoding::Utf8,
        );
        let plan = aggregate.keyless_raw_plan().unwrap();
        let fold_error = TableScan::new(spec)
            .fold_keyless_raw(&mut pager, &mut aggregate, plan)
            .unwrap_err();
        assert!(
            matches!(fold_error, Error::Unsupported("non-UTF-8 text")),
            "{fold_error:?}"
        );
        assert_eq!(format!("{fold_error}"), format!("{batch_error}"));

        // Structural errors in later fields are never hidden either.
        let db = temp_db("fold-structural-error");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a INTEGER, b INTEGER);").unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, &[0x03, 1, 4, 0x05]).unwrap();
        }
        let table_layout = layout(&["a", "b"], &[Affinity::Integer, Affinity::Integer]);
        let mut spec = ScanSpec::new(root, 2);
        spec.affinities = table_layout.affinities.clone();
        spec.decode_columns = Some(vec![0]);
        let mut aggregate = HashAggregate::new(
            Vec::new(),
            vec![raw_spec("sum", column_arg("a"))],
            table_layout,
            Vec::new(),
            TextEncoding::Utf8,
        );
        let plan = aggregate.keyless_raw_plan().unwrap();
        let error = TableScan::new(spec)
            .fold_keyless_raw(&mut pager, &mut aggregate, plan)
            .unwrap_err();
        assert!(
            matches!(error, Error::InvalidDatabase("record body truncated")),
            "{error:?}"
        );
    }

    #[test]
    fn fold_keyless_raw_handles_empty_inverted_bounds_and_stored_nan() {
        let db = temp_db("fold-empty-bounds-nan");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a INTEGER, b TEXT);").unwrap();
        let root = root_of(&mut pager, "t");
        let table_layout = layout(&["a", "b"], &[Affinity::Integer, Affinity::Text]);
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        spec.affinities = table_layout.affinities.clone();
        spec.decode_columns = Some(vec![0]);
        let aggregates = || {
            vec![
                raw_spec("count", star_arg()),
                raw_spec("sum", column_arg("a")),
                raw_spec("avg", column_arg("a")),
            ]
        };
        let fold = |pager: &mut Pager, spec: &ScanSpec| {
            let mut aggregate = HashAggregate::new(
                Vec::new(),
                aggregates(),
                table_layout.clone(),
                Vec::new(),
                TextEncoding::Utf8,
            );
            let plan = aggregate.keyless_raw_plan().unwrap();
            TableScan::new(spec.clone())
                .fold_keyless_raw(pager, &mut aggregate, plan)
                .unwrap();
            aggregate.finish().unwrap().rows()
        };

        // Empty table: one aggregate row with count 0 and NULL sum/avg.
        assert_eq!(
            fold(&mut pager, &spec),
            vec![vec![Value::Integer(0), Value::Null, Value::Null]]
        );
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 0);

        executor::execute_all(
            &mut pager,
            "INSERT INTO t VALUES (1, '1'), (2, '2'), (3, '3'), (4, '4'), (5, '5');",
        )
        .unwrap();
        pager.reset_scan_stats();
        spec.start = Some(5);
        spec.end = Some(1);
        assert_eq!(
            fold(&mut pager, &spec),
            vec![vec![Value::Integer(0), Value::Null, Value::Null]]
        );
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 0);

        pager.reset_scan_stats();
        spec.start = Some(2);
        spec.end = Some(4);
        assert_eq!(
            fold(&mut pager, &spec),
            vec![vec![
                Value::Integer(3),
                Value::Integer(9),
                Value::Real(3.0),
            ]]
        );
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 3);

        // A stored REAL NaN decodes to NULL and is neither counted nor summed.
        {
            let mut payload = vec![0x02, 7];
            payload.extend_from_slice(&f64::NAN.to_be_bytes());
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(6, &payload).unwrap();
        }
        spec.start = Some(6);
        spec.end = Some(6);
        assert_eq!(
            fold(&mut pager, &spec),
            vec![vec![Value::Integer(1), Value::Null, Value::Null]]
        );
    }

    #[test]
    fn count_rows_matches_batch_scan_and_preserves_scan_stats() {
        let db = temp_db("count-rows");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a INTEGER, b TEXT); \
             INSERT INTO t VALUES (1, 'apple'), (2, 'banana'), (3, 'apricot'), \
             (4, 'cherry'), (5, 'avocado'), (6, 'apricot');",
        )
        .unwrap();
        let root = root_of(&mut pager, "t");
        let table_layout = layout(&["a", "b"], &[Affinity::Integer, Affinity::Text]);
        let filter = filter_for("a > 1 AND b LIKE 'a%'", &table_layout);
        let prefilter = filter.exact_prefilter(&table_layout).unwrap();
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        spec.affinities = table_layout.affinities.clone();
        spec.decode_columns = Some(Vec::new());
        spec.prefilter = Some(prefilter);
        pager.reset_scan_stats();
        assert_eq!(
            TableScan::new(spec.clone()).count_rows(&mut pager).unwrap(),
            3
        );
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 6);

        // No prefilter: rowid bounds alone select rows 2 through 5.
        spec.prefilter = None;
        spec.start = Some(2);
        spec.end = Some(5);
        pager.reset_scan_stats();
        assert_eq!(
            TableScan::new(spec.clone()).count_rows(&mut pager).unwrap(),
            4
        );
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 4);

        // Inverted bounds count zero rows and still record a zero-visit scan.
        spec.start = Some(5);
        spec.end = Some(2);
        pager.reset_scan_stats();
        assert_eq!(
            TableScan::new(spec.clone()).count_rows(&mut pager).unwrap(),
            0
        );
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 0);

        // A conservative prefilter is rejected rather than silently used as
        // an exact predicate.
        spec.start = None;
        spec.end = None;
        spec.prefilter = Some(RecordPrefilter::new());
        let error = TableScan::new(spec)
            .count_rows(&mut pager)
            .unwrap_err();
        assert!(matches!(error, Error::Message(_)), "{error:?}");
    }

    #[test]
    fn count_rows_empty_table_and_validation_errors() {
        let db = temp_db("count-rows-empty");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a TEXT, b INTEGER);").unwrap();
        let root = root_of(&mut pager, "t");
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        pager.reset_scan_stats();
        assert_eq!(
            TableScan::new(spec.clone()).count_rows(&mut pager).unwrap(),
            0
        );
        let stats: Vec<_> = pager
            .scan_stats()
            .iter()
            .filter(|stat| stat.name == "t")
            .collect();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].n_visit, 0);

        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            writer.insert_row(1, &[2, 4]).unwrap();
        }
        let error = TableScan::new(spec.clone()).count_rows(&mut pager).unwrap_err();
        assert!(
            matches!(error, Error::InvalidDatabase("record body truncated")),
            "{error:?}"
        );

        let db = temp_db("count-rows-text-error");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(&mut pager, "CREATE TABLE t(a TEXT, b INTEGER);").unwrap();
        let root = root_of(&mut pager, "t");
        {
            let mut writer = BtreeWriter::table(&mut pager, root);
            // Invalid UTF-8 in the prefilter column must surface exactly as
            // eager decoding would.
            writer.insert_row(1, &[0x03, 15, 1, 0x80, 0x05]).unwrap();
        }
        let table_layout = layout(&["a", "b"], &[Affinity::Text, Affinity::Integer]);
        let filter = filter_for("a LIKE 'x%'", &table_layout);
        let prefilter = filter.exact_prefilter(&table_layout).unwrap();
        let mut spec = ScanSpec::new(root, 2);
        spec.prefilter = Some(prefilter);
        let error = TableScan::new(spec).count_rows(&mut pager).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported("non-UTF-8 text")),
            "{error:?}"
        );
    }

    #[test]
    fn count_scan_counts_and_materializes_for_batches() {
        let db = temp_db("count-scan");
        let mut pager = Pager::open_or_create(&db).unwrap();
        executor::execute_all(
            &mut pager,
            "CREATE TABLE t(a INTEGER, b TEXT); \
             INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z');",
        )
        .unwrap();
        let root = root_of(&mut pager, "t");
        let mut spec = ScanSpec::new(root, 2);
        spec.name = "t".to_owned();
        assert_eq!(
            TableScan::new_for_count(spec.clone())
                .count_rows(&mut pager)
                .unwrap(),
            3
        );
        // A count-built scan used for batches builds its decode fields then.
        let rows = drain(&mut TableScan::new_for_count(spec), &mut pager).unwrap();
        assert_eq!(
            rows,
            vec![
                vec![Value::Integer(1), Value::Text("x".to_owned())],
                vec![Value::Integer(2), Value::Text("y".to_owned())],
                vec![Value::Integer(3), Value::Text("z".to_owned())],
            ]
        );
    }
}