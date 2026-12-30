#[allow(clippy::wildcard_imports)]
use super::*;

/// A name as reported in errors: schema-qualified when the statement was.
pub(in crate::exec) fn qualified_name(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(schema) => format!("{schema}.{name}"),
        None => name.to_owned(),
    }
}

/// Runs the implicit `DELETE FROM` SQLite performs before dropping a table
/// that other tables reference, when foreign keys are enforced.
pub(in crate::exec) fn delete_referencing_rows_before_drop(
    pager: &mut Pager,
    entries: &[schema::SchemaEntry],
    target: &str,
) -> Result<()> {
    if !pager.foreign_keys() {
        return Ok(());
    }
    let mut referenced = false;
    for entry in entries.iter().filter(|entry| entry.kind == "table") {
        let Some(def) = pager.table_def(&entry.name)? else {
            continue;
        };
        if def
            .foreign_keys
            .iter()
            .any(|fk| fk.parent_table.eq_ignore_ascii_case(target))
        {
            referenced = true;
            break;
        }
    }
    if !referenced {
        return Ok(());
    }
    let delete = Delete {
        table: target.to_owned(),
        schema: None,
        alias: None,
        with: None,
        filter: None,
        returning: Vec::new(),
    };
    execute_delete(pager, &delete)?;
    // The implicit DELETE is its own statement for immediate constraints,
    // before the table disappears from the schema.
    finish_statement_foreign_keys(pager)
}

fn shadow_table_block(entries: &[schema::SchemaEntry], name: &str) -> Option<String> {
    for entry in entries.iter().filter(|entry| entry.kind == "table") {
        let Some(sql) = entry.sql.as_deref() else {
            continue;
        };
        if !schema::is_create_virtual_table(sql) {
            continue;
        }
        for shadow in super::vtab::shadow_names(sql, &entry.name) {
            if shadow.eq_ignore_ascii_case(name) {
                return Some(shadow);
            }
        }
    }
    None
}


/// Schema rows retained after a drop, paired with the roots of dropped trees.
type SchemaPartition = (Vec<(i64, Vec<Value>)>, Vec<u32>);

/// Partitions schema rows into those kept after the drop and the roots of
/// the trees belonging to the dropped table and its dependents.
fn partition_schema_rows(
    pager: &mut Pager,
    target: &str,
    shadow_tables: &[String],
) -> Result<SchemaPartition> {
    let schema_rows = table::scan(pager, 1)?;
    let mut kept = Vec::with_capacity(schema_rows.len());
    let mut dropped_roots = Vec::new();
    for (rowid, values) in schema_rows {
        let kind = schema_text(&values, 0)?;
        let name = schema_text(&values, 1)?;
        let table_name = schema_text(&values, 2)?;
        let root = match values.get(3) {
            Some(Value::Integer(root)) => u32::try_from(*root).unwrap_or(0),
            _ => 0,
        };
        let is_shadow = shadow_tables.iter().any(|shadow| {
            name.eq_ignore_ascii_case(shadow)
                || (matches!(kind.as_str(), "index" | "trigger")
                    && table_name.eq_ignore_ascii_case(shadow))
        });
        let is_target = (kind == "table" && name.eq_ignore_ascii_case(target)) || is_shadow;
        let belongs_to_target = matches!(kind.as_str(), "index" | "trigger")
            && table_name.eq_ignore_ascii_case(target);
        if is_target || belongs_to_target {
            if root > 0 {
                dropped_roots.push(root);
            }
        } else {
            kept.push((rowid, values));
        }
    }
    Ok((kept, dropped_roots))
}

pub(in crate::exec) fn execute_drop_table(pager: &mut Pager, drop_table: &DropTable) -> Result<()> {
    ensure_writable_schema(pager, drop_table.schema.as_deref())?;
    if drop_table.name.eq_ignore_ascii_case("sqlite_master")
        || drop_table.name.eq_ignore_ascii_case("sqlite_schema")
    {
        return Err(Error::Constraint(
            "table sqlite_master may not be dropped".to_owned(),
        ));
    }
    let entries = schema::load(pager)?;
    if let Some(shadow) = shadow_table_block(&entries, &drop_table.name) {
        return Err(Error::Constraint(format!(
            "table {shadow} may not be dropped"
        )));
    }
    let exists = entries
        .iter()
        .any(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&drop_table.name));
    if !exists {
        if entries
            .iter()
            .any(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(&drop_table.name))
        {
            return Err(Error::Message(format!(
                "use DROP VIEW to delete view {}",
                drop_table.name
            )));
        }
        return if drop_table.if_exists {
            Ok(())
        } else {
            Err(Error::TableNotFound(qualified_name(
                drop_table.schema.as_deref(),
                &drop_table.name,
            )))
        };
    }
    if drop_table.name.eq_ignore_ascii_case(sequence::TABLE) {
        return Err(Error::Constraint(
            "table sqlite_sequence may not be dropped".to_owned(),
        ));
    }

    // Read the schema before touching any pages, then free the dropped
    // objects and rebuild the schema b-tree from the remaining rows.
    let target_entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&drop_table.name));
    // `sqlite_sequence` rows are keyed by the canonical schema name.
    let target = target_entry.map_or_else(|| drop_table.name.clone(), |entry| entry.name.clone());
    let target_is_autoincrement = target_entry
        .and_then(|entry| entry.sql.as_deref())
        .and_then(|sql| parser::parse_table_def(sql).ok())
        .is_some_and(|def| def.autoincrement);
    let virtual_sql = target_entry
        .and_then(|entry| entry.sql.as_deref())
        .filter(|sql| schema::is_create_virtual_table(sql));
    let shadow_tables = virtual_sql
        .map(|sql| super::vtab::shadow_names(sql, &target))
        .unwrap_or_default();
    delete_referencing_rows_before_drop(pager, &entries, &target)?;
    let (kept, dropped_roots) = partition_schema_rows(pager, &target, &shadow_tables)?;

    for root in dropped_roots {
        free::free_tree(pager, root)?;
    }
    if let Some(sql) = virtual_sql {
        super::vtab::destroy(sql)?;
        pager.disconnect_virtual_table(&target);
    }
    if target_is_autoincrement {
        sequence::delete_rows_for(pager, &target)?;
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
