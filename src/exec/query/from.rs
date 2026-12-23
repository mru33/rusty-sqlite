#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::IndexChoice;

use crate::storage::pager::TextEncoding;

/// Combined column count across all source tables.
pub(in crate::exec) fn column_count(tables: &[SourceTable]) -> usize {
    tables.iter().map(|table| table.columns.len()).sum()
}

pub(in crate::exec) fn table_info(pager: &mut Pager, table_ref: &TableRef) -> Result<TableInfo> {
    let Some(table_name) = table_ref.table_name() else {
        return Err(Error::Unsupported("table metadata for a derived table"));
    };
    if table_name.eq_ignore_ascii_case("sqlite_schema")
        || table_name.eq_ignore_ascii_case("sqlite_master")
    {
        return Ok(TableInfo {
            name: table_ref
                .alias
                .clone()
                .unwrap_or_else(|| "sqlite_schema".to_owned()),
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
            alias_indices: Vec::new(),
            indexes: Vec::new(),
            without_rowid: false,
            defaults: Vec::new(),
            def: None,
        });
    }

    let entries = schema::load(pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(table_name))
        .ok_or_else(|| Error::TableNotFound(table_name.to_owned()))?;

    let def = pager
        .table_def(&entry.name)?
        .ok_or(Error::Unsupported("virtual tables"))?;

    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations(&def)?;
    let affinities = column_affinities(&def);
    let alias_indices: Vec<usize> = def
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.rowid_alias)
        .map(|(index, _)| index)
        .collect();
    let indexes = if def.without_rowid {
        // Secondary indexes on WITHOUT ROWID tables end with primary key
        // columns instead of a rowid, which the read path does not model yet.
        Vec::new()
    } else {
        readable_indexes(&entries, table_name, &def, pager.header().text_encoding)
    };

    Ok(TableInfo {
        name: table_ref
            .alias
            .clone()
            .unwrap_or_else(|| table_name.to_owned()),
        root: entry.root_page,
        columns,
        collations,
        affinities,
        alias_indices,
        indexes,
        without_rowid: def.without_rowid,
        defaults: def.defaults.clone(),
        def: Some(def),
    })
}

pub(in crate::exec) fn scan_table(
    pager: &mut Pager,
    info: &TableInfo,
    filter: Option<&Expr>,
) -> Result<Source> {
    let mut rows = Vec::new();
    let encoding = pager.header().text_encoding;

    if info.without_rowid {
        // A WITHOUT ROWID table is an index b-tree whose records hold the
        // primary key columns first, then the remaining columns.
        let mut cursor = IndexCursor::seek(pager, info.root, &[])?;
        while let Some(entry) = cursor.next_row() {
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
        return Ok(Source {
            tables: vec![SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            )],
            rows,
        });
    }

    let scanned = if let Some((start, end)) = filter.and_then(|filter| rowid_bounds(filter, info)) {
        table::scan_range(pager, info.root, start, end)?
    } else if let Some((index, probe)) = filter
        .and_then(|filter| equality_probe(filter, &info.columns, &info.collations, &info.indexes))
    {
        // The index stores values after column affinity, so the probe needs
        // the same conversion.
        let affinity = index
            .column_indices
            .first()
            .and_then(|&index| info.affinities.get(index))
            .copied()
            .unwrap_or_default();
        index_lookup(pager, index, &probe.apply_affinity(affinity), info.root)?
    } else {
        table::scan(pager, info.root)?
    };

    for (rowid, fields) in scanned {
        let values = match info.def.as_ref() {
            Some(def) => decode_row(def, &fields, Some(rowid))?,
            None => fields,
        };
        rows.push(SourceRow {
            values,
            rowids: vec![Some(rowid)],
        });
    }

    Ok(Source {
        tables: vec![
            SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            )
            .with_rowid(true),
        ],
        rows,
    })
}

pub(in crate::exec) fn load_table(
    pager: &mut Pager,
    table_ref: &TableRef,
    filter: Option<&Expr>,
) -> Result<Source> {
    let info = table_info(pager, table_ref)?;
    scan_table(pager, &info, filter)
}

