#[allow(clippy::wildcard_imports)]
use super::*;
use crate::exec::eval::SubqueryHooks;
use crate::sql::ast::Assignment;

// No functions, subqueries, explicit collations, or other expression observers
// may see a leaf whose updates have not yet reached the pager.
fn leaf_batch_expression(expr: &Expr) -> bool {
    leaf_batch_expression_at(expr, 0)
}

fn leaf_batch_expression_at(expr: &Expr, depth: usize) -> bool {
    if depth >= 64 {
        return false;
    }
    let child = |expr: &Expr| leaf_batch_expression_at(expr, depth + 1);
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::Column { .. } => true,
        Expr::Unary { expr, .. } | Expr::Parenthesized(expr) | Expr::Cast { expr, .. } => {
            child(expr)
        }
        Expr::Binary { left, op, right } => {
            !matches!(op, BinaryOp::Glob | BinaryOp::Match | BinaryOp::Regexp)
                && child(left)
                && child(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => child(expr) && child(low) && child(high),
        Expr::InList { expr, list, .. } => child(expr) && list.iter().all(child),
        Expr::Row(items) => items.iter().all(child),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_none_or(child)
                && whens.iter().all(|(when, then)| child(when) && child(then))
                && else_expr.as_deref().is_none_or(child)
        }
        _ => false,
    }
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_update(pager: &mut Pager, update: &Update) -> Result<QueryResult> {
    if update.with.is_some() {
        let mut resolved = update.clone();
        resolve_update_ctes(&mut resolved)?;
        return execute_update(pager, &resolved);
    }
    ensure_writable_target(pager, update.schema.as_deref(), &update.table)?;
    let _changes = eval::DmlGuard::enter();
    if is_view(pager, &update.table)? {
        return execute_update_view(pager, update);
    }
    let (root, def, _) = load_table_for_write(pager, &update.table)?;
    if def.without_rowid {
        return execute_update_without_rowid(pager, update, root, &def);
    }
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let alias_index = def.columns.iter().position(|column| column.rowid_alias);
    let filter = update.filter.as_ref();

    let collations = column_collations(pager, &def)?;
    let affinities = column_affinities(&def);
    let indexes = load_indexes(pager, &update.table, &def)?;
    let assigned: Vec<String> = update
        .assignments
        .iter()
        .flat_map(|assignment| assignment.columns.iter().cloned())
        .collect();
    let event = TriggerEvent::Update(&assigned);
    trigger::ensure_autoinc_counters(pager, &update.table, &trigger::Event::Update(&assigned))?;
    let before = trigger::has(pager, &update.table, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &update.table, TriggerTiming::After, &event)?;
    let action = update.conflict.unwrap_or(ConflictAction::Abort);
    // Matched rows may be reused from the snapshot loaded above only when
    // nothing in this statement can rewrite or delete a later matched row:
    // no BEFORE/AFTER UPDATE triggers, no REPLACE conflict deletes (which
    // remove the conflicting row), and no foreign-key actions referencing
    // this table (a CASCADE/SET NULL on a self-referencing key rewrites
    // later rows, and through another child table could fire its triggers).
    let fk_referenced = pager.foreign_keys() && {
        let entries = schema::load(pager)?;
        let mut referenced = false;
        for entry in entries.iter().filter(|entry| entry.kind == "table") {
            if let Some(entry_def) = pager.table_def(&entry.name)?
                && entry_def
                    .foreign_keys
                    .iter()
                    .any(|fk| fk.parent_table.eq_ignore_ascii_case(&update.table))
            {
                referenced = true;
                break;
            }
        }
        referenced
    };
    let reuse_snapshot = !before && !after && action != ConflictAction::Replace && !fk_referenced;
    let mut returned = Vec::new();
    let mut rowid_hint: Option<u32> = None;
    let has_change_hooks = pager.has_change_hooks();

    // SQLite evaluates WHERE once, while building the rowid list, and never
    // re-tests it. Triggers may still delete or rewrite a later row, so when
    // the snapshot is not reused the list only holds rowids: each row is
    // re-read (existence) but not filtered.
    //
    // With `UPDATE ... FROM`, WHERE runs over the join of the target row and
    // every FROM row; a target row is updated once, with the last matching
    // FROM row in scope.
    let from_source = if update.from.is_empty() {
        None
    } else {
        Some(load_from(pager, &update.from, None, None, None)?)
    };
    let target_name = update.alias.as_deref().unwrap_or(&update.table);
    let assigns_rowid = alias_index.is_some_and(|ai| {
        update.assignments.iter().any(|assignment| {
            assignment
                .columns
                .iter()
                .any(|column| def.columns[ai].name.eq_ignore_ascii_case(column))
        })
    });
    let simple_fast = from_source.is_none()
        && !before
        && !after
        && action == ConflictAction::Abort
        && indexes.is_empty()
        && !fk_referenced
        && update.returning.is_empty()
        && !assigns_rowid;

    if simple_fast {
        let has_generated = def.columns.iter().any(|column| column.generated.is_some());
        let leaf_batch_eligible = !has_change_hooks
            && !pager.has_exec_control()
            && def.foreign_keys.is_empty()
            && def.defaults.is_empty()
            && !has_generated
            && def.columns.iter().all(|column| {
                column.collation.as_deref().is_none_or(|name| {
                    ["binary", "nocase", "rtrim"]
                        .iter()
                        .any(|builtin| name.eq_ignore_ascii_case(builtin))
                })
            })
            && def
                .checks
                .iter()
                .all(|check| leaf_batch_expression(&check.expr))
            && filter.is_none_or(leaf_batch_expression)
            && update
                .assignments
                .iter()
                .all(|assignment| leaf_batch_expression(&assignment.value));
        let mut leaf_batch = crate::storage::btree_write::UpdateLeafBatch::default();
        // Single-pass: scan the table btree directly and evaluate/apply per row.
        // We avoid the full decoded-row preload (load_rows_with_alias) used by the
        // general path. Cursor borrow prevents interleaving scan+mutation, so we
        // collect raw payloads, then decode/evaluate/apply one row at a time
        // without building an intermediate decoded-row Vec.
        // Safe because no triggers/FK/REPLACE/RETURNING/indexes can observe or
        // mutate later rows, and rowid is not assigned.
        crate::storage::table::check_root_page(pager, root)?;
        let encoding = pager.header().text_encoding;
        // Flat storage avoids one allocation per row (rowids + contiguous payload bytes).
        let mut rowids: Vec<i64> = Vec::new();
        let mut payload_buf: Vec<u8> = Vec::new();
        let mut payload_ends: Vec<usize> = Vec::new();
        // Decoding unmatched rows can evaluate defaults or generated
        // expressions, so only skip them when neither can have effects.
        let interval = if !has_change_hooks
            && def.foreign_keys.is_empty()
            && def.defaults.is_empty()
            && !has_generated
        {
            filter.and_then(|expr| super::delete::rowid_interval(expr, &def, target_name))
        } else {
            None
        };
        // Resolve assignment targets lazily on first matched row to preserve
        // "no match => no error" semantics for bad column names.
        let mut assign_targets: Option<Vec<Vec<usize>>> = None;
        if let Some((low, high, _)) = interval {
            let est = usize::try_from(high.saturating_sub(low).saturating_add(1)).unwrap_or(0);
            rowids.reserve(est);
            payload_ends.reserve(est);
            payload_buf.reserve(est.saturating_mul(def.columns.len().saturating_mul(9).max(8)));
        }
        if let Some((low, high, _)) = interval {
            let mut cursor = crate::storage::btree::TableCursor::seek(pager, root, low)?;
            while let Some(row) = cursor.next_row_ref() {
                let (rowid, payload) = row?;
                if rowid > high {
                    break;
                }
                rowids.push(rowid);
                payload_buf.extend_from_slice(&payload);
                payload_ends.push(payload_buf.len());
            }
        } else {
            let mut cursor = crate::storage::btree::TableCursor::new(pager, root)?;
            while let Some(row) = cursor.next_row_ref() {
                let (rowid, payload) = row?;
                rowids.push(rowid);
                payload_buf.extend_from_slice(&payload);
                payload_ends.push(payload_buf.len());
            }
        }

        let stored_layout_cached = stored_layout(&def);
        let mut encode_serials: Vec<u64> = Vec::with_capacity(def.columns.len());
        let mut encode_out: Vec<u8> = Vec::new();
        let mut hint_page_valid = false;
        let mut deferred_dirty = false;
        let mut page_buf: Vec<u8> = Vec::new();
        let needed_all = vec![true; def.columns.len()];
        let decode_scratch = super::ProjectedDecodeScratch::new(&def, &needed_all);
        let mut values_buf = vec![Value::Null; def.columns.len()];
        let mut payload_start: usize = 0;
        let single_simple = update.assignments.len() == 1 && update.assignments[0].columns.len() == 1;
        let single_literal = if single_simple {
            simple_literal_value(&update.assignments[0].value)
        } else {
            None
        };
        let mut single_int_delta: Option<i64> = None;
        let mut single_int_delta_ready = false;
        let no_checks = !def.strict && def.not_null.is_empty() && def.checks.is_empty();
        let fast_no_side_checks = no_checks && !has_generated && !has_change_hooks;
        let interval_scan = interval.is_some();
        for (row_index, &rowid) in rowids.iter().enumerate() {
            let payload_end = payload_ends[row_index];
            let payload = &payload_buf[payload_start..payload_end];
            payload_start = payload_end;
            if interval_scan && row_index.trailing_zeros() >= 10 {
                // Range seek already proved rowid is in range; skip redundant filter eval.
                pager.exec_check()?;
            }
            values_buf.fill(Value::Null);
            decode_scratch.decode_row_projected_into(
                &def,
                payload,
                encoding,
                Some(rowid),
                &needed_all,
                &mut values_buf,
            )?;
            if has_generated {
                compute_generated(&def, &mut values_buf, Some(rowid), true)?;
            }

            let matched = if interval_scan {
                true
            } else {
                let scope = [TableRow {
                    name: target_name,
                    columns: &columns,
                    values: &values_buf,
                    collations: &collations,
                    affinities: &affinities,
                    rowid: Some(rowid),
                    has_rowid: false,
                    hidden: &[],
                    merged: Vec::new(),
                    aux: None,
                }];
                let context = RowContext::new(&scope);
                match filter {
                    Some(filter) => {
                        let mut hooks = ExecutorHooks { pager: &mut *pager };
                        eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?)
                    }
                    None => true,
                }
            };
            if !matched {
                continue;
            }

            // Evaluate assignments before mutating row values (SQLite uses original values).
            // simple_fast guarantees no rowid-alias assignment and no generated-column targets.
            if assign_targets.is_none() {
                let mut at = Vec::with_capacity(update.assignments.len());
                for assignment in &update.assignments {
                    let mut targets = Vec::with_capacity(assignment.columns.len());
                    for column in &assignment.columns {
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
                        targets.push(index);
                    }
                    at.push(targets);
                }
                assign_targets = Some(at);
            }
            let targets = assign_targets.as_ref().expect("resolved");
            if single_simple && !single_int_delta_ready && single_literal.is_none() {
                let index = targets[0][0];
                single_int_delta =
                    simple_integer_add_delta(&update.assignments[0].value, &def.columns[index].name);
                single_int_delta_ready = true;
            } else if single_simple && !single_int_delta_ready {
                single_int_delta_ready = true;
            }

            let hook_old = if has_change_hooks {
                Some(values_buf.clone())
            } else {
                None
            };

            // For the common case (1 assignment, 1 column) avoid temporary Vec allocations.
            if single_simple {
                let assignment = &update.assignments[0];
                let index = targets[0][0];
                let value = if let Some(value) = &single_literal {
                    value.clone()
                } else if let Some(delta) = single_int_delta {
                    if let Value::Integer(v) = &values_buf[index] {
                        if let Some(sum) = v.checked_add(delta) {
                            Value::Integer(sum)
                        } else {
                            let scope = [TableRow {
                                name: target_name,
                                columns: &columns,
                                values: &values_buf,
                                collations: &collations,
                                affinities: &affinities,
                                rowid: Some(rowid),
                                has_rowid: false,
                                hidden: &[],
                                merged: Vec::new(),
                                aux: None,
                            }];
                            let context = RowContext::new(&scope);
                            let mut hooks = ExecutorHooks { pager: &mut *pager };
                            eval::eval_with(&assignment.value, &context, &mut hooks)?
                        }
                    } else {
                        let scope = [TableRow {
                            name: target_name,
                            columns: &columns,
                            values: &values_buf,
                            collations: &collations,
                            affinities: &affinities,
                            rowid: Some(rowid),
                            has_rowid: false,
                            hidden: &[],
                            merged: Vec::new(),
                            aux: None,
                        }];
                        let context = RowContext::new(&scope);
                        let mut hooks = ExecutorHooks { pager: &mut *pager };
                        eval::eval_with(&assignment.value, &context, &mut hooks)?
                    }
                } else {
                    let scope = [TableRow {
                        name: target_name,
                        columns: &columns,
                        values: &values_buf,
                        collations: &collations,
                        affinities: &affinities,
                        rowid: Some(rowid),
                        has_rowid: false,
                        hidden: &[],
                        merged: Vec::new(),
                        aux: None,
                    }];
                    let context = RowContext::new(&scope);
                    let mut hooks = ExecutorHooks { pager: &mut *pager };
                    eval::eval_with(&assignment.value, &context, &mut hooks)?
                };
                values_buf[index] = value.apply_affinity(affinities[index]);
            } else {
                let scope = [TableRow {
                    name: target_name,
                    columns: &columns,
                    values: &values_buf,
                    collations: &collations,
                    affinities: &affinities,
                    rowid: Some(rowid),
                    has_rowid: false,
                    hidden: &[],
                    merged: Vec::new(),
                    aux: None,
                }];
                let context = RowContext::new(&scope);
                // General case: evaluate all RHS first, then apply.
                let mut assigned_values: Vec<Vec<Value>> = Vec::with_capacity(update.assignments.len());
                for assignment in &update.assignments {
                    let assigned = if assignment.columns.len() == 1 {
                        if let Some(value) = simple_literal_value(&assignment.value) {
                            vec![value]
                        } else {
                            let mut hooks = ExecutorHooks { pager: &mut *pager };
                            vec![eval::eval_with(&assignment.value, &context, &mut hooks)?]
                        }
                    } else {
                        evaluate_assignment(pager, assignment, &context)?
                    };
                    if assigned.len() != assignment.columns.len() {
                        return Err(Error::Message("row value misused".to_owned()));
                    }
                    assigned_values.push(assigned);
                }
                for (tgt, assigned) in targets.iter().zip(assigned_values) {
                    for (&index, value) in tgt.iter().zip(assigned) {
                        values_buf[index] = value.apply_affinity(affinities[index]);
                    }
                }
            }

            if let Some(index) = alias_index {
                // Alias column is stored as NULL; rowid carries its value.
                values_buf[index] = Value::Null;
            }
            if has_generated {
                compute_generated(&def, &mut values_buf, Some(rowid), false)?;
            }

            if !fast_no_side_checks {
                check_strict_types(&update.table, &def, &values_buf)?;

                let check_result = if let Some(index) = alias_index {
                    let saved = std::mem::replace(&mut values_buf[index], Value::Integer(rowid));
                    let result = check_constraints(&update.table, &def, &values_buf, Some(rowid));
                    values_buf[index] = saved;
                    result
                } else {
                    check_constraints(&update.table, &def, &values_buf, Some(rowid))
                };
                if let Err(err) = check_result {
                    leaf_batch.flush(pager)?;
                    BtreeWriter::flush_deferred_append_hint_page(
                        pager,
                        &rowid_hint,
                        hint_page_valid,
                        &mut deferred_dirty,
                        &page_buf,
                    )?;
                    return Err(as_conflict(err, action));
                }

                if has_change_hooks {
                    if let Some(index) = alias_index {
                        values_buf[index] = Value::Integer(rowid);
                    }
                    pager.notify_preupdate(
                        crate::storage::pager::ChangeOp::Update,
                        &update.table,
                        rowid,
                        rowid,
                        hook_old.as_deref(),
                        Some(&values_buf),
                    );
                    if let Some(index) = alias_index {
                        values_buf[index] = Value::Null;
                    }
                }
            }

            encode_out.clear();
            encode_stored_into(
                &values_buf,
                &stored_layout_cached,
                encoding,
                &mut encode_serials,
                &mut encode_out,
            );
            {
                let mut writer = BtreeWriter::table(pager, root);
                let in_place = if leaf_batch_eligible {
                    writer.update_row_in_leaf_batch(rowid, &encode_out, &mut leaf_batch)?
                } else {
                    writer.update_row_in_place_with_hint_buf(
                        rowid,
                        &encode_out,
                        &mut rowid_hint,
                        &mut hint_page_valid,
                        &mut deferred_dirty,
                        &mut page_buf,
                    )?
                };
                if !in_place {
                    // Deferred state was flushed by update_row_in_place_with_hint_buf
                    // before returning false.
                    writer.delete_row_with_hint(rowid, &mut rowid_hint)?;
                    hint_page_valid = false;
                    deferred_dirty = false;
                    writer.insert_row(rowid, &encode_out)?;
                }
            }
            eval::record_row_change();
            if has_change_hooks {
                pager.notify_update(
                    crate::storage::pager::ChangeOp::Update,
                    &update.table,
                    rowid,
                );
            }
        }

        leaf_batch.flush(pager)?;
        BtreeWriter::flush_deferred_append_hint_page(
            pager,
            &rowid_hint,
            hint_page_valid,
            &mut deferred_dirty,
            &page_buf,
        )?;
        finish(pager)?;
        return Ok(QueryResult {
            columns: returning_columns(&update.returning, &columns),
            rows: returned,
        });
    }

    let mut rows: Vec<(i64, Vec<Value>)> = Vec::new();
    for (rowid, fields) in crate::storage::table::scan(pager, root)? {
        rows.push((rowid, decode_row(&def, &fields, Some(rowid))?));
    }

    let mut doomed: Vec<(i64, Option<usize>, Option<Vec<Value>>)> = Vec::new();
    for (rowid, values) in rows {
        let mut matched = false;
        let mut matched_from = None;
        if let Some(source) = &from_source {
            for (index, from_row) in source.rows.iter().enumerate() {
                let mut scope = vec![TableRow {
                    name: target_name,
                    columns: &columns,
                    values: &values,
                    collations: &collations,
                    affinities: &affinities,
                    rowid: Some(rowid),
                    hidden: &[],
                    has_rowid: false,
                    merged: Vec::new(),
                    aux: None,
                }];
                scope.extend(row_scope(&source.tables, from_row));
                let context = RowContext::new(&scope);
                let keep = match filter {
                    Some(filter) => {
                        let mut hooks = ExecutorHooks { pager: &mut *pager };
                        eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?)
                    }
                    None => true,
                };
                if keep {
                    matched = true;
                    matched_from = Some(index);
                }
            }
        } else {
            let scope = [TableRow {
                name: target_name,
                columns: &columns,
                values: &values,
                collations: &collations,
                affinities: &affinities,
                rowid: Some(rowid),
                has_rowid: false,
                hidden: &[],
                merged: Vec::new(),
                aux: None,
            }];
            let context = RowContext::new(&scope);
            matched = match filter {
                Some(filter) => {
                    let mut hooks = ExecutorHooks { pager: &mut *pager };
                    eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?)
                }
                None => true,
            };
        }
        if matched {
            doomed.push((rowid, matched_from, if reuse_snapshot { Some(values) } else { None }));
        }
    }

    let mut assigned_indices: Vec<usize> = Vec::with_capacity(update.assignments.len());
    let mut stored_layout_cache: Option<Vec<usize>> = None;
    let mut encode_serials: Vec<u64> = Vec::new();
    let mut encode_out: Vec<u8> = Vec::new();
    for (rowid, from_index, carried) in doomed {
        // Re-read unless the snapshot row was carried through: an earlier
        // row's trigger may have rewritten or deleted it.
        let values = if let Some(values) = carried {
            values
        } else {
            let Some(values) =
                lookup_aliased(pager, root, &columns, alias_index, rowid, &def)?
            else {
                continue;
            };
            values
        };
        let mut scope = vec![TableRow {
            name: target_name,
            columns: &columns,
            values: &values,
            collations: &collations,
            affinities: &affinities,
            rowid: Some(rowid),
            hidden: &[],
            has_rowid: false,
            merged: Vec::new(),
            aux: None,
        }];
        if let (Some(source), Some(index)) = (&from_source, from_index)
            && let Some(from_row) = source.rows.get(index)
        {
            scope.extend(row_scope(&source.tables, from_row));
        }
        let context = RowContext::new(&scope);

        let mut new_values = values.clone();
        let mut new_rowid = rowid;
        let track_assigned = before || fk_referenced;
        if track_assigned {
            assigned_indices.clear();
        }
        for assignment in &update.assignments {
            let assigned = evaluate_assignment(pager, assignment, &context)?;
            if assigned.len() != assignment.columns.len() {
                return Err(Error::Message("row value misused".to_owned()));
            }
            for (column, value) in assignment.columns.iter().zip(assigned) {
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
                if Some(index) == alias_index {
                    match value.apply_affinity(Affinity::Integer) {
                        Value::Integer(rowid) => new_rowid = rowid,
                        _ => return Err(Error::Message("datatype mismatch".to_owned())),
                    }
                } else {
                    new_values[index] = value.apply_affinity(affinities[index]);
                }
                if track_assigned {
                    assigned_indices.push(index);
                }
            }
        }
        if let Some(index) = alias_index {
            // The alias column is stored as NULL; its value is the rowid.
            new_values[index] = Value::Null;
        }
        compute_generated(&def, &mut new_values, Some(new_rowid), false)?;
        check_strict_types(&update.table, &def, &new_values)?;

        // Fast path for the common simple UPDATE case: no triggers, no indexes,
        // no FK parent references, no RETURNING, default conflict action, and
        // unchanged rowid. This avoids per-row image/clone overhead.
        if !before
            && !after
            && action == ConflictAction::Abort
            && indexes.is_empty()
            && !fk_referenced
            && update.returning.is_empty()
            && new_rowid == rowid
        {
            let check_result = if let Some(index) = alias_index {
                let saved = std::mem::replace(&mut new_values[index], Value::Integer(new_rowid));
                let result = check_constraints(&update.table, &def, &new_values, Some(new_rowid));
                new_values[index] = saved;
                result
            } else {
                check_constraints(&update.table, &def, &new_values, Some(new_rowid))
            };
            if let Err(err) = check_result {
                return Err(as_conflict(err, action));
            }

            if let Some(index) = alias_index {
                new_values[index] = Value::Integer(new_rowid);
            }
            if has_change_hooks {
                pager.notify_preupdate(
                    crate::storage::pager::ChangeOp::Update,
                    &update.table,
                    rowid,
                    new_rowid,
                    Some(&values),
                    Some(&new_values),
                );
            }
            if let Some(index) = alias_index {
                new_values[index] = Value::Null;
            }

            let layout = stored_layout_cache.get_or_insert_with(|| stored_layout(&def));
            encode_out.clear();
            encode_stored_into(
                &new_values,
                layout,
                pager.header().text_encoding,
                &mut encode_serials,
                &mut encode_out,
            );
            {
                let mut writer = BtreeWriter::table(pager, root);
                if !writer.update_row_in_place_with_hint(rowid, &encode_out, &mut rowid_hint)? {
                    writer.delete_row_with_hint(rowid, &mut rowid_hint)?;
                    writer.insert_row(new_rowid, &encode_out)?;
                }
            }
            eval::record_row_change();
            if has_change_hooks {
                pager.notify_update(
                    crate::storage::pager::ChangeOp::Update,
                    &update.table,
                    new_rowid,
                );
            }
            // Fast path requires !fk_referenced, so no child/parent FK actions apply.
            let _ = (&new_values, &assigned_indices);
            continue;
        }

        let old_image = (before || after).then(|| {
            RowImage::collated(
                columns.clone(),
                values.clone(),
                Some(rowid),
                collations.clone(),
            )
            .with_alias_index(alias_index)
        });

        let current = if before {
            let before_resolved = image_values(&new_values, alias_index, new_rowid);
            let before_new_image = RowImage::collated(
                columns.clone(),
                before_resolved,
                Some(new_rowid),
                collations.clone(),
            )
            .with_alias_index(alias_index);

            if matches!(
                trigger::fire(
                    pager,
                    &update.table,
                    TriggerTiming::Before,
                    &event,
                    old_image.as_ref(),
                    Some(&before_new_image),
                )?,
                TriggerOutcome::Ignore
            ) {
                continue;
            }

            // A BEFORE trigger may have deleted the row or changed columns this
            // statement did not assign; skip it or reload those columns. Without
            // one, nothing since the read above can have touched this row, so
            // the values already in hand are the current row.
            let Some(current) =
                lookup_aliased(pager, root, &columns, alias_index, rowid, &def)?
            else {
                continue;
            };
            for (index, value) in current.iter().enumerate() {
                if Some(index) != alias_index && !assigned_indices.contains(&index) {
                    new_values[index] = value.clone();
                }
            }
            if let Some(index) = alias_index {
                new_values[index] = Value::Null;
            }
            compute_generated(&def, &mut new_values, Some(new_rowid), false)?;
            current
        } else {
            values
        };
        let mut resolved = image_values(&new_values, alias_index, new_rowid);

        // REPLACE turns a NOT NULL violation into the column's default.
        if action == ConflictAction::Replace
            && apply_replace_defaults(&def, &mut new_values, alias_index)?
        {
            compute_generated(&def, &mut new_values, Some(new_rowid), false)?;
            check_strict_types(&update.table, &def, &new_values)?;
            resolved = image_values(&new_values, alias_index, new_rowid);
        }

        // SQLite checks constraints after BEFORE triggers, so RAISE(IGNORE)
        // can suppress a violation.
        let check_result = if let Some(index) = alias_index {
            let saved = std::mem::replace(&mut new_values[index], Value::Integer(new_rowid));
            let result = check_constraints(&update.table, &def, &new_values, Some(new_rowid));
            new_values[index] = saved;
            result
        } else {
            check_constraints(&update.table, &def, &new_values, Some(new_rowid))
        };
        if let Err(err) = check_result {
            match action {
                ConflictAction::Ignore => continue,
                ConflictAction::Replace => return Err(err),
                other => return Err(as_conflict(err, other)),
            }
        }

        // After a REPLACE delete fires DELETE triggers, SQLite rechecks the
        // uniqueness constraints with ABORT (see the INSERT path).
        let replace_recheck = pager.recursive_triggers()
            && (trigger::has(
                pager,
                &update.table,
                TriggerTiming::Before,
                &TriggerEvent::Delete,
            )? || trigger::has(
                pager,
                &update.table,
                TriggerTiming::After,
                &TriggerEvent::Delete,
            )?);
        let mut replaced = false;
        if new_rowid != rowid
            && let Some((conflict_rowid, conflict_values)) = source_conflict(
                pager,
                root,
                ConflictSource::Rowid,
                &indexes,
                &resolved,
                new_rowid,
                &def,
            )?
        {
            match action {
                ConflictAction::Ignore => continue,
                ConflictAction::Replace => {
                    let fire = pager.recursive_triggers();
                    if !replace_delete_row(
                        pager,
                        &update.table,
                        &def,
                        root,
                        &indexes,
                        &columns,
                        conflict_rowid,
                        &conflict_values,
                        &collations,
                        alias_index,
                        fire,
                    )? {
                        let message = ConflictSource::Rowid.message(
                            &update.table,
                            &def,
                            &indexes,
                            alias_index,
                        );
                        return Err(Error::Constraint(message));
                    }
                    replaced = true;
                }
                other => {
                    let message =
                        ConflictSource::Rowid.message(&update.table, &def, &indexes, alias_index);
                    return Err(Error::Conflict {
                        action: other,
                        message,
                        primary_key: true,
                    });
                }
            }
        }

        if !indexes.is_empty() {
            delete_index_entries(pager, &indexes, &current, Some(rowid), &def)?;
        }
        let mut conflicted = false;
        let mut replaced_indexes: Vec<usize> = Vec::new();
        loop {
            let mut hit = None;
            for position in (0..indexes.len()).rev() {
                if !indexes[position].unique || replaced_indexes.contains(&position) {
                    continue;
                }
                let source = ConflictSource::Index(position);
                if let Some((conflict_rowid, conflict_values)) =
                    source_conflict(pager, root, source, &indexes, &resolved, new_rowid, &def)?
                {
                    hit = Some((position, conflict_rowid, conflict_values));
                    break;
                }
            }
            let Some((position, conflict_rowid, conflict_values)) = hit else {
                break;
            };
            match action {
                ConflictAction::Ignore => {
                    insert_index_entries(pager, &indexes, &current, Some(rowid), &def)?;
                    conflicted = true;
                    break;
                }
                ConflictAction::Replace => {
                    let fire = pager.recursive_triggers();
                    if !replace_delete_row(
                        pager,
                        &update.table,
                        &def,
                        root,
                        &indexes,
                        &columns,
                        conflict_rowid,
                        &conflict_values,
                        &collations,
                        alias_index,
                        fire,
                    )? {
                        insert_index_entries(pager, &indexes, &current, Some(rowid), &def)?;
                        let message = ConflictSource::Index(position).message(
                            &update.table,
                            &def,
                            &indexes,
                            alias_index,
                        );
                        return Err(Error::Constraint(message));
                    }
                    replaced_indexes.push(position);
                }
                other => {
                    // FAIL keeps this row unchanged, so restore the index
                    // entries deleted before the conflict check.
                    insert_index_entries(pager, &indexes, &current, Some(rowid), &def)?;
                    let message = ConflictSource::Index(position).message(
                        &update.table,
                        &def,
                        &indexes,
                        alias_index,
                    );
                    return Err(Error::Conflict {
                        action: other,
                        message,
                        primary_key: false,
                    });
                }
            }
        }
        if conflicted {
            continue;
        }

        if (replaced || !replaced_indexes.is_empty()) && replace_recheck {
            if new_rowid != rowid {
                check_rowid_conflict(pager, root, new_rowid, &update.table, alias_index, &def)?;
            }
            for position in (0..indexes.len()).rev() {
                if !indexes[position].unique {
                    continue;
                }
                let source = ConflictSource::Index(position);
                if source_conflict(pager, root, source, &indexes, &resolved, new_rowid, &def)?
                    .is_some()
                {
                    let message = source.message(&update.table, &def, &indexes, alias_index);
                    return Err(Error::Constraint(message));
                }
            }
        }

        pager.notify_preupdate(
            crate::storage::pager::ChangeOp::Update,
            &update.table,
            rowid,
            new_rowid,
            Some(&current),
            Some(&resolved),
        );
        if !indexes.is_empty() {
            insert_index_entries(pager, &indexes, &resolved, Some(new_rowid), &def)?;
        }
        let layout = stored_layout_cache.get_or_insert_with(|| stored_layout(&def));
        encode_out.clear();
        encode_stored_into(
            &new_values,
            layout,
            pager.header().text_encoding,
            &mut encode_serials,
            &mut encode_out,
        );
        if new_rowid == rowid {
            let mut writer = BtreeWriter::table(pager, root);
            if !writer.update_row_in_place_with_hint(rowid, &encode_out, &mut rowid_hint)? {
                writer.delete_row_with_hint(rowid, &mut rowid_hint)?;
                writer.insert_row(new_rowid, &encode_out)?;
            }
        } else {
            let mut writer = BtreeWriter::table(pager, root);
            writer.delete_row_with_hint(rowid, &mut rowid_hint)?;
            writer.insert_row(new_rowid, &encode_out)?;
        }
        eval::record_row_change();
        pager.notify_update(
            crate::storage::pager::ChangeOp::Update,
            &update.table,
            new_rowid,
        );
        if fk_referenced {
            check_child_foreign_keys(
                pager,
                &update.table,
                &def,
                &resolved,
                Some(&assigned_indices),
            )?;
        }
        if fk_referenced {
            parent_foreign_key_actions(pager, &update.table, &def, &current, Some(&resolved))?;
        }

        if !update.returning.is_empty() {
            returned.push(eval_returning(
                pager,
                &update.returning,
                &update.table,
                &columns,
                &resolved,
                Some(new_rowid),
                &collations,
                &affinities,
            )?);
        }
        if after {
            let new_image = RowImage::collated(
                columns.clone(),
                resolved,
                Some(new_rowid),
                collations.clone(),
            )
            .with_alias_index(alias_index);
            trigger::fire(
                pager,
                &update.table,
                TriggerTiming::After,
                &event,
                old_image.as_ref(),
                Some(&new_image),
            )?;
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&update.returning, &columns),
        rows: returned,
    })
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_update_without_rowid(
    pager: &mut Pager,
    update: &Update,
    root: u32,
    def: &TableDef,
) -> Result<QueryResult> {
    let _changes = eval::DmlGuard::enter();
    let (columns, rows) = load_without_rowid_rows(pager, root, def)?;
    let filter = update.filter.as_ref();
    let collations = column_collations(pager, def)?;
    let affinities = column_affinities(def);
    let indexes = load_indexes(pager, &update.table, def)?;
    let assigned: Vec<String> = update
        .assignments
        .iter()
        .flat_map(|assignment| assignment.columns.iter().cloned())
        .collect();
    let event = TriggerEvent::Update(&assigned);
    trigger::ensure_autoinc_counters(pager, &update.table, &trigger::Event::Update(&assigned))?;
    let before = trigger::has(pager, &update.table, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &update.table, TriggerTiming::After, &event)?;
    let action = update.conflict.unwrap_or(ConflictAction::Abort);
    let mut returned = Vec::new();

    let key_info = without_rowid_key_info(def, pager.header().text_encoding)?;

    // WHERE is evaluated once against the snapshot; the primary keys it
    // selects are then processed against the live tree one at a time.
    let from_source = if update.from.is_empty() {
        None
    } else {
        Some(load_from(pager, &update.from, None, None, None)?)
    };
    let target_name = update.alias.as_deref().unwrap_or(&update.table);
    let mut doomed: Vec<(Vec<Value>, Option<usize>)> = Vec::new();
    for values in rows {
        let mut matched = false;
        let mut matched_from = None;
        if let Some(source) = &from_source {
            for (index, from_row) in source.rows.iter().enumerate() {
                let mut scope = vec![TableRow {
                    name: target_name,
                    columns: &columns,
                    values: &values,
                    collations: &collations,
                    affinities: &affinities,
                    rowid: None,
                    hidden: &[],
                    has_rowid: false,
                    merged: Vec::new(),
                    aux: None,
                }];
                scope.extend(row_scope(&source.tables, from_row));
                let context = RowContext::new(&scope);
                let keep = match filter {
                    Some(filter) => {
                        let mut hooks = ExecutorHooks { pager: &mut *pager };
                        eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?)
                    }
                    None => true,
                };
                if keep {
                    matched = true;
                    matched_from = Some(index);
                }
            }
        } else {
            let scope = [TableRow {
                name: target_name,
                columns: &columns,
                values: &values,
                collations: &collations,
                affinities: &affinities,
                rowid: None,
                hidden: &[],
                has_rowid: false,
                merged: Vec::new(),
                aux: None,
            }];
            let context = RowContext::new(&scope);
            matched = match filter {
                Some(filter) => {
                    let mut hooks = ExecutorHooks { pager: &mut *pager };
                    eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?)
                }
                None => true,
            };
        }
        if matched {
            doomed.push((values, matched_from));
        }
    }

    let mut assigned_indices: Vec<usize> = Vec::new();
    for (snapshot, from_index) in doomed {
        // A trigger on an earlier row may have deleted this one or changed
        // its key; re-read it from the live tree.
        let Some(current) = without_rowid_lookup(pager, root, def, &snapshot)? else {
            continue;
        };
        let mut new_values = current.clone();
        let track_assigned = before || pager.foreign_keys();
        if track_assigned {
            assigned_indices.clear();
        }
        {
            let mut scope = vec![TableRow {
                name: target_name,
                columns: &columns,
                values: &current,
                collations: &collations,
                affinities: &affinities,
                rowid: None,
                hidden: &[],
                has_rowid: false,
                merged: Vec::new(),
                aux: None,
            }];
            if let (Some(source), Some(index)) = (&from_source, from_index)
                && let Some(from_row) = source.rows.get(index)
            {
                scope.extend(row_scope(&source.tables, from_row));
            }
            let context = RowContext::new(&scope);
            for assignment in &update.assignments {
                let [column] = assignment.columns.as_slice() else {
                    return Err(Error::Unsupported("multi-column UPDATE assignment"));
                };
                let expr = &assignment.value;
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
                new_values[index] =
                    eval::eval_with(expr, &context, &mut hooks)?.apply_affinity(affinities[index]);
                if track_assigned {
                    assigned_indices.push(index);
                }
            }
        }
        compute_generated(def, &mut new_values, None, false)?;
        check_strict_types(&update.table, def, &new_values)?;
        let old_image = (before || after).then(|| {
            RowImage::collated(columns.clone(), current.clone(), None, collations.clone())
        });
        let new_image = before.then(|| {
            RowImage::collated(
                columns.clone(),
                new_values.clone(),
                None,
                collations.clone(),
            )
        });
        if before
            && matches!(
                trigger::fire(
                    pager,
                    &update.table,
                    TriggerTiming::Before,
                    &event,
                    old_image.as_ref(),
                    new_image.as_ref(),
                )?,
                TriggerOutcome::Ignore
            )
        {
            continue;
        }
        // A BEFORE trigger may have rewritten the row: refresh the columns
        // this statement did not assign.
        let Some(after_before) = without_rowid_lookup(pager, root, def, &current)? else {
            continue;
        };
        for (index, value) in after_before.iter().enumerate() {
            if !assigned_indices.contains(&index) {
                new_values[index] = value.clone();
            }
        }
        compute_generated(def, &mut new_values, None, false)?;

        // NOT NULL, CHECK and the primary key's implicit NOT NULL follow the
        // statement's conflict action.
        let checked = check_constraints(&update.table, def, &new_values, None)
            .and_then(|()| check_without_rowid_pk_not_null(def, &new_values, &update.table));
        if let Err(err) = checked {
            match action {
                ConflictAction::Ignore => continue,
                ConflictAction::Replace => return Err(err),
                other => return Err(as_conflict(err, other)),
            }
        }

        let mut skipped = false;
        loop {
            let mut hit = None;
            for source in without_rowid_conflict_sources(&indexes) {
                if let Some(conflict) = without_rowid_source_conflict(
                    pager,
                    root,
                    def,
                    &indexes,
                    source,
                    &new_values,
                    Some(&after_before),
                    &key_info,
                )? {
                    hit = Some((source, conflict));
                    break;
                }
            }
            let Some((source, conflict_values)) = hit else {
                break;
            };
            match action {
                ConflictAction::Ignore => {
                    skipped = true;
                    break;
                }
                ConflictAction::Replace => {
                    let fire = pager.recursive_triggers();
                    if !replace_delete_without_rowid_row(
                        pager,
                        &update.table,
                        root,
                        def,
                        &indexes,
                        &columns,
                        &conflict_values,
                        fire,
                    )? {
                        return Err(without_rowid_source_error(
                            source,
                            &update.table,
                            def,
                            &indexes,
                        ));
                    }
                }
                other => {
                    let message =
                        match without_rowid_source_error(source, &update.table, def, &indexes) {
                            Error::Constraint(message) | Error::PrimaryKey(message) => message,
                            other => return Err(other),
                        };
                    return Err(Error::Conflict {
                        action: other,
                        message,
                        primary_key: matches!(source, ConflictSource::Rowid),
                    });
                }
            }
        }
        if skipped {
            continue;
        }

        pager.notify_preupdate(
            crate::storage::pager::ChangeOp::Update,
            &update.table,
            0,
            0,
            Some(&after_before),
            Some(&new_values),
        );
        // A no-op UPDATE keeps the stored row and its index entries.
        let unchanged = without_rowid_same_pk(def, &key_info, &after_before, &new_values)
            && without_rowid_payload(def, &after_before, pager.header().text_encoding)
                == without_rowid_payload(def, &new_values, pager.header().text_encoding);
        if !unchanged {
            delete_without_rowid_row(pager, root, def, &indexes, &after_before)?;
            insert_without_rowid_row(pager, root, def, &indexes, &new_values)?;
        }
        eval::record_row_change();
        check_child_foreign_keys(
            pager,
            &update.table,
            def,
            &new_values,
            Some(&assigned_indices),
        )?;
        parent_foreign_key_actions(pager, &update.table, def, &after_before, Some(&new_values))?;

        if !update.returning.is_empty() {
            returned.push(eval_returning(
                pager,
                &update.returning,
                &update.table,
                &columns,
                &new_values,
                None,
                &collations,
                &affinities,
            )?);
        }
        if after {
            let new_image =
                RowImage::collated(columns.clone(), new_values, None, collations.clone());
            trigger::fire(
                pager,
                &update.table,
                TriggerTiming::After,
                &event,
                old_image.as_ref(),
                Some(&new_image),
            )?;
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&update.returning, &columns),
        rows: returned,
    })
}

