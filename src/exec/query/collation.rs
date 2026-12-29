#[allow(clippy::wildcard_imports)]
use super::*;

use crate::storage::pager::Pager;
use std::hash::{Hash, Hasher};

pub(in crate::exec) fn affinity_name(affinity: Affinity) -> &'static str {
    match affinity {
        Affinity::Blob => "BLOB",
        Affinity::Text => "TEXT",
        Affinity::Numeric => "NUMERIC",
        Affinity::Integer => "INTEGER",
        Affinity::Real => "REAL",
    }
}

pub(in crate::exec) fn collation_name(collation: Collation) -> String {
    collation.name().into_owned()
}

/// Compares two value rows field by field, using each column's collation.
pub(in crate::exec) fn compare_values_with(
    left: &[Value],
    right: &[Value],
    collations: &[Collation],
    encoding: TextEncoding,
) -> Ordering {
    for (index, (left, right)) in left.iter().zip(right).enumerate() {
        let ordering = match (left, right) {
            (Value::Integer(left), Value::Integer(right)) => left.cmp(right),
            _ => {
                let collation = collations.get(index).copied().unwrap_or_default();
                left.sort_cmp_with_encoding(right, collation, encoding)
            }
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

/// Whether two rows are equal, using each column's collation.
pub(in crate::exec) fn values_equal_with(
    left: &[Value],
    right: &[Value],
    collations: &[Collation],
    encoding: TextEncoding,
) -> bool {
    left.len() == right.len()
        && compare_values_with(left, right, collations, encoding) == Ordering::Equal
}

/// Receiver for the canonical grouping-value hash tokens.
///
/// Concrete hashers choose how to mix the tokens, but every implementation
/// consumes the same equality-preserving sequence from
/// [`hash_group_value_with`].
pub(in crate::exec) trait GroupHashSink {
    /// A storage-class tag (0 NULL/NaN, 1 numeric, 3 text, 4 blob).
    fn tag(&mut self, tag: u8);
    /// An integer/real bit pattern after normalization.
    fn word(&mut self, word: u64);
    /// The bytes of a BINARY-collated text value.
    fn text(&mut self, text: &str);
    /// The bytes of a blob value.
    fn blob(&mut self, blob: &[u8]);
}

/// Hashes one grouping value with its collation into `sink`.
///
/// This is the canonical per-value hashing rule shared by grouping maps, row
/// keys and vector aggregation. Equal values under `collation` must produce
/// equal hashes. Every text under a non-BINARY collation shares one bucket:
/// the exact comparison then decides, which is correct for any collation.
#[inline]
pub(in crate::exec) fn hash_group_value_with<S: GroupHashSink>(
    value: &Value,
    collation: Collation,
    sink: &mut S,
) {
    match value {
        // Equal texts may differ byte-wise under any non-BINARY rule.
        Value::Text(_) if collation != Collation::Binary => sink.tag(3),
        Value::Null => sink.tag(0),
        Value::Integer(integer) => {
            sink.tag(1);
            sink.word((*integer as f64).to_bits());
        }
        Value::Real(real) if real.is_nan() => sink.tag(0),
        Value::Real(real) => {
            sink.tag(1);
            let real = if *real == 0.0 { 0.0 } else { *real };
            sink.word(real.to_bits());
        }
        Value::Text(text) => {
            sink.tag(3);
            sink.text(text);
        }
        Value::Blob(blob) => {
            sink.tag(4);
            sink.blob(blob);
        }
    }
}

/// Adapts a standard [`Hasher`] to the canonical grouping hash rule.
struct StdGroupHash<'a, H: Hasher>(&'a mut H);

impl<H: Hasher> GroupHashSink for StdGroupHash<'_, H> {
    fn tag(&mut self, tag: u8) {
        tag.hash(self.0);
    }

    fn word(&mut self, word: u64) {
        word.hash(self.0);
    }

    fn text(&mut self, text: &str) {
        text.hash(self.0);
    }

    fn blob(&mut self, blob: &[u8]) {
        blob.hash(self.0);
    }
}

/// Hashes one grouping value with its collation into `state`.
///
/// This is the canonical per-value hashing rule shared by grouping maps and
/// row-key hashing. Equal values under `collation` must produce equal hashes.
/// Every text under a non-BINARY collation shares one bucket: the exact
/// comparison then decides, which is correct for any collation.
#[inline]
pub(in crate::exec) fn hash_group_value_into<H: Hasher>(
    value: &Value,
    collation: Collation,
    state: &mut H,
) {
    let mut sink = StdGroupHash(state);
    hash_group_value_with(value, collation, &mut sink);
}

/// Hashes a grouping key so that values equal under `collations` collide.
///
/// Every text under a non-BINARY collation shares one bucket: the exact
/// comparison then decides, which is correct for any collation.
pub(in crate::exec) fn hash_values_with(values: &[Value], collations: &[Collation]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (index, value) in values.iter().enumerate() {
        let collation = collations.get(index).copied().unwrap_or_default();
        hash_group_value_into(value, collation, &mut hasher);
    }
    hasher.finish()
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
///
/// Unknown names are offered to the host's `collation_needed` callback first.
pub(in crate::exec) fn column_collations(
    pager: &mut Pager,
    def: &TableDef,
) -> Result<Vec<Collation>> {
    def.columns
        .iter()
        .map(|column| match column.collation.as_deref() {
            Some(name) => pager
                .resolve_collation("main", name)
                .ok_or_else(|| Error::Collation(name.to_owned())),
            None => Ok(Collation::default()),
        })
        .collect()
}

/// Resolves each column's declared collation without a connection.
///
/// Used where no pager is available, so `collation_needed` cannot run.
pub(in crate::exec) fn column_collations_known(def: &TableDef) -> Result<Vec<Collation>> {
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

/// Resolves a collation name without a connection.
pub(in crate::exec) fn resolve_collation_known(name: Option<&str>) -> Result<Collation> {
    match name {
        Some(name) => Collation::from_name(name).ok_or_else(|| Error::Collation(name.to_owned())),
        None => Ok(Collation::default()),
    }
}

/// Declared collation of a column expression over source tables.
pub(in crate::exec) fn table_column_collation(
    expr: &Expr,
    tables: &[SourceTable],
) -> Option<Collation> {
    match expr {
        Expr::Column { table, name } => {
            let find = |source: &SourceTable| {
                source
                    .columns
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                    .and_then(|index| source.collations.get(index).copied())
            };
            let find_visible = |source: &SourceTable| {
                source
                    .columns
                    .iter()
                    .enumerate()
                    .find(|(index, column)| {
                        source.is_visible(*index) && column.eq_ignore_ascii_case(name)
                    })
                    .and_then(|(index, _)| source.effective_collation(index))
            };
            if let Some(qualifier) = table {
                return tables
                    .iter()
                    .find(|source| source.name.eq_ignore_ascii_case(qualifier))
                    .and_then(find);
            }
            tables.iter().find_map(find_visible)
        }
        // Collation is preserved through parentheses and unary plus, like
        // eval's declared-collation logic.
        Expr::Parenthesized(inner) => table_column_collation(inner, tables),
        Expr::Unary {
            op: crate::sql::ast::UnaryOp::Plus,
            expr: inner,
        } => table_column_collation(inner, tables),
        _ => None,
    }
}

/// Resolves a collation name, defaulting to BINARY.
///
/// Unknown names are offered to the host's `collation_needed` callback first.
pub(in crate::exec) fn resolve_collation(
    pager: &mut Pager,
    name: Option<&str>,
) -> Result<Collation> {
    match name {
        Some(name) => pager
            .resolve_collation("main", name)
            .ok_or_else(|| Error::Collation(name.to_owned())),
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
