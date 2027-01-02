#[allow(clippy::wildcard_imports)]
use super::*;

fn reject_schema_table_delete(schema: Option<&str>, table: &str) -> Result<()> {
    let is_temp_name = table.eq_ignore_ascii_case("sqlite_temp_master")
        || table.eq_ignore_ascii_case("sqlite_temp_schema");
    let is_main_name =
        table.eq_ignore_ascii_case("sqlite_master") || table.eq_ignore_ascii_case("sqlite_schema");
    if is_temp_name {
        return Err(Error::Message(
            "table sqlite_temp_master may not be modified".to_owned(),
        ));
    }
    if is_main_name {
        if schema.is_some_and(|s| s.eq_ignore_ascii_case("temp")) {
            return Err(Error::Message(
                "table sqlite_temp_master may not be modified".to_owned(),
            ));
        }
        return Err(Error::Message(
            "table sqlite_master may not be modified".to_owned(),
        ));
    }
    Ok(())
}

fn load_rowids(pager: &mut Pager, root: u32) -> Result<Vec<i64>> {
    crate::storage::table::check_root_page(pager, root)?;
    let mut rowids = Vec::new();
    let mut cursor = crate::storage::btree::TableCursor::new(pager, root)?;
    while let Some(row) = cursor.next_row_ref() {
        let (rowid, _) = row?;
        rowids.push(rowid);
    }
    Ok(rowids)
}

fn table_columns(def: &TableDef) -> Vec<String> {
    def.columns.iter().map(|column| column.name.clone()).collect()
}

// Restrict batching to integer rowid comparisons: no functions, subqueries,
// user collations, or other potentially observable expression evaluation.
fn batch_rowid_predicate(expr: &Expr, def: &TableDef) -> bool {
    fn operand(expr: &Expr, def: &TableDef) -> bool {
        match expr {
            Expr::Literal(Literal::Integer(_)) => true,
            Expr::Column { name, .. } => def
                .columns
                .iter()
                .any(|column| column.rowid_alias && column.name.eq_ignore_ascii_case(name)),
            Expr::Parenthesized(inner) => operand(inner, def),
            Expr::Unary {
                op: crate::sql::ast::UnaryOp::Minus | crate::sql::ast::UnaryOp::Plus,
                expr: inner,
            } => matches!(inner.as_ref(), Expr::Literal(Literal::Integer(_))),
            _ => false,
        }
    }

    match expr {
        Expr::Parenthesized(inner)
        | Expr::Unary {
            op: crate::sql::ast::UnaryOp::Not,
            expr: inner,
        } => batch_rowid_predicate(inner, def),
        Expr::Binary { left, op, right } => match op {
            BinaryOp::And | BinaryOp::Or => {
                batch_rowid_predicate(left, def) && batch_rowid_predicate(right, def)
            }
            BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Lt
            | BinaryOp::LtEq
            | BinaryOp::Gt
            | BinaryOp::GtEq
            | BinaryOp::Is
            | BinaryOp::IsNot => operand(left, def) && operand(right, def),
            _ => false,
        },
        Expr::Between {
            expr, low, high, ..
        } => operand(expr, def) && operand(low, def) && operand(high, def),
        Expr::InList { expr, list, .. } => {
            operand(expr, def) && list.iter().all(|item| operand(item, def))
        }
        _ => false,
    }
}

