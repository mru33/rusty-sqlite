#[allow(clippy::wildcard_imports)]
use super::*;

use crate::storage::pager::TextEncoding;

mod conflict;
mod delete;
mod foreign_key;
mod insert;
mod update;
mod without_rowid;

pub(in crate::exec) use conflict::*;
pub(in crate::exec) use delete::*;
pub(in crate::exec) use foreign_key::*;
pub(in crate::exec) use insert::*;
pub(in crate::exec) use update::*;
pub(in crate::exec) use without_rowid::*;

/// Resolves each column's affinity from its declared type.
pub(in crate::exec) fn column_affinities(def: &TableDef) -> Vec<Affinity> {
    def.columns
        .iter()
        .map(|column| {
            // `ANY` has no affinity in a STRICT table, but keeps NUMERIC
            // affinity elsewhere.
            if def.strict
                && column
                    .type_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case("ANY"))
            {
                Affinity::Blob
            } else {
                Affinity::of_type(column.type_name.as_deref())
            }
        })
        .collect()
}

/// A view's column names, collations, affinities and declared types.
pub(in crate::exec) type ViewColumnMeta = (Vec<String>, Vec<Collation>, Vec<Affinity>, Vec<String>);

/// A view's column names with the collation, affinity and declared type of
/// each output expression, as OLD/NEW images, `RETURNING` and
/// `PRAGMA table_info` need them.
///
/// The view's own query is run (with no rows) rather than `SELECT * FROM
/// view`: a derived table currently reports every column as BINARY, which
/// would lose the collations the trigger images must carry.
pub(in crate::exec) fn view_column_meta(pager: &mut Pager, view: &str) -> Result<ViewColumnMeta> {
    let entries = schema::load(pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(view))
        .ok_or_else(|| Error::TableNotFound(view.to_owned()))?;
    let sql = entry
        .sql
        .as_deref()
        .ok_or(Error::InvalidDatabase("view without SQL"))?;
    let definition = parser::parse_view_def(sql)?;
    let output = match *definition.select {
        Query::Select(mut select) => {
            select.limit = Some(Expr::Literal(Literal::Integer(0)));
            execute_select_scalar(pager, &select, None)?
        }
        Query::Compound(mut compound) => {
            compound.limit = Some(Expr::Literal(Literal::Integer(0)));
            compound.offset = None;
            let (result, columns) = execute_compound_output(pager, &compound, None)?;
            SelectOutput { result, columns }
        }
    };
    let mut columns = output.result.columns.clone();
    if !definition.columns.is_empty() {
        columns.clone_from(&definition.columns);
    }
    Ok((
        columns,
        output
            .columns
            .iter()
            .map(|meta| meta.collation.unwrap_or_default())
            .collect(),
        output
            .columns
            .iter()
            .map(|meta| meta.affinity.unwrap_or_default())
            .collect(),
        output
            .columns
            .iter()
            .map(|meta| meta.type_name.clone())
            .collect(),
    ))
}

/// A view's output column names and declared types, as `PRAGMA table_info`
/// reports them.
pub(in crate::exec) fn view_column_details(
    pager: &mut Pager,
    view: &str,
) -> Result<(Vec<String>, Vec<String>)> {
    let output = execute_select_output(pager, &view_select(view, None, true), None)?;
    Ok((
        output.result.columns,
        output
            .columns
            .into_iter()
            .map(|meta| meta.type_name)
            .collect(),
    ))
}

/// Record field position -> declared column index.
pub(in crate::exec) fn stored_layout(def: &TableDef) -> Vec<usize> {
    if def.without_rowid {
        without_rowid_layout(def)
    } else {
        def.stored_columns()
    }
}

/// Encodes the stored columns of a row, dropping virtual generated columns.
pub(in crate::exec) fn encode_stored(
    def: &TableDef,
    values: &[Value],
    encoding: TextEncoding,
) -> Vec<u8> {
    let record: Vec<Value> = stored_layout(def)
        .iter()
        .map(|&column| values.get(column).cloned().unwrap_or(Value::Null))
        .collect();
    record::encode_with(&record, encoding)
}

