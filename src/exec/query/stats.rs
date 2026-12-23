//! Statistics from `sqlite_stat1`, used to cost index probes.
//!
//! `ANALYZE` stores one row per index as `(tbl, idx, stat)`, where `stat` is a
//! space-separated list: the number of rows, then the average number of rows
//! per distinct value of the first column, of the first two columns, and so
//! on. A table without indexes gets a row with an empty index name.

use std::collections::HashMap;

use crate::{
    error::Result,
    storage::{pager::Pager, record::Value, schema, table},
};

/// Name of the statistics table.
pub(in crate::exec) const STAT1: &str = "sqlite_stat1";

/// Parsed `sqlite_stat1` contents.
#[derive(Clone, Default)]
pub(in crate::exec) struct Statistics {
    /// Rows per table, by lower-case table name.
    table_rows: HashMap<String, i64>,
    /// Stat tokens per index, by lower-case index name.
    index_rows: HashMap<String, Vec<i64>>,
}

impl Statistics {
    /// Reads `sqlite_stat1`, or returns empty statistics when it does not
    /// exist (the common case: no cost is paid for databases never analyzed).
    pub(in crate::exec) fn load(pager: &mut Pager) -> Result<Self> {
        let entries = schema::load(pager)?;
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(STAT1))
        else {
            return Ok(Self::default());
        };
        let mut stats = Self::default();
        for (_, values) in table::scan(pager, entry.root_page)? {
            let [Value::Text(tbl), idx, Value::Text(stat)] = values.as_slice() else {
                continue;
            };
            let tokens: Vec<i64> = stat
                .split_whitespace()
                .filter_map(|token| token.parse::<i64>().ok())
                .collect();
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
}
