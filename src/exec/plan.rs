//! `EXPLAIN QUERY PLAN`: a textual description of the chosen plan.
//!
//! The rows have SQLite's four columns (`id`, `parent`, `notused`, `detail`).
//! The plan mirrors what the executor in this crate actually does for the
//! common single-table and join shapes.

use crate::{
    error::Result,
    sql::ast::{
        BinaryOp, Compound, CompoundOp, Expr, JoinConstraint, JoinKind, Query, Select, Statement,
        TableRef, TableSource,
    },
    storage::pager::Pager,
};

use super::{
    OrProbe, TableInfo, best_index_range, column_count, only_references, or_probes, order_index,
    order_prefix_len, probe_for_join, resolve_order_expr, rowid_bounds, split_conjuncts,
    table_info, using_pairs,
};

/// One `EXPLAIN QUERY PLAN` output row.
#[derive(Clone)]
struct PlanRow {
    id: i64,
    parent: i64,
    detail: String,
}

fn result_of(rows: Vec<PlanRow>) -> super::QueryResult {
    super::QueryResult {
        columns: ["id", "parent", "notused", "detail"]
            .map(str::to_owned)
            .to_vec(),
        rows: rows
            .into_iter()
            .map(|row| {
                vec![
                    crate::storage::record::Value::Integer(row.id),
                    crate::storage::record::Value::Integer(row.parent),
                    crate::storage::record::Value::Integer(0),
                    crate::storage::record::Value::Text(row.detail),
                ]
            })
            .collect(),
    }
}

/// Describes the plan of a parsed statement.
pub fn explain_query_plan(pager: &mut Pager, statement: &Statement) -> Result<super::QueryResult> {
    let mut rows = Vec::new();
    let mut next_id = 0i64;
    let mut subqueries = 1usize;
    match statement {
        Statement::Select(select) => {
            describe_select(pager, select, 0, &mut next_id, &mut rows, &mut subqueries)?;
        }
        Statement::Compound(compound) => {
            describe_compound(pager, compound, 0, &mut next_id, &mut rows, &mut subqueries)?;
        }
        _ => {}
    }
    Ok(result_of(rows))
}

fn push(rows: &mut Vec<PlanRow>, next_id: &mut i64, parent: i64, detail: String) -> i64 {
    let id = *next_id;
    *next_id += 1;
    rows.push(PlanRow { id, parent, detail });
    id
}

fn compound_op_name(op: CompoundOp) -> &'static str {
    match op {
        CompoundOp::Union => "UNION",
        CompoundOp::UnionAll => "UNION ALL",
        CompoundOp::Intersect => "INTERSECT",
        CompoundOp::Except => "EXCEPT",
    }
}

fn plain_union_all(compound: &Compound) -> bool {
    compound.order_by.is_empty()
        && compound.limit.is_none()
        && compound.offset.is_none()
        && compound.ops.iter().all(|op| *op == CompoundOp::UnionAll)
}

