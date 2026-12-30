#[allow(clippy::wildcard_imports)]
use super::*;
use std::collections::BTreeMap;

use crate::exec::vector::prefilter::{
    RawPredicate, RecordPrefilter, integer_literal, integer_prefilter_affinity,
    is_comparison_op, like_prefilter_affinity,
};
use crate::sql::ast::IndexChoice;

use crate::storage::pager::TextEncoding;

/// Combined column count across all source tables.
pub(in crate::exec) fn column_count(tables: &[SourceTable]) -> usize {
    tables.iter().map(|table| table.columns.len()).sum()
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn table_info(pager: &mut Pager, table_ref: &TableRef) -> Result<TableInfo> {
    let Some(table_name) = table_ref.table_name() else {
        return Err(Error::Unsupported("table metadata for a derived table"));
    };
    if table_name.eq_ignore_ascii_case("sqlite_schema")
        || table_name.eq_ignore_ascii_case("sqlite_master")
        || table_name.eq_ignore_ascii_case("sqlite_temp_schema")
        || table_name.eq_ignore_ascii_case("sqlite_temp_master")
    {
        return Ok(TableInfo {
            name: table_ref
                .alias
                .clone()
                .unwrap_or_else(|| "sqlite_schema".to_owned()),
            source_name: "sqlite_schema".to_owned(),
            root: 1,
            columns: ["type", "name", "tbl_name", "rootpage", "sql"]
                .map(str::to_owned)
                .to_vec(),
            collations: vec![Collation::Binary; 5],
            affinities: vec![
                Affinity::Text,
                Affinity::Text,
                Affinity::Text,
                Affinity::Integer,
                Affinity::Text,
            ],
            types: ["TEXT", "TEXT", "TEXT", "INT", "TEXT"]
                .map(|name| Some(name.to_owned()))
                .to_vec(),
            alias_indices: Vec::new(),
            indexes: Vec::new(),
            index_names: Vec::new(),
            stats: Statistics::default(),
            index_choice: None,
            without_rowid: false,
            defaults: Vec::new(),
            def: None,
            vtab: None,
        });
    }

    let entries = schema::load(pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(table_name));

    let Some(entry) = entry else {
        // A bare eponymous module name is usable as a table.
        ensure_builtins();
        let Some(module) = crate::ext::find_module(table_name) else {
            return Err(Error::TableNotFound(table_name.to_owned()));
        };
        if !module.eponymous() {
            return Err(Error::TableNotFound(table_name.to_owned()));
        }
        let vtab_schema = table_schema_cached(pager, table_name, module.name(), &[])?;
        let width = vtab_schema.columns.len();
        return Ok(TableInfo {
            name: table_ref
                .alias
                .clone()
                .unwrap_or_else(|| table_name.to_owned()),
            source_name: table_name.to_owned(),
            root: 0,
            columns: vtab_schema
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            collations: vec![Collation::Binary; width],
            affinities: vtab_schema
                .columns
                .iter()
                .map(|column| Affinity::of_type((!column.decl_type.is_empty()).then_some(column.decl_type.as_str())))
                .collect(),
            types: vtab_schema
                .columns
                .iter()
                .map(|column| (!column.decl_type.is_empty()).then(|| column.decl_type.clone()))
                .collect(),
            alias_indices: Vec::new(),
            indexes: Vec::new(),
            index_names: Vec::new(),
            stats: Statistics::default(),
            index_choice: table_ref.indexed_by.clone(),
            without_rowid: false,
            defaults: Vec::new(),
            def: None,
            vtab: Some(VTabInfo {
                table: table_name.to_owned(),
                module: module.name().to_owned(),
                args: Vec::new(),
            }),
        });
    };

    if let Some(sql) = entry.sql.as_deref()
        && schema::is_create_virtual_table(sql)
    {
        let create =
            parse_virtual_sql(sql).ok_or(Error::Unsupported("this virtual table declaration"))?;
        let args = stored_args(&create.args);
        let vtab_schema = table_schema_cached(pager, &entry.name, &create.module, &args)?;
        let columns: Vec<String> = vtab_schema
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect();
        let width = columns.len();
        return Ok(TableInfo {
            name: table_ref
                .alias
                .clone()
                .unwrap_or_else(|| table_name.to_owned()),
            source_name: entry.name.clone(),
            root: 0,
            columns,
            collations: vec![Collation::Binary; width],
            affinities: vtab_schema
                .columns
                .iter()
                .map(|column| Affinity::of_type((!column.decl_type.is_empty()).then_some(column.decl_type.as_str())))
                .collect(),
            types: vtab_schema
                .columns
                .iter()
                .map(|column| (!column.decl_type.is_empty()).then(|| column.decl_type.clone()))
                .collect(),
            alias_indices: Vec::new(),
            indexes: Vec::new(),
            index_names: Vec::new(),
            stats: Statistics::default(),
            index_choice: table_ref.indexed_by.clone(),
            without_rowid: false,
            defaults: Vec::new(),
            def: None,
            vtab: Some(VTabInfo {
                table: entry.name.clone(),
                module: create.module,
                args,
            }),
        });
    }

    let def = pager
        .table_def(&entry.name)?
        .ok_or(Error::Unsupported("table without a definition"))?;

    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations(pager, &def)?;
    let affinities = column_affinities(&def);
    let alias_indices: Vec<usize> = def
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.rowid_alias)
        .map(|(index, _)| index)
        .collect();
    let mut indexes = if def.without_rowid {
        // Secondary indexes on WITHOUT ROWID tables end with primary key
        // columns instead of a rowid, which the read path does not model yet.
        Vec::new()
    } else {
        readable_indexes(&entries, table_name, &def, pager.header().text_encoding)
    };
    match &table_ref.indexed_by {
        Some(IndexChoice::NotIndexed) => indexes.clear(),
        Some(IndexChoice::Index(name)) => {
            let root = entries
                .iter()
                .find(|entry| entry.kind == "index" && entry.name.eq_ignore_ascii_case(name))
                .map(|entry| entry.root_page)
                .ok_or_else(|| Error::Message(format!("no such index: {name}")))?;
            indexes.retain(|index| index.root == root);
            if indexes.is_empty() {
                return Err(Error::Message(format!("no such index: {name}")));
            }
        }
        None => {}
    }

    Ok(TableInfo {
        name: table_ref
            .alias
            .clone()
            .unwrap_or_else(|| table_name.to_owned()),
        source_name: entry.name.clone(),
        root: entry.root_page,
        columns,
        collations,
        affinities,
        types: def
            .columns
            .iter()
            .map(|column| column.type_name.clone())
            .collect(),
        alias_indices,
        indexes,
        index_names: entries
            .iter()
            .filter(|entry| entry.kind == "index")
            .map(|entry| (entry.root_page, entry.name.clone()))
            .collect(),
        stats: Statistics::load(pager)?,
        index_choice: table_ref.indexed_by.clone(),
        without_rowid: def.without_rowid,
        defaults: def.defaults.clone(),
        def: Some(def),
        vtab: None,
    })
}

fn qualifier_matches_table(qualifier: &str, info: &TableInfo) -> bool {
    let (_, qualifier) = eval::outer_column_table(qualifier);
    qualifier.eq_ignore_ascii_case(&info.name)
        || qualifier.eq_ignore_ascii_case(&info.source_name)
        || qualifier.rsplit('.').next().is_some_and(|last| {
            last.eq_ignore_ascii_case(&info.name) || last.eq_ignore_ascii_case(&info.source_name)
        })
}

fn needed_column_mask(info: &TableInfo, needed: Option<&NeededColumns>) -> Option<Vec<bool>> {
    let needed = needed?;
    if needed.wildcard || needed.unsupported || needed.cond_unsupported {
        return None;
    }
    let def = info.def.as_ref()?;
    if def.columns.iter().any(|column| column.generated.is_some()) {
        return None;
    }
    // Every unqualified reference (and every unresolved/USING join condition
    // column) must name a declared column or a rowid pseudo-reference on this
    // table, otherwise fall back to full decode so aliases and unknown
    // expressions keep resolving exactly as before.
    for needle in needed.unqualified.iter().chain(&needed.cond_unqualified) {
        if !eval::is_rowid_name(needle)
            && !info
                .columns
                .iter()
                .any(|column| column.eq_ignore_ascii_case(needle))
        {
            return None;
        }
    }
    // Qualified references only constrain the table they name.
    for (qualifier, names) in needed.qualified.iter().chain(&needed.cond_qualified) {
        if !qualifier_matches_table(qualifier, info) {
            continue;
        }
        for needle in names {
            if !eval::is_rowid_name(needle)
                && !info
                    .columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(needle))
            {
                return None;
            }
        }
    }
    let mut mask = vec![false; info.columns.len()];
    for (index, name) in info.columns.iter().enumerate() {
        // Join-condition columns are read against the scanned rows too, so
        // they must survive projection. A condition name that maps to no
        // column of this table is simply not read from its payload (rowid
        // pseudo-references resolve from the cursor, not the record).
        let wanted =
            needed
                .unqualified
                .iter()
                .chain(&needed.cond_unqualified)
                .any(|needle| needle.eq_ignore_ascii_case(name))
                || needed.qualified.iter().chain(&needed.cond_qualified).any(
                    |(qualifier, names)| {
                        qualifier_matches_table(qualifier, info)
                            && names.iter().any(|needle| needle.eq_ignore_ascii_case(name))
                    },
                );
        mask[index] = wanted;
    }
    Some(mask)
}

/// Extra capacity reserved for the right-hand tail appended by a join.
#[derive(Clone, Copy, Default)]
pub(in crate::exec) struct JoinReserve {
    values: usize,
    rowids: usize,
}

/// A compiled raw-record prefilter for a scalar table scan, plus the decode
/// targets needed to preserve eager decode's validation on skipped rows.
struct ScanPrefilter {
    prefilter: RecordPrefilter,
    decode_targets: Vec<record::FieldTarget>,
    decode_all: bool,
}

/// Compiles a conservative raw-record prefilter from a WHERE predicate.
///
/// Returns `None` unless every top-level AND conjunct is one of the supported
/// predicates and refers to a direct stored column. Any unsafe conjunct
/// disables the whole prefilter so evaluation order and errors stay intact.
fn compile_scan_prefilter(
    filter: Option<&Expr>,
    info: &TableInfo,
    mask: Option<&[bool]>,
) -> Option<ScanPrefilter> {
    let filter = filter?;
    let def = info.def.as_ref()?;
    let layout = super::super::stored_layout(def);
    let mut predicates = Vec::new();
    if !collect_prefilter_predicates(filter, info, def, &layout, mask, &mut predicates) {
        return None;
    }
    let prefilter = RecordPrefilter::compile(&predicates)?;
    if prefilter.is_empty() {
        return None;
    }
    let (decode_targets, decode_all) = match mask {
        None => (
            (0..info.columns.len())
                .map(|field| record::FieldTarget { field, out: field })
                .collect(),
            true,
        ),
        Some(mask) => {
            let mut seen = vec![false; def.columns.len()];
            let mut targets = Vec::new();
            for (field, &column) in layout.iter().enumerate() {
                if seen.get(column).copied().unwrap_or(false) {
                    continue;
                }
                if let Some(slot) = seen.get_mut(column) {
                    *slot = true;
                }
                if mask.get(column).copied().unwrap_or(false) {
                    targets.push(record::FieldTarget { field, out: column });
                }
            }
            (targets, false)
        }
    };
    Some(ScanPrefilter {
        prefilter,
        decode_targets,
        decode_all,
    })
}

/// Collects one or more prefilter predicate descriptors, returning `false`
/// when any conjunct is outside the conservative subset.
#[allow(clippy::too_many_arguments)]
fn collect_prefilter_predicates(
    expr: &Expr,
    info: &TableInfo,
    def: &TableDef,
    layout: &[usize],
    mask: Option<&[bool]>,
    predicates: &mut Vec<RawPredicate>,
) -> bool {
    let expr = peel(expr);
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            collect_prefilter_predicates(left, info, def, layout, mask, predicates)
                && collect_prefilter_predicates(right, info, def, layout, mask, predicates)
        }
        Expr::Literal(Literal::Integer(value)) => *value != 0,
        Expr::Like {
            expr: target,
            pattern,
            escape,
        } => {
            if escape.is_some() {
                return false;
            }
            let Some((column, field)) = prefilter_column(target, info, def, layout, mask) else {
                return false;
            };
            if !like_prefilter_affinity(info.affinities.get(column).copied().unwrap_or_default()) {
                return false;
            }
            let Some(pattern) = prefilter_text_literal(pattern) else {
                return false;
            };
            let Some(predicate) = RawPredicate::like(field, pattern) else {
                return false;
            };
            predicates.push(predicate);
            true
        }
        Expr::Between {
            expr: target,
            low,
            high,
            not,
        } => {
            let Some((column, field)) = prefilter_column(target, info, def, layout, mask) else {
                return false;
            };
            let Some(low) = integer_literal(low) else {
                return false;
            };
            let Some(high) = integer_literal(high) else {
                return false;
            };
            if !integer_prefilter_affinity(info.affinities.get(column).copied().unwrap_or_default())
            {
                return false;
            }
            predicates.push(RawPredicate::between_int(field, low, high, *not));
            true
        }
        Expr::Binary { left, op, right } if is_comparison_op(*op) => {
            let (column, field, constant, reversed) = if let (Some((column, field)), Some(constant)) = (
                prefilter_column(left, info, def, layout, mask),
                integer_literal(right),
            ) {
                (column, field, constant, false)
            } else if let (Some(constant), Some((column, field))) = (
                integer_literal(left),
                prefilter_column(right, info, def, layout, mask),
            ) {
                (column, field, constant, true)
            } else {
                return false;
            };
            if !integer_prefilter_affinity(info.affinities.get(column).copied().unwrap_or_default())
            {
                return false;
            }
            let Some(predicate) = RawPredicate::compare_int(field, *op, constant, reversed) else {
                return false;
            };
            predicates.push(predicate);
            true
        }
        _ => false,
    }
}

/// Resolves a direct stored column reference to `(declared column, physical
/// field index)`, rejecting rowid aliases, defaults, generated columns,
/// non-local qualifiers and columns outside the decode mask.
fn prefilter_column(
    expr: &Expr,
    info: &TableInfo,
    def: &TableDef,
    layout: &[usize],
    mask: Option<&[bool]>,
) -> Option<(usize, usize)> {
    let Expr::Column { table, name } = peel(expr) else {
        return None;
    };
    if let Some(qualifier) = table {
        let (depth, qualifier) = eval::outer_column_table(qualifier);
        if depth != 0 || !qualifier_matches_table(qualifier, info) {
            return None;
        }
    }
    let column = info
        .columns
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name))?;
    if info.alias_indices.contains(&column)
        || info.defaults.iter().any(|(target, _)| *target == column)
        || def
            .columns
            .get(column)
            .is_some_and(|column| column.generated.is_some())
        || mask.is_some_and(|mask| !mask.get(column).copied().unwrap_or(false))
    {
        return None;
    }
    let field = layout.iter().position(|&candidate| candidate == column)?;
    Some((column, field))
}

/// Exact text literal for a LIKE pattern.
fn prefilter_text_literal(expr: &Expr) -> Option<&str> {
    match peel(expr) {
        Expr::Literal(Literal::Text(text)) => Some(text),
        _ => None,
    }
}

/// Validates a row rejected by the prefilter the way eager decoding would, so
/// structural errors, non-UTF-8 text and row-dependent decode errors keep
/// their exact message and ordering.
#[allow(clippy::too_many_arguments)]
fn validate_rejected_scan_row(
    info: &TableInfo,
    encoding: TextEncoding,
    prefilter: &ScanPrefilter,
    mask: Option<&[bool]>,
    scratch: Option<&super::super::ProjectedDecodeScratch>,
    decode_any: bool,
    payload: &[u8],
    rowid: i64,
    reserve: usize,
) -> Result<()> {
    let needs_row_eval = info.def.as_ref().is_some_and(|def| {
        !def.defaults.is_empty()
            || def.columns.iter().any(|column| column.generated.is_some())
    });
    if needs_row_eval {
        decode_scan_row(
            info, encoding, mask, scratch, decode_any, payload, rowid, reserve,
        )?;
        return Ok(());
    }
    if encoding != TextEncoding::Utf8 || prefilter.decode_targets.is_empty() {
        return Ok(());
    }
    let extended_targets;
    let targets = if prefilter.decode_all {
        let field_count = record::field_count(payload)?;
        if field_count > prefilter.decode_targets.len() {
            extended_targets = (0..field_count)
                .map(|field| record::FieldTarget { field, out: field })
                .collect::<Vec<_>>();
            &extended_targets
        } else {
            &prefilter.decode_targets
        }
    } else {
        &prefilter.decode_targets
    };
    record::visit_fields(payload, targets, |_, raw| {
        if raw.is_text() {
            std::str::from_utf8(raw.bytes)
                .map_err(|_| Error::Unsupported("non-UTF-8 text"))?;
        }
        Ok(())
    })
}

/// Runs the prefilter for one scanned row. `false` means the row definitely
/// cannot satisfy the filter and may be skipped after validation.
#[allow(clippy::too_many_arguments)]
fn prefilter_keeps_row(
    prefilter: Option<&ScanPrefilter>,
    info: &TableInfo,
    encoding: TextEncoding,
    mask: Option<&[bool]>,
    scratch: Option<&super::super::ProjectedDecodeScratch>,
    decode_any: bool,
    payload: &[u8],
    rowid: i64,
    reserve: usize,
) -> Result<bool> {
    let Some(prefilter) = prefilter else {
        return Ok(true);
    };
    match prefilter.prefilter.matches(payload, encoding) {
        Ok(true) => Ok(true),
        Ok(false) => {
            validate_rejected_scan_row(
                info, encoding, prefilter, mask, scratch, decode_any, payload, rowid, reserve,
            )?;
            Ok(false)
        }
        Err(prefilter_error) => match decode_scan_row(
            info, encoding, mask, scratch, decode_any, payload, rowid, reserve,
        ) {
            Err(decode_error) => Err(decode_error),
            Ok(_) => Err(prefilter_error),
        },
    }
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn scan_table(
    pager: &mut Pager,
    info: &TableInfo,
    filter: Option<&Expr>,
    order: &[(Expr, bool)],
    needed: Option<&NeededColumns>,
    reserve: JoinReserve,
) -> Result<Source> {
    if let Some(vtab) = &info.vtab {
        return scan_named(pager, vtab, &info.name, filter);
    }
    let mut rows = Vec::new();

    if info.without_rowid {
        return scan_without_rowid(pager, info);
    }

    if let Some(probes) = filter.and_then(|filter| or_probes(filter, info, needed)) {
        let rows = or_scan_rows(pager, info, &probes)?;
        return Ok(Source {
            tables: vec![
                SourceTable::new(
                    info.name.clone(),
                    info.columns.clone(),
                    info.collations.clone(),
                    info.affinities.clone(),
                )
                .with_types(info.types.clone())
                .with_rowid(true),
            ],
            rows,
        });
    }

    if let Some(needed) = needed
        && let Some(rows) = covering_scan(pager, info, filter, order, needed)?
    {
        return Ok(Source {
            tables: vec![
                SourceTable::new(
                    info.name.clone(),
                    info.columns.clone(),
                    info.collations.clone(),
                    info.affinities.clone(),
                )
                .with_types(info.types.clone())
                .with_rowid(true),
            ],
            rows: rows
                .into_iter()
                .map(|(rowid, values)| SourceRow {
                    values,
                    rowids: vec![Some(rowid)],
                })
                .collect(),
        });
    }

    let range = filter.and_then(|filter| best_index_range(filter, info, needed, Some(order)));
    let ordered = order_index(
        order,
        info,
        range.as_ref().map(|(index, plan)| (*index, plan)),
        filter,
        needed,
    );
    let rowid_range = filter.and_then(|filter| rowid_bounds(filter, info));
    let use_index = range.is_some()
        || ordered.is_some()
        || matches!(&info.index_choice, Some(IndexChoice::Index(_)));
    let mut scan_visits = None;
    if rowid_range.is_none() && !use_index {
        // Plain full table scan: stream rows directly to avoid an
        // intermediate Vec and decode only referenced columns.
        table::check_root_page(pager, info.root)?;
        let encoding = pager.header().text_encoding;
        let (mask, decode_any, scratch) =
            prepare_scan_decode(info, needed_column_mask(info, needed));
        let prefilter = compile_scan_prefilter(filter, info, mask.as_deref());
        let mut visited = 0usize;
        let mut cursor = crate::storage::btree::TableCursor::new(pager, info.root)?;
        while let Some(row) = cursor.next_row_ref() {
            let (rowid, payload) = row?;
            visited += 1;
            if !prefilter_keeps_row(
                prefilter.as_ref(),
                info,
                encoding,
                mask.as_deref(),
                scratch.as_ref(),
                decode_any,
                &payload,
                rowid,
                reserve.values,
            )? {
                continue;
            }
            let values = decode_scan_row(
                info,
                encoding,
                mask.as_deref(),
                scratch.as_ref(),
                decode_any,
                &payload,
                rowid,
                reserve.values,
            )?;
            let mut rowids = Vec::with_capacity(1 + reserve.rowids);
            rowids.push(Some(rowid));
            rows.push(SourceRow { values, rowids });
        }
        scan_visits = Some(visited);
    } else if let Some((start, end)) = rowid_range {
        table::check_root_page(pager, info.root)?;
        let encoding = pager.header().text_encoding;
        let (mask, decode_any, scratch) =
            prepare_scan_decode(info, needed_column_mask(info, needed));
        let prefilter = compile_scan_prefilter(filter, info, mask.as_deref());
        let mut visited = 0usize;
        let mut cursor = match start {
            Some(start) => crate::storage::btree::TableCursor::seek(pager, info.root, start)?,
            None => crate::storage::btree::TableCursor::new(pager, info.root)?,
        };
        while let Some(row) = cursor.next_row_ref() {
            let (rowid, payload) = row?;
            if let Some(end) = end
                && rowid > end
            {
                break;
            }
            visited += 1;
            if !prefilter_keeps_row(
                prefilter.as_ref(),
                info,
                encoding,
                mask.as_deref(),
                scratch.as_ref(),
                decode_any,
                &payload,
                rowid,
                reserve.values,
            )? {
                continue;
            }
            let values = decode_scan_row(
                info,
                encoding,
                mask.as_deref(),
                scratch.as_ref(),
                decode_any,
                &payload,
                rowid,
                reserve.values,
            )?;
            let mut rowids = Vec::with_capacity(1 + reserve.rowids);
            rowids.push(Some(rowid));
            rows.push(SourceRow { values, rowids });
        }
        scan_visits = Some(visited);
    } else {
        let (mask, decode_any, scratch) =
            prepare_scan_decode(info, needed_column_mask(info, needed));
        let scanned = if let Some((index, plan)) = range {
            // A range probe returns rows in index order; when ORDER BY wants the
            // same index in reverse, collect and flip them.
            let reverse = ordered
                .as_ref()
                .is_some_and(|(ordered, reverse)| *reverse && ordered.root == index.root);
            index_scan_rows(
                pager,
                index,
                Some(&plan),
                info,
                reverse,
                mask.as_deref(),
                scratch.as_ref(),
                decode_any,
                reserve.values,
            )?
        } else if let Some((index, reverse)) = ordered {
            index_scan_rows(
                pager,
                index,
                None,
                info,
                reverse,
                mask.as_deref(),
                scratch.as_ref(),
                decode_any,
                reserve.values,
            )?
        } else if let Some(IndexChoice::Index(_)) = &info.index_choice {
            // INDEXED BY forbids the table scan: walk the named index instead.
            index_scan_rows(
                pager,
                &info.indexes[0],
                None,
                info,
                false,
                mask.as_deref(),
                scratch.as_ref(),
                decode_any,
                reserve.values,
            )?
        } else {
            // Unreachable: the plain scan was handled above.
            let mut decoded = Vec::new();
            for (rowid, fields) in table::scan(pager, info.root)? {
                let values = match info.def.as_ref() {
                    Some(def) => decode_row(def, &fields, Some(rowid))?,
                    None => fields,
                };
                decoded.push((rowid, values));
            }
            decoded
        };

        for (rowid, values) in scanned {
            pager.exec_check()?;
            rows.push(SourceRow {
                values,
                rowids: vec![Some(rowid)],
            });
        }
    }
    pager.record_scan(
        &info.name,
        None,
        i64::try_from(scan_visits.unwrap_or(rows.len())).unwrap_or(i64::MAX),
    );

    Ok(Source {
        tables: vec![
            SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            )
            .with_types(info.types.clone())
            .with_rowid(true),
        ],
        rows,
    })
}

