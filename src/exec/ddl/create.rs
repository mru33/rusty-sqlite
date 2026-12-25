#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::{ColumnDef, CreateTableAs};

use crate::sql::lexer::{self, Keyword, TokenKind};

/// Counts `PRIMARY KEY` constraints in a stored `CREATE TABLE` statement.
///
/// The parsed definition merges them into one primary-key column list, so the
/// original tokens are the only way to tell a composite key (one constraint)
/// from two separate keys.
fn primary_key_count(sql: &str) -> usize {
    let Ok(tokens) = lexer::tokenize(sql) else {
        return 0;
    };
    tokens
        .windows(2)
        .filter(|pair| {
            matches!(pair[0].kind, TokenKind::Keyword(Keyword::Primary))
                && matches!(pair[1].kind, TokenKind::Keyword(Keyword::Key))
        })
        .count()
}

/// Checks the parts of a `CREATE TABLE` definition the parser accepts but
/// SQLite rejects: duplicate column names, unknown collations and more than
/// one primary-key constraint.
fn validate_create_table(pager: &mut Pager, create: &CreateTable) -> Result<()> {
    let mut seen: Vec<&str> = Vec::new();
    for (position, column) in create.def.columns.iter().enumerate() {
        if seen
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&column.name))
        {
            return Err(Error::Message(format!(
                "duplicate column name: {}",
                column.name
            )));
        }
        seen.push(&column.name);
        resolve_collation(pager, column.collation.as_deref())?;
        if let Some((_, expr)) = create
            .def
            .defaults
            .iter()
            .find(|(target, _)| *target == position)
        {
            // A bare identifier default is SQLite's legacy shorthand for a
            // string literal; anything else must be constant.
            if !matches!(expr, Expr::Column { .. }) {
                let mut references = Vec::new();
                expr_column_refs(expr, &mut references);
                if !references.is_empty() || !default_expr_is_constant(expr) {
                    return Err(Error::Message(format!(
                        "default value of column [{}] is not constant",
                        column.name
                    )));
                }
            }
        }
    }
    for column in &create.def.primary_key {
        resolve_collation(pager, column.collation.as_deref())?;
    }
    for auto in &create.def.auto_indexes {
        for column in &auto.columns {
            resolve_collation(pager, column.collation.as_deref())?;
        }
    }
    if primary_key_count(&create.sql) > 1 {
        return Err(Error::Message(format!(
            "table \"{}\" has more than one primary key",
            create.name
        )));
    }
    Ok(())
}

/// Whether a DEFAULT expression is constant enough for SQLite's
/// `CREATE TABLE` check: no parameters, subqueries, or column references.
fn default_expr_is_constant(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::TriggerValue { .. } => true,
        Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Raise { .. } => false,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => default_expr_is_constant(expr),
        Expr::Binary { left, right, .. } => {
            default_expr_is_constant(left) && default_expr_is_constant(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            default_expr_is_constant(expr)
                && default_expr_is_constant(low)
                && default_expr_is_constant(high)
        }
        Expr::InList { expr, list, .. } => {
            default_expr_is_constant(expr) && list.iter().all(default_expr_is_constant)
        }
        Expr::Function { args, order_by, .. } => {
            args.iter().all(default_expr_is_constant)
                && order_by
                    .iter()
                    .all(|term| default_expr_is_constant(&term.expr))
        }
        Expr::Filter { function, filter } => {
            default_expr_is_constant(function) && default_expr_is_constant(filter)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            default_expr_is_constant(expr)
                && default_expr_is_constant(pattern)
                && escape.as_deref().is_none_or(default_expr_is_constant)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            default_expr_is_constant(expr)
                && function_args
                    .as_ref()
                    .is_none_or(|args| args.iter().all(default_expr_is_constant))
        }
        Expr::Row(items) => items.iter().all(default_expr_is_constant),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_none_or(default_expr_is_constant)
                && whens.iter().all(|(when_expr, then_expr)| {
                    default_expr_is_constant(when_expr) && default_expr_is_constant(then_expr)
                })
                && else_expr.as_deref().is_none_or(default_expr_is_constant)
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            default_expr_is_constant(function)
                && filter.as_deref().is_none_or(default_expr_is_constant)
                && window
                    .partition_by
                    .iter()
                    .all(default_expr_is_constant)
                && window
                    .order_by
                    .iter()
                    .all(|term| default_expr_is_constant(&term.expr))
        }
    }
}

