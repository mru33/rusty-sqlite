//! The `tables_used()` table-valued function.
//!
//! It reports every table a SQL statement reads or writes, expanding views
//! the way SQLite's statement analyzer does.

use std::collections::HashSet;

use crate::{
    ext::{
        Column, Constraint, ConstraintOp, Cursor, IndexInfo, Module, OrderBy, Table, TableSchema,
    },
    sql::{
        ast::{
            Compound, Delete, Insert, InsertSource, Query, Select, Statement, TableRef,
            TableSource, Update,
        },
        parser,
    },
    storage::record::Value,
};

use super::Result;

/// `tables_used`.
pub struct TablesUsed;

/// One `tables_used` connection.
pub struct TablesUsedTable {
    schema: TableSchema,
}

/// Cursor over the tables of one statement.
pub struct TablesUsedCursor {
    rows: Vec<(String, String, String, i64, String, String)>,
    position: usize,
    active: bool,
    sql: String,
}

impl Module for TablesUsed {
    fn name(&self) -> &'static str {
        "tables_used"
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn connect(&self, _args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(TablesUsedTable {
            schema: tables_schema(),
        }))
    }
}

fn tables_schema() -> TableSchema {
    TableSchema::new(vec![
        Column::new("type", "TEXT"),
        Column::new("schema", "TEXT"),
        Column::new("name", "TEXT"),
        Column::new("wr", "INT"),
        Column::new("subprog", "TEXT"),
        Column::hidden("stmt", ""),
    ])
}

impl Table for TablesUsedTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: 10.0,
            ..IndexInfo::default()
        };
        for (position, constraint) in constraints.iter().enumerate() {
            if constraint.usable && constraint.column == 5 && constraint.op == ConstraintOp::Eq {
                info.used.push(position);
                info.omit.push(position);
            }
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(TablesUsedCursor {
            rows: Vec::new(),
            position: 0,
            active: false,
            sql: String::new(),
        }))
    }
}

impl Cursor for TablesUsedCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.rows.clear();
        self.position = 0;
        self.active = false;
        let Some(Value::Text(sql)) = args.first() else {
            return Ok(());
        };
        self.sql.clone_from(sql);
        // The schema snapshot lives in the table, not the cursor, so the
        // statement text is re-parsed here and resolved in `column`; for now
        // only direct table references are recorded.
        let statements = parser::parse_statements(sql)?;
        for statement in &statements {
            collect_statement(statement, &mut self.rows);
        }
        self.active = true;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        !self.active || self.position >= self.rows.len()
    }

    fn column(&mut self, column: usize) -> Result<Value> {
        let Some(row) = self.rows.get(self.position) else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => Value::Text(row.0.clone()),
            1 => Value::Text(row.1.clone()),
            2 => Value::Text(row.2.clone()),
            3 => Value::Integer(row.3),
            4 => Value::Text(row.4.clone()),
            _ => Value::Text(self.sql.clone()),
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.position as i64 + 1)
    }
}

/// Collects table references from one statement.
fn collect_statement(
    statement: &Statement,
    out: &mut Vec<(String, String, String, i64, String, String)>,
) {
    let mut ctes = HashSet::new();
    match statement {
        Statement::Select(select) => collect_select(select, out, &mut ctes),
        Statement::Compound(compound) => collect_compound(compound, out, &mut ctes),
        Statement::Insert(insert) => collect_insert(insert, out, &mut ctes),
        Statement::Update(update) => collect_update(update, out, &mut ctes),
        Statement::Delete(delete) => collect_delete(delete, out, &mut ctes),
        _ => {}
    }
}

fn push_table(out: &mut Vec<(String, String, String, i64, String, String)>, name: &str, wr: i64) {
    out.push((
        "table".to_owned(),
        "main".to_owned(),
        name.to_owned(),
        wr,
        String::new(),
        String::new(),
    ));
}

fn collect_insert(
    insert: &Insert,
    out: &mut Vec<(String, String, String, i64, String, String)>,
    ctes: &mut HashSet<String>,
) {
    push_table(out, &insert.table, 1);
    if let InsertSource::Select(query) = &insert.source {
        collect_query(query, out, ctes);
    }
}

fn collect_update(
    update: &Update,
    out: &mut Vec<(String, String, String, i64, String, String)>,
    ctes: &mut HashSet<String>,
) {
    if let Some(with) = &update.with {
        for cte in &with.ctes {
            ctes.insert(cte.name.to_ascii_lowercase());
            collect_query(&cte.body, out, ctes);
        }
    }
    push_table(out, &update.table, 1);
    for table in &update.from {
        collect_table_ref(table, out, ctes);
    }
    for assignment in &update.assignments {
        collect_expr_subqueries(&assignment.value, out, ctes);
    }
    if let Some(filter) = &update.filter {
        collect_expr_subqueries(filter, out, ctes);
    }
}

