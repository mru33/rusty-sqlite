#[allow(clippy::wildcard_imports)]
use super::*;

pub(in crate::exec) fn affinity_name(affinity: Affinity) -> &'static str {
    match affinity {
        Affinity::Blob => "BLOB",
        Affinity::Text => "TEXT",
        Affinity::Numeric => "NUMERIC",
        Affinity::Integer => "INTEGER",
        Affinity::Real => "REAL",
    }
}

pub(in crate::exec) fn collation_name(collation: Collation) -> &'static str {
    match collation {
        Collation::Binary => "BINARY",
        Collation::NoCase => "NOCASE",
        Collation::RTrim => "RTRIM",
    }
}

/// Maps each record field of a WITHOUT ROWID table to its declared column.
///
/// Fields are the primary key columns (deduplicated by column and collation)
/// followed by the remaining columns in declared order.
/// Whether two collation names mean the same collation.
pub(in crate::exec) fn same_collation(left: Option<&str>, right: Option<&str>) -> bool {
    left.unwrap_or("BINARY")
        .eq_ignore_ascii_case(right.unwrap_or("BINARY"))
}

/// Resolves each column's declared collation, defaulting to BINARY.
pub(in crate::exec) fn column_collations(def: &TableDef) -> Result<Vec<Collation>> {
    def.columns
        .iter()
        .map(|column| match column.collation.as_deref() {
            Some(name) => {
                Collation::from_name(name).ok_or_else(|| Error::Collation(name.to_owned()))
            }
            None => Ok(Collation::default()),
        })
        .collect()
}

/// Declared collation of a column expression over source tables.
pub(in crate::exec) fn table_column_collation(
    expr: &Expr,
    tables: &[SourceTable],
) -> Option<Collation> {
    let Expr::Column { table, name } = expr else {
        return None;
    };
    let find = |source: &SourceTable| {
        source
            .columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name))
            .and_then(|index| source.collations.get(index).copied())
    };
    if let Some(qualifier) = table {
        return tables
            .iter()
            .find(|source| source.name.eq_ignore_ascii_case(qualifier))
            .and_then(find);
    }
    tables.iter().find_map(find)
}

/// Resolves a collation name, defaulting to BINARY.
pub(in crate::exec) fn resolve_collation(name: Option<&str>) -> Result<Collation> {
    match name {
        Some(name) => Collation::from_name(name).ok_or_else(|| Error::Collation(name.to_owned())),
        None => Ok(Collation::default()),
    }
}

/// Collation of an expression given only table metadata.
pub(in crate::exec) fn scope_collation(
    expr: &Expr,
    tables: &[SourceTable],
    outer: Option<&RowContext<'_>>,
) -> Collation {
    let scope = metadata_scope(tables);
    eval::sort_collation(expr, &RowContext::nested(&scope, outer))
}

/// Resolves a column's effective collation for index ordering.
pub(in crate::exec) fn column_collation(def: &TableDef, indexed: &IndexedColumn) -> Option<String> {
    indexed.collation.clone().or_else(|| {
        def.columns
            .get(indexed.column)
            .and_then(|c| c.collation.clone())
    })
}
