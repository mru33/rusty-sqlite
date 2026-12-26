#[allow(clippy::wildcard_imports)]
use super::*;

pub(in crate::exec) fn unique_constraint_error(table: &str, columns: &[String]) -> Error {
    Error::Constraint(unique_constraint_message(table, columns))
}

/// The UNIQUE constraint error for a primary key or rowid conflict.
pub(in crate::exec) fn primary_key_constraint_error(table: &str, columns: &[String]) -> Error {
    Error::PrimaryKey(unique_constraint_message(table, columns))
}

fn unique_constraint_message(table: &str, columns: &[String]) -> String {
    let list = columns
        .iter()
        .map(|column| format!("{table}.{column}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("UNIQUE constraint failed: {list}")
}

/// Checks the rowid alias first, then the unique indexes newest-first.
pub(in crate::exec) fn check_rowid_conflict(
    pager: &mut Pager,
    root: u32,
    rowid: i64,
    table: &str,
    alias_index: Option<usize>,
    def: &TableDef,
) -> Result<()> {
    if table::lookup(pager, root, rowid)?.is_some() {
        let column = alias_index.map_or_else(
            || "rowid".to_owned(),
            |index| def.columns[index].name.clone(),
        );
        return Err(primary_key_constraint_error(table, &[column]));
    }
    Ok(())
}

/// Whether `values`/`rowid` belongs in a partial index (or the index is not
/// partial). A row that does not satisfy a partial index predicate cannot
/// conflict with that index.
fn row_in_partial_index(
    pager: &mut Pager,
    index: &IndexInfo,
    values: &[Value],
    rowid: Option<i64>,
    def: &TableDef,
) -> Result<bool> {
    let Some(filter) = index.filter.as_deref() else {
        return Ok(true);
    };
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations(pager, def)?;
    let affinities = column_affinities(def);
    let table = eval::TableRow {
        name: "",
        columns: &columns,
        values,
        collations: &collations,
        affinities: &affinities,
        rowid,
        has_rowid: rowid.is_some(),
        hidden: &[],
        merged: Vec::new(),
        aux: None,
    };
    let scope = [table];
    let context = RowContext::new(&scope);
    let mut hooks = ExecutorHooks { pager };
    Ok(eval::is_truthy(&eval::eval_with(
        filter, &context, &mut hooks,
    )?))
}

pub(in crate::exec) fn check_index_conflicts(
    pager: &mut Pager,
    indexes: &[IndexInfo],
    values: &[Value],
    rowid: Option<i64>,
    table: &str,
    def: &TableDef,
) -> Result<()> {
    for index in indexes.iter().rev().filter(|index| index.unique) {
        if !row_in_partial_index(pager, index, values, rowid, def)? {
            continue;
        }
        let Some(key) = index_key(values, &index.column_indices) else {
            continue;
        };
        if index_key_exists(pager, index, &key)? {
            let columns: Vec<String> = index
                .column_indices
                .iter()
                .map(|&column| def.columns[column].name.clone())
                .collect();
            return Err(unique_constraint_error(table, &columns));
        }
    }
    Ok(())
}

/// Finds the row stored under a unique index key, if any.
pub(in crate::exec) fn index_conflicting_row(
    pager: &mut Pager,
    root: u32,
    index: &IndexInfo,
    key: &[Value],
    def: &TableDef,
) -> Result<Option<(i64, Vec<Value>)>> {
    let encoding = pager.header().text_encoding;
    let mut cursor = IndexCursor::seek_with_key_info(pager, index.root, key, &index.key_info)?;
    while let Some(entry) = cursor.next_row() {
        let values = record::parse_with(&entry?, encoding)?;
        match index.key_info.compare_prefix(key, &values) {
            // The key sorts after this entry: keep scanning.
            Ordering::Greater => {}
            Ordering::Equal => {
                let rowid = match values.last() {
                    Some(Value::Integer(rowid)) => *rowid,
                    _ => return Err(Error::InvalidDatabase("index entry has no rowid")),
                };
                let fields = table::lookup(pager, root, rowid)?.ok_or(Error::InvalidDatabase(
                    "index entry points to a missing row",
                ))?;
                return Ok(Some((rowid, decode_row(def, &fields, Some(rowid))?)));
            }
            // The key sorts before this entry: it cannot appear later.
            Ordering::Less => return Ok(None),
        }
    }
    Ok(None)
}

fn strip_outer_parens(expr: &crate::sql::ast::Expr) -> &crate::sql::ast::Expr {
    match expr {
        crate::sql::ast::Expr::Parenthesized(inner) => strip_outer_parens(inner),
        other => other,
    }
}

fn exprs_match_ignoring_outer_parens(
    a: &crate::sql::ast::Expr,
    b: &crate::sql::ast::Expr,
) -> bool {
    strip_outer_parens(a) == strip_outer_parens(b)
}

/// Finds the row conflicting with `resolved` at one uniqueness constraint.
pub(in crate::exec) fn source_conflict(
    pager: &mut Pager,
    root: u32,
    source: ConflictSource,
    indexes: &[IndexInfo],
    resolved: &[Value],
    rowid: i64,
    def: &TableDef,
) -> Result<Option<(i64, Vec<Value>)>> {
    match source {
        ConflictSource::Rowid => match table::lookup(pager, root, rowid)? {
            Some(fields) => Ok(Some((rowid, decode_row(def, &fields, Some(rowid))?))),
            None => Ok(None),
        },
        ConflictSource::Index(position) => {
            let index = &indexes[position];
            if !row_in_partial_index(pager, index, resolved, Some(rowid), def)? {
                return Ok(None);
            }
            let Some(key) = index_key(resolved, &index.column_indices) else {
                return Ok(None);
            };
            index_conflicting_row(pager, root, index, &key, def)
        }
    }
}

/// Resolves an UPSERT target to the constraint it names.
pub(in crate::exec) fn resolve_upsert_target(
    target: &UpsertTarget,
    def: &TableDef,
    indexes: &[IndexInfo],
    alias_index: Option<usize>,
) -> Result<ConflictSource> {
    let mut wanted: Vec<String> = target
        .columns
        .iter()
        .map(|column| column.to_ascii_lowercase())
        .collect();
    // SQLite resolves the target columns as names first.
    for column in &target.columns {
        let known = def
            .columns
            .iter()
            .any(|candidate| candidate.name.eq_ignore_ascii_case(column))
            || eval::is_rowid_name(column);
        if !known {
            return Err(Error::NoSuchColumn(column.clone()));
        }
    }
    wanted.sort();
    if wanted.len() == 1 {
        // A declared column keeps its name; only an otherwise unknown
        // `rowid`/`_rowid_`/`oid` names the hidden rowid.
        let named_column = def
            .columns
            .iter()
            .any(|column| column.name.eq_ignore_ascii_case(&wanted[0]));
        let is_alias = alias_index
            .is_some_and(|alias| wanted[0] == def.columns[alias].name.to_ascii_lowercase());
        if is_alias || (!named_column && eval::is_rowid_name(&wanted[0])) {
            return Ok(ConflictSource::Rowid);
        }
    }
    for (position, index) in indexes.iter().enumerate() {
        if !index.unique {
            continue;
        }
        // SQLite cannot match a conflict target against an index that holds
        // the INTEGER PRIMARY KEY alias: the target term resolves to the
        // rowid, while the index column is an ordinary column expression.
        if alias_index.is_some_and(|alias| index.column_indices.contains(&alias)) {
            continue;
        }
        let mut columns: Vec<String> = index
            .column_indices
            .iter()
            .map(|&column| def.columns[column].name.to_ascii_lowercase())
            .collect();
        // Repeated index columns are kept: UNIQUE(a, a) matches only a
        // target that names `a` twice.
        columns.sort();
        if columns == wanted {
            // A partial unique index only matches a target whose WHERE is the
            // same as the index predicate. A non-partial index matches
            // regardless of a target WHERE.
            if let Some(index_filter) = &index.filter {
                match &target.filter {
                    Some(target_filter)
                        if exprs_match_ignoring_outer_parens(
                            target_filter,
                            index_filter.as_ref(),
                        ) => {}
                    _ => continue,
                }
            }
            return Ok(ConflictSource::Index(position));
        }
    }
    Err(Error::Message(
        "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint".to_owned(),
    ))
}

/// The order in which uniqueness constraints are checked for one row.
pub(in crate::exec) fn conflict_sources(
    targets: &[Option<ConflictSource>],
    indexes: &[IndexInfo],
) -> Vec<ConflictSource> {
    let mut sources = Vec::new();
    for target in targets.iter().flatten() {
        if !sources.contains(target) {
            sources.push(*target);
        }
    }
    if !sources.contains(&ConflictSource::Rowid) {
        sources.push(ConflictSource::Rowid);
    }
    for position in (0..indexes.len()).rev() {
        if indexes[position].unique && !sources.contains(&ConflictSource::Index(position)) {
            sources.push(ConflictSource::Index(position));
        }
    }
    sources
}

/// The UPSERT clause matching a conflict, if one does.
pub(in crate::exec) fn matching_upsert<'a>(
    upserts: &'a [Upsert],
    targets: &[Option<ConflictSource>],
    source: ConflictSource,
) -> Option<&'a Upsert> {
    for (upsert, target) in upserts.iter().zip(targets) {
        match target {
            Some(target) if *target == source => return Some(upsert),
            None => return Some(upsert),
            _ => {}
        }
    }
    None
}

