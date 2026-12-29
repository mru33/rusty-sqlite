//! `ANALYZE`: populate `sqlite_stat1` and `sqlite_stat4` with row, index
//! and key-sample distributions.
//!
//! The planner reads the same tables through [`super::query::Statistics`].

use crate::{
    error::{Error, Result},
    sql::parser,
    storage::{
        btree::IndexCursor,
        btree_write::{BtreeWriter, TreeKind, create_empty_tree},
        pager::Pager,
        record::{self, Value},
        schema, table,
    },
};

use super::{QueryResult, index_key_info};

/// Name of the statistics table.
const STAT1: &str = "sqlite_stat1";
/// Name of the sampled statistics table.
const STAT4: &str = "sqlite_stat4";
/// Maximum number of samples collected per index.
const MAX_SAMPLES: usize = 64;

/// Runs `ANALYZE [schema.]name`.
///
/// `name` may be a table or an index; without it every table is analyzed.
#[allow(clippy::too_many_lines)]
pub fn analyze(
    pager: &mut Pager,
    schema_name: Option<&str>,
    name: Option<&str>,
) -> Result<QueryResult> {
    // `ANALYZE main` / `ANALYZE temp` names the schema to analyze, not a
    // table/index. The parser reports this as `name` with no schema qualifier;
    // schema names take precedence over a table/index of the same name.
    let (schema_name, name) = match (schema_name, name) {
        (None, Some(n)) if n.eq_ignore_ascii_case("main") => (Some("main"), None),
        (None, Some(n)) if n.eq_ignore_ascii_case("temp") => (Some("temp"), None),
        _ => (schema_name, name),
    };
    if let Some(schema_name) = schema_name
        && !schema_name.eq_ignore_ascii_case("main")
        && !schema_name.eq_ignore_ascii_case("temp")
    {
        return Err(Error::Unsupported("ANALYZE on an attached database"));
    }
    // Temp-schema analysis is routed by dispatch to the temp pager. If this
    // path is reached for temp on the main pager, avoid mis-analyzing main.
    if schema_name.is_some_and(|s| s.eq_ignore_ascii_case("temp")) {
        return Ok(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
        });
    }
    let entries = schema::load(pager)?.as_ref().clone();
    let mut tables: Vec<schema::SchemaEntry> = Vec::new();
    let mut only_index: Option<schema::SchemaEntry> = None;
    match name {
        Some(name) => {
            if let Some(index) = entries
                .iter()
                .find(|entry| entry.kind == "index" && entry.name.eq_ignore_ascii_case(name))
            {
                only_index = Some(index.clone());
                if let Some(table) = entries
                    .iter()
                    .find(|entry| entry.kind == "table" && entry.name == index.table_name)
                {
                    tables.push(table.clone());
                }
            } else if let Some(table) = entries
                .iter()
                .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
            {
                tables.push(table.clone());
            } else {
                return Err(Error::TableNotFound(name.to_owned()));
            }
        }
        None => {
            tables.extend(
                entries
                    .iter()
                    .filter(|entry| {
                        entry.kind == "table"
                            && !entry.name.to_ascii_lowercase().starts_with("sqlite_")
                    })
                    .cloned(),
            );
        }
    }

    let stat_root = ensure_stat_table(pager, STAT1, "CREATE TABLE sqlite_stat1(tbl,idx,stat)")?;
    clear_stat_rows(pager, stat_root, &tables, only_index.as_ref())?;
    // The sampled statistics table is an optional build feature: SQLite only
    // creates it when it is compiled with sample statistics. It is filled in
    // here when the database already has the table, and left out otherwise.
    let sample_root = match stat_table_root(pager, STAT4) {
        Ok(root) => {
            clear_stat_rows(pager, root, &tables, only_index.as_ref())?;
            Some(root)
        }
        Err(_) => None,
    };

    let mut next_rowid = crate::storage::btree::max_rowid(pager, stat_root)?
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(Error::Full)?;
    let mut next_rowid4 = match sample_root {
        Some(root) => crate::storage::btree::max_rowid(pager, root)?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(Error::Full)?,
        None => 0,
    };
    for table_entry in &tables {
        let Some(def) = pager.table_def(&table_entry.name)? else {
            continue;
        };
        let indexes: Vec<schema::SchemaEntry> = entries
            .iter()
            .filter(|entry| entry.kind == "index" && entry.table_name == table_entry.name)
            .filter(|entry| {
                only_index
                    .as_ref()
                    .is_none_or(|only| only.name == entry.name)
            })
            .cloned()
            .collect();
        let table_rows = count_table_rows(pager, table_entry, def.without_rowid)?;
        if table_rows == 0 {
            // An empty table is omitted from sqlite_stat1/stat4 entirely.
            continue;
        }
        if def.without_rowid {
            // The table's own primary-key index is reported under the table
            // name, exactly as SQLite does.
            if only_index.is_none() {
                let terms: Vec<(usize, Option<String>, bool)> = def
                    .primary_key
                    .iter()
                    .map(|pk| {
                        let collation = def
                            .columns
                            .get(pk.column)
                            .and_then(|column| column.collation.clone());
                        (pk.column, collation, pk.descending)
                    })
                    .collect();
                if let Ok((key_info, _)) =
                    index_key_info(&def, &terms, pager.header().text_encoding)
                {
                    let tokens =
                        index_tokens(pager, table_entry.root_page, &key_info, terms.len())?;
                    insert_stat_row(
                        pager,
                        stat_root,
                        &mut next_rowid,
                        &table_entry.name,
                        Some(&table_entry.name),
                        &tokens,
                    )?;
                    insert_samples(
                        pager,
                        sample_root,
                        &mut next_rowid4,
                        &table_entry.name,
                        &table_entry.name,
                        table_entry.root_page,
                        &key_info,
                        terms.len(),
                    )?;
                }
            }
            for index in &indexes {
                let Some((key_info, prefix)) =
                    index_key(index, pager.header().text_encoding, &def, &entries)?
                else {
                    continue;
                };
                let tokens = index_tokens(pager, index.root_page, &key_info, prefix)?;
                insert_stat_row(
                    pager,
                    stat_root,
                    &mut next_rowid,
                    &table_entry.name,
                    Some(&index.name),
                    &tokens,
                )?;
                insert_samples(
                    pager,
                    sample_root,
                    &mut next_rowid4,
                    &table_entry.name,
                    &index.name,
                    index.root_page,
                    &key_info,
                    prefix,
                )?;
            }
            continue;
        }

        if indexes.is_empty() {
            insert_stat_row(
                pager,
                stat_root,
                &mut next_rowid,
                &table_entry.name,
                None,
                &[table_rows],
            )?;
        }
        for index in &indexes {
            let Some((key_info, prefix)) =
                index_key(index, pager.header().text_encoding, &def, &entries)?
            else {
                continue;
            };
            let tokens = index_tokens(pager, index.root_page, &key_info, prefix)?;
            insert_stat_row(
                pager,
                stat_root,
                &mut next_rowid,
                &table_entry.name,
                Some(&index.name),
                &tokens,
            )?;
            insert_samples(
                pager,
                sample_root,
                &mut next_rowid4,
                &table_entry.name,
                &index.name,
                index.root_page,
                &key_info,
                prefix,
            )?;
        }
    }

    Ok(QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
    })
}

