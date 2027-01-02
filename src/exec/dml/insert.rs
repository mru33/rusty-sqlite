#[allow(clippy::wildcard_imports)]
use super::*;

/// One entry of an INSERT column list.
enum InsertTarget {
    /// A declared column, by index.
    Column(usize),
    /// The rowid pseudo-column (`rowid`, `_rowid_` or `oid`).
    Rowid,
}

/// The table name as written, for error messages.
fn insert_target_name(insert: &Insert) -> String {
    match &insert.schema {
        Some(schema) => format!("{schema}.{}", insert.table),
        None => insert.table.clone(),
    }
}

/// SQLite rejects a VALUES list whose rows do not all have the same width
/// before it looks at the table.
fn check_values_widths(rows: &[Vec<Expr>]) -> Result<()> {
    let Some(first) = rows.first() else {
        return Ok(());
    };
    if rows.iter().any(|row| row.len() != first.len()) {
        return Err(Error::Message(
            "all VALUES must have the same number of terms".to_owned(),
        ));
    }
    Ok(())
}

/// The error for a row whose width does not match the INSERT target.
fn width_error(table: &str, expected: usize, found: usize, named_columns: bool) -> Error {
    if named_columns {
        Error::Message(format!("{found} values for {expected} columns"))
    } else {
        Error::Message(format!(
            "table {table} has {expected} columns but {found} values were supplied"
        ))
    }
}

#[inline]
fn affinity_needs_apply(value: &Value, affinity: Affinity) -> bool {
    match affinity {
        Affinity::Blob => false,
        Affinity::Text => !matches!(value, Value::Text(_) | Value::Null | Value::Blob(_)),
        Affinity::Integer | Affinity::Numeric => matches!(value, Value::Text(_) | Value::Real(_)),
        Affinity::Real => matches!(value, Value::Text(_) | Value::Integer(_)),
    }
}

