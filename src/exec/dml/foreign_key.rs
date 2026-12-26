#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::Assignment;

pub(in crate::exec) fn foreign_key_mismatch(child: &str, parent: &str) -> Error {
    Error::Message(format!(
        "foreign key mismatch - \"{child}\" referencing \"{parent}\""
    ))
}

pub(in crate::exec) fn foreign_key_failed() -> Error {
    Error::Constraint("FOREIGN KEY constraint failed".to_owned())
}

/// Finds one table's schema entry.
pub(in crate::exec) fn schema_table_entry(
    pager: &mut Pager,
    name: &str,
) -> Result<Option<schema::SchemaEntry>> {
    let entries = schema::load(pager)?;
    Ok(entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        .cloned())
}

/// Every row of a table as `(rowid, values)`, with the rowid alias filled in.
pub(in crate::exec) fn scan_rows(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
) -> Result<Vec<(Option<i64>, Vec<Value>)>> {
    if def.without_rowid {
        let (_, rows) = load_without_rowid_rows(pager, entry.root_page, def)?;
        Ok(rows.into_iter().map(|values| (None, values)).collect())
    } else {
        let (_, rows) = load_rows_with_alias(pager, entry.root_page, def)?;
        Ok(rows
            .into_iter()
            .map(|(rowid, values)| (Some(rowid), values))
            .collect())
    }
}

/// The unique indexes of a table, including automatic primary key and
/// `UNIQUE` indexes and explicit `CREATE UNIQUE INDEX` ones.
pub(in crate::exec) fn parent_unique_indexes(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
) -> Result<Vec<IndexInfo>> {
    let entries = schema::load(pager)?;
    let mut indexes = Vec::new();
    for (number, auto) in def.auto_indexes.iter().enumerate() {
        let terms: Vec<(usize, Option<String>, bool)> = auto
            .columns
            .iter()
            .map(|column| (column.column, column.collation.clone(), column.descending))
            .collect();
        let (key_info, pk_suffix) = index_key_info(def, &terms, pager.header().text_encoding)?;
        let column_indices: Vec<usize> = auto.columns.iter().map(|column| column.column).collect();
        if def.without_rowid && auto.origin == IndexOrigin::PrimaryKey {
            // The table b-tree itself is the primary key index.
            indexes.push(IndexInfo {
                root: entry.root_page,
                column_indices,
                key_info,
                unique: true,
                pk_suffix,
                filter: None,
            });
            continue;
        }
        let name = format!("sqlite_autoindex_{}_{}", entry.name, number + 1);
        let Some(index_entry) = entries.iter().find(|candidate| {
            candidate.kind == "index" && candidate.name.eq_ignore_ascii_case(&name)
        }) else {
            continue;
        };
        indexes.push(IndexInfo {
            root: index_entry.root_page,
            column_indices,
            key_info,
            unique: true,
            pk_suffix,
            filter: None,
        });
    }
    for index_entry in entries.iter().filter(|candidate| {
        candidate.kind == "index" && candidate.table_name.eq_ignore_ascii_case(&entry.name)
    }) {
        let Some(sql) = index_entry.sql.as_deref() else {
            continue;
        };
        let Ok(create) = parser::parse_index_def(sql) else {
            continue;
        };
        if !create.unique {
            continue;
        }
        let mut column_indices = Vec::new();
        let mut terms = Vec::new();
        let mut resolved = true;
        for term in &create.columns {
            if let Some(index) = def
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&term.name))
            {
                column_indices.push(index);
                terms.push((index, term.collation.clone(), term.descending));
            } else {
                resolved = false;
                break;
            }
        }
        if !resolved {
            continue;
        }
        let (key_info, pk_suffix) = index_key_info(def, &terms, pager.header().text_encoding)?;
        indexes.push(IndexInfo {
            root: index_entry.root_page,
            column_indices,
            key_info,
            unique: true,
            pk_suffix,
            filter: None,
        });
    }
    Ok(indexes)
}