/// Root page of a statistics table, creating it when it does not exist.
fn ensure_stat_table(pager: &mut Pager, name: &str, sql: &str) -> Result<u32> {
    if let Ok(root) = stat_table_root(pager, name) {
        return Ok(root);
    }
    let root = create_empty_tree(pager, TreeKind::Table)?;
    let rowid = crate::storage::btree::max_rowid(pager, 1)?
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(Error::Full)?;
    let payload = record::encode_with(
        &[
            Value::Text("table".to_owned()),
            Value::Text(name.to_owned()),
            Value::Text(name.to_owned()),
            Value::Integer(i64::from(root)),
            Value::Text(sql.to_owned()),
        ],
        pager.header().text_encoding,
    );
    BtreeWriter::table(pager, 1).insert_row(rowid, &payload)?;
    pager.bump_schema_cookie();
    Ok(root)
}

fn stat_table_root(pager: &mut Pager, name: &str) -> Result<u32> {
    let entries = schema::load(pager)?;
    entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        .map(|entry| entry.root_page)
        .ok_or_else(|| Error::TableNotFound(name.to_owned()))
}

/// Deletes the rows ANALYZE is about to replace.
fn clear_stat_rows(
    pager: &mut Pager,
    stat_root: u32,
    tables: &[schema::SchemaEntry],
    only_index: Option<&schema::SchemaEntry>,
) -> Result<()> {
    let doomed: Vec<i64> = table::scan(pager, stat_root)?
        .into_iter()
        .filter(|(_, values)| {
            let Some(Value::Text(tbl)) = values.first() else {
                return false;
            };
            let matches_table = tables
                .iter()
                .any(|table| table.name.eq_ignore_ascii_case(tbl));
            match only_index {
                Some(index) => {
                    matches_table
                        && matches!(values.get(1), Some(Value::Text(idx)) if idx == &index.name)
                }
                None => matches_table,
            }
        })
        .map(|(rowid, _)| rowid)
        .collect();
    if doomed.is_empty() {
        return Ok(());
    }
    let mut writer = BtreeWriter::table(pager, stat_root);
    for rowid in doomed {
        writer.delete_row(rowid)?;
    }
    Ok(())
}