/// Deletes one row, firing DELETE triggers when `fire` is set.
///
/// Returns `false` when a BEFORE DELETE trigger raised `IGNORE`: the row is
/// then left alone and the caller reports the original UNIQUE error.
#[allow(clippy::too_many_arguments)]
pub(in crate::exec) fn replace_delete_row(
    pager: &mut Pager,
    table: &str,
    def: &TableDef,
    root: u32,
    indexes: &[IndexInfo],
    columns: &[String],
    rowid: i64,
    values: &[Value],
    collations: &[Collation],
    alias_index: Option<usize>,
    fire: bool,
) -> Result<bool> {
    // Rows read straight from the table store the rowid alias as NULL.
    let resolved = image_values(values, alias_index, rowid);
    let old_image = RowImage::collated(
        columns.to_vec(),
        resolved.clone(),
        Some(rowid),
        collations.to_vec(),
    )
    .with_alias_index(alias_index);
    let event = TriggerEvent::Delete;
    if fire
        && matches!(
            trigger::fire(
                pager,
                table,
                TriggerTiming::Before,
                &event,
                Some(&old_image),
                None,
            )?,
            TriggerOutcome::Ignore
        )
    {
        return Ok(false);
    }
    delete_index_entries(pager, indexes, &resolved, Some(rowid), def)?;
    BtreeWriter::table(pager, root).delete_row(rowid)?;
    // A REPLACE delete runs the parent-side foreign key actions, like a
    // DELETE statement does.
    parent_foreign_key_actions(pager, table, def, &resolved, None)?;
    if fire {
        trigger::fire(
            pager,
            table,
            TriggerTiming::After,
            &event,
            Some(&old_image),
            None,
        )?;
    }
    Ok(true)
}

