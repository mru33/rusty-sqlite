#[allow(clippy::wildcard_imports)]
use super::*;

/// One entry of an INSERT column list.
enum InsertTarget {
    /// A declared column, by index.
    Column(usize),
    /// The rowid pseudo-column (`rowid`, `_rowid_` or `oid`).
    Rowid,
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_insert(pager: &mut Pager, insert: &Insert) -> Result<QueryResult> {
    if insert.with.is_some() {
        let mut resolved = insert.clone();
        resolve_insert_ctes(&mut resolved)?;
        return execute_insert(pager, &resolved);
    }
    ensure_writable_target(pager, insert.schema.as_deref(), &insert.table)?;
    let _changes = eval::DmlGuard::enter();
    if is_view(pager, &insert.table)? {
        return execute_insert_view(pager, insert);
    }
    let (root, def, table_name) = load_table_for_write(pager, &insert.table)?;
    if def.without_rowid {
        execute_insert_without_rowid(pager, insert, root, &def, &table_name)?;
        return Ok(empty_result());
    }

    let alias_index = def.columns.iter().position(|column| column.rowid_alias);
    let target_indices: Vec<InsertTarget> = if matches!(insert.source, InsertSource::DefaultValues)
    {
        Vec::new()
    } else if insert.columns.is_empty() {
        (0..def.columns.len())
            .filter(|&index| !def.is_generated(index))
            .map(InsertTarget::Column)
            .collect()
    } else {
        insert
            .columns
            .iter()
            .map(|name| {
                if let Some(index) = def
                    .columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(name))
                {
                    if def.is_generated(index) {
                        return Err(Error::Message(format!(
                            "cannot INSERT into generated column \"{}\"",
                            def.columns[index].name
                        )));
                    }
                    return Ok(InsertTarget::Column(index));
                }
                if eval::is_rowid_name(name) {
                    // `rowid` names the INTEGER PRIMARY KEY alias when the
                    // table has one, and the hidden rowid otherwise.
                    return Ok(alias_index.map_or(InsertTarget::Rowid, InsertTarget::Column));
                }
                Err(Error::NoSuchColumn(name.clone()))
            })
            .collect::<Result<_>>()?
    };
    let affinities = column_affinities(&def);
    let collations = column_collations(&def)?;
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();

    let mut allocator = RowidAllocator::new(pager, root, &def, &table_name)?;
    let indexes = load_indexes(pager, &table_name, &def)?;

    let targets: Vec<Option<ConflictSource>> = insert
        .upserts
        .iter()
        .map(|upsert| match &upsert.target {
            Some(target) => resolve_upsert_target(target, &def, &indexes, alias_index).map(Some),
            None => Ok(None),
        })
        .collect::<Result<_>>()?;
    let sources = conflict_sources(&targets, &indexes);
    let action = insert.conflict.unwrap_or(ConflictAction::Abort);

