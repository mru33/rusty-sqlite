#[allow(clippy::wildcard_imports)]
use super::*;

pub(in crate::exec) fn without_rowid_pk_columns(def: &TableDef) -> Vec<usize> {
    let mut columns: Vec<usize> = Vec::new();
    let mut seen: Vec<(usize, Option<String>)> = Vec::new();
    for pk in &def.primary_key {
        let collation = pk.collation.clone().or_else(|| {
            def.columns
                .get(pk.column)
                .and_then(|column| column.collation.clone())
        });
        if seen.iter().any(|(column, existing)| {
            *column == pk.column && same_collation(existing.as_deref(), collation.as_deref())
        }) {
            continue;
        }
        seen.push((pk.column, collation));
        columns.push(pk.column);
    }
    columns
}

pub(in crate::exec) fn without_rowid_layout(def: &TableDef) -> Vec<usize> {
    let mut layout = without_rowid_pk_columns(def);
    for index in 0..def.columns.len() {
        if !def.is_virtual(index) && !layout.contains(&index) {
            layout.push(index);
        }
    }
    layout
}

/// Encodes one row of a WITHOUT ROWID table: primary key fields first, then
/// the remaining columns in declared order.
pub(in crate::exec) fn without_rowid_payload(
    def: &TableDef,
    values: &[Value],
    encoding: TextEncoding,
) -> Vec<u8> {
    encode_stored(def, values, encoding)
}

/// Loads every row of a WITHOUT ROWID table in declared column order.
pub(in crate::exec) fn load_without_rowid_rows(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let encoding = pager.header().text_encoding;
    let mut rows = Vec::new();
    let mut cursor = IndexCursor::seek(pager, root, &[])?;
    while let Some(entry) = cursor.next_row() {
        let fields = record::parse_with(&entry?, encoding)?;
        rows.push(without_rowid_row_values(def, &fields)?);
    }
    Ok((columns, rows))
}

/// Rebuilds a row in declared column order from a stored record's fields.
pub(in crate::exec) fn without_rowid_row_values(
    def: &TableDef,
    fields: &[Value],
) -> Result<Vec<Value>> {
    decode_row(def, fields, None)
}

/// Finds a WITHOUT ROWID row by its primary key, returning its current values.
pub(in crate::exec) fn without_rowid_lookup(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    values: &[Value],
) -> Result<Option<Vec<Value>>> {
    let key_info = without_rowid_key_info(def, pager.header().text_encoding)?;
    let probe: Vec<Value> = without_rowid_pk_columns(def)
        .iter()
        .map(|&column| values.get(column).cloned().unwrap_or(Value::Null))
        .collect();
    let encoding = pager.header().text_encoding;
    let mut cursor = IndexCursor::seek_with_key_info(pager, root, &probe, &key_info)?;
    while let Some(entry) = cursor.next_row() {
        let fields = record::parse_with(&entry?, encoding)?;
        match key_info.compare_prefix(&probe, &fields) {
            Ordering::Equal => return Ok(Some(without_rowid_row_values(def, &fields)?)),
            // The key sorts after this entry: keep scanning.
            Ordering::Greater => {}
            // The key sorts before this entry: it cannot appear later.
            Ordering::Less => return Ok(None),
        }
    }
    Ok(None)
}

/// Inserts one row into a WITHOUT ROWID table and its secondary indexes.
pub(in crate::exec) fn insert_without_rowid_row(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    indexes: &[IndexInfo],
    values: &[Value],
) -> Result<()> {
    let payload = without_rowid_payload(def, values, pager.header().text_encoding);
    let key_info = without_rowid_key_info(def, pager.header().text_encoding)?;
    BtreeWriter::index_with_key_info(pager, root, key_info).insert_entry(&payload)?;
    insert_index_entries(pager, indexes, values, None, def)
}

/// Deletes one row from a WITHOUT ROWID table and its secondary indexes.
pub(in crate::exec) fn delete_without_rowid_row(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    indexes: &[IndexInfo],
    values: &[Value],
) -> Result<()> {
    let layout = stored_layout(def);
    let mut serial_scratch = Vec::new();
    let mut payload_buf = Vec::new();
    delete_without_rowid_row_into(
        pager,
        root,
        def,
        indexes,
        values,
        &layout,
        &mut serial_scratch,
        &mut payload_buf,
    )
}

