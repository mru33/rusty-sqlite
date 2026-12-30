#[allow(clippy::wildcard_imports)]
use super::*;

pub(in crate::exec) fn execute_create_trigger(
    pager: &mut Pager,
    create: &CreateTrigger,
) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    ensure_writable_schema(pager, create.table_schema.as_deref())?;
    let reserved = create.name.to_ascii_lowercase().starts_with("sqlite_");
    let reserved_error = || {
        Error::Constraint(format!(
            "object name reserved for internal use: {}",
            create.name
        ))
    };
    let is_system_table_name = create.table.eq_ignore_ascii_case("sqlite_master")
        || create.table.eq_ignore_ascii_case("sqlite_schema")
        || create.table.eq_ignore_ascii_case("sqlite_temp_master")
        || create.table.eq_ignore_ascii_case("sqlite_temp_schema");
    if is_system_table_name {
        if reserved {
            return Err(reserved_error());
        }
        return Err(Error::Message(
            "cannot create trigger on system table".to_owned(),
        ));
    }
    let entries = schema::load(pager)?;
    let Some(target) = entries.iter().find(|entry| {
        matches!(entry.kind.as_str(), "table" | "view")
            && entry.name.eq_ignore_ascii_case(&create.table)
    }) else {
        return Err(Error::TableNotFound(format!("main.{}", create.table)));
    };
    if reserved {
        return Err(reserved_error());
    }
    if entries
        .iter()
        .any(|entry| entry.kind == "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    {
        if create.if_not_exists {
            return Ok(());
        }
        return Err(Error::Message(format!(
            "trigger {} already exists",
            create.name
        )));
    }
    if target.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Message(
            "cannot create trigger on system table".to_owned(),
        ));
    }
    match create.timing {
        TriggerTiming::InsteadOf if target.kind == "table" => {
            return Err(Error::Message(format!(
                "cannot create INSTEAD OF trigger on table: {}",
                create.table
            )));
        }
        TriggerTiming::Before | TriggerTiming::After if target.kind == "view" => {
            return Err(Error::Message(format!(
                "cannot create {} trigger on view: {}",
                create.timing.name(),
                create.table
            )));
        }
        _ => {}
    }
    if create.body.is_empty() {
        return Err(Error::Syntax {
            message: "near \"END\": syntax error".to_owned(),
            offset: 0,
        });
    }

    let schema_rowid = max_rowid(pager, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode_with(
        &[
            Value::Text("trigger".to_owned()),
            Value::Text(create.name.clone()),
            Value::Text(create.table.clone()),
            Value::Integer(0),
            Value::Text(crate::exec::alter::strip_if_not_exists(&create.sql)),
        ],
        pager.header().text_encoding,
    );
    BtreeWriter::table(pager, 1).insert_row(schema_rowid, &payload)?;
    pager.bump_schema_cookie();
    finish(pager)
}

