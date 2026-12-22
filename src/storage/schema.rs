//! The database schema, stored in the `sqlite_schema` table (page 1).

use std::rc::Rc;

use crate::{
    error::{Error, Result},
    storage::{pager::Pager, record::Value, table},
};

/// One row of `sqlite_schema`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaEntry {
    /// One of `table`, `index`, `view` or `trigger`.
    pub kind: String,
    /// Object name.
    pub name: String,
    /// Name of the table (or view) the object belongs to.
    pub table_name: String,
    /// Root page of the object's b-tree (0 for views and triggers).
    pub root_page: u32,
    /// The SQL that created the object.
    pub sql: Option<String>,
}

/// Loads the schema, reusing the pager's cached copy when it is still valid.
pub fn load(pager: &mut Pager) -> Result<Rc<Vec<SchemaEntry>>> {
    pager.schema_entries()
}

/// Reads the schema by scanning the `sqlite_schema` table on page 1.
///
/// Prefer [`load`], which caches the result in the pager; this is the
/// uncached reader behind it.
pub fn load_uncached(pager: &mut Pager) -> Result<Vec<SchemaEntry>> {
    let mut entries = Vec::new();
    for (_rowid, values) in table::scan(pager, 1)? {
        if values.len() < 5 {
            continue;
        }
        let kind = text(&values[0])?.to_owned();
        let name = text(&values[1])?.to_owned();
        let table_name = text(&values[2])?.to_owned();
        let root_page = match &values[3] {
            Value::Integer(page) => u32::try_from(*page).unwrap_or(0),
            Value::Null => 0,
            _ => return Err(Error::InvalidDatabase("schema rootpage is not an integer")),
        };
        let sql = match &values[4] {
            Value::Text(sql) => Some(sql.clone()),
            _ => None,
        };
        entries.push(SchemaEntry {
            kind,
            name,
            table_name,
            root_page,
            sql,
        });
    }
    Ok(entries)
}

fn text(value: &Value) -> Result<&str> {
    match value {
        Value::Text(text) => Ok(text),
        _ => Err(Error::InvalidDatabase("schema column is not text")),
    }
}