/// Materializes the rows an INSERT consumes.
///
/// A SELECT's width is checked here, as SQLite does when it prepares the
/// statement, so a SELECT that returns no rows still reports a mismatch.
fn insert_input_rows(
    pager: &mut Pager,
    insert: &Insert,
    expected: usize,
) -> Result<Vec<Vec<Value>>> {
    match &insert.source {
        InsertSource::Values(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let mut values = Vec::with_capacity(row.len());
                for expr in row {
                    values.push(eval_constant_query(pager, expr)?);
                }
                out.push(values);
            }
            if let Some(first) = out.first()
                && first.len() != expected
            {
                return Err(width_error(
                    &insert_target_name(insert),
                    expected,
                    first.len(),
                    !insert.columns.is_empty(),
                ));
            }
            Ok(out)
        }
        InsertSource::Select(query) => {
            let result = execute_query(pager, query)?;
            if result.columns.len() != expected {
                return Err(width_error(
                    &insert_target_name(insert),
                    expected,
                    result.columns.len(),
                    !insert.columns.is_empty(),
                ));
            }
            Ok(result.rows)
        }
        InsertSource::DefaultValues => Ok(vec![Vec::new()]),
    }
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_insert(pager: &mut Pager, insert: &Insert) -> Result<QueryResult> {
    if let InsertSource::Values(rows) = &insert.source {
        check_values_widths(rows)?;
    }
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
        return execute_insert_without_rowid(pager, insert, root, &def, &table_name);
    }

    let alias_index = def.columns.iter().position(|column| column.rowid_alias);
    let target_indices: Vec<InsertTarget> = if insert.columns.is_empty() {
        if matches!(insert.source, InsertSource::DefaultValues) {
            Vec::new()
        } else {
            (0..def.columns.len())
                .filter(|&index| !def.is_generated(index))
                .map(InsertTarget::Column)
                .collect()
        }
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
                Err(Error::Message(format!(
                    "table {} has no column named {name}",
                    insert_target_name(insert)
                )))
            })
            .collect::<Result<_>>()?
    };
    // A column list makes DEFAULT VALUES a width error: there are no values.
    if matches!(insert.source, InsertSource::DefaultValues) && !insert.columns.is_empty() {
        return Err(width_error(
            &insert_target_name(insert),
            insert.columns.len(),
            0,
            true,
        ));
    }
    let affinities = column_affinities(&def);
    let collations = column_collations(pager, &def)?;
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

    let direct_map = target_indices.len() == def.columns.len()
        && target_indices
            .iter()
            .enumerate()
            .all(|(i, t)| matches!(*t, InsertTarget::Column(j) if j == i));
    // Fast-path variant: all non-rowid columns provided in table order, rowid
    // alias omitted (auto-assigned). Common for INSERT INTO t(non_pk_cols) SELECT ...
    let direct_map_omit_rowid_alias = !direct_map
        && alias_index.is_some()
        && target_indices.len() + 1 == def.columns.len()
        && {
            let mut ok = true;
            let mut ti = 0usize;
            for (i, _) in def.columns.iter().enumerate() {
                if Some(i) == alias_index {
                    continue;
                }
                match target_indices.get(ti) {
                    Some(InsertTarget::Column(j)) if *j == i => ti += 1,
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            ok && ti == target_indices.len()
        };

    let has_generated = def.columns.iter().any(|column| column.generated.is_some());

    // Preserve historical side-effect order: materialize/validate INSERT inputs
    // (SELECT execution or VALUES evaluation) before trigger/autoinc reads.
    let input_rows = match &insert.source {
        InsertSource::Select(query) => {
            let result = execute_query(pager, query)?;
            if result.columns.len() != target_indices.len() {
                return Err(width_error(
                    &insert_target_name(insert),
                    target_indices.len(),
                    result.columns.len(),
                    !insert.columns.is_empty(),
                ));
            }
            result.rows
        }
        InsertSource::Values(_) | InsertSource::DefaultValues => {
            insert_input_rows(pager, insert, target_indices.len())?
        }
    };

    let event = TriggerEvent::Insert;
    trigger::ensure_autoinc_counters(pager, &table_name, &trigger::Event::Insert)?;
    let before = trigger::has(pager, &table_name, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, &table_name, TriggerTiming::After, &event)?;
    // Narrow fast path for simple bulk inserts (e.g. INSERT ... SELECT with no
    // constraints/triggers/hooks-sensitive side work). Conservative: only when
    // semantics are obviously identical to the general path.
    let simple_insert_fast_path = indexes.is_empty()
        && insert.upserts.is_empty()
        && insert.returning.is_empty()
        && action == ConflictAction::Abort
        && !has_generated
        && !before
        && !after
        && def.checks.is_empty()
        && def.not_null.is_empty()
        && def.foreign_keys.is_empty()
        && !def.strict
        && !pager.foreign_keys();
    let mut append_hint: Option<u32> = None;
    let mut append_hint_page_valid = false;
    let mut append_hint_dirty = false;
    let mut append_leaf_state: Option<crate::storage::btree_write::AppendLeafState> = None;
    let mut append_cell_buf = Vec::new();
    let mut append_page_buf = Vec::new();
    let mut insert_record_buf = Vec::new();
    let mut insert_serial_scratch: Vec<u64> = Vec::new();
    let insert_layout = stored_layout(&def);
    let text_encoding = pager.header().text_encoding;
    let has_change_hooks = pager.has_change_hooks();
    let autoincrement = def.autoincrement;
    let any_non_blob_affinity = affinities.iter().any(|a| *a != Affinity::Blob);

    if simple_insert_fast_path && !has_change_hooks && matches!(insert.source, InsertSource::Select(_)) {
        if direct_map && alias_index.is_none() {
            if any_non_blob_affinity {
                for mut values in input_rows {
                    for (value, &affinity) in values.iter_mut().zip(affinities.iter()) {
                        if affinity_needs_apply(value, affinity) {
                            *value = value.apply_affinity(affinity);
                        }
                    }
                    let rowid = allocator.candidate(pager, root)?;
                    encode_stored_into(
                        &values,
                        &insert_layout,
                        text_encoding,
                        &mut insert_serial_scratch,
                        &mut insert_record_buf,
                    );
                    BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                        pager,
                        root,
                        rowid,
                        &insert_record_buf,
                        &mut append_hint,
                        &mut append_hint_page_valid,
                        &mut append_hint_dirty,
                        &mut append_leaf_state,
                        &mut append_cell_buf,
                        &mut append_page_buf,
                    )?;
                    if !autoincrement {
                        allocator.commit(rowid);
                    }
                    eval::record_row_change();
                    eval::record_last_insert(rowid);
                }
            } else {
                for values in input_rows {
                    let rowid = allocator.candidate(pager, root)?;
                    encode_stored_into(
                        &values,
                        &insert_layout,
                        text_encoding,
                        &mut insert_serial_scratch,
                        &mut insert_record_buf,
                    );
                    BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                        pager,
                        root,
                        rowid,
                        &insert_record_buf,
                        &mut append_hint,
                        &mut append_hint_page_valid,
                        &mut append_hint_dirty,
                        &mut append_leaf_state,
                        &mut append_cell_buf,
                        &mut append_page_buf,
                    )?;
                    if !autoincrement {
                        allocator.commit(rowid);
                    }
                    eval::record_row_change();
                    eval::record_last_insert(rowid);
                }
            }
            BtreeWriter::flush_deferred_append_hint_page(
                pager,
                &append_hint,
                append_hint_page_valid,
                &mut append_hint_dirty,
                &append_page_buf,
            )?;
            finish(pager)?;
            return Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        }

        if direct_map_omit_rowid_alias {
            let alias_col = alias_index.expect("checked by direct_map_omit_rowid_alias");
            let mut full = vec![Value::Null; def.columns.len()];
            if any_non_blob_affinity {
                for row in input_rows {
                    // Move source values into `full`, skipping the rowid alias slot.
                    // Fuse copy + affinity application to avoid a second pass over `full`.
                    let mut src = row.into_iter();
                    for (i, slot) in full[..alias_col].iter_mut().enumerate() {
                        let mut value = src.next().unwrap_or(Value::Null);
                        let affinity = affinities[i];
                        if affinity_needs_apply(&value, affinity) {
                            value = value.apply_affinity(affinity);
                        }
                        *slot = value;
                    }
                    for (j, slot) in full[alias_col + 1..].iter_mut().enumerate() {
                        let mut value = src.next().unwrap_or(Value::Null);
                        let affinity = affinities[alias_col + 1 + j];
                        if affinity_needs_apply(&value, affinity) {
                            value = value.apply_affinity(affinity);
                        }
                        *slot = value;
                    }
                    let rowid = allocator.candidate(pager, root)?;
                    // For rowid-alias tables the alias column is stored as NULL in the record.
                    encode_stored_into(
                        &full,
                        &insert_layout,
                        text_encoding,
                        &mut insert_serial_scratch,
                        &mut insert_record_buf,
                    );
                    BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                        pager,
                        root,
                        rowid,
                        &insert_record_buf,
                        &mut append_hint,
                        &mut append_hint_page_valid,
                        &mut append_hint_dirty,
                        &mut append_leaf_state,
                        &mut append_cell_buf,
                        &mut append_page_buf,
                    )?;
                    if !autoincrement {
                        allocator.commit(rowid);
                    }
                    eval::record_row_change();
                    eval::record_last_insert(rowid);
                }
            } else {
                for row in input_rows {
                    let mut src = row.into_iter();
                    for slot in &mut full[..alias_col] {
                        *slot = src.next().unwrap_or(Value::Null);
                    }
                    for slot in &mut full[alias_col + 1..] {
                        *slot = src.next().unwrap_or(Value::Null);
                    }
                    let rowid = allocator.candidate(pager, root)?;
                    encode_stored_into(
                        &full,
                        &insert_layout,
                        text_encoding,
                        &mut insert_serial_scratch,
                        &mut insert_record_buf,
                    );
                    BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                        pager,
                        root,
                        rowid,
                        &insert_record_buf,
                        &mut append_hint,
                        &mut append_hint_page_valid,
                        &mut append_hint_dirty,
                        &mut append_leaf_state,
                        &mut append_cell_buf,
                        &mut append_page_buf,
                    )?;
                    if !autoincrement {
                        allocator.commit(rowid);
                    }
                    eval::record_row_change();
                    eval::record_last_insert(rowid);
                }
            }
            BtreeWriter::flush_deferred_append_hint_page(
                pager,
                &append_hint,
                append_hint_page_valid,
                &mut append_hint_dirty,
                &append_page_buf,
            )?;
            finish(pager)?;
            return Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        }
    }

    // Pre-compute default values once; they are table-level and do not change per row.
    // Not needed when the input maps directly to all columns in order.
    let precomputed_defaults = if direct_map {
        Vec::new()
    } else {
        default_values(&def)?
    };

    // Pre-allocate assigned vector; reset with fill(false) each row instead of reallocating.
    // Not needed on the direct-map path.
    let mut assigned = if direct_map {
        Vec::new()
    } else {
        vec![false; def.columns.len()]
    };

    if simple_insert_fast_path && direct_map && alias_index.is_none() && !has_change_hooks {
        if any_non_blob_affinity {
            for mut values in input_rows {
                for (value, &affinity) in values.iter_mut().zip(affinities.iter()) {
                    if affinity_needs_apply(value, affinity) {
                        *value = value.apply_affinity(affinity);
                    }
                }
                let rowid = allocator.candidate(pager, root)?;
                encode_stored_into(
                    &values,
                    &insert_layout,
                    text_encoding,
                    &mut insert_serial_scratch,
                    &mut insert_record_buf,
                );
                BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                    pager,
                    root,
                    rowid,
                    &insert_record_buf,
                    &mut append_hint,
                    &mut append_hint_page_valid,
                    &mut append_hint_dirty,
                    &mut append_leaf_state,
                    &mut append_cell_buf,
                    &mut append_page_buf,
                )?;
                if !autoincrement {
                    allocator.commit(rowid);
                }
                eval::record_row_change();
                eval::record_last_insert(rowid);
            }
        } else {
            for values in input_rows {
                let rowid = allocator.candidate(pager, root)?;
                encode_stored_into(
                    &values,
                    &insert_layout,
                    text_encoding,
                    &mut insert_serial_scratch,
                    &mut insert_record_buf,
                );
                BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                    pager,
                    root,
                    rowid,
                    &insert_record_buf,
                    &mut append_hint,
                    &mut append_hint_page_valid,
                    &mut append_hint_dirty,
                    &mut append_leaf_state,
                    &mut append_cell_buf,
                    &mut append_page_buf,
                )?;
                if !autoincrement {
                    allocator.commit(rowid);
                }
                eval::record_row_change();
                eval::record_last_insert(rowid);
            }
        }
        BtreeWriter::flush_deferred_append_hint_page(
            pager,
            &append_hint,
            append_hint_page_valid,
            &mut append_hint_dirty,
            &append_page_buf,
        )?;
        finish(pager)?;
        return Ok(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
        });
    }

    // Fast path for INSERT INTO t(non_rowid_cols...) SELECT ... where rowid
    // alias is omitted and auto-assigned. Same safety conditions as above.
    if simple_insert_fast_path && direct_map_omit_rowid_alias && !has_change_hooks {
        let alias_col = alias_index.expect("checked by direct_map_omit_rowid_alias");
        let mut full = vec![Value::Null; def.columns.len()];
        if any_non_blob_affinity {
            for row in input_rows {
                // Move source values into `full`, skipping the rowid alias slot.
                // Fuse copy + affinity application to avoid a second pass over `full`.
                let mut src = row.into_iter();
                for (i, slot) in full[..alias_col].iter_mut().enumerate() {
                    let mut value = src.next().unwrap_or(Value::Null);
                    let affinity = affinities[i];
                    if affinity_needs_apply(&value, affinity) {
                        value = value.apply_affinity(affinity);
                    }
                    *slot = value;
                }
                for (j, slot) in full[alias_col + 1..].iter_mut().enumerate() {
                    let mut value = src.next().unwrap_or(Value::Null);
                    let affinity = affinities[alias_col + 1 + j];
                    if affinity_needs_apply(&value, affinity) {
                        value = value.apply_affinity(affinity);
                    }
                    *slot = value;
                }
                let rowid = allocator.candidate(pager, root)?;
                // For rowid-alias tables the alias column is stored as NULL in the record.
                encode_stored_into(
                    &full,
                    &insert_layout,
                    text_encoding,
                    &mut insert_serial_scratch,
                    &mut insert_record_buf,
                );
                BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                    pager,
                    root,
                    rowid,
                    &insert_record_buf,
                    &mut append_hint,
                    &mut append_hint_page_valid,
                    &mut append_hint_dirty,
                    &mut append_leaf_state,
                    &mut append_cell_buf,
                    &mut append_page_buf,
                )?;
                if !autoincrement {
                    allocator.commit(rowid);
                }
                eval::record_row_change();
                eval::record_last_insert(rowid);
            }
        } else {
            for row in input_rows {
                let mut src = row.into_iter();
                for slot in &mut full[..alias_col] {
                    *slot = src.next().unwrap_or(Value::Null);
                }
                for slot in &mut full[alias_col + 1..] {
                    *slot = src.next().unwrap_or(Value::Null);
                }
                let rowid = allocator.candidate(pager, root)?;
                encode_stored_into(
                    &full,
                    &insert_layout,
                    text_encoding,
                    &mut insert_serial_scratch,
                    &mut insert_record_buf,
                );
                BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                    pager,
                    root,
                    rowid,
                    &insert_record_buf,
                    &mut append_hint,
                    &mut append_hint_page_valid,
                    &mut append_hint_dirty,
                    &mut append_leaf_state,
                    &mut append_cell_buf,
                    &mut append_page_buf,
                )?;
                if !autoincrement {
                    allocator.commit(rowid);
                }
                eval::record_row_change();
                eval::record_last_insert(rowid);
            }
        }
        BtreeWriter::flush_deferred_append_hint_page(
            pager,
            &append_hint,
            append_hint_page_valid,
            &mut append_hint_dirty,
            &append_page_buf,
        )?;
        finish(pager)?;
        return Ok(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
        });
    }

    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let mut returned = Vec::new();
    let mut values = Vec::new();

    for row in input_rows {

        let mut explicit_rowid = None;
        if direct_map {
            values = row;
            if let Some(index) = alias_index {
                match values[index].apply_affinity(Affinity::Integer) {
                    Value::Null => {
                        values[index] = Value::Null;
                    }
                    Value::Integer(rowid) => {
                        explicit_rowid = Some(rowid);
                        values[index] = Value::Null;
                    }
                    _ => {
                        BtreeWriter::flush_deferred_append_hint_page(
                            pager,
                            &append_hint,
                            append_hint_page_valid,
                            &mut append_hint_dirty,
                            &append_page_buf,
                        )?;
                        return Err(Error::Message("datatype mismatch".to_owned()));
                    }
                }
            }
        } else {
            values.clone_from(&precomputed_defaults);
            // A column named twice keeps its first value; the rowid (or its
            // alias) keeps the last.
            assigned.fill(false);
            for (value, target) in row.into_iter().zip(&target_indices) {
                let index = match *target {
                    InsertTarget::Rowid => {
                        match value.apply_affinity(Affinity::Integer) {
                            Value::Null => {}
                            Value::Integer(rowid) => explicit_rowid = Some(rowid),
                            _ => {
                                BtreeWriter::flush_deferred_append_hint_page(
                                    pager,
                                    &append_hint,
                                    append_hint_page_valid,
                                    &mut append_hint_dirty,
                                    &append_page_buf,
                                )?;
                                return Err(Error::Message("datatype mismatch".to_owned()));
                            }
                        }
                        continue;
                    }
                    InsertTarget::Column(index) => index,
                };
                if Some(index) == alias_index {
                    match value.apply_affinity(Affinity::Integer) {
                        Value::Null => {}
                        Value::Integer(rowid) => explicit_rowid = Some(rowid),
                        _ => {
                            BtreeWriter::flush_deferred_append_hint_page(
                                pager,
                                &append_hint,
                                append_hint_page_valid,
                                &mut append_hint_dirty,
                                &append_page_buf,
                            )?;
                            return Err(Error::Message("datatype mismatch".to_owned()));
                        }
                    }
                    // The rowid alias is stored as NULL in the record.
                } else if !assigned[index] {
                    assigned[index] = true;
                    values[index] = value;
                }
            }
        }

        if any_non_blob_affinity {
            for (index, (value, &affinity)) in values.iter_mut().zip(affinities.iter()).enumerate() {
                if Some(index) != alias_index && affinity_needs_apply(value, affinity) {
                    *value = value.apply_affinity(affinity);
                }
            }
        }

        if simple_insert_fast_path && explicit_rowid.is_none() {
            let rowid = allocator.candidate(pager, root)?;
            if !has_change_hooks {
                // Common bulk-insert case (no hooks): keep the hot path tight.
                encode_stored_into(
                    &values,
                    &insert_layout,
                    text_encoding,
                    &mut insert_serial_scratch,
                    &mut insert_record_buf,
                );
                BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                    pager,
                    root,
                    rowid,
                    &insert_record_buf,
                    &mut append_hint,
                    &mut append_hint_page_valid,
                    &mut append_hint_dirty,
                    &mut append_leaf_state,
                    &mut append_cell_buf,
                    &mut append_page_buf,
                )?;
                // AUTOINCREMENT counters are advanced by candidate(); plain rowid
                // allocators need commit() to advance the local base.
                if !autoincrement {
                    allocator.commit(rowid);
                }
                eval::record_row_change();
                eval::record_last_insert(rowid);
                continue;
            }

            if let Some(index) = alias_index {
                let prev = std::mem::replace(&mut values[index], Value::Integer(rowid));
                pager.notify_preupdate(
                    crate::storage::pager::ChangeOp::Insert,
                    &table_name,
                    rowid,
                    rowid,
                    None,
                    Some(&values),
                );
                values[index] = prev;
            } else {
                pager.notify_preupdate(
                    crate::storage::pager::ChangeOp::Insert,
                    &table_name,
                    rowid,
                    rowid,
                    None,
                    Some(&values),
                );
            }
            encode_stored_into(
                &values,
                &insert_layout,
                text_encoding,
                &mut insert_serial_scratch,
                &mut insert_record_buf,
            );
            BtreeWriter::append_row_with_hint_buf_cached_deferred_with_state(
                pager,
                root,
                rowid,
                &insert_record_buf,
                &mut append_hint,
                &mut append_hint_page_valid,
                &mut append_hint_dirty,
                &mut append_leaf_state,
                &mut append_cell_buf,
                &mut append_page_buf,
            )?;
            if !autoincrement {
                allocator.commit(rowid);
            }
            eval::record_row_change();
            pager.notify_update(crate::storage::pager::ChangeOp::Insert, &table_name, rowid);
            eval::record_last_insert(rowid);
            continue;
        }

        BtreeWriter::flush_deferred_append_hint_page(
            pager,
            &append_hint,
            append_hint_page_valid,
            &mut append_hint_dirty,
            &append_page_buf,
        )?;
        append_hint_dirty = false;

        // A BEFORE trigger sees -1 when the rowid is not known yet.
        let provisional = explicit_rowid.unwrap_or(-1);
        // Use the real rowid when known; otherwise leave it NULL for
        // generated-column evaluation (SQLite does not expose a synthetic -1
        // rowid to expressions before allocation).
        if has_generated {
            compute_generated(&def, &mut values, explicit_rowid, false)?;
        }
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
            allocator.explicit(pager, rowid);
            rowid
        } else {
            allocator.candidate(pager, root)?
        };
        // The rowid is known now: recompute generated columns that read it.
        if has_generated {
            compute_generated(&def, &mut values, Some(rowid), false)?;
            if explicit_rowid.is_none() {
                check_strict_types(&table_name, &def, &values)?;
            }
        }
        let mut resolved = image_values(&values, alias_index, rowid);

        // REPLACE turns a NOT NULL violation into the column's default.
        if action == ConflictAction::Replace
            && apply_replace_defaults(&def, &mut values, alias_index)?
        {
            compute_generated(&def, &mut values, Some(rowid), false)?;
            check_strict_types(&table_name, &def, &values)?;
            resolved = image_values(&values, alias_index, rowid);
        }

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
        // After a REPLACE delete fires DELETE triggers (or foreign key
        // actions), SQLite rechecks every uniqueness constraint with ABORT:
        // a trigger may have inserted a row that conflicts again. Each
        // constraint is resolved at most once per pass, though.
        let replace_recheck = (pager.recursive_triggers()
            && (trigger::has(
                pager,
                &table_name,
                TriggerTiming::Before,
                &TriggerEvent::Delete,
            )? || trigger::has(
                pager,
                &table_name,
                TriggerTiming::After,
                &TriggerEvent::Delete,
            )?))
            || pager.foreign_keys();
        let mut replaced: Vec<ConflictSource> = Vec::new();
        loop {
            let mut hit = None;
            for source in &sources {
                if replaced.contains(source) {
                    continue;
                }
                // Auto-allocated rowids are already fresh (autoinc and non-autoinc),
                // so the rowid-uniqueness probe cannot conflict.
                if matches!(source, ConflictSource::Rowid) && explicit_rowid.is_none() {
                    continue;
                }
                if let Some((conflict_rowid, conflict_values)) =
                    source_conflict(pager, root, *source, &indexes, &resolved, rowid, &def)?
                {
                    hit = Some((*source, conflict_rowid, conflict_values));
                    break;
                }
            }
            let Some((source, conflict_rowid, conflict_values)) = hit else {
                if !replaced.is_empty() && replace_recheck {
                    for source in &sources {
                        if matches!(source, ConflictSource::Rowid) && explicit_rowid.is_none() {
                            continue;
                        }
                        if let Some(_conflict) =
                            source_conflict(pager, root, *source, &indexes, &resolved, rowid, &def)?
                        {
                            let message = source.message(&table_name, &def, &indexes, alias_index);
                            return Err(Error::Constraint(message));
                        }
                    }
                }
                pager.notify_preupdate(
                    crate::storage::pager::ChangeOp::Insert,
                    &table_name,
                    rowid,
                    rowid,
                    None,
                    Some(&resolved),
                );
                encode_stored_into(
                    &values,
                    &insert_layout,
                    text_encoding,
                    &mut insert_serial_scratch,
                    &mut insert_record_buf,
                );
                if explicit_rowid.is_none() {
                    BtreeWriter::table(pager, root).append_row(rowid, &insert_record_buf)?;
                } else {
                    BtreeWriter::table(pager, root).insert_row(rowid, &insert_record_buf)?;
                }
                insert_index_entries(pager, &indexes, &resolved, Some(rowid), &def)?;
                // AUTOINCREMENT counters are advanced by candidate(); plain rowid
                // allocators need commit() to advance the local base.
                if explicit_rowid.is_none() && !def.autoincrement {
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
                        // A DO UPDATE runs UPDATE triggers, which may have
                        // inserted rows of their own.
                        allocator.refresh(pager, root)?;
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
                        let message = source.message(&table_name, &def, &indexes, alias_index);
                        return Err(Error::Constraint(message));
                    }
                    replaced.push(source);
                    if fire {
                        // AFTER DELETE triggers may have inserted rows.
                        allocator.refresh(pager, root)?;
                    }
                }
                other => {
                    let message = source.message(&table_name, &def, &indexes, alias_index);
                    return Err(Error::Conflict {
                        action: other,
                        message,
                        primary_key: matches!(source, ConflictSource::Rowid),
                    });
                }
            }
        }

        if inserted {
            eval::record_row_change();
            pager.notify_update(crate::storage::pager::ChangeOp::Insert, &table_name, rowid);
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
    BtreeWriter::flush_deferred_append_hint_page(
        pager,
        &append_hint,
        append_hint_page_valid,
        &mut append_hint_dirty,
        &append_page_buf,
    )?;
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
        aux: None,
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
    trigger::ensure_autoinc_counters(pager, &insert.table, &trigger::Event::Insert)?;
    if !trigger::has(pager, &insert.table, TriggerTiming::InsteadOf, &event)? {
        return Err(cannot_modify_view(&insert.table));
    }
    if !insert.upserts.is_empty() {
        return Err(Error::Message("cannot UPSERT a view".to_owned()));
    }
    let (columns, collations, affinities, _types) = view_column_meta(pager, &insert.table)?;
    let target_indices: Vec<InsertTarget> = if insert.columns.is_empty() {
        if matches!(insert.source, InsertSource::DefaultValues) {
            Vec::new()
        } else {
            (0..columns.len()).map(InsertTarget::Column).collect()
        }
    } else {
        insert
            .columns
            .iter()
            .map(|name| {
                if let Some(index) = columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                {
                    return Ok(InsertTarget::Column(index));
                }
                if eval::is_rowid_name(name) {
                    // A view has no rowid, but the value is still accepted
                    // and type-checked, then dropped.
                    return Ok(InsertTarget::Rowid);
                }
                Err(Error::Message(format!(
                    "table {} has no column named {name}",
                    insert_target_name(insert)
                )))
            })
            .collect::<Result<_>>()?
    };
    // A column list makes DEFAULT VALUES a width error: there are no values.
    if matches!(insert.source, InsertSource::DefaultValues) && !insert.columns.is_empty() {
        return Err(width_error(
            &insert_target_name(insert),
            insert.columns.len(),
            0,
            true,
        ));
    }

    let input_rows = insert_input_rows(pager, insert, target_indices.len())?;

    let mut returned = Vec::new();
    for row in input_rows {
        let mut values = vec![Value::Null; columns.len()];
        // A column named twice keeps its first value, like a table insert.
        let mut assigned = vec![false; columns.len()];
        for (value, target) in row.into_iter().zip(&target_indices) {
            match *target {
                InsertTarget::Rowid => match value.apply_affinity(Affinity::Integer) {
                    Value::Null | Value::Integer(_) => {}
                    _ => return Err(Error::Message("datatype mismatch".to_owned())),
                },
                InsertTarget::Column(index) if !assigned[index] => {
                    assigned[index] = true;
                    values[index] = value;
                }
                InsertTarget::Column(_) => {}
            }
        }
        let image_values = values.clone();
        let new_image =
            RowImage::collated(columns.clone(), image_values, None, collations.clone());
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