/// Prepares a projected decode for a table scan: rowid aliases are filled
/// from the rowid, so their stored fields are left out of the mask.
fn prepare_scan_decode(
    info: &TableInfo,
    mut mask: Option<Vec<bool>>,
) -> (
    Option<Vec<bool>>,
    bool,
    Option<super::super::ProjectedDecodeScratch>,
) {
    if let Some(mask) = mask.as_mut() {
        for &index in &info.alias_indices {
            if let Some(slot) = mask.get_mut(index) {
                *slot = false;
            }
        }
    }
    let decode_any = mask
        .as_deref()
        .is_some_and(|mask| mask.iter().any(|&needed| needed));
    let scratch = match (info.def.as_ref(), mask.as_deref()) {
        (Some(def), Some(mask)) if decode_any => {
            Some(super::super::ProjectedDecodeScratch::new(def, mask))
        }
        _ => None,
    };
    (mask, decode_any, scratch)
}

/// Decodes one scanned table row into a full-width value vector, filling
/// rowid aliases and only decoding the fields selected by `mask`.
#[allow(clippy::too_many_arguments)]
fn decode_scan_row(
    info: &TableInfo,
    encoding: TextEncoding,
    mask: Option<&[bool]>,
    scratch: Option<&super::super::ProjectedDecodeScratch>,
    decode_any: bool,
    payload: &[u8],
    rowid: i64,
    reserve: usize,
) -> Result<Vec<Value>> {
    let mut values = match (info.def.as_ref(), mask) {
        (Some(def), Some(mask)) => {
            let mut buf = Vec::with_capacity(def.columns.len() + reserve);
            buf.resize(def.columns.len(), Value::Null);
            if decode_any {
                let scratch = scratch.expect("projected decode scratch initialized");
                scratch.decode_row_projected_into(
                    def,
                    payload,
                    encoding,
                    Some(rowid),
                    mask,
                    &mut buf,
                )?;
            } else {
                // Even when no stored column is projected, the record header
                // and body must be validated so corrupt payloads still raise
                // InvalidDatabase like a full decode would.
                record::decode_projected_with(payload, &[], &mut [], encoding)?;
            }
            buf
        }
        (Some(def), None) => decode_row(def, &record::parse_with(payload, encoding)?, Some(rowid))?,
        (None, _) => record::parse_with(payload, encoding)?,
    };
    for &index in &info.alias_indices {
        if let Some(slot) = values.get_mut(index) {
            *slot = Value::Integer(rowid);
        }
    }
    Ok(values)
}

/// Rows of a WITHOUT ROWID table: an index b-tree whose records hold the
/// primary key columns first, then the remaining columns.
fn scan_without_rowid(pager: &mut Pager, info: &TableInfo) -> Result<Source> {
    let encoding = pager.header().text_encoding;
    let mut rows = Vec::new();
    let mut cursor = IndexCursor::seek(pager, info.root, &[])?;
    while let Some(entry) = cursor.next_row_ref() {
        let fields = record::parse_with(&entry?, encoding)?;
        let values = match info.def.as_ref() {
            Some(def) => decode_row(def, &fields, None)?,
            None => fields,
        };
        rows.push(SourceRow {
            values,
            rowids: vec![None],
        });
    }
    drop(cursor);
    pager.record_scan(
        &info.name,
        None,
        i64::try_from(rows.len()).unwrap_or(i64::MAX),
    );
    Ok(Source {
        tables: vec![SourceTable::new(
            info.name.clone(),
            info.columns.clone(),
            info.collations.clone(),
            info.affinities.clone(),
        )],
        rows,
    })
}

/// Rows produced by an OR-by-union plan.
fn or_scan_rows(
    pager: &mut Pager,
    info: &TableInfo,
    probes: &[OrProbe<'_>],
) -> Result<Vec<SourceRow>> {
    let mut rowids = Vec::new();
    if probes.len() == 1 {
        if let Some(OrProbe::Index(index, plan)) = probes.first() {
            // A merged IN-style scan keeps the index order SQLite returns.
            rowids = index_rowids(pager, index, Some(plan))?;
        }
    } else {
        // Branches run in OR order and each keeps its index order; a rowid
        // seen by an earlier branch is not repeated.
        let mut seen = std::collections::HashSet::new();
        for probe in probes {
            let branch: Vec<i64> = match probe {
                OrProbe::Index(index, plan) => index_rowids(pager, index, Some(plan))?,
                OrProbe::Rowid { start, end } => table::scan_range(pager, info.root, *start, *end)?
                    .into_iter()
                    .map(|(rowid, _)| rowid)
                    .collect(),
            };
            for rowid in branch {
                if seen.insert(rowid) {
                    rowids.push(rowid);
                }
            }
        }
    }
    let mut rows = Vec::with_capacity(rowids.len());
    for rowid in rowids {
        if let Some(fields) = table::lookup(pager, info.root, rowid)? {
            let values = match info.def.as_ref() {
                Some(def) => decode_row(def, &fields, Some(rowid))?,
                None => fields,
            };
            rows.push(SourceRow {
                values,
                rowids: vec![Some(rowid)],
            });
        }
    }
    Ok(rows)
}

pub(in crate::exec) fn load_table(
    pager: &mut Pager,
    table_ref: &TableRef,
    filter: Option<&Expr>,
    order: &[(Expr, bool)],
    needed: Option<&NeededColumns>,
    reserve: JoinReserve,
) -> Result<Source> {
    let info = table_info(pager, table_ref)?;
    scan_table(pager, &info, filter, order, needed, reserve)
}

/// A probe derived from comparison constraints on one index.
#[derive(Clone)]
pub(in crate::exec) struct RangePlan {
    /// Leading index columns with no usable constraint, walked by skip-scan.
    skip: usize,
    /// Values fixed by equality on the index's leading columns.
    equality: Vec<Value>,
    /// Exclusive/inclusive lower bound on the first column after them.
    lower: Option<(Value, bool)>,
    /// Exclusive/inclusive upper bound on the first column after them.
    upper: Option<(Value, bool)>,
    /// An equality came from `IS NULL`, which SQLite costs like a range.
    null_equality: bool,
    /// A range constraint on a descending field: the whole prefix is scanned
    /// in index order and the WHERE clause filters it, so the row order still
    /// matches SQLite's descending index walk.
    descending_range: bool,
    /// An `IN` constraint: the prefix is scanned in index order and the WHERE
    /// clause keeps the listed values, matching SQLite's repeated seeks.
    in_list: bool,
}

impl RangePlan {
    fn seek_probe(&self) -> Vec<Value> {
        if self.skip > 0 {
            // A skip-scan has no fixed leading prefix to seek with: it walks
            // the index and repeats the probe for every skipped value.
            return Vec::new();
        }
        let mut probe = self.equality.clone();
        if !self.descending_range
            && let Some((lower, _)) = &self.lower
        {
            probe.push(lower.clone());
        }
        probe
    }

    /// Number of leading index columns walked without a constraint.
    pub(in crate::exec) fn skip(&self) -> usize {
        self.skip
    }

    fn has_range(&self) -> bool {
        self.lower.is_some() || self.upper.is_some()
    }

    /// Number of leading columns fixed by equality.
    pub(in crate::exec) fn equality_len(&self) -> usize {
        self.equality.len()
    }

    /// Lower bound and whether it is inclusive.
    pub(in crate::exec) fn lower(&self) -> Option<&(Value, bool)> {
        self.lower.as_ref()
    }

    /// Upper bound and whether it is inclusive.
    pub(in crate::exec) fn upper(&self) -> Option<&(Value, bool)> {
        self.upper.as_ref()
    }

    /// Whether an `IN` constraint drives this scan.
    pub(in crate::exec) fn in_list(&self) -> bool {
        self.in_list
    }
}

/// Columns a query reads, for deciding whether an index covers it.
#[derive(Clone, Default)]
pub(in crate::exec) struct NeededColumns {
    /// `*` or `table.*`: every column is read.
    wildcard: bool,
    /// Referenced column names, across every table (for covering-index checks).
    names: BTreeSet<String>,
    /// Unqualified column references, which may resolve against any table.
    unqualified: BTreeSet<String>,
    /// Qualified column references keyed by lower-case table name or alias.
    qualified: BTreeMap<String, BTreeSet<String>>,
    /// An expression the collector does not understand (window).
    unsupported: bool,
    /// Lower-case FROM names of the outer query, used to tell correlated
    /// subquery references from columns local to the subquery.
    outer_tables: BTreeSet<String>,
    /// Join-condition (`ON`/`USING`) columns without a table qualifier. They
    /// never appear in the planner's covering-index view of the query, but a
    /// projected row decode must still materialise them or join keys would
    /// read as NULL.
    cond_unqualified: BTreeSet<String>,
    /// Qualified join-condition columns, keyed by lower-case table name.
    cond_qualified: BTreeMap<String, BTreeSet<String>>,
    /// A join condition the collector cannot enumerate (e.g. `NATURAL`), so
    /// row projection has to fall back to decoding every column.
    cond_unsupported: bool,
}

impl NeededColumns {
    /// Collects the columns read by a single-table SELECT.
    pub(in crate::exec) fn collect(select: &Select) -> Self {
        let mut needed = Self::default();
        for table_ref in &select.from {
            let name = table_ref.display_name();
            if !name.is_empty() {
                needed.outer_tables.insert(name.to_ascii_lowercase());
            }
            // Join conditions are evaluated against the scanned rows, so the
            // columns they read have to survive a projected decode even though
            // they are not part of the planner's covering-index view.
            if table_ref.natural {
                needed.cond_unsupported = true;
            }
            match &table_ref.constraint {
                JoinConstraint::On(expr) => {
                    let mut cond = Self::default();
                    cond.add(expr);
                    if cond.wildcard || cond.unsupported {
                        needed.cond_unsupported = true;
                    }
                    needed.cond_unqualified.extend(cond.unqualified);
                    for (qualifier, names) in cond.qualified {
                        needed
                            .cond_qualified
                            .entry(qualifier)
                            .or_default()
                            .extend(names);
                    }
                }
                JoinConstraint::Using(columns) => {
                    needed.cond_unqualified.extend(columns.iter().cloned());
                }
                JoinConstraint::None => {}
            }
            // Table-valued function arguments are evaluated against the
            // earlier FROM rows, so the columns they read must survive scan
            // projection too.
            match &table_ref.source {
                TableSource::Function { args, .. }
                | TableSource::TableValuedFunction { args, .. } => {
                    for arg in args {
                        needed.add(arg);
                    }
                }
                _ => {}
            }
        }
        for item in &select.items {
            match item {
                SelectItem::Wildcard(_) => needed.wildcard = true,
                SelectItem::Expr { expr, .. } => needed.add(expr),
            }
        }
        if let Some(filter) = &select.filter {
            needed.add(filter);
        }
        for expr in &select.group_by {
            needed.add(expr);
        }
        if let Some(having) = &select.having {
            needed.add(having);
        }
        for term in &select.order_by {
            needed.add(&term.expr);
        }
        if !select.window_defs.is_empty() {
            needed.unsupported = true;
        }
        needed
    }

    fn add_column(&mut self, table: Option<&str>, name: &str) {
        self.names.insert(name.to_owned());
        match table {
            Some(qualifier) => {
                let (_, qualifier) = eval::outer_column_table(qualifier);
                self.qualified
                    .entry(qualifier.to_ascii_lowercase())
                    .or_default()
                    .insert(name.to_owned());
            }
            None => {
                self.unqualified.insert(name.to_owned());
            }
        }
    }

    fn add(&mut self, expr: &Expr) {
        match expr {
            Expr::Column { table, name } => {
                if name == "*" {
                    self.wildcard = true;
                } else {
                    self.add_column(table.as_deref(), name);
                }
            }
            Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => {}
            Expr::Unary { expr, .. }
            | Expr::Parenthesized(expr)
            | Expr::Collate { expr, .. }
            | Expr::Cast { expr, .. } => self.add(expr),
            Expr::Binary { left, right, .. } => {
                self.add(left);
                self.add(right);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.add(expr);
                self.add(low);
                self.add(high);
            }
            Expr::InList { expr, list, .. } => {
                self.add(expr);
                for item in list {
                    self.add(item);
                }
            }
            Expr::Function { args, order_by, .. } => {
                for arg in args {
                    // `count(*)` reads no column.
                    if let Expr::Column { name, .. } = arg
                        && name == "*"
                    {
                        continue;
                    }
                    self.add(arg);
                }
                // An aggregate with its own ORDER BY reads the ordering
                // columns too.
                for term in order_by {
                    self.add(&term.expr);
                }
            }
            Expr::Like {
                expr,
                pattern,
                escape,
            } => {
                self.add(expr);
                self.add(pattern);
                if let Some(escape) = escape {
                    self.add(escape);
                }
            }
            Expr::Case {
                base,
                whens,
                else_expr,
            } => {
                if let Some(base) = base {
                    self.add(base);
                }
                for (when, then) in whens {
                    self.add(when);
                    self.add(then);
                }
                if let Some(else_expr) = else_expr {
                    self.add(else_expr);
                }
            }
            Expr::Raise { message, .. } => {
                if let Some(message) = message {
                    self.add(message);
                }
            }
            Expr::Filter { function, filter } => {
                self.add(function);
                self.add(filter);
            }
            Expr::Subquery(query) => collect_query_columns(query, self),
            Expr::Exists { subquery, .. } => collect_query_columns(subquery, self),
            Expr::InSubquery { expr, subquery, .. } => {
                self.add(expr);
                collect_query_columns(subquery, self);
            }
            Expr::InTable { .. } | Expr::Row(_) | Expr::Window { .. } => self.unsupported = true,
        }
    }

    /// Whether `index` holds every value the query reads.
    pub(in crate::exec) fn covered_by(&self, info: &TableInfo, index: &IndexInfo) -> bool {
        if self.unsupported || self.cond_unsupported || info.without_rowid {
            return false;
        }
        if self.wildcard {
            // `*` reads every non-rowid column; rowid aliases come from the
            // index record's trailing rowid.
            for column in 0..info.columns.len() {
                if info.alias_indices.contains(&column) {
                    continue;
                }
                if !index.column_indices.contains(&column) {
                    return false;
                }
            }
        }
        // Join-condition columns (`ON`/`USING`) are read while matching rows,
        // so a covering index must contain them too.
        let cond_qualified = self.cond_qualified.values().flatten();
        for name in self.names.iter().chain(&self.cond_unqualified).chain(cond_qualified) {
            if let Some(column) = info
                .columns
                .iter()
                .position(|candidate| candidate.eq_ignore_ascii_case(name))
            {
                if info.alias_indices.contains(&column) {
                    // The rowid is the last field of every index record.
                    continue;
                }
                if !index.column_indices.contains(&column) {
                    return false;
                }
            } else if !eval::is_rowid_name(name) {
                return false;
            }
        }
        true
    }
}

/// Names of tables in a query, including nested derived tables.
fn collect_query_table_names(query: &Query, names: &mut BTreeSet<String>) {
    let select = match query {
        Query::Select(select) => select,
        Query::Compound(compound) => {
            for part in &compound.parts {
                collect_query_table_names(&Query::Select(part.clone()), names);
            }
            return;
        }
    };
    for table_ref in &select.from {
        let name = table_ref.display_name();
        if !name.is_empty() {
            names.insert(name.to_ascii_lowercase());
        }
        match &table_ref.source {
            TableSource::Subquery(inner) => collect_query_table_names(inner, names),
            TableSource::Join(tables) => {
                for table in tables {
                    let name = table.display_name();
                    if !name.is_empty() {
                        names.insert(name.to_ascii_lowercase());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Adds every column inside a subquery that may refer to the outer query to
/// the needed set. Columns qualified by a subquery-local table (or
/// unqualified columns when a local table shadows an outer name) are ignored.
fn collect_query_columns(query: &Query, needed: &mut NeededColumns) {
    let mut inner_tables = BTreeSet::new();
    collect_query_table_names(query, &mut inner_tables);
    let overlapping = needed
        .outer_tables
        .iter()
        .any(|name| inner_tables.contains(name));
    visit_query(query, &mut |table, name| {
        if name == "*" {
            return;
        }
        if let Some(qualifier) = table {
            if inner_tables.contains(&qualifier.to_ascii_lowercase()) {
                return;
            }
        } else if overlapping {
            return;
        }
        needed.add_column(table, name);
    });
}

/// Constraints gathered on one index column.
#[derive(Default)]
struct ColumnBounds {
    equality: Option<Value>,
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
    in_list: bool,
}

/// One comparison extracted from a WHERE conjunct.
#[derive(PartialEq)]
enum Comparison {
    Eq(Value),
    IsNull,
    Gt(Value),
    GtEq(Value),
    Lt(Value),
    LtEq(Value),
}

/// Name of a plain column operand, looking through parentheses and explicit
/// `COLLATE` wrappers (`a COLLATE NOCASE` still probes column `a`).
fn column_operand(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Column { name, .. } => Some(name.as_str()),
        Expr::Collate { expr, .. } | Expr::Parenthesized(expr) => column_operand(expr),
        _ => None,
    }
}

/// Reads `column <op> constant` (or the mirrored form) from a conjunct,
/// returning the column name, the comparison and its collation.
fn comparison_term<'a>(
    expr: &'a Expr,
    columns: &[String],
    collations: &[Collation],
) -> Option<(&'a str, Comparison, Collation)> {
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    if matches!(op, BinaryOp::And | BinaryOp::Or) {
        return None;
    }
    let collation = comparison_collation(left, right, columns, collations);
    let (column, op, value_expr) = if let Some(column) = column_operand(left) {
        (column, *op, &**right)
    } else {
        let column = column_operand(right)?;
        let flipped = match op {
            BinaryOp::Gt => BinaryOp::Lt,
            BinaryOp::GtEq => BinaryOp::LtEq,
            BinaryOp::Lt => BinaryOp::Gt,
            BinaryOp::LtEq => BinaryOp::GtEq,
            other => *other,
        };
        (column, flipped, &**left)
    };
    let value = eval_constant(value_expr).ok()?;
    let comparison = match op {
        BinaryOp::Eq => Comparison::Eq(value),
        BinaryOp::Is if value.is_null() => Comparison::IsNull,
        BinaryOp::Gt => Comparison::Gt(value),
        BinaryOp::GtEq => Comparison::GtEq(value),
        BinaryOp::Lt => Comparison::Lt(value),
        BinaryOp::LtEq => Comparison::LtEq(value),
        _ => return None,
    };
    Some((column, comparison, collation))
}

/// Tightens a lower bound with another one, keeping the strongest.
fn tighten_lower(
    current: Option<(Value, bool)>,
    value: Value,
    inclusive: bool,
    collation: Collation,
) -> (Value, bool) {
    let Some((existing, existing_inclusive)) = current else {
        return (value, inclusive);
    };
    match value.sort_cmp_with(&existing, collation) {
        Ordering::Greater => (value, inclusive),
        Ordering::Equal => (existing, existing_inclusive && inclusive),
        Ordering::Less => (existing, existing_inclusive),
    }
}

/// Tightens an upper bound with another one, keeping the strongest.
fn tighten_upper(
    current: Option<(Value, bool)>,
    value: Value,
    inclusive: bool,
    collation: Collation,
) -> (Value, bool) {
    let Some((existing, existing_inclusive)) = current else {
        return (value, inclusive);
    };
    match value.sort_cmp_with(&existing, collation) {
        Ordering::Less => (value, inclusive),
        Ordering::Equal => (existing, existing_inclusive && inclusive),
        Ordering::Greater => (existing, existing_inclusive),
    }
}

/// Derives an index range probe from the WHERE clause.
///
/// Only leading columns are usable: equalities extend the probe prefix, then
/// at most one column may carry range bounds. A range on a descending key
/// field is left to the full scan, which returns exactly the same rows.
#[allow(clippy::too_many_lines, clippy::single_match_else)]
fn range_plan(filter: &Expr, info: &TableInfo, index: &IndexInfo) -> Option<RangePlan> {
    if !index_applies(info, index, Some(filter)) {
        return None;
    }
    let mut bounds: Vec<Option<ColumnBounds>> =
        (0..index.column_indices.len()).map(|_| None).collect();
    let mut mark_descending = false;
    for conjunct in split_conjuncts(filter) {
        let conjunct = peel(conjunct);
        let in_operand = match conjunct {
            Expr::InList {
                expr, not: false, ..
            }
            | Expr::InSubquery {
                expr, not: false, ..
            } => Some(&**expr),
            _ => None,
        };
        if let Some(operand) = in_operand
            && let Some(name) = column_operand(operand)
            && let Some(position) = index_position(info, index, name)
            && index.key_info.field(position).collation
                == explicit_collation(operand)
                    .or_else(|| column_declared_collation(operand, &info.columns, &info.collations))
                    .unwrap_or_default()
        {
            bounds[position]
                .get_or_insert_with(ColumnBounds::default)
                .in_list = true;
            continue;
        }
        match conjunct {
            Expr::Between {
                expr,
                low,
                high,
                not: false,
            } => {
                let Some(name) = column_operand(expr) else {
                    continue;
                };
                let Some(position) = index_position(info, index, name) else {
                    continue;
                };
                let collation = comparison_collation(expr, low, &info.columns, &info.collations);
                if index.key_info.field(position).collation != collation {
                    continue;
                }
                let (Some(low), Some(high)) = (eval_constant(low).ok(), eval_constant(high).ok())
                else {
                    continue;
                };
                if low.is_null() || high.is_null() {
                    continue;
                }
                let affinity = info.affinities.get(index.column_indices[position]).copied();
                let low = eval::apply_optional_affinity(low, affinity);
                let high = eval::apply_optional_affinity(high, affinity);
                let descending = index.key_info.field(position).descending;
                if descending {
                    mark_descending = true;
                }
                let entry = bounds[position].get_or_insert_with(ColumnBounds::default);
                entry.lower = Some(tighten_lower(entry.lower.take(), low, true, collation));
                entry.upper = Some(tighten_upper(entry.upper.take(), high, true, collation));
            }
            _ => {
                let Some((name, comparison, collation)) =
                    comparison_term(conjunct, &info.columns, &info.collations)
                else {
                    continue;
                };
                let Some(position) = index_position(info, index, name) else {
                    continue;
                };
                if index.key_info.field(position).collation != collation {
                    continue;
                }
                let affinity = info.affinities.get(index.column_indices[position]).copied();
                let descending = index.key_info.field(position).descending;
                if descending
                    && matches!(
                        comparison,
                        Comparison::Gt(_)
                            | Comparison::GtEq(_)
                            | Comparison::Lt(_)
                            | Comparison::LtEq(_)
                    )
                {
                    mark_descending = true;
                }
                let entry = bounds[position].get_or_insert_with(ColumnBounds::default);
                match comparison {
                    Comparison::Eq(value) => {
                        entry.equality = Some(eval::apply_optional_affinity(value, affinity));
                    }
                    Comparison::IsNull => entry.equality = Some(Value::Null),
                    Comparison::Gt(value) => {
                        let value = eval::apply_optional_affinity(value, affinity);
                        if value.is_null() {
                            continue;
                        }
                        entry.lower =
                            Some(tighten_lower(entry.lower.take(), value, false, collation));
                    }
                    Comparison::GtEq(value) => {
                        let value = eval::apply_optional_affinity(value, affinity);
                        if value.is_null() {
                            continue;
                        }
                        entry.lower =
                            Some(tighten_lower(entry.lower.take(), value, true, collation));
                    }
                    Comparison::Lt(value) => {
                        let value = eval::apply_optional_affinity(value, affinity);
                        if value.is_null() {
                            continue;
                        }
                        entry.upper =
                            Some(tighten_upper(entry.upper.take(), value, false, collation));
                    }
                    Comparison::LtEq(value) => {
                        let value = eval::apply_optional_affinity(value, affinity);
                        if value.is_null() {
                            continue;
                        }
                        entry.upper =
                            Some(tighten_upper(entry.upper.take(), value, true, collation));
                    }
                }
            }
        }
    }

    // A plain range scan starts at the first column; a skip-scan starts at a
    // later column fixed by equality and walks the skipped prefix. SQLite only
    // considers the latter when the skipped prefix has few distinct values
    // (many rows per value), which `sqlite_stat1` reports.
    let mut best: Option<(RangePlan, (usize, bool, i64))> = None;
    for skip in 0..bounds.len() {
        if skip > 0
            && index_name(info, index)
                .and_then(|name| info.stats.index_prefix_rows(name, skip))
                .unwrap_or(0)
                < 18
        {
            continue;
        }
        let Some(mut plan) = assemble_range_plan(&bounds, skip) else {
            continue;
        };
        plan.descending_range = mark_descending;
        if plan.equality.is_empty() && !plan.has_range() && !plan.in_list && !plan.descending_range
        {
            continue;
        }
        let score = (
            plan.equality.len(),
            plan.has_range(),
            -estimate_range(info, index, &plan),
        );
        if best.as_ref().is_none_or(|(_, current)| score > *current) {
            best = Some((plan, score));
        }
    }
    best.map(|(plan, _)| plan)
}

/// Assembles the constraints used from `skip` onward into a [`RangePlan`].
///
/// Position `skip` must carry an equality (or `IN`) constraint for a
/// skip-scan; a plain scan may start with a range instead.
fn assemble_range_plan(bounds: &[Option<ColumnBounds>], skip: usize) -> Option<RangePlan> {
    let mut plan = RangePlan {
        skip,
        equality: Vec::new(),
        lower: None,
        upper: None,
        null_equality: false,
        descending_range: false,
        in_list: false,
    };
    let mut start = skip;
    if skip > 0 {
        let entry = bounds.get(skip)?.as_ref()?;
        if let Some(value) = &entry.equality {
            plan.null_equality |= value.is_null();
            plan.equality.push(value.clone());
        } else if entry.in_list {
            plan.in_list = true;
        } else {
            return None;
        }
        start = skip + 1;
    }
    for entry in bounds.iter().skip(start) {
        let Some(entry) = entry else { break };
        if let Some(value) = &entry.equality {
            plan.null_equality |= value.is_null();
            plan.equality.push(value.clone());
        } else {
            plan.lower.clone_from(&entry.lower);
            plan.upper.clone_from(&entry.upper);
            plan.in_list |= entry.in_list;
            break;
        }
    }
    Some(plan)
}

/// Position of `name` among an index's key columns.
fn index_position(info: &TableInfo, index: &IndexInfo, name: &str) -> Option<usize> {
    let column = info
        .columns
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name))?;
    index.column_indices.iter().position(|&key| key == column)
}

/// Index name of an index, from the schema entries `table_info` recorded.
pub(in crate::exec) fn index_name<'a>(info: &'a TableInfo, index: &IndexInfo) -> Option<&'a str> {
    info.index_names
        .iter()
        .find(|(root, _)| *root == index.root)
        .map(|(_, name)| name.as_str())
}

/// Estimated rows a range probe visits, from `sqlite_stat1` when available.
fn estimate_range(info: &TableInfo, index: &IndexInfo, plan: &RangePlan) -> i64 {
    let name = index_name(info, index);
    let entries = name
        .and_then(|name| info.stats.index_prefix_rows(name, 0))
        .or_else(|| info.stats.table_rows(&info.source_name))
        .unwrap_or(1_000_000);
    let base = if plan.skip > 0 {
        // Each skipped value costs one seek, then the equality prefix is
        // probed: charge both the number of seeks and the matching rows.
        let per_prefix = name
            .and_then(|name| info.stats.index_prefix_rows(name, plan.skip))
            .unwrap_or(entries)
            .max(1);
        let seeks = (entries + per_prefix - 1) / per_prefix;
        let matches = name
            .and_then(|name| {
                info.stats
                    .index_prefix_rows(name, plan.skip + plan.equality.len())
            })
            .unwrap_or(1);
        seeks.saturating_add(matches)
    } else if !plan.equality.is_empty() {
        name.and_then(|name| {
            info.stats
                .equality_rows(name, &index.key_info, &plan.equality)
        })
        .or_else(|| name.and_then(|name| info.stats.index_prefix_rows(name, plan.equality.len())))
        .unwrap_or(entries)
    } else {
        name.and_then(|name| info.stats.index_prefix_rows(name, 0))
            .unwrap_or(entries)
    };
    if plan.has_range() {
        (base / 4).max(1)
    } else {
        base
    }
}

/// Chooses the most selective usable index probe: most equality columns
/// first, then a range/IN constraint, then the smallest estimated row count,
/// then a covering index, a narrower index, and finally the index created
/// last (SQLite's tie-breaking order).
#[allow(clippy::type_complexity)]
pub(in crate::exec) fn best_index_range<'a>(
    filter: &Expr,
    info: &'a TableInfo,
    needed: Option<&NeededColumns>,
    order: Option<&[(Expr, bool)]>,
) -> Option<(&'a IndexInfo, RangePlan)> {
    let mut best: Option<(&IndexInfo, RangePlan, (usize, i64, i64, i64, i64, i64, i64))> = None;
    let analyzed = info.stats.table_rows(&info.source_name).is_some();
    for (position, index) in info.indexes.iter().enumerate() {
        let Some(plan) = range_plan(filter, info, index) else {
            continue;
        };
        let covered = needed.is_some_and(|needed| needed.covered_by(info, index));
        let constrained = plan.has_range() || plan.in_list;
        let order_match = order
            .and_then(|order| index_order_match(index, Some(&plan), order, info))
            .map_or(0, |(_, matched)| matched as i64);
        // With ANALYZE data SQLite penalizes wider indexes; without it, a
        // pure range/IS NULL still prefers the narrower index while plain
        // equality and IN ties go to the newest matching index.
        let width = if analyzed || plan.null_equality || (plan.equality.is_empty() && !plan.in_list)
        {
            -(index.column_indices.len() as i64)
        } else {
            0
        };
        let score = (
            plan.equality.len(),
            i64::from(constrained),
            order_match,
            -estimate_range(info, index, &plan),
            i64::from(covered),
            width,
            position as i64,
        );
        if best.as_ref().is_none_or(|(_, _, current)| score > *current) {
            best = Some((index, plan, score));
        }
    }
    best.map(|(index, plan, _)| (index, plan))
}