// A literal interval on the INTEGER PRIMARY KEY can be sought directly.
// Other predicates retain the full scan, including those with observable
// expression evaluation or unresolved qualifiers.
pub(super) fn rowid_interval(expr: &Expr, def: &TableDef, target: &str) -> Option<(i64, i64, usize)> {
    fn integer(expr: &Expr) -> Option<i64> {
        match expr {
            Expr::Literal(Literal::Integer(value)) => Some(*value),
            Expr::Parenthesized(inner)
            | Expr::Unary {
                op: crate::sql::ast::UnaryOp::Plus,
                expr: inner,
            } => integer(inner),
            Expr::Unary {
                op: crate::sql::ast::UnaryOp::Minus,
                expr: inner,
            } => integer(inner)?.checked_neg(),
            _ => None,
        }
    }

    match expr {
        Expr::Parenthesized(inner) => rowid_interval(inner, def, target),
        Expr::Between {
            expr,
            low,
            high,
            not: false,
        } => {
            let Expr::Column { table, name } = expr.as_ref() else {
                return None;
            };
            if table
                .as_deref()
                .is_some_and(|table| !table.eq_ignore_ascii_case(target))
            {
                return None;
            }
            let index = def
                .columns
                .iter()
                .position(|column| column.rowid_alias && column.name.eq_ignore_ascii_case(name))?;
            Some((integer(low)?, integer(high)?, index))
        }
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
#[allow(clippy::redundant_else)]
pub(in crate::exec) fn execute_delete(pager: &mut Pager, delete: &Delete) -> Result<QueryResult> {
    if delete.with.is_some() {
        let mut resolved = delete.clone();
        resolve_delete_ctes(&mut resolved)?;
        return execute_delete(pager, &resolved);
    }
    reject_schema_table_delete(delete.schema.as_deref(), &delete.table)?;
    ensure_writable_target(pager, delete.schema.as_deref(), &delete.table)?;
    let _changes = eval::DmlGuard::enter();
    if is_view(pager, &delete.table)? {
        return execute_delete_view(pager, delete);
    }
    let (root, def, _) = load_table_for_write(pager, &delete.table)?;
    if def.without_rowid {
        return execute_delete_without_rowid(pager, delete, root, &def);
    }
    let filter = delete.filter.as_ref();

    let indexes = load_indexes(pager, &delete.table, &def)?;
    let collations = column_collations(pager, &def)?;
    let affinities = if filter.is_some() || !delete.returning.is_empty() {
        column_affinities(&def)
    } else {
        Vec::new()
    };
    let event = TriggerEvent::Delete;
    trigger::ensure_autoinc_counters(pager, &delete.table, &trigger::Event::Delete)?;
    let before = trigger::has(pager, &delete.table, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &delete.table, TriggerTiming::After, &event)?;
    let fk_referenced = pager.foreign_keys() && {
        let entries = schema::load(pager)?;
        let mut referenced = false;
        for entry in entries.iter().filter(|entry| entry.kind == "table") {
            if let Some(entry_def) = pager.table_def(&entry.name)?
                && entry_def
                    .foreign_keys
                    .iter()
                    .any(|fk| fk.parent_table.eq_ignore_ascii_case(&delete.table))
            {
                referenced = true;
                break;
            }
        }
        referenced
    };
    // When no triggers can mutate the table during this statement and no
    // FK parent actions can cascade into it, the snapshot rows are stable.
    let reuse_snapshot = !before && !after && !fk_referenced;
    // SQLite evaluates WHERE once, while building the rowid list, and never
    // re-tests it. Triggers may still delete or rewrite a later row, so the
    // list only holds rowids unless the snapshot can be reused safely.
    let name = delete.alias.as_deref().unwrap_or(&delete.table);
    let mut returned = Vec::new();
    let mut rowid_hint: Option<u32> = None;
    let columns = table_columns(&def);
    if reuse_snapshot {
        // Hot path: no BEFORE/AFTER triggers, no FK parent refs. The snapshot
        // is stable, so evaluate WHERE (if any) and delete in one pass without
        // building a separate doomed list.
        let has_returning = !delete.returning.is_empty();
        let has_change_hooks = pager.has_change_hooks();
        if filter.is_some_and(|expr| batch_rowid_predicate(expr, &def))
            && !has_returning
            && !has_change_hooks
            && indexes.is_empty()
            && def.foreign_keys.is_empty()
            && def.columns.iter().all(|column| column.generated.is_none())
        {
            let filter_expr = filter.expect("checked above");
            crate::storage::table::check_root_page(pager, root)?;
            if let Some((low, high, _alias_index)) = rowid_interval(filter_expr, &def, name) {
                // Fast path for a literal rowid range: scan rowids only in fixed
                // batches (no row-value materialization, no Vec growth), then
                // delete sequentially with a hint to avoid root-to-leaf descents.
                let mut rowid_hint: Option<u32> = None;
                let mut hint_page_valid = false;
                let mut deferred_dirty = false;
                let mut page_buf: Vec<u8> = Vec::new();
                let mut seek_key = low;
                loop {
                    let mut batch: [i64; 1024] = [0; 1024];
                    let mut count = 0usize;
                    let mut reached_high = false;
                    {
                        let mut cursor =
                            crate::storage::btree::TableCursor::seek(pager, root, seek_key)?;
                        while count < batch.len() {
                            let Some(row) = cursor.next_row_ref() else {
                                reached_high = true;
                                break;
                            };
                            let (rowid, _) = row?;
                            if rowid > high {
                                reached_high = true;
                                break;
                            }
                            batch[count] = rowid;
                            count += 1;
                        }
                    }
                    if count == 0 {
                        break;
                    }
                    {
                        let mut writer = BtreeWriter::table(pager, root);
                        for &rowid in &batch[..count] {
                            writer.delete_row_with_hint_buf(
                                rowid,
                                &mut rowid_hint,
                                &mut hint_page_valid,
                                &mut deferred_dirty,
                                &mut page_buf,
                            )?;
                            eval::record_row_change();
                        }
                    }
                    if reached_high || count < batch.len() {
                        break;
                    }
                    let last = batch[count - 1];
                    if last == i64::MAX || last >= high {
                        break;
                    }
                    seek_key = last + 1;
                }
                BtreeWriter::flush_deferred_append_hint_page(
                    pager,
                    &rowid_hint,
                    hint_page_valid,
                    &mut deferred_dirty,
                    &page_buf,
                )?;
            } else {
                // Non-interval rowid predicate: scan rowids only, evaluate the
                // predicate without materializing row payloads, and delete
                // matches in fixed batches with a sequential hint.
                let alias_index = def.columns.iter().position(|column| column.rowid_alias);
                let mut row_values = vec![Value::Null; columns.len()];
                let mut rowid_hint: Option<u32> = None;
                let mut hint_page_valid = false;
                let mut deferred_dirty = false;
                let mut page_buf: Vec<u8> = Vec::new();
                let mut seek_key: Option<i64> = None;
                loop {
                    let mut scan: [i64; 1024] = [0; 1024];
                    let mut scan_count = 0usize;
                    {
                        let mut cursor = match seek_key {
                            Some(key) => {
                                crate::storage::btree::TableCursor::seek(pager, root, key)?
                            }
                            None => crate::storage::btree::TableCursor::new(pager, root)?,
                        };
                        while scan_count < scan.len() {
                            let Some(row) = cursor.next_row_ref() else {
                                break;
                            };
                            let (rowid, _) = row?;
                            scan[scan_count] = rowid;
                            scan_count += 1;
                        }
                    }
                    if scan_count == 0 {
                        break;
                    }
                    let last_scanned = scan[scan_count - 1];
                    let mut match_count = 0usize;
                    for i in 0..scan_count {
                        let rowid = scan[i];
                        if let Some(ai) = alias_index {
                            row_values[ai] = Value::Integer(rowid);
                        }
                        let scope = [TableRow {
                            name,
                            columns: &columns,
                            values: &row_values,
                            collations: &collations,
                            affinities: &affinities,
                            rowid: Some(rowid),
                            hidden: &[],
                            has_rowid: false,
                            merged: Vec::new(),
                            aux: None,
                        }];
                        let context = RowContext::new(&scope);
                        let mut hooks = ExecutorHooks { pager: &mut *pager };
                        if eval::is_truthy(&eval::eval_with(filter_expr, &context, &mut hooks)?) {
                            scan[match_count] = rowid;
                            match_count += 1;
                        }
                    }
                    if match_count > 0 {
                        let mut writer = BtreeWriter::table(pager, root);
                        for &rowid in &scan[..match_count] {
                            writer.delete_row_with_hint_buf(
                                rowid,
                                &mut rowid_hint,
                                &mut hint_page_valid,
                                &mut deferred_dirty,
                                &mut page_buf,
                            )?;
                            eval::record_row_change();
                        }
                    }
                    if scan_count < scan.len() {
                        break;
                    }
                    if last_scanned == i64::MAX {
                        break;
                    }
                    seek_key = Some(last_scanned + 1);
                }
                BtreeWriter::flush_deferred_append_hint_page(
                    pager,
                    &rowid_hint,
                    hint_page_valid,
                    &mut deferred_dirty,
                    &page_buf,
                )?;
            }
            finish(pager)?;
            return Ok(QueryResult {
                columns: returning_columns(&delete.returning, &columns),
                rows: returned,
            });
        } else if filter.is_none() && !has_returning && !has_change_hooks && indexes.is_empty() {
            // Simplest bulk delete: no WHERE, no RETURNING, no hooks, no indexes.
            // Scan rowids in fixed-size batches and delete with a sequential hint
            // to avoid per-row root-to-leaf descents and large heap allocations.
            crate::storage::table::check_root_page(pager, root)?;
            let mut rowid_hint: Option<u32> = None;
            let mut hint_page_valid = false;
            let mut deferred_dirty = false;
            let mut page_buf: Vec<u8> = Vec::new();
            let mut seek_key: Option<i64> = None;
            loop {
                let mut batch: [i64; 1024] = [0; 1024];
                let mut count = 0usize;
                {
                    let mut cursor = match seek_key {
                        Some(key) => crate::storage::btree::TableCursor::seek(pager, root, key)?,
                        None => crate::storage::btree::TableCursor::new(pager, root)?,
                    };
                    while count < batch.len() {
                        let Some(row) = cursor.next_row_ref() else {
                            break;
                        };
                        let (rowid, _) = row?;
                        batch[count] = rowid;
                        count += 1;
                    }
                }
                if count == 0 {
                    break;
                }
                {
                    let mut writer = BtreeWriter::table(pager, root);
                    for &rowid in &batch[..count] {
                        writer.delete_row_with_hint_buf(
                            rowid,
                            &mut rowid_hint,
                            &mut hint_page_valid,
                            &mut deferred_dirty,
                            &mut page_buf,
                        )?;
                        eval::record_row_change();
                    }
                }
                if count < batch.len() {
                    break;
                }
                let last = batch[count - 1];
                if last == i64::MAX {
                    break;
                }
                seek_key = Some(last + 1);
            }
            BtreeWriter::flush_deferred_append_hint_page(
                pager,
                &rowid_hint,
                hint_page_valid,
                &mut deferred_dirty,
                &page_buf,
            )?;
            finish(pager)?;
            return Ok(QueryResult {
                columns: returning_columns(&delete.returning, &columns),
                rows: returned,
            });
        } else {
            let (_, rows) = load_rows_with_alias(pager, root, &def)?;
            let mut hint_page_valid = false;
            let mut deferred_dirty = false;
            let mut page_buf: Vec<u8> = Vec::new();
            let mut delete_one = |pager: &mut Pager,
                                   rowid: i64,
                                   values: &[Value],
                                   rowid_hint: &mut Option<u32>,
                                   hint_page_valid: &mut bool,
                                   deferred_dirty: &mut bool,
                                   page_buf: &mut Vec<u8>|
             -> Result<()> {
                if has_change_hooks {
                    pager.notify_preupdate(
                        crate::storage::pager::ChangeOp::Delete,
                        &delete.table,
                        rowid,
                        0,
                        Some(values),
                        None,
                    );
                }
                if !indexes.is_empty() {
                    // Ensure deferred hinted page is visible before index/tree operations.
                    BtreeWriter::flush_deferred_append_hint_page(
                        pager,
                        rowid_hint,
                        *hint_page_valid,
                        deferred_dirty,
                        page_buf,
                    )?;
                    *hint_page_valid = false;
                    delete_index_entries(pager, &indexes, values, Some(rowid), &def)?;
                }
                let mut writer = BtreeWriter::table(pager, root);
                writer.delete_row_with_hint_buf(
                    rowid,
                    rowid_hint,
                    hint_page_valid,
                    deferred_dirty,
                    page_buf,
                )?;
                eval::record_row_change();
                if has_change_hooks {
                    pager.notify_update(
                        crate::storage::pager::ChangeOp::Delete,
                        &delete.table,
                        rowid,
                    );
                }
                if has_returning {
                    returned.push(eval_returning(
                        pager,
                        &delete.returning,
                        &delete.table,
                        &columns,
                        values,
                        Some(rowid),
                        &collations,
                        &affinities,
                    )?);
                }
                Ok(())
            };
            if let Some(filter) = filter {
                for (rowid, values) in rows {
                    let scope = [TableRow {
                        name,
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
                    let context = RowContext::new(&scope);
                    let mut hooks = ExecutorHooks { pager: &mut *pager };
                    if eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?) {
                        delete_one(
                            pager,
                            rowid,
                            &values,
                            &mut rowid_hint,
                            &mut hint_page_valid,
                            &mut deferred_dirty,
                            &mut page_buf,
                        )?;
                    }
                }
            } else {
                for (rowid, values) in rows {
                    delete_one(
                        pager,
                        rowid,
                        &values,
                        &mut rowid_hint,
                        &mut hint_page_valid,
                        &mut deferred_dirty,
                        &mut page_buf,
                    )?;
                }
            }
            BtreeWriter::flush_deferred_append_hint_page(
                pager,
                &rowid_hint,
                hint_page_valid,
                &mut deferred_dirty,
                &page_buf,
            )?;
        }
    } else {
        let alias_index = def.columns.iter().position(|column| column.rowid_alias);
        let doomed: Vec<i64> = if let Some(filter) = filter {
            let (_, rows) = load_rows_with_alias(pager, root, &def)?;
            let mut doomed = Vec::new();
            for (rowid, values) in rows {
                let scope = [TableRow {
                    name,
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
                let context = RowContext::new(&scope);
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                if eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?) {
                    doomed.push(rowid);
                }
            }
            doomed
        } else {
            load_rowids(pager, root)?
        };
        for rowid in doomed {
            // Re-read from the live table: an earlier row's trigger or FK
            // action may have deleted or changed it.
            let Some(values) = lookup_aliased(pager, root, &columns, alias_index, rowid, &def)?
            else {
                continue;
            };
            // OLD is loaded before the BEFORE triggers and never reloaded: the
            // AFTER image and RETURNING use these values.
            let keep_values = !before || !delete.returning.is_empty();
            let (old_image, values) = if before || after {
                if keep_values {
                    (
                        Some(
                            RowImage::collated(
                                columns.clone(),
                                values.clone(),
                                Some(rowid),
                                collations.clone(),
                            )
                            .with_alias_index(alias_index),
                        ),
                        Some(values),
                    )
                } else {
                    (
                        Some(
                            RowImage::collated(
                                columns.clone(),
                                values,
                                Some(rowid),
                                collations.clone(),
                            )
                            .with_alias_index(alias_index),
                        ),
                        None,
                    )
                }
            } else {
                (None, Some(values))
            };
            if before
                && matches!(
                    trigger::fire(
                        pager,
                        &delete.table,
                        TriggerTiming::Before,
                        &event,
                        old_image.as_ref(),
                        None,
                    )?,
                    TriggerOutcome::Ignore
                )
            {
                continue;
            }
            // A BEFORE trigger may have deleted the row or changed columns that
            // indexes cover; delete what is actually there now.
            let current_owned;
            let current: &[Value] = if before {
                let Some(current) =
                    lookup_aliased(pager, root, &columns, alias_index, rowid, &def)?
                else {
                    continue;
                };
                current_owned = current;
                &current_owned
            } else {
                values.as_ref().expect("values retained")
            };
            pager.notify_preupdate(
                crate::storage::pager::ChangeOp::Delete,
                &delete.table,
                rowid,
                0,
                Some(current),
                None,
            );
            if !indexes.is_empty() {
                delete_index_entries(pager, &indexes, current, Some(rowid), &def)?;
            }
            BtreeWriter::table(pager, root).delete_row_with_hint(rowid, &mut rowid_hint)?;
            eval::record_row_change();
            pager.notify_update(
                crate::storage::pager::ChangeOp::Delete,
                &delete.table,
                rowid,
            );
            if fk_referenced {
                parent_foreign_key_actions(pager, &delete.table, &def, current, None)?;
            }
            if !delete.returning.is_empty() {
                returned.push(eval_returning(
                    pager,
                    &delete.returning,
                    &delete.table,
                    &columns,
                    values.as_ref().expect("values retained"),
                    Some(rowid),
                    &collations,
                    &affinities,
                )?);
            }
            if after {
                trigger::fire(
                    pager,
                    &delete.table,
                    TriggerTiming::After,
                    &event,
                    old_image.as_ref(),
                    None,
                )?;
            }
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&delete.returning, &columns),
        rows: returned,
    })
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_delete_without_rowid(
    pager: &mut Pager,
    delete: &Delete,
    root: u32,
    def: &TableDef,
) -> Result<QueryResult> {
    let _changes = eval::DmlGuard::enter();
    let (columns, rows) = load_without_rowid_rows(pager, root, def)?;
    let filter = delete.filter.as_ref();
    let collations = column_collations(pager, def)?;
    let affinities = if filter.is_some() || !delete.returning.is_empty() {
        column_affinities(def)
    } else {
        Vec::new()
    };
    // WHERE is evaluated once against the snapshot; the primary keys it
    // selects are then processed against the live tree one at a time.
    let name = delete.alias.as_deref().unwrap_or(&delete.table);
    let doomed: Vec<Vec<Value>> = if let Some(filter) = filter {
        let mut doomed = Vec::new();
        for values in rows {
            let scope = [TableRow {
                name,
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
            let mut hooks = ExecutorHooks { pager: &mut *pager };
            if eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?) {
                doomed.push(values);
            }
        }
        doomed
    } else {
        rows
    };

    let indexes = load_indexes(pager, &delete.table, def)?;
    let event = TriggerEvent::Delete;
    trigger::ensure_autoinc_counters(pager, &delete.table, &trigger::Event::Delete)?;
    let before = trigger::has(pager, &delete.table, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &delete.table, TriggerTiming::After, &event)?;
    let delete_layout = stored_layout(def);
    let mut delete_serial_scratch: Vec<u64> = Vec::new();
    let mut delete_payload_buf = Vec::new();
    let mut returned = Vec::new();
    for snapshot in doomed {
        // A trigger on an earlier row may have deleted this one or changed
        // its key; re-read it from the live tree.
        let Some(values) = without_rowid_lookup(pager, root, def, &snapshot)? else {
            continue;
        };
        let old_image = (before || after).then(|| {
            RowImage::collated(columns.clone(), values.clone(), None, collations.clone())
        });
        if before
            && matches!(
                trigger::fire(
                    pager,
                    &delete.table,
                    TriggerTiming::Before,
                    &event,
                    old_image.as_ref(),
                    None,
                )?,
                TriggerOutcome::Ignore
            )
        {
            continue;
        }
        // A BEFORE trigger may have rewritten the row; delete what is live.
        let current_owned;
        let current: &[Value] = if before {
            let Some(current) = without_rowid_lookup(pager, root, def, &values)? else {
                continue;
            };
            current_owned = current;
            &current_owned
        } else {
            &values
        };
        pager.notify_preupdate(
            crate::storage::pager::ChangeOp::Delete,
            &delete.table,
            0,
            0,
            Some(current),
            None,
        );
        delete_without_rowid_row_into(
            pager,
            root,
            def,
            &indexes,
            current,
            &delete_layout,
            &mut delete_serial_scratch,
            &mut delete_payload_buf,
        )?;
        eval::record_row_change();
        parent_foreign_key_actions(pager, &delete.table, def, current, None)?;
        if !delete.returning.is_empty() {
            returned.push(eval_returning(
                pager,
                &delete.returning,
                &delete.table,
                &columns,
                &values,
                None,
                &collations,
                &affinities,
            )?);
        }
        if after {
            trigger::fire(
                pager,
                &delete.table,
                TriggerTiming::After,
                &event,
                old_image.as_ref(),
                None,
            )?;
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&delete.returning, &columns),
        rows: returned,
    })
}

pub(in crate::exec) fn execute_delete_view(
    pager: &mut Pager,
    delete: &Delete,
) -> Result<QueryResult> {
    let event = TriggerEvent::Delete;
    trigger::ensure_autoinc_counters(pager, &delete.table, &trigger::Event::Delete)?;
    if !trigger::has(pager, &delete.table, TriggerTiming::InsteadOf, &event)? {
        return Err(cannot_modify_view(&delete.table));
    }
    let (columns, collations, affinities, _types) = view_column_meta(pager, &delete.table)?;
    let rows = execute_select(
        pager,
        &view_select(&delete.table, delete.filter.as_ref(), false),
    )?
    .rows;
    let mut returned = Vec::new();
    for row in rows {
        let old_image = RowImage::collated(columns.clone(), row.clone(), None, collations.clone());
        trigger::fire(
            pager,
            &delete.table,
            TriggerTiming::InsteadOf,
            &event,
            Some(&old_image),
            None,
        )?;
        if !delete.returning.is_empty() {
            returned.push(eval_returning(
                pager,
                &delete.returning,
                &delete.table,
                &columns,
                &row,
                None,
                &collations,
                &affinities,
            )?);
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&delete.returning, &columns),
        rows: returned,
    })
}
