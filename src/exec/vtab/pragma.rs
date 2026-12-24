//! Table-valued PRAGMA functions: `SELECT * FROM pragma_table_info('t')`.
//!
//! SQLite exposes every PRAGMA that returns rows as a table-valued function
//! named `pragma_<name>`. The first argument is the pragma argument, the
//! optional second one is the schema, and calling a function for an unknown
//! pragma is "no such table".

#[allow(clippy::wildcard_imports)]
use super::*;
use crate::{
    error::{Error, Result},
    sql::ast::{Pragma, PragmaValue},
    storage::record::{Affinity, Collation, Value},
};

/// Whether `name` is a `pragma_<known pragma>` function name.
pub(in crate::exec) fn is_pragma_function(name: &str) -> bool {
    name.len() > "pragma_".len() && name[.."pragma_".len()].eq_ignore_ascii_case("pragma_")
}

fn pragma_value(value: &Value) -> PragmaValue {
    match value {
        Value::Null => PragmaValue::Text(String::new()),
        Value::Integer(value) => PragmaValue::Integer(*value),
        Value::Real(value) => PragmaValue::Real(*value),
        Value::Text(text) => PragmaValue::Text(text.clone()),
        Value::Blob(bytes) => PragmaValue::Blob(bytes.clone()),
    }
}

/// Runs `pragma_<name>(args...)` and returns its rows as a derived source.
///
/// The first argument is the pragma argument and the optional second one is
/// the schema; the FROM item's own schema qualifier fills the schema when no
/// second argument is given.
pub(in crate::exec) fn materialize_pragma_function(
    pager: &mut Pager,
    name: &str,
    values: &[Value],
    alias: Option<&str>,
    schema: Option<&str>,
) -> Result<Source> {
    let pragma_name = &name["pragma_".len()..];
    if !crate::exec::pragma::is_known_name(pragma_name) {
        return Err(Error::TableNotFound(name.to_owned()));
    }
    if values.len() > 2 {
        return Err(Error::Message(format!(
            "too many arguments on {name}() function"
        )));
    }
    let schema = values
        .get(1)
        .map(Value::to_cli_string)
        .or_else(|| schema.map(str::to_owned));
    let pragma = Pragma {
        schema,
        name: pragma_name.to_owned(),
        value: values.first().map(pragma_value),
    };
    let result = crate::exec::pragma::execute(pager, &pragma)?;
    let width = result.columns.len();
    let source_table = SourceTable::new(
        alias.unwrap_or(name).to_owned(),
        result.columns,
        vec![Collation::Binary; width],
        vec![Affinity::Blob; width],
    );
    Ok(Source {
        tables: vec![source_table],
        rows: result
            .rows
            .into_iter()
            .map(|values| SourceRow {
                values,
                rowids: vec![None],
            })
            .collect(),
    })
}