#[allow(clippy::too_many_arguments)]
fn describe_merge_tree(
    pager: &mut Pager,
    compound: &Compound,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<PlanRow>,
    subqueries: &mut usize,
) -> Result<()> {
    let parts = &compound.parts;
    if parts.is_empty() {
        return Ok(());
    }
    if parts.len() == 1 {
        return describe_select(pager, &parts[0], parent, next_id, rows, subqueries);
    }
    let op = compound
        .ops
        .get(parts.len() - 2)
        .copied()
        .unwrap_or(CompoundOp::Union);
    let id = push(
        rows,
        next_id,
        parent,
        format!("MERGE ({})", compound_op_name(op)),
    );
    if parts.len() == 2 {
        let left = push(rows, next_id, id, "LEFT".to_owned());
        describe_select(pager, &parts[0], left, next_id, rows, subqueries)?;
    } else {
        let left = push(rows, next_id, id, "LEFT".to_owned());
        let prefix = Compound {
            with: None,
            parts: parts[..parts.len() - 1].to_vec(),
            ops: compound.ops[..parts.len() - 2].to_vec(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
        };
        describe_merge_tree(pager, &prefix, left, next_id, rows, subqueries)?;
    }
    let right = push(rows, next_id, id, "RIGHT".to_owned());
    describe_select(
        pager,
        &parts[parts.len() - 1],
        right,
        next_id,
        rows,
        subqueries,
    )?;
    Ok(())
}

fn describe_compound(
    pager: &mut Pager,
    compound: &Compound,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<PlanRow>,
    subqueries: &mut usize,
) -> Result<()> {
    let mut owned = compound.clone();
    super::normalize_compound(pager, &mut owned)?;
    let compound = &owned;
    if plain_union_all(compound) {
        let id = push(rows, next_id, parent, "COMPOUND QUERY".to_owned());
        for (position, part) in compound.parts.iter().enumerate() {
            let label = if position == 0 {
                "LEFT-MOST SUBQUERY"
            } else {
                "UNION ALL"
            };
            let part_id = push(rows, next_id, id, label.to_owned());
            describe_select(pager, part, part_id, next_id, rows, subqueries)?;
        }
        return Ok(());
    }
    describe_merge_tree(pager, compound, parent, next_id, rows, subqueries)
}

#[allow(clippy::too_many_lines)]
fn describe_select(
    pager: &mut Pager,
    select: &Select,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<PlanRow>,
    subqueries: &mut usize,
) -> Result<()> {
    let mut select = select.clone();
    super::normalize_select(pager, &mut select)?;

    let order_hint: Vec<(Expr, bool)> = select
        .order_by
        .iter()
        .filter_map(|term| {
            resolve_order_expr(&term.expr, &select)
                .ok()
                .map(|expr| (expr, term.descending))
        })
        .collect();
    let mut order_satisfied = false;
    let mut satisfied_terms = 0;
    let mut group_ordered = false;
    let mut distinct_ordered = false;
    if select.from.len() == 1
        && let TableSource::Subquery(query) = &select.from[0].source
    {
        match query.as_ref() {
            Query::Select(inner) => {
                let name = if let Some(alias) = &select.from[0].alias {
                    alias.clone()
                } else {
                    let number = *subqueries;
                    *subqueries += 1;
                    format!("(subquery-{number})")
                };
                let id = push(rows, next_id, parent, format!("CO-ROUTINE {name}"));
                describe_select(pager, inner, id, next_id, rows, subqueries)?;
                push(rows, next_id, parent, format!("SCAN {name}"));
            }
            Query::Compound(compound) => {
                if plain_union_all(compound) {
                    describe_compound(pager, compound, parent, next_id, rows, subqueries)?;
                } else {
                    // A compound with UNION/INTERSECT/EXCEPT is materialized;
                    // SQLite numbers its wrapper after the implicit compound
                    // subquery.
                    let name = if let Some(alias) = &select.from[0].alias {
                        alias.clone()
                    } else {
                        let number = *subqueries + 1;
                        *subqueries = number + 1;
                        format!("(subquery-{number})")
                    };
                    let id = push(rows, next_id, parent, format!("CO-ROUTINE {name}"));
                    describe_compound(pager, compound, id, next_id, rows, subqueries)?;
                    push(rows, next_id, parent, format!("SCAN {name}"));
                }
            }
        }
    } else if select.from.len() == 1
        && let TableSource::Table(_) = &select.from[0].source
    {
        let info = table_info(pager, &select.from[0])?;
        let name = info.name.clone();
        let filter = select.filter.as_ref();
        let needed = super::NeededColumns::collect(&select);
        let range = filter
            .and_then(|filter| best_index_range(filter, &info, Some(&needed), Some(&order_hint)));
        let range_ref = range.as_ref().map(|(index, plan)| (*index, plan));
        let ordered = order_index(&order_hint, &info, range_ref, filter, Some(&needed));
        satisfied_terms = order_prefix_len(&order_hint, &info, range_ref);
        let or = filter.and_then(|filter| or_probes(filter, &info, Some(&needed)));
        let mut scan_root: Option<u32> = None;
        let mut scan_plan: Option<super::RangePlan> = None;
        if let Some(probes) = &or {
            if probes.len() == 1 {
                match probes.first() {
                    Some(OrProbe::Index(index, plan)) => {
                        push(
                            rows,
                            next_id,
                            parent,
                            index_search_detail(&info, index, plan, &needed),
                        );
                        let range = Some((*index, plan));
                        order_satisfied =
                            super::index_orders_terms(index, Some(plan), &order_hint, &info);
                        let _ = range;
                        scan_root = Some(index.root);
                        scan_plan = Some(plan.clone());
                    }
                    Some(OrProbe::Rowid { start, end }) => {
                        push(
                            rows,
                            next_id,
                            parent,
                            rowid_search_detail(&name, *start, *end),
                        );
                        // A rowid search returns rows in rowid order, which
                        // satisfies ORDER BY rowid (and any suffix, since rowid
                        // is unique).
                        order_satisfied = order_hint
                            .first()
                            .is_some_and(|(expr, _)| super::is_rowid_column(expr, &info));
                    }
                    None => {}
                }
            } else {
                // A union of several indexes cannot supply ORDER BY.
                satisfied_terms = 0;
                let id = push(rows, next_id, parent, "MULTI-INDEX OR".to_owned());
                for (number, probe) in probes.iter().enumerate() {
                    let branch = push(rows, next_id, id, format!("INDEX {}", number + 1));
                    match probe {
                        OrProbe::Index(index, plan) => push(
                            rows,
                            next_id,
                            branch,
                            index_search_detail(&info, index, plan, &needed),
                        ),
                        OrProbe::Rowid { start, end } => push(
                            rows,
                            next_id,
                            branch,
                            rowid_search_detail(&name, *start, *end),
                        ),
                    };
                }
            }
        } else if let Some((start, end)) = filter.and_then(|filter| rowid_bounds(filter, &info)) {
            push(
                rows,
                next_id,
                parent,
                rowid_search_detail(&name, start, end),
            );
            // A rowid range scan returns rows in rowid order, which satisfies
            // ORDER BY rowid (and any suffix, since rowid is unique).
            order_satisfied = order_hint
                .first()
                .is_some_and(|(expr, _)| super::is_rowid_column(expr, &info));
        } else if let Some((index, plan)) = &range {
            push(
                rows,
                next_id,
                parent,
                index_search_detail(&info, index, plan, &needed),
            );
            order_satisfied = super::index_orders_terms(index, Some(plan), &order_hint, &info);
            scan_root = Some(index.root);
            scan_plan = Some(plan.clone());
        } else if let Some((index, _)) = &ordered {
            let index_name = super::index_name(&info, index).unwrap_or("?").to_owned();
            let using = if needed.covered_by(&info, index) {
                "COVERING INDEX"
            } else {
                "INDEX"
            };
            push(
                rows,
                next_id,
                parent,
                format!("SCAN {name} USING {using} {index_name}"),
            );
            order_satisfied = super::index_orders_terms(index, None, &order_hint, &info);
            scan_root = Some(index.root);
        } else if let Some(index) = super::preferred_covering_index(&info, &needed, filter) {
            let index_name = super::index_name(&info, index).unwrap_or("?").to_owned();
            let min_max = min_max_column(&select, &info)
                .is_some_and(|column| index.column_indices.first() == Some(&column));
            let verb = if min_max { "SEARCH" } else { "SCAN" };
            push(
                rows,
                next_id,
                parent,
                format!("{verb} {name} USING COVERING INDEX {index_name}"),
            );
            scan_root = Some(index.root);
        } else if let Some(index) = info.indexes.first()
            && matches!(
                info.index_choice,
                Some(crate::sql::ast::IndexChoice::Index(_))
            )
        {
            let index_name = super::index_name(&info, index).unwrap_or("?").to_owned();
            push(
                rows,
                next_id,
                parent,
                format!("SCAN {name} USING INDEX {index_name}"),
            );
            scan_root = Some(index.root);
        } else {
            push(rows, next_id, parent, format!("SCAN {name}"));
            // A rowid scan is already ordered by the INTEGER PRIMARY KEY.
            if order_hint
                .first()
                .is_some_and(|(expr, _)| super::is_rowid_column(expr, &info))
            {
                order_satisfied = true;
            }
        }
        if let Some(index) =
            scan_root.and_then(|root| info.indexes.iter().find(|index| index.root == root))
        {
            let plan = scan_plan.as_ref();
            let group_terms: Vec<(Expr, bool)> = select
                .group_by
                .iter()
                .filter_map(|expr| {
                    resolve_order_expr(expr, &select)
                        .ok()
                        .map(|expr| (expr, false))
                })
                .collect();
            group_ordered = !group_terms.is_empty()
                && super::index_orders_terms(index, plan, &group_terms, &info);
            if select.distinct
                && let Some(terms) = result_expressions(&select, &info)
            {
                let terms: Vec<(Expr, bool)> =
                    terms.into_iter().map(|expr| (expr, false)).collect();
                distinct_ordered = super::index_orders_terms(index, plan, &terms, &info);
            }
        }
    } else if !select.from.is_empty() {
        describe_join(pager, &select, parent, next_id, rows, subqueries)?;
    }

    if !select.group_by.is_empty() {
        // GROUP BY output is already ordered by its keys, so an ORDER BY
        // naming the same expressions needs no second sort.
        let groups: Vec<Expr> = select
            .group_by
            .iter()
            .filter_map(|expr| resolve_order_expr(expr, &select).ok())
            .collect();
        if groups.len() == order_hint.len()
            && groups
                .iter()
                .zip(&order_hint)
                .all(|(group, (order, _))| group == order)
        {
            order_satisfied = true;
        }
    }
    if !select.order_by.is_empty() && !order_satisfied {
        let detail = if order_hint.len() > 1 && satisfied_terms + 1 == order_hint.len() {
            "USE TEMP B-TREE FOR LAST TERM OF ORDER BY"
        } else {
            "USE TEMP B-TREE FOR ORDER BY"
        };
        push(rows, next_id, parent, detail.to_owned());
    }
    if !select.group_by.is_empty() && !group_ordered {
        push(
            rows,
            next_id,
            parent,
            "USE TEMP B-TREE FOR GROUP BY".to_owned(),
        );
    }
    if select.distinct && !distinct_ordered {
        push(
            rows,
            next_id,
            parent,
            "USE TEMP B-TREE FOR DISTINCT".to_owned(),
        );
    }

    let mut pending: Vec<(SubqueryKind, Query)> = Vec::new();
    if let Some(filter) = &select.filter {
        collect_subqueries(filter, &mut pending, true);
    }
    for item in &select.items {
        if let crate::sql::ast::SelectItem::Expr { expr, .. } = item {
            collect_subqueries(expr, &mut pending, false);
        }
    }
    let scope = select_scope_tables(pager, &select);
    for (position, (kind, query)) in pending.into_iter().enumerate() {
        let correlated = query_references_scopes(pager, &query, &scope);
        let base = match kind {
            SubqueryKind::Scalar => "SCALAR SUBQUERY",
            SubqueryKind::Exists => "EXISTS SUBQUERY",
            SubqueryKind::List => "LIST SUBQUERY",
        };
        let label = if correlated {
            format!("CORRELATED {base} {}", position + 1)
        } else {
            format!("{base} {}", position + 1)
        };
        if kind == SubqueryKind::Exists {
            // SQLite folds an EXISTS subquery into the inner table's
            // scan/search line, suffixed with "EXISTS", instead of emitting
            // a separate subquery wrapper.
            let rowid_equality = match &query {
                Query::Select(inner) => inner.filter.as_ref().map(|f| {
                    match f {
                        Expr::Binary { left, op: BinaryOp::Eq, right } => {
                            // check rowid column by name heuristic: column named rowid/id? rely on is_rowid via info not available; assume if left/right is Column and other side not constant
                            true
                        }
                        _ => false,
                    }
                }).unwrap_or(false),
                _ => false,
            };
            // Only treat as rowid search if filter compares a rowid/primary-key column.
            let rowid_equality = rowid_equality && match &query {
                Query::Select(inner) => inner.filter.as_ref().map(|f| {
                    match f {
                        Expr::Binary { left, op: BinaryOp::Eq, right } => {
                            let l = matches!(left.as_ref(), Expr::Column { name, .. } if name == "id" || name == "rowid");
                            let r = matches!(right.as_ref(), Expr::Column { name, .. } if name == "id" || name == "rowid");
                            l || r
                        }
                        _ => false,
                    }
                }).unwrap_or(false),
                _ => false,
            };

            let before = rows.len();
            match &query {
                Query::Select(inner) => {
                    describe_select(pager, inner, parent, next_id, rows, subqueries)?;
                }
                Query::Compound(inner) => {
                    describe_compound(pager, inner, parent, next_id, rows, subqueries)?;
                }
            }
            for row in &mut rows[before..] {
                if row.detail.starts_with("SCAN ") || row.detail.starts_with("SEARCH ") {
                    if rowid_equality && row.detail.starts_with("SCAN ") {
                        let name = row.detail.trim_start_matches("SCAN ").split_whitespace().next().unwrap_or("").to_owned();
                        // preserve any extra? just replace
                        row.detail = format!("SEARCH {} EXISTS USING INTEGER PRIMARY KEY (rowid=?)", name);
                    } else if !row.detail.ends_with("EXISTS") {
                        row.detail.push_str(" EXISTS");
                    }
                }
            }
        } else {
            let id = push(rows, next_id, parent, label);
            match &query {
                Query::Select(inner) => {
                    describe_select(pager, inner, id, next_id, rows, subqueries)?;
                }
                Query::Compound(inner) => {
                    describe_compound(pager, inner, id, next_id, rows, subqueries)?;
                }
            }
        }
    }
    Ok(())
}

/// Kinds of subqueries in expressions, used for plan labels.
#[derive(PartialEq)]
enum SubqueryKind {
    Scalar,
    Exists,
    List,
}

/// Column of a bare `min(col)` / `max(col)` result, which an index on that
/// column can answer with a single seek.
fn min_max_column(select: &Select, info: &TableInfo) -> Option<usize> {
    let [crate::sql::ast::SelectItem::Expr { expr, .. }] = select.items.as_slice() else {
        return None;
    };
    let Expr::Function {
        name,
        args,
        distinct: false,
        order_by,
    } = expr
    else {
        return None;
    };
    if !(name.eq_ignore_ascii_case("min") || name.eq_ignore_ascii_case("max"))
        || args.len() != 1
        || !order_by.is_empty()
    {
        return None;
    }
    let Expr::Column { name, .. } = &args[0] else {
        return None;
    };
    info.columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
}

/// Expressions produced by a single-table select's result list, expanding
/// `*`; `None` when a wildcard does not belong to the table.
fn result_expressions(select: &Select, info: &TableInfo) -> Option<Vec<Expr>> {
    let mut expressions = Vec::new();
    for item in &select.items {
        match item {
            crate::sql::ast::SelectItem::Wildcard(qualifier) => {
                if let Some(qualifier) = qualifier
                    && !qualifier.eq_ignore_ascii_case(&info.name)
                {
                    return None;
                }
                for column in &info.columns {
                    expressions.push(Expr::Column {
                        table: None,
                        name: column.clone(),
                    });
                }
            }
            crate::sql::ast::SelectItem::Expr { expr, .. } => expressions.push(expr.clone()),
        }
    }
    Some(expressions)
}

/// The `SEARCH ... USING ...` detail for one index probe.
fn index_search_detail(
    info: &TableInfo,
    index: &super::IndexInfo,
    plan: &super::RangePlan,
    needed: &super::NeededColumns,
) -> String {
    let name = &info.name;
    let index_name = super::index_name(info, index).unwrap_or("?").to_owned();
    let column_at = |position: usize| {
        index
            .column_indices
            .get(position)
            .and_then(|&column| info.columns.get(column))
            .cloned()
            .unwrap_or_default()
    };
    let mut terms = Vec::new();
    // Skipped leading columns are unconstrained: SQLite labels them ANY and
    // repeats the probe for each value.
    for position in 0..plan.skip() {
        terms.push(format!("ANY({})", column_at(position)));
    }
    for position in plan.skip()..plan.skip() + plan.equality_len() {
        terms.push(format!("{}=?", column_at(position)));
    }
    let after_equality = plan.skip() + plan.equality_len();
    if let Some((_, _)) = plan.lower() {
        terms.push(format!("{}>?", column_at(after_equality)));
    }
    if let Some((_, _)) = plan.upper() {
        terms.push(format!("{}<?", column_at(after_equality)));
    }
    if plan.in_list() {
        terms.push(format!("{}=?", column_at(after_equality)));
    }
    let using = if needed.covered_by(info, index) {
        "COVERING INDEX"
    } else {
        "INDEX"
    };
    format!(
        "SEARCH {name} USING {using} {index_name} ({})",
        terms.join(" AND ")
    )
}

/// The `SEARCH ... USING INTEGER PRIMARY KEY` detail for a rowid range.
fn rowid_search_detail(name: &str, start: Option<i64>, end: Option<i64>) -> String {
    let terms = match (start, end) {
        (Some(start), Some(end)) if start == end => "rowid=?",
        (Some(_), Some(_)) => "rowid>? AND rowid<?",
        (Some(_), None) => "rowid>?",
        (None, Some(_)) => "rowid<?",
        (None, None) => "rowid=?",
    };
    format!("SEARCH {name} USING INTEGER PRIMARY KEY ({terms})")
}

fn describe_join(
    pager: &mut Pager,
    select: &Select,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<PlanRow>,
    _subqueries: &mut usize,
) -> Result<()> {
    let needed = super::NeededColumns::collect(select);
    let planned = super::join_order(pager, &select.from, select.filter.as_ref(), Some(&needed));
    let order_indices: Vec<usize> = planned.as_ref().map_or_else(
        || (0..select.from.len()).collect(),
        |planned| planned.order.clone(),
    );
    let tables_ref: Vec<TableRef> = planned
        .as_ref()
        .map_or_else(|| select.from.clone(), |planned| planned.tables.clone());
    let constants: Vec<Option<Expr>> = planned.as_ref().map_or_else(
        || vec![None; select.from.len()],
        |planned| planned.constants.clone(),
    );

    let has_right_or_full = tables_ref
        .iter()
        .skip(1)
        .any(|table| matches!(table.join, JoinKind::Right | JoinKind::Full));
    let first_index = order_indices[0];
    let first_filter = if !has_right_or_full && tables_ref[0].table_name().is_some() {
        let first_name = tables_ref[0].display_name();
        let mut pushed: Vec<Expr> = select
            .filter
            .as_ref()
            .map(split_conjuncts)
            .unwrap_or_default()
            .into_iter()
            .filter(|conjunct| only_references(conjunct, first_name))
            .cloned()
            .collect();
        if let Some(constant) = &constants[first_index] {
            pushed.push(constant.clone());
        }
        combine_exprs(pushed)
    } else {
        None
    };

    let mut source_tables: Vec<super::SourceTable> = Vec::new();
    for (position, table_ref) in tables_ref.iter().enumerate() {
        let original_index = order_indices[position];
        if let TableSource::Table(_) = &table_ref.source {
            let info = table_info(pager, table_ref)?;
            let right_meta = super::SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            )
            .with_rowid(!info.without_rowid);
            let detail = if position == 0 {
                table_access_detail(&info, first_filter.as_ref(), &[], &needed)
            } else {
                let left_width = column_count(&source_tables);
                let pairs = using_pairs(table_ref, &source_tables, &right_meta, left_width)?;
                let probe_safe = matches!(
                    table_ref.join,
                    JoinKind::Plain | JoinKind::Inner | JoinKind::Left | JoinKind::Cross
                );
                let probe = if probe_safe {
                    probe_for_join(
                        table_ref,
                        &info,
                        &source_tables,
                        &pairs,
                        left_width,
                        select.filter.as_ref(),
                    )
                } else {
                    None
                };
                if let Some((left_exprs, lookup)) = probe {
                    join_probe_detail(&info, &lookup, left_exprs.len(), &needed)
                } else {
                    let constant = constants[original_index].as_ref();
                    table_access_detail(&info, constant, &[], &needed)
                }
            };
            let suffix = if position > 0 {
                match table_ref.join {
                    JoinKind::Left => " LEFT-JOIN",
                    JoinKind::Right => " RIGHT-JOIN",
                    JoinKind::Full => " FULL-JOIN",
                    JoinKind::Plain | JoinKind::Inner | JoinKind::Cross => "",
                }
            } else {
                ""
            };
            push(rows, next_id, parent, format!("{detail}{suffix}"));
            source_tables.push(right_meta);
        } else {
            let id = push(rows, next_id, parent, "MATERIALIZE".to_owned());
            let _ = id;
        }
    }
    Ok(())
}