pub(in crate::exec) fn execute_create_table(pager: &mut Pager, create: &CreateTable) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    if create.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {}",
            create.name
        )));
    }
    let entries = schema::load(pager)?;
    if let Some(existing) = entries
        .iter()
        .find(|entry| entry.kind != "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    {
        if create.if_not_exists && existing.kind != "index" {
            return Ok(());
        }
        return Err(Error::Constraint(match existing.kind.as_str() {
            "view" => format!("view {} already exists", create.name),
            "index" => format!("there is already an index named {}", create.name),
            _ => format!("table {} already exists", create.name),
        }));
    }
    validate_create_table(pager, create)?;
    if create.def.without_rowid {
        validate_without_rowid_primary_key(&create.name, &create.def)?;
    }

    let root_kind = if create.def.without_rowid {
        btree_write::TreeKind::Index
    } else {
        btree_write::TreeKind::Table
    };
    let root = btree_write::create_empty_tree(pager, root_kind)?;
    let schema_rowid = max_rowid(pager, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode_with(
        &[
            Value::Text("table".to_owned()),
            Value::Text(create.name.clone()),
            Value::Text(create.name.clone()),
            Value::Integer(i64::from(root)),
            Value::Text(crate::exec::alter::strip_if_not_exists(&create.sql)),
        ],
        pager.header().text_encoding,
    );
    {
        let mut writer = BtreeWriter::table(pager, 1);
        writer.insert_row(schema_rowid, &payload)?;
    }
    for (number, auto) in create.def.auto_indexes.iter().enumerate() {
        // The primary key of a WITHOUT ROWID table is the table b-tree
        // itself, so it gets no separate automatic index. UNIQUE
        // constraints keep their SQLite numbering, which counts the
        // primary key position.
        if create.def.without_rowid && auto.origin == IndexOrigin::PrimaryKey {
            continue;
        }
        let index_root = btree_write::create_empty_tree(pager, btree_write::TreeKind::Index)?;
        let index_rowid = max_rowid(pager, 1)?
            .checked_add(1)
            .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
        let payload = record::encode_with(
            &[
                Value::Text("index".to_owned()),
                Value::Text(format!("sqlite_autoindex_{}_{}", create.name, number + 1)),
                Value::Text(create.name.clone()),
                Value::Integer(i64::from(index_root)),
                Value::Null,
            ],
            pager.header().text_encoding,
        );
        BtreeWriter::table(pager, 1).insert_row(index_rowid, &payload)?;
    }
    if create.def.autoincrement {
        sequence::ensure_table(pager)?;
    }
    pager.set_schema_format(4)?;
    pager.bump_schema_cookie();
    finish(pager)
}

