//! The database schema, stored in the `sqlite_schema` table (page 1).

use std::{collections::HashSet, rc::Rc};

use crate::{
    error::{Error, Result},
    sql::{ast::Statement, parser},
    storage::{
        pager::{Pager, TextEncoding},
        record::Value,
        table,
    },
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
///
/// Every row is validated before it is returned: a corrupt or hostile
/// database yields an [`Error::InvalidDatabase`] instead of a bogus entry
/// that later code would have to defend against.
pub fn load_uncached(pager: &mut Pager) -> Result<Vec<SchemaEntry>> {
    let page_count = pager.db_size_pages();
    // UTF-16 schema text is decoded as UTF-8 and is already unreadable, so
    // parsing it would only produce noise; an unsupported encoding keeps the
    // existing "table not found" behaviour. Structural checks still apply.
    let utf8 = pager.header().text_encoding == TextEncoding::Utf8;
    let mut entries = Vec::new();
    for (_rowid, values) in table::scan(pager, 1)? {
        entries.push(entry_from_row(&values, page_count, utf8)?);
    }
    validate_names(&entries)?;
    Ok(entries)
}

/// Validates one `sqlite_schema` record and turns it into a [`SchemaEntry`].
fn entry_from_row(values: &[Value], page_count: u32, utf8: bool) -> Result<SchemaEntry> {
    let [
        kind_value,
        name_value,
        table_name_value,
        root_value,
        sql_value,
    ] = values
    else {
        return Err(Error::InvalidDatabase(
            "sqlite_schema row does not have five columns",
        ));
    };
    let kind = text(kind_value, "type")?.to_owned();
    let name = text(name_value, "name")?.to_owned();
    let table_name = text(table_name_value, "tbl_name")?.to_owned();
    if name.is_empty() {
        return Err(Error::InvalidDatabase("sqlite_schema object name is empty"));
    }
    if table_name.is_empty() {
        return Err(Error::InvalidDatabase("sqlite_schema tbl_name is empty"));
    }
    let root_page = match root_value {
        Value::Integer(page) => u32::try_from(*page)
            .map_err(|_| Error::InvalidDatabase("sqlite_schema rootpage is out of range"))?,
        Value::Null if !utf8 => 0,
        _ => {
            return Err(Error::InvalidDatabase(
                "sqlite_schema rootpage is not an integer",
            ));
        }
    };
    let sql = match sql_value {
        Value::Text(sql) => Some(sql.clone()),
        Value::Null => None,
        _ => return Err(Error::InvalidDatabase("sqlite_schema SQL is not text")),
    };

    if !utf8 {
        // Unknown (mis-decoded) object types: only keep the bounds sane.
        if root_page > page_count {
            return Err(Error::InvalidDatabase(
                "sqlite_schema rootpage is out of bounds",
            ));
        }
        return Ok(SchemaEntry {
            kind,
            name,
            table_name,
            root_page,
            sql,
        });
    }

    match kind.as_str() {
        "table" | "index" => {
            // Page 1 is the schema itself, so a real object starts at 2.
            if root_page < 2 || root_page > page_count {
                return Err(Error::InvalidDatabase(
                    "sqlite_schema rootpage is out of bounds",
                ));
            }
        }
        "view" | "trigger" => {
            if root_page != 0 {
                return Err(Error::InvalidDatabase(
                    "sqlite_schema view or trigger has a rootpage",
                ));
            }
        }
        _ => {
            return Err(Error::InvalidDatabase(
                "sqlite_schema object type is not table, index, view or trigger",
            ));
        }
    }

    match &sql {
        // Indexes created by constraints (autoindexes) have no SQL text.
        None if kind != "index" => {
            return Err(Error::InvalidDatabase("sqlite_schema SQL is missing"));
        }
        Some(sql) => validate_sql(&kind, sql)?,
        None => {}
    }

    Ok(SchemaEntry {
        kind,
        name,
        table_name,
        root_page,
        sql,
    })
}

/// Rejects SQL text that does not parse as the statement for `kind`.
fn validate_sql(kind: &str, sql: &str) -> Result<()> {
    let statements = parser::parse_statements(sql)
        .map_err(|_| Error::InvalidDatabase("sqlite_schema SQL does not parse"))?;
    let [statement] = statements.as_slice() else {
        return Err(Error::InvalidDatabase(
            "sqlite_schema SQL is not exactly one statement",
        ));
    };
    let matches_kind = matches!(
        (kind, statement),
        ("table", Statement::CreateTable(_))
            | ("index", Statement::CreateIndex(_))
            | ("view", Statement::CreateView(_))
            | ("trigger", Statement::CreateTrigger(_))
    );
    if !matches_kind {
        return Err(Error::InvalidDatabase(
            "sqlite_schema SQL does not match the object type",
        ));
    }
    Ok(())
}

/// Rejects duplicate object names.
///
/// SQLite keeps tables, indexes and views in one namespace but triggers in a
/// separate one, so a trigger may share a name with a table.
fn validate_names(entries: &[SchemaEntry]) -> Result<()> {
    let mut seen = HashSet::new();
    for entry in entries {
        let trigger = entry.kind == "trigger";
        if !seen.insert((trigger, entry.name.to_ascii_lowercase())) {
            return Err(Error::InvalidDatabase(
                "duplicate object name in sqlite_schema",
            ));
        }
    }
    Ok(())
}

fn text<'a>(value: &'a Value, column: &'static str) -> Result<&'a str> {
    match value {
        Value::Text(text) => Ok(text),
        _ => Err(match column {
            "type" => Error::InvalidDatabase("sqlite_schema type is not text"),
            "name" => Error::InvalidDatabase("sqlite_schema name is not text"),
            _ => Error::InvalidDatabase("sqlite_schema tbl_name is not text"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_row(name: &str, root: i64, sql: &str) -> Vec<Value> {
        vec![
            Value::Text("table".to_owned()),
            Value::Text(name.to_owned()),
            Value::Text(name.to_owned()),
            Value::Integer(root),
            Value::Text(sql.to_owned()),
        ]
    }

    fn parse(values: &[Value], page_count: u32) -> Result<SchemaEntry> {
        entry_from_row(values, page_count, true)
    }

    #[test]
    fn a_normal_table_row_is_accepted() {
        let entry = parse(&table_row("t", 2, "CREATE TABLE t(a)"), 4).unwrap();
        assert_eq!(entry.kind, "table");
        assert_eq!(entry.name, "t");
        assert_eq!(entry.table_name, "t");
        assert_eq!(entry.root_page, 2);
        assert_eq!(entry.sql.as_deref(), Some("CREATE TABLE t(a)"));
    }

    #[test]
    fn a_view_with_rootpage_zero_is_accepted() {
        let values = vec![
            Value::Text("view".to_owned()),
            Value::Text("v".to_owned()),
            Value::Text("v".to_owned()),
            Value::Integer(0),
            Value::Text("CREATE VIEW v AS SELECT 1".to_owned()),
        ];
        let entry = parse(&values, 4).unwrap();
        assert_eq!(entry.root_page, 0);
    }

    #[test]
    fn an_autoindex_without_sql_is_accepted() {
        let values = vec![
            Value::Text("index".to_owned()),
            Value::Text("sqlite_autoindex_t_1".to_owned()),
            Value::Text("t".to_owned()),
            Value::Integer(3),
            Value::Null,
        ];
        let entry = parse(&values, 4).unwrap();
        assert_eq!(entry.sql, None);
    }

    #[test]
    fn rows_with_the_wrong_column_count_are_rejected() {
        let mut short = table_row("t", 2, "CREATE TABLE t(a)");
        short.pop();
        assert!(parse(&short, 4).is_err());
        let mut long = table_row("t", 2, "CREATE TABLE t(a)");
        long.push(Value::Null);
        assert!(parse(&long, 4).is_err());
    }

    #[test]
    fn non_text_columns_are_rejected() {
        for column in 0..3 {
            let mut values = table_row("t", 2, "CREATE TABLE t(a)");
            values[column] = Value::Integer(1);
            assert!(parse(&values, 4).is_err(), "column {column}");
        }
        let mut values = table_row("t", 2, "CREATE TABLE t(a)");
        values[4] = Value::Integer(1);
        assert!(parse(&values, 4).is_err());
    }

    #[test]
    fn empty_names_are_rejected() {
        let mut values = table_row("t", 2, "CREATE TABLE t(a)");
        values[1] = Value::Text(String::new());
        assert!(parse(&values, 4).is_err());
        let mut values = table_row("t", 2, "CREATE TABLE t(a)");
        values[2] = Value::Text(String::new());
        assert!(parse(&values, 4).is_err());
    }

    #[test]
    fn unknown_object_types_are_rejected() {
        for kind in ["", "bogus", "Table", "sqlite_schema"] {
            let mut values = table_row("t", 2, "CREATE TABLE t(a)");
            values[0] = Value::Text(kind.to_owned());
            assert!(parse(&values, 4).is_err(), "kind {kind:?}");
        }
    }

    #[test]
    fn rootpage_types_and_bounds_are_checked() {
        // Not an integer.
        for bad in [Value::Null, Value::Real(2.0), Value::Text("2".to_owned())] {
            let mut values = table_row("t", 2, "CREATE TABLE t(a)");
            values[3] = bad;
            assert!(parse(&values, 4).is_err());
        }
        // Negative, zero, the schema page itself, and past the end.
        for root in [-1, 0, 1, 5] {
            let values = table_row("t", root, "CREATE TABLE t(a)");
            assert!(parse(&values, 4).is_err(), "root {root}");
        }
        // Exactly the last page is fine.
        let values = table_row("t", 4, "CREATE TABLE t(a)");
        assert!(parse(&values, 4).is_ok());
    }

    #[test]
    fn view_or_trigger_rootpages_must_be_zero() {
        for kind in ["view", "trigger"] {
            let sql = if kind == "view" {
                "CREATE VIEW v AS SELECT 1"
            } else {
                "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END"
            };
            let values = vec![
                Value::Text(kind.to_owned()),
                Value::Text("v".to_owned()),
                Value::Text("t".to_owned()),
                Value::Integer(2),
                Value::Text(sql.to_owned()),
            ];
            assert!(parse(&values, 4).is_err(), "kind {kind}");
        }
    }

    #[test]
    fn missing_sql_is_rejected_except_for_indexes() {
        for kind in ["table", "view", "trigger"] {
            let values = vec![
                Value::Text(kind.to_owned()),
                Value::Text("t".to_owned()),
                Value::Text("t".to_owned()),
                Value::Integer(0),
                Value::Null,
            ];
            assert!(parse(&values, 4).is_err(), "kind {kind}");
        }
    }

    #[test]
    fn unparseable_or_mismatched_sql_is_rejected() {
        assert!(parse(&table_row("t", 2, "this is not sql"), 4).is_err());
        assert!(parse(&table_row("t", 2, ""), 4).is_err());
        // Two statements in one schema row.
        assert!(
            parse(
                &table_row("t", 2, "CREATE TABLE t(a); CREATE TABLE u(b)"),
                4
            )
            .is_err()
        );
        // The SQL must match the recorded object type.
        let mut values = table_row("t", 2, "CREATE INDEX i ON t(a)");
        values[0] = Value::Text("table".to_owned());
        assert!(parse(&values, 4).is_err());
    }

    #[test]
    fn duplicate_names_are_rejected_per_namespace() {
        let table = |name: &str| SchemaEntry {
            kind: "table".to_owned(),
            name: name.to_owned(),
            table_name: name.to_owned(),
            root_page: 2,
            sql: Some(format!("CREATE TABLE {name}(a)")),
        };
        let trigger = |name: &str| SchemaEntry {
            kind: "trigger".to_owned(),
            name: name.to_owned(),
            table_name: "t".to_owned(),
            root_page: 0,
            sql: Some(format!(
                "CREATE TRIGGER {name} AFTER INSERT ON t BEGIN SELECT 1; END"
            )),
        };

        assert!(validate_names(&[table("t"), table("T")]).is_err());
        assert!(validate_names(&[trigger("t"), trigger("T")]).is_err());
        // A trigger may share a name with a table.
        assert!(validate_names(&[table("t"), trigger("t")]).is_ok());
        assert!(validate_names(&[table("t"), table("u")]).is_ok());
    }

    #[test]
    fn non_utf8_schemas_only_get_structural_checks() {
        // A mis-decoded UTF-16 schema row: unknown type text, but a valid
        // rootpage. It must load so the table lookup can report "no such
        // table" instead of a confusing parse error.
        let values = vec![
            Value::Text("t\0a\0b\0l\0e\0".to_owned()),
            Value::Text("t\0".to_owned()),
            Value::Text("t\0".to_owned()),
            Value::Integer(2),
            Value::Text("C\0R\0E\0A\0T\0E\0".to_owned()),
        ];
        let entry = entry_from_row(&values, 4, false).unwrap();
        assert_eq!(entry.root_page, 2);
        // But a rootpage past the end is still rejected.
        let mut bad = values.clone();
        bad[3] = Value::Integer(99);
        assert!(entry_from_row(&bad, 4, false).is_err());
        // And so is a non-integer rootpage.
        let mut bad = values;
        bad[3] = Value::Text("2".to_owned());
        assert!(entry_from_row(&bad, 4, false).is_err());
    }
}