fn combine_exprs(exprs: Vec<Expr>) -> Option<Expr> {
    let mut iter = exprs.into_iter();
    let first = iter.next()?;
    Some(iter.fold(first, |left, right| Expr::Binary {
        left: Box::new(left),
        op: BinaryOp::And,
        right: Box::new(right),
    }))
}

/// The access-path detail `scan_table` would choose for one table.
fn table_access_detail(
    info: &TableInfo,
    filter: Option<&Expr>,
    order: &[(Expr, bool)],
    needed: &super::NeededColumns,
) -> String {
    let name = &info.name;
    if let Some(probes) = filter.and_then(|filter| or_probes(filter, info, Some(needed)))
        && probes.len() == 1
    {
        match probes.first() {
            Some(OrProbe::Index(index, plan)) => {
                return index_search_detail(info, index, plan, needed);
            }
            Some(OrProbe::Rowid { start, end }) => {
                return rowid_search_detail(name, *start, *end);
            }
            None => {}
        }
    }
    if let Some((start, end)) = filter.and_then(|filter| rowid_bounds(filter, info)) {
        return rowid_search_detail(name, start, end);
    }
    let range = filter.and_then(|filter| best_index_range(filter, info, Some(needed), Some(order)));
    if let Some((index, plan)) = &range {
        return index_search_detail(info, index, plan, needed);
    }
    let ordered = order_index(order, info, None, filter, Some(needed));
    if let Some((index, _)) = &ordered {
        let index_name = super::index_name(info, index).unwrap_or("?").to_owned();
        let using = if needed.covered_by(info, index) {
            "COVERING INDEX"
        } else {
            "INDEX"
        };
        return format!("SCAN {name} USING {using} {index_name}");
    }
    if let Some(index) = super::preferred_covering_index(info, needed, filter) {
        let index_name = super::index_name(info, index).unwrap_or("?").to_owned();
        return format!("SCAN {name} USING COVERING INDEX {index_name}");
    }
    if let Some(index) = info.indexes.first()
        && matches!(
            info.index_choice,
            Some(crate::sql::ast::IndexChoice::Index(_))
        )
    {
        let index_name = super::index_name(info, index).unwrap_or("?").to_owned();
        return format!("SCAN {name} USING INDEX {index_name}");
    }
    format!("SCAN {name}")
}