    let input_rows: Vec<Vec<Value>> = match &insert.source {
        InsertSource::Values(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut values = Vec::with_capacity(row.len());
                for expr in row {
                    values.push(eval_constant_query(pager, expr)?);
                }
                out.push(values);
            }
            out
        }
        InsertSource::Select(query) => execute_query(pager, query)?.rows,
        InsertSource::DefaultValues => vec![Vec::new()],
    };

    let event = TriggerEvent::Insert;
    let before = trigger::has(pager, &table_name, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &table_name, TriggerTiming::After, &event)?;
    let mut returned = Vec::new();

    for row in &input_rows {
        if row.len() != target_indices.len() {
            return Err(Error::Message(if insert.columns.is_empty() {
                format!(
                    "table {table_name} has {} columns but {} values were supplied",
                    target_indices.len(),
                    row.len()
                )
            } else {
                format!("{} values for {} columns", row.len(), target_indices.len())
            }));
        }

        let mut values = default_values(&def)?;
        let mut explicit_rowid = None;
        for (value, target) in row.iter().zip(&target_indices) {
            let index = match *target {
                InsertTarget::Rowid => {
                    match value.apply_affinity(Affinity::Integer) {
                        Value::Null => {}
                        Value::Integer(rowid) => explicit_rowid = Some(rowid),
                        _ => return Err(Error::Message("datatype mismatch".to_owned())),
                    }
                    continue;
                }
                InsertTarget::Column(index) => index,
            };
            if Some(index) == alias_index {
                match value.apply_affinity(Affinity::Integer) {
                    Value::Null => {}
                    Value::Integer(rowid) => explicit_rowid = Some(rowid),
                    _ => return Err(Error::Message("datatype mismatch".to_owned())),
                }
                // The rowid alias is stored as NULL in the record.
            } else {
                values[index] = value.clone();
            }
        }

        for (index, value) in values.iter_mut().enumerate() {
            if Some(index) != alias_index {
                *value = value.apply_affinity(affinities[index]);
            }
        }

        // A BEFORE trigger sees -1 when the rowid is not known yet.
        let provisional = explicit_rowid.unwrap_or(-1);
        compute_generated(&def, &mut values, Some(provisional), false)?;
        // STRICT types are checked before BEFORE triggers, and cannot be
        // suppressed by a conflict clause.
        check_strict_types(&table_name, &def, &values)?;
        if before {
            let new_image = RowImage::collated(
                columns.clone(),
                image_values(&values, alias_index, provisional),
                Some(provisional),
                collations.clone(),
            )
            .with_alias_index(alias_index);
            if matches!(
                trigger::fire(
                    pager,
                    &table_name,
                    TriggerTiming::Before,
                    &event,
                    None,
                    Some(&new_image),
                )?,
                TriggerOutcome::Ignore
            ) {
                continue;
            }
            // Trigger programs may have inserted rows of their own.
            allocator.refresh(pager, root)?;
        }

        let rowid = if let Some(rowid) = explicit_rowid {
            allocator.explicit(rowid);
            rowid
        } else {
            let rowid = allocator.candidate()?;
            // AUTOINCREMENT burns the rowid even when the row is later
            // skipped by a conflict.
            if allocator.auto {
                allocator.commit(rowid);
            }
            rowid
        };
        // The rowid is known now: recompute generated columns that read it.
        compute_generated(&def, &mut values, Some(rowid), false)?;
        let resolved = image_values(&values, alias_index, rowid);

        // NOT NULL and CHECK: IGNORE skips, REPLACE still aborts.
        if let Err(err) = check_constraints(&table_name, &def, &resolved, Some(rowid)) {
            match action {
                ConflictAction::Ignore => continue,
                ConflictAction::Replace => return Err(err),
                other => {
                    // FAIL keeps the rows already written, but SQLite does
                    // not write sqlite_sequence for it.
                    return Err(as_conflict(err, other));
                }
            }
        }

        let mut inserted = false;
        loop {
            let mut hit = None;
            for source in &sources {
                if let Some((conflict_rowid, conflict_values)) =
                    source_conflict(pager, root, *source, &indexes, &resolved, rowid, &def)?
                {
                    hit = Some((*source, conflict_rowid, conflict_values));
                    break;
                }
            }
            let Some((source, conflict_rowid, conflict_values)) = hit else {
                let payload = encode_stored(&def, &values, pager.header().text_encoding);
                BtreeWriter::table(pager, root).insert_row(rowid, &payload)?;
                insert_index_entries(pager, &indexes, &resolved, Some(rowid))?;
                if explicit_rowid.is_none() && !allocator.auto {
                    allocator.commit(rowid);
                }
                inserted = true;
                break;
            };

            if let Some(upsert) = matching_upsert(&insert.upserts, &targets, source) {
                match &upsert.action {
                    UpsertAction::DoNothing => {}
                    UpsertAction::DoUpdate {
                        assignments,
                        filter,
                    } => {
                        if let Some(returned_row) = upsert_update(
                            pager,
                            &table_name,
                            &def,
                            root,
                            &indexes,
                            conflict_rowid,
                            &conflict_values,
                            &resolved,
                            rowid,
                            assignments,
                            filter.as_ref(),
                            &insert.returning,
                        )? {
                            returned.push(returned_row);
                        }
                    }
                }
                break;
            }

            match action {
                ConflictAction::Ignore => break,
                ConflictAction::Replace => {
                    let fire = pager.recursive_triggers();
                    if !replace_delete_row(
                        pager,
                        &table_name,
                        root,
                        &indexes,
                        &columns,
                        conflict_rowid,
                        &conflict_values,
                        &collations,
                        alias_index,
                        fire,
                    )? {
                        let message = source.message(&table_name, &def, &indexes, alias_index);
                        return Err(Error::Constraint(message));
                    }
                    // Another constraint may now be free; re-check from the
                    // start so the delete order stays rowid then newest index.
                }
                other => {
                    let message = source.message(&table_name, &def, &indexes, alias_index);
                    return Err(Error::Conflict {
                        action: other,
                        message,
                    });
                }
            }
        }

        if inserted {
            eval::record_row_change();
            eval::record_last_insert(rowid);
            check_child_foreign_keys(pager, &table_name, &def, &resolved, None)?;
            if !insert.returning.is_empty() {
                returned.push(eval_returning(
                    pager,
                    &insert.returning,
                    &table_name,
                    &columns,
                    &resolved,
                    Some(rowid),
                    &collations,
                    &affinities,
                )?);
            }
            if after {
                let new_image =
                    RowImage::collated(columns.clone(), resolved, Some(rowid), collations.clone())
                        .with_alias_index(alias_index);
                trigger::fire(
                    pager,
                    &table_name,
                    TriggerTiming::After,
                    &event,
                    None,
                    Some(&new_image),
                )?;
                // AFTER trigger programs may have inserted rows of their own.
                allocator.refresh(pager, root)?;
            }
        }
    }
    allocator.finish(pager)?;
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&insert.returning, &columns),
        rows: returned,
    })
}

