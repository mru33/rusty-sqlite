#[allow(clippy::wildcard_imports)]
use super::*;

use crate::exec::alter;
pub(in crate::exec) fn execute_alter_table(
    pager: &mut Pager,
    alter_table: &AlterTable,
) -> Result<()> {
    ensure_writable_schema(pager, alter_table.schema.as_deref())?;
    if alter_table.table.eq_ignore_ascii_case("sqlite_master")
        || alter_table.table.eq_ignore_ascii_case("sqlite_schema")
    {
        return Err(Error::Message(
            "table sqlite_master may not be altered".to_owned(),
        ));
    }
    let entries = schema::load(pager)?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&alter_table.table))
        .cloned()
    else {
        if entries.iter().any(|entry| {
            entry.kind == "view" && entry.name.eq_ignore_ascii_case(&alter_table.table)
        }) {
            return Err(match &alter_table.action {
                AlterTableAction::RenameTo(_) => {
                    Error::Message(format!("view {} may not be altered", alter_table.table))
                }
                AlterTableAction::AddColumn(_) => {
                    Error::Message("Cannot add a column to a view".to_owned())
                }
                AlterTableAction::DropColumn(_) => Error::Message(format!(
                    "cannot drop column from view \"{}\"",
                    alter_table.table
                )),
                AlterTableAction::RenameColumn { .. } => Error::Message(format!(
                    "cannot rename columns of view \"{}\"",
                    alter_table.table
                )),
            });
        }
        return Err(Error::TableNotFound(qualified_name(
            alter_table.schema.as_deref(),
            &alter_table.table,
        )));
    };
    if entry.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Message(format!(
            "table {} may not be altered",
            entry.name
        )));
    }
    if let Some(sql) = entry
        .sql
        .as_deref()
        .filter(|sql| schema::is_create_virtual_table(sql))
    {
        return match &alter_table.action {
            AlterTableAction::RenameTo(new) => alter_rename_virtual_table(pager, &entry, sql, new),
            _ => Err(Error::Unsupported("this ALTER TABLE on a virtual table")),
        };
    }
    let def = pager
        .table_def(&entry.name)?
        .ok_or(Error::Unsupported("virtual tables"))?;
    match &alter_table.action {
        AlterTableAction::RenameTo(new) => alter_rename_table(pager, &entry, new),
        AlterTableAction::AddColumn(definition) => {
            alter_add_column(pager, &entry, &def, definition)
        }
        AlterTableAction::DropColumn(column) => alter_drop_column(pager, &entry, &def, column),
        AlterTableAction::RenameColumn {
            old,
            new,
            new_quoted,
        } => alter_rename_column(pager, &entry, &def, old, new, *new_quoted),
    }
}

/// Renames a virtual table, its shadow tables and its module instance.
fn alter_rename_virtual_table(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    sql: &str,
    new: &str,
) -> Result<()> {
    let entries = schema::load(pager)?;
    if new.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {new}"
        )));
    }
    if entries
        .iter()
        .any(|existing| existing.kind != "trigger" && existing.name.eq_ignore_ascii_case(new))
    {
        return Err(Error::Message(format!(
            "there is already another table or index with this name: {new}"
        )));
    }
    let old = entry.name.clone();
    let shadows = super::vtab::shadow_names(sql, &old);
    let renamed_sql = rename_virtual_table_name(sql, &old, new)?;
    rewrite_schema_rows(pager, |values| {
        let kind = schema_text(values, 0)?;
        let name = schema_text(values, 1)?;
        let table_name = schema_text(values, 2)?;
        let stored = schema_sql(values);
        let mut new_name = name.clone();
        let mut new_table_name = table_name.clone();
        let mut new_sql = stored.clone();
        if kind == "table" && name.eq_ignore_ascii_case(&old) {
            new.clone_into(&mut new_name);
            new.clone_into(&mut new_table_name);
            new_sql = Some(renamed_sql.clone());
        } else if shadows
            .iter()
            .any(|shadow| name.eq_ignore_ascii_case(shadow))
        {
            let renamed = rename_shadow(&name, &old, new);
            if let Some(sql) = &stored {
                new_sql = Some(rename_table_in_table(sql, &renamed)?);
            }
            new_table_name.clone_from(&renamed);
            new_name = renamed;
        } else if matches!(kind.as_str(), "index" | "trigger")
            && (table_name.eq_ignore_ascii_case(&old)
                || shadows
                    .iter()
                    .any(|shadow| table_name.eq_ignore_ascii_case(shadow)))
        {
            let renamed_table = rename_shadow(&table_name, &old, new);
            if kind == "index" {
                new_name = rename_autoindex(&name, &table_name, &renamed_table);
                if let Some(sql) = &stored {
                    new_sql = Some(alter::rename_table_in_index(
                        sql,
                        &table_name,
                        &renamed_table,
                    )?);
                }
            } else if let Some(sql) = &stored {
                new_sql = Some(alter::rename_table_in_view_trigger(
                    sql,
                    &table_name,
                    &renamed_table,
                    &name,
                )?);
            }
            new_table_name = renamed_table;
        }
        set_schema_text(values, 1, new_name);
        set_schema_text(values, 2, new_table_name);
        if let Some(sql) = new_sql {
            set_schema_text(values, 4, sql);
        }
        Ok(())
    })?;
    pager.rename_virtual_table(&old, new)?;
    pager.bump_schema_cookie();
    finish(pager)
}