/// Resolves the parent key of one foreign key, rejecting missing tables and
/// parent keys that are not the rowid or a unique index.
pub(in crate::exec) fn resolve_parent_key(
    pager: &mut Pager,
    child: &str,
    fk: &ForeignKey,
) -> Result<ParentKey> {
    let Some(entry) = schema_table_entry(pager, &fk.parent_table)? else {
        return Err(Error::TableNotFound(format!("main.{}", fk.parent_table)));
    };
    let name = entry.name.clone();
    let Some(def) = pager.table_def(&name)? else {
        return Err(foreign_key_mismatch(child, &fk.parent_table));
    };
    let mut columns = Vec::new();
    if fk.parent_columns.is_empty() {
        columns.extend(def.primary_key.iter().map(|pk| pk.column));
        if columns.is_empty() {
            return Err(foreign_key_mismatch(child, &fk.parent_table));
        }
    } else {
        for column in &fk.parent_columns {
            let Some(index) = def
                .columns
                .iter()
                .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
            else {
                return Err(foreign_key_mismatch(child, &fk.parent_table));
            };
            columns.push(index);
        }
    }
    let lookup = if columns.len() == 1 && def.columns[columns[0]].rowid_alias {
        ParentLookup::Rowid
    } else {
        let indexes = parent_unique_indexes(pager, &entry, &def)?;
        let found = indexes.into_iter().find_map(|index| {
            if index.column_indices.len() != columns.len() {
                return None;
            }
            let mut map = Vec::with_capacity(columns.len());
            for indexed in &index.column_indices {
                let position = columns.iter().position(|column| column == indexed)?;
                if map.contains(&position) {
                    return None;
                }
                map.push(position);
            }
            Some((index, map))
        });
        let Some((index, map)) = found else {
            return Err(foreign_key_mismatch(child, &fk.parent_table));
        };
        ParentLookup::Index { index, map }
    };
    let affinities = columns
        .iter()
        .map(|&column| Affinity::of_type(def.columns[column].type_name.as_deref()))
        .collect();
    let mut fields = Vec::with_capacity(columns.len());
    for &column in &columns {
        fields.push(KeyField::new(
            resolve_collation(pager, def.columns[column].collation.as_deref())?,
            false,
        ));
    }
    Ok(ParentKey {
        name,
        columns,
        key_info: KeyInfo::new(fields).with_encoding(pager.header().text_encoding),
        affinities,
        lookup,
    })
}

/// The child key of one row, or `None` when a column is NULL.
///
/// `MATCH SIMPLE` (the default, or when `match_type` is `NONE`/`SIMPLE`):
/// if any child key column is NULL, the constraint is not checked (it holds).
/// `MATCH FULL`: if any child key column is NULL, the constraint is violated.
/// `MATCH PARTIAL`: if all child key columns are NULL, the constraint holds;
/// if some but not all are NULL, the constraint is violated.
pub(in crate::exec) fn child_key(values: &[Value], fk: &ForeignKey) -> Option<Vec<Value>> {
    let mut key = Vec::with_capacity(fk.columns.len());
    let null_count = fk.columns
        .iter()
        .filter(|&&c| values.get(c).cloned().unwrap_or(Value::Null).is_null())
        .count();
    let all_null = null_count == fk.columns.len();
    let some_null = null_count > 0 && !all_null;

    match fk.match_type.as_deref() {
        Some("FULL") => {
            // Any NULL child key value violates the constraint.
            if some_null || null_count > 0 {
                return None;
            }
            for &column in &fk.columns {
                key.push(values.get(column).cloned().unwrap_or(Value::Null));
            }
            Some(key)
        }
        Some("PARTIAL") => {
            // All NULL → constraint holds; some‑but‑not‑all NULL → violation.
            if all_null {
                for &column in &fk.columns {
                    key.push(values.get(column).cloned().unwrap_or(Value::Null));
                }
                return Some(key);
            }
            if some_null {
                return None;
            }
            for &column in &fk.columns {
                key.push(values.get(column).cloned().unwrap_or(Value::Null));
            }
            Some(key)
        }
        _ => {
            // MATCH SIMPLE (default): NULL child key → constraint holds,
            // i.e. skip the check.
            for &column in &fk.columns {
                let value = values.get(column).cloned().unwrap_or(Value::Null);
                if value.is_null() {
                    return None;
                }
                key.push(value);
            }
            Some(key)
        }
    }
}