/// Deletes one row from a WITHOUT ROWID table and its secondary indexes,
/// reusing caller-provided encoding scratch buffers.
#[allow(clippy::too_many_arguments)]
pub(in crate::exec) fn delete_without_rowid_row_into(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    indexes: &[IndexInfo],
    values: &[Value],
    layout: &[usize],
    serial_scratch: &mut Vec<u64>,
    payload_buf: &mut Vec<u8>,
) -> Result<()> {
    delete_index_entries(pager, indexes, values, None, def)?;
    encode_stored_into(
        values,
        layout,
        pager.header().text_encoding,
        serial_scratch,
        payload_buf,
    );
    let key_info = without_rowid_key_info(def, pager.header().text_encoding)?;
    if !BtreeWriter::index_with_key_info(pager, root, key_info).delete_entry(payload_buf)? {
        return Err(Error::InvalidDatabase("row not found"));
    }
    Ok(())
}

/// Key rules of a WITHOUT ROWID table b-tree: primary key fields (deduped by
/// column and collation, inheriting the PK's collation and sort order) then
/// the remaining payload columns ascending BINARY.
pub(in crate::exec) fn without_rowid_key_info(
    def: &TableDef,
    encoding: TextEncoding,
) -> Result<KeyInfo> {
    let mut fields = Vec::new();
    let mut seen: Vec<(usize, Option<String>)> = Vec::new();
    for pk in &def.primary_key {
        let collation = column_collation(def, pk);
        if seen.iter().any(|(column, existing)| {
            *column == pk.column && same_collation(existing.as_deref(), collation.as_deref())
        }) {
            continue;
        }
        seen.push((pk.column, collation.clone()));
        fields.push(KeyField::new(
            resolve_collation_known(collation.as_deref())?,
            pk.descending,
        ));
    }
    let pk_columns: Vec<usize> = seen.iter().map(|(column, _)| *column).collect();
    for column in 0..def.columns.len() {
        if !pk_columns.contains(&column) {
            fields.push(KeyField::ASC_BINARY);
        }
    }
    Ok(KeyInfo::new(fields).with_encoding(encoding))
}

/// Enforces the implicit NOT NULL of a WITHOUT ROWID primary key.
pub(in crate::exec) fn check_without_rowid_pk_not_null(
    def: &TableDef,
    values: &[Value],
    table: &str,
) -> Result<()> {
    for &column in &without_rowid_pk_columns(def) {
        if values.get(column).is_none_or(Value::is_null) {
            let name = def
                .columns
                .get(column)
                .map_or("", |column| column.name.as_str());
            return Err(Error::Constraint(format!(
                "NOT NULL constraint failed: {table}.{name}"
            )));
        }
    }
    Ok(())
}

/// The PRIMARY KEY columns of a WITHOUT ROWID table, deduplicated exactly
/// like the stored record (same column and collation listed once).
pub(in crate::exec) fn without_rowid_pk_error(def: &TableDef, table: &str) -> Error {
    let columns: Vec<String> = without_rowid_pk_columns(def)
        .iter()
        .map(|&column| def.columns[column].name.clone())
        .collect();
    primary_key_constraint_error(table, &columns)
}

/// Rejects WITHOUT ROWID primary keys the current key comparison cannot
/// represent faithfully.
pub(in crate::exec) fn validate_without_rowid_primary_key(
    table: &str,
    def: &TableDef,
) -> Result<()> {
    if def.primary_key.is_empty() {
        return Err(Error::Message(format!(
            "PRIMARY KEY missing on table {table}"
        )));
    }
    // Each PRIMARY KEY declaration contributes one automatic index of that
    // origin; more than one means the table declared the key twice. (The
    // primary key itself has no separate b-tree on WITHOUT ROWID tables.)
    let declared: Vec<&AutoIndex> = def
        .auto_indexes
        .iter()
        .filter(|auto| auto.origin == IndexOrigin::PrimaryKey)
        .collect();
    // A single automatic index that does not list every declared key column
    // also means the key was declared twice (the parser keeps only the last
    // table-level declaration).
    let mismatched = declared.len() == 1
        && (declared[0].columns.len() != def.primary_key.len()
            || declared[0]
                .columns
                .iter()
                .zip(&def.primary_key)
                .any(|(indexed, key)| indexed.column != key.column));
    if declared.len() > 1 || mismatched {
        return Err(Error::Constraint(format!(
            "table {table} has more than one primary key"
        )));
    }
    Ok(())
}