fn insert_stat_row(
    pager: &mut Pager,
    stat_root: u32,
    next_rowid: &mut i64,
    table: &str,
    index: Option<&str>,
    tokens: &[i64],
) -> Result<()> {
    let stat = tokens
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    let encoding = pager.header().text_encoding;
    let payload = record::encode_with(
        &[
            Value::Text(table.to_owned()),
            index.map_or(Value::Null, |name| Value::Text(name.to_owned())),
            Value::Text(stat),
        ],
        encoding,
    );
    BtreeWriter::table(pager, stat_root).insert_row(*next_rowid, &payload)?;
    *next_rowid = next_rowid.checked_add(1).ok_or(Error::Full)?;
    Ok(())
}

/// Samples an index into `sqlite_stat4`.
///
/// Like SQLite, the table keeps one sample from each distinct leading-key
/// value (up to [`MAX_SAMPLES`]), preferring the most frequent groups, and
/// records exact prefix counts for each sample.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn insert_samples(
    pager: &mut Pager,
    sample_root: Option<u32>,
    next_rowid: &mut i64,
    table: &str,
    index: &str,
    root: u32,
    key_info: &crate::storage::keyinfo::KeyInfo,
    prefix: usize,
) -> Result<()> {
    if prefix == 0 {
        return Ok(());
    }
    let Some(sample_root) = sample_root else {
        return Ok(());
    };
    let encoding = pager.header().text_encoding;
    let mut entries: Vec<Vec<Value>> = Vec::new();
    let mut cursor = IndexCursor::seek(pager, root, &[])?;
    while let Some(row) = cursor.next_row() {
        entries.push(record::parse_with(&row?, encoding)?);
    }
    if entries.is_empty() {
        return Ok(());
    }

    // Contiguous groups sharing the first key column.
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    while start < entries.len() {
        let mut end = start + 1;
        while end < entries.len()
            && key_info.compare_prefix(&entries[start][..1], &entries[end])
                == std::cmp::Ordering::Equal
        {
            end += 1;
        }
        groups.push((start, end));
        start = end;
    }
    let picked: Vec<usize> = if groups.len() <= MAX_SAMPLES {
        groups.iter().map(|&(start, _)| start).collect()
    } else {
        let mut by_size: Vec<usize> = (0..groups.len()).collect();
        by_size.sort_by_key(|&position| std::cmp::Reverse(groups[position].1 - groups[position].0));
        let top = MAX_SAMPLES / 2;
        let mut chosen = std::collections::BTreeSet::new();
        for &position in by_size.iter().take(top) {
            chosen.insert(groups[position].0);
        }
        let remaining = MAX_SAMPLES - top;
        let step = groups.len().div_ceil(remaining).max(1);
        for position in (0..groups.len()).step_by(step) {
            if chosen.len() >= MAX_SAMPLES {
                break;
            }
            chosen.insert(groups[position].0);
        }
        chosen.into_iter().collect()
    };

    for position in picked {
        let sample = &entries[position];
        let mut neq = Vec::with_capacity(prefix);
        let mut less = Vec::with_capacity(prefix);
        let mut distinct_less = Vec::with_capacity(prefix);
        for width in 1..=prefix {
            let width = width.min(sample.len());
            if width == 0 {
                neq.push(1);
                less.push(0);
                distinct_less.push(0);
                continue;
            }
            let prefix_values = &sample[..width];
            let mut low = position;
            while low > 0
                && key_info.compare_prefix(prefix_values, &entries[low - 1])
                    == std::cmp::Ordering::Equal
            {
                low -= 1;
            }
            let mut high = position + 1;
            while high < entries.len()
                && key_info.compare_prefix(prefix_values, &entries[high])
                    == std::cmp::Ordering::Equal
            {
                high += 1;
            }
            neq.push((high - low) as i64);
            less.push(low as i64);
            let mut distinct = 0i64;
            let mut index = 0usize;
            while index < low {
                let group = &entries[index];
                let group_width = width.min(group.len());
                let group_prefix = &group[..group_width];
                index += 1;
                while index < low
                    && key_info.compare_prefix(group_prefix, &entries[index])
                        == std::cmp::Ordering::Equal
                {
                    index += 1;
                }
                distinct += 1;
            }
            distinct_less.push(distinct);
        }
        let join = |values: &[i64]| {
            values
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        };
        let payload = record::encode_with(
            &[
                Value::Text(table.to_owned()),
                Value::Text(index.to_owned()),
                Value::Text(join(&neq)),
                Value::Text(join(&less)),
                Value::Text(join(&distinct_less)),
                Value::Blob(record::encode_with(sample, encoding)),
            ],
            encoding,
        );
        BtreeWriter::table(pager, sample_root).insert_row(*next_rowid, &payload)?;
        *next_rowid = next_rowid.checked_add(1).ok_or(Error::Full)?;
    }
    Ok(())
}