/// Applies each parent key column's affinity to a child key.
pub(in crate::exec) fn with_affinities(key: &[Value], affinities: &[Affinity]) -> Vec<Value> {
    key.iter()
        .enumerate()
        .map(|(index, value)| {
            value.apply_affinity(affinities.get(index).copied().unwrap_or_default())
        })
        .collect()
}

/// Enforces this table's foreign keys for one row.
///
/// `assigned` limits an UPDATE to the constraints whose child columns it
/// changed; `None` checks every constraint (an INSERT).
pub(in crate::exec) fn check_child_foreign_keys(
    pager: &mut Pager,
    table: &str,
    def: &TableDef,
    values: &[Value],
    assigned: Option<&[usize]>,
) -> Result<()> {
    if !pager.foreign_keys() {
        return Ok(());
    }
    for (fk_index, fk) in def.foreign_keys.iter().enumerate() {
        if let Some(assigned) = assigned
            && !fk.columns.iter().any(|column| assigned.contains(column))
        {
            continue;
        }
        // SQLite resolves the parent table and key before looking at the
        // values, so a mismatch is reported even for an all-NULL child key.
        let parent = resolve_parent_key(pager, table, fk)?;
        let Some(key) = child_key(values, fk) else {
            continue;
        };
        let key = with_affinities(&key, &parent.affinities);
        if parent.exists(pager, &key)? {
            continue;
        }
        let deferred = fk.is_deferred();
        pager.push_pending_foreign_key(PendingForeignKeyCheck {
            child_table: table.to_owned(),
            fk_index,
            key,
            deferred,
        });
    }
    Ok(())
}

/// Child rows whose key matches `key` under the parent key's rules.
pub(in crate::exec) fn matching_child_rows(
    pager: &mut Pager,
    child_table: &str,
    def: &TableDef,
    fk: &ForeignKey,
    parent: &ParentKey,
    key: &[Value],
) -> Result<Vec<(Option<i64>, Vec<Value>)>> {
    let Some(entry) = schema_table_entry(pager, child_table)? else {
        return Ok(Vec::new());
    };
    let mut matches = Vec::new();
    for (rowid, values) in scan_rows(pager, &entry, def)? {
        let Some(candidate) = child_key(&values, fk) else {
            continue;
        };
        let candidate = with_affinities(&candidate, &parent.affinities);
        if parent.key_info.matches_prefix(key, &candidate) {
            matches.push((rowid, values));
        }
    }
    Ok(matches)
}

/// Checks the pending foreign keys recorded so far.
///
/// Immediate checks run at the end of every statement; `all` also runs the
/// deferred ones, at COMMIT.
pub(in crate::exec) fn verify_pending_foreign_keys(pager: &mut Pager, all: bool) -> Result<()> {
    if !pager.foreign_keys() {
        pager.clear_pending_foreign_keys();
        return Ok(());
    }
    let pending = pager.take_pending_foreign_keys();
    let mut remaining = Vec::new();
    for check in pending {
        let deferred = check.deferred || pager.defer_foreign_keys();
        if deferred && !all {
            remaining.push(check);
            continue;
        }
        if let Err(err) = verify_one_foreign_key(pager, &check) {
            remaining.push(check);
            pager.restore_pending_foreign_keys(remaining);
            return Err(err);
        }
    }
    pager.restore_pending_foreign_keys(remaining);
    Ok(())
}

