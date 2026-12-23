#[allow(clippy::wildcard_imports)]
use super::*;

use crate::exec::alter;
pub(in crate::exec) fn execute_alter_table(
    pager: &mut Pager,
    alter_table: &AlterTable,
) -> Result<()> {
    ensure_writable_schema(pager, alter_table.schema.as_deref())?;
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
        return Err(Error::TableNotFound(alter_table.table.clone()));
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
                new_sql = Some(alter::rename_table_in_table(sql, &renamed)?);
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
                new_sql = Some(alter::rename_table_in_table(sql, new)?);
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
                alter::validate_trigger_columns(sql, &name)?;
                new_sql = Some(alter::rename_table_in_view_trigger(sql, &old, new, &name)?);
            }
        } else if kind == "view"
            && let Some(sql) = &sql
        {
            new_sql = Some(alter::rename_table_in_view_trigger(sql, &old, new, &name)?);
        } else if kind == "table"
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

/// Whether an expression is a constant SQLite can evaluate for a default.
pub(in crate::exec) fn is_constant_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::TriggerValue { .. } => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => is_constant_expr(expr),
        Expr::Binary { left, right, .. } => is_constant_expr(left) && is_constant_expr(right),
        Expr::Between {
            expr, low, high, ..
        } => is_constant_expr(expr) && is_constant_expr(low) && is_constant_expr(high),
        Expr::InList { expr, list, .. } => {
            is_constant_expr(expr) && list.iter().all(is_constant_expr)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            is_constant_expr(expr)
                && is_constant_expr(pattern)
                && escape.as_deref().is_none_or(is_constant_expr)
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_none_or(is_constant_expr)
                && whens
                    .iter()
                    .all(|(when, then)| is_constant_expr(when) && is_constant_expr(then))
                && else_expr.as_deref().is_none_or(is_constant_expr)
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

    let has_rows = if def.without_rowid {
        !load_without_rowid_rows(pager, entry.root_page, def)?
            .1
            .is_empty()
    } else {
        !table::scan(pager, entry.root_page)?.is_empty()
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
        && added.not_null.contains(&index)
        && default_value.as_ref().is_none_or(Value::is_null)
    {
        return Err(Error::Message(
            "Cannot add a NOT NULL column with default value NULL".to_owned(),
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
        let combined_affinities = column_affinities(&combined);
        let new_value = default_value
            .clone()
            .unwrap_or(Value::Null)
            .apply_affinity(combined_affinities[index]);
        if def.without_rowid {
            for mut values in load_without_rowid_rows(pager, entry.root_page, def)?.1 {
                values.push(new_value.clone());
                check_constraints(&entry.name, &combined, &values, None)?;
            }
        } else {
            for (rowid, fields) in table::scan(pager, entry.root_page)? {
                let mut values = decode_row(def, &fields, Some(rowid))?;
                values.push(new_value.clone());
                check_constraints(&entry.name, &combined, &values, Some(rowid))?;
            }
        }
    }

    let new_sql = alter::add_column(sql, definition)?;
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
    if def.columns[index].rowid_alias {
        return Err(Error::Message(format!(
            "cannot rename from rowid alias: {old}"
        )));
    }
    if rowid_shadow_name(new) {
        return Err(Error::Message(format!(
            "cannot rename to rowid alias: {new}"
        )));
    }
    if def
        .columns
        .iter()
        .enumerate()
        .any(|(other, column)| other != index && column.name.eq_ignore_ascii_case(new))
    {
        return Err(Error::Message(format!("duplicate column name: {new}")));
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
    let new_sql = alter::drop_column(sql, column)?;

    match parser::parse_table_def(&new_sql) {
        Err(Error::NoSuchColumn(missing)) => {
            return Err(Error::Message(format!(
                "error in table {} after drop column: no such column: {missing}",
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
                .any(|check| expr_mentions_column(check, column))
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
            && create
                .columns
                .iter()
                .any(|term| term.name.eq_ignore_ascii_case(column))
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
            && alter::references_identifier(object_sql, column, &existing.name)
        {
            return Err(Error::Message(format!(
                "error in {} {} after drop column: no such column: {column}",
                existing.kind, existing.name
            )));
        }
    }

    let rewritten_def = parser::parse_table_def(&new_sql).ok();
    let encoding = pager.header().text_encoding;
    if def.without_rowid {
        let mut rewritten_rows = Vec::new();
        for mut values in load_without_rowid_rows(pager, entry.root_page, def)?.1 {
            if index < values.len() {
                values.remove(index);
            }
            rewritten_rows.push(values);
        }
        free::free_children(pager, entry.root_page)?;
        let key_def = rewritten_def.as_ref().unwrap_or(def);
        let key_info = without_rowid_key_info(key_def, encoding)?;
        let mut writer = BtreeWriter::index_with_key_info(pager, entry.root_page, key_info);
        writer.reset()?;
        for values in rewritten_rows {
            let payload = match &rewritten_def {
                Some(new_def) => encode_stored(new_def, &values, encoding),
                None => record::encode_with(&values, encoding),
            };
            writer.insert_entry(&payload)?;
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