/// Creates a TEMP trigger on a table or view in any database.
///
/// The target is resolved against the whole connection, but the trigger row
/// is written into the TEMP schema. Routing the statement to the target pager
/// would hide the TEMP schema, so it is handled here.
pub(in crate::exec) fn execute_create_temp_trigger(
    pager: &mut Pager,
    create: &CreateTrigger,
) -> Result<()> {
    if create.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Constraint(format!(
            "object name reserved for internal use: {}",
            create.name
        )));
    }
    if create.table.eq_ignore_ascii_case("sqlite_master")
        || create.table.eq_ignore_ascii_case("sqlite_schema")
        || create.table.eq_ignore_ascii_case("sqlite_temp_master")
        || create.table.eq_ignore_ascii_case("sqlite_temp_schema")
    {
        return Err(Error::Message(
            "cannot create trigger on system table".to_owned(),
        ));
    }
    let temp_entries = pager.temp_schema_entries()?;
    if temp_entries.as_deref().is_some_and(|entries| {
        entries
            .iter()
            .any(|entry| entry.kind == "trigger" && entry.name.eq_ignore_ascii_case(&create.name))
    }) {
        if create.if_not_exists {
            return Ok(());
        }
        return Err(Error::Message(format!(
            "trigger {} already exists",
            create.name
        )));
    }
    let target_database = match create.table_schema.as_deref() {
        Some(schema) if schema.eq_ignore_ascii_case("main") => DatabaseTarget::Main,
        Some(schema) if schema.eq_ignore_ascii_case("temp") => {
            pager.ensure_temp()?;
            DatabaseTarget::Temp
        }
        Some(schema) => match pager.attached_index(schema) {
            Some(index) => DatabaseTarget::Attached(index),
            None => return Err(Error::Message(format!("unknown database {schema}"))),
        },
        None => resolve_table_database(pager, None, &create.table)?,
    };
    let target = with_database(pager, target_database, |sub| {
        let entries = schema::load(sub)?;
        Ok(entries
            .iter()
            .find(|entry| {
                matches!(entry.kind.as_str(), "table" | "view")
                    && entry.name.eq_ignore_ascii_case(&create.table)
            })
            .cloned())
    })?;
    let Some(target) = target else {
        return Err(Error::TableNotFound(create.table.clone()));
    };
    if target.name.to_ascii_lowercase().starts_with("sqlite_") {
        return Err(Error::Message(
            "cannot create trigger on system table".to_owned(),
        ));
    }
    match create.timing {
        TriggerTiming::InsteadOf if target.kind == "table" => {
            return Err(Error::Message(format!(
                "cannot create INSTEAD OF trigger on table: {}",
                create.table
            )));
        }
        TriggerTiming::Before | TriggerTiming::After if target.kind == "view" => {
            return Err(Error::Message(format!(
                "cannot create {} trigger on view: {}",
                create.timing.name(),
                create.table
            )));
        }
        _ => {}
    }
    if create.body.is_empty() {
        return Err(Error::Syntax {
            message: "near \"END\": syntax error".to_owned(),
            offset: 0,
        });
    }

    let target_logical = with_database(pager, target_database, |sub| {
        Ok(sub.logical_name().to_owned())
    })?;
    insert_temp_trigger_row(pager, create, &target_logical)
}

/// Writes the trigger's `sqlite_temp_schema` row and refreshes the temp schema.
fn insert_temp_trigger_row(
    pager: &mut Pager,
    create: &CreateTrigger,
    target_logical: &str,
) -> Result<()> {
    let temp = pager.ensure_temp()?;
    let schema_rowid = max_rowid(temp, 1)?
        .checked_add(1)
        .ok_or_else(|| Error::Constraint("schema rowid overflow".to_owned()))?;
    let payload = record::encode_with(
        &[
            Value::Text("trigger".to_owned()),
            Value::Text(create.name.clone()),
            Value::Text(create.table.clone()),
            Value::Integer(0),
            Value::Text(crate::exec::alter::strip_if_not_exists(&create.sql)),
        ],
        temp.header().text_encoding,
    );
    BtreeWriter::table(temp, 1).insert_row(schema_rowid, &payload)?;
    temp.bump_schema_cookie();
    temp.set_trigger_target(&create.name, target_logical);
    finish(temp)
}

pub(in crate::exec) fn execute_drop_trigger(
    pager: &mut Pager,
    drop_trigger: &DropTrigger,
) -> Result<()> {
    ensure_writable_schema(pager, drop_trigger.schema.as_deref())?;
    let entries = schema::load(pager)?;
    if !entries
        .iter()
        .any(|entry| entry.kind == "trigger" && entry.name.eq_ignore_ascii_case(&drop_trigger.name))
    {
        return if drop_trigger.if_exists {
            Ok(())
        } else {
            Err(Error::Message(format!(
                "no such trigger: {}",
                qualified_name(drop_trigger.schema.as_deref(), &drop_trigger.name)
            )))
        };
    }

    let schema_rows = table::scan(pager, 1)?;
    let mut kept = Vec::with_capacity(schema_rows.len());
    for (rowid, values) in schema_rows {
        let kind = schema_text(&values, 0)?;
        let name = schema_text(&values, 1)?;
        if kind == "trigger" && name.eq_ignore_ascii_case(&drop_trigger.name) {
            continue;
        }
        kept.push((rowid, values));
    }
    pager.remove_trigger_target(&drop_trigger.name);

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