/// Verifies one pending check: the parent key must exist unless no child row
/// uses it any more.
pub(in crate::exec) fn verify_one_foreign_key(
    pager: &mut Pager,
    check: &PendingForeignKeyCheck,
) -> Result<()> {
    let Some(entry) = schema_table_entry(pager, &check.child_table)? else {
        return Ok(());
    };
    let Some(def) = pager.table_def(&entry.name)? else {
        return Ok(());
    };
    let Some(fk) = def.foreign_keys.get(check.fk_index) else {
        return Ok(());
    };
    let parent = resolve_parent_key(pager, &check.child_table, fk)?;
    if parent.exists(pager, &check.key)? {
        return Ok(());
    }
    if matching_child_rows(pager, &check.child_table, &def, fk, &parent, &check.key)?.is_empty() {
        return Ok(());
    }
    Err(foreign_key_failed())
}

/// Verifies immediate foreign key checks at the end of a statement.
pub(in crate::exec) fn finish_statement_foreign_keys(pager: &mut Pager) -> Result<()> {
    verify_pending_foreign_keys(pager, false)
}

/// Verifies every foreign key check before a commit.
pub(crate) fn check_commit_foreign_keys(pager: &mut Pager) -> Result<()> {
    verify_pending_foreign_keys(pager, true)
}

/// Runs the `ON DELETE`/`ON UPDATE` actions of every foreign key that
/// references `parent_table`, after one of its rows changed.
pub(in crate::exec) fn parent_foreign_key_actions(
    pager: &mut Pager,
    parent_table: &str,
    parent_def: &TableDef,
    old_values: &[Value],
    new_values: Option<&[Value]>,
) -> Result<()> {
    if !pager.foreign_keys() {
        return Ok(());
    }
    pager.enter_foreign_key()?;
    let result =
        parent_foreign_key_actions_inner(pager, parent_table, parent_def, old_values, new_values);
    pager.leave_foreign_key();
    result
}