/// Describes an equality probe available for the right side of a join, from
/// its ON clause or the WHERE clause.
fn join_probe_detail(
    info: &TableInfo,
    lookup: &super::Lookup,
    columns: usize,
    needed: &super::NeededColumns,
) -> String {
    let name = &info.name;
    match lookup {
        super::Lookup::Rowid => format!("SEARCH {name} USING INTEGER PRIMARY KEY (rowid=?)"),
        super::Lookup::Index(index) => {
            let index_name = super::index_name(info, index).unwrap_or("?");
            let using = if needed.covered_by(info, index) {
                "COVERING INDEX"
            } else {
                "INDEX"
            };
            let terms: Vec<String> = (0..columns)
                .filter_map(|position| {
                    index
                        .column_indices
                        .get(position)
                        .and_then(|&column| info.columns.get(column))
                        .map(|column| format!("{column}=?"))
                })
                .collect();
            format!(
                "SEARCH {name} USING {using} {index_name} ({})",
                terms.join(" AND ")
            )
        }
    }
}

/// One table visible in a subquery's enclosing scope.
#[derive(Clone)]
struct ScopeTable {
    name: String,
    columns: Vec<String>,
}

fn table_ref_scope(pager: &mut Pager, table_ref: &TableRef) -> Option<ScopeTable> {
    match &table_ref.source {
        TableSource::Table(_) => {
            let info = table_info(pager, table_ref).ok()?;
            Some(ScopeTable {
                name: info.name,
                columns: info.columns,
            })
        }
        TableSource::Subquery(query) => {
            let columns = query_output_names(pager, query)?;
            Some(ScopeTable {
                name: table_ref.alias.clone().unwrap_or_default(),
                columns,
            })
        }
        TableSource::Function { .. }
        | TableSource::Join(_)
        | TableSource::RecursiveCte(_)
        | TableSource::CteRef(_)
        | TableSource::TableValuedFunction { .. } => None,
    }
}