/// One branch of an OR-by-union plan.
pub(in crate::exec) enum OrProbe<'a> {
    /// Probe an index with a range plan.
    Index(&'a IndexInfo, RangePlan),
    /// Walk a rowid range (including the INTEGER PRIMARY KEY).
    Rowid {
        start: Option<i64>,
        end: Option<i64>,
    },
}

/// Strips redundant parentheses around an expression.
fn peel(expr: &Expr) -> &Expr {
    match expr {
        Expr::Parenthesized(inner) => peel(inner),
        _ => expr,
    }
}

/// Splits a WHERE clause at top-level `OR`s.
fn split_disjuncts(expr: &Expr) -> Vec<&Expr> {
    match peel(expr) {
        Expr::Binary {
            left,
            op: BinaryOp::Or,
            right,
        } => {
            let mut branches = split_disjuncts(left);
            branches.extend(split_disjuncts(right));
            branches
        }
        other => vec![other],
    }
}

/// Branch plans for SQLite's OR-by-union optimization, or `None` when any
/// branch cannot use an index.
///
/// Branches probing the same index through one equality column are merged
/// into a single `IN`-style scan, which SQLite also does.
pub(in crate::exec) fn or_probes<'a>(
    filter: &Expr,
    info: &'a TableInfo,
    needed: Option<&NeededColumns>,
) -> Option<Vec<OrProbe<'a>>> {
    let branches = split_disjuncts(filter);
    if branches.len() < 2 {
        return None;
    }
    let mut probes = Vec::with_capacity(branches.len());
    for branch in branches {
        if let Some((index, plan)) = best_index_range(branch, info, needed, None) {
            probes.push(OrProbe::Index(index, plan));
        } else if let Some((start, end)) = rowid_bounds(branch, info) {
            probes.push(OrProbe::Rowid { start, end });
        } else {
            return None;
        }
    }
    if let Some(OrProbe::Index(first_index, first_plan)) = probes.first() {
        let merge = probes.len() >= 2
            && probes.iter().all(|probe| match probe {
                OrProbe::Index(index, plan) => {
                    index.root == first_index.root
                        && plan.skip == first_plan.skip
                        && plan.equality.len() == 1
                        && plan.lower.is_none()
                        && plan.upper.is_none()
                        && !plan.in_list
                }
                OrProbe::Rowid { .. } => false,
            });
        if merge {
            let mut plan = first_plan.clone();
            plan.equality.clear();
            plan.in_list = true;
            return Some(vec![OrProbe::Index(first_index, plan)]);
        }
    }
    Some(probes)
}

/// Longest leading prefix of `order` that `index` can supply (on its own or
/// reversed), returning whether the index must be walked backwards and how
/// many non-constant ORDER BY terms matched.
///
/// Equality constraints on leading index columns are a fixed prefix, so
/// ORDER BY may start matching after them: `WHERE a = 1 ORDER BY b DESC` can
/// walk an `(a, b)` index backwards.
fn index_order_match(
    index: &IndexInfo,
    plan: Option<&RangePlan>,
    order: &[(Expr, bool)],
    info: &TableInfo,
) -> Option<(bool, usize)> {
    let offset = match plan {
        Some(plan) if plan.skip == 0 => plan.equality.len(),
        _ => 0,
    };
    let effective: Vec<&(Expr, bool)> = order
        .iter()
        .filter(|(expr, _)| !order_term_constant(expr, info, index, plan))
        .collect();
    if effective.is_empty() {
        return None;
    }
    let mut reverse: Option<bool> = None;
    let mut matched = 0usize;
    for (position, (expr, descending)) in effective.iter().enumerate() {
        let position = offset + position;
        let Some(column) = order_term_column(expr, info) else {
            break;
        };
        if index.column_indices.get(position) != Some(&column) {
            break;
        }
        let term_collation = explicit_collation(expr)
            .or_else(|| info.collations.get(column).copied())
            .unwrap_or_default();
        if index.key_info.field(position).collation != term_collation {
            break;
        }
        let needs_reverse = *descending != index.key_info.field(position).descending;
        match reverse {
            None => reverse = Some(needs_reverse),
            Some(current) if current == needs_reverse => {}
            Some(_) => break,
        }
        matched += 1;
    }
    if matched == 0 {
        None
    } else {
        Some((reverse.unwrap_or(false), matched))
    }
}

/// Whether ORDER BY can read rows straight from an index, and whether that
/// means walking it backwards.
pub(in crate::exec) fn order_index<'a>(
    order: &[(Expr, bool)],
    info: &'a TableInfo,
    range: Option<(&IndexInfo, &RangePlan)>,
    filter: Option<&Expr>,
    needed: Option<&NeededColumns>,
) -> Option<(&'a IndexInfo, bool)> {
    if order.is_empty() {
        return None;
    }
    let mut best: Option<(&IndexInfo, bool, usize, bool, i64, usize)> = None;
    for (position, index) in info.indexes.iter().enumerate() {
        if !index_applies(info, index, filter) {
            continue;
        }
        if let Some((range_index, _)) = range
            && range_index.root != index.root
        {
            continue;
        }
        let plan = range.map(|(_, plan)| plan);
        let Some((reverse, matched_len)) = index_order_match(index, plan, order, info) else {
            continue;
        };
        let covered = needed.is_some_and(|needed| needed.covered_by(info, index));
        let width = index.column_indices.len() as i64;
        let score = (matched_len, covered, -width, position);
        if best
            .as_ref()
            .is_none_or(|(_, _, best_len, best_cov, best_width, best_pos)| {
                score > (*best_len, *best_cov, *best_width, *best_pos)
            })
        {
            best = Some((index, reverse, matched_len, covered, width, position));
        }
    }
    best.map(|(index, reverse, _, _, _, _)| (index, reverse))
}

/// Whether `index` (with an optional equality/range `plan`) already visits
/// rows in an order that satisfies `order` (in either direction), with fixed
/// equality terms treated as constant.
pub(in crate::exec) fn index_orders_terms(
    index: &IndexInfo,
    plan: Option<&RangePlan>,
    order: &[(Expr, bool)],
    info: &TableInfo,
) -> bool {
    if order.is_empty() {
        return true;
    }
    let effective = order
        .iter()
        .filter(|(expr, _)| !order_term_constant(expr, info, index, plan))
        .count();
    if effective == 0 {
        return true;
    }
    index_order_match(index, plan, order, info).is_some_and(|(_, matched)| matched == effective)
}

/// Preferred index for a covering scan when no range or order forces one:
/// the narrowest covering index, preferring the one created last on ties.
///
/// A full table scan only uses an index when it is narrower than the stored
/// table (fewer index columns than non-rowid columns): SQLite still scans
/// the table when the index is just as wide.
pub(in crate::exec) fn preferred_covering_index<'a>(
    info: &'a TableInfo,
    needed: &NeededColumns,
    filter: Option<&Expr>,
) -> Option<&'a IndexInfo> {
    let stored_columns = (0..info.columns.len())
        .filter(|column| !info.alias_indices.contains(column))
        .count();
    info.indexes
        .iter()
        .rev()
        .filter(|index| {
            needed.covered_by(info, index)
                && index.column_indices.len() < stored_columns
                && index_applies(info, index, filter)
        })
        .min_by_key(|index| index.column_indices.len())
}

/// Column of a plain column reference, honoring a table qualifier and
/// looking through `COLLATE`/parentheses.
fn order_term_column(expr: &Expr, info: &TableInfo) -> Option<usize> {
    match expr {
        Expr::Collate { expr, .. } | Expr::Parenthesized(expr) => order_term_column(expr, info),
        Expr::Column { table, name } => {
            if let Some(qualifier) = table
                && !qualifier.eq_ignore_ascii_case(&info.name)
            {
                return None;
            }
            info.columns
                .iter()
                .position(|candidate| candidate.eq_ignore_ascii_case(name))
        }
        _ => None,
    }
}

/// Whether an equality in `plan` fixes this ORDER BY term to one value, which
/// makes the term constant and already ordered.
fn order_term_constant(
    expr: &Expr,
    info: &TableInfo,
    index: &IndexInfo,
    plan: Option<&RangePlan>,
) -> bool {
    let Some(plan) = plan else {
        return false;
    };
    let Some(column) = order_term_column(expr, info) else {
        return false;
    };
    (plan.skip..plan.skip + plan.equality.len())
        .any(|position| index.column_indices.get(position) == Some(&column))
}

/// How many leading ORDER BY terms are already satisfied, counting constant
/// terms and the longest index-ordered prefix. Used for the plan wording.
pub(in crate::exec) fn order_prefix_len(
    order: &[(Expr, bool)],
    info: &TableInfo,
    range: Option<(&IndexInfo, &RangePlan)>,
) -> usize {
    let mut best = 0;
    for index in &info.indexes {
        if let Some((range_index, _)) = range
            && range_index.root != index.root
        {
            continue;
        }
        let plan = range.map(|(_, plan)| plan);
        let mut position = match plan {
            Some(plan) if plan.skip == 0 => plan.equality.len(),
            _ => 0,
        };
        let mut count = 0;
        for (expr, _) in order {
            if order_term_constant(expr, info, index, plan) {
                count += 1;
                continue;
            }
            let Some(column) = order_term_column(expr, info) else {
                break;
            };
            if index.column_indices.get(position) != Some(&column) {
                break;
            }
            let term_collation = explicit_collation(expr)
                .or_else(|| info.collations.get(column).copied())
                .unwrap_or_default();
            if index.key_info.field(position).collation != term_collation {
                break;
            }
            position += 1;
            count += 1;
        }
        best = best.max(count);
    }
    best
}

/// Rowids of an index range (or of the whole index), in index order.
fn index_rowids(
    pager: &mut Pager,
    index: &IndexInfo,
    plan: Option<&RangePlan>,
) -> Result<Vec<i64>> {
    Ok(index_entries(pager, index, plan)?
        .into_iter()
        .map(|(rowid, _)| rowid)
        .collect())
}