/// `CREATE TABLE ... AS <query>`: runs the query, then creates the table from
/// its columns and fills it with its rows.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn execute_create_table_as(
    pager: &mut Pager,
    create: &CreateTableAs,
) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    let entries = schema::load(pager)?;
    if entries
        .iter()
        .any(|entry| entry.kind != "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    {
        if create.if_not_exists {
            return Ok(());
        }
        return Err(Error::Constraint(format!(
            "table {} already exists",
            create.name
        )));
    }
    let (result, metas) = match &*create.select {
        Query::Select(select) => {
            let output = execute_select_output(pager, select, None)?;
            (output.result, output.columns)
        }
        Query::Compound(compound) => execute_compound_output(pager, compound, None)?,
    };
    let ctas_type = |meta: &ColumnMeta| -> Option<String> {
        match meta.affinity {
            Some(Affinity::Text) => Some("TEXT".to_owned()),
            Some(Affinity::Numeric) => Some("NUM".to_owned()),
            Some(Affinity::Integer) => Some("INT".to_owned()),
            Some(Affinity::Real) => Some("REAL".to_owned()),
            Some(Affinity::Blob) | None => None,
        }
    };
    let column_types: Vec<Option<String>> = metas.iter().map(ctas_type).collect();

    let mut names: Vec<String> = Vec::new();
    for (index, column) in result.columns.iter().enumerate() {
        let mut name = if column.is_empty() {
            format!("column{}", index + 1)
        } else {
            column.clone()
        };
        let base = name.clone();
        let mut suffix = 0;
        while names
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&name))
        {
            suffix += 1;
            name = format!("{base}:{suffix}");
        }
        names.push(name);
    }
    let def = TableDef {
        columns: names
            .iter()
            .enumerate()
            .map(|(index, name)| ColumnDef {
                name: name.clone(),
                rowid_alias: false,
                collation: None,
                type_name: column_types.get(index).cloned().flatten(),
                generated: None,
            })
            .collect(),
        without_rowid: false,
        strict: false,
        primary_key: Vec::new(),
        not_null: Vec::new(),
        defaults: Vec::new(),
        checks: Vec::new(),
        auto_indexes: Vec::new(),
        autoincrement: false,
        foreign_keys: Vec::new(),
    };
    let sql = format!(
        "CREATE TABLE {}({})",
        create.name,
        names
            .iter()
            .enumerate()
            .map(
                |(index, name)| match column_types.get(index).cloned().flatten() {
                    Some(type_name) => format!("{} {type_name}", ctas_name(name)),
                    None => ctas_name(name),
                }
            )
            .collect::<Vec<_>>()
            .join(",")
    );
    execute_create_table(
        pager,
        &CreateTable {
            name: create.name.clone(),
            schema: create.schema.clone(),
            def,
            sql,
            if_not_exists: false,
            temp: false,
        },
    )?;
    if result.rows.is_empty() {
        return Ok(());
    }
    let rows: Vec<Vec<Expr>> = result
        .rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| Expr::Literal(value_to_literal(value)))
                .collect()
        })
        .collect();
    execute_insert(
        pager,
        &Insert {
            table: create.name.clone(),
            schema: create.schema.clone(),
            alias: None,
            with: None,
            columns: Vec::new(),
            source: InsertSource::Values(rows),
            conflict: None,
            upserts: Vec::new(),
            returning: Vec::new(),
        },
    )?;
    Ok(())
}

/// Quotes a column name for the schema text of a CTAS, if it needs it.
fn ctas_name(name: &str) -> String {
    let simple = !name.is_empty()
        && !name
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if simple {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

pub(in crate::exec) fn execute_create_virtual_table(
    pager: &mut Pager,
    create: &CreateVirtualTable,
) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    if create.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {}",
            create.name
        )));
    }
    let entries = schema::load(pager)?;
    if let Some(existing) = entries
        .iter()
        .find(|entry| entry.kind != "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    {
        if create.if_not_exists {
            return Ok(());
        }
        return Err(Error::Constraint(match existing.kind.as_str() {
            "view" => format!("view {} already exists", create.name),
            "index" => format!("there is already an index named {}", create.name),
            _ => format!("table {} already exists", create.name),
        }));
    }

    let args = stored_args(&create.args);
    let table = super::vtab::create(pager, &create.name, &create.module, &args)?;
    if table.schema().columns.is_empty() {
        return Err(Error::Message("virtual table has no columns".to_owned()));
    }

    // Shadow tables are ordinary tables owned by the module.
    let module = crate::ext::find_module(&create.module)
        .ok_or_else(|| crate::ext::no_such_module(&create.module))?;
    for shadow in module.shadow_tables(&args) {
        let name = module.shadow_name(&create.name, &shadow.suffix);
        let (declaration, suffix) = match shadow.declaration.strip_suffix(" WITHOUT ROWID") {
            Some(declaration) => (declaration, " WITHOUT ROWID"),
            None => (shadow.declaration.as_str(), ""),
        };
        let quoted = name.replace('\'', "''");
        let sql = format!("CREATE TABLE '{quoted}'({declaration}){suffix}");
        let def = parser::parse_table_def(&sql)?;
        execute_create_table(
            pager,
            &CreateTable {
                name,
                schema: create.schema.clone(),
                def,
                sql,
                if_not_exists: true,
                temp: false,
            },
        )?;
    }
    module.initialize_shadow_tables(pager, &create.name, &args)?;

    let schema_rowid = max_rowid(pager, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode(&[
        Value::Text("table".to_owned()),
        Value::Text(create.name.clone()),
        Value::Text(create.name.clone()),
        Value::Integer(0),
        Value::Text(create.sql.clone()),
    ]);
    {
        let mut writer = BtreeWriter::table(pager, 1);
        writer.insert_row(schema_rowid, &payload)?;
    }
    pager.bump_schema_cookie();
    finish(pager)
}