/// The parent key columns a foreign key declares, without validating them.
pub(in crate::exec) fn declared_parent_columns(
    def: &TableDef,
    fk: &ForeignKey,
) -> Option<Vec<usize>> {
    if fk.parent_columns.is_empty() {
        if !def.primary_key.is_empty() {
            return Some(def.primary_key.iter().map(|pk| pk.column).collect());
        }
        return None;
    }
    fk.parent_columns
        .iter()
        .map(|name| {
            def.columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))
        })
        .collect()
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn parent_foreign_key_actions_inner(
    pager: &mut Pager,
    parent_table: &str,
    parent_def: &TableDef,
    old_values: &[Value],
    new_values: Option<&[Value]>,
) -> Result<()> {
    let entries = schema::load(pager)?;
    let child_tables: Vec<String> = entries
        .iter()
        .filter(|entry| entry.kind == "table")
        .map(|entry| entry.name.clone())
        .collect();
    drop(entries);
    for child_table in child_tables {
        let Some(child_entry) = schema_table_entry(pager, &child_table)? else {
            continue;
        };
        let Some(child_def) = pager.table_def(&child_entry.name)? else {
            continue;
        };
        if child_def.foreign_keys.is_empty() {
            continue;
        }
        for (fk_index, fk) in child_def.foreign_keys.iter().enumerate() {
            if !fk.parent_table.eq_ignore_ascii_case(parent_table) {
                continue;
            }
            // An UPDATE that leaves the parent key untouched does not run
            // actions, and does not validate the foreign key either.
            // If the referenced parent columns cannot be identified, there is
            // no parent key to compare, so the action is skipped (matching
            // SQLite, which only reports the mismatch on DELETE / child-side
            // checks). DELETE must still resolve and report mismatches.
            if let Some(new_values) = new_values {
                let Some(columns) = declared_parent_columns(parent_def, fk) else {
                    continue;
                };
                if columns
                    .iter()
                    .all(|&column| old_values.get(column) == new_values.get(column))
                {
                    continue;
                }
            }
            let parent = resolve_parent_key(pager, &child_table, fk)?;
            let old_key: Vec<Value> = parent
                .columns
                .iter()
                .map(|&column| old_values.get(column).cloned().unwrap_or(Value::Null))
                .collect();
            if old_key.iter().any(Value::is_null) {
                continue;
            }
            let new_key: Option<Vec<Value>> = new_values.map(|values| {
                parent
                    .columns
                    .iter()
                    .map(|&column| values.get(column).cloned().unwrap_or(Value::Null))
                    .collect()
            });
            if let Some(new_key) = &new_key
                && parent.key_info.compare_values(&old_key, new_key) == Ordering::Equal
            {
                continue;
            }
            let action = if new_values.is_some() {
                fk.on_update
            } else {
                fk.on_delete
            };
            let matches =
                matching_child_rows(pager, &child_table, &child_def, fk, &parent, &old_key)?;
            match action {
                ForeignKeyAction::NoAction => {
                    pager.push_pending_foreign_key(PendingForeignKeyCheck {
                        child_table: child_table.clone(),
                        fk_index,
                        key: old_key,
                        deferred: fk.is_deferred(),
                    });
                }
                ForeignKeyAction::Restrict => {
                    if !matches.is_empty() {
                        return Err(foreign_key_failed());
                    }
                }
                ForeignKeyAction::Cascade => {
                    for (rowid, values) in matches {
                        if let Some(new_key) = &new_key {
                            update_child_row(
                                pager,
                                &child_table,
                                &child_def,
                                fk,
                                rowid,
                                &values,
                                new_key,
                            )?;
                        } else {
                            delete_child_row(pager, &child_table, rowid, &values)?;
                        }
                    }
                }
                ForeignKeyAction::SetNull | ForeignKeyAction::SetDefault => {
                    let mut replacements = Vec::with_capacity(fk.columns.len());
                    for &column in &fk.columns {
                        if action == ForeignKeyAction::SetNull {
                            replacements.push(Value::Null);
                        } else {
                            let default = child_def
                                .defaults
                                .iter()
                                .find(|(index, _)| *index == column)
                                .map(|(_, expr)| eval_constant(expr))
                                .transpose()?;
                            replacements.push(default.unwrap_or(Value::Null));
                        }
                    }
                    for (rowid, values) in matches {
                        update_child_row(
                            pager,
                            &child_table,
                            &child_def,
                            fk,
                            rowid,
                            &values,
                            &replacements,
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Deletes one child row through the normal row-level delete path.
pub(in crate::exec) fn delete_child_row(
    pager: &mut Pager,
    table: &str,
    rowid: Option<i64>,
    values: &[Value],
) -> Result<()> {
    let Some(filter) = row_identity_filter(pager, table, rowid, values)? else {
        return Ok(());
    };
    let delete = Delete {
        table: table.to_owned(),
        schema: None,
        alias: None,
        with: None,
        filter: Some(filter),
        returning: Vec::new(),
    };
    execute_delete(pager, &delete)?;
    Ok(())
}

/// Updates the foreign key columns of one child row through the normal
/// row-level update path.
pub(in crate::exec) fn update_child_row(
    pager: &mut Pager,
    table: &str,
    def: &TableDef,
    fk: &ForeignKey,
    rowid: Option<i64>,
    values: &[Value],
    replacements: &[Value],
) -> Result<()> {
    let Some(filter) = row_identity_filter(pager, table, rowid, values)? else {
        return Ok(());
    };
    let assignments: Vec<Assignment> = fk
        .columns
        .iter()
        .zip(replacements)
        .map(|(&column, value)| Assignment {
            columns: vec![def.columns[column].name.clone()],
            value: Expr::Literal(value_to_literal(value.clone())),
        })
        .collect();
    let update = Update {
        table: table.to_owned(),
        schema: None,
        alias: None,
        with: None,
        from: Vec::new(),
        assignments,
        filter: Some(filter),
        conflict: None,
        returning: Vec::new(),
    };
    execute_update(pager, &update)?;
    Ok(())
}

/// A WHERE clause selecting exactly one row, by rowid when the table has one
/// and by primary key otherwise.
pub(in crate::exec) fn row_identity_filter(
    pager: &mut Pager,
    table: &str,
    rowid: Option<i64>,
    values: &[Value],
) -> Result<Option<Expr>> {
    let Some(entry) = schema_table_entry(pager, table)? else {
        return Ok(None);
    };
    let Some(def) = pager.table_def(&entry.name)? else {
        return Ok(None);
    };
    if let Some(rowid) = rowid {
        let Some(name) = ["rowid", "_rowid_", "oid"].into_iter().find(|candidate| {
            !def.columns
                .iter()
                .any(|column| column.name.eq_ignore_ascii_case(candidate))
        }) else {
            return Ok(None);
        };
        return Ok(Some(Expr::Binary {
            left: Box::new(Expr::Column {
                table: None,
                name: name.to_owned(),
            }),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(Literal::Integer(rowid))),
        }));
    }
    let mut terms = Vec::new();
    for pk in &def.primary_key {
        terms.push(Expr::Binary {
            left: Box::new(Expr::Column {
                table: None,
                name: def.columns[pk.column].name.clone(),
            }),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(value_to_literal(
                values.get(pk.column).cloned().unwrap_or(Value::Null),
            ))),
        });
    }
    Ok(conjunction(terms))
}

/// Joins expressions with `AND`, or `None` for an empty list.
pub(in crate::exec) fn conjunction(mut terms: Vec<Expr>) -> Option<Expr> {
    if terms.is_empty() {
        return None;
    }
    let mut expr = terms.remove(0);
    for term in terms {
        expr = Expr::Binary {
            left: Box::new(expr),
            op: BinaryOp::And,
            right: Box::new(term),
        };
    }
    Some(expr)
}

/// Rows reported by `PRAGMA foreign_key_check`, as
/// `(table, rowid, parent, fkid)`.
pub(in crate::exec) fn foreign_key_check(
    pager: &mut Pager,
    only: Option<&str>,
) -> Result<Vec<Vec<Value>>> {
    let entries = schema::load(pager)?;
    let tables: Vec<String> = entries
        .iter()
        .filter(|entry| entry.kind == "table")
        .map(|entry| entry.name.clone())
        .collect();
    drop(entries);
    let mut rows = Vec::new();
    for table in tables {
        if let Some(only) = only
            && !table.eq_ignore_ascii_case(only)
        {
            continue;
        }
        let Some(entry) = schema_table_entry(pager, &table)? else {
            continue;
        };
        let Some(def) = pager.table_def(&entry.name)? else {
            continue;
        };
        if def.foreign_keys.is_empty() {
            continue;
        }
        let scanned = scan_rows(pager, &entry, &def)?;
        // Resolve once per FK (mismatch is an error even when no row uses the key).
        let mut checks = Vec::new();
        for (fk_index, fk) in def.foreign_keys.iter().enumerate().rev() {
            let fkid = def.foreign_keys.len() - 1 - fk_index;
            let parent = if schema_table_entry(pager, &fk.parent_table)?.is_none() {
                None
            } else {
                Some(resolve_parent_key(pager, &table, fk)?)
            };
            checks.push((fkid, fk, parent));
        }
        // Oracle reports violations in row order, and within a row by fkid.
        for (rowid, values) in &scanned {
            for (fkid, fk, parent) in &checks {
                let Some(key) = child_key(values, fk) else {
                    continue;
                };
                let violation = match parent {
                    None => true,
                    Some(parent) => {
                        let key = with_affinities(&key, &parent.affinities);
                        !parent.exists(pager, &key)?
                    }
                };
                if violation {
                    rows.push(vec![
                        Value::Text(table.clone()),
                        rowid.map_or(Value::Null, Value::Integer),
                        Value::Text(fk.parent_table.clone()),
                        Value::Integer(*fkid as i64),
                    ]);
                }
            }
        }
    }
    Ok(rows)
}