pub(in crate::exec) fn execute_update_view(
    pager: &mut Pager,
    update: &Update,
) -> Result<QueryResult> {
    let assigned: Vec<String> = update
        .assignments
        .iter()
        .flat_map(|assignment| assignment.columns.iter().cloned())
        .collect();
    let event = TriggerEvent::Update(&assigned);
    trigger::ensure_autoinc_counters(pager, &update.table, &trigger::Event::Update(&assigned))?;
    if !trigger::has(pager, &update.table, TriggerTiming::InsteadOf, &event)? {
        return Err(cannot_modify_view(&update.table));
    }
    let (columns, collations, affinities, _types) = view_column_meta(pager, &update.table)?;
    for column in update
        .assignments
        .iter()
        .flat_map(|assignment| &assignment.columns)
    {
        if !columns
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(column))
        {
            return Err(Error::NoSuchColumn(column.clone()));
        }
    }
    let rows = execute_select(
        pager,
        &view_select(&update.table, update.filter.as_ref(), false),
    )?
    .rows;
    let mut returned = Vec::new();
    for row in rows {
        let old_image = RowImage::collated(columns.clone(), row.clone(), None, collations.clone());
        let mut new_values = row.clone();
        {
            let scope = [TableRow {
                name: update.alias.as_deref().unwrap_or(&update.table),
                columns: &columns,
                values: &row,
                collations: &collations,
                affinities: &affinities,
                rowid: None,
                hidden: &[],
                has_rowid: false,
                merged: Vec::new(),
                aux: None,
            }];
            let context = RowContext::new(&scope);
            for assignment in &update.assignments {
                let [column] = assignment.columns.as_slice() else {
                    return Err(Error::Unsupported("multi-column UPDATE assignment"));
                };
                let expr = &assignment.value;
                let index = columns
                    .iter()
                    .position(|candidate| candidate.eq_ignore_ascii_case(column))
                    .ok_or_else(|| Error::NoSuchColumn(column.clone()))?;
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                new_values[index] = eval::eval_with(expr, &context, &mut hooks)?;
            }
        }
        let new_image = RowImage::collated(
            columns.clone(),
            new_values.clone(),
            None,
            collations.clone(),
        );
        trigger::fire(
            pager,
            &update.table,
            TriggerTiming::InsteadOf,
            &event,
            Some(&old_image),
            Some(&new_image),
        )?;
        if !update.returning.is_empty() {
            returned.push(eval_returning(
                pager,
                &update.returning,
                &update.table,
                &columns,
                &new_values,
                None,
                &collations,
                &affinities,
            )?);
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&update.returning, &columns),
        rows: returned,
    })
}