/// Renames the table in stored `CREATE TABLE` SQL, accepting the
/// single-quoted table-name form SQLite uses for shadow tables.
fn rename_table_in_table(sql: &str, new: &str) -> Result<String> {
    let sql = quote_single_quoted_table_name(sql)?;
    alter::rename_table_in_table(&sql, new)
}

/// Rewrites a single-quoted table name as a double-quoted identifier so the
/// shared ALTER helpers can recognize it. The rename replaces that token
/// anyway, so the stored SQL keeps its original text everywhere else.
fn quote_single_quoted_table_name(sql: &str) -> Result<String> {
    use crate::sql::lexer::{self, Punct, TokenKind};
    let tokens = lexer::tokenize(sql)?;
    let Some(open) = tokens
        .iter()
        .position(|token| matches!(token.kind, TokenKind::Punct(Punct::LParen)))
    else {
        return Ok(sql.to_owned());
    };
    let Some(position) = (0..open)
        .rev()
        .find(|&index| matches!(tokens[index].kind, TokenKind::String(_)))
    else {
        return Ok(sql.to_owned());
    };
    let TokenKind::String(name) = &tokens[position].kind else {
        unreachable!("position found a string token");
    };
    let mut out = String::with_capacity(sql.len());
    out.push_str(&sql[..tokens[position].start]);
    out.push_str(&alter::quote_ident(name));
    out.push_str(&sql[tokens[position].end..]);
    Ok(out)
}

/// Replaces the old table-name prefix of a shadow-table name.
fn rename_shadow(name: &str, old: &str, new: &str) -> String {
    if name.len() >= old.len() && name[..old.len()].eq_ignore_ascii_case(old) {
        format!("{new}{}", &name[old.len()..])
    } else {
        name.to_owned()
    }
}

/// Rewrites the table name in a stored `CREATE VIRTUAL TABLE` statement.
fn rename_virtual_table_name(sql: &str, old: &str, new: &str) -> Result<String> {
    let tokens = crate::sql::lexer::tokenize(sql)?;
    let table = tokens
        .iter()
        .position(|token| {
            matches!(
                token.kind,
                crate::sql::lexer::TokenKind::Keyword(crate::sql::lexer::Keyword::Table)
            )
        })
        .ok_or_else(|| Error::Message("malformed CREATE VIRTUAL TABLE".to_owned()))?;
    let position = (table + 1..tokens.len())
        .find(|&index| match &tokens[index].kind {
            crate::sql::lexer::TokenKind::Ident(name) => name.eq_ignore_ascii_case(old),
            _ => false,
        })
        .ok_or_else(|| Error::Message("malformed CREATE VIRTUAL TABLE".to_owned()))?;
    let token = &tokens[position];
    let mut out = sql.to_owned();
    out.replace_range(token.start..token.end, &alter::quote_ident(new));
    Ok(out)
}