fn query_output_names(pager: &mut Pager, query: &Query) -> Option<Vec<String>> {
    match query {
        Query::Select(select) => select_output_names(pager, select),
        Query::Compound(compound) => compound
            .parts
            .first()
            .and_then(|part| select_output_names(pager, part)),
    }
}

fn select_output_names(pager: &mut Pager, select: &Select) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for item in &select.items {
        match item {
            crate::sql::ast::SelectItem::Wildcard(qualifier) => {
                for table_ref in &select.from {
                    if let Some(qualifier) = qualifier
                        && !table_ref.display_name().eq_ignore_ascii_case(qualifier)
                    {
                        continue;
                    }
                    let scope = table_ref_scope(pager, table_ref)?;
                    names.extend(scope.columns);
                }
            }
            crate::sql::ast::SelectItem::Expr { expr, alias } => {
                names.push(alias.clone().unwrap_or_else(|| super::output_name(expr)));
            }
        }
    }
    Some(names)
}

fn select_scope_tables(pager: &mut Pager, select: &Select) -> Vec<ScopeTable> {
    select
        .from
        .iter()
        .filter_map(|table_ref| table_ref_scope(pager, table_ref))
        .collect()
}

fn column_resolves_to_scopes(table: Option<&str>, name: &str, scope: &[ScopeTable]) -> bool {
    match table {
        Some(qualifier) => scope
            .iter()
            .any(|table| table.name.eq_ignore_ascii_case(qualifier)),
        None => {
            scope.iter().any(|table| {
                table
                    .columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
            }) || (super::eval::is_rowid_name(name) && !scope.is_empty())
        }
    }
}