fn simple_literal_value(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Literal(crate::sql::ast::Literal::Null) => Some(Value::Null),
        Expr::Literal(crate::sql::ast::Literal::Integer(v)) => Some(Value::Integer(*v)),
        Expr::Literal(crate::sql::ast::Literal::Real(v)) => Some(Value::Real(*v)),
        Expr::Literal(crate::sql::ast::Literal::Text(v)) => Some(Value::Text(v.clone())),
        Expr::Literal(crate::sql::ast::Literal::Blob(v)) => Some(Value::Blob(v.clone())),
        _ => None,
    }
}

// Fast path for `SET col = col + <int>` / `SET col = <int> + col` on integer values.
fn simple_integer_add_delta(expr: &Expr, col_name: &str) -> Option<i64> {
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    if !matches!(op, BinaryOp::Add) {
        return None;
    }
    match (left.as_ref(), right.as_ref()) {
        (Expr::Column { name, .. }, Expr::Literal(crate::sql::ast::Literal::Integer(n)))
        | (Expr::Literal(crate::sql::ast::Literal::Integer(n)), Expr::Column { name, .. })
            if name.eq_ignore_ascii_case(col_name) =>
        {
            Some(*n)
        }
        _ => None,
    }
}

/// Evaluates one `SET` assignment, returning one value per assigned column.
fn evaluate_assignment(
    pager: &mut Pager,
    assignment: &Assignment,
    context: &RowContext<'_>,
) -> Result<Vec<Value>> {
    if assignment.columns.len() == 1 {
        let mut hooks = ExecutorHooks { pager };
        return Ok(vec![eval::eval_with(
            &assignment.value,
            context,
            &mut hooks,
        )?]);
    }
    match &assignment.value {
        Expr::Row(items) => {
            if items.len() != assignment.columns.len() {
                return Err(Error::Message("row value misused".to_owned()));
            }
            let mut hooks = ExecutorHooks { pager };
            items
                .iter()
                .map(|item| eval::eval_with(item, context, &mut hooks))
                .collect()
        }
        Expr::Subquery(query) => {
            let mut hooks = ExecutorHooks { pager };
            let (columns, rows) = SubqueryHooks::run(&mut hooks, query.as_ref(), context, false)?;
            if columns.len() != assignment.columns.len() {
                return Err(Error::Message(format!(
                    "sub-select returns {} columns - expected {}",
                    columns.len(),
                    assignment.columns.len()
                )));
            }
            let row = rows.into_iter().next().unwrap_or_default();
            Ok((0..assignment.columns.len())
                .map(|index| row.get(index).cloned().unwrap_or(Value::Null))
                .collect())
        }
        _ => Err(Error::Message("row value misused".to_owned())),
    }
}