/// The primary key values of a row, in stored-key order.
fn without_rowid_pk_values(def: &TableDef, values: &[Value]) -> Vec<Value> {
    without_rowid_pk_columns(def)
        .iter()
        .map(|&column| values.get(column).cloned().unwrap_or(Value::Null))
        .collect()
}

/// Whether two rows have the same primary key under the table's key rules.
pub(in crate::exec) fn without_rowid_same_pk(
    def: &TableDef,
    key_info: &KeyInfo,
    left: &[Value],
    right: &[Value],
) -> bool {
    let left = without_rowid_pk_values(def, left);
    let right = without_rowid_pk_values(def, right);
    key_info.compare_prefix(&left, &right) == Ordering::Equal
}

/// Error text for one uniqueness constraint of a WITHOUT ROWID table.
pub(in crate::exec) fn without_rowid_source_error(
    source: ConflictSource,
    table: &str,
    def: &TableDef,
    indexes: &[IndexInfo],
) -> Error {
    match source {
        ConflictSource::Rowid => without_rowid_pk_error(def, table),
        ConflictSource::Index(position) => {
            let columns: Vec<String> = indexes[position]
                .column_indices
                .iter()
                .map(|&column| def.columns[column].name.clone())
                .collect();
            unique_constraint_error(table, &columns)
        }
    }
}

/// Finds the row stored under a unique index key on a WITHOUT ROWID table.
fn without_rowid_index_conflicting_row(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    index: &IndexInfo,
    values: &[Value],
) -> Result<Option<Vec<Value>>> {
    let Some(key) = index_key(values, &index.column_indices) else {
        return Ok(None);
    };
    let encoding = pager.header().text_encoding;
    let mut cursor = IndexCursor::seek_with_key_info(pager, index.root, &key, &index.key_info)?;
    while let Some(entry) = cursor.next_row() {
        let fields = record::parse_with(&entry?, encoding)?;
        match index.key_info.compare_prefix(&key, &fields) {
            // The key sorts after this entry: keep scanning.
            Ordering::Greater => {}
            Ordering::Equal => {
                // Index entries end with the primary key: rebuild enough of
                // the row to look it up in the table.
                let mut probe = vec![Value::Null; def.columns.len()];
                for (position, &column) in index.column_indices.iter().enumerate() {
                    if let Some(value) = fields.get(position) {
                        probe[column] = value.clone();
                    }
                }
                for (position, &column) in index.pk_suffix.iter().enumerate() {
                    if let Some(value) = fields.get(index.column_indices.len() + position) {
                        probe[column] = value.clone();
                    }
                }
                return without_rowid_lookup(pager, root, def, &probe);
            }
            // The key sorts before this entry: it cannot appear later.
            Ordering::Less => return Ok(None),
        }
    }
    Ok(None)
}

/// Finds the row conflicting with `values` at one uniqueness constraint.
/// `exclude` is the row being rewritten, which never conflicts with itself.
#[allow(clippy::too_many_arguments)]
pub(in crate::exec) fn without_rowid_source_conflict(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    indexes: &[IndexInfo],
    source: ConflictSource,
    values: &[Value],
    exclude: Option<&[Value]>,
    key_info: &KeyInfo,
) -> Result<Option<Vec<Value>>> {
    let found = match source {
        ConflictSource::Rowid => without_rowid_lookup(pager, root, def, values)?,
        ConflictSource::Index(position) => {
            without_rowid_index_conflicting_row(pager, root, def, &indexes[position], values)?
        }
    };
    if let (Some(found), Some(exclude)) = (&found, exclude)
        && without_rowid_same_pk(def, key_info, found, exclude)
    {
        return Ok(None);
    }
    Ok(found)
}