/// Whether a subquery expression references any table in `outer`, taking
/// shadowing by the subquery's own FROM into account. Nested subqueries are
/// not inspected; their correlation is reported on their own plan node.
fn query_references_scopes(pager: &mut Pager, query: &Query, outer: &[ScopeTable]) -> bool {
    match query {
        Query::Select(select) => {
            let own = select_scope_tables(pager, select);
            let mut found = false;
            let mut check = |expr: &Expr| {
                if !found && expr_references_scopes(expr, &own, outer) {
                    found = true;
                }
            };
            for item in &select.items {
                if let crate::sql::ast::SelectItem::Expr { expr, .. } = item {
                    check(expr);
                }
            }
            for table_ref in &select.from {
                if let Some(on) = &table_ref.on {
                    check(on);
                }
                if let JoinConstraint::On(expr) = &table_ref.constraint {
                    check(expr);
                }
                let args = match &table_ref.source {
                    TableSource::Function { args, .. }
                    | TableSource::TableValuedFunction { args, .. } => args.as_slice(),
                    _ => &[],
                };
                for arg in args {
                    check(arg);
                }
            }
            if let Some(filter) = &select.filter {
                check(filter);
            }
            for expr in &select.group_by {
                check(expr);
            }
            if let Some(having) = &select.having {
                check(having);
            }
            for term in &select.order_by {
                check(&term.expr);
            }
            for def in &select.window_defs {
                check_window_spec(&def.spec, &mut check);
            }
            for expr in [&select.limit, &select.offset].into_iter().flatten() {
                check(expr);
            }
            found
        }
        Query::Compound(compound) => compound
            .parts
            .iter()
            .any(|part| query_references_scopes(pager, &Query::Select(part.clone()), outer)),
    }
}

