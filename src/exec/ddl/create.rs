#[allow(clippy::wildcard_imports)]
use super::*;

pub(in crate::exec) fn execute_create_table(pager: &mut Pager, create: &CreateTable) -> Result<()> {
    ensure_writable_schema(pager, create.schema.as_deref())?;
    if create.def.without_rowid {
        validate_without_rowid_primary_key(&create.name, &create.def)?;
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
        if create.if_not_exists {
            return Ok(());
        }
        return Err(Error::Constraint(match existing.kind.as_str() {
            "view" => format!("view {} already exists", create.name),
            "index" => format!("there is already an index named {}", create.name),
            _ => format!("table {} already exists", create.name),
        }));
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
            Value::Text(create.sql.clone()),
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