/// Expands CTEs and views in a query before it runs.
pub(in crate::exec) fn normalize_select(pager: &mut Pager, select: &mut Select) -> Result<()> {
    let mut resolver = CteResolver::default();
    resolver.resolve_select(select)?;
    resolve_views(pager, select)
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

pub(in crate::exec) fn resolve_views_query(pager: &mut Pager, query: &mut Query) -> Result<()> {
    match query {
        Query::Select(select) => resolve_views(pager, select),
        Query::Compound(compound) => {
            for part in &mut compound.parts {
                resolve_views(pager, part)?;
            }
            Ok(())
        }
    }
}

/// Replaces views in the FROM clause with their definitions.
pub(in crate::exec) fn resolve_views(pager: &mut Pager, select: &mut Select) -> Result<()> {
    // One schema read per invocation, shared by every FROM item.
    let entries = schema::load(pager)?;
    for table_ref in &mut select.from {
        match &mut table_ref.source {
            TableSource::Subquery(inner) => {
                // Resolve views inside a derived table while the enclosing
                // view is still on the stack, so cycles through subqueries are
                // caught instead of recursing forever at execution time.
                resolve_views_query(pager, inner)?;
                continue;
            }
            TableSource::RecursiveCte(cte) => {
                resolve_views_query(pager, &mut cte.initial)?;
                resolve_views_query(pager, &mut cte.term)?;
                continue;
            }
            TableSource::Function { .. } => continue,
            TableSource::Join(tables) => {
                for table in tables {
                    if let TableSource::Subquery(inner) = &mut table.source {
                        resolve_views_query(pager, inner)?;
                    }
                }
                continue;
            }
            TableSource::Table(_) | TableSource::CteRef(_) => {}
        }
        if table_ref.schema.is_some() {
            // A qualified name is resolved against that database directly;
            // view expansion is only wired for main in this phase.
            continue;
        }
        let TableSource::Table(name) = &table_ref.source else {
            continue;
        };
        let name = name.clone();
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.kind == "view" && entry.name.eq_ignore_ascii_case(&name))
        else {
            continue;
        };
        if pager.view_active(&entry.name) {
            return Err(Error::Message(format!(
                "view {} is circularly defined",
                entry.name
            )));
        }
        let Some(sql) = entry.sql.as_deref() else {
            continue;
        };
        let view = parser::parse_view_def(sql)?;

        let mut body = *view.select;
        pager.push_view(entry.name.clone());
        let result = normalize_query(pager, &mut body);
        pager.pop_view();
        result?;

        if table_ref.alias.is_none() {
            table_ref.alias = Some(view.name.clone());
        }
        table_ref.column_aliases = view.columns;
        table_ref.source = TableSource::Subquery(Box::new(body));
    }
    Ok(())
}

