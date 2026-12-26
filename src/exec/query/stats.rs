//! Statistics from `sqlite_stat1` and `sqlite_stat4`, used to cost index probes.
//!
//! `ANALYZE` stores one `sqlite_stat1` row per index as `(tbl, idx, stat)`,
//! where `stat` is a space-separated list: the number of rows, then the
//! average number of rows per distinct value of the first column, of the
//! first two columns, and so on. A table without indexes gets a row with an
//! empty index name.
//!
//! When available, `sqlite_stat4` holds sampled index keys together with the
//! exact number of entries equal to, less than, and less-than-or-equal to
//! each key prefix. Equality selectivity uses those samples first so skewed
//! data beats the stat1 average.

use std::collections::HashMap;

use crate::{
    error::Result,
    storage::{
        keyinfo::KeyInfo,
        pager::Pager,
        record::{self, Value},
        schema, table,
    },
};

/// Name of the statistics table.
pub(in crate::exec) const STAT1: &str = "sqlite_stat1";
/// Name of the sampled statistics table.
pub(in crate::exec) const STAT4: &str = "sqlite_stat4";

/// One sampled index key from `sqlite_stat4`.
#[derive(Clone, Default)]
pub(in crate::exec) struct IndexSample {
    /// Entries equal to the sample on each key prefix.
    neq: Vec<i64>,
    /// Entries strictly less than the sample on each key prefix.
    #[allow(dead_code)]
    nlt: Vec<i64>,
    /// Distinct entries less than the sample on each key prefix.
    #[allow(dead_code)]
    ndlt: Vec<i64>,
    /// The sampled index key values.
    values: Vec<Value>,
}

/// Parsed `sqlite_stat1` and `sqlite_stat4` contents.
#[derive(Clone, Default)]
pub(in crate::exec) struct Statistics {
    /// Rows per table, by lower-case table name.
    table_rows: HashMap<String, i64>,
    /// Stat tokens per index, by lower-case index name.
    index_rows: HashMap<String, Vec<i64>>,
    /// Samples per index, by lower-case index name.
    index_samples: HashMap<String, Vec<IndexSample>>,
}

impl Statistics {
    /// Reads `sqlite_stat1` and `sqlite_stat4`, or returns empty statistics
    /// when neither exists (the common case: no cost is paid for databases
    /// never analyzed).
    pub(in crate::exec) fn load(pager: &mut Pager) -> Result<Self> {
        let entries = schema::load(pager)?;
        let mut stats = Self::default();
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(STAT1))
        {
            for (_, values) in table::scan(pager, entry.root_page)? {
                let [Value::Text(tbl), idx, stat_value] = values.as_slice() else {
                    continue;
                };
                let stat = match stat_value {
                    Value::Text(text) => text.as_str().into(),
                    Value::Blob(bytes) => String::from_utf8_lossy(bytes),
                    Value::Integer(value) => std::borrow::Cow::Owned(value.to_string()),
                    Value::Real(value) => std::borrow::Cow::Owned(value.to_string()),
                    Value::Null => continue,
                };
                let tokens = parse_ints(&stat);
                let Some(&rows) = tokens.first() else {
                    continue;
                };
                stats
                    .table_rows
                    .entry(tbl.to_ascii_lowercase())
                    .or_insert(rows);
                if let Value::Text(name) = idx
                    && !name.is_empty()
                {
                    stats
                        .index_rows
                        .insert(name.to_ascii_lowercase(), tokens.clone());
                }
            }
        }
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(STAT4))
        {
            let encoding = pager.header().text_encoding;
            for (_, values) in table::scan(pager, entry.root_page)? {
                let Some(Value::Text(_tbl)) = values.first() else {
                    continue;
                };
                let Some(Value::Text(idx)) = values.get(1) else {
                    continue;
                };
                if idx.is_empty() {
                    continue;
                }
                let neq = values.get(2).map_or_else(Vec::new, value_ints);
                let less = values.get(3).map_or_else(Vec::new, value_ints);
                let distinct_less = values.get(4).map_or_else(Vec::new, value_ints);
                let sample = match values.get(5) {
                    Some(Value::Blob(bytes)) => record::parse_with(bytes, encoding).ok(),
                    Some(Value::Text(text)) => record::parse_with(text.as_bytes(), encoding).ok(),
                    _ => None,
                };
                let Some(sample) = sample else {
                    continue;
                };
                stats
                    .index_samples
                    .entry(idx.to_ascii_lowercase())
                    .or_default()
                    .push(IndexSample {
                        neq,
                        nlt: less,
                        ndlt: distinct_less,
                        values: sample,
                    });
            }
        }
        Ok(stats)
    }

    /// Estimated rows in `table`, if it has been analyzed.
    pub(in crate::exec) fn table_rows(&self, table: &str) -> Option<i64> {
        self.table_rows.get(&table.to_ascii_lowercase()).copied()
    }

    /// Estimated rows matching an equality on the first `prefix` columns of
    /// `index`, if it has been analyzed.
    pub(in crate::exec) fn index_prefix_rows(&self, index: &str, prefix: usize) -> Option<i64> {
        let tokens = self.index_rows.get(&index.to_ascii_lowercase())?;
        if prefix == 0 {
            return tokens.first().copied();
        }
        tokens
            .get(prefix)
            .copied()
            .or_else(|| tokens.last().copied())
    }

    /// Estimated rows matching `values` as an equality on the leading index
    /// columns, from a `sqlite_stat4` sample when one has the same prefix.
    pub(in crate::exec) fn equality_rows(
        &self,
        index: &str,
        key_info: &KeyInfo,
        values: &[Value],
    ) -> Option<i64> {
        if values.is_empty() {
            return None;
        }
        let samples = self.index_samples.get(&index.to_ascii_lowercase())?;
        for sample in samples {
            if sample.values.len() < values.len() {
                continue;
            }
            let matches = values.iter().enumerate().all(|(position, value)| {
                let field = key_info.field(position);
                value.sort_cmp_with_encoding(
                    &sample.values[position],
                    field.collation,
                    key_info.encoding(),
                ) == std::cmp::Ordering::Equal
            });
            if matches && let Some(&rows) = sample.neq.get(values.len() - 1) {
                return Some(rows.max(1));
            }
        }
        None
    }
}

fn parse_ints(text: &str) -> Vec<i64> {
    text.split_whitespace()
        .filter_map(|token| token.parse::<i64>().ok())
        .collect()
}

fn value_ints(value: &Value) -> Vec<i64> {
    match value {
        Value::Text(text) => parse_ints(text),
        Value::Blob(bytes) => parse_ints(&String::from_utf8_lossy(bytes)),
        _ => Vec::new(),
    }
}