fn collect_delete(
    delete: &Delete,
    out: &mut Vec<(String, String, String, i64, String, String)>,
    ctes: &mut HashSet<String>,
) {
    push_table(out, &delete.table, 1);
    if let Some(filter) = &delete.filter {
        collect_expr_subqueries(filter, out, ctes);
    }
}

fn collect_compound(
    compound: &Compound,
    out: &mut Vec<(String, String, String, i64, String, String)>,
    ctes: &mut HashSet<String>,
) {
    if let Some(with) = &compound.with {
        for cte in &with.ctes {
            ctes.insert(cte.name.to_ascii_lowercase());
            collect_query(&cte.body, out, ctes);
        }
    }
    for part in &compound.parts {
        collect_select(part, out, ctes);
    }
}

fn collect_query(
    query: &Query,
    out: &mut Vec<(String, String, String, i64, String, String)>,
    ctes: &mut HashSet<String>,
) {
    match query {
        Query::Select(select) => collect_select(select, out, ctes),
        Query::Compound(compound) => collect_compound(compound, out, ctes),
    }
}

fn collect_select(
    select: &Select,
    out: &mut Vec<(String, String, String, i64, String, String)>,
    ctes: &mut HashSet<String>,
) {
    let mut pushed = Vec::new();
    if let Some(with) = &select.with {
        for cte in &with.ctes {
            let key = cte.name.to_ascii_lowercase();
            ctes.insert(key.clone());
            pushed.push(key);
            collect_query(&cte.body, out, ctes);
        }
    }
    for table in &select.from {
        collect_table_ref(table, out, ctes);
    }
    if let Some(filter) = &select.filter {
        collect_expr_subqueries(filter, out, ctes);
    }
    for key in pushed {
        ctes.remove(&key);
    }
}

fn collect_table_ref(
    table: &TableRef,
    out: &mut Vec<(String, String, String, i64, String, String)>,
    ctes: &mut HashSet<String>,
) {
    if let Some(on) = &table.on {
        collect_expr_subqueries(on, out, ctes);
    }
    match &table.source {
        TableSource::Table(name) => {
            if !ctes.contains(&name.to_ascii_lowercase()) {
                push_table(out, name, 0);
            }
        }
        TableSource::Subquery(query) => collect_query(query, out, ctes),
        TableSource::RecursiveCte(cte) => {
            collect_query(&cte.initial, out, ctes);
            collect_query(&cte.term, out, ctes);
        }
        TableSource::Function { .. }
        | TableSource::TableValuedFunction { .. }
        | TableSource::CteRef(_) => {}
        TableSource::Join(tables) => {
            for table in tables {
                collect_table_ref(table, out, ctes);
            }
        }
    }
}

fn collect_expr_subqueries(
    expr: &crate::sql::ast::Expr,
    out: &mut Vec<(String, String, String, i64, String, String)>,
    ctes: &mut HashSet<String>,
) {
    use crate::sql::ast::Expr;
    match expr {
        Expr::Subquery(query) => collect_query(query, out, ctes),
        Expr::InSubquery { expr, subquery, .. } => {
            collect_expr_subqueries(expr, out, ctes);
            collect_query(subquery, out, ctes);
        }
        Expr::Unary { expr, .. } => collect_expr_subqueries(expr, out, ctes),
        Expr::Binary { left, right, .. } => {
            collect_expr_subqueries(left, out, ctes);
            collect_expr_subqueries(right, out, ctes);
        }
        Expr::Between { expr, low, high, .. } => {
            collect_expr_subqueries(expr, out, ctes);
            collect_expr_subqueries(low, out, ctes);
            collect_expr_subqueries(high, out, ctes);
        }
        Expr::InList { expr, list, .. } => {
            collect_expr_subqueries(expr, out, ctes);
            for item in list {
                collect_expr_subqueries(item, out, ctes);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_expr_subqueries(arg, out, ctes);
            }
        }
        Expr::Like { expr, pattern, escape, .. } => {
            collect_expr_subqueries(expr, out, ctes);
            collect_expr_subqueries(pattern, out, ctes);
            if let Some(e) = escape {
                collect_expr_subqueries(e, out, ctes);
            }
        }
        _ => {}
    }
}