/// The order in which WITHOUT ROWID uniqueness constraints are checked:
/// unique indexes newest-first, then the primary key (as in SQLite).
pub(in crate::exec) fn without_rowid_conflict_sources(
    indexes: &[IndexInfo],
) -> Vec<ConflictSource> {
    let mut sources = Vec::new();
    for position in (0..indexes.len()).rev() {
        if indexes[position].unique {
            sources.push(ConflictSource::Index(position));
        }
    }
    sources.push(ConflictSource::Rowid);
    sources
}

/// Resolves an UPSERT target on a WITHOUT ROWID table. The primary key is the
/// table itself rather than a rowid alias.
pub(in crate::exec) fn resolve_upsert_target_without_rowid(
    target: &UpsertTarget,
    def: &TableDef,
    indexes: &[IndexInfo],
) -> Result<ConflictSource> {
    for column in &target.columns {
        if !def
            .columns
            .iter()
            .any(|candidate| candidate.name.eq_ignore_ascii_case(column))
        {
            return Err(Error::NoSuchColumn(column.clone()));
        }
    }
    let mut wanted: Vec<String> = target
        .columns
        .iter()
        .map(|column| column.to_ascii_lowercase())
        .collect();
    wanted.sort();
    if wanted.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(Error::Message(
            "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint".to_owned(),
        ));
    }
    // SQLite checks unique indexes before the primary key, so a target that
    // names both binds to the index (observable only when they are
    // equivalent).
    if let Ok(source) = resolve_upsert_target(target, def, indexes, None) {
        return Ok(source);
    }
    let mut pk_columns: Vec<String> = without_rowid_pk_columns(def)
        .iter()
        .map(|&column| def.columns[column].name.to_ascii_lowercase())
        .collect();
    pk_columns.sort();
    pk_columns.dedup();
    if pk_columns == wanted {
        return Ok(ConflictSource::Rowid);
    }
    Err(Error::Message(
        "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint".to_owned(),
    ))
}