/// `(rowid, key values)` of an index range (or of the whole index), in index
/// order.
fn index_entries(
    pager: &mut Pager,
    index: &IndexInfo,
    plan: Option<&RangePlan>,
) -> Result<Vec<(i64, Vec<Value>)>> {
    let probe = plan.map(RangePlan::seek_probe).unwrap_or_default();
    let encoding = pager.header().text_encoding;
    let mut cursor = IndexCursor::seek_with_key_info(pager, index.root, &probe, &index.key_info)?;
    let mut entries = Vec::new();
    while let Some(entry) = cursor.next_row_ref() {
        let values = record::parse_with(&entry?, encoding)?;
        if let Some(plan) = plan {
            let skip = plan.skip;
            if !plan.equality.is_empty()
                && compare_key_suffix(&index.key_info, skip, &plan.equality, &values)
                    != Ordering::Equal
            {
                // A skip-scan visits other skipped values later; a plain scan
                // has left the equality prefix for good.
                if skip > 0 {
                    continue;
                }
                break;
            }
            if !plan.descending_range {
                if let Some((lower, inclusive)) = &plan.lower {
                    let mut bound = plan.equality.clone();
                    bound.push(lower.clone());
                    let ordering = compare_key_suffix(&index.key_info, skip, &bound, &values);
                    // `Greater` means the entry sorts before the bound (only
                    // possible without a seek), `Equal` is the bound itself.
                    if ordering == Ordering::Greater || (ordering == Ordering::Equal && !inclusive)
                    {
                        continue;
                    }
                }
                if let Some((upper, inclusive)) = &plan.upper {
                    let mut bound = plan.equality.clone();
                    bound.push(upper.clone());
                    match compare_key_suffix(&index.key_info, skip, &bound, &values) {
                        Ordering::Less => {
                            if skip > 0 {
                                continue;
                            }
                            break;
                        }
                        Ordering::Equal if !inclusive => {
                            if skip > 0 {
                                continue;
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        match values.last() {
            Some(Value::Integer(rowid)) => entries.push((*rowid, values)),
            _ => return Err(Error::InvalidDatabase("index entry without a rowid")),
        }
    }
    Ok(entries)
}

/// Compares a bound against an index entry starting at key field `offset`,
/// honoring that field's collation and sort direction.
fn compare_key_suffix(
    key_info: &crate::storage::keyinfo::KeyInfo,
    offset: usize,
    bound: &[Value],
    values: &[Value],
) -> Ordering {
    for (position, value) in bound.iter().enumerate() {
        let index = offset + position;
        let Some(cell) = values.get(index) else {
            return Ordering::Greater;
        };
        let field = key_info.field(index);
        let mut ordering = value.sort_cmp_with_encoding(cell, field.collation, key_info.encoding());
        if field.descending {
            ordering = ordering.reverse();
        }
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// Reads a table through an index that covers every column the query needs,
/// without touching the table b-tree. `None` when the chosen index does not
/// cover the query.
#[allow(clippy::type_complexity)]
fn covering_scan(
    pager: &mut Pager,
    info: &TableInfo,
    filter: Option<&Expr>,
    order: &[(Expr, bool)],
    needed: &NeededColumns,
) -> Result<Option<Vec<(i64, Vec<Value>)>>> {
    if info.without_rowid {
        return Ok(None);
    }
    let range = filter.and_then(|filter| best_index_range(filter, info, Some(needed), Some(order)));
    let ordered = order_index(
        order,
        info,
        range.as_ref().map(|(index, plan)| (*index, plan)),
        filter,
        Some(needed),
    );
    let chosen = if let Some((index, plan)) = &range {
        let reverse = ordered
            .as_ref()
            .is_some_and(|(ordered, reverse)| *reverse && ordered.root == index.root);
        Some((*index, Some(plan), reverse))
    } else if let Some((index, reverse)) = &ordered {
        Some((*index, None, *reverse))
    } else {
        preferred_covering_index(info, needed, filter).map(|index| (index, None, false))
    };
    let Some((index, plan, reverse)) = chosen else {
        return Ok(None);
    };
    if !needed.covered_by(info, index) {
        return Ok(None);
    }
    let mut entries = index_entries(pager, index, plan)?;
    if reverse {
        entries.reverse();
    }
    let mut rows = Vec::with_capacity(entries.len());
    for (rowid, key) in entries {
        let mut values = vec![Value::Null; info.columns.len()];
        for (position, &column) in index.column_indices.iter().enumerate() {
            if let Some(value) = key.get(position) {
                // SQLite stores integral reals as integers and restores them
                // for REAL-affinity columns on read.
                values[column] = match value {
                    Value::Integer(integer) if info.affinities[column] == Affinity::Real => {
                        Value::Real(*integer as f64)
                    }
                    value => value.clone(),
                };
            }
        }
        for &alias in &info.alias_indices {
            values[alias] = Value::Integer(rowid);
        }
        rows.push((rowid, values));
    }
    Ok(Some(rows))
}

/// Fetches rows through an index range, optionally in reverse index order,
/// decoding only the columns selected by `mask` when projection is safe.
#[allow(clippy::too_many_arguments)]
fn index_scan_rows(
    pager: &mut Pager,
    index: &IndexInfo,
    plan: Option<&RangePlan>,
    info: &TableInfo,
    reverse: bool,
    mask: Option<&[bool]>,
    scratch: Option<&super::super::ProjectedDecodeScratch>,
    decode_any: bool,
    reserve: usize,
) -> Result<Vec<(i64, Vec<Value>)>> {
    let mut rowids = index_rowids(pager, index, plan)?;
    if reverse {
        rowids.reverse();
    }
    let encoding = pager.header().text_encoding;
    let mut rows = Vec::with_capacity(rowids.len());
    for rowid in rowids {
        table::check_root_page(pager, info.root)?;
        let mut cursor = crate::storage::btree::TableCursor::seek(pager, info.root, rowid)?;
        match cursor.next_row_ref() {
            Some(Ok((found, payload))) if found == rowid => {
                let values = decode_scan_row(
                    info, encoding, mask, scratch, decode_any, &payload, rowid, reserve,
                )?;
                rows.push((rowid, values));
            }
            Some(Ok(_)) | None => {}
            Some(Err(err)) => return Err(err),
        }
    }
    Ok(rows)
}

/// Expands CTEs and views in a query before it runs, then flattens simple
/// derived tables into the outer query.
pub(in crate::exec) fn normalize_select(pager: &mut Pager, select: &mut Select) -> Result<()> {
    let mut resolver = CteResolver::default();
    resolver.resolve_select(select)?;
    resolve_views(pager, select)?;
    flatten_derived_tables(pager, select)
}

/// Flattens simple `FROM (SELECT ...)` subqueries into the outer SELECT.
///
/// Only subqueries that cannot change the row set are flattened: a single
/// base table, no DISTINCT/GROUP BY/HAVING/window/aggregate/LIMIT, and a
/// resolvable result column list. Outer references to the subquery's column
/// names are rewritten to the underlying expressions.
fn flatten_derived_tables(pager: &mut Pager, select: &mut Select) -> Result<()> {
    loop {
        let mut changed = false;
        for position in 0..select.from.len() {
            // A view body is not correlated with the enclosing query, so it
            // keeps its own scope instead of being flattened into it.
            if select.from[position].is_view {
                continue;
            }
            // Flatten nested derived tables from the inside out first.
            if let TableSource::Subquery(query) = &mut select.from[position].source
                && let Query::Select(inner) = query.as_mut()
                && !inner.from.is_empty()
            {
                flatten_derived_tables(pager, inner)?;
            }
            if flatten_derived_table(pager, select, position) {
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn flatten_derived_table(pager: &mut Pager, select: &mut Select, position: usize) -> bool {
    if select.from.len() != 1 {
        // Joining a flattened base table back in would expose its table name
        // and columns outside the derived table's namespace.
        return false;
    }
    let outer_ref = select.from[position].clone();
    let TableSource::Subquery(query) = &outer_ref.source else {
        return false;
    };
    let Query::Select(sub) = query.as_ref() else {
        return false;
    };
    if sub.with.is_some()
        || sub.values.is_some()
        || sub.distinct
        || !sub.group_by.is_empty()
        || sub.having.is_some()
        || !sub.window_defs.is_empty()
        || sub.from.len() != 1
    {
        return false;
    }
    if !sub.order_by.is_empty() && is_aggregate_query(select) {
        // The inner ORDER BY feeds the aggregate's input (for example
        // group_concat); materialize it instead of sorting after grouping.
        return false;
    }
    let has_limit = sub.limit.is_some() || sub.offset.is_some();
    if has_limit {
        // LIMIT can only move to the outer query when the outer query is a
        // plain wrapper around the subquery.
        let plain_wrapper = select.from.len() == 1
            && select.filter.is_none()
            && select.order_by.is_empty()
            && select.group_by.is_empty()
            && select.having.is_none()
            && !select.distinct
            && select.window_defs.is_empty()
            && !is_aggregate_query(select)
            && select.limit.is_none()
            && select.offset.is_none();
        if !plain_wrapper {
            return false;
        }
    }
    let inner_ref = &sub.from[0];
    if !matches!(inner_ref.source, TableSource::Table(_))
        || inner_ref.join != JoinKind::Plain
        || inner_ref.natural
        || !matches!(inner_ref.constraint, JoinConstraint::None)
        || !inner_ref.column_aliases.is_empty()
    {
        return false;
    }
    let Ok(inner_info) = table_info(pager, inner_ref) else {
        return false;
    };
    let inner_alias = inner_ref.display_name().to_owned();
    let mut outputs: Vec<(String, Expr)> = Vec::new();
    for item in &sub.items {
        match item {
            SelectItem::Wildcard(qualifier) => {
                if let Some(qualifier) = qualifier
                    && !qualifier.eq_ignore_ascii_case(&inner_alias)
                    && !qualifier.eq_ignore_ascii_case(&inner_info.name)
                {
                    return false;
                }
                for column in &inner_info.columns {
                    outputs.push((
                        column.clone(),
                        Expr::Column {
                            table: (!inner_alias.is_empty()).then(|| inner_alias.clone()),
                            name: column.clone(),
                        },
                    ));
                }
            }
            SelectItem::Expr { expr, alias } => {
                if contains_aggregate(expr) || contains_window(expr) {
                    return false;
                }
                let Some(name) = alias.clone().or_else(|| match expr {
                    Expr::Column { name, .. } => Some(name.clone()),
                    _ => None,
                }) else {
                    return false;
                };
                outputs.push((name, expr.clone()));
            }
        }
    }
    if outputs.is_empty() {
        return false;
    }
    if !outer_ref.column_aliases.is_empty() {
        if outer_ref.column_aliases.len() != outputs.len() {
            return false;
        }
        for (output, name) in outputs.iter_mut().zip(&outer_ref.column_aliases) {
            output.0.clone_from(name);
        }
    }
    let outer_alias = outer_ref.alias.clone();
    let columns_allowed = |expr: &Expr| {
        expr_columns_match_outputs(expr, &outputs, outer_alias.as_deref(), &inner_alias)
    };
    let mut outer_valid = true;
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            outer_valid &= columns_allowed(expr);
        }
    }
    for expr in select
        .filter
        .iter()
        .chain(&select.group_by)
        .chain(select.having.iter())
        .chain(select.order_by.iter().map(|term| &term.expr))
    {
        outer_valid &= columns_allowed(expr);
    }
    if !outer_valid {
        // A reference to a column the derived table does not expose (for
        // example `rowid` or a dropped base column) must still be rejected by
        // the normal derived-table path, not silently resolved after
        // flattening.
        return false;
    }

    let resolve = |table: Option<&str>, name: &str| -> Option<Expr> {
        let matches_table = match table {
            Some(qualifier) => {
                outer_alias
                    .as_ref()
                    .is_some_and(|alias| alias.eq_ignore_ascii_case(qualifier))
                    || (outer_alias.is_none() && inner_alias.eq_ignore_ascii_case(qualifier))
            }
            None => true,
        };
        if !matches_table {
            return None;
        }
        outputs
            .iter()
            .find(|(output, _)| output.eq_ignore_ascii_case(name))
            .map(|(_, expr)| expr.clone())
    };

    let mut new_items = Vec::new();
    for item in std::mem::take(&mut select.items) {
        match item {
            SelectItem::Wildcard(_) => {
                for (name, expr) in &outputs {
                    // The output expression already reads the inner table's
                    // columns, so it is not rewritten here: a column whose
                    // name matches an output name would otherwise be
                    // replaced by the output expression itself.
                    new_items.push(SelectItem::Expr {
                        expr: expr.clone(),
                        alias: Some(name.clone()),
                    });
                }
            }
            SelectItem::Expr { expr, alias } => {
                let original = alias.clone().or_else(|| match &expr {
                    Expr::Column { name, .. } => Some(name.clone()),
                    _ => None,
                });
                let rewritten = rewrite_expr(&expr, &resolve);
                let new_alias = if alias.is_none()
                    && original
                        .as_deref()
                        .is_some_and(|name| output_name(&rewritten) != name)
                {
                    original
                } else {
                    alias
                };
                new_items.push(SelectItem::Expr {
                    expr: rewritten,
                    alias: new_alias,
                });
            }
        }
    }
    select.items = new_items;
    if let Some(filter) = &select.filter {
        select.filter = Some(rewrite_expr(filter, &resolve));
    }
    if let Some(inner_filter) = &sub.filter {
        select.filter = Some(match select.filter.take() {
            Some(outer_filter) => Expr::Binary {
                left: Box::new(inner_filter.clone()),
                op: BinaryOp::And,
                right: Box::new(outer_filter),
            },
            None => inner_filter.clone(),
        });
    }
    for expr in &mut select.group_by {
        *expr = rewrite_expr(expr, &resolve);
    }
    if let Some(having) = &select.having {
        select.having = Some(rewrite_expr(having, &resolve));
    }
    for term in &mut select.order_by {
        term.expr = rewrite_expr(&term.expr, &resolve);
    }
    if let Some(limit) = &select.limit {
        select.limit = Some(rewrite_expr(limit, &resolve));
    }
    if let Some(offset) = &select.offset {
        select.offset = Some(rewrite_expr(offset, &resolve));
    }
    for def in &mut select.window_defs {
        rewrite_window_spec(&mut def.spec, &resolve);
    }
    if select.order_by.is_empty() && !sub.order_by.is_empty() {
        for term in &sub.order_by {
            if let Ok(expr) = resolve_order_expr(&term.expr, sub) {
                select.order_by.push(OrderTerm {
                    expr: rewrite_expr(&expr, &resolve),
                    ..term.clone()
                });
            }
        }
    }
    if has_limit {
        select.limit.clone_from(&sub.limit);
        select.offset.clone_from(&sub.offset);
    }
    for (index, table) in select.from.iter_mut().enumerate() {
        if index == position {
            continue;
        }
        if let Some(on) = &table.on {
            table.on = Some(rewrite_expr(on, &resolve));
        }
        if let JoinConstraint::On(expr) = &table.constraint {
            let rewritten = rewrite_expr(expr, &resolve);
            table.constraint = JoinConstraint::On(rewritten);
        }
    }

    let mut replacement = inner_ref.clone();
    replacement.join = outer_ref.join;
    replacement.natural = outer_ref.natural;
    replacement.constraint = outer_ref.constraint.clone();
    replacement.on.clone_from(&outer_ref.on);
    if replacement.on.is_some() {
        replacement.on = replacement.on.as_ref().map(|on| rewrite_expr(on, &resolve));
    }
    if let JoinConstraint::On(expr) = &replacement.constraint {
        let rewritten = rewrite_expr(expr, &resolve);
        replacement.constraint = JoinConstraint::On(rewritten);
    }
    replacement.indexed_by.clone_from(&outer_ref.indexed_by);
    select.from[position] = replacement;
    true
}

/// Whether every column reference in an outer expression names one of the
/// derived table's output columns.
#[allow(clippy::too_many_lines)]
fn expr_columns_match_outputs(
    expr: &Expr,
    outputs: &[(String, Expr)],
    outer_alias: Option<&str>,
    inner_alias: &str,
) -> bool {
    match expr {
        Expr::Column { table, name } => {
            if name == "*" {
                return true;
            }
            let table_matches = match table {
                None => true,
                Some(qualifier) => {
                    outer_alias.is_some_and(|alias| alias.eq_ignore_ascii_case(qualifier))
                        || (outer_alias.is_none() && inner_alias.eq_ignore_ascii_case(qualifier))
                }
            };
            table_matches
                && outputs
                    .iter()
                    .any(|(output, _)| output.eq_ignore_ascii_case(name))
        }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => {
            expr_columns_match_outputs(expr, outputs, outer_alias, inner_alias)
        }
        Expr::Binary { left, right, .. } => {
            expr_columns_match_outputs(left, outputs, outer_alias, inner_alias)
                && expr_columns_match_outputs(right, outputs, outer_alias, inner_alias)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_columns_match_outputs(expr, outputs, outer_alias, inner_alias)
                && expr_columns_match_outputs(low, outputs, outer_alias, inner_alias)
                && expr_columns_match_outputs(high, outputs, outer_alias, inner_alias)
        }
        Expr::InList { expr, list, .. } => {
            expr_columns_match_outputs(expr, outputs, outer_alias, inner_alias)
                && list
                    .iter()
                    .all(|item| expr_columns_match_outputs(item, outputs, outer_alias, inner_alias))
        }
        Expr::Function { args, .. } => args
            .iter()
            .all(|arg| expr_columns_match_outputs(arg, outputs, outer_alias, inner_alias)),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            expr_columns_match_outputs(expr, outputs, outer_alias, inner_alias)
                && expr_columns_match_outputs(pattern, outputs, outer_alias, inner_alias)
                && escape.as_ref().is_none_or(|escape| {
                    expr_columns_match_outputs(escape, outputs, outer_alias, inner_alias)
                })
        }
        Expr::InSubquery { expr, subquery, .. } => {
            expr_columns_match_outputs(expr, outputs, outer_alias, inner_alias)
                && !query_references_output(subquery, outputs, outer_alias, inner_alias)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            expr_columns_match_outputs(expr, outputs, outer_alias, inner_alias)
                && function_args.as_ref().is_none_or(|args| {
                    args.iter().all(|arg| {
                        expr_columns_match_outputs(arg, outputs, outer_alias, inner_alias)
                    })
                })
        }
        Expr::Row(items) => items
            .iter()
            .all(|item| expr_columns_match_outputs(item, outputs, outer_alias, inner_alias)),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_ref().is_none_or(|base| {
                expr_columns_match_outputs(base, outputs, outer_alias, inner_alias)
            }) && whens.iter().all(|(when, then)| {
                expr_columns_match_outputs(when, outputs, outer_alias, inner_alias)
                    && expr_columns_match_outputs(then, outputs, outer_alias, inner_alias)
            }) && else_expr.as_ref().is_none_or(|expr| {
                expr_columns_match_outputs(expr, outputs, outer_alias, inner_alias)
            })
        }
        Expr::Raise { message, .. } => message.as_ref().is_none_or(|message| {
            expr_columns_match_outputs(message, outputs, outer_alias, inner_alias)
        }),
        Expr::Filter { function, filter } => {
            expr_columns_match_outputs(function, outputs, outer_alias, inner_alias)
                && expr_columns_match_outputs(filter, outputs, outer_alias, inner_alias)
        }
        Expr::Window {
            function, filter, ..
        } => {
            expr_columns_match_outputs(function, outputs, outer_alias, inner_alias)
                && filter.as_ref().is_none_or(|filter| {
                    expr_columns_match_outputs(filter, outputs, outer_alias, inner_alias)
                })
        }
        Expr::Subquery(query) => !query_references_output(query, outputs, outer_alias, inner_alias),
        Expr::Exists { subquery, .. } => {
            !query_references_output(subquery, outputs, outer_alias, inner_alias)
        }
    }
}

/// Whether a nested subquery refers to a column exposed by the derived table
/// being flattened (which would require rewriting inside the nested query).
fn query_references_output(
    query: &Query,
    outputs: &[(String, Expr)],
    outer_alias: Option<&str>,
    inner_alias: &str,
) -> bool {
    let mut found = false;
    visit_query(query, &mut |table, name| {
        if name == "*" {
            return;
        }
        let table_matches = match table {
            None => true,
            Some(qualifier) => {
                outer_alias.is_some_and(|alias| alias.eq_ignore_ascii_case(qualifier))
                    || (outer_alias.is_none() && inner_alias.eq_ignore_ascii_case(qualifier))
            }
        };
        if table_matches
            && outputs
                .iter()
                .any(|(output, _)| output.eq_ignore_ascii_case(name))
        {
            found = true;
        }
    });
    found
}

/// Rewrites column references in an expression through `resolve`.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn rewrite_expr(
    expr: &Expr,
    resolve: &impl Fn(Option<&str>, &str) -> Option<Expr>,
) -> Expr {
    let recurse = |expr: &Expr| rewrite_expr(expr, resolve);
    match expr {
        Expr::Column { table, name } => {
            resolve(table.as_deref(), name).unwrap_or_else(|| Expr::Column {
                table: table.clone(),
                name: name.clone(),
            })
        }
        Expr::Literal(literal) => Expr::Literal(literal.clone()),
        Expr::Parameter(parameter) => Expr::Parameter(parameter.clone()),
        Expr::TriggerValue {
            literal,
            collation,
            affinity,
        } => Expr::TriggerValue {
            literal: literal.clone(),
            collation: collation.clone(),
            affinity: affinity.clone(),
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(recurse(expr)),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(recurse(left)),
            op: *op,
            right: Box::new(recurse(right)),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(recurse(expr)),
            low: Box::new(recurse(low)),
            high: Box::new(recurse(high)),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(recurse(expr)),
            list: list.iter().map(&recurse).collect(),
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
            order_by,
        } => Expr::Function {
            name: name.clone(),
            args: args.iter().map(&recurse).collect(),
            distinct: *distinct,
            order_by: order_by
                .iter()
                .map(|term| OrderTerm {
                    expr: recurse(&term.expr),
                    ..term.clone()
                })
                .collect(),
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(recurse(expr)),
            pattern: Box::new(recurse(pattern)),
            escape: escape.as_ref().map(|escape| Box::new(recurse(escape))),
        },
        Expr::Subquery(query) => Expr::Subquery(query.clone()),
        Expr::Exists { subquery, not } => Expr::Exists {
            subquery: subquery.clone(),
            not: *not,
        },
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => Expr::InSubquery {
            expr: Box::new(recurse(expr)),
            subquery: subquery.clone(),
            not: *not,
        },
        Expr::InTable {
            expr,
            table,
            function_args,
            not,
        } => Expr::InTable {
            expr: Box::new(recurse(expr)),
            table: table.clone(),
            function_args: function_args
                .as_ref()
                .map(|args| args.iter().map(&recurse).collect()),
            not: *not,
        },
        Expr::Row(items) => Expr::Row(items.iter().map(&recurse).collect()),
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(recurse(expr))),
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(recurse(expr)),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(recurse(expr)),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base.as_ref().map(|base| Box::new(recurse(base))),
            whens: whens
                .iter()
                .map(|(when, then)| (recurse(when), recurse(then)))
                .collect(),
            else_expr: else_expr.as_ref().map(|expr| Box::new(recurse(expr))),
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message.as_ref().map(|message| Box::new(recurse(message))),
        },
        Expr::Filter { function, filter } => Expr::Filter {
            function: Box::new(recurse(function)),
            filter: Box::new(recurse(filter)),
        },
        Expr::Window {
            function,
            filter,
            window,
        } => {
            let mut window = window.clone();
            rewrite_window_spec(&mut window, resolve);
            Expr::Window {
                function: Box::new(recurse(function)),
                filter: filter.as_ref().map(|filter| Box::new(recurse(filter))),
                window,
            }
        }
    }
}

pub(in crate::exec) fn rewrite_window_spec(
    window: &mut WindowSpec,
    resolve: &impl Fn(Option<&str>, &str) -> Option<Expr>,
) {
    for expr in &mut window.partition_by {
        *expr = rewrite_expr(expr, resolve);
    }
    for term in &mut window.order_by {
        term.expr = rewrite_expr(&term.expr, resolve);
    }
    if let Some(frame) = &mut window.frame {
        for bound in [&mut frame.start, &mut frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                    **expr = rewrite_expr(expr, resolve);
                }
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
}

/// Column metadata needed to resolve an unqualified rowid reference.
#[derive(Clone, Copy)]
pub(in crate::exec) struct RowidSource<'a> {
    name: &'a str,
    columns: &'a [String],
    hidden: &'a [bool],
    has_rowid: bool,
}

impl<'a> RowidSource<'a> {
    fn from_table(table: &'a SourceTable) -> Self {
        Self {
            name: &table.name,
            columns: &table.columns,
            hidden: &table.hidden,
            has_rowid: table.has_rowid,
        }
    }

    fn from_row(row: &'a TableRow<'_>) -> Self {
        Self {
            name: row.name,
            columns: row.columns,
            hidden: row.hidden,
            has_rowid: row.has_rowid,
        }
    }
}

/// Metadata for every source table in a query scope.
pub(in crate::exec) fn rowid_sources(tables: &[SourceTable]) -> Vec<RowidSource<'_>> {
    tables.iter().map(RowidSource::from_table).collect()
}

enum ScopeRowid {
    Unique(String),
    Ambiguous,
    Absent,
}

/// Resolves one name within a single scope, preferring real visible columns
/// over pseudo-rowids.
fn resolve_rowid_in_sources(sources: &[RowidSource<'_>], name: &str) -> ScopeRowid {
    let mut column_table: Option<&str> = None;
    for source in sources {
        if source.columns.iter().enumerate().any(|(index, column)| {
            !source.hidden.get(index).copied().unwrap_or(false)
                && column.eq_ignore_ascii_case(name)
        }) {
            if column_table.is_some() {
                return ScopeRowid::Ambiguous;
            }
            column_table = Some(source.name);
        }
    }
    if let Some(table) = column_table {
        return ScopeRowid::Unique(table.to_owned());
    }
    let mut rowid_table: Option<&str> = None;
    for source in sources {
        if !source.has_rowid {
            continue;
        }
        if rowid_table.is_some() {
            return ScopeRowid::Ambiguous;
        }
        rowid_table = Some(source.name);
    }
    match rowid_table {
        Some(table) => ScopeRowid::Unique(table.to_owned()),
        None => ScopeRowid::Absent,
    }
}

/// Resolves an unqualified rowid alias in `sources`, falling through to
/// enclosing scopes only when this scope has no shadowing column and no
/// rowid-capable source.
pub(in crate::exec) fn resolve_rowid_qualifier(
    sources: &[RowidSource<'_>],
    outer: Option<&RowContext<'_>>,
    name: &str,
) -> Option<String> {
    if !eval::is_rowid_name(name) {
        return None;
    }
    match resolve_rowid_in_sources(sources, name) {
        ScopeRowid::Unique(table) => return (!table.is_empty()).then_some(table),
        ScopeRowid::Ambiguous => return None,
        ScopeRowid::Absent => {}
    }
    let mut scope = outer;
    while let Some(current) = scope {
        let outer_sources: Vec<RowidSource<'_>> =
            current.tables.iter().map(RowidSource::from_row).collect();
        match resolve_rowid_in_sources(&outer_sources, name) {
            ScopeRowid::Unique(table) => return (!table.is_empty()).then_some(table),
            ScopeRowid::Ambiguous => return None,
            ScopeRowid::Absent => scope = current.outer,
        }
    }
    None
}

/// Whether `expr` contains an unqualified rowid reference outside subquery
/// bodies.
pub(in crate::exec) fn expr_has_unqualified_rowid(expr: &Expr) -> bool {
    match expr {
        Expr::Column { table, name } => table.is_none() && eval::is_rowid_name(name),
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. } => false,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => expr_has_unqualified_rowid(expr),
        Expr::Binary { left, right, .. } => {
            expr_has_unqualified_rowid(left) || expr_has_unqualified_rowid(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_has_unqualified_rowid(expr)
                || expr_has_unqualified_rowid(low)
                || expr_has_unqualified_rowid(high)
        }
        Expr::InList { expr, list, .. } => {
            expr_has_unqualified_rowid(expr)
                || list.iter().any(expr_has_unqualified_rowid)
        }
        Expr::Function { args, order_by, .. } => {
            args.iter().any(expr_has_unqualified_rowid)
                || order_by
                    .iter()
                    .any(|term| expr_has_unqualified_rowid(&term.expr))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            expr_has_unqualified_rowid(expr)
                || expr_has_unqualified_rowid(pattern)
                || escape
                    .as_deref()
                    .is_some_and(expr_has_unqualified_rowid)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            expr_has_unqualified_rowid(expr)
                || function_args
                    .iter()
                    .flatten()
                    .any(expr_has_unqualified_rowid)
        }
        Expr::Row(items) => items.iter().any(expr_has_unqualified_rowid),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref().is_some_and(expr_has_unqualified_rowid)
                || whens.iter().any(|(when, then)| {
                    expr_has_unqualified_rowid(when) || expr_has_unqualified_rowid(then)
                })
                || else_expr.as_deref().is_some_and(expr_has_unqualified_rowid)
        }
        Expr::Raise { message, .. } => message
            .as_deref()
            .is_some_and(expr_has_unqualified_rowid),
        Expr::Filter { function, filter } => {
            expr_has_unqualified_rowid(function) || expr_has_unqualified_rowid(filter)
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            expr_has_unqualified_rowid(function)
                || filter.as_deref().is_some_and(expr_has_unqualified_rowid)
                || window_has_unqualified_rowid(window)
        }
    }
}

/// Whether a window specification contains an unqualified rowid reference.
pub(in crate::exec) fn window_has_unqualified_rowid(window: &WindowSpec) -> bool {
    window
        .partition_by
        .iter()
        .any(expr_has_unqualified_rowid)
        || window
            .order_by
            .iter()
            .any(|term| expr_has_unqualified_rowid(&term.expr))
        || window.frame.as_ref().is_some_and(|frame| {
            [&frame.start, &frame.end].iter().any(|bound| match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                    expr_has_unqualified_rowid(expr)
                }
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => false,
            })
        })
}

/// Rewrites unqualified rowid references in `table_ref`'s ON clause so a join
/// with a single rowid-capable source resolves before the join runs.
pub(in crate::exec) fn qualify_join_on(
    table_ref: &TableRef,
    sources: &[RowidSource<'_>],
    outer: Option<&RowContext<'_>>,
) -> Option<TableRef> {
    let on = join_on(table_ref)?;
    if !expr_has_unqualified_rowid(on) {
        return None;
    }
    let resolve = |table: Option<&str>, name: &str| -> Option<Expr> {
        if table.is_some() {
            return None;
        }
        let qualifier = resolve_rowid_qualifier(sources, outer, name)?;
        Some(Expr::Column {
            table: Some(qualifier),
            name: name.to_owned(),
        })
    };
    let rewritten = rewrite_expr(on, &resolve);
    let mut replacement = table_ref.clone();
    replacement.on = Some(rewritten.clone());
    if matches!(replacement.constraint, JoinConstraint::On(_)) {
        replacement.constraint = JoinConstraint::On(rewritten);
    }
    Some(replacement)
}

pub(in crate::exec) fn normalize_compound(
    pager: &mut Pager,
    compound: &mut Compound,
) -> Result<()> {
    let mut resolver = CteResolver::default();
    let pushed = match compound.with.take() {
        Some(with) => {
            resolver.push(&with)?;
            true
        }
        None => false,
    };
    for part in &mut compound.parts {
        resolver.resolve_select(part)?;
    }
    for term in &mut compound.order_by {
        resolver.resolve_expr(&mut term.expr)?;
    }
    if let Some(limit) = &mut compound.limit {
        resolver.resolve_expr(limit)?;
    }
    if let Some(offset) = &mut compound.offset {
        resolver.resolve_expr(offset)?;
    }
    if pushed {
        resolver.pop();
    }
    for part in &mut compound.parts {
        resolve_views(pager, part)?;
    }
    Ok(())
}

/// Expands CTEs and views in a query body.
pub(in crate::exec) fn normalize_query(pager: &mut Pager, query: &mut Query) -> Result<()> {
    match query {
        Query::Select(select) => normalize_select(pager, select),
        Query::Compound(compound) => normalize_compound(pager, compound),
    }
}

fn resolve_views_query_in(
    pager: &mut Pager,
    query: &mut Query,
    default: Option<ViewDatabase>,
) -> Result<()> {
    match query {
        Query::Select(select) => resolve_views_in(pager, select, default),
        Query::Compound(compound) => {
            for part in &mut compound.parts {
                resolve_views_in(pager, part, default)?;
            }
            Ok(())
        }
    }
}

/// Replaces views in the FROM clause with their definitions.
pub(in crate::exec) fn resolve_views(pager: &mut Pager, select: &mut Select) -> Result<()> {
    resolve_views_in(pager, select, None)
}

/// Which database a relation reference resolves against.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewDatabase {
    Main,
    Temp,
    Attached(usize),
}

fn find_relation(entries: &[schema::SchemaEntry], name: &str) -> Option<schema::SchemaEntry> {
    entries
        .iter()
        .find(|entry| {
            matches!(entry.kind.as_str(), "table" | "view") && entry.name.eq_ignore_ascii_case(name)
        })
        .cloned()
}

/// Schema entries of an attached database, or none when it is gone.
fn attached_entries(pager: &mut Pager, index: usize) -> Result<Vec<schema::SchemaEntry>> {
    match pager.attached_mut(index) {
        Some(sub) => Ok(schema::load(sub)?.as_ref().clone()),
        None => Ok(Vec::new()),
    }
}

/// The attached database's name, used to qualify names inside its views.
fn attached_name(pager: &Pager, index: usize) -> Option<String> {
    pager
        .attached_databases()
        .get(index)
        .map(|database| database.name().to_owned())
}

/// Replaces views in the FROM clause with their definitions.
///
/// `default` is the attached database an unqualified name belongs to, set
/// while expanding a view defined there: SQLite resolves every unqualified
/// table name inside such a view against the view's own database.
#[allow(clippy::too_many_lines)]
fn resolve_views_in(
    pager: &mut Pager,
    select: &mut Select,
    default: Option<ViewDatabase>,
) -> Result<()> {
    // One schema read per invocation, shared by every FROM item. TEMP views
    // shadow main ones for unqualified names.
    let entries = schema::load(pager)?;
    let temp_entries = pager.temp_schema_entries()?;
    for table_ref in &mut select.from {
        match &mut table_ref.source {
            TableSource::Subquery(inner) => {
                // Resolve views inside a derived table while the enclosing
                // view is still on the stack, so cycles through subqueries are
                // caught instead of recursing forever at execution time.
                resolve_views_query_in(pager, inner, default)?;
                continue;
            }
            TableSource::RecursiveCte(cte) => {
                resolve_views_query_in(pager, &mut cte.initial, default)?;
                resolve_views_query_in(pager, &mut cte.term, default)?;
                continue;
            }
            TableSource::Function { .. } | TableSource::TableValuedFunction { .. } => continue,
            TableSource::Join(tables) => {
                for table in tables {
                    if let TableSource::Subquery(inner) = &mut table.source {
                        resolve_views_query_in(pager, inner, default)?;
                    }
                }
                continue;
            }
            TableSource::Table(_) | TableSource::CteRef(_) => {}
        }
        let TableSource::Table(name) = &table_ref.source else {
            continue;
        };
        let name = name.clone();
        let explicit = table_ref.schema.as_deref();
        let (entry, origin) = match explicit {
            Some(schema) if schema.eq_ignore_ascii_case("main") => {
                (find_relation(&entries, &name), Some(ViewDatabase::Main))
            }
            Some(schema) if schema.eq_ignore_ascii_case("temp") => (
                temp_entries
                    .as_deref()
                    .and_then(|entries| find_relation(entries, &name)),
                Some(ViewDatabase::Temp),
            ),
            Some(schema) => match pager.attached_index(schema) {
                Some(index) => (
                    find_relation(&attached_entries(pager, index)?, &name),
                    Some(ViewDatabase::Attached(index)),
                ),
                None => (None, None),
            },
            None => match default {
                Some(ViewDatabase::Main) => {
                    (find_relation(&entries, &name), Some(ViewDatabase::Main))
                }
                Some(ViewDatabase::Temp) => (
                    temp_entries
                        .as_deref()
                        .and_then(|entries| find_relation(entries, &name)),
                    Some(ViewDatabase::Temp),
                ),
                Some(ViewDatabase::Attached(index)) => (
                    find_relation(&attached_entries(pager, index)?, &name),
                    Some(ViewDatabase::Attached(index)),
                ),
                None => {
                    let mut found = temp_entries
                        .as_deref()
                        .and_then(|entries| find_relation(entries, &name))
                        .map(|entry| (entry, ViewDatabase::Temp));
                    if found.is_none() {
                        found =
                            find_relation(&entries, &name).map(|entry| (entry, ViewDatabase::Main));
                    }
                    let mut index = 0;
                    while found.is_none() && index < pager.attached_databases().len() {
                        found = find_relation(&attached_entries(pager, index)?, &name)
                            .map(|entry| (entry, ViewDatabase::Attached(index)));
                        index += 1;
                    }
                    match found {
                        Some((entry, origin)) => (Some(entry), Some(origin)),
                        None => (None, None),
                    }
                }
            },
        };
        // Only the winning relation expands when it is a view: a TEMP table
        // shadows a main view of the same name.
        let Some(entry) = entry.filter(|entry| entry.kind == "view") else {
            continue;
        };
        let view_key = match origin {
            Some(ViewDatabase::Main) => format!("main:{}", entry.name),
            Some(ViewDatabase::Temp) => format!("temp:{}", entry.name),
            Some(ViewDatabase::Attached(index)) => format!("attached{index}:{}", entry.name),
            None => entry.name.clone(),
        };
        if pager.view_active(&view_key) {
            return Err(Error::Message(format!(
                "view {} is circularly defined",
                entry.name
            )));
        }
        let Some(sql) = entry.sql.as_deref() else {
            continue;
        };
        let view = parser::parse_view_def(sql)?;

        // The database the view lives in, whose names its body resolves
        // against. TEMP views may reference any database; every other view is
        // bound to the database that holds it.
        let defining = match origin {
            Some(ViewDatabase::Main) if pager.logical_name().eq_ignore_ascii_case("temp") => {
                // When the TEMP database is the active pager its MAIN schema
                // holds TEMP views, which may reference the whole connection.
                None
            }
            Some(ViewDatabase::Main) => Some(ViewDatabase::Main),
            Some(ViewDatabase::Attached(index)) => Some(ViewDatabase::Attached(index)),
            _ => None,
        };
        let mut body = *view.select;
        if let Some(database) = defining {
            // CTE references must be expanded before names are qualified: a
            // CTE name is not a table of the defining database.
            let mut resolver = CteResolver::default();
            resolver.resolve_query(&mut body)?;
            let schema_name = match database {
                ViewDatabase::Main => Some("main".to_owned()),
                ViewDatabase::Attached(index) => attached_name(pager, index),
                ViewDatabase::Temp => None,
            };
            if let Some(schema_name) = schema_name {
                qualify_query(&mut body, &schema_name);
            }
        }
        pager.push_view(view_key);
        let result = if defining.is_some() {
            resolve_views_query_in(pager, &mut body, defining)
        } else {
            normalize_query(pager, &mut body)
        };
        pager.pop_view();
        result?;

        if !view.columns.is_empty() {
            let probe = Select {
                with: None,
                distinct: false,
                items: vec![SelectItem::Wildcard(None)],
                from: vec![TableRef {
                    source: TableSource::Subquery(Box::new(body.clone())),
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
                filter: None,
                group_by: Vec::new(),
                having: None,
                window_defs: Vec::new(),
                order_by: Vec::new(),
                limit: Some(Expr::Literal(Literal::Integer(0))),
                offset: None,
                values: None,
            };
            let cols = super::select::execute_select(pager, &probe)?.columns.len();
            if cols != view.columns.len() {
                return Err(Error::Message(format!(
                    "expected {} columns for '{}' but got {}",
                    view.columns.len(),
                    view.name,
                    cols
                )));
            }
        }

        if table_ref.alias.is_none() {
            table_ref.alias = Some(view.name.clone());
        }
        table_ref.column_aliases = view.columns;
        // The body runs in the connection's context, not the temp pager's.
        table_ref.schema = None;
        table_ref.is_view = true;
        table_ref.source = TableSource::Subquery(Box::new(body));
    }
    Ok(())
}

/// Rewrites every table reference in `query`, including those in nested
/// subqueries and expressions.
pub(in crate::exec) fn rewrite_query_tables(
    query: &mut Query,
    rewrite: &mut dyn FnMut(&mut TableRef),
) {
    match query {
        Query::Select(select) => rewrite_select_tables(select, rewrite),
        Query::Compound(compound) => {
            if let Some(with) = &mut compound.with {
                for cte in &mut with.ctes {
                    rewrite_query_tables(&mut cte.body, rewrite);
                }
            }
            for part in &mut compound.parts {
                rewrite_select_tables(part, rewrite);
            }
            for term in &mut compound.order_by {
                rewrite_expr_tables(&mut term.expr, rewrite);
            }
            if let Some(expr) = &mut compound.limit {
                rewrite_expr_tables(expr, rewrite);
            }
            if let Some(expr) = &mut compound.offset {
                rewrite_expr_tables(expr, rewrite);
            }
        }
    }
}

fn rewrite_select_tables(select: &mut Select, rewrite: &mut dyn FnMut(&mut TableRef)) {
    if let Some(with) = &mut select.with {
        for cte in &mut with.ctes {
            rewrite_query_tables(&mut cte.body, rewrite);
        }
    }
    for table in &mut select.from {
        rewrite_table_ref_tables(table, rewrite);
    }
    for item in &mut select.items {
        if let SelectItem::Expr { expr, .. } = item {
            rewrite_expr_tables(expr, rewrite);
        }
    }
    if let Some(filter) = &mut select.filter {
        rewrite_expr_tables(filter, rewrite);
    }
    for group in &mut select.group_by {
        rewrite_expr_tables(group, rewrite);
    }
    if let Some(having) = &mut select.having {
        rewrite_expr_tables(having, rewrite);
    }
    for def in &mut select.window_defs {
        rewrite_window_tables(&mut def.spec, rewrite);
    }
    for term in &mut select.order_by {
        rewrite_expr_tables(&mut term.expr, rewrite);
    }
    if let Some(limit) = &mut select.limit {
        rewrite_expr_tables(limit, rewrite);
    }
    if let Some(offset) = &mut select.offset {
        rewrite_expr_tables(offset, rewrite);
    }
    if let Some(rows) = &mut select.values {
        for row in rows {
            for expr in row {
                rewrite_expr_tables(expr, rewrite);
            }
        }
    }
}

/// Rewrites one FROM item and everything nested inside it.
pub(in crate::exec) fn rewrite_table_ref_tables(
    table: &mut TableRef,
    rewrite: &mut dyn FnMut(&mut TableRef),
) {
    rewrite(table);
    if let Some(on) = &mut table.on {
        rewrite_expr_tables(on, rewrite);
    }
    if let JoinConstraint::On(on) = &mut table.constraint {
        rewrite_expr_tables(on, rewrite);
    }
    match &mut table.source {
        TableSource::Table(_) | TableSource::CteRef(_) => {}
        TableSource::Subquery(query) => rewrite_query_tables(query, rewrite),
        TableSource::RecursiveCte(cte) => {
            rewrite_query_tables(&mut cte.initial, rewrite);
            rewrite_query_tables(&mut cte.term, rewrite);
            for term in &mut cte.order_by {
                rewrite_expr_tables(&mut term.expr, rewrite);
            }
            if let Some(expr) = &mut cte.limit {
                rewrite_expr_tables(expr, rewrite);
            }
            if let Some(expr) = &mut cte.offset {
                rewrite_expr_tables(expr, rewrite);
            }
        }
        TableSource::Function { args, .. } | TableSource::TableValuedFunction { args, .. } => {
            for arg in args {
                rewrite_expr_tables(arg, rewrite);
            }
        }
        TableSource::Join(tables) => {
            for table in tables {
                rewrite_table_ref_tables(table, rewrite);
            }
        }
    }
}

fn rewrite_window_tables(window: &mut WindowSpec, rewrite: &mut dyn FnMut(&mut TableRef)) {
    for expr in &mut window.partition_by {
        rewrite_expr_tables(expr, rewrite);
    }
    for term in &mut window.order_by {
        rewrite_expr_tables(&mut term.expr, rewrite);
    }
    if let Some(frame) = &mut window.frame {
        for bound in [&mut frame.start, &mut frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                    rewrite_expr_tables(expr, rewrite);
                }
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
}

/// Rewrites every table reference inside `expr`'s subqueries.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn rewrite_expr_tables(
    expr: &mut Expr,
    rewrite: &mut dyn FnMut(&mut TableRef),
) {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::TriggerValue { .. } | Expr::Column { .. } => {
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => rewrite_expr_tables(expr, rewrite),
        Expr::Binary { left, right, .. } => {
            rewrite_expr_tables(left, rewrite);
            rewrite_expr_tables(right, rewrite);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            rewrite_expr_tables(expr, rewrite);
            rewrite_expr_tables(low, rewrite);
            rewrite_expr_tables(high, rewrite);
        }
        Expr::InList { expr, list, .. } => {
            rewrite_expr_tables(expr, rewrite);
            for item in list {
                rewrite_expr_tables(item, rewrite);
            }
        }
        Expr::Function { args, order_by, .. } => {
            for arg in args {
                rewrite_expr_tables(arg, rewrite);
            }
            for term in order_by {
                rewrite_expr_tables(&mut term.expr, rewrite);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            rewrite_expr_tables(expr, rewrite);
            rewrite_expr_tables(pattern, rewrite);
            if let Some(escape) = escape {
                rewrite_expr_tables(escape, rewrite);
            }
        }
        Expr::Subquery(query) => rewrite_query_tables(query, rewrite),
        Expr::Exists { subquery, .. } => rewrite_query_tables(subquery, rewrite),
        Expr::InSubquery { expr, subquery, .. } => {
            rewrite_expr_tables(expr, rewrite);
            rewrite_query_tables(subquery, rewrite);
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            rewrite_expr_tables(expr, rewrite);
            for arg in function_args.iter_mut().flatten() {
                rewrite_expr_tables(arg, rewrite);
            }
        }
        Expr::Row(items) => {
            for item in items {
                rewrite_expr_tables(item, rewrite);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                rewrite_expr_tables(base, rewrite);
            }
            for (when, then) in whens {
                rewrite_expr_tables(when, rewrite);
                rewrite_expr_tables(then, rewrite);
            }
            if let Some(else_expr) = else_expr {
                rewrite_expr_tables(else_expr, rewrite);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                rewrite_expr_tables(message, rewrite);
            }
        }
        Expr::Filter { function, filter } => {
            rewrite_expr_tables(function, rewrite);
            rewrite_expr_tables(filter, rewrite);
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            rewrite_expr_tables(function, rewrite);
            if let Some(filter) = filter {
                rewrite_expr_tables(filter, rewrite);
            }
            rewrite_window_tables(window, rewrite);
        }
    }
}

/// Qualifies every unqualified table name in `query` with `schema`, the way
/// SQLite fixes up a view defined in an attached database.
///
/// CTE references must already be expanded: only real table names are
/// qualified.
fn qualify_query(query: &mut Query, schema: &str) {
    let schema = schema.to_owned();
    rewrite_query_tables(query, &mut |table| {
        if matches!(table.source, TableSource::Table(_)) && table.schema.is_none() {
            table.schema = Some(schema.clone());
        }
    });
}

/// Turns a table-valued pragma result into a FROM source.
fn pragma_source(result: QueryResult, alias: &str) -> Source {
    let width = result.columns.len();
    Source {
        tables: vec![SourceTable::new(
            alias.to_owned(),
            result.columns,
            vec![Collation::Binary; width],
            vec![Affinity::Blob; width],
        )],
        rows: result
            .rows
            .into_iter()
            .map(|values| SourceRow {
                values,
                rowids: vec![None],
            })
            .collect(),
    }
}

/// Loads one FROM item, named table or derived subquery.
/// Ordering and column-projection hints used when loading a table source.
#[derive(Clone, Copy)]
pub(in crate::exec) struct LoadHints<'a> {
    order: &'a [(Expr, bool)],
    needed: Option<&'a NeededColumns>,
}


/// Loads a plain table (or pragma table-valued function), honoring an explicit
/// index choice and routing to the table's owning database.
fn load_named_table_source(
    pager: &mut Pager,
    table_ref: &TableRef,
    filter: Option<&Expr>,
    order: &[(Expr, bool)],
    needed: Option<&NeededColumns>,
    reserve: JoinReserve,
) -> Result<Source> {
    let name = table_ref.table_name().unwrap_or_default();
    if table_ref.schema.is_none()
        && name
            .get(.."pragma_".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("pragma_"))
    {
        if let Some(result) = crate::exec::pragma::table_valued(pager, name, &[])? {
            return Ok(pragma_source(
                result,
                table_ref.alias.as_deref().unwrap_or(name),
            ));
        }
        return Err(Error::TableNotFound(name.to_owned()));
    }
    if let Some(IndexChoice::Index(index)) = &table_ref.indexed_by {
        let entries = schema::load(pager)?;
        if !entries.iter().any(|entry| {
            entry.kind == "index"
                && entry.name.eq_ignore_ascii_case(index)
                && entry.table_name.eq_ignore_ascii_case(name)
        }) {
            return Err(Error::Message(format!("no such index: {index}")));
        }
    }
    let target = resolve_table_database(pager, table_ref.schema.as_deref(), name)?;
    with_database(pager, target, |sub| {
        load_table(sub, table_ref, filter, order, needed, reserve)
    })
}

pub(in crate::exec) fn load_source(
    pager: &mut Pager,
    table_ref: &TableRef,
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
    hints: LoadHints<'_>,
    reserve: JoinReserve,
) -> Result<Source> {
    let LoadHints { order, needed } = hints;
    match &table_ref.source {
        TableSource::Table(_) => {
            load_named_table_source(pager, table_ref, filter, order, needed, reserve)
        }
        // The outer query applies WHERE after the FROM clause; pushing it
        // into the subquery could change LIMIT semantics.
        TableSource::Subquery(query) => load_derived(
            pager,
            query,
            table_ref.alias.as_deref(),
            &table_ref.column_aliases,
            if table_ref.is_view { None } else { outer },
        ),
        TableSource::RecursiveCte(cte) => {
            materialize_recursive(pager, cte, table_ref.alias.as_deref(), outer, row_cap)
        }
        TableSource::Function { schema, name, args } => load_function_source(
            pager,
            name,
            args,
            schema.as_deref(),
            table_ref.alias.as_deref(),
            filter,
            outer,
        ),
        TableSource::TableValuedFunction { name, args } => load_function_source(
            pager,
            name,
            args,
            None,
            table_ref.alias.as_deref(),
            filter,
            outer,
        ),
        TableSource::CteRef(name) => load_cte_ref(name, table_ref.alias.as_deref()),
        TableSource::Join(tables) => {
            let mut source = Source {
                tables: Vec::new(),
                rows: vec![SourceRow {
                    values: Vec::new(),
                    rowids: Vec::new(),
                }],
            };
            let has_right_or_full = tables
                .iter()
                .any(|table| matches!(table.join, JoinKind::Right | JoinKind::Full));
            let mut deferred_on: Vec<Expr> = Vec::new();
            for (position, table) in tables.iter().enumerate() {
                if function_call(table).is_some_and(|(_, args, _)| {
                    function_args_reference_tables(args, &source.tables)
                }) {
                    source = join_correlated_function(pager, source, table, outer)?;
                    continue;
                }
                let right = load_source(
                    pager,
                    table,
                    None,
                    outer,
                    None,
                    LoadHints {
                        order: &[],
                        needed: None,
                    },
                    JoinReserve::default(),
                )?;
                let qualified_ref = if join_on(table)
                    .is_some_and(expr_has_unqualified_rowid)
                {
                    let mut sources = rowid_sources(&source.tables);
                    sources.extend(right.tables.iter().map(RowidSource::from_table));
                    qualify_join_on(table, &sources, outer)
                } else {
                    None
                };
                let table = qualified_ref.as_ref().unwrap_or(table);
                let deferred_ref = defer_forward_on(
                    pager,
                    tables,
                    position,
                    table,
                    &JoinSides {
                        joined: &source.tables,
                        right: &right.tables,
                    },
                    has_right_or_full,
                    &mut deferred_on,
                )?;
                let table = deferred_ref.as_ref().unwrap_or(table);
                source = join(source, right, table, outer, pager)?;
            }
            apply_deferred_on(&mut source, &deferred_on, outer, pager)?;
            Ok(source)
        }
    }
}

/// Loads a table-valued function call: a built-in virtual table module or
/// one of SQLite's `pragma_<name>` table-valued PRAGMA functions.
#[allow(clippy::too_many_arguments)]
fn load_function_source(
    pager: &mut Pager,
    name: &str,
    args: &[Expr],
    schema: Option<&str>,
    alias: Option<&str>,
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    let mut values = Vec::with_capacity(args.len());
    for arg in args {
        values.push(match outer {
            Some(outer) => {
                let context = RowContext::nested(&[], Some(outer));
                eval::eval(arg, &context)?
            }
            None => eval_constant_query(pager, arg)?,
        });
    }
    load_function_source_values(pager, name, &values, schema, alias, filter, outer)
}

/// Loads a table-valued function whose argument values are already evaluated.
#[allow(clippy::too_many_arguments)]
fn load_function_source_values(
    pager: &mut Pager,
    name: &str,
    values: &[Value],
    schema: Option<&str>,
    alias: Option<&str>,
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    if name.len() > "pragma_".len() && name[.."pragma_".len()].eq_ignore_ascii_case("pragma_") {
        // A schema qualifier on the function name is the pragma's schema when
        // no second argument names one.
        let mut values = values.to_vec();
        if let Some(schema) = schema
            && values.len() == 1
        {
            values.push(Value::Text(schema.to_owned()));
        }
        if let Some(result) = crate::exec::pragma::table_valued(pager, name, &values)? {
            return Ok(pragma_source(result, alias.unwrap_or(name)));
        }
        return Err(Error::TableNotFound(name.to_owned()));
    }
    materialize(
        pager,
        name,
        &[],
        values,
        alias.unwrap_or(name),
        filter,
        outer,
    )
}

/// The name, arguments and optional schema of a table-valued function FROM
/// item.
fn function_call(table_ref: &TableRef) -> Option<(&str, &[Expr], Option<&str>)> {
    match &table_ref.source {
        TableSource::Function { schema, name, args } => Some((name, args, schema.as_deref())),
        TableSource::TableValuedFunction { name, args } => Some((name, args, None)),
        _ => None,
    }
}


/// Whether a column reference resolves to one of `tables`, honoring explicit
/// qualifiers, rowid aliases, and hidden-column visibility.
fn column_reference_matches_tables(
    table: Option<&String>,
    name: &str,
    tables: &[SourceTable],
) -> bool {
    if let Some(qualifier) = table {
        let (skip, explicit_table) = eval::outer_column_table(qualifier);
        if skip != 0 {
            return false;
        }
        return tables.iter().any(|source| {
            source.name.eq_ignore_ascii_case(explicit_table)
                || qualifier
                    .rsplit('.')
                    .next()
                    .is_some_and(|last| last.eq_ignore_ascii_case(&source.name))
        });
    }
    if eval::is_rowid_name(name) && tables.iter().any(|source| source.has_rowid) {
        return true;
    }
    tables.iter().any(|source| {
        source.columns.iter().enumerate().any(|(index, column)| {
            !source.hidden.get(index).copied().unwrap_or(false)
                && column.eq_ignore_ascii_case(name)
        })
    })
}

/// Whether an expression references a column of one of `tables`.
fn expr_references_tables(expr: &Expr, tables: &[SourceTable]) -> bool {
    match expr {
        Expr::Column { table, name } => {
                column_reference_matches_tables(table.as_ref(), name, tables)
            }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => false,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => expr_references_tables(expr, tables),
        Expr::Binary { left, right, .. } => {
            expr_references_tables(left, tables) || expr_references_tables(right, tables)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_references_tables(expr, tables)
                || expr_references_tables(low, tables)
                || expr_references_tables(high, tables)
        }
        Expr::InList { expr, list, .. } => {
            expr_references_tables(expr, tables)
                || list
                    .iter()
                    .any(|item| expr_references_tables(item, tables))
        }
        Expr::Function { args, order_by, .. } => {
            args.iter()
                .any(|arg| expr_references_tables(arg, tables))
                || order_by
                    .iter()
                    .any(|term| expr_references_tables(&term.expr, tables))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            expr_references_tables(expr, tables)
                || expr_references_tables(pattern, tables)
                || escape
                    .as_deref()
                    .is_some_and(|escape| expr_references_tables(escape, tables))
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_deref()
                .is_some_and(|base| expr_references_tables(base, tables))
                || whens.iter().any(|(when, then)| {
                    expr_references_tables(when, tables)
                        || expr_references_tables(then, tables)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|expr| expr_references_tables(expr, tables))
        }
        Expr::Raise { message, .. } => message
            .as_deref()
            .is_some_and(|message| expr_references_tables(message, tables)),
        Expr::Filter { function, filter } => {
            expr_references_tables(function, tables) || expr_references_tables(filter, tables)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            expr_references_tables(expr, tables)
                || function_args
                    .iter()
                    .flatten()
                    .any(|arg| expr_references_tables(arg, tables))
        }
        Expr::Row(items) => items
            .iter()
            .any(|item| expr_references_tables(item, tables)),
        Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::Window { .. } => true,
    }
}

/// Whether a table-valued function's arguments read columns from the FROM
/// items already joined.
fn function_args_reference_tables(args: &[Expr], tables: &[SourceTable]) -> bool {
    !tables.is_empty()
        && args
            .iter()
            .any(|arg| expr_references_tables(arg, tables))
}

/// Evaluates table-valued function arguments against one left row plus the
/// enclosing query scope.
fn eval_function_args_in_scope(
    pager: &mut Pager,
    args: &[Expr],
    tables: &[SourceTable],
    row: &SourceRow,
    outer: Option<&RowContext<'_>>,
) -> Result<Vec<Value>> {
    let scope = row_scope(tables, row);
    let context = RowContext::nested(&scope, outer);
    let mut values = Vec::with_capacity(args.len());
    for arg in args {
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        values.push(eval::eval_with(arg, &context, &mut hooks)?);
    }
    Ok(values)
}

/// Clones one source table's metadata for a per-row join.
fn clone_source_table(table: &SourceTable) -> SourceTable {
    SourceTable {
        name: table.name.clone(),
        columns: table.columns.clone(),
        collations: table.collations.clone(),
        affinities: table.affinities.clone(),
        types: table.types.clone(),
        hidden: table.hidden.clone(),
        wildcard_hidden: table.wildcard_hidden.clone(),
        merged: table.merged.clone(),
        has_rowid: table.has_rowid,
        aux: table.aux.clone(),
    }
}

/// Evaluates a correlated table-valued function once per left row and joins
/// each materialized result to that row.
fn join_correlated_function(
    pager: &mut Pager,
    source: Source,
    table_ref: &TableRef,
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    let Some((name, args, schema)) = function_call(table_ref) else {
        return Err(Error::InvalidDatabase(
            "correlated function without a function",
        ));
    };
    let alias = table_ref.alias.as_deref();
    let Source {
        tables: left_tables,
        rows: left_rows,
    } = source;

    if left_rows.is_empty() {
        // Evaluate the arguments once against NULLs so unknown columns still
        // error and the right-hand table metadata is known even when the left
        // side is empty.
        let width = column_count(&left_tables);
        let dummy = SourceRow {
            values: vec![Value::Null; width],
            rowids: vec![None; left_tables.len()],
        };
        let values = eval_function_args_in_scope(pager, args, &left_tables, &dummy, outer)?;
        let right =
            load_function_source_values(pager, name, &values, schema, alias, None, outer)?;
        let left = Source {
            tables: left_tables,
            rows: Vec::new(),
        };
        let joined = join(left, right, table_ref, outer, pager)?;
        return Ok(Source {
            tables: joined.tables,
            rows: Vec::new(),
        });
    }

    let mut combined_tables = None;
    let mut combined_rows = Vec::new();
    for left_row in left_rows {
        let values = eval_function_args_in_scope(pager, args, &left_tables, &left_row, outer)?;
        let right =
            load_function_source_values(pager, name, &values, schema, alias, None, outer)?;
        let left = Source {
            tables: left_tables.iter().map(clone_source_table).collect(),
            rows: vec![left_row],
        };
        let joined = join(left, right, table_ref, outer, pager)?;
        if combined_tables.is_none() {
            combined_tables = Some(joined.tables);
        }
        combined_rows.extend(joined.rows);
    }
    Ok(Source {
        tables: combined_tables.unwrap_or(left_tables),
        rows: combined_rows,
    })
}

/// The current one-row binding of a recursive table as a FROM source.
pub(in crate::exec) fn load_cte_ref(name: &str, alias: Option<&str>) -> Result<Source> {
    RECURSIVE_BINDINGS.with(|bindings| {
        let bindings = bindings.borrow();
        let Some(binding) = bindings
            .iter()
            .rev()
            .find(|binding| binding.name.eq_ignore_ascii_case(name))
        else {
            return Err(Error::Message(format!("no such table: {name}")));
        };
        Ok(Source {
            tables: vec![SourceTable::new(
                alias.unwrap_or(&binding.name).to_owned(),
                binding.columns.clone(),
                binding.collations.clone(),
                binding.affinities.clone(),
            )],
            rows: vec![SourceRow {
                values: binding.values.clone(),
                rowids: vec![None],
            }],
        })
    })
}

/// Materializes a derived table: the subquery's result as one source table
/// without rowids.
pub(in crate::exec) fn load_derived(
    pager: &mut Pager,
    query: &Query,
    alias: Option<&str>,
    column_aliases: &[String],
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    // Keep the column metadata: a view's column collations and affinities
    // come from its defining query.
    let (result, metas) = match query {
        Query::Select(select) => {
            let output = execute_select_output(pager, select, outer)?;
            (output.result, output.columns)
        }
        Query::Compound(compound) => execute_compound_output(pager, compound, outer)?,
    };
    let mut columns = result.columns;
    if !column_aliases.is_empty() {
        if column_aliases.len() != columns.len() {
            return Err(Error::Message(format!(
                "table {} has {} values for {} columns",
                alias.unwrap_or(""),
                columns.len(),
                column_aliases.len()
            )));
        }
        columns = column_aliases.to_vec();
    }
    let width = columns.len();
    let collations = (0..width)
        .map(|index| {
            metas
                .get(index)
                .and_then(|meta| meta.collation)
                .unwrap_or_default()
        })
        .collect();
    let affinities = (0..width)
        .map(|index| {
            metas
                .get(index)
                .and_then(|meta| meta.affinity)
                .unwrap_or_default()
        })
        .collect();
    let types = (0..width)
        .map(|index| metas.get(index).map(|meta| meta.type_name.clone()))
        .collect();
    let rows = result
        .rows
        .into_iter()
        .map(|values| SourceRow {
            values,
            rowids: vec![None],
        })
        .collect();
    Ok(Source {
        tables: vec![
            SourceTable::new(
                // An unaliased derived table cannot be qualified.
                alias.unwrap_or("").to_owned(),
                columns,
                collations,
                affinities,
            )
            .with_types(types),
        ],
        rows,
    })
}

/// A chosen join order and the FROM list rearranged to match it.
pub(in crate::exec) struct JoinOrder {
    /// Original FROM positions in execution order.
    pub order: Vec<usize>,
    /// FROM items in execution order, with ON constraints reattached to the
    /// table that completes each equality.
    pub tables: Vec<TableRef>,
    /// Constant constraints (from WHERE plus propagation over equi-joins)
    /// per original FROM position.
    pub constants: Vec<Option<Expr>>,
}

/// Resolves a column reference to one table of a FROM list.
fn resolve_column_table(table: Option<&str>, name: &str, infos: &[TableInfo]) -> Option<usize> {
    if let Some(qualifier) = table {
        return infos
            .iter()
            .position(|info| info.name.eq_ignore_ascii_case(qualifier));
    }
    let matches: Vec<usize> = infos
        .iter()
        .enumerate()
        .filter(|(_, info)| {
            info.columns
                .iter()
                .any(|column| column.eq_ignore_ascii_case(name))
        })
        .map(|(index, _)| index)
        .collect();
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

/// Tables referenced by an expression, or `None` when a reference cannot be
/// resolved (unqualified ambiguity, unknown table or nested subquery).
fn expr_table_indices(expr: &Expr, infos: &[TableInfo]) -> Option<BTreeSet<usize>> {
    let mut tables = BTreeSet::new();
    walk_expr_tables(expr, infos, &mut tables)?;
    Some(tables)
}

fn walk_expr_tables(expr: &Expr, infos: &[TableInfo], tables: &mut BTreeSet<usize>) -> Option<()> {
    match expr {
        Expr::Column { table, name } => {
            let index = resolve_column_table(table.as_deref(), name, infos)?;
            tables.insert(index);
        }
        Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => {}
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => walk_expr_tables(expr, infos, tables)?,
        Expr::Binary { left, right, .. } => {
            walk_expr_tables(left, infos, tables)?;
            walk_expr_tables(right, infos, tables)?;
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            walk_expr_tables(expr, infos, tables)?;
            walk_expr_tables(low, infos, tables)?;
            walk_expr_tables(high, infos, tables)?;
        }
        Expr::InList { expr, list, .. } => {
            walk_expr_tables(expr, infos, tables)?;
            for item in list {
                walk_expr_tables(item, infos, tables)?;
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                walk_expr_tables(arg, infos, tables)?;
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            walk_expr_tables(expr, infos, tables)?;
            walk_expr_tables(pattern, infos, tables)?;
            if let Some(escape) = escape {
                walk_expr_tables(escape, infos, tables)?;
            }
        }
        Expr::Row(items) => {
            for item in items {
                walk_expr_tables(item, infos, tables)?;
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                walk_expr_tables(base, infos, tables)?;
            }
            for (when, then) in whens {
                walk_expr_tables(when, infos, tables)?;
                walk_expr_tables(then, infos, tables)?;
            }
            if let Some(else_expr) = else_expr {
                walk_expr_tables(else_expr, infos, tables)?;
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                walk_expr_tables(message, infos, tables)?;
            }
        }
        Expr::Filter { function, filter } => {
            walk_expr_tables(function, infos, tables)?;
            walk_expr_tables(filter, infos, tables)?;
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            walk_expr_tables(expr, infos, tables)?;
            for arg in function_args.iter().flatten() {
                walk_expr_tables(arg, infos, tables)?;
            }
        }
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } | Expr::Window { .. } => {
            return None;
        }
    }
    Some(())
}
fn conjoin_expressions(exprs: Vec<Expr>) -> Option<Expr> {
    let mut iter = exprs.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |left, right| Expr::Binary {
        left: Box::new(left),
        op: BinaryOp::And,
        right: Box::new(right),
    }))
}

/// Estimated number of rows a table produces given constant constraints.
fn estimate_table_rows(
    info: &TableInfo,
    filter: Option<&Expr>,
    needed: Option<&NeededColumns>,
) -> i64 {
    if let Some(filter) = filter {
        if let Some(bounds) = rowid_bounds(filter, info) {
            return match bounds {
                (Some(start), Some(end)) if start == end => 1,
                (_, Some(_)) | (Some(_), None) => {
                    (info.stats.table_rows(&info.source_name).unwrap_or(1000) / 10).max(1)
                }
                (None, None) => 1,
            };
        }
        if let Some((index, plan)) = best_index_range(filter, info, needed, None) {
            return estimate_range(info, index, &plan);
        }
    }
    info.stats
        .table_rows(&info.source_name)
        .unwrap_or(1_000_000)
}

/// An equi-join edge between two `(table, column)` pairs.
type ColumnEdge = ((usize, usize), (usize, usize));

/// Tables in the equality component of one column, following equi-join
/// edges transitively.
fn component_tables(edges: &[ColumnEdge], start: (usize, usize)) -> BTreeSet<usize> {
    let mut tables = BTreeSet::new();
    let mut seen = vec![start];
    let mut index = 0usize;
    while index < seen.len() {
        let node = seen[index];
        index += 1;
        tables.insert(node.0);
        for &(left, right) in edges {
            let next = if left == node {
                right
            } else if right == node {
                left
            } else {
                continue;
            };
            if !seen.contains(&next) {
                seen.push(next);
            }
        }
    }
    tables
}

/// Estimated rows a candidate table produces when probed by equi-joins with
/// already-joined tables.
fn estimate_probe_rows(
    infos: &[TableInfo],
    candidate: usize,
    chosen: &[usize],
    conditions: Option<&Expr>,
    edges: &[ColumnEdge],
) -> Option<i64> {
    let info = &infos[candidate];
    let equalities = join_equalities(conditions, info);
    let mut columns = Vec::new();
    for (expr, column) in equalities {
        let direct = expr_table_indices(expr, infos)
            .is_some_and(|tables| tables.iter().all(|table| chosen.contains(table)));
        let transitive = component_tables(edges, (candidate, column))
            .iter()
            .any(|table| chosen.contains(table));
        if direct || transitive {
            columns.push(column);
        }
    }
    if columns.is_empty() {
        return None;
    }
    let mut best: Option<i64> = None;
    for &column in &columns {
        match lookup_kind(info, column) {
            Some(Lookup::Rowid) => best = Some(1),
            Some(Lookup::Index(index)) => {
                let mut count = 0usize;
                while count < index.column_indices.len()
                    && columns.contains(&index.column_indices[count])
                {
                    count += 1;
                }
                if count > 0 {
                    let rows = index_name(info, &index)
                        .and_then(|name| info.stats.index_prefix_rows(name, count))
                        .unwrap_or_else(|| {
                            info.stats
                                .table_rows(&info.source_name)
                                .unwrap_or(1_000_000)
                        });
                    best = Some(best.map_or(rows, |current| current.min(rows)));
                }
            }
            None => {}
        }
    }
    best
}

/// Chooses a statistics-driven join order for an all-inner join.
///
/// Returns `None` when the FROM clause has shapes whose semantics depend on
/// left-to-right order (outer joins, USING/NATURAL, derived tables) or when
/// the original order is already optimal.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn join_order(
    pager: &mut Pager,
    from: &[TableRef],
    filter: Option<&Expr>,
    needed: Option<&NeededColumns>,
) -> Option<JoinOrder> {
    let n = from.len();
    if n < 2 {
        return None;
    }
    for table_ref in from {
        if !matches!(table_ref.source, TableSource::Table(_))
            || table_ref.natural
            || !matches!(
                table_ref.constraint,
                JoinConstraint::None | JoinConstraint::On(_)
            )
            || !table_ref.column_aliases.is_empty()
        {
            return None;
        }
    }
    // Reorder the leading run of inner joins; a LEFT/RIGHT/FULL join ends
    // the run and keeps its position relative to the preceding tables.
    let reorder_len = from
        .iter()
        .take_while(|table_ref| {
            matches!(
                table_ref.join,
                JoinKind::Plain | JoinKind::Inner | JoinKind::Cross
            )
        })
        .count();
    if reorder_len < 2 {
        return None;
    }
    let mut infos = Vec::with_capacity(n);
    for table_ref in from {
        let name = table_ref.table_name()?;
        let Ok(target) = resolve_table_database(pager, table_ref.schema.as_deref(), name) else {
            return None;
        };
        if !target.is_main() {
            // TEMP and attached tables use separate pagers; keep the written
            // left-to-right order for those joins.
            return None;
        }
        let Ok(info) = table_info(pager, table_ref) else {
            return None;
        };
        infos.push(info);
    }

    let mut conditions: Vec<Expr> = Vec::new();
    for table_ref in &from[..reorder_len] {
        if let Some(on) = join_on(table_ref) {
            // An inner-join ON that references a table outside the reordered
            // inner run must wait until that table is joined; leave the FROM
            // order alone so the loader can defer it.
            if let Some(tables) = expr_table_indices(on, &infos)
                && tables.iter().any(|&table| table >= reorder_len)
            {
                return None;
            }
            conditions.push(on.clone());
        }
    }
    let conjuncts: Vec<&Expr> = filter.map(split_conjuncts).unwrap_or_default();
    for conjunct in &conjuncts {
        conditions.push((*conjunct).clone());
    }
    let combined = conjoin_expressions(conditions.clone());

    // Propagate constant columns across equi-joins so a where-constant on one
    // table also narrows its join partner.
    let mut edges: Vec<((usize, usize), (usize, usize))> = Vec::new();
    let mut constants: std::collections::HashMap<(usize, usize), Value> =
        std::collections::HashMap::new();
    for condition in &conditions {
        for conjunct in split_conjuncts(condition) {
            let Expr::Binary {
                left,
                op: BinaryOp::Eq,
                right,
            } = peel(conjunct)
            else {
                continue;
            };
            let left_column = match column_operand(left) {
                Some(name) => {
                    let table = resolve_column_table(table_qualifier(left), name, &infos);
                    table.and_then(|table| {
                        infos[table]
                            .columns
                            .iter()
                            .position(|column| column.eq_ignore_ascii_case(name))
                            .map(|column| (table, column))
                    })
                }
                None => None,
            };
            let right_column = match column_operand(right) {
                Some(name) => {
                    let table = resolve_column_table(table_qualifier(right), name, &infos);
                    table.and_then(|table| {
                        infos[table]
                            .columns
                            .iter()
                            .position(|column| column.eq_ignore_ascii_case(name))
                            .map(|column| (table, column))
                    })
                }
                None => None,
            };
            match (left_column, right_column) {
                (Some(left_column), Some(right_column)) => {
                    edges.push((left_column, right_column));
                }
                (Some(column), None) => {
                    if let Ok(value) = eval_constant(right) {
                        constants.entry(column).or_insert(value);
                    }
                }
                (None, Some(column)) => {
                    if let Ok(value) = eval_constant(left) {
                        constants.entry(column).or_insert(value);
                    }
                }
                (None, None) => {}
            }
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for &(left, right) in &edges {
            if let Some(value) = constants.get(&left).cloned()
                && let std::collections::hash_map::Entry::Vacant(entry) = constants.entry(right)
            {
                let value = eval::apply_optional_affinity(
                    value,
                    infos[right.0].affinities.get(right.1).copied(),
                );
                entry.insert(value);
                changed = true;
            } else if let Some(value) = constants.get(&right).cloned()
                && let std::collections::hash_map::Entry::Vacant(entry) = constants.entry(left)
            {
                let value = eval::apply_optional_affinity(
                    value,
                    infos[left.0].affinities.get(left.1).copied(),
                );
                entry.insert(value);
                changed = true;
            }
        }
    }

    let mut table_constants: Vec<Option<Expr>> = vec![None; n];
    for table in 0..reorder_len {
        let mut exprs = Vec::new();
        for ((constant_table, column), value) in &constants {
            if *constant_table != table {
                continue;
            }
            let name = infos[table]
                .columns
                .get(*column)
                .cloned()
                .unwrap_or_default();
            exprs.push(Expr::Binary {
                left: Box::new(Expr::Column {
                    table: Some(infos[table].name.clone()),
                    name,
                }),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Literal(value_to_literal(value.clone()))),
            });
        }
        table_constants[table] = conjoin_expressions(exprs);
    }

    // WHERE conjuncts referencing exactly one table also restrict that table.
    let mut table_filters: Vec<Vec<Expr>> = vec![Vec::new(); n];
    for conjunct in &conjuncts {
        if let Some(tables) = expr_table_indices(conjunct, &infos)
            && tables.len() == 1
        {
            let table = *tables.iter().next().unwrap();
            table_filters[table].push((*conjunct).clone());
        }
    }
    let table_filters: Vec<Option<Expr>> = table_filters
        .into_iter()
        .enumerate()
        .map(|(table, mut exprs)| {
            if let Some(constant) = &table_constants[table] {
                exprs.push(constant.clone());
            }
            conjoin_expressions(exprs)
        })
        .collect();

    let mut order: Vec<usize> = Vec::with_capacity(reorder_len);
    let mut remaining: Vec<usize> = (0..reorder_len).collect();
    while !remaining.is_empty() {
        let mut best: Option<(usize, i64)> = None;
        for &candidate in &remaining {
            let filtered =
                estimate_table_rows(&infos[candidate], table_filters[candidate].as_ref(), needed);
            let cost = if order.is_empty() {
                filtered
            } else {
                estimate_probe_rows(&infos, candidate, &order, combined.as_ref(), &edges)
                    .unwrap_or(filtered)
                    .min(filtered)
            };
            if best.is_none_or(|(_, best_cost)| cost < best_cost) {
                best = Some((candidate, cost));
            }
        }
        let chosen = best.map_or(remaining[0], |(candidate, _)| candidate);
        order.push(chosen);
        remaining.retain(|&candidate| candidate != chosen);
    }
    order.extend(reorder_len..n);
    if order
        .iter()
        .enumerate()
        .all(|(position, &original)| position == original)
    {
        return None;
    }
    let tables = reorder_tables(from, &order, &infos, &edges, reorder_len)?;
    Some(JoinOrder {
        order,
        tables,
        constants: table_constants,
    })
}

fn table_qualifier(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Column { table, .. } => table.as_deref(),
        Expr::Collate { expr, .. } | Expr::Parenthesized(expr) => table_qualifier(expr),
        _ => None,
    }
}

/// Rearranges the FROM list into `order` and reattaches each ON constraint to
/// the table that completes it.
fn reorder_tables(
    from: &[TableRef],
    order: &[usize],
    infos: &[TableInfo],
    edges: &[ColumnEdge],
    reorder_len: usize,
) -> Option<Vec<TableRef>> {
    let mut position_of = vec![0usize; from.len()];
    for (position, &original) in order.iter().enumerate() {
        position_of[original] = position;
    }
    let mut attached: Vec<Vec<Expr>> = vec![Vec::new(); from.len()];
    for table_ref in from.iter().take(reorder_len) {
        let Some(on) = join_on(table_ref) else {
            continue;
        };
        let tables = expr_table_indices(on, infos)?;
        let latest = tables.iter().map(|&table| position_of[table]).max()?;
        if latest == 0 {
            // A condition on the first table alone belongs in its scan filter,
            // which this path does not reorder.
            return None;
        }
        let target = order[latest];
        attached[target].push(on.clone());
    }
    let mut tables = Vec::with_capacity(from.len());
    for (position, &original) in order.iter().enumerate() {
        let mut table_ref = from[original].clone();
        if original >= reorder_len {
            tables.push(table_ref);
            continue;
        }
        let mut combined = conjoin_expressions(std::mem::take(&mut attached[original]));
        if combined.is_none() && position > 0 {
            // A table joined through a transitive equality (A=B AND B=C)
            // gets an explicit probe equality against an earlier table.
            let earlier: BTreeSet<usize> = order[..position].iter().copied().collect();
            'candidate: for column in 0..infos[original].columns.len() {
                let mut seen = vec![(original, column)];
                let mut index = 0usize;
                while index < seen.len() {
                    let node = seen[index];
                    index += 1;
                    if earlier.contains(&node.0) {
                        let left = Expr::Column {
                            table: Some(infos[node.0].name.clone()),
                            name: infos[node.0].columns[node.1].clone(),
                        };
                        let right = Expr::Column {
                            table: Some(infos[original].name.clone()),
                            name: infos[original].columns[column].clone(),
                        };
                        combined = Some(Expr::Binary {
                            left: Box::new(left),
                            op: BinaryOp::Eq,
                            right: Box::new(right),
                        });
                        break 'candidate;
                    }
                    for &(edge_left, edge_right) in edges {
                        let next = if edge_left == node {
                            edge_right
                        } else if edge_right == node {
                            edge_left
                        } else {
                            continue;
                        };
                        if !seen.contains(&next) {
                            seen.push(next);
                        }
                    }
                }
            }
        }
        table_ref.on.clone_from(&combined);
        table_ref.constraint = match combined {
            Some(expr) => JoinConstraint::On(expr),
            None => JoinConstraint::None,
        };
        tables.push(table_ref);
    }
    Some(tables)
}

/// Restores a loaded source's table and column order to the original FROM
/// order after joining in a reordered sequence.
fn restore_source_order(source: &mut Source, order: &[usize]) {
    let n = order.len();
    if source.tables.len() != n {
        return;
    }
    let mut position_of = vec![0usize; n];
    for (position, &original) in order.iter().enumerate() {
        position_of[original] = position;
    }
    let widths: Vec<usize> = source
        .tables
        .iter()
        .map(|table| table.columns.len())
        .collect();
    let mut slots: Vec<Option<SourceTable>> = std::mem::take(&mut source.tables)
        .into_iter()
        .map(Some)
        .collect();
    source.tables = (0..n)
        .map(|original| slots[position_of[original]].take().unwrap())
        .collect();
    for row in &mut source.rows {
        let mut segments: Vec<Vec<Value>> = Vec::with_capacity(n);
        let mut offset = 0usize;
        for width in &widths {
            let end = (offset + *width).min(row.values.len());
            segments.push(row.values.get(offset..end).unwrap_or(&[]).to_vec());
            offset += *width;
        }
        let mut values = Vec::with_capacity(row.values.len());
        for original in 0..n {
            values.extend(segments[position_of[original]].iter().cloned());
        }
        row.values = values;
        if row.rowids.len() == n {
            let old = row.rowids.clone();
            row.rowids = (0..n).map(|original| old[position_of[original]]).collect();
        }
    }
}

/// Metadata for the FROM items after `position`, used to keep join probes
/// from evaluating columns of tables that have not been joined yet.
fn later_source_tables(
    pager: &mut Pager,
    tables_ref: &[TableRef],
    position: usize,
) -> Option<Vec<SourceTable>> {
    let mut later = Vec::new();
    for table_ref in tables_ref.iter().skip(position + 1) {
        let name = table_ref.table_name()?;
        let target = resolve_table_database(pager, table_ref.schema.as_deref(), name).ok()?;
        let info = with_database(pager, target, |sub| table_info(sub, table_ref)).ok()?;
        later.push(
            SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            )
            .with_rowid(!info.without_rowid),
        );
    }
    Some(later)
}

/// Drops WHERE conjuncts that reference tables joined after the current one.
fn join_probe_filter(filter: Option<&Expr>, later: &[SourceTable]) -> Option<Expr> {
    let filter = filter?;
    if later.is_empty() {
        return Some(filter.clone());
    }
    let kept: Vec<Expr> = split_conjuncts(filter)
        .into_iter()
        .filter(|conjunct| !expr_references_tables(conjunct, later))
        .cloned()
        .collect();
    conjoin_expressions(kept)
}

fn table_matches_qualifier(table: &SourceTable, qualifier: &str) -> bool {
    table.name.eq_ignore_ascii_case(qualifier)
        || qualifier
            .rsplit('.')
            .next()
            .is_some_and(|last| last.eq_ignore_ascii_case(&table.name))
}

fn table_has_visible_column(table: &SourceTable, name: &str) -> bool {
    table.columns.iter().enumerate().any(|(index, column)| {
        !table.hidden.get(index).copied().unwrap_or(false) && column.eq_ignore_ascii_case(name)
    })
}

/// Whether an ON expression references a table joined after `position`.
fn on_references_later_tables(
    pager: &mut Pager,
    tables_ref: &[TableRef],
    position: usize,
    on: &Expr,
    joined: &[SourceTable],
    right: &[SourceTable],
) -> bool {
    let mut explicit_refs = Vec::new();
    let mut bare_refs = Vec::new();
    visit_expr(on, &mut |table, name| match table {
        Some(table) => explicit_refs.push(table.to_owned()),
        None => bare_refs.push(name.to_owned()),
    });
    if explicit_refs.is_empty() && bare_refs.is_empty() {
        return false;
    }
    let later_names: Vec<String> = tables_ref
        .iter()
        .skip(position + 1)
        .map(|table| table.display_name().to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    for qualifier in &explicit_refs {
        let (skip, qualifier) = eval::outer_column_table(qualifier);
        if skip != 0 {
            continue;
        }
        if joined
            .iter()
            .chain(right)
            .any(|table| table_matches_qualifier(table, qualifier))
        {
            continue;
        }
        if later_names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(qualifier))
        {
            return true;
        }
    }
    let mut later_tables: Option<Vec<SourceTable>> = None;
    for name in &bare_refs {
        if eval::is_rowid_name(name)
            && joined.iter().chain(right).any(|table| table.has_rowid)
        {
            continue;
        }
        if joined
            .iter()
            .chain(right)
            .any(|table| table_has_visible_column(table, name))
        {
            continue;
        }
        let later = later_tables.get_or_insert_with(|| {
            later_source_tables(pager, tables_ref, position).unwrap_or_default()
        });
        if eval::is_rowid_name(name) && later.iter().any(|table| table.has_rowid) {
            return true;
        }
        if later
            .iter()
            .any(|table| table_has_visible_column(table, name))
        {
            return true;
        }
    }
    false
}

/// The already-joined left sources and the new right source of a join step.
struct JoinSides<'a> {
    joined: &'a [SourceTable],
    right: &'a [SourceTable],
}

