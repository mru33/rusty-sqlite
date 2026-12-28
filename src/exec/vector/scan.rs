//! Table scans that stream decoded rows in batches.

use crate::{
    error::Result,
    exec::{
        batch::Batch,
        vector::{BatchSource, DEFAULT_BATCH_ROWS},
    },
    storage::{
        btree::TableCursor,
        pager::Pager,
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
        Self {
            spec,
            targets,
            decoded_indices,
            active_defaults,
            active_aliases,
            real_indices,
            next_rowid: None,
            done: false,
        }
    }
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
        let mut columns: Vec<Vec<Value>> = vec![Vec::new(); self.spec.columns];
        for &index in &self.decoded_indices {
            columns[index] = Vec::with_capacity(batch_rows);
        }
        let mut values = vec![Value::Null; self.spec.columns];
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
            // Every slot was reset to NULL when the previous row moved out.
            let stored = if has_defaults {
                record::field_count(payload)?
            } else {
                0
            };
            record::decode_projected_with(payload, &self.targets, &mut values, encoding)?;
            for (index, default) in &self.active_defaults {
                if *index >= stored
                    && let Some(slot) = values.get_mut(*index)
                {
                    *slot = default.clone();
                }
            }
            for &index in &self.active_aliases {
                if let Some(slot) = values.get_mut(index) {
                    *slot = Value::Integer(rowid);
                }
            }
            for &index in &self.real_indices {
                if let Some(value) = values.get(index) {
                    values[index] = value.apply_affinity(Affinity::Real);
                }
            }
            for &index in &self.decoded_indices {
                let value = std::mem::replace(&mut values[index], Value::Null);
                columns[index].push(value);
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
        Ok(Some(Batch::from_columns(columns)))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        exec::{executor, vector::drain},
        storage::table,
    };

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
}