fn check_window_spec(spec: &crate::sql::ast::WindowSpec, check: &mut impl FnMut(&Expr)) {
    for expr in &spec.partition_by {
        check(expr);
    }
    for term in &spec.order_by {
        check(&term.expr);
    }
    if let Some(frame) = &spec.frame {
        for bound in [&frame.start, &frame.end] {
            match bound {
                crate::sql::ast::FrameBound::Preceding(expr)
                | crate::sql::ast::FrameBound::Following(expr) => check(expr),
                crate::sql::ast::FrameBound::UnboundedPreceding
                | crate::sql::ast::FrameBound::CurrentRow
                | crate::sql::ast::FrameBound::UnboundedFollowing => {}
            }
        }
    }
}

fn expr_references_scopes(expr: &Expr, own: &[ScopeTable], outer: &[ScopeTable]) -> bool {
    let recurse = |expr: &Expr| expr_references_scopes(expr, own, outer);
    match expr {
        Expr::Column { table, name } => {
            if column_resolves_to_scopes(table.as_deref(), name, own) {
                return false;
            }
            column_resolves_to_scopes(table.as_deref(), name, outer)
        }
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. } => false,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => recurse(expr),
        Expr::Binary { left, right, .. } => recurse(left) || recurse(right),
        Expr::Between {
            expr, low, high, ..
        } => recurse(expr) || recurse(low) || recurse(high),
        Expr::InList { expr, list, .. } => recurse(expr) || list.iter().any(&recurse),
        Expr::Function { args, .. } => args.iter().any(&recurse),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            recurse(expr)
                || recurse(pattern)
                || escape.as_ref().is_some_and(|escape| recurse(escape))
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            recurse(expr)
                || function_args
                    .as_ref()
                    .is_some_and(|args| args.iter().any(&recurse))
        }
        Expr::Row(items) => items.iter().any(&recurse),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            base.as_ref().is_some_and(|base| recurse(base))
                || whens
                    .iter()
                    .any(|(when, then)| recurse(when) || recurse(then))
                || else_expr.as_ref().is_some_and(|expr| recurse(expr))
        }
        Expr::Raise { message, .. } => message.as_ref().is_some_and(|message| recurse(message)),
        Expr::Filter { function, filter } => recurse(function) || recurse(filter),
        Expr::Window {
            function,
            filter,
            window,
        } => {
            if recurse(function) || filter.as_ref().is_some_and(|filter| recurse(filter)) {
                return true;
            }
            let mut found = false;
            let mut check = |expr: &Expr| {
                if !found && recurse(expr) {
                    found = true;
                }
            };
            check_window_spec(window, &mut check);
            found
        }
    }
}