/// Defers an inner-join ON that references later tables; rejects forward
/// references on outer joins or joins accompanied by RIGHT/FULL joins.
fn defer_forward_on(
    pager: &mut Pager,
    planned_tables: &[TableRef],
    position: usize,
    join_ref: &TableRef,
    sides: &JoinSides<'_>,
    has_right_or_full: bool,
    deferred: &mut Vec<Expr>,
) -> Result<Option<TableRef>> {
    let Some(on) = join_on(join_ref) else {
        return Ok(None);
    };
    if !on_references_later_tables(pager, planned_tables, position, on, sides.joined, sides.right) {
        return Ok(None);
    }
    if matches!(
        join_ref.join,
        JoinKind::Left | JoinKind::Right | JoinKind::Full
    ) || has_right_or_full
    {
        return Err(Error::Syntax {
            message: "ON clause references tables to its right".to_owned(),
            offset: usize::MAX,
        });
    }
    deferred.push(on.clone());
    let mut modified = join_ref.clone();
    modified.constraint = JoinConstraint::None;
    modified.on = None;
    Ok(Some(modified))
}

/// Applies deferred inner-join ON conditions after all involved tables exist.
fn apply_deferred_on(
    source: &mut Source,
    deferred: &[Expr],
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<()> {
    if deferred.is_empty() {
        return Ok(());
    }
    let rows = std::mem::take(&mut source.rows);
    let mut kept = Vec::with_capacity(rows.len());
    for row in rows {
        let scope = row_scope(&source.tables, &row);
        let context = RowContext::nested(&scope, outer);
        let mut hooks = ExecutorHooks { pager: &mut *pager };
        let mut keep = true;
        for expr in deferred {
            if !eval::is_truthy(&eval::eval_with(expr, &context, &mut hooks)?) {
                keep = false;
                break;
            }
        }
        if keep {
            kept.push(row);
        }
    }
    source.rows = kept;
    Ok(())
}

/// Loads the FROM clause, joining tables left to right.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn load_from(
    pager: &mut Pager,
    from: &[TableRef],
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
) -> Result<Source> {
    load_from_hinted(pager, from, filter, outer, row_cap, &[], None)
}

