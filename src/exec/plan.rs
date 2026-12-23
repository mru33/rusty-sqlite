//! `EXPLAIN QUERY PLAN`: a textual description of the chosen plan.
//!
//! The rows have SQLite's four columns (`id`, `parent`, `notused`, `detail`).
//! The plan mirrors what the executor in this crate actually does for the
//! common single-table and join shapes.

use crate::{
    error::Result,
    sql::ast::{Compound, Expr, Query, Select, Statement, TableSource},
    storage::pager::Pager,
};

use super::{
    TableInfo, best_index_range, column_count, order_index, resolve_order_expr, rowid_bounds,
    table_info,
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
    match statement {
        Statement::Select(select) => {
            describe_select(pager, select, 0, &mut next_id, &mut rows)?;
        }
        Statement::Compound(compound) => {
            describe_compound(pager, compound, 0, &mut next_id, &mut rows)?;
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

fn describe_compound(
    pager: &mut Pager,
    compound: &Compound,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<PlanRow>,
) -> Result<()> {
    let id = push(rows, next_id, parent, "COMPOUND QUERY".to_owned());
    for (position, part) in compound.parts.iter().enumerate() {
        let label = if position == 0 {
            "LEFT-MOST SUBQUERY"
        } else {
            "UNION USING TEMP B-TREE"
        };
        let part_id = push(rows, next_id, id, label.to_owned());
        describe_select(pager, part, part_id, next_id, rows)?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn describe_select(
    pager: &mut Pager,
    select: &Select,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<PlanRow>,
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
    if select.from.len() == 1
        && let TableSource::Table(_) = &select.from[0].source
    {
        let info = table_info(pager, &select.from[0])?;
        let name = info.name.clone();
        let filter = select.filter.as_ref();
        let needed = super::NeededColumns::collect(&select);
        let range = filter.and_then(|filter| best_index_range(filter, &info));
        let ordered = order_index(
            &order_hint,
            &info,
            range.as_ref().map(|(index, plan)| (*index, plan)),
        );
        if let Some((start, end)) = filter.and_then(|filter| rowid_bounds(filter, &info)) {
            let terms = match (start, end) {
                (Some(start), Some(end)) if start == end => "rowid=?",
                (Some(_), Some(_)) => "rowid>? AND rowid<?",
                (Some(_), None) => "rowid>?",
                (None, Some(_)) => "rowid<?",
                (None, None) => "rowid=?",
            };
            push(
                rows,
                next_id,
                parent,
                format!("SEARCH {name} USING INTEGER PRIMARY KEY ({terms})"),
            );
            order_satisfied = order_hint.is_empty();
        } else if let Some((index, plan)) = &range {
            let index_name = super::index_name(&info, index).unwrap_or("?").to_owned();
            let mut terms = Vec::new();
            for position in 0..plan.equality_len() {
                let column = index
                    .column_indices
                    .get(position)
                    .and_then(|&column| info.columns.get(column))
                    .cloned()
                    .unwrap_or_default();
                terms.push(format!("{column}=?"));
            }
            if let Some((_, _)) = plan.lower() {
                let column = index
                    .column_indices
                    .get(plan.equality_len())
                    .and_then(|&column| info.columns.get(column))
                    .cloned()
                    .unwrap_or_default();
                terms.push(format!("{column}>?"));
            }
            if let Some((_, _)) = plan.upper() {
                let column = index
                    .column_indices
                    .get(plan.equality_len())
                    .and_then(|&column| info.columns.get(column))
                    .cloned()
                    .unwrap_or_default();
                terms.push(format!("{column}<?"));
            }
            if plan.in_list() {
                let column = index
                    .column_indices
                    .get(plan.equality_len())
                    .and_then(|&column| info.columns.get(column))
                    .cloned()
                    .unwrap_or_default();
                terms.push(format!("{column}=?"));
            }
            let using = if needed.covered_by(&info, index) {
                "COVERING INDEX"
            } else {
                "INDEX"
            };
            push(
                rows,
                next_id,
                parent,
                format!(
                    "SEARCH {name} USING {using} {index_name} ({})",
                    terms.join(" AND ")
                ),
            );
            order_satisfied = ordered.is_some();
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
            order_satisfied = true;
        } else if let Some(index) = info
            .indexes
            .iter()
            .find(|index| needed.covered_by(&info, index))
        {
            let index_name = super::index_name(&info, index).unwrap_or("?").to_owned();
            push(
                rows,
                next_id,
                parent,
                format!("SCAN {name} USING COVERING INDEX {index_name}"),
            );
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
        } else {
            push(rows, next_id, parent, format!("SCAN {name}"));
        }
    } else if !select.from.is_empty() {
        describe_join(pager, &select, parent, next_id, rows)?;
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
        push(
            rows,
            next_id,
            parent,
            "USE TEMP B-TREE FOR ORDER BY".to_owned(),
        );
    }
    if !select.group_by.is_empty() {
        push(
            rows,
            next_id,
            parent,
            "USE TEMP B-TREE FOR GROUP BY".to_owned(),
        );
    }
    if select.distinct {
        push(
            rows,
            next_id,
            parent,
            "USE TEMP B-TREE FOR DISTINCT".to_owned(),
        );
    }

    let mut subqueries: Vec<(String, Query)> = Vec::new();
    if let Some(filter) = &select.filter {
        collect_subqueries(filter, &mut subqueries);
    }
    for item in &select.items {
        if let crate::sql::ast::SelectItem::Expr { expr, .. } = item {
            collect_subqueries(expr, &mut subqueries);
        }
    }
    for (kind, query) in subqueries {
        let id = push(rows, next_id, parent, kind);
        match &query {
            Query::Select(inner) => describe_select(pager, inner, id, next_id, rows)?,
            Query::Compound(inner) => describe_compound(pager, inner, id, next_id, rows)?,
        }
    }
    Ok(())
}

fn describe_join(
    pager: &mut Pager,
    select: &Select,
    parent: i64,
    next_id: &mut i64,
    rows: &mut Vec<PlanRow>,
) -> Result<()> {
    let mut source_tables: Vec<(String, Vec<String>)> = Vec::new();
    for (position, table_ref) in select.from.iter().enumerate() {
        if let TableSource::Table(_) = &table_ref.source {
            let info = table_info(pager, table_ref)?;
            let name = info.name.clone();
            if position == 0 {
                push(rows, next_id, parent, format!("SCAN {name}"));
            } else {
                let probed = join_probe_detail(&info, &source_tables, select.filter.as_ref());
                let _ = match probed {
                    Some(detail) => push(rows, next_id, parent, detail),
                    None => push(rows, next_id, parent, format!("SCAN {name}")),
                };
            }
            source_tables.push((name, info.columns.clone()));
        } else {
            let id = push(rows, next_id, parent, "MATERIALIZE".to_owned());
            let _ = id;
        }
    }
    Ok(())
}

/// Describes an equality probe available for the right side of a join, from
/// its ON clause or the WHERE clause.
fn join_probe_detail(
    info: &TableInfo,
    left: &[(String, Vec<String>)],
    filter: Option<&Expr>,
) -> Option<String> {
    let column = info.columns.iter().position(|column| {
        left.iter().any(|(_, columns)| {
            columns
                .iter()
                .any(|other| other.eq_ignore_ascii_case(column))
        })
    })?;
    let index = info
        .indexes
        .iter()
        .find(|index| index.column_indices.first() == Some(&column));
    let name = &info.name;
    let column_name = &info.columns[column];
    match index {
        Some(index) => {
            let index_name = super::index_name(info, index).unwrap_or("?");
            Some(format!(
                "SEARCH {name} USING INDEX {index_name} ({column_name}=?)"
            ))
        }
        None if info.alias_indices.contains(&column) => {
            Some(format!("SEARCH {name} USING INTEGER PRIMARY KEY (rowid=?)"))
        }
        None => {
            let _ = filter;
            None
        }
    }
}

fn collect_subqueries(expr: &Expr, out: &mut Vec<(String, Query)>) {
    match expr {
        Expr::Subquery(query) => {
            let number = out.len() + 1;
            out.push((format!("SCALAR SUBQUERY {number}"), query.as_ref().clone()));
        }
        Expr::Exists { subquery, .. } => {
            let number = out.len() + 1;
            out.push((
                format!("EXISTS SUBQUERY {number}"),
                subquery.as_ref().clone(),
            ));
        }
        Expr::InSubquery { expr, subquery, .. } => {
            collect_subqueries(expr, out);
            let number = out.len() + 1;
            out.push((format!("LIST SUBQUERY {number}"), subquery.as_ref().clone()));
        }
        Expr::Binary { left, right, .. } => {
            collect_subqueries(left, out);
            collect_subqueries(right, out);
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => collect_subqueries(expr, out),
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_subqueries(expr, out);
            collect_subqueries(low, out);
            collect_subqueries(high, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_subqueries(expr, out);
            for item in list {
                collect_subqueries(item, out);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_subqueries(arg, out);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_subqueries(expr, out);
            collect_subqueries(pattern, out);
            if let Some(escape) = escape {
                collect_subqueries(escape, out);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_subqueries(base, out);
            }
            for (when, then) in whens {
                collect_subqueries(when, out);
                collect_subqueries(then, out);
            }
            if let Some(else_expr) = else_expr {
                collect_subqueries(else_expr, out);
            }
        }
        Expr::Filter { function, filter } => {
            collect_subqueries(function, out);
            collect_subqueries(filter, out);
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