/// Loads one FROM item, named table or derived subquery.
pub(in crate::exec) fn load_source(
    pager: &mut Pager,
    table_ref: &TableRef,
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
) -> Result<Source> {
    match &table_ref.source {
        TableSource::Table(_) => {
            let name = table_ref.table_name().unwrap_or_default();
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
            with_database(pager, target, |sub| load_table(sub, table_ref, filter))
        }
        // The outer query applies WHERE after the FROM clause; pushing it
        // into the subquery could change LIMIT semantics.
        TableSource::Subquery(query) => load_derived(
            pager,
            query,
            table_ref.alias.as_deref(),
            &table_ref.column_aliases,
            outer,
        ),
        TableSource::RecursiveCte(cte) => {
            materialize_recursive(pager, cte, table_ref.alias.as_deref(), outer, row_cap)
        }
        TableSource::CteRef(name) => load_cte_ref(name, table_ref.alias.as_deref()),
        TableSource::Function { name, args, .. } => {
            load_table_function(pager, name, args, table_ref.alias.as_deref())
        }
        TableSource::Join(tables) => {
            let mut source = Source {
                tables: Vec::new(),
                rows: vec![SourceRow {
                    values: Vec::new(),
                    rowids: Vec::new(),
                }],
            };
            for table in tables {
                let right = load_source(pager, table, None, outer, None)?;
                source = join(source, right, table, outer, pager)?;
            }
            Ok(source)
        }
    }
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
    let result = match query {
        Query::Select(select) => execute_select_with_outer(pager, select, outer)?,
        Query::Compound(compound) => execute_compound_with_outer(pager, compound, outer)?,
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
    let rows = result
        .rows
        .into_iter()
        .map(|values| SourceRow {
            values,
            rowids: vec![None],
        })
        .collect();
    Ok(Source {
        tables: vec![SourceTable::new(
            // An unaliased derived table cannot be qualified.
            alias.unwrap_or("").to_owned(),
            columns,
            vec![Collation::Binary; width],
            vec![Affinity::Blob; width],
        )],
        rows,
    })
}

/// Loads a table-valued function. `generate_series` is built in; other
/// modules are not available in this engine yet.
fn load_table_function(
    pager: &mut Pager,
    name: &str,
    args: &[Expr],
    alias: Option<&str>,
) -> Result<Source> {
    if !name.eq_ignore_ascii_case("generate_series") {
        return Err(Error::Message(format!("no such table function: {name}")));
    }
    if args.len() < 2 || args.len() > 3 {
        return Err(Error::Message(
            "wrong number of arguments to function generate_series()".to_owned(),
        ));
    }
    let mut numbers = Vec::with_capacity(args.len());
    for arg in args {
        let value = eval_constant_query(pager, arg)?;
        numbers.push(eval::numeric(&value).map_or(0, |n| n.to_i64()));
    }
    let start = numbers[0];
    let end = numbers[1];
    let step = numbers.get(2).copied().unwrap_or(1);
    if step == 0 {
        return Err(Error::Message(
            "step argument to generate_series() cannot be zero".to_owned(),
        ));
    }
    let mut rows = Vec::new();
    let mut value = start;
    while (step > 0 && value <= end) || (step < 0 && value >= end) {
        rows.push(SourceRow {
            values: vec![Value::Integer(value)],
            rowids: vec![None],
        });
        match value.checked_add(step) {
            Some(next) => value = next,
            None => break,
        }
    }
    Ok(Source {
        tables: vec![SourceTable::new(
            alias.unwrap_or(name).to_owned(),
            vec!["value".to_owned()],
            vec![Collation::Binary],
            vec![Affinity::Integer],
        )],
        rows,
    })
}

/// Loads the FROM clause, joining tables left to right.
pub(in crate::exec) fn load_from(
    pager: &mut Pager,
    from: &[TableRef],
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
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
        return load_source(pager, &from[0], filter, outer, row_cap);
    }

    // Push WHERE conjuncts that only touch the first table into its scan.
    // RIGHT and FULL joins can keep first-table rows that the WHERE clause
    // later rejects, so the pushdown would change which rows are NULL-extended.
    let has_right_or_full = from
        .iter()
        .skip(1)
        .any(|table| matches!(table.join, JoinKind::Right | JoinKind::Full));
    let first_filter = if !has_right_or_full && from[0].table_name().is_some() {
        let first_name = from[0].display_name();
        let pushed: Vec<&Expr> = filter
            .map(split_conjuncts)
            .unwrap_or_default()
            .into_iter()
            .filter(|conjunct| only_references(conjunct, first_name))
            .collect();
        combine_conjuncts(&pushed)
    } else {
        None
    };

    let mut source = Source {
        tables: Vec::new(),
        rows: vec![SourceRow {
            values: Vec::new(),
            rowids: Vec::new(),
        }],
    };
    for table_ref in from {
        if source.tables.is_empty() {
            source = load_source(pager, table_ref, first_filter.as_ref(), outer, None)?;
            continue;
        }
        if table_ref.table_name().is_some() {
            let name = table_ref.table_name().unwrap_or_default();
            let target = resolve_table_database(pager, table_ref.schema.as_deref(), name)?;
            let info = with_database(pager, target, |sub| table_info(sub, table_ref))?;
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
            );
            let pairs = using_pairs(table_ref, &source.tables, &right_meta, left_width)?;
            let probe = if probe_safe {
                probe_for_join(table_ref, &info, &source.tables, &pairs, left_width)
            } else {
                None
            };
            if let Some((left_expr, column_index)) = probe
                && let Some(lookup) = lookup_kind(&info, column_index)
                && match &lookup {
                    Lookup::Rowid => true,
                    Lookup::Index(index) => {
                        index.key_info.field(0).collation
                            == join_probe_collation(&left_expr, column_index, &info, &source.tables)
                    }
                }
            {
                source = join_with_lookup(
                    pager,
                    source,
                    &info,
                    &lookup,
                    &left_expr,
                    table_ref.join == JoinKind::Left,
                    outer,
                )?;
                apply_merges(&mut source.tables, &pairs, table_ref.join);
                continue;
            }
            let right = with_database(pager, target, |sub| scan_table(sub, &info, None))?;
            source = join(source, right, table_ref, outer, pager)?;
        } else {
            let right = load_source(pager, table_ref, None, outer, None)?;
            source = join(source, right, table_ref, outer, pager)?;
        }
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
    Ok(KeyField::new(resolve_collation(name)?, descending))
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
        let field = KeyField::new(resolve_collation(collation.as_deref())?, pk.descending);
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
        if create.unique || create.filter.is_some() {
            continue;
        }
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
                unique: false,
                pk_suffix,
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

/// Matches `column = constant` against the first column of an index whose
/// first field uses the predicate's collation.
pub(in crate::exec) fn equality_probe<'a>(
    filter: &Expr,
    columns: &[String],
    collations: &[Collation],
    indexes: &'a [IndexInfo],
) -> Option<(&'a IndexInfo, Value)> {
    let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = filter
    else {
        return None;
    };
    let (column, value_expr) = if let Expr::Column { name, .. } = &**left {
        (name, &**right)
    } else if let Expr::Column { name, .. } = &**right {
        (name, &**left)
    } else {
        return None;
    };
    let value = eval_constant(value_expr).ok()?;
    let column_index = columns
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(column))?;
    let predicate_collation = comparison_collation(left, right, columns, collations);
    let index = indexes.iter().find(|index| {
        index.column_indices.first() == Some(&column_index)
            && index.key_info.field(0).collation == predicate_collation
    })?;
    Some((index, value))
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

/// Fetches table rows through an index equality probe.
pub(in crate::exec) fn index_lookup(
    pager: &mut Pager,
    index: &IndexInfo,
    probe: &Value,
    table_root: u32,
) -> Result<Vec<(i64, Vec<Value>)>> {
    let mut rowids = Vec::new();
    let encoding = pager.header().text_encoding;
    {
        let prefix = std::slice::from_ref(probe);
        let mut cursor =
            IndexCursor::seek_with_key_info(pager, index.root, prefix, &index.key_info)?;
        while let Some(entry) = cursor.next_row() {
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