/// Runs the `DO UPDATE` arm of an UPSERT. Returns the `RETURNING` row, if the
/// update happened.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(in crate::exec) fn upsert_update(
    pager: &mut Pager,
    table: &str,
    def: &TableDef,
    root: u32,
    indexes: &[IndexInfo],
    existing_rowid: i64,
    existing_values: &[Value],
    excluded_values: &[Value],
    excluded_rowid: i64,
    assignments: &[(String, Expr)],
    filter: Option<&Expr>,
    returning: &[SelectItem],
) -> Result<Option<Vec<Value>>> {
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations(pager, def)?;
    let affinities = column_affinities(def);
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);
    let existing_resolved = image_values(existing_values, alias_index, existing_rowid);
    let excluded_hidden = vec![true; columns.len()];
    // The existing row is the visible scope for unqualified names; the
    // excluded row is reachable only through its `excluded` qualifier.
    let existing_row = TableRow {
        name: table,
        columns: &columns,
        values: &existing_resolved,
        collations: &collations,
        affinities: &affinities,
        rowid: Some(existing_rowid),
        hidden: &[],
        has_rowid: false,
        merged: Vec::new(),
        aux: None,
    };
    let excluded_row = TableRow {
        name: "excluded",
        columns: &columns,
        values: excluded_values,
        collations: &collations,
        affinities: &affinities,
        rowid: Some(excluded_rowid),
        hidden: &excluded_hidden,
        has_rowid: false,
        merged: Vec::new(),
        aux: None,
    };
    let excluded_scope = RowContext::new(std::slice::from_ref(&excluded_row));
    let mut context = RowContext::new(std::slice::from_ref(&existing_row));
    context.outer = Some(&excluded_scope);
    if let Some(filter) = filter {
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        if !eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?) {
            return Ok(None);
        }
    }

    let mut new_values = existing_values.to_vec();
    let mut new_rowid = existing_rowid;
    for (column, expr) in assignments {
        let index = def
            .columns
            .iter()
            .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
            .ok_or_else(|| Error::NoSuchColumn(column.clone()))?;
        if def.is_generated(index) {
            return Err(Error::Message(format!(
                "cannot UPDATE generated column \"{}\"",
                def.columns[index].name
            )));
        }
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        let value = eval::eval_with(expr, &context, &mut hooks)?;
        if Some(index) == alias_index {
            match value.apply_affinity(Affinity::Integer) {
                Value::Integer(rowid) => new_rowid = rowid,
                _ => return Err(Error::Message("datatype mismatch".to_owned())),
            }
        } else {
            new_values[index] = value.apply_affinity(affinities[index]);
        }
    }
    if let Some(index) = alias_index {
        new_values[index] = Value::Null;
    }
    compute_generated(def, &mut new_values, Some(new_rowid), false)?;
    check_strict_types(table, def, &new_values)?;
    let resolved = image_values(&new_values, alias_index, new_rowid);
    let assigned_indices: Vec<usize> = assignments
        .iter()
        .filter_map(|(column, _)| {
            def.columns
                .iter()
                .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
        })
        .collect();

    let old_image = RowImage::collated(
        columns.clone(),
        existing_resolved.clone(),
        Some(existing_rowid),
        collations.clone(),
    )
    .with_alias_index(alias_index);
    let new_image = RowImage::collated(
        columns.clone(),
        resolved.clone(),
        Some(new_rowid),
        collations.clone(),
    )
    .with_alias_index(alias_index);
    let assigned: Vec<String> = assignments
        .iter()
        .map(|(column, _)| column.clone())
        .collect();
    let event = TriggerEvent::Update(&assigned);
    let before = trigger::has(pager, table, TriggerTiming::Before, &event)?;
    if before
        && matches!(
            trigger::fire(
                pager,
                table,
                TriggerTiming::Before,
                &event,
                Some(&old_image),
                Some(&new_image),
            )?,
            TriggerOutcome::Ignore
        )
    {
        return Ok(None);
    }

    // A BEFORE trigger may have deleted the row or changed columns this DO
    // UPDATE did not assign; skip it or reload those columns.
    let Some(current) = lookup_aliased(pager, root, &columns, alias_index, existing_rowid, def)?
    else {
        return Ok(None);
    };
    for (index, value) in current.iter().enumerate() {
        if Some(index) != alias_index && !assigned_indices.contains(&index) {
            new_values[index] = value.clone();
        }
    }
    if let Some(index) = alias_index {
        new_values[index] = Value::Null;
    }
    compute_generated(def, &mut new_values, Some(new_rowid), false)?;
    check_strict_types(table, def, &new_values)?;
    let resolved = image_values(&new_values, alias_index, new_rowid);
    let new_image = RowImage::collated(
        columns.clone(),
        resolved.clone(),
        Some(new_rowid),
        collations.clone(),
    )
    .with_alias_index(alias_index);

    let mut check_values = new_values.clone();
    if let Some(index) = alias_index {
        check_values[index] = Value::Integer(new_rowid);
    }
    check_constraints(table, def, &check_values, Some(new_rowid))?;
    if new_rowid != existing_rowid {
        check_rowid_conflict(pager, root, new_rowid, table, alias_index, def)?;
    }
    delete_index_entries(pager, indexes, &current, Some(existing_rowid), def)?;
    check_index_conflicts(pager, indexes, &resolved, Some(new_rowid), table, def)?;
    pager.notify_preupdate(
        crate::storage::pager::ChangeOp::Update,
        table,
        existing_rowid,
        new_rowid,
        Some(&existing_resolved),
        Some(&resolved),
    );
    insert_index_entries(pager, indexes, &resolved, Some(new_rowid), def)?;
    BtreeWriter::table(pager, root).delete_row(existing_rowid)?;
    let payload = encode_stored(def, &new_values, pager.header().text_encoding);
    BtreeWriter::table(pager, root).insert_row(new_rowid, &payload)?;
    pager.notify_update(crate::storage::pager::ChangeOp::Update, table, new_rowid);
    check_child_foreign_keys(pager, table, def, &resolved, Some(&assigned_indices))?;
    parent_foreign_key_actions(pager, table, def, &current, Some(&resolved))?;

    let returned = if returning.is_empty() {
        None
    } else {
        Some(eval_returning(
            pager,
            returning,
            table,
            &columns,
            &resolved,
            Some(new_rowid),
            &collations,
            &affinities,
        )?)
    };
    let after = trigger::has(pager, table, TriggerTiming::After, &event)?;
    if after {
        trigger::fire(
            pager,
            table,
            TriggerTiming::After,
            &event,
            Some(&old_image),
            Some(&new_image),
        )?;
    }
    Ok(returned)
}

/// Turns a constraint error into one carrying a conflict action.
pub(in crate::exec) fn as_conflict(err: Error, action: ConflictAction) -> Error {
    match err {
        Error::Constraint(message) => Error::Conflict {
            action,
            message,
            primary_key: false,
        },
        Error::PrimaryKey(message) => Error::Conflict {
            action,
            message,
            primary_key: true,
        },
        other => other,
    }
}
