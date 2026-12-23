//! `ANALYZE`: populate `sqlite_stat1` with row and index distributions.
//!
//! The planner reads the same table through [`super::query::Statistics`].
//! `sqlite_stat4` samples are not collected yet.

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
const STAT1_SQL: &str = "CREATE TABLE sqlite_stat1(tbl,idx,stat)";

/// Runs `ANALYZE [schema.]name`.
///
/// `name` may be a table or an index; without it every table is analyzed.
#[allow(clippy::too_many_lines)]
pub fn analyze(
    pager: &mut Pager,
    schema_name: Option<&str>,
    name: Option<&str>,
) -> Result<QueryResult> {
    if let Some(schema_name) = schema_name
        && !schema_name.eq_ignore_ascii_case("main")
        && !schema_name.eq_ignore_ascii_case("temp")
    {
        return Err(Error::Unsupported("ANALYZE on an attached database"));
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

    let stat_root = ensure_stat1(pager)?;
    clear_stat_rows(pager, stat_root, &tables, only_index.as_ref())?;

    let mut next_rowid = crate::storage::btree::max_rowid(pager, stat_root)?
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(Error::Full)?;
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
        }
    }

    Ok(QueryResult {
        columns: Vec::new(),
        rows: Vec::new(),
    })
}

/// Root page of `sqlite_stat1`, creating the table when it does not exist.
fn ensure_stat1(pager: &mut Pager) -> Result<u32> {
    if let Ok(root) = stat1_root(pager) {
        return Ok(root);
    }
    let root = create_empty_tree(pager, TreeKind::Table)?;
    let rowid = crate::storage::btree::max_rowid(pager, 1)?
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(Error::Full)?;
    let payload = record::encode(&[
        Value::Text("table".to_owned()),
        Value::Text(STAT1.to_owned()),
        Value::Text(STAT1.to_owned()),
        Value::Integer(i64::from(root)),
        Value::Text(STAT1_SQL.to_owned()),
    ]);
    BtreeWriter::table(pager, 1).insert_row(rowid, &payload)?;
    pager.bump_schema_cookie();
    Ok(root)
}

fn stat1_root(pager: &mut Pager) -> Result<u32> {
    let entries = schema::load(pager)?;
    entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(STAT1))
        .map(|entry| entry.root_page)
        .ok_or_else(|| Error::TableNotFound(STAT1.to_owned()))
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
    let payload = record::encode(&[
        Value::Text(table.to_owned()),
        index.map_or(Value::Null, |name| Value::Text(name.to_owned())),
        Value::Text(stat),
    ]);
    BtreeWriter::table(pager, stat_root).insert_row(*next_rowid, &payload)?;
    *next_rowid = next_rowid.checked_add(1).ok_or(Error::Full)?;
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
        if count <= 0 {
            tokens.push(1);
        } else {
            tokens.push((total + count - 1) / count);
        }
    }
    Ok(tokens)
}