/// [`load_from`] with ORDER BY and column-usage hints for the planner.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn load_from_hinted(
    pager: &mut Pager,
    from: &[TableRef],
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
    order: &[(Expr, bool)],
    needed: Option<&NeededColumns>,
) -> Result<Source> {
    if from.is_empty() {
        return Ok(Source {
            tables: Vec::new(),
            rows: vec![SourceRow {
                values: Vec::new(),
                rowids: Vec::new(),
            }],
        });
    }
    if from.len() == 1 {
        return load_source(
            pager,
            &from[0],
            filter,
            outer,
            row_cap,
            LoadHints { order, needed },
            JoinReserve::default(),
        );
    }

    // Reorder an all-inner join when statistics show a cheaper starting
    // table; the ON constraints are reattached to the table that completes
    // them and the result columns are restored to FROM order at the end.
    let planned = join_order(pager, from, filter, needed);
    let order_indices: Vec<usize> = planned.as_ref().map_or_else(
        || (0..from.len()).collect(),
        |planned| planned.order.clone(),
    );
    let tables_ref: Vec<TableRef> = planned
        .as_ref()
        .map_or_else(|| from.to_vec(), |planned| planned.tables.clone());
    let constants: Vec<Option<Expr>> = planned.as_ref().map_or_else(
        || vec![None; from.len()],
        |planned| planned.constants.clone(),
    );

    // Push WHERE conjuncts (and propagated constants) that only touch the
    // first table into its scan. RIGHT and FULL joins can keep first-table
    // rows that the WHERE clause later rejects, so the pushdown would change
    // which rows are NULL-extended.
    let has_right_or_full = tables_ref
        .iter()
        .skip(1)
        .any(|table| matches!(table.join, JoinKind::Right | JoinKind::Full));
    let first_index = order_indices[0];
    let first_filter = if !has_right_or_full && tables_ref[0].table_name().is_some() {
        let first_name = tables_ref[0].display_name();
        let mut pushed: Vec<Expr> = filter
            .map(split_conjuncts)
            .unwrap_or_default()
            .into_iter()
            .filter(|conjunct| only_references(conjunct, first_name))
            .cloned()
            .collect();
        if let Some(constant) = &constants[first_index] {
            pushed.push(constant.clone());
        }
        conjoin_expressions(pushed)
    } else {
        None
    };

    // Reserve room for the right-hand tail of the first table's rows so the
    // join probe does not have to reallocate every row's value vector. The
    // prefetched metadata is reused by the next iteration.
    let mut prefetched_info: Option<TableInfo> = None;
    let first_reserve = if tables_ref[0].table_name().is_some()
        && let Some(name) = tables_ref[1].table_name()
    {
        match resolve_table_database(pager, tables_ref[1].schema.as_deref(), name)
            .and_then(|target| with_database(pager, target, |sub| table_info(sub, &tables_ref[1])))
        {
            Ok(info) => {
                let reserve = JoinReserve {
                    values: info.columns.len(),
                    rowids: 1,
                };
                prefetched_info = Some(info);
                reserve
            }
            Err(_) => JoinReserve::default(),
        }
    } else {
        JoinReserve::default()
    };

    let mut source = Source {
        tables: Vec::new(),
        rows: vec![SourceRow {
            values: Vec::new(),
            rowids: Vec::new(),
        }],
    };
    let mut deferred_on: Vec<Expr> = Vec::new();
    for (position, table_ref) in tables_ref.iter().enumerate() {
        let original_index = order_indices[position];
        if position == 0 {
            source = load_source(
                pager,
                table_ref,
                first_filter.as_ref(),
                outer,
                None,
                LoadHints {
                    order: &[],
                    needed,
                },
                first_reserve,
            )?;
            continue;
        }
        if table_ref.table_name().is_some() {
            let name = table_ref.table_name().unwrap_or_default();
            let target = resolve_table_database(pager, table_ref.schema.as_deref(), name)?;
            let info = if position == 1 {
                match prefetched_info.take() {
                    Some(info) => info,
                    None => with_database(pager, target, |sub| table_info(sub, table_ref))?,
                }
            } else {
                with_database(pager, target, |sub| table_info(sub, table_ref))?
            };
            let probe_safe = target.is_main()
                && matches!(
                    table_ref.join,
                    JoinKind::Plain | JoinKind::Inner | JoinKind::Left | JoinKind::Cross
                );
            let left_width = column_count(&source.tables);
            let right_meta = SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            )
            .with_types(info.types.clone())
            .with_rowid(!info.without_rowid);
            let qualified_ref = if join_on(table_ref).is_some_and(expr_has_unqualified_rowid) {
                let mut sources = rowid_sources(&source.tables);
                sources.push(RowidSource::from_table(&right_meta));
                qualify_join_on(table_ref, &sources, outer)
            } else {
                None
            };
            let effective_ref = qualified_ref.as_ref().unwrap_or(table_ref);
            let deferred_ref = defer_forward_on(
                pager,
                &tables_ref,
                position,
                effective_ref,
                &JoinSides {
                    joined: &source.tables,
                    right: std::slice::from_ref(&right_meta),
                },
                has_right_or_full,
                &mut deferred_on,
            )?;
            let effective_ref = deferred_ref.as_ref().unwrap_or(effective_ref);
            let pairs = using_pairs(effective_ref, &source.tables, &right_meta, left_width)?;
            let probe = if probe_safe {
                let probe_filter = if filter.is_some() && position + 1 < tables_ref.len() {
                    match later_source_tables(pager, &tables_ref, position) {
                        Some(later) => join_probe_filter(filter, &later),
                        None => None,
                    }
                } else {
                    filter.cloned()
                };
                probe_for_join(
                    effective_ref,
                    &info,
                    &source.tables,
                    &pairs,
                    left_width,
                    probe_filter.as_ref(),
                )
                .filter(|(left_exprs, _)| probe_covers_on(effective_ref, &info, left_exprs))
            } else {
                None
            };
            if let Some((left_exprs, lookup)) = probe {
                source = match &lookup {
                    Lookup::Rowid => join_with_rowid_lookup(
                        pager,
                        source,
                        &info,
                        &left_exprs,
                        effective_ref.join == JoinKind::Left,
                        outer,
                        needed,
                    )?,
                    Lookup::Index(_) => join_with_lookup(
                        pager,
                        source,
                        &info,
                        &lookup,
                        &left_exprs,
                        effective_ref.join == JoinKind::Left,
                        outer,
                    )?,
                };
                apply_merges(&mut source.tables, &pairs, effective_ref.join);
                continue;
            }
            let constant_filter = constants[original_index].as_ref();
            let right = with_database(pager, target, |sub| {
                scan_table(
                    sub,
                    &info,
                    constant_filter,
                    &[],
                    None,
                    JoinReserve::default(),
                )
            })?;
            source = join(source, right, effective_ref, outer, pager)?;
        } else {
            if function_call(table_ref).is_some_and(|(_, args, _)| {
                function_args_reference_tables(args, &source.tables)
            }) {
                source = join_correlated_function(pager, source, table_ref, outer)?;
                continue;
            }
            let right = load_source(
                pager,
                table_ref,
                None,
                outer,
                None,
                LoadHints {
                    order: &[],
                    needed: None,
                },
                JoinReserve::default(),
            )?;
            let qualified_ref = if join_on(table_ref).is_some_and(expr_has_unqualified_rowid) {
                let mut sources = rowid_sources(&source.tables);
                sources.extend(right.tables.iter().map(RowidSource::from_table));
                qualify_join_on(table_ref, &sources, outer)
            } else {
                None
            };
            let effective_ref = qualified_ref.as_ref().unwrap_or(table_ref);
            let deferred_ref = defer_forward_on(
                pager,
                &tables_ref,
                position,
                effective_ref,
                &JoinSides {
                    joined: &source.tables,
                    right: &right.tables,
                },
                has_right_or_full,
                &mut deferred_on,
            )?;
            let effective_ref = deferred_ref.as_ref().unwrap_or(effective_ref);
            source = join(source, right, effective_ref, outer, pager)?;
        }
    }
    apply_deferred_on(&mut source, &deferred_on, outer, pager)?;
    if planned.is_some() {
        restore_source_order(&mut source, &order_indices);
    }
    Ok(source)
}