fn collect_subqueries(expr: &Expr, out: &mut Vec<(SubqueryKind, Query)>, in_filter: bool) {
    match expr {
        Expr::Subquery(query) => {
            out.push((SubqueryKind::Scalar, query.as_ref().clone()));
        }
        Expr::Exists { subquery, not } => {
            let kind = if in_filter && !*not {
                SubqueryKind::Exists
            } else {
                SubqueryKind::Scalar
            };
            out.push((kind, subquery.as_ref().clone()));
        }
        Expr::Unary {
            op: crate::sql::ast::UnaryOp::Not,
            expr,
        } if matches!(**expr, Expr::Exists { .. }) => {
            if let Expr::Exists { subquery, .. } = &**expr {
                out.push((SubqueryKind::Scalar, subquery.as_ref().clone()));
            }
        }
        Expr::InSubquery { expr, subquery, .. } => {
            collect_subqueries(expr, out, in_filter);
            out.push((SubqueryKind::List, subquery.as_ref().clone()));
        }
        Expr::Binary { left, right, .. } => {
            collect_subqueries(left, out, in_filter);
            collect_subqueries(right, out, in_filter);
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => collect_subqueries(expr, out, in_filter),
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_subqueries(expr, out, in_filter);
            collect_subqueries(low, out, in_filter);
            collect_subqueries(high, out, in_filter);
        }
        Expr::InList { expr, list, .. } => {
            collect_subqueries(expr, out, in_filter);
            for item in list {
                collect_subqueries(item, out, in_filter);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_subqueries(arg, out, in_filter);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_subqueries(expr, out, in_filter);
            collect_subqueries(pattern, out, in_filter);
            if let Some(escape) = escape {
                collect_subqueries(escape, out, in_filter);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_subqueries(base, out, in_filter);
            }
            for (when, then) in whens {
                collect_subqueries(when, out, in_filter);
                collect_subqueries(then, out, in_filter);
            }
            if let Some(else_expr) = else_expr {
                collect_subqueries(else_expr, out, in_filter);
            }
        }
        Expr::Filter { function, filter } => {
            collect_subqueries(function, out, in_filter);
            collect_subqueries(filter, out, in_filter);
        }
        Expr::Window { .. }
        | Expr::InTable { .. }
        | Expr::Row(_)
        | Expr::Column { .. }
        | Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::Raise { .. }
        | Expr::TriggerValue { .. } => {}
    }
}

/// Unused metadata helper kept for the join describer's future cost model.
#[allow(dead_code)]
fn join_width(info: &TableInfo) -> usize {
    column_count(&[super::SourceTable::new(
        info.name.clone(),
        info.columns.clone(),
        info.collations.clone(),
        info.affinities.clone(),
    )])
}