/// Reparses every trigger against the current schema.
///
/// SQLite reparses dependent objects after a `RENAME`/`DROP COLUMN` edit and
/// aborts with `error in <kind> <name>: ...` when one no longer resolves.
pub(in crate::exec) fn validate_schema_objects(pager: &mut Pager) -> Result<()> {
    let entries = schema::load(pager)?;
    for entry in entries.iter() {
        if entry.kind == "trigger"
            && let Some(sql) = &entry.sql
        {
            alter::validate_trigger_columns(sql, &entry.name)?;
        }
    }
    Ok(())
}

/// Rebuilds `sqlite_schema` after transforming its rows.
pub(in crate::exec) fn rewrite_schema_rows<F>(pager: &mut Pager, mut transform: F) -> Result<()>
where
    F: FnMut(&mut Vec<Value>) -> Result<()>,
{
    let mut rows = table::scan(pager, 1)?;
    for (_, values) in &mut rows {
        transform(values)?;
    }
    free::free_children(pager, 1)?;
    let encoding = pager.header().text_encoding;
    let mut writer = BtreeWriter::table(pager, 1);
    writer.reset()?;
    for (rowid, values) in rows {
        writer.insert_row(rowid, &record::encode_with(&values, encoding))?;
    }
    Ok(())
}

pub(in crate::exec) fn set_schema_text(values: &mut [Value], index: usize, text: String) {
    if let Some(slot) = values.get_mut(index) {
        *slot = Value::Text(text);
    }
}

pub(in crate::exec) fn schema_sql(values: &[Value]) -> Option<String> {
    match values.get(4) {
        Some(Value::Text(sql)) => Some(sql.clone()),
        _ => None,
    }
}

pub(in crate::exec) fn rename_autoindex(name: &str, old: &str, new: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let prefix = "sqlite_autoindex_";
    if !lower.starts_with(prefix) {
        return name.to_owned();
    }
    let rest = &name[prefix.len()..];
    if let Some((table, suffix)) = rest.rsplit_once('_')
        && table.eq_ignore_ascii_case(old)
    {
        return format!("sqlite_autoindex_{new}_{suffix}");
    }
    name.to_owned()
}

pub(in crate::exec) fn alter_rename_table(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    new: &str,
) -> Result<()> {
    let entries = schema::load(pager)?;
    if new.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {new}"
        )));
    }
    if entries.iter().any(|existing| {
        // Triggers live in their own namespace: a trigger named like the new
        // table does not conflict. Tables, indexes and views do.
        existing.kind != "trigger" && existing.name.eq_ignore_ascii_case(new)
    }) {
        return Err(Error::Message(format!(
            "there is already another table or index with this name: {new}"
        )));
    }
    let legacy = pager.settings().legacy_alter_table;
    if !legacy {
        validate_schema_objects(pager)?;
    }
    let old = entry.name.clone();
    rewrite_schema_rows(pager, |values| {
        let kind = schema_text(values, 0)?;
        let name = schema_text(values, 1)?;
        let table_name = schema_text(values, 2)?;
        let sql = schema_sql(values);
        let mut new_name = name.clone();
        let mut new_table_name = table_name.clone();
        let mut new_sql = sql.clone();
        if kind == "table" && name.eq_ignore_ascii_case(&old) {
            new.clone_into(&mut new_name);
            new.clone_into(&mut new_table_name);
            if let Some(sql) = &sql {
                new_sql = Some(rename_table_in_table(sql, new)?);
            }
        } else if kind == "index" && table_name.eq_ignore_ascii_case(&old) {
            new.clone_into(&mut new_table_name);
            new_name = rename_autoindex(&name, &old, new);
            if let Some(sql) = &sql {
                new_sql = Some(alter::rename_table_in_index(sql, &old, new)?);
            }
        } else if kind == "trigger" {
            if table_name.eq_ignore_ascii_case(&old) {
                new.clone_into(&mut new_table_name);
            }
            if let Some(sql) = &sql {
                if !legacy {
                    alter::validate_trigger_columns(sql, &name)?;
                }
                new_sql = Some(if legacy {
                    alter::rename_table_in_trigger_on(sql, &old, new, &name)?
                } else {
                    alter::rename_table_in_view_trigger(sql, &old, new, &name)?
                });
            }
        } else if kind == "view"
            && !legacy
            && let Some(sql) = &sql
        {
            new_sql = Some(alter::rename_table_in_view_trigger(sql, &old, new, &name)?);
        } else if kind == "table"
            && !legacy
            && let Some(sql) = &sql
        {
            new_sql = Some(alter::rename_table_references(sql, &old, new)?);
        }
        set_schema_text(values, 1, new_name);
        set_schema_text(values, 2, new_table_name);
        if let Some(sql) = new_sql {
            set_schema_text(values, 4, sql);
        }
        Ok(())
    })?;
    sequence::rename_rows_for(pager, &old, new)?;
    pager.bump_schema_cookie();
    finish(pager)
}