/// Key rules of one index term, using its `COLLATE` or the column's.
pub(in crate::exec) fn term_key_field(
    def: &TableDef,
    column: usize,
    collation: Option<&str>,
    descending: bool,
) -> Result<KeyField> {
    let name = collation.or_else(|| {
        def.columns
            .get(column)
            .and_then(|column| column.collation.as_deref())
    });
    Ok(KeyField::new(resolve_collation_known(name)?, descending))
}

/// Primary key fields appended to a WITHOUT ROWID index, inheriting the
/// primary key's collation and sort order.
pub(in crate::exec) fn pk_suffix_fields(
    def: &TableDef,
    key: &[(usize, Option<String>)],
) -> Result<Vec<(usize, KeyField)>> {
    if !def.without_rowid {
        return Ok(Vec::new());
    }
    let mut suffix = Vec::new();
    for pk in &def.primary_key {
        let collation = column_collation(def, pk);
        if key.iter().any(|(column, existing)| {
            *column == pk.column && same_collation(existing.as_deref(), collation.as_deref())
        }) {
            continue;
        }
        let field = KeyField::new(
            resolve_collation_known(collation.as_deref())?,
            pk.descending,
        );
        suffix.push((pk.column, field));
    }
    Ok(suffix)
}

/// Key rules for an index record: its terms, then the rowid or the primary
/// key suffix. Also returns the suffix columns, in record order.
pub(in crate::exec) fn index_key_info(
    def: &TableDef,
    terms: &[(usize, Option<String>, bool)],
    encoding: TextEncoding,
) -> Result<(KeyInfo, Vec<usize>)> {
    let key: Vec<(usize, Option<String>)> = terms
        .iter()
        .map(|(column, collation, _)| {
            let effective = collation.clone().or_else(|| {
                def.columns
                    .get(*column)
                    .and_then(|column| column.collation.clone())
            });
            (*column, effective)
        })
        .collect();
    let mut fields = Vec::with_capacity(terms.len() + def.primary_key.len() + 1);
    for (column, collation, descending) in terms {
        fields.push(term_key_field(
            def,
            *column,
            collation.as_deref(),
            *descending,
        )?);
    }
    let suffix = pk_suffix_fields(def, &key)?;
    for (_, field) in &suffix {
        fields.push(*field);
    }
    if !def.without_rowid {
        fields.push(KeyField::ASC_BINARY);
    }
    Ok((
        KeyInfo::new(fields).with_encoding(encoding),
        suffix.iter().map(|(column, _)| *column).collect(),
    ))
}

/// Builds index metadata for indexes we can parse and safely use.
pub(in crate::exec) fn readable_indexes(
    entries: &[schema::SchemaEntry],
    table_name: &str,
    def: &TableDef,
    encoding: TextEncoding,
) -> Vec<IndexInfo> {
    let mut indexes = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == "index" && entry.table_name.eq_ignore_ascii_case(table_name))
    {
        let Some(sql) = entry.sql.as_deref() else {
            continue;
        };
        let Ok(create) = parser::parse_index_def(sql) else {
            continue;
        };
        let mut column_indices = Vec::with_capacity(create.columns.len());
        let mut terms = Vec::with_capacity(create.columns.len());
        let mut resolved = true;
        for term in &create.columns {
            if let Some(index) = def
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&term.name))
            {
                column_indices.push(index);
                terms.push((index, term.collation.clone(), term.descending));
            } else {
                resolved = false;
                break;
            }
        }
        if resolved && let Ok((key_info, pk_suffix)) = index_key_info(def, &terms, encoding) {
            indexes.push(IndexInfo {
                root: entry.root_page,
                column_indices,
                key_info,
                unique: create.unique,
                pk_suffix,
                filter: create.filter.clone().map(Box::new),
            });
        }
    }
    indexes
}

/// Explicit `COLLATE` on an expression, looking through parentheses.
pub(in crate::exec) fn explicit_collation(expr: &Expr) -> Option<Collation> {
    match expr {
        Expr::Collate { collation, .. } => Collation::from_name(collation),
        Expr::Parenthesized(inner) => explicit_collation(inner),
        _ => None,
    }
}

/// Declared collation of a column expression.
pub(in crate::exec) fn column_declared_collation(
    expr: &Expr,
    columns: &[String],
    collations: &[Collation],
) -> Option<Collation> {
    let Expr::Column { name, .. } = expr else {
        return None;
    };
    columns
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name))
        .and_then(|index| collations.get(index).copied())
}

/// Collation of a binary comparison, matching the evaluator's precedence.
pub(in crate::exec) fn comparison_collation(
    left: &Expr,
    right: &Expr,
    columns: &[String],
    collations: &[Collation],
) -> Collation {
    explicit_collation(left)
        .or_else(|| explicit_collation(right))
        .or_else(|| column_declared_collation(left, columns, collations))
        .or_else(|| column_declared_collation(right, columns, collations))
        .unwrap_or_default()
}

/// Whether a partial index's filter is implied by a query filter.
pub(in crate::exec) fn index_applies(
    info: &TableInfo,
    index: &IndexInfo,
    filter: Option<&Expr>,
) -> bool {
    let Some(index_filter) = index.filter.as_deref() else {
        return true;
    };
    let Some(filter) = filter else {
        return false;
    };
    filter_implies(filter, index_filter, info)
}

