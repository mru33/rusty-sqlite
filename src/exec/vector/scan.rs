//! Table scans that stream decoded rows in batches.

use crate::{
    error::{Error, Result},
    exec::{
        batch::Batch,
        vector::{BatchSource, DEFAULT_BATCH_ROWS, prefilter::RecordPrefilter},
    },
    storage::{
        btree::TableCursor,
        pager::{Pager, TextEncoding},
        record::{self, Affinity, FieldTarget, Value},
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
    decoded_indices: Vec<usize>,
    /// Declared column index -> compact source column index.
    ///
    /// Every undecoded column maps to one shared NULL source column, so a
    /// batch only allocates and fills it once.
    column_map: Vec<usize>,
    /// Number of distinct source columns built per batch.
    source_columns: usize,
    /// Whether the compact source columns need remapping to declared order.
    needs_remap: bool,
    /// Reusable per-row decode buffer, always reset to NULL after a row.
    values: Vec<Value>,
    active_defaults: Vec<(usize, Value)>,
    active_aliases: Vec<usize>,
    real_indices: Vec<usize>,
    next_rowid: Option<i64>,
    done: bool,
}

impl TableScan {
    /// Creates a scan.
    #[must_use]
    pub fn new(spec: ScanSpec) -> Self {
        let targets = match &spec.decode_columns {
            Some(indices) => indices
                .iter()
                .map(|&field| FieldTarget { field, out: field })
                .collect(),
            None => (0..spec.columns)
                .map(|field| FieldTarget { field, out: field })
                .collect(),
        };
        let mut decoded = vec![false; spec.columns];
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
        let decoded_indices: Vec<usize> = decoded
            .iter()
            .enumerate()
            .filter_map(|(index, &is_decoded)| is_decoded.then_some(index))
            .collect();
        let mut column_map = vec![0usize; spec.columns];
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
        let real_indices = spec
            .affinities
            .iter()
            .enumerate()
            .filter_map(|(index, affinity)| {
                (*affinity == Affinity::Real && decoded.get(index).copied().unwrap_or(false))
                    .then_some(index)
            })
            .collect();
        let values = vec![Value::Null; spec.columns];
        Self {
            spec,
            targets,
            decoded_indices,
            column_map,
            source_columns,
            needs_remap,
            values,
            active_defaults,
            active_aliases,
            real_indices,
            next_rowid: None,
            done: false,
        }
    }
}

/// Validates text in every decoded target exactly as eager decode would.
///
/// Only used for UTF-8 databases; UTF-16 decoding never rejects text bytes.
fn validate_decoded_text(payload: &[u8], targets: &[FieldTarget]) -> Result<()> {
    record::visit_fields(payload, targets, |_, raw| {
        if raw.is_text() {
            std::str::from_utf8(raw.bytes).map_err(|_| Error::Unsupported("non-UTF-8 text"))?;
        }
        Ok(())
    })
}

impl BatchSource for TableScan {
    fn next_batch(&mut self, pager: &mut Pager) -> Result<Option<Batch>> {
        if self.done {
            return Ok(None);
        }
        if let (Some(start), Some(end)) = (self.spec.start, self.spec.end)
            && start > end
        {
            self.done = true;
            return Ok(None);
        }

        let encoding = pager.header().text_encoding;
        let seek_to = self.next_rowid.or(self.spec.start);
        let batch_rows = self.spec.batch_rows.max(1);
        let mut cursor = match seek_to {
            Some(rowid) => TableCursor::seek(pager, self.spec.root, rowid)?,
            None => TableCursor::new(pager, self.spec.root)?,
        };
        let mut columns: Vec<Vec<Value>> = vec![Vec::new(); self.source_columns];
        for &index in &self.decoded_indices {
            columns[self.column_map[index]] = Vec::with_capacity(batch_rows);
        }
        let has_defaults = !self.active_defaults.is_empty();
        let mut row_count = 0usize;
        while row_count < batch_rows {
            let Some(row) = cursor.next_row_ref() else {
                self.done = true;
                break;
            };
            let (rowid, payload) = row?;
            if let Some(end) = self.spec.end
                && rowid > end
            {
                self.done = true;
                break;
            }
            let payload = payload.as_ref();
            if let Some(prefilter) = &self.spec.prefilter {
                // Preserve eager decode's first-error behavior, including
                // invalid UTF-8 in decoded text columns the prefilter does
                // not inspect.
                if encoding == TextEncoding::Utf8 {
                    validate_decoded_text(payload, &self.targets)?;
                }
                if !prefilter.matches(payload, encoding)? {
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
            if let Err(error) =
                record::decode_projected_with(payload, &self.targets, &mut self.values, encoding)
            {
                for &index in &self.decoded_indices {
                    self.values[index] = Value::Null;
                }
                return Err(error);
            }
            for (index, default) in &self.active_defaults {
                if *index >= stored
                    && let Some(slot) = self.values.get_mut(*index)
                {
                    *slot = default.clone();
                }
            }
            for &index in &self.active_aliases {
                if let Some(slot) = self.values.get_mut(index) {
                    *slot = Value::Integer(rowid);
                }
            }
            for &index in &self.real_indices {
                if let Some(value) = self.values.get(index) {
                    self.values[index] = value.apply_affinity(Affinity::Real);
                }
            }
            for &index in &self.decoded_indices {
                let value = std::mem::replace(&mut self.values[index], Value::Null);
                columns[self.column_map[index]].push(value);
            }
            row_count += 1;
            if let Some(next) = rowid.checked_add(1) {
                self.next_rowid = Some(next);
            } else {
                self.done = true;
                break;
            }
        }

        if row_count == 0 {
            return Ok(None);
        }
        if !self.spec.name.is_empty() {
            pager.record_scan(
                &self.spec.name,
                None,
                i64::try_from(row_count).unwrap_or(i64::MAX),
            );
        }
        if columns.is_empty() {
            return Ok(Some(Batch::from_rows(&vec![Vec::new(); row_count])));
        }
        for column in &mut columns {
            if column.len() < row_count {
                column.resize(row_count, Value::Null);
            }
        }
        let batch = Batch::from_columns(columns);
        if self.needs_remap {
            Ok(Some(batch.into_project_columns(&self.column_map)))
        } else {
            Ok(Some(batch))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        exec::{
            executor,
            vector::{ColumnLayout, drain, filter::Filter},
        },
        sql::{
            ast::{BinaryOp, Statement},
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
}
