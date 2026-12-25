#[allow(clippy::wildcard_imports)]
use super::*;

pub(in crate::exec) fn execute_drop_view(pager: &mut Pager, drop_view: &DropView) -> Result<()> {
    ensure_writable_schema(pager, drop_view.schema.as_deref())?;
    if drop_view.name.eq_ignore_ascii_case("sqlite_master")
        || drop_view.name.eq_ignore_ascii_case("sqlite_schema")
    {
        return Err(Error::Constraint(
            "table sqlite_master may not be dropped".to_owned(),
        ));
    }
    let entries = schema::load(pager)?;
    let Some(target) = entries
        .iter()
        .find(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(&drop_view.name))
    else {
        if entries
            .iter()
            .any(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&drop_view.name))
        {
            if drop_view.name.eq_ignore_ascii_case(sequence::TABLE) {
                return Err(Error::Constraint(
                    "table sqlite_sequence may not be dropped".to_owned(),
                ));
            }
            return Err(Error::Message(format!(
                "use DROP TABLE to delete table {}",
                drop_view.name
            )));
        }
        return if drop_view.if_exists {
            Ok(())
        } else {
            Err(Error::Message(format!(
                "no such view: {}",
                qualified_name(drop_view.schema.as_deref(), &drop_view.name)
            )))
        };
    };
    let target_name = target.name.clone();

    let schema_rows = table::scan(pager, 1)?;
    let mut kept = Vec::with_capacity(schema_rows.len());
    for (rowid, values) in schema_rows {
        let kind = schema_text(&values, 0)?;
        let name = schema_text(&values, 1)?;
        let table_name = schema_text(&values, 2)?;
        let is_target = kind == "view" && name.eq_ignore_ascii_case(&target_name);
        let belongs_to_target = kind == "trigger" && table_name.eq_ignore_ascii_case(&target_name);
        if !is_target && !belongs_to_target {
            kept.push((rowid, values));
        }
    }

    free::free_children(pager, 1)?;
    let encoding = pager.header().text_encoding;
    let mut writer = BtreeWriter::table(pager, 1);
    writer.reset()?;
    for (rowid, values) in kept {
        writer.insert_row(rowid, &record::encode_with(&values, encoding))?;
    }
    pager.bump_schema_cookie();
    finish(pager)
}

pub(in crate::exec) fn execute_create_view(pager: &mut Pager, create: &CreateView) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    if crate::sql::lexer::tokenize(&create.sql)?
        .iter()
        .any(|token| matches!(token.kind, crate::sql::lexer::TokenKind::Parameter(_)))
    {
        return Err(Error::Message(
            "parameters are not allowed in views".to_owned(),
        ));
    }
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

    let schema_rowid = max_rowid(pager, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode_with(
        &[
            Value::Text("view".to_owned()),
            Value::Text(create.name.clone()),
            Value::Text(create.name.clone()),
            Value::Integer(0),
            Value::Text(crate::exec::alter::strip_if_not_exists(&create.sql)),
        ],
        pager.header().text_encoding,
    );
    BtreeWriter::table(pager, 1).insert_row(schema_rowid, &payload)?;
    pager.bump_schema_cookie();
    finish(pager)
}

pub(in crate::exec) fn schema_text(values: &[Value], index: usize) -> Result<String> {
    match values.get(index) {
        Some(Value::Text(text)) => Ok(text.clone()),
        _ => Err(Error::InvalidDatabase("schema column is not text")),
    }
}

/// Column values with the rowid alias resolved to `rowid`.
pub(in crate::exec) fn image_values(
    values: &[Value],
    alias_index: Option<usize>,
    rowid: i64,
) -> Vec<Value> {
    let mut resolved = values.to_vec();
    if let Some(index) = alias_index
        && let Some(slot) = resolved.get_mut(index)
    {
        *slot = Value::Integer(rowid);
    }
    resolved
}

pub(in crate::exec) fn is_view(pager: &mut Pager, name: &str) -> Result<bool> {
    Ok(schema::load(pager)?
        .iter()
        .any(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(name)))
}

pub(in crate::exec) fn cannot_modify_view(name: &str) -> Error {
    Error::Message(format!("cannot modify {name} because it is a view"))
}

/// A query over a view, optionally filtered and with no rows.
pub(in crate::exec) fn view_select(view: &str, filter: Option<&Expr>, no_rows: bool) -> Select {
    Select {
        with: None,
        distinct: false,
        items: vec![SelectItem::Wildcard(None)],
        from: vec![TableRef {
            source: TableSource::Table(view.to_owned()),
            schema: None,
            alias: None,
            join: JoinKind::Plain,
            natural: false,
            constraint: JoinConstraint::None,
            on: None,
            column_aliases: Vec::new(),
            is_view: false,
            indexed_by: None,
        }],
        filter: filter.cloned(),
        group_by: Vec::new(),
        having: None,
        window_defs: Vec::new(),
        order_by: Vec::new(),
        limit: no_rows.then_some(Expr::Literal(Literal::Integer(0))),
        offset: None,
        values: None,
    }
}

pub(crate) fn view_columns(pager: &mut Pager, view: &str) -> Result<Vec<String>> {
    if let Some(entry) = schema::load(pager)?
        .iter()
        .find(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(view))
        && let Some(sql) = entry.sql.as_deref()
        && let Ok(def) = crate::sql::parser::parse_view_def(sql)
        && !def.columns.is_empty()
    {
        return Ok(def.columns);
    }
    Ok(execute_select(pager, &view_select(view, None, true))?.columns)
}