/// Rebuilds a full row (all declared columns) from a stored record.
pub(in crate::exec) fn decode_row(
    def: &TableDef,
    fields: &[Value],
    rowid: Option<i64>,
) -> Result<Vec<Value>> {
    let layout = stored_layout(def);
    let mut values = vec![Value::Null; def.columns.len()];
    let mut seen = vec![false; def.columns.len()];
    for (position, field) in fields.iter().enumerate() {
        let Some(&column) = layout.get(position) else {
            break;
        };
        // A repeated primary key column keeps its first occurrence.
        if !seen[column] {
            values[column] = field.clone();
            seen[column] = true;
        }
    }
    let affinities = column_affinities(def);
    for &column in layout.iter().skip(fields.len()) {
        if let Some((_, expr)) = def.defaults.iter().find(|(target, _)| *target == column) {
            values[column] = eval_constant(expr)?.apply_affinity(affinities[column]);
        }
    }
    if let Some(rowid) = rowid
        && let Some(index) = def.columns.iter().position(|column| column.rowid_alias)
    {
        values[index] = Value::Integer(rowid);
    }
    // SQLite stores integral reals as integers and restores them for
    // REAL-affinity columns on read.
    for (index, affinity) in affinities.iter().enumerate() {
        if *affinity == Affinity::Real
            && let Value::Integer(integer) = values[index]
        {
            values[index] = Value::Real(integer as f64);
        }
    }
    compute_generated(def, &mut values, rowid, true)?;
    Ok(values)
}

/// Reusable scratch for projected row decode, avoiding per-row allocations.
pub(in crate::exec) struct ProjectedDecodeScratch {
    layout: Vec<usize>,
    affinities: Vec<Affinity>,
    targets: Vec<record::FieldTarget>,
    ncols: usize,
}

impl ProjectedDecodeScratch {
    pub(in crate::exec) fn new(def: &TableDef, needed: &[bool]) -> Self {
        let layout = stored_layout(def);
        let affinities = column_affinities(def);
        let mut targets = Vec::new();
        let mut seen_col = vec![false; def.columns.len()];
        for (position, &column) in layout.iter().enumerate() {
            if seen_col[column] {
                continue;
            }
            seen_col[column] = true;
            if needed.get(column).copied().unwrap_or(true) {
                targets.push(record::FieldTarget {
                    field: position,
                    out: column,
                });
            }
        }
        Self {
            layout,
            affinities,
            targets,
            ncols: def.columns.len(),
        }
    }

    /// Decodes into `out`, which must be pre-filled with NULLs and have one
    /// slot per declared column.
    pub(in crate::exec) fn decode_row_projected_into(
        &self,
        def: &TableDef,
        payload: &[u8],
        encoding: TextEncoding,
        rowid: Option<i64>,
        needed: &[bool],
        out: &mut [Value],
    ) -> Result<()> {
        debug_assert_eq!(out.len(), self.ncols);
        record::decode_projected_with(payload, &self.targets, out, encoding)?;

        // Defaults for missing trailing stored columns (only if needed).
        if def
            .defaults
            .iter()
            .any(|(target, _)| needed.get(*target).copied().unwrap_or(true))
        {
            let field_count = record::field_count(payload)?;
            for &column in self.layout.iter().skip(field_count) {
                if !needed.get(column).copied().unwrap_or(true) {
                    continue;
                }
                if let Some((_, expr)) =
                    def.defaults.iter().find(|(target, _)| *target == column)
                {
                    out[column] =
                        eval_constant(expr)?.apply_affinity(self.affinities[column]);
                }
            }
        }
        if let Some(rowid) = rowid
            && let Some(index) = def.columns.iter().position(|column| column.rowid_alias)
            && needed.get(index).copied().unwrap_or(true)
        {
            out[index] = Value::Integer(rowid);
        }
        for (index, affinity) in self.affinities.iter().enumerate() {
            if !needed.get(index).copied().unwrap_or(true) {
                continue;
            }
            if *affinity == Affinity::Real
                && let Value::Integer(integer) = &out[index]
            {
                out[index] = Value::Real(*integer as f64);
            }
        }
        // No generated columns by caller contract.
        Ok(())
    }
}