/// Top-level AND conjuncts, looking through parentheses.
fn peeled_conjuncts(expr: &Expr) -> Vec<&Expr> {
    match peel(expr) {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            let mut conjuncts = peeled_conjuncts(left);
            conjuncts.extend(peeled_conjuncts(right));
            conjuncts
        }
        other => vec![other],
    }
}

/// Whether `query` implies `target` for the planner: every AND-conjunct of
/// `target` must appear syntactically among the query's conjuncts (mirrored
/// comparisons and parentheses are normalized). Like SQLite's
/// `sqlite3ExprImpliesExpr`, this is deliberate: `a = 60` does not prove
/// `a > 50` even though mathematically it does.
fn filter_implies(query: &Expr, target: &Expr, info: &TableInfo) -> bool {
    let query_conjuncts = peeled_conjuncts(query);
    let target_conjuncts = peeled_conjuncts(target);
    target_conjuncts
        .iter()
        .all(|target| conjunct_implied(&query_conjuncts, target, info))
}

fn conjunct_implied(query: &[&Expr], target: &Expr, info: &TableInfo) -> bool {
    let target = peel(target);
    query.iter().any(|candidate| {
        let candidate = peel(candidate);
        if candidate == target {
            return true;
        }
        match (
            comparison_term(candidate, &info.columns, &info.collations),
            comparison_term(target, &info.columns, &info.collations),
        ) {
            (
                Some((left_column, left, left_collation)),
                Some((right_column, right, right_collation)),
            ) => {
                left_column.eq_ignore_ascii_case(right_column)
                    && left == right
                    && left_collation == right_collation
            }
            _ => false,
        }
    })
}

/// Extracts rowid bounds from `rowid BETWEEN ..`, comparisons and their
/// AND combinations. Bounds are inclusive; anything unrecognized is None.
pub(in crate::exec) fn rowid_bounds(
    expr: &Expr,
    info: &TableInfo,
) -> Option<(Option<i64>, Option<i64>)> {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => match (rowid_bounds(left, info), rowid_bounds(right, info)) {
            (Some((left_start, left_end)), Some((right_start, right_end))) => Some((
                max_bound(left_start, right_start),
                min_bound(left_end, right_end),
            )),
            (Some(bounds), None) | (None, Some(bounds)) => Some(bounds),
            (None, None) => None,
        },
        Expr::Between {
            expr,
            low,
            high,
            not: false,
        } if is_rowid_column(expr, info) => {
            Some((Some(integer_constant(low)?), Some(integer_constant(high)?)))
        }
        Expr::Binary { left, op, right } => {
            if is_rowid_column(left, info) {
                let value = integer_constant(right)?;
                match op {
                    BinaryOp::Eq => Some((Some(value), Some(value))),
                    BinaryOp::Gt => Some((Some(value.saturating_add(1)), None)),
                    BinaryOp::GtEq => Some((Some(value), None)),
                    BinaryOp::Lt => Some((None, Some(value.saturating_sub(1)))),
                    BinaryOp::LtEq => Some((None, Some(value))),
                    _ => None,
                }
            } else if is_rowid_column(right, info) {
                let value = integer_constant(left)?;
                match op {
                    BinaryOp::Eq => Some((Some(value), Some(value))),
                    BinaryOp::Lt => Some((Some(value.saturating_add(1)), None)),
                    BinaryOp::LtEq => Some((Some(value), None)),
                    BinaryOp::Gt => Some((None, Some(value.saturating_sub(1)))),
                    BinaryOp::GtEq => Some((None, Some(value))),
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(in crate::exec) fn is_rowid_column(expr: &Expr, info: &TableInfo) -> bool {
    if info.without_rowid {
        return false;
    }
    let Expr::Column { name, .. } = expr else {
        return false;
    };
    if info
        .columns
        .iter()
        .any(|column| column.eq_ignore_ascii_case(name))
    {
        // A real column shadows the rowid, unless it is the rowid alias.
        return info.alias_indices.iter().any(|&index| {
            info.columns
                .get(index)
                .is_some_and(|column| column.eq_ignore_ascii_case(name))
        });
    }
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|alias| name.eq_ignore_ascii_case(alias))
}

pub(in crate::exec) fn integer_constant(expr: &Expr) -> Option<i64> {
    match eval_constant(expr).ok()? {
        Value::Integer(value) => Some(value),
        _ => None,
    }
}

pub(in crate::exec) fn max_bound(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (left, right) => left.or(right),
    }
}

pub(in crate::exec) fn min_bound(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    }
}

/// Global column slot of a plain column reference when it can be read straight
/// from the left row without expression evaluation.
fn direct_probe_column(expr: &Expr, tables: &[SourceTable]) -> Option<usize> {
    let Expr::Column { table, name } = expr else {
        return None;
    };
    // Only the single-table left side of the first join is resolved directly;
    // multi-table scopes keep the general evaluator so merged columns and
    // shadowing rules stay exact.
    let [source] = tables else {
        return None;
    };
    if let Some(qualifier) = table
        && !qualifier.eq_ignore_ascii_case(&source.name)
    {
        return None;
    }
    let column = source
        .columns
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name))?;
    if table.is_none() && source.hidden.get(column).copied().unwrap_or(false) {
        return None;
    }
    // A merged USING/NATURAL column reads through its merge expression, not
    // the raw slot; leave it to the evaluator.
    if source.merged.get(column).and_then(Option::as_ref).is_some() {
        return None;
    }
    Some(column)
}

/// Converts one left-hand probe value the way the join equality would, then
/// applies the rowid alias's INTEGER affinity.
fn rowid_probe_key(value: &Value, conversion: Option<Affinity>) -> Option<i64> {
    if value.is_null() || value.is_nan() {
        return None;
    }
    if let Value::Integer(rowid) = value
        && !matches!(conversion, Some(Affinity::Text | Affinity::Real))
    {
        return Some(*rowid);
    }
    let value = eval::apply_optional_affinity(value.clone(), conversion);
    if value.is_null() || value.is_nan() {
        return None;
    }
    match value.apply_affinity(Affinity::Integer) {
        Value::Integer(rowid) => Some(rowid),
        _ => None,
    }
}

/// Projected decode state for right-hand rows fetched during a join probe.
struct ProbeDecode {
    encoding: TextEncoding,
    mask: Option<Vec<bool>>,
    decode_any: bool,
    scratch: Option<super::super::ProjectedDecodeScratch>,
}

impl ProbeDecode {
    fn new(info: &TableInfo, needed: Option<&NeededColumns>, encoding: TextEncoding) -> Self {
        // Rowid aliases are filled from the probed rowid below; decoding them
        // as record fields is wasted work (and would write them twice).
        let (mask, decode_any, scratch) =
            prepare_scan_decode(info, needed_column_mask(info, needed));
        Self {
            encoding,
            mask,
            decode_any,
            scratch,
        }
    }

    /// Decodes a raw table payload into `out`, filling rowid aliases and
    /// applying defaults/real affinities via [`ProjectedDecodeScratch`].
    fn decode_into(
        &self,
        info: &TableInfo,
        payload: &[u8],
        rowid: i64,
        out: &mut [Value],
    ) -> Result<()> {
        if let Some(mask) = self.mask.as_deref() {
            if self.decode_any {
                let def = info
                    .def
                    .as_ref()
                    .expect("projected decode requires a table definition");
                let scratch = self
                    .scratch
                    .as_ref()
                    .expect("projected decode scratch initialized");
                scratch.decode_row_projected_into(
                    def,
                    payload,
                    self.encoding,
                    Some(rowid),
                    mask,
                    out,
                )?;
            } else {
                // Preserve record validation when every stored field is
                // projected away.
                record::decode_projected_with(payload, &[], &mut [], self.encoding)?;
            }
        } else {
            let fields = record::parse_with(payload, self.encoding)?;
            let right_values = match info.def.as_ref() {
                Some(def) => decode_row(def, &fields, Some(rowid))?,
                None => fields,
            };
            for (slot, value) in out.iter_mut().zip(right_values) {
                *slot = value;
            }
        }
        for &index in &info.alias_indices {
            if let Some(slot) = out.get_mut(index) {
                *slot = Value::Integer(rowid);
            }
        }
        Ok(())
    }
}

/// Whether every conjunct of the join's ON clause is represented by the
/// expressions the probe evaluates.
///
/// [`probe_for_join`] replaces the whole ON clause with the probe, but
/// [`align_join_probe`] keeps only one expression per right column (and only
/// the leading index prefix). Extra conjuncts, such as a second equality on
/// the same right column, cannot be folded into the probe; reject it so the
/// caller falls back to the nested-loop join and evaluates the full ON clause.
fn probe_covers_on(table_ref: &TableRef, info: &TableInfo, left_exprs: &[Expr]) -> bool {
    let Some(on) = join_on(table_ref) else {
        return true;
    };
    let equalities = join_equalities(Some(on), info);
    if equalities.len() != split_conjuncts(on).len() || left_exprs.len() < equalities.len() {
        return false;
    }
    equalities
        .iter()
        .all(|(expr, _)| left_exprs.contains(*expr))
}

/// Appends the decoded right-hand columns for a matched rowid probe.
fn push_probe_match(
    left_row: &mut SourceRow,
    right_width: usize,
    info: &TableInfo,
    decode: &ProbeDecode,
    bytes: &[u8],
    found: i64,
) -> Result<()> {
    let left_len = left_row.values.len();
    left_row.values.resize(left_len + right_width, Value::Null);
    decode.decode_into(info, bytes, found, &mut left_row.values[left_len..])?;
    left_row.rowids.push(Some(found));
    Ok(())
}

/// Probes a rowid/INTEGER PRIMARY KEY directly for sorted left keys, keeping
/// one table cursor and decoding only the right-hand columns the query reads.
/// Reuses each left row's value vector for its joined row.
#[allow(clippy::too_many_arguments)]
fn probe_rowid_direct(
    pager: &mut Pager,
    left_rows: Vec<SourceRow>,
    info: &TableInfo,
    column: usize,
    conversion: Option<Affinity>,
    is_left_join: bool,
    decode: &ProbeDecode,
) -> Result<Vec<SourceRow>> {
    let right_width = info.columns.len();
    let mut rows = Vec::with_capacity(left_rows.len());
    let mut cursor: Option<crate::storage::btree::TableCursor<'_>> = None;
    let mut pending: Option<(i64, Vec<u8>)> = None;
    let mut last_key: Option<i64> = None;
    let mut root_checked = false;
    let mut exhausted = false;

    for mut left_row in left_rows {
        let wanted = left_row
            .values
            .get(column)
            .and_then(|value| rowid_probe_key(value, conversion));

        let Some(wanted) = wanted else {
            if is_left_join {
                let width = left_row.values.len();
                left_row.values.resize(width + right_width, Value::Null);
                left_row.rowids.push(None);
                rows.push(left_row);
            }
            continue;
        };

        if last_key.is_some_and(|last| wanted <= last) {
            cursor = None;
            pending = None;
            exhausted = false;
        }
        last_key = Some(wanted);

        let mut matched = false;
        if !exhausted {
            if cursor.is_none() {
                if !root_checked {
                    table::check_root_page(pager, info.root)?;
                    root_checked = true;
                }
                cursor = Some(crate::storage::btree::TableCursor::seek(
                    pager, info.root, wanted,
                )?);
            }
            loop {
                // A row that jumped past an earlier key is kept until a
                // later left row asks for it.
                if let Some((found, bytes)) = pending.take() {
                    if found < wanted {
                        continue;
                    }
                    if found == wanted {
                        push_probe_match(&mut left_row, right_width, info, decode, &bytes, found)?;
                        matched = true;
                    } else {
                        pending = Some((found, bytes));
                    }
                    break;
                }
                let next = {
                    let open = cursor.as_mut().expect("cursor is open");
                    open.next_row_ref()
                };
                match next {
                    Some(Ok((found, bytes))) => {
                        if found < wanted {
                            continue;
                        }
                        if found == wanted {
                            // Decode straight from the page buffer without
                            // copying the payload into a fresh Vec.
                            push_probe_match(&mut left_row, right_width, info, decode, &bytes, found)?;
                            matched = true;
                        } else {
                            pending = Some((found, bytes.into_owned()));
                        }
                        break;
                    }
                    Some(Err(err)) => return Err(err),
                    None => {
                        cursor = None;
                        exhausted = true;
                        break;
                    }
                }
            }
        }

        if matched {
            rows.push(left_row);
        } else if is_left_join {
            let width = left_row.values.len();
            left_row.values.resize(width + right_width, Value::Null);
            left_row.rowids.push(None);
            rows.push(left_row);
        }
    }
    Ok(rows)
}

/// Joins one table by probing a rowid or INTEGER PRIMARY KEY for each left row.
///
/// Mirrors [`join_with_lookup`] but materialises the probe result straight
/// from the table payload, decoding only the right-hand columns the query
/// reads, and reuses the left row's value vector for the joined row.
#[allow(clippy::too_many_lines)]
fn join_with_rowid_lookup(
    pager: &mut Pager,
    mut left: Source,
    info: &TableInfo,
    left_exprs: &[Expr],
    is_left_join: bool,
    outer: Option<&RowContext<'_>>,
    needed: Option<&NeededColumns>,
) -> Result<Source> {
    let right_width = info.columns.len();
    let right_affinities = [Some(Affinity::Integer)];
    let left_conversions: Vec<Option<Affinity>> = left_exprs
        .iter()
        .zip(&right_affinities)
        .map(|(expr, right)| eval::affinity_pair(expression_affinity(expr, &left.tables), *right).0)
        .collect();
    let decode = ProbeDecode::new(info, needed, pager.header().text_encoding);
    let left_rows = std::mem::take(&mut left.rows);

    let rows = if left_exprs.len() == 1
        && let Some(column) = direct_probe_column(&left_exprs[0], &left.tables)
    {
        probe_rowid_direct(
            pager,
            left_rows,
            info,
            column,
            left_conversions[0],
            is_left_join,
            &decode,
        )?
    } else {
        let mut rows = Vec::with_capacity(left_rows.len());
        let mut keys = Vec::with_capacity(left_exprs.len());
        for mut left_row in left_rows {
            keys.clear();
            let mut has_null = false;
            {
                let scope = row_scope(&left.tables, &left_row);
                let context = RowContext::nested(&scope, outer);
                let mut hooks = ExecutorHooks { pager: &mut *pager };
                for (expr, conversion) in left_exprs.iter().zip(&left_conversions) {
                    let key = eval::eval_with(expr, &context, &mut hooks)?;
                    // A NULL (or NaN) key never compares equal, even to an
                    // index entry that also holds NULL.
                    if key.is_null() || key.is_nan() {
                        has_null = true;
                        break;
                    }
                    keys.push(eval::apply_optional_affinity(key, *conversion));
                }
            }
            let rowid = if has_null {
                None
            } else {
                match keys
                    .first()
                    .map(|key| key.apply_affinity(Affinity::Integer))
                {
                    Some(Value::Integer(rowid)) => Some(rowid),
                    _ => None,
                }
            };
            let mut matched = false;
            if let Some(rowid) = rowid {
                table::check_root_page(pager, info.root)?;
                let mut cursor = crate::storage::btree::TableCursor::seek(pager, info.root, rowid)?;
                match cursor.next_row_ref() {
                    Some(Ok((found, payload))) if found == rowid => {
                        let left_len = left_row.values.len();
                        left_row.values.resize(left_len + right_width, Value::Null);
                        decode.decode_into(
                            info,
                            &payload,
                            rowid,
                            &mut left_row.values[left_len..],
                        )?;
                        left_row.rowids.push(Some(rowid));
                        matched = true;
                    }
                    Some(Ok(_)) | None => {}
                    Some(Err(err)) => return Err(err),
                }
            }
            if matched {
                rows.push(left_row);
            } else if is_left_join {
                let width = left_row.values.len();
                left_row.values.resize(width + right_width, Value::Null);
                left_row.rowids.push(None);
                rows.push(left_row);
            }
        }
        rows
    };

    left.tables.push(
        SourceTable::new(
            info.name.clone(),
            info.columns.clone(),
            info.collations.clone(),
            info.affinities.clone(),
        )
        .with_types(info.types.clone())
        .with_rowid(!info.without_rowid),
    );
    left.rows = rows;
    Ok(left)
}

/// Fetches table rows through an index prefix probe.
pub(in crate::exec) fn index_lookup(
    pager: &mut Pager,
    index: &IndexInfo,
    prefix: &[Value],
    table_root: u32,
) -> Result<Vec<(i64, Vec<Value>)>> {
    let mut rowids = Vec::new();
    let encoding = pager.header().text_encoding;
    {
        let mut cursor =
            IndexCursor::seek_with_key_info(pager, index.root, prefix, &index.key_info)?;
        while let Some(entry) = cursor.next_row_ref() {
            let values = record::parse_with(&entry?, encoding)?;
            if index.key_info.compare_prefix(prefix, &values) != Ordering::Equal {
                break;
            }
            match values.last() {
                Some(Value::Integer(rowid)) => rowids.push(*rowid),
                _ => return Err(Error::InvalidDatabase("index entry without a rowid")),
            }
        }
    }

    let mut rows = Vec::with_capacity(rowids.len());
    for rowid in rowids {
        if let Some(values) = table::lookup(pager, table_root, rowid)? {
            rows.push((rowid, values));
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        exec::vector::{ColumnLayout, filter::Filter},
        sql::{ast::Statement, parser},
    };

    fn table_info_fixture(pager: &mut Pager, table: &str) -> TableInfo {
        let statement = parser::parse_statement(&format!("SELECT * FROM {table}")).unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected select");
        };
        table_info(pager, &select.from[0]).unwrap()
    }

    fn layout_for(info: &TableInfo) -> ColumnLayout {
        ColumnLayout {
            table: info.name.clone(),
            columns: info.columns.clone(),
            collations: info.collations.clone(),
            affinities: info.affinities.clone(),
            has_rowid: !info.without_rowid,
        }
    }

    fn parse_filter(sql: &str) -> Expr {
        let statement = parser::parse_statement(&format!("SELECT * FROM t WHERE {sql}")).unwrap();
        let Statement::Select(select) = statement else {
            panic!("expected select for `{sql}`");
        };
        select
            .filter
            .unwrap_or_else(|| panic!("expected WHERE for `{sql}`"))
    }

    fn scalar_prefilter(
        filter: &Expr,
        info: &TableInfo,
        mask: Option<&[bool]>,
    ) -> Option<RecordPrefilter> {
        compile_scan_prefilter(Some(filter), info, mask).map(|scan| scan.prefilter)
    }

    fn vector_prefilter(filter: &Expr, layout: &ColumnLayout) -> Option<RecordPrefilter> {
        Filter::compile(filter, layout)
            .prefilter(layout)
            .filter(|prefilter| !prefilter.is_empty())
    }

    #[test]
    fn scalar_and_vector_prefilter_compilers_agree_on_safe_and_unsafe_terms() {
        let mut pager = Pager::open_memory().unwrap();
        crate::exec::executor::execute_all(
            &mut pager,
            "CREATE TABLE t(v INTEGER, s TEXT, r REAL, b BLOB, n NUMERIC);",
        )
        .unwrap();
        let info = table_info_fixture(&mut pager, "t");
        let layout = layout_for(&info);
        let queries = [
            "v BETWEEN 10 AND 20",
            "v NOT BETWEEN 10 AND 20",
            "v > 5 AND v < 15",
            "v >= 5 AND v <= 15",
            "1 < v",
            "10 > v",
            "v = 7",
            "v != 7",
            "v = -1",
            "v = 9223372036854775807",
            "v = -9223372036854775807",
            "s LIKE 'row 1%'",
            "s LIKE 'row 1%%'",
            "s LIKE 'Alpha%'",
            "s LIKE 'abc'",
            "s LIKE 'ABC'",
            "s LIKE ''",
            "s LIKE '%'",
            "s LIKE '%%'",
            "v = 7 AND s LIKE 'Alpha%'",
            "v BETWEEN 10 AND 20 AND s LIKE 'row 1%'",
            "v = 7 AND s LIKE 'alpha' AND v >= 0",
            "n = 7",
            "n BETWEEN 10 AND 20",
            "n LIKE 'row 1%'",
            "b = 7",
            "b BETWEEN 0 AND 100",
            "b LIKE 'abc'",
            "t.v = 7 AND t.s LIKE 'Alpha%'",
            "T.v = 7",
            "v = 7 AND TRUE",
            "TRUE",
            "(v = 7)",
            // Unsafe terms must disable both compilers.
            "v = 1 OR s LIKE 'row 1%'",
            "NOT (v = 1)",
            "v NOT LIKE 'abc%'",
            "v IN (1, 2)",
            "v IS NULL",
            "v IS NOT NULL",
            "v = 1 AND v IS NOT NULL",
            "FALSE",
            "v = 7 AND FALSE",
            "v = 7 AND NULL",
            "v = 1.5",
            "v = 2.0",
            "v BETWEEN 1.0 AND 3.0",
            "v = '2'",
            "v = NULL",
            "v = x'02'",
            "s = 'abc'",
            "s = 7",
            "s BETWEEN 10 AND 20",
            "s LIKE 'a_c'",
            "s LIKE '%a'",
            "s LIKE 'a%c'",
            "s LIKE 'é'",
            "s LIKE 'a\0b'",
            "s LIKE 'a%' ESCAPE '!'",
            "s LIKE 'a%' ESCAPE NULL",
            "s LIKE NULL",
            "v + 1 > 2",
            "abs(v) > 1",
            "coalesce(v, 0) = 0",
            "u.v = 1",
            "other.v = 1 AND s LIKE 'a%'",
            "t.missing = 1",
            "rowid = 1",
            "_rowid_ = 1",
            "oid = 1",
            "v = 1 AND rowid = 2",
            "v COLLATE NOCASE = 7",
            "v = 7 COLLATE NOCASE",
            "s COLLATE NOCASE LIKE 'abc'",
            "r = 7",
            "r > 5",
            "r BETWEEN 10 AND 20",
            "r LIKE 'row 1%'",
            "v = 7 AND r = 7",
            "v = 7 AND r LIKE 'a%'",
        ];
        for sql in queries {
            let filter = parse_filter(sql);
            let scalar = scalar_prefilter(&filter, &info, None);
            let vector = vector_prefilter(&filter, &layout);
            assert_eq!(
                scalar, vector,
                "scalar and vector prefilter compilers disagree for `{sql}`"
            );
        }
    }

    #[test]
    fn scalar_prefilter_requires_direct_stored_columns_and_decode_mask() {
        let mut pager = Pager::open_memory().unwrap();
        crate::exec::executor::execute_all(
            &mut pager,
            "CREATE TABLE managed(id INTEGER PRIMARY KEY, i INTEGER, d INTEGER DEFAULT 7, \
             g INTEGER GENERATED ALWAYS AS (i + 1));",
        )
        .unwrap();
        let info = table_info_fixture(&mut pager, "managed");
        for sql in [
            "id = 1",
            "d = 7",
            "g = 8",
            "i = 7 AND d = 7",
            "i = 7 AND g = 8",
        ] {
            let filter = parse_filter(sql);
            assert!(
                scalar_prefilter(&filter, &info, None).is_none(),
                "expected no scalar prefilter for `{sql}`"
            );
        }

        let filter = parse_filter("i = 7");
        assert!(scalar_prefilter(&filter, &info, None).is_some());
        // Column `i` is declared column 1; with a mask excluding it the scalar
        // compiler must disable the prefilter.
        assert!(scalar_prefilter(&filter, &info, Some(&[true, false, true, true])).is_none());
        assert!(scalar_prefilter(&filter, &info, Some(&[false, true, true, true])).is_some());
    }
}