/// Output column names for a RETURNING list.
pub(in crate::exec) fn returning_columns(items: &[SelectItem], columns: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard(_) => out.extend(columns.iter().cloned()),
            SelectItem::Expr { expr, alias } => {
                out.push(alias.clone().unwrap_or_else(|| output_name(expr)));
            }
        }
    }
    out
}

/// Evaluates a RETURNING list against one changed row.
#[allow(clippy::too_many_arguments)]
pub(in crate::exec) fn eval_returning(
    pager: &mut Pager,
    items: &[SelectItem],
    table: &str,
    columns: &[String],
    values: &[Value],
    rowid: Option<i64>,
    collations: &[Collation],
    affinities: &[Affinity],
) -> Result<Vec<Value>> {
    let scope = [TableRow {
        name: table,
        columns,
        values,
        collations,
        affinities,
        rowid,
        hidden: &[],
        has_rowid: false,
        merged: Vec::new(),
    }];
    let context = RowContext::new(&scope);
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard(qualifier) => {
                if let Some(qualifier) = qualifier
                    && !qualifier.eq_ignore_ascii_case(table)
                {
                    return Err(Error::TableNotFound(qualifier.clone()));
                }
                out.extend(values.iter().cloned());
            }
            SelectItem::Expr { expr, .. } => {
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                out.push(eval::eval_with(expr, &context, &mut hooks)?);
            }
        }
    }
    Ok(out)
}

pub(in crate::exec) fn execute_insert_view(
    pager: &mut Pager,
    insert: &Insert,
) -> Result<QueryResult> {
    let event = TriggerEvent::Insert;
    if !trigger::has(pager, &insert.table, TriggerTiming::InsteadOf, &event)? {
        return Err(cannot_modify_view(&insert.table));
    }
    let (columns, collations, affinities) = view_column_meta(pager, &insert.table)?;
    let target_indices: Vec<usize> = if matches!(insert.source, InsertSource::DefaultValues) {
        Vec::new()
    } else if insert.columns.is_empty() {
        (0..columns.len()).collect()
    } else {
        insert
            .columns
            .iter()
            .map(|name| {
                columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::NoSuchColumn(name.clone()))
            })
            .collect::<Result<_>>()?
    };

    let input_rows: Vec<Vec<Value>> = match &insert.source {
        InsertSource::Values(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut values = Vec::with_capacity(row.len());
                for expr in row {
                    values.push(eval_constant_query(pager, expr)?);
                }
                out.push(values);
            }
            out
        }
        InsertSource::Select(query) => execute_query(pager, query)?.rows,
        InsertSource::DefaultValues => vec![Vec::new()],
    };

    let mut returned = Vec::new();
    for row in &input_rows {
        if row.len() != target_indices.len() {
            return Err(Error::Constraint(format!(
                "{} values for {} columns",
                row.len(),
                target_indices.len()
            )));
        }
        let mut values = vec![Value::Null; columns.len()];
        for (value, &index) in row.iter().zip(&target_indices) {
            values[index] = value.clone();
        }
        let new_image =
            RowImage::collated(columns.clone(), values.clone(), None, collations.clone());
        trigger::fire(
            pager,
            &insert.table,
            TriggerTiming::InsteadOf,
            &event,
            None,
            Some(&new_image),
        )?;
        if !insert.returning.is_empty() {
            returned.push(eval_returning(
                pager,
                &insert.returning,
                &insert.table,
                &columns,
                &values,
                None,
                &collations,
                &affinities,
            )?);
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&insert.returning, &columns),
        rows: returned,
    })
}