/// Whether an expression is a constant SQLite can evaluate for an `ADD
/// COLUMN` default.
///
/// SQLite converts the default with `sqlite3ValueFromExpr`, which understands
/// literals, signed literals, parenthesized literals and casts of literals, but
/// not general constant expressions such as `1+2` or `abs(-3)`.
pub(in crate::exec) fn is_constant_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::TriggerValue { .. } => true,
        Expr::Unary { expr, .. } | Expr::Parenthesized(expr) | Expr::Cast { expr, .. } => {
            is_constant_expr(expr)
        }
        _ => false,
    }
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn alter_add_column(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
    definition: &str,
) -> Result<()> {
    let sql = entry
        .sql
        .as_deref()
        .ok_or(Error::Unsupported("ALTER TABLE without stored SQL"))?;
    let mut synthetic = String::from("CREATE TABLE x(");
    for (position, column) in def.columns.iter().enumerate() {
        if position > 0 {
            synthetic.push(',');
        }
        synthetic.push_str(&alter::quote_ident(&column.name));
    }
    if !def.columns.is_empty() {
        synthetic.push(',');
    }
    synthetic.push_str(definition);
    synthetic.push(')');
    let added = match parser::parse_table_def(&synthetic) {
        Ok(added) => added,
        Err(err) => {
            let message = err.to_string();
            let schema_level = matches!(err, Error::NoSuchColumn(_))
                || [
                    "non-deterministic functions prohibited",
                    "subqueries prohibited",
                    "misuse of aggregate function",
                    "misuse of window function",
                    "parameters prohibited",
                    "the \".\" operator prohibited",
                    "generated column loop",
                ]
                .iter()
                .any(|prefix| message.starts_with(prefix));
            if schema_level {
                return Err(Error::Message(format!(
                    "error in table {} after add column: {message}",
                    entry.name
                )));
            }
            return Err(err);
        }
    };
    let index = def.columns.len();
    if added.columns.len() != index + 1 {
        return Err(Error::Message("near \",\": syntax error".to_owned()));
    }
    let Some(new_column) = added.columns.get(index) else {
        return Err(Error::Message("expected a column definition".to_owned()));
    };
    if def
        .columns
        .iter()
        .any(|column| column.name.eq_ignore_ascii_case(&new_column.name))
    {
        return Err(Error::Message(format!(
            "duplicate column name: {}",
            new_column.name
        )));
    }
    resolve_collation(pager, new_column.collation.as_deref())?;
    if def.strict {
        match new_column.type_name.as_deref() {
            None => {
                return Err(Error::Message(format!(
                    "error in table {} after add column: missing datatype for {}.{}",
                    entry.name, entry.name, new_column.name
                )));
            }
            Some(type_name) if !parser::strict_type_name(type_name) => {
                return Err(Error::Message(format!(
                    "error in table {} after add column: unknown datatype for {}.{}: \"{type_name}\"",
                    entry.name, entry.name, new_column.name
                )));
            }
            Some(_) => {}
        }
    }
    if !added.primary_key.is_empty()
        || new_column.rowid_alias
        || added
            .auto_indexes
            .iter()
            .any(|auto| auto.origin == IndexOrigin::PrimaryKey)
    {
        return Err(Error::Message("Cannot add a PRIMARY KEY column".to_owned()));
    }
    if added
        .auto_indexes
        .iter()
        .any(|auto| auto.origin == IndexOrigin::Unique)
    {
        return Err(Error::Message("Cannot add a UNIQUE column".to_owned()));
    }
    if !def.without_rowid && rowid_shadow_name(&new_column.name) {
        return Err(Error::Message(format!(
            "cannot add rowid alias: {}",
            new_column.name
        )));
    }

    let without_rowid_rows = if def.without_rowid {
        Some(load_without_rowid_rows(pager, entry.root_page, def)?.1)
    } else {
        None
    };
    let has_rows = match &without_rowid_rows {
        Some(rows) => !rows.is_empty(),
        None => !table::scan(pager, entry.root_page)?.is_empty(),
    };
    if has_rows
        && matches!(
            new_column.generated,
            Some(GeneratedColumn {
                kind: GeneratedKind::Stored,
                ..
            })
        )
    {
        return Err(Error::Message("cannot add a STORED column".to_owned()));
    }
    let default_expr = added
        .defaults
        .iter()
        .find(|(column, _)| *column == index)
        .map(|(_, expr)| expr);
    if !has_rows
        && let Some(expr) = default_expr
        && !matches!(expr, Expr::Column { .. })
    {
        let mut references = Vec::new();
        expr_column_refs(expr, &mut references);
        if !references.is_empty() {
            return Err(Error::Message(format!(
                "default value of column [{}] is not constant",
                new_column.name
            )));
        }
    }
    if has_rows
        && let Some(expr) = default_expr
        && !is_constant_expr(expr)
    {
        return Err(Error::Message(
            "Cannot add a column with non-constant default".to_owned(),
        ));
    }
    let default_value = default_expr.map(eval_constant).transpose()?;
    if has_rows
        && new_column.generated.is_none()
        && added.not_null.contains(&index)
        && default_value.as_ref().is_none_or(Value::is_null)
    {
        return Err(Error::Message(
            "Cannot add a NOT NULL column with default value NULL".to_owned(),
        ));
    }
    if has_rows
        && pager.foreign_keys()
        && !added.foreign_keys.is_empty()
        && default_value.as_ref().is_some_and(|value| !value.is_null())
    {
        return Err(Error::Message(
            "Cannot add a REFERENCES column with non-NULL default value".to_owned(),
        ));
    }

    if !added.checks.is_empty() {
        let mut combined = def.clone();
        combined.columns.push(new_column.clone());
        for (column, expr) in &added.defaults {
            combined.defaults.push((*column, expr.clone()));
        }
        for column in &added.not_null {
            combined.not_null.push(*column);
        }
        combined.checks.extend(added.checks.iter().cloned());
        for check in &added.checks {
            let mut references = Vec::new();
            expr_column_refs(&check.expr, &mut references);
            for (qualifier, name) in references {
                if let Some(qualifier) = &qualifier
                    && !qualifier.eq_ignore_ascii_case(&entry.name)
                {
                    return Err(Error::Message(format!(
                        "error in table {} after add column: no such column: {qualifier}.{name}",
                        entry.name
                    )));
                }
                if !combined
                    .columns
                    .iter()
                    .any(|column| column.name.eq_ignore_ascii_case(&name))
                    && (def.without_rowid || !rowid_shadow_name(&name))
                {
                    let shown = qualifier
                        .map_or_else(|| name.clone(), |qualifier| format!("{qualifier}.{name}"));
                    return Err(Error::Message(format!(
                        "error in table {} after add column: no such column: {shown}",
                        entry.name
                    )));
                }
            }
        }
        let combined_affinities = column_affinities(&combined);
        let new_value = default_value
            .clone()
            .unwrap_or(Value::Null)
            .apply_affinity(combined_affinities[index]);
        if let Some(rows) = &without_rowid_rows {
            for values in rows {
                let mut values = values.clone();
                values.push(new_value.clone());
                compute_generated(&combined, &mut values, None, false)?;
                check_constraints(&entry.name, &combined, &values, None)?;
            }
        } else {
            for (rowid, fields) in table::scan(pager, entry.root_page)? {
                let mut values = decode_row(def, &fields, Some(rowid))?;
                values.push(new_value.clone());
                compute_generated(&combined, &mut values, Some(rowid), false)?;
                check_constraints(&entry.name, &combined, &values, Some(rowid))?;
            }
        }
    }

    let new_sql = alter::add_column(sql, definition)?;
    if let Some(rows) = &without_rowid_rows
        && !rows.is_empty()
        && !matches!(
            new_column.generated,
            Some(GeneratedColumn {
                kind: GeneratedKind::Virtual,
                ..
            })
        )
    {
        // WITHOUT ROWID rows live in an index b-tree: a new stored column
        // changes the record, so every row is rewritten in primary-key order.
        let after = parser::parse_table_def(&new_sql)?;
        let affinity = column_affinities(&after)[index];
        let new_value = default_value
            .clone()
            .unwrap_or(Value::Null)
            .apply_affinity(affinity);
        let encoding = pager.header().text_encoding;
        let payloads: Vec<Vec<u8>> = rows
            .iter()
            .map(|values| {
                let mut values = values.clone();
                values.push(new_value.clone());
                encode_stored(&after, &values, encoding)
            })
            .collect();
        free::free_children(pager, entry.root_page)?;
        let key_info = without_rowid_key_info(&after, encoding)?;
        let mut writer = BtreeWriter::index_with_key_info(pager, entry.root_page, key_info);
        writer.reset()?;
        for payload in payloads {
            writer.append_entry(&payload)?;
        }
    }
    rewrite_schema_rows(pager, |values| {
        if schema_text(values, 0)? == "table"
            && schema_text(values, 1)?.eq_ignore_ascii_case(&entry.name)
        {
            set_schema_text(values, 4, new_sql.clone());
        }
        Ok(())
    })?;
    pager.bump_schema_cookie();
    finish(pager)
}

