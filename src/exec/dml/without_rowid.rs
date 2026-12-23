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
    insert_index_entries(pager, indexes, values, None)
}

/// Deletes one row from a WITHOUT ROWID table and its secondary indexes.
pub(in crate::exec) fn delete_without_rowid_row(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    indexes: &[IndexInfo],
    values: &[Value],
) -> Result<()> {
    delete_index_entries(pager, indexes, values, None)?;
    let payload = without_rowid_payload(def, values, pager.header().text_encoding);
    let key_info = without_rowid_key_info(def, pager.header().text_encoding)?;
    if !BtreeWriter::index_with_key_info(pager, root, key_info).delete_entry(&payload)? {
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
            resolve_collation(collation.as_deref())?,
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

/// Enforces the implicit NOT NULL and uniqueness of a WITHOUT ROWID
/// primary key.
pub(in crate::exec) fn check_without_rowid_pk(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
    values: &[Value],
    table: &str,
) -> Result<()> {
    let mut key = Vec::with_capacity(def.primary_key.len());
    for pk in &def.primary_key {
        let value = values.get(pk.column).cloned().unwrap_or(Value::Null);
        if value.is_null() {
            let column = def
                .columns
                .get(pk.column)
                .map_or("", |column| column.name.as_str());
            return Err(Error::Constraint(format!(
                "NOT NULL constraint failed: {table}.{column}"
            )));
        }
        key.push(value);
    }
    if key.iter().any(Value::is_nan) {
        return Ok(());
    }
    let key_info = without_rowid_key_info(def, pager.header().text_encoding)?;
    if key_exists(pager, root, &key, &key_info)? {
        let columns: Vec<String> = def
            .primary_key
            .iter()
            .map(|pk| def.columns[pk.column].name.clone())
            .collect();
        return Err(unique_constraint_error(table, &columns));
    }
    Ok(())
}

/// Rejects WITHOUT ROWID primary keys the current key comparison cannot
/// represent faithfully.
pub(in crate::exec) fn validate_without_rowid_primary_key(
    table: &str,
    def: &TableDef,
) -> Result<()> {
    if def.primary_key.is_empty() {
        return Err(Error::Constraint(format!(
            "PRIMARY KEY missing on table {table}"
        )));
    }
    let mut seen: Vec<usize> = Vec::new();
    for pk in &def.primary_key {
        // A repeated column with a different collation would need more than
        // one record field, which the layout does not model yet.
        if seen.contains(&pk.column) {
            return Err(Error::Unsupported(
                "repeated primary key columns on WITHOUT ROWID tables",
            ));
        }
        seen.push(pk.column);
    }
    Ok(())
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
) -> Result<()> {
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
    let collations = column_collations(def)?;
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let indexes = load_indexes(pager, table_name, def)?;
    let table_key = without_rowid_key_info(def, pager.header().text_encoding)?;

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
    let before = trigger::has(pager, table_name, TriggerTiming::Before, &event)?;
    let after = trigger::has(pager, table_name, TriggerTiming::After, &event)?;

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

        let mut values = default_values(def)?;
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

        check_constraints(table_name, def, &values, None)?;
        check_without_rowid_pk(pager, root, def, &values, table_name)?;
        check_index_conflicts(pager, &indexes, &values, table_name, def)?;
        let payload = without_rowid_payload(def, &values, pager.header().text_encoding);
        BtreeWriter::index_with_key_info(pager, root, table_key.clone()).insert_entry(&payload)?;
        insert_index_entries(pager, &indexes, &values, None)?;
        eval::record_row_change();
        check_child_foreign_keys(pager, table_name, def, &values, None)?;

        if after {
            let new_image = RowImage::collated(columns.clone(), values, None, collations.clone());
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
    finish(pager)
}