/// Like [`decode_row`] but decodes only stored columns marked in `needed`.
///
/// `needed` has one entry per declared column. Unneeded columns are left as
/// NULL. This is only safe when the caller has proven unneeded columns are
/// never read; callers must fall back to [`decode_row`] for generated columns
/// or when projection is not provably safe.
pub(in crate::exec) fn decode_row_projected(
    def: &TableDef,
    payload: &[u8],
    encoding: TextEncoding,
    rowid: Option<i64>,
    needed: &[bool],
) -> Result<Vec<Value>> {
    let scratch = ProjectedDecodeScratch::new(def, needed);
    let mut values = vec![Value::Null; def.columns.len()];
    scratch.decode_row_projected_into(def, payload, encoding, rowid, needed, &mut values)?;
    Ok(values)
}

/// Computes generated columns in dependency order.
///
/// With `virtual_only`, stored generated columns are left as read from the
/// record; otherwise every generated column is (re)computed, as on a write.
pub(in crate::exec) fn compute_generated(
    def: &TableDef,
    values: &mut [Value],
    rowid: Option<i64>,
    virtual_only: bool,
) -> Result<()> {
    if !def.columns.iter().any(|column| column.generated.is_some()) {
        return Ok(());
    }
    let order = def
        .generated_order()
        .map_err(|column| Error::Message(format!("generated column loop on \"{column}\"")))?;
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations_known(def)?;
    let affinities = column_affinities(def);
    let alias = def.columns.iter().position(|column| column.rowid_alias);
    let saved_alias = alias.and_then(|index| values.get(index).cloned());
    if let (Some(index), Some(rowid)) = (alias, rowid)
        && values[index].is_null()
    {
        values[index] = Value::Integer(rowid);
    }
    for index in order {
        if virtual_only && !def.is_virtual(index) {
            continue;
        }
        let Some(generated) = def.columns[index].generated.as_ref() else {
            continue;
        };
        let value = {
            let _context = eval::functions::date::generated_column();
            let scope = [TableRow {
                name: "",
                columns: &columns,
                values,
                collations: &collations,
                affinities: &affinities,
                rowid,
                hidden: &[],
                has_rowid: false,
                merged: Vec::new(),
                aux: None,
            }];
            eval::eval(&generated.expr, &RowContext::new(&scope))?
        };
        values[index] = value.apply_affinity(affinities[index]);
    }
    if let (Some(index), Some(value)) = (alias, saved_alias) {
        values[index] = value;
    }
    Ok(())
}

/// Enforces `STRICT` column datatypes on one row.
pub(in crate::exec) fn check_strict_types(
    table: &str,
    def: &TableDef,
    values: &[Value],
) -> Result<()> {
    if !def.strict {
        return Ok(());
    }
    for (index, column) in def.columns.iter().enumerate() {
        let value = values.get(index).unwrap_or(&Value::Null);
        if value.is_null() {
            continue;
        }
        let Some(type_name) = column.type_name.as_deref() else {
            continue;
        };
        let declared = type_name.to_ascii_uppercase();
        let accepted = match declared.as_str() {
            "INT" | "INTEGER" => matches!(value, Value::Integer(_)),
            "REAL" => matches!(value, Value::Real(_)),
            "TEXT" => matches!(value, Value::Text(_)),
            "BLOB" => matches!(value, Value::Blob(_)),
            _ => true,
        };
        if !accepted {
            return Err(Error::Message(format!(
                "cannot store {} value in {} column {}.{}",
                storage_class(value),
                declared,
                table,
                column.name
            )));
        }
    }
    Ok(())
}

/// Storage class name used by `STRICT` table errors.
pub(in crate::exec) fn storage_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "NULL",
        Value::Integer(_) => "INT",
        Value::Real(_) => "REAL",
        Value::Text(_) => "TEXT",
        Value::Blob(_) => "BLOB",
    }
}

/// Column values before an INSERT fills them: declared defaults or NULL.
pub(in crate::exec) fn default_values(def: &TableDef) -> Result<Vec<Value>> {
    let mut values = vec![Value::Null; def.columns.len()];
    for (index, expr) in &def.defaults {
        if let Some(slot) = values.get_mut(*index) {
            *slot = eval_constant(expr)?;
        }
    }
    Ok(values)
}

/// Applies the REPLACE rule for NOT NULL: a NULL in a column that has a
/// default becomes that default. Returns whether any value changed.
pub(in crate::exec) fn apply_replace_defaults(
    def: &TableDef,
    values: &mut [Value],
    alias_index: Option<usize>,
) -> Result<bool> {
    let affinities = column_affinities(def);
    let mut changed = false;
    for &index in &def.not_null {
        if Some(index) == alias_index || !values.get(index).is_none_or(Value::is_null) {
            continue;
        }
        let Some((_, expr)) = def.defaults.iter().find(|(target, _)| *target == index) else {
            continue;
        };
        values[index] = eval_constant(expr)?.apply_affinity(affinities[index]);
        changed = true;
    }
    Ok(changed)
}