/// Deletes one row for `OR REPLACE`, firing DELETE triggers when `fire` is
/// set. Returns `false` when a BEFORE DELETE trigger raised `IGNORE`.
#[allow(clippy::too_many_arguments)]
pub(in crate::exec) fn replace_delete_without_rowid_row(
    pager: &mut Pager,
    table: &str,
    root: u32,
    def: &TableDef,
    indexes: &[IndexInfo],
    columns: &[String],
    values: &[Value],
    fire: bool,
) -> Result<bool> {
    let collations = column_collations(pager, def)?;
    let old_image = RowImage::collated(columns.to_vec(), values.to_vec(), None, collations);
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
    // A BEFORE trigger may have rewritten the row: delete what is live.
    let Some(current) = without_rowid_lookup(pager, root, def, values)? else {
        return Ok(false);
    };
    delete_without_rowid_row(pager, root, def, indexes, &current)?;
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

/// Runs the `DO UPDATE` arm of an UPSERT on a WITHOUT ROWID table. Returns
/// the `RETURNING` row, if the update happened.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(in crate::exec) fn without_rowid_upsert_update(
    pager: &mut Pager,
    table: &str,
    def: &TableDef,
    root: u32,
    indexes: &[IndexInfo],
    existing_values: &[Value],
    excluded_values: &[Value],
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
    let excluded_hidden = vec![true; columns.len()];
    let scope = [
        TableRow {
            name: table,
            columns: &columns,
            values: existing_values,
            collations: &collations,
            affinities: &affinities,
            rowid: None,
            has_rowid: false,
            hidden: &[],
            merged: Vec::new(),
            aux: None,
        },
        TableRow {
            name: "excluded",
            columns: &columns,
            values: excluded_values,
            collations: &collations,
            affinities: &affinities,
            rowid: None,
            has_rowid: false,
            hidden: &excluded_hidden,
            merged: Vec::new(),
            aux: None,
        },
    ];
    let context = RowContext::new(&scope);
    if let Some(filter) = filter {
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        if !eval::is_truthy(&eval::eval_with(filter, &context, &mut hooks)?) {
            return Ok(None);
        }
    }

    let key_info = without_rowid_key_info(def, pager.header().text_encoding)?;
    let mut new_values = existing_values.to_vec();
    let mut assigned_indices = Vec::new();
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
        new_values[index] = value.apply_affinity(affinities[index]);
        assigned_indices.push(index);
    }
    compute_generated(def, &mut new_values, None, false)?;
    check_strict_types(table, def, &new_values)?;

    let old_image = RowImage::collated(
        columns.clone(),
        existing_values.to_vec(),
        None,
        collations.clone(),
    );
    let new_image = RowImage::collated(
        columns.clone(),
        new_values.clone(),
        None,
        collations.clone(),
    );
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

    check_constraints(table, def, &new_values, None)?;
    check_without_rowid_pk_not_null(def, &new_values, table)?;
    // The update may move the row onto another key or index entry.
    for source in without_rowid_conflict_sources(indexes) {
        if without_rowid_source_conflict(
            pager,
            root,
            def,
            indexes,
            source,
            &new_values,
            Some(existing_values),
            &key_info,
        )?
        .is_some()
        {
            return Err(without_rowid_source_error(source, table, def, indexes));
        }
    }
    let text_encoding = pager.header().text_encoding;
    let layout = stored_layout(def);
    let mut payload_buf = Vec::new();
    let mut serial_scratch: Vec<u64> = Vec::new();
    delete_index_entries(pager, indexes, existing_values, None, def)?;
    encode_stored_into(
        existing_values,
        &layout,
        text_encoding,
        &mut serial_scratch,
        &mut payload_buf,
    );
    if !BtreeWriter::index_with_key_info(pager, root, key_info.clone()).delete_entry(&payload_buf)? {
        return Err(Error::InvalidDatabase("row not found"));
    }
    encode_stored_into(
        &new_values,
        &layout,
        text_encoding,
        &mut serial_scratch,
        &mut payload_buf,
    );
    BtreeWriter::index_with_key_info(pager, root, key_info).insert_entry(&payload_buf)?;
    insert_index_entries(pager, indexes, &new_values, None, def)?;
    eval::record_row_change();
    check_child_foreign_keys(pager, table, def, &new_values, Some(&assigned_indices))?;
    parent_foreign_key_actions(pager, table, def, existing_values, Some(&new_values))?;

    let returned = if returning.is_empty() {
        None
    } else {
        Some(eval_returning(
            pager,
            returning,
            table,
            &columns,
            &new_values,
            None,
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

/// INSERT into a WITHOUT ROWID table: the table itself is the primary key
/// index, so there is no rowid allocator and no separate PK index.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_insert_without_rowid(
    pager: &mut Pager,
    insert: &Insert,
    root: u32,
    def: &TableDef,
    table_name: &str,
) -> Result<QueryResult> {
    let _changes = eval::DmlGuard::enter();
    let target_indices: Vec<usize> = if matches!(insert.source, InsertSource::DefaultValues) {
        Vec::new()
    } else if insert.columns.is_empty() {
        (0..def.columns.len())
            .filter(|&index| !def.is_generated(index))
            .collect()
    } else {
        insert
            .columns
            .iter()
            .map(|name| {
                let index = def
                    .columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| Error::NoSuchColumn(name.clone()))?;
                if def.is_generated(index) {
                    return Err(Error::Message(format!(
                        "cannot INSERT into generated column \"{}\"",
                        def.columns[index].name
                    )));
                }
                Ok(index)
            })
            .collect::<Result<_>>()?
    };
    let affinities = column_affinities(def);
    let collations = column_collations(pager, def)?;
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let indexes = load_indexes(pager, table_name, def)?;
    let table_key = without_rowid_key_info(def, pager.header().text_encoding)?;
    let key_info = table_key.clone();

    let targets: Vec<Option<ConflictSource>> = insert
        .upserts
        .iter()
        .map(|upsert| match &upsert.target {
            Some(target) => resolve_upsert_target_without_rowid(target, def, &indexes).map(Some),
            None => Ok(None),
        })
        .collect::<Result<_>>()?;
    let sources = without_rowid_conflict_sources(&indexes);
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
        InsertSource::Select(query) => {
            let result = execute_query(pager, query)?;
            if result.columns.len() != target_indices.len() {
                return Err(Error::Message(if insert.columns.is_empty() {
                    format!(
                        "table {table_name} has {} columns but {} values were supplied",
                        target_indices.len(),
                        result.columns.len()
                    )
                } else {
                    format!(
                        "{} values for {} columns",
                        result.columns.len(),
                        target_indices.len()
                    )
                }));
            }
            result.rows
        }
        InsertSource::DefaultValues => vec![Vec::new()],
    };

    let event = TriggerEvent::Insert;
    let before = trigger::has(pager, table_name, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, table_name, TriggerTiming::After, &event)?;
    let precomputed_defaults = default_values(def)?;
    let insert_layout = stored_layout(def);
    let mut payload_buf = Vec::new();
    let mut serial_scratch: Vec<u64> = Vec::new();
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

        let mut values = precomputed_defaults.clone();
        for (value, &index) in row.iter().zip(&target_indices) {
            values[index] = value.clone();
        }
        for (index, value) in values.iter_mut().enumerate() {
            *value = value.apply_affinity(affinities[index]);
        }
        compute_generated(def, &mut values, None, false)?;
        check_strict_types(table_name, def, &values)?;

        if before {
            let new_image =
                RowImage::collated(columns.clone(), values.clone(), None, collations.clone());
            if matches!(
                trigger::fire(
                    pager,
                    table_name,
                    TriggerTiming::Before,
                    &event,
                    None,
                    Some(&new_image),
                )?,
                TriggerOutcome::Ignore
            ) {
                continue;
            }
        }

        // NOT NULL and CHECK beat uniqueness; IGNORE skips, REPLACE aborts.
        if let Err(err) = check_constraints(table_name, def, &values, None)
            .and_then(|()| check_without_rowid_pk_not_null(def, &values, table_name))
        {
            match action {
                ConflictAction::Ignore => continue,
                ConflictAction::Replace => return Err(err),
                other => return Err(as_conflict(err, other)),
            }
        }

        let mut inserted = false;
        loop {
            let mut hit = None;
            for &source in &sources {
                if let Some(conflict) = without_rowid_source_conflict(
                    pager, root, def, &indexes, source, &values, None, &key_info,
                )? {
                    hit = Some((source, conflict));
                    break;
                }
            }
            let Some((source, conflict_values)) = hit else {
                pager.notify_preupdate(
                    crate::storage::pager::ChangeOp::Insert,
                    table_name,
                    0,
                    0,
                    None,
                    Some(&values),
                );
                encode_stored_into(
                    &values,
                    &insert_layout,
                    pager.header().text_encoding,
                    &mut serial_scratch,
                    &mut payload_buf,
                );
                BtreeWriter::index_with_key_info(pager, root, table_key.clone())
                    .insert_entry(&payload_buf)?;
                insert_index_entries(pager, &indexes, &values, None, def)?;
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
                        if let Some(returned_row) = without_rowid_upsert_update(
                            pager,
                            table_name,
                            def,
                            root,
                            &indexes,
                            &conflict_values,
                            &values,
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
                    if !replace_delete_without_rowid_row(
                        pager,
                        table_name,
                        root,
                        def,
                        &indexes,
                        &columns,
                        &conflict_values,
                        fire,
                    )? {
                        return Err(without_rowid_source_error(
                            source, table_name, def, &indexes,
                        ));
                    }
                    // Another constraint may now be free; re-check.
                }
                other => {
                    let message =
                        match without_rowid_source_error(source, table_name, def, &indexes) {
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

        if inserted {
            eval::record_row_change();
            check_child_foreign_keys(pager, table_name, def, &values, None)?;
            if !insert.returning.is_empty() {
                returned.push(eval_returning(
                    pager,
                    &insert.returning,
                    table_name,
                    &columns,
                    &values,
                    None,
                    &collations,
                    &affinities,
                )?);
            }
            if after {
                let new_image =
                    RowImage::collated(columns.clone(), values, None, collations.clone());
                trigger::fire(
                    pager,
                    table_name,
                    TriggerTiming::After,
                    &event,
                    None,
                    Some(&new_image),
                )?;
            }
        }
    }
    finish(pager)?;
    Ok(QueryResult {
        columns: returning_columns(&insert.returning, &columns),
        rows: returned,
    })
}