/// Rows in a table, counting a WITHOUT ROWID table through its primary-key
/// index.
fn count_table_rows(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    without_rowid: bool,
) -> Result<i64> {
    if !without_rowid {
        return Ok(table::scan(pager, entry.root_page)?.len() as i64);
    }
    let mut cursor = IndexCursor::seek(pager, entry.root_page, &[])?;
    let mut count = 0i64;
    while let Some(row) = cursor.next_row() {
        row?;
        count += 1;
    }
    Ok(count)
}

/// Key rules and counted prefix length of one index.
fn index_key(
    entry: &schema::SchemaEntry,
    encoding: crate::storage::pager::TextEncoding,
    def: &crate::sql::ast::TableDef,
    entries: &[schema::SchemaEntry],
) -> Result<Option<(crate::storage::keyinfo::KeyInfo, usize)>> {
    if let Some(sql) = entry.sql.as_deref() {
        let Ok(create) = parser::parse_index_def(sql) else {
            return Ok(None);
        };
        let mut terms = Vec::with_capacity(create.columns.len());
        for term in &create.columns {
            let Some(column) = def
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&term.name))
            else {
                return Ok(None);
            };
            terms.push((column, term.collation.clone(), term.descending));
        }
        let (key_info, _) = index_key_info(def, &terms, encoding)?;
        return Ok(Some((key_info, terms.len())));
    }
    // An automatic index: match it by its position among the table's
    // autoindexes, which sqlite_schema lists in creation order.
    let ordinal = entries
        .iter()
        .filter(|other| {
            other.kind == "index" && other.table_name == entry.table_name && other.sql.is_none()
        })
        .position(|other| other.name == entry.name);
    let Some(auto) = ordinal.and_then(|ordinal| def.auto_indexes.get(ordinal)) else {
        return Ok(None);
    };
    let terms: Vec<(usize, Option<String>, bool)> = auto
        .columns
        .iter()
        .map(|column| (column.column, column.collation.clone(), column.descending))
        .collect();
    let (key_info, _) = index_key_info(def, &terms, encoding)?;
    Ok(Some((key_info, terms.len())))
}

/// `stat` tokens for an index: the entry count, then the rounded-up average
/// rows per distinct value of each key prefix.
fn index_tokens(
    pager: &mut Pager,
    root: u32,
    key_info: &crate::storage::keyinfo::KeyInfo,
    prefix: usize,
) -> Result<Vec<i64>> {
    let mut distinct = vec![0i64; prefix];
    let mut previous: Vec<Option<Vec<Value>>> = vec![None; prefix];
    let mut total = 0i64;
    let encoding = pager.header().text_encoding;
    let mut cursor = IndexCursor::seek(pager, root, &[])?;
    while let Some(row) = cursor.next_row() {
        let values = record::parse_with(&row?, encoding)?;
        total += 1;
        for width in 1..=prefix {
            let prefix_values = &values[..values.len().min(width)];
            let same = previous[width - 1].as_ref().is_some_and(|last| {
                key_info.compare_prefix(last, &values) == std::cmp::Ordering::Equal
            });
            if !same {
                distinct[width - 1] += 1;
                previous[width - 1] = Some(prefix_values.to_vec());
            }
        }
    }
    let mut tokens = Vec::with_capacity(prefix + 1);
    tokens.push(total);
    for count in distinct {
        // SQLite rounds up, but keeps an average just above 1 (<= 1.1) at 1
        // so a slightly skewed column is not over-estimated.
        let mut value = if count <= 0 {
            1
        } else {
            (total + count - 1) / count
        };
        if value == 2 && total * 10 <= count * 11 {
            value = 1;
        }
        tokens.push(value);
    }
    Ok(tokens)
}