/// Enforces NOT NULL and CHECK constraints for one row.
#[allow(clippy::float_cmp)]
pub(in crate::exec) fn check_constraints(
    table: &str,
    def: &TableDef,
    values: &[Value],
    rowid: Option<i64>,
) -> Result<()> {
    for &index in &def.not_null {
        let column = &def.columns[index];
        if !column.rowid_alias && values.get(index).is_none_or(Value::is_null) {
            return Err(Error::Constraint(format!(
                "NOT NULL constraint failed: {table}.{}",
                column.name
            )));
        }
    }
    if def.checks.is_empty() {
        return Ok(());
    }

    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let affinities = column_affinities(def);
    let collations = column_collations_known(def)?;
    let scope = [TableRow {
        name: table,
        columns: &columns,
        values,
        collations: &collations,
        affinities: &affinities,
        rowid,
        hidden: &[],
        has_rowid: false,
        merged: Vec::new(),
        aux: None,
    }];
    let context = RowContext::new(&scope);
    for check in &def.checks {
        let checked = {
            let _date_context = eval::functions::date::check_constraint();
            eval::eval(check, &context)?
        };
        let failed = match checked {
            Value::Integer(value) => value == 0,
            Value::Real(value) => value == 0.0,
            _ => false,
        };
        if failed {
            return Err(Error::Constraint(format!("CHECK constraint failed: {check}")));
        }
    }
    Ok(())
}

pub(in crate::exec) fn max_rowid(pager: &mut Pager, root: u32) -> Result<i64> {
    Ok(btree::max_rowid(pager, root)?.unwrap_or(0))
}

pub(in crate::exec) fn load_table_for_write(
    pager: &mut Pager,
    name: &str,
) -> Result<(u32, Rc<TableDef>, String)> {
    // `sqlite_sequence` is a normal table for user statements; internal
    // maintenance bypasses this path.
    if name.to_ascii_lowercase().starts_with("sqlite_")
        && !name.eq_ignore_ascii_case(sequence::TABLE)
    {
        return Err(Error::Unsupported("system tables"));
    }
    let entries = schema::load(pager)?;
    if entries
        .iter()
        .any(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(name))
    {
        return Err(Error::Message(format!(
            "cannot modify {name} because it is a view"
        )));
    }
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| Error::TableNotFound(name.to_owned()))?;
    let def = pager
        .table_def(&entry.name)?
        .ok_or(Error::Unsupported("virtual tables"))?;
    if def.without_rowid {
        // The b-tree orders by the primary key, so DESC or non-BINARY key
        // columns would be written in the wrong order.
        validate_without_rowid_primary_key(&entry.name, &def)?;
    }
    Ok((entry.root_page, def, entry.name.clone()))
}

/// Loads every row with the rowid alias column filled in from the rowid.
pub(in crate::exec) fn load_rows_with_alias(
    pager: &mut Pager,
    root: u32,
    def: &TableDef,
) -> Result<AliasedRows> {
    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let mut rows = Vec::new();
    for (rowid, fields) in table::scan(pager, root)? {
        rows.push((rowid, decode_row(def, &fields, Some(rowid))?));
    }
    Ok((columns, rows))
}

/// Fetches one row by rowid, filling in the rowid alias column like
/// [`load_rows_with_alias`]. Returns `None` when the row is gone.
pub(in crate::exec) fn lookup_aliased(
    pager: &mut Pager,
    root: u32,
    _columns: &[String],
    _alias_index: Option<usize>,
    rowid: i64,
    def: &TableDef,
) -> Result<Option<Vec<Value>>> {
    let Some(fields) = table::lookup(pager, root, rowid)? else {
        return Ok(None);
    };
    Ok(Some(decode_row(def, &fields, Some(rowid))?))
}

/// Commits unless an explicit transaction is open.
pub(in crate::exec) fn finish(pager: &mut Pager) -> Result<()> {
    if pager.in_transaction() {
        Ok(())
    } else {
        pager.commit()
    }
}