pub(in crate::exec) fn rowid_shadow_name(name: &str) -> bool {
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

pub(in crate::exec) fn alter_rename_column(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
    old: &str,
    new: &str,
    new_quoted: bool,
) -> Result<()> {
    let Some(index) = def
        .columns
        .iter()
        .position(|column| column.name.eq_ignore_ascii_case(old))
    else {
        return Err(Error::Message(format!("no such column: \"{old}\"")));
    };
    if rowid_shadow_name(new) {
        return Err(Error::Message(format!(
            "cannot rename to rowid alias: {new}"
        )));
    }
    validate_schema_objects(pager)?;
    if def
        .columns
        .iter()
        .enumerate()
        .any(|(other, column)| other != index && column.name.eq_ignore_ascii_case(new))
    {
        return Err(Error::Message(format!(
            "error in table {} after rename: duplicate column name: {new}",
            entry.name
        )));
    }
    let sql = entry
        .sql
        .as_deref()
        .ok_or(Error::Unsupported("ALTER TABLE without stored SQL"))?;
    let table_sql = alter::rename_column_in_table(sql, old, new, new_quoted)?;
    let column_names: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    rewrite_schema_rows(pager, |values| {
        let kind = schema_text(values, 0)?;
        let name = schema_text(values, 1)?;
        let table_name = schema_text(values, 2)?;
        if kind == "table" && name.eq_ignore_ascii_case(&entry.name) {
            set_schema_text(values, 4, table_sql.clone());
        } else if kind == "index" && table_name.eq_ignore_ascii_case(&entry.name) {
            if let Some(sql) = schema_sql(values) {
                set_schema_text(
                    values,
                    4,
                    alter::rename_column_in_index(&sql, old, new, new_quoted)?,
                );
            }
        } else if matches!(kind.as_str(), "view" | "trigger")
            && let Some(sql) = schema_sql(values)
        {
            if kind == "trigger" {
                alter::validate_trigger_columns(&sql, &name)?;
            }
            let table_aliases = alter::aliases_for_table(&sql, &kind, &entry.name);
            set_schema_text(
                values,
                4,
                alter::rename_column_in_view_trigger(
                    &sql,
                    &entry.name,
                    &column_names,
                    old,
                    new,
                    new_quoted,
                    &name,
                    &table_aliases,
                )?,
            );
        } else if kind == "table"
            && !name.eq_ignore_ascii_case(&entry.name)
            && let Some(sql) = schema_sql(values)
        {
            set_schema_text(
                values,
                4,
                alter::rename_column_in_references(&sql, &entry.name, old, new, new_quoted)?,
            );
        }
        Ok(())
    })?;
    pager.bump_schema_cookie();
    finish(pager)
}

pub(in crate::exec) fn expr_mentions_column(expr: &Expr, name: &str) -> bool {
    match expr {
        Expr::Column { name: column, .. } => column.eq_ignore_ascii_case(name),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => expr_mentions_column(expr, name),
        Expr::Binary { left, right, .. } => {
            expr_mentions_column(left, name) || expr_mentions_column(right, name)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_mentions_column(expr, name)
                || expr_mentions_column(low, name)
                || expr_mentions_column(high, name)
        }
        Expr::InList { expr, list, .. } => {
            expr_mentions_column(expr, name)
                || list.iter().any(|item| expr_mentions_column(item, name))
        }
        Expr::Function { args, .. } => args.iter().any(|arg| expr_mentions_column(arg, name)),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            expr_mentions_column(expr, name)
                || expr_mentions_column(pattern, name)
                || escape
                    .as_deref()
                    .is_some_and(|escape| expr_mentions_column(escape, name))
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref()
                .is_some_and(|base| expr_mentions_column(base, name))
                || whens.iter().any(|(when, then)| {
                    expr_mentions_column(when, name) || expr_mentions_column(then, name)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|else_expr| expr_mentions_column(else_expr, name))
        }
        _ => false,
    }
}

/// Collects the column references written in an expression.
pub(in crate::exec) fn expr_column_refs(expr: &Expr, out: &mut Vec<(Option<String>, String)>) {
    match expr {
        Expr::Column { table, name } => out.push((table.clone(), name.clone())),
        Expr::Filter { function, filter } => {
            expr_column_refs(function, out);
            expr_column_refs(filter, out);
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            expr_column_refs(expr, out);
            if let Some(args) = function_args {
                for arg in args {
                    expr_column_refs(arg, out);
                }
            }
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => expr_column_refs(expr, out),
        Expr::Binary { left, right, .. } => {
            expr_column_refs(left, out);
            expr_column_refs(right, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_column_refs(expr, out);
            expr_column_refs(low, out);
            expr_column_refs(high, out);
        }
        Expr::InList { expr, list, .. } => {
            expr_column_refs(expr, out);
            for item in list {
                expr_column_refs(item, out);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                expr_column_refs(arg, out);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            expr_column_refs(expr, out);
            expr_column_refs(pattern, out);
            if let Some(escape) = escape {
                expr_column_refs(escape, out);
            }
        }
        Expr::Row(items) => {
            for item in items {
                expr_column_refs(item, out);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                expr_column_refs(base, out);
            }
            for (when, then) in whens {
                expr_column_refs(when, out);
                expr_column_refs(then, out);
            }
            if let Some(else_expr) = else_expr {
                expr_column_refs(else_expr, out);
            }
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            expr_column_refs(function, out);
            if let Some(filter) = filter {
                expr_column_refs(filter, out);
            }
            for expr in &window.partition_by {
                expr_column_refs(expr, out);
            }
            for term in &window.order_by {
                expr_column_refs(&term.expr, out);
            }
        }
        Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::TriggerValue { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Raise { .. } => {}
    }
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn alter_drop_column(
    pager: &mut Pager,
    entry: &schema::SchemaEntry,
    def: &TableDef,
    column: &str,
) -> Result<()> {
    let Some(index) = def
        .columns
        .iter()
        .position(|candidate| candidate.name.eq_ignore_ascii_case(column))
    else {
        return Err(Error::Message(format!("no such column: \"{column}\"")));
    };
    if def.columns[index].rowid_alias {
        return Err(Error::Message(format!("cannot drop rowid alias: {column}")));
    }
    let is_primary_key = def.primary_key.iter().any(|pk| pk.column == index)
        || def.auto_indexes.iter().any(|auto| {
            auto.origin == IndexOrigin::PrimaryKey
                && auto.columns.iter().any(|pk| pk.column == index)
        });
    if is_primary_key {
        return Err(Error::Message(format!(
            "cannot drop PRIMARY KEY column: \"{column}\""
        )));
    }
    if def.columns.len() <= 1 {
        return Err(Error::Message(format!(
            "cannot drop column \"{column}\": no other columns exist"
        )));
    }
    let sql = entry
        .sql
        .as_deref()
        .ok_or(Error::Unsupported("ALTER TABLE without stored SQL"))?;
    if alter::column_has_unique(sql, column)? {
        return Err(Error::Message(format!(
            "cannot drop UNIQUE column: \"{column}\""
        )));
    }
    validate_schema_objects(pager)?;
    let new_sql = alter::drop_column(sql, column)?;

    match parser::parse_table_def(&new_sql) {
        Err(Error::NoSuchColumn(missing)) => {
            if def
                .foreign_keys
                .iter()
                .any(|fk| fk.columns.contains(&index))
            {
                return Err(Error::Message(format!(
                    "error in table {} after drop column: unknown column \"{missing}\" in foreign key definition",
                    entry.name
                )));
            }
            return Err(Error::Message(format!(
                "error in table {} after drop column: no such column: {missing}",
                entry.name
            )));
        }
        Err(Error::Message(message)) => {
            return Err(Error::Message(format!(
                "error in table {} after drop column: {message}",
                entry.name
            )));
        }
        Err(_) => {
            return Err(Error::Message(format!(
                "error in table {} after drop column",
                entry.name
            )));
        }
        Ok(rewritten) => {
            if rewritten
                .checks
                .iter()
                .any(|check| expr_mentions_column(&check.expr, column))
            {
                return Err(Error::Message(format!(
                    "error in table {} after drop column: no such column: {column}",
                    entry.name
                )));
            }
        }
    }

    let entries = schema::load(pager)?;
    for existing in entries.iter() {
        if existing.kind == "index"
            && existing.table_name.eq_ignore_ascii_case(&entry.name)
            && let Some(index_sql) = &existing.sql
            && let Ok(create) = parser::parse_index_def(index_sql)
            && (create
                .columns
                .iter()
                .any(|term| term.name.eq_ignore_ascii_case(column))
                || create
                    .filter
                    .as_ref()
                    .is_some_and(|expr| expr_mentions_column(expr, column)))
        {
            return Err(Error::Message(format!(
                "error in index {} after drop column: no such column: {column}",
                existing.name
            )));
        }
    }
    for existing in entries.iter() {
        if matches!(existing.kind.as_str(), "view" | "trigger")
            && let Some(object_sql) = &existing.sql
            && let Some(reference) =
                alter::object_references_column(object_sql, &existing.kind, &entry.name, column)
        {
            return Err(Error::Message(format!(
                "error in {} {} after drop column: no such column: {reference}",
                existing.kind, existing.name
            )));
        }
    }

    let rewritten_def = parser::parse_table_def(&new_sql).ok();
    let encoding = pager.header().text_encoding;
    if def.without_rowid {
        let Some(new_def) = rewritten_def else {
            return Err(Error::InvalidDatabase("table definition no longer parses"));
        };
        let rows = load_without_rowid_rows(pager, entry.root_page, def)?.1;
        let payloads: Vec<Vec<u8>> = rows
            .iter()
            .map(|values| {
                let mut values = values.clone();
                if index < values.len() {
                    values.remove(index);
                }
                encode_stored(&new_def, &values, encoding)
            })
            .collect();
        free::free_children(pager, entry.root_page)?;
        let key_info = without_rowid_key_info(&new_def, encoding)?;
        let mut writer = BtreeWriter::index_with_key_info(pager, entry.root_page, key_info);
        writer.reset()?;
        for payload in payloads {
            writer.append_entry(&payload)?;
        }
    } else {
        let mut rows = table::scan(pager, entry.root_page)?;
        let mut rewritten_rows = Vec::with_capacity(rows.len());
        for (rowid, fields) in rows.drain(..) {
            let mut values = decode_row(def, &fields, Some(rowid))?;
            if index < values.len() {
                values.remove(index);
            }
            rewritten_rows.push((rowid, values));
        }
        free::free_children(pager, entry.root_page)?;
        {
            let mut writer = BtreeWriter::table(pager, entry.root_page);
            writer.reset()?;
            for (rowid, values) in rewritten_rows {
                let payload = match &rewritten_def {
                    Some(new_def) => encode_stored(new_def, &values, encoding),
                    None => record::encode_with(&values, encoding),
                };
                writer.insert_row(rowid, &payload)?;
            }
        }
    }

    rewrite_schema_rows(pager, |values| {
        if schema_text(values, 0)? == "table"
            && schema_text(values, 1)?.eq_ignore_ascii_case(&entry.name)
        {
            set_schema_text(values, 4, new_sql.clone());
        }
        Ok(())
    })?;
    pager.bump_schema_cookie();
    finish(pager)
}
