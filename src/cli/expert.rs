//! `.expert`: experimental index suggestions.
//!
//! The reference shell runs the `sqlite3expert` extension, which copies the
//! schema into a shadow database, creates candidate indexes and asks the
//! planner which ones it would use. This implementation derives candidate
//! indexes from the parsed query, creates them inside a savepoint, reads
//! `EXPLAIN QUERY PLAN`, and rolls the savepoint back.

use std::fmt::Write as _;

use rusty_sqlite::{
    exec::executor,
    sql::{
        ast::{BinaryOp, Delete, Expr, JoinConstraint, Select, Statement, TableSource, Update},
        lexer::{self, TokenKind},
        parser,
    },
    storage::{pager::Pager, record::Value, schema},
};

/// Options collected by the `.expert` dot command for the next SQL input.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Print the candidate list and each query's text before its result.
    pub verbose: bool,
    /// `.expert -sample N`: accepted for compatibility with the reference.
    pub sample: i64,
}

/// One column of a table, as the expert sees it.
#[derive(Debug, Clone)]
struct ColumnMeta {
    name: String,
    /// True only for a table whose single PRIMARY KEY column aliases rowid.
    is_pk: bool,
    collation: String,
}

/// A constraint on one column.
#[derive(Debug, Clone)]
struct Constraint {
    column: usize,
    /// The collation the constraint asks for (the column default unless an
    /// explicit COLLATE was written).
    collation: String,
    descending: bool,
}

/// A table occurrence in a SELECT, with its constraints collected.
#[derive(Debug, Clone)]
struct Scan {
    table: String,
    alias: String,
    columns: Vec<ColumnMeta>,
    /// Columns hidden from unqualified lookup by `USING`/`NATURAL` joins.
    hidden: Vec<bool>,
    eq: Vec<Constraint>,
    ranges: Vec<Constraint>,
    order: Vec<Constraint>,
}

/// A candidate `CREATE INDEX` statement.
#[derive(Debug, Clone)]
struct Candidate {
    name: String,
    sql: String,
    /// The base table the index is created on.
    table: String,
    /// Column names in index order.
    column_names: Vec<String>,
    /// Table column indices in the candidate index.
    columns: Vec<usize>,
    /// `sqlite_stat1` text when `.expert -sample` asks for statistics.
    stat1: Option<String>,
    /// Position of the owning scan in FROM order, for the verbose listing.
    scan_order: usize,
    /// Listing group: 0 = ORDER BY candidate, 1 = range candidate,
    /// 2 = equality-only candidate.
    group: u8,
    /// Position among a scan's range constraints.
    range_order: usize,
}

/// The report for one SQL statement in an `.expert` batch.
struct Report {
    sql: String,
    plan: Option<Vec<String>>,
    used: Vec<Candidate>,
}

/// Builds the `.expert` report for the SQL chunk.
#[allow(clippy::too_many_lines)]
pub fn analyze(pager: &mut Pager, sql: &str, options: &Options) -> rusty_sqlite::Result<String> {
    let statements = parser::parse_statements(sql)?;
    if statements.is_empty() {
        return Ok(String::new());
    }
    let pieces = super::split_statements(sql);
    let statement_text = |index: usize| -> String {
        if pieces.len() == statements.len() {
            pieces[index].trim_end().to_owned()
        } else {
            sql.trim().to_owned()
        }
    };

    // Validate every statement before doing any candidate work, like
    // sqlite3_expert_sql() preparing each statement against the user database.
    for (index, statement) in statements.iter().enumerate() {
        let text = statement_text(index);
        validate_statement(pager, statement, text.trim())?;
    }

    let saved = executor::execute(pager, "SAVEPOINT expert").is_ok();
    let mut created: Vec<Candidate> = Vec::new();
    let mut reports: Vec<Report> = Vec::new();
    let outcome = (|| -> rusty_sqlite::Result<()> {
        if saved {
            for statement in &statements {
                match statement {
                    Statement::Select(select) => {
                        create_candidates_for_select(pager, select, &mut created)?;
                    }
                    Statement::Delete(delete) => {
                        create_candidates_for_delete(pager, delete, &mut created)?;
                    }
                    Statement::Update(update) => {
                        create_candidates_for_update(pager, update, &mut created)?;
                    }
                    _ => {}
                }
            }
            if options.sample > 0 {
                for candidate in &mut created {
                    candidate.stat1 =
                        compute_stat1(pager, &candidate.table, &candidate.column_names)?;
                }
            }
        }
        for (index, statement) in statements.iter().enumerate() {
            let text = statement_text(index);
            let mut plan = explain(pager, &text)?;
            if plan.is_empty()
                && let Statement::Select(select) = statement
                && select.from.is_empty()
                && select.values.is_none()
            {
                plan.push("SCAN CONSTANT ROW".to_owned());
            }
            if plan.is_empty() {
                if let Some(probe) = dml_plan_probe(statement, &text) {
                    let probe_plan = explain(pager, &probe)?;
                    if !probe_plan.is_empty() {
                        plan = probe_plan;
                    }
                }
            }
            if let Statement::Select(select) = statement
                && !plan.is_empty()
            {
                fix_covering_plan(pager, select, &created, &mut plan)?;
            }
            let present = if plan.is_empty() {
                None
            } else {
                Some(plan.clone())
            };
            let mut used = Vec::new();
            for name in plan.iter().filter_map(|line| used_index_name(line)) {
                if let Some(candidate) = created.iter().find(|candidate| candidate.name == name)
                    && !used.iter().any(|other: &Candidate| other.name == name)
                {
                    used.push(candidate.clone());
                }
            }
            used.reverse();
            reports.push(Report {
                sql: text,
                plan: present,
                used,
            });
        }
        Ok(())
    })();
    if saved {
        let _ = executor::execute(pager, "ROLLBACK TO expert");
        let _ = executor::execute(pager, "RELEASE expert");
    }
    outcome?;

    let mut out = String::new();
    if options.verbose {
        out.push_str("-- Candidates -----------------------------\n");
        if created.is_empty() {
            out.push_str("(null)\n");
        } else {
            let mut listed: Vec<&Candidate> = created.iter().collect();
            listed.sort_by_key(|candidate| {
                (candidate.scan_order, candidate.group, candidate.range_order)
            });
            for candidate in listed {
                out.push_str(&candidate.sql);
                out.push(';');
                if let Some(stat1) = &candidate.stat1 {
                    out.push_str(" -- stat1: ");
                    out.push_str(stat1);
                }
                out.push('\n');
            }
            out.push('\n');
        }
    }
    for (index, report) in reports.iter().enumerate() {
        if options.verbose {
            let _ = write!(
                out,
                "-- Query {} --------------------------------\n{}\n\n",
                index + 1,
                report.sql
            );
        }
        if report.used.is_empty() {
            out.push_str("(no new indexes)\n");
        } else {
            for candidate in &report.used {
                out.push_str(&candidate.sql);
                out.push_str(";\n");
            }
        }
        out.push('\n');
        match &report.plan {
            Some(lines) => {
                for line in lines {
                    out.push_str(line);
                    out.push('\n');
                }
                out.push('\n');
            }
            None => out.push_str("(null)\n"),
        }
    }
    Ok(out)
}

/// EXPLAIN QUERY PLAN for DML can be empty in this engine; probe the
/// equivalent row-scan as a SELECT so `.expert` can still see index usage.
fn dml_plan_probe(statement: &Statement, text: &str) -> Option<String> {
    match statement {
        Statement::Delete(_) => {
            let lower = text.to_ascii_lowercase();
            let pos = lower.find("delete")?;
            let rest = &text[pos + "delete".len()..];
            let mut probe = format!("SELECT *{rest}");
            let lower_probe = probe.to_ascii_lowercase();
            if let Some(ret) = lower_probe.find(" returning ") {
                probe.truncate(ret);
                probe.push(';');
            }
            Some(probe)
        }
        Statement::Update(update) => {
            let lower = text.to_ascii_lowercase();
            let where_pos = lower.find(" where ")?;
            let mut tail = text[where_pos..].to_string();
            let lower_tail = tail.to_ascii_lowercase();
            if let Some(ret) = lower_tail.find(" returning ") {
                tail.truncate(ret);
            }
            let table = quote_identifier(&update.table);
            Some(format!("SELECT * FROM {table}{tail}"))
        }
        _ => None,
    }
}

/// Validates a statement without running it, using a `LIMIT 0` wrapper for
/// queries so column and function resolution errors appear like prepare
/// errors do in the reference shell.
fn validate_statement(
    pager: &mut Pager,
    statement: &Statement,
    sql: &str,
) -> rusty_sqlite::Result<()> {
    match statement {
        Statement::Select(_) | Statement::Compound(_) | Statement::Values(_) => {
            let inner = sql.trim().trim_end_matches(';').trim_end();
            let probe = format!("SELECT * FROM ({inner}) LIMIT 0;");
            let _ = executor::execute(pager, &probe)?;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validates a simple SELECT's column and function references without
/// running it, for the shell's prepare-time error checks on empty tables.
pub fn validate_select(pager: &mut Pager, select: &Select) -> rusty_sqlite::Result<()> {
    if select.with.is_some() || select.from.is_empty() {
        return Ok(());
    }
    if !select
        .from
        .iter()
        .all(|table| matches!(table.source, TableSource::Table(_)))
    {
        return Ok(());
    }
    let scans = build_scans(pager, select)?;
    if scans.len() != select.from.len() {
        return Ok(());
    }
    validate_select_columns(select, &scans)
}

/// Collects the scans and constraints of a SELECT, then creates candidate
/// indexes for each scan.
fn create_candidates_for_select(
    pager: &mut Pager,
    select: &Select,
    created: &mut Vec<Candidate>,
) -> rusty_sqlite::Result<()> {
    let mut scans = build_scans(pager, select)?;
    if scans.is_empty() {
        return Ok(());
    }
    if scans.len() == select.from.len() {
        validate_select_columns(select, &scans)?;
    }
    if let Some(filter) = &select.filter {
        collect_constraints(filter, &mut scans);
    }
    for table in &select.from {
        if let Some(on) = table.join_on() {
            collect_constraints(on, &mut scans);
        }
    }
    collect_order(select, &mut scans);

    // Build candidate definitions in the reference's creation order:
    // eq-only, each range (in reverse constraint order), then eq+order.
    for (scan_order, scan) in scans.iter().enumerate() {
        create_candidates_for_scan(pager, scan, scan_order, created)?;
    }
    Ok(())
}

/// Builds a single-table `Scan` for a DML target table.
fn build_scan_for_table(
    pager: &mut Pager,
    table: &str,
    alias: Option<&str>,
) -> rusty_sqlite::Result<Option<Scan>> {
    let Some(columns) = table_columns(pager, table)? else {
        return Ok(None);
    };
    Ok(Some(Scan {
        table: table.to_owned(),
        alias: alias.unwrap_or(table).to_owned(),
        columns,
        hidden: Vec::new(),
        eq: Vec::new(),
        ranges: Vec::new(),
        order: Vec::new(),
    }))
}

fn create_candidates_for_delete(
    pager: &mut Pager,
    delete: &Delete,
    created: &mut Vec<Candidate>,
) -> rusty_sqlite::Result<()> {
    let Some(mut scan) = build_scan_for_table(pager, &delete.table, delete.alias.as_deref())?
    else {
        return Ok(());
    };
    if let Some(filter) = &delete.filter {
        collect_constraints(filter, std::slice::from_mut(&mut scan));
    }
    create_candidates_for_scan(pager, &scan, 0, created)
}

fn create_candidates_for_update(
    pager: &mut Pager,
    update: &Update,
    created: &mut Vec<Candidate>,
) -> rusty_sqlite::Result<()> {
    let Some(mut scan) = build_scan_for_table(pager, &update.table, update.alias.as_deref())?
    else {
        return Ok(());
    };
    if let Some(filter) = &update.filter {
        collect_constraints(filter, std::slice::from_mut(&mut scan));
    }
    create_candidates_for_scan(pager, &scan, 0, created)
}

fn create_candidates_for_scan(
    pager: &mut Pager,
    scan: &Scan,
    scan_order: usize,
    created: &mut Vec<Candidate>,
) -> rusty_sqlite::Result<()> {
    let mut definitions: Vec<(Vec<Constraint>, usize, u8, usize)> = Vec::new();
    if !scan.eq.is_empty() {
        definitions.push((scan.eq.clone(), scan.eq.len(), 2, 0));
    }
    // The reference creates range candidates in reverse constraint order,
    // and the planner prefers the most recently created index when the
    // candidates cost the same.
    let range_order: Vec<usize> = (0..scan.ranges.len()).rev().collect();
    for range_index in range_order {
        let range = &scan.ranges[range_index];
        let mut columns: Vec<Constraint> = scan
            .eq
            .iter()
            .filter(|eq| eq.column != range.column)
            .cloned()
            .collect();
        let eq_count = columns.len();
        columns.push(range.clone());
        definitions.push((columns, eq_count, 1, range_index));
    }
    if !scan.order.is_empty() {
        let mut columns: Vec<Constraint> = scan
            .eq
            .iter()
            .filter(|eq| !scan.order.iter().any(|order| order.column == eq.column))
            .cloned()
            .collect();
        let eq_count = columns.len();
        columns.extend(scan.order.iter().cloned());
        definitions.push((columns, eq_count, 0, 0));
    }
    for (columns, eq_count, group, range_order) in definitions {
        if columns.is_empty() {
            continue;
        }
        create_candidate(
            pager,
            scan,
            &columns,
            eq_count,
            scan_order,
            group,
            range_order,
            created,
        )?;
    }
    Ok(())
}

/// Builds one `Scan` per base table in the SELECT's FROM clause.
fn build_scans(pager: &mut Pager, select: &Select) -> rusty_sqlite::Result<Vec<Scan>> {
    let mut scans = Vec::new();
    for table_ref in &select.from {
        let Some(table_name) = table_ref.table_name() else {
            continue;
        };
        let Some(columns) = table_columns(pager, table_name)? else {
            continue;
        };
        scans.push(Scan {
            table: table_name.to_owned(),
            alias: table_ref.display_name().to_owned(),
            columns,
            hidden: Vec::new(),
            eq: Vec::new(),
            ranges: Vec::new(),
            order: Vec::new(),
        });
    }
    if scans.len() == select.from.len() {
        apply_merged_columns(&mut scans, select);
    }
    Ok(scans)
}

/// Marks the right-hand columns hidden from unqualified lookup by `USING` and
/// `NATURAL` joins, mirroring how the executor merges those columns.
fn apply_merged_columns(scans: &mut [Scan], select: &Select) {
    for scan in scans.iter_mut() {
        scan.hidden = vec![false; scan.columns.len()];
    }
    if scans.len() != select.from.len() {
        return;
    }
    for right_index in 0..scans.len() {
        let table_ref = &select.from[right_index];
        if right_index == 0 {
            continue;
        }
        let right_width = scans[right_index].columns.len();
        if table_ref.natural {
            let mut used_right = vec![false; right_width];
            for left_index in 0..right_index {
                let left_names: Vec<String> = scans[left_index]
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(column_index, _)| {
                        !scans[left_index]
                            .hidden
                            .get(*column_index)
                            .copied()
                            .unwrap_or(false)
                    })
                    .map(|(_, column)| column.name.clone())
                    .collect();
                for name in left_names {
                    if let Some(right_column) = (0..right_width).find(|&column_index| {
                        !used_right[column_index]
                            && !scans[right_index].hidden[column_index]
                            && scans[right_index].columns[column_index]
                                .name
                                .eq_ignore_ascii_case(&name)
                    }) {
                        used_right[right_column] = true;
                        scans[right_index].hidden[right_column] = true;
                    }
                }
            }
        } else if let JoinConstraint::Using(names) = &table_ref.constraint {
            for name in names {
                if let Some(right_column) = (0..right_width).find(|&column_index| {
                    scans[right_index].columns[column_index]
                        .name
                        .eq_ignore_ascii_case(name)
                }) {
                    scans[right_index].hidden[right_column] = true;
                }
            }
        }
    }
}

/// The columns of a base table, or `None` for a view/virtual table that the
/// expert does not model as a plain table.
fn table_columns(pager: &mut Pager, table: &str) -> rusty_sqlite::Result<Option<Vec<ColumnMeta>>> {
    let entries = schema::load(pager)?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(table))
    else {
        return Ok(None);
    };
    let Some(entry_sql) = entry.sql.as_deref() else {
        return Ok(None);
    };
    if entry_sql
        .to_ascii_lowercase()
        .starts_with("create virtual table")
    {
        return Ok(None);
    }
    let definition = parser::parse_table_def(entry_sql).ok();
    let sql = format!("PRAGMA table_info({})", quote_identifier(table));
    let rows = executor::execute(pager, &sql)?.rows;
    let pk_count = rows.iter().filter(|row| integer_at(row, 5) > 0).count();
    let mut columns = Vec::new();
    for row in rows {
        let name = text_at(&row, 1);
        let pk = integer_at(&row, 5);
        let collation = definition
            .as_ref()
            .and_then(|def| {
                def.columns
                    .iter()
                    .find(|column| column.name.eq_ignore_ascii_case(&name))
            })
            .and_then(|column| column.collation.clone())
            .unwrap_or_else(|| "BINARY".to_owned())
            .to_ascii_uppercase();
        columns.push(ColumnMeta {
            name,
            is_pk: pk == 1 && pk_count == 1,
            collation,
        });
    }
    Ok(Some(columns))
}

/// Checks every column reference in a single-table-shape SELECT against the
/// scans, reporting `no such column` for names that cannot resolve.
fn validate_select_columns(select: &Select, scans: &[Scan]) -> rusty_sqlite::Result<()> {
    let aliases: Vec<String> = select
        .items
        .iter()
        .filter_map(|item| match item {
            rusty_sqlite::sql::ast::SelectItem::Expr {
                alias: Some(alias), ..
            } => Some(alias.clone()),
            _ => None,
        })
        .collect();
    let check = |expr: &Expr| -> rusty_sqlite::Result<()> {
        let mut found_error: Option<rusty_sqlite::Error> = None;
        visit_columns(expr, &mut |table, name| {
            if found_error.is_some() || name == "*" {
                return;
            }
            if table.is_none() && aliases.iter().any(|alias| alias.eq_ignore_ascii_case(name)) {
                return;
            }
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "rowid" | "_rowid_" | "oid"
            ) && !scans.is_empty()
            {
                let known_qualifier = table.as_deref().is_none_or(|qualifier| {
                    scans.iter().any(|scan| {
                        scan.alias.eq_ignore_ascii_case(qualifier)
                            || scan.table.eq_ignore_ascii_case(qualifier)
                    })
                });
                if known_qualifier {
                    return;
                }
            }
            match column_matches(table.as_deref(), name, scans).len() {
                0 => found_error = Some(rusty_sqlite::Error::NoSuchColumn(name.to_owned())),
                1 => {}
                _ => found_error = Some(rusty_sqlite::Error::AmbiguousColumn(name.to_owned())),
            }
        });
        if let Some(err) = found_error {
            return Err(err);
        }
        check_functions(expr)
    };
    for item in &select.items {
        if let rusty_sqlite::sql::ast::SelectItem::Expr { expr, .. } = item {
            check(expr)?;
        }
    }
    if let Some(filter) = &select.filter {
        check(filter)?;
    }
    if let Some(having) = &select.having {
        check(having)?;
    }
    for expr in &select.group_by {
        check(expr)?;
    }
    for term in &select.order_by {
        check(&term.expr)?;
    }
    for table in &select.from {
        if let Some(on) = table.join_on() {
            check(on)?;
        }
    }
    Ok(())
}

/// Calls `f` for each column reference in an expression.
fn visit_columns(expr: &Expr, f: &mut impl FnMut(&Option<String>, &str)) {
    match expr {
        Expr::Column { table, name } => f(table, name),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => visit_columns(expr, f),
        Expr::Binary { left, right, .. } => {
            visit_columns(left, f);
            visit_columns(right, f);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            visit_columns(expr, f);
            visit_columns(low, f);
            visit_columns(high, f);
        }
        Expr::InList { expr, list, .. } => {
            visit_columns(expr, f);
            for item in list {
                visit_columns(item, f);
            }
        }
        Expr::Function { args, order_by, .. } => {
            for arg in args {
                visit_columns(arg, f);
            }
            for term in order_by {
                visit_columns(&term.expr, f);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            visit_columns(expr, f);
            visit_columns(pattern, f);
            if let Some(escape) = escape {
                visit_columns(escape, f);
            }
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            visit_columns(expr, f);
            if let Some(args) = function_args {
                for arg in args {
                    visit_columns(arg, f);
                }
            }
        }
        Expr::Row(items) => {
            for item in items {
                visit_columns(item, f);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                visit_columns(base, f);
            }
            for (when, then) in whens {
                visit_columns(when, f);
                visit_columns(then, f);
            }
            if let Some(else_expr) = else_expr {
                visit_columns(else_expr, f);
            }
        }
        Expr::Filter { function, filter } => {
            visit_columns(function, f);
            visit_columns(filter, f);
        }
        Expr::Window {
            function, filter, ..
        } => {
            visit_columns(function, f);
            if let Some(filter) = filter {
                visit_columns(filter, f);
            }
        }
        Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::TriggerValue { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::Raise { .. } => {}
    }
}

/// Finds the scan/column a column expression refers to, with an optional
/// explicit COLLATE override.
fn column_target(expr: &Expr, scans: &[Scan]) -> Option<(usize, usize, Option<String>)> {
    match expr {
        Expr::Parenthesized(inner) => column_target(inner, scans),
        Expr::Collate { expr, collation } => {
            let (scan, column, _) = column_target(expr, scans)?;
            Some((scan, column, Some(collation.to_ascii_uppercase())))
        }
        Expr::Column { table, name } => {
            let (scan, column) = resolve_column(table.as_deref(), name, scans)?;
            Some((scan, column, None))
        }
        _ => None,
    }
}

/// Every scan/column pair a possibly qualified column name could refer to.
fn column_matches(table: Option<&str>, name: &str, scans: &[Scan]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for (scan_index, scan) in scans.iter().enumerate() {
        if let Some(qualifier) = table
            && !scan.alias.eq_ignore_ascii_case(qualifier)
            && !scan.table.eq_ignore_ascii_case(qualifier)
        {
            continue;
        }
        if let Some(column_index) =
            scan.columns
                .iter()
                .enumerate()
                .position(|(column_index, column)| {
                    (table.is_some() || !scan.hidden.get(column_index).copied().unwrap_or(false))
                        && column.name.eq_ignore_ascii_case(name)
                })
        {
            found.push((scan_index, column_index));
        }
    }
    found
}

/// Resolves a possibly qualified column name when exactly one scan matches.
fn resolve_column(table: Option<&str>, name: &str, scans: &[Scan]) -> Option<(usize, usize)> {
    let matches = column_matches(table, name, scans);
    if matches.len() == 1 {
        matches.first().copied()
    } else {
        None
    }
}

/// Reports an unknown function in an expression the way prepare would.
fn check_functions(expr: &Expr) -> rusty_sqlite::Result<()> {
    let mut missing: Option<String> = None;
    visit_functions(expr, &mut |name| {
        if missing.is_none() && rusty_sqlite::exec::eval::functions::lookup(name).is_none() {
            missing = Some(name.to_owned());
        }
    });
    if let Some(name) = missing {
        return Err(rusty_sqlite::Error::Function(name));
    }
    Ok(())
}

/// Calls `f` for each scalar function name in an expression.
#[allow(clippy::too_many_lines)]
fn visit_functions(expr: &Expr, f: &mut impl FnMut(&str)) {
    match expr {
        Expr::Function {
            name,
            args,
            order_by,
            ..
        } => {
            f(name);
            for arg in args {
                visit_functions(arg, f);
            }
            for term in order_by {
                visit_functions(&term.expr, f);
            }
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => visit_functions(expr, f),
        Expr::Binary { left, right, .. } => {
            visit_functions(left, f);
            visit_functions(right, f);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            visit_functions(expr, f);
            visit_functions(low, f);
            visit_functions(high, f);
        }
        Expr::InList { expr, list, .. } => {
            visit_functions(expr, f);
            for item in list {
                visit_functions(item, f);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            visit_functions(expr, f);
            visit_functions(pattern, f);
            if let Some(escape) = escape {
                visit_functions(escape, f);
            }
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            visit_functions(expr, f);
            if let Some(args) = function_args {
                for arg in args {
                    visit_functions(arg, f);
                }
            }
        }
        Expr::Row(items) => {
            for item in items {
                visit_functions(item, f);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                visit_functions(base, f);
            }
            for (when, then) in whens {
                visit_functions(when, f);
                visit_functions(then, f);
            }
            if let Some(else_expr) = else_expr {
                visit_functions(else_expr, f);
            }
        }
        Expr::Filter { function, filter } => {
            visit_functions(function, f);
            visit_functions(filter, f);
        }
        Expr::Window {
            function, filter, ..
        } => {
            visit_functions(function, f);
            if let Some(filter) = filter {
                visit_functions(filter, f);
            }
        }
        Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::TriggerValue { .. }
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::Raise { .. } => {}
    }
}

/// Adds equality/range constraints from a WHERE or ON expression.
fn collect_constraints(expr: &Expr, scans: &mut [Scan]) {
    match expr {
        Expr::Parenthesized(inner) => collect_constraints(inner, scans),
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            collect_constraints(left, scans);
            collect_constraints(right, scans);
        }
        Expr::Binary { left, op, right }
            if matches!(
                op,
                BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
            ) =>
        {
            let left_target = column_target(left, scans);
            let right_target = column_target(right, scans);
            match (left_target, right_target) {
                (Some((scan, column, collation)), None) => {
                    let collation = collation.or_else(|| explicit_collation_expr(right));
                    add_constraint(scans, scan, column, collation, *op);
                }
                (None, Some((scan, column, collation))) => {
                    let collation = collation.or_else(|| explicit_collation_expr(left));
                    add_constraint(scans, scan, column, collation, *op);
                }
                (
                    Some((left_scan, left_col, left_coll)),
                    Some((right_scan, right_col, right_coll)),
                ) => {
                    if left_scan != right_scan {
                        add_constraint(scans, left_scan, left_col, left_coll, *op);
                        add_constraint(scans, right_scan, right_col, right_coll, *op);
                    }
                }
                (None, None) => {}
            }
        }
        Expr::Between {
            expr, not: false, ..
        } => {
            if let Some((scan, column, collation)) = column_target(expr, scans) {
                add_constraint(scans, scan, column, collation, BinaryOp::GtEq);
            }
        }
        Expr::InList {
            expr, not: false, ..
        } => {
            if let Some((scan, column, collation)) = column_target(expr, scans) {
                add_constraint(scans, scan, column, collation, BinaryOp::Eq);
            }
        }
        Expr::Binary {
            left,
            op: BinaryOp::Is,
            right,
        } => {
            let left_target = column_target(left, scans);
            let right_target = column_target(right, scans);
            match (left_target, right_target) {
                (Some((scan, column, collation)), None)
                | (None, Some((scan, column, collation))) => {
                    add_constraint(scans, scan, column, collation, BinaryOp::Eq);
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// The explicit COLLATE on an expression, looking through parentheses.
fn explicit_collation_expr(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Parenthesized(inner) => explicit_collation_expr(inner),
        Expr::Collate { collation, .. } => Some(collation.to_ascii_uppercase()),
        _ => None,
    }
}

/// Records one constraint on a scan.
fn add_constraint(
    scans: &mut [Scan],
    scan_index: usize,
    column: usize,
    collation: Option<String>,
    op: BinaryOp,
) {
    let Some(scan) = scans.get_mut(scan_index) else {
        return;
    };
    let Some(meta) = scan.columns.get(column) else {
        return;
    };
    if meta.is_pk {
        return;
    }
    let constraint = Constraint {
        column,
        collation: collation.unwrap_or_else(|| meta.collation.clone()),
        descending: false,
    };
    if op == BinaryOp::Eq {
        if !scan.eq.iter().any(|existing| existing.column == column) {
            scan.eq.push(constraint);
        }
    } else if !scan.ranges.iter().any(|existing| existing.column == column) {
        scan.ranges.push(constraint);
    }
}

/// Collects ORDER BY (or, when absent, GROUP BY) column constraints.
fn collect_order(select: &Select, scans: &mut [Scan]) {
    let terms: Vec<(&Expr, bool)> = if select.order_by.is_empty() {
        select.group_by.iter().map(|expr| (expr, false)).collect()
    } else {
        select
            .order_by
            .iter()
            .map(|term| (&term.expr, term.descending))
            .collect()
    };
    for (expr, descending) in terms {
        if matches!(expr, Expr::Collate { .. }) {
            continue;
        }
        if let Some((scan_index, column, collation)) = column_target(expr, scans) {
            let Some(scan) = scans.get_mut(scan_index) else {
                continue;
            };
            let Some(meta) = scan.columns.get(column) else {
                continue;
            };
            let collation = collation.unwrap_or_else(|| meta.collation.clone());
            if !scan.order.iter().any(|existing| existing.column == column) {
                scan.order.push(Constraint {
                    column,
                    collation,
                    descending,
                });
            }
        }
    }
}

/// Creates one candidate index if no compatible index exists.
#[allow(clippy::too_many_arguments)]
fn create_candidate(
    pager: &mut Pager,
    scan: &Scan,
    columns: &[Constraint],
    eq_count: usize,
    scan_order: usize,
    group: u8,
    range_order: usize,
    created: &mut Vec<Candidate>,
) -> rusty_sqlite::Result<()> {
    // Compatibility matches the equality prefix in any order, then the
    // remaining columns in order, like idxFindCompatible().
    if has_compatible_index(pager, &scan.table, columns, eq_count)? {
        return Ok(());
    }
    let definitions = render_columns(scan, columns, false);
    let exec_definitions = render_columns(scan, columns, true);
    let mut hash = 0u32;
    let mut collisions = 0usize;
    loop {
        for byte in definitions.bytes() {
            hash = hash.wrapping_add(hash.wrapping_shl(3).wrapping_add(u32::from(byte)));
        }
        let name = format!("{}_idx_{hash:08x}", scan.table);
        if !schema_has_object(pager, &name) {
            let table_requires_quotes = identifier_requires_quotes(&scan.table);
            let sql = if table_requires_quotes {
                format!(
                    "CREATE INDEX \"{}\" ON \"{}\"({definitions})",
                    name.replace('"', "\"\""),
                    scan.table.replace('"', "\"\"")
                )
            } else {
                format!("CREATE INDEX {name} ON {}({definitions})", scan.table)
            };
            let exec_sql = if table_requires_quotes {
                format!(
                    "CREATE INDEX \"{}\" ON \"{}\"({exec_definitions})",
                    name.replace('"', "\"\""),
                    scan.table.replace('"', "\"\"")
                )
            } else {
                format!("CREATE INDEX {name} ON {}({exec_definitions})", scan.table)
            };
            if executor::execute(pager, &exec_sql).is_ok() {
                created.push(Candidate {
                    name,
                    sql,
                    table: scan.table.clone(),
                    column_names: columns
                        .iter()
                        .filter_map(|constraint| {
                            scan.columns
                                .get(constraint.column)
                                .map(|column| column.name.clone())
                        })
                        .collect(),
                    columns: columns.iter().map(|constraint| constraint.column).collect(),
                    stat1: None,
                    scan_order,
                    group,
                    range_order,
                });
            }
            return Ok(());
        }
        collisions += 1;
        if collisions >= 10 {
            return Ok(());
        }
    }
}

/// Renders the column list of a candidate index. The displayed SQL matches
/// the expert's identifier quoting (double quotes are not used: `%Q` gives
/// single quotes); the statement actually executed uses normal double quotes
/// so the engine's parser accepts it.
fn render_columns(scan: &Scan, columns: &[Constraint], double_quotes: bool) -> String {
    let mut out = String::new();
    for (index, constraint) in columns.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        let Some(meta) = scan.columns.get(constraint.column) else {
            continue;
        };
        let quote = |name: &str| {
            if double_quotes {
                quote_identifier(name)
            } else {
                quote_expert_identifier(name)
            }
        };
        out.push_str(&quote(&meta.name));
        if !meta.collation.eq_ignore_ascii_case(&constraint.collation) {
            out.push_str(" COLLATE ");
            out.push_str(&quote(&constraint.collation));
        }
        if constraint.descending {
            out.push_str(" DESC");
        }
    }
    out
}

/// Computes the `sqlite_stat1` text for an index: the row count followed by
/// the average rows per distinct prefix for each key column.
fn compute_stat1(
    pager: &mut Pager,
    table: &str,
    columns: &[String],
) -> rusty_sqlite::Result<Option<String>> {
    if columns.is_empty() {
        return Ok(None);
    }
    let table = quote_identifier(table);
    let count_sql = format!("SELECT count(*) FROM {table}");
    let count = executor::execute(pager, &count_sql)?
        .rows
        .first()
        .map_or(0, |row| integer_at(row, 0));
    if count == 0 {
        return Ok(None);
    }
    let mut out = count.to_string();
    for len in 1..=columns.len() {
        let columns = columns[..len]
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT count(*) FROM (SELECT DISTINCT {columns} FROM {table})");
        let distinct = executor::execute(pager, &sql)?
            .rows
            .first()
            .map_or(0, |row| integer_at(row, 0));
        if distinct > 0 {
            let average = (count + distinct / 2) / distinct;
            let _ = write!(out, " {average}");
        }
    }
    Ok(Some(out))
}

/// True when an existing index already covers the columns as a prefix.
fn has_compatible_index(
    pager: &mut Pager,
    table: &str,
    columns: &[Constraint],
    eq_count: usize,
) -> rusty_sqlite::Result<bool> {
    let sql = format!("PRAGMA index_list({})", quote_identifier(table));
    let rows = executor::execute(pager, &sql)?.rows;
    for row in rows {
        let name = text_at(&row, 1);
        let sql = format!("PRAGMA index_xinfo({})", quote_identifier(&name));
        let info = executor::execute(pager, &sql)?.rows;
        let mut matched = vec![false; eq_count];
        let mut ok = true;
        for xrow in info {
            let seqno = usize::try_from(integer_at(&xrow, 0)).unwrap_or(usize::MAX);
            let cid = integer_at(&xrow, 1);
            let collation = text_at(&xrow, 4);
            if seqno < eq_count {
                let found = columns[..eq_count]
                    .iter()
                    .enumerate()
                    .position(|(index, column)| {
                        !matched[index]
                            && i64::try_from(column.column).ok() == Some(cid)
                            && column.collation.eq_ignore_ascii_case(&collation)
                    });
                if let Some(index) = found {
                    matched[index] = true;
                } else {
                    ok = false;
                    break;
                }
            } else if seqno < columns.len() {
                let column = &columns[seqno];
                if i64::try_from(column.column).ok() != Some(cid)
                    || !column.collation.eq_ignore_ascii_case(&collation)
                {
                    ok = false;
                    break;
                }
            }
        }
        if ok && matched.iter().all(|value| *value) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// True when a schema object (any type) has this name.
fn schema_has_object(pager: &mut Pager, name: &str) -> bool {
    let sql = format!(
        "SELECT count(*) FROM sqlite_schema WHERE name={} AND type in ('index','table','view')",
        quote_text(name)
    );
    executor::execute(pager, &sql)
        .ok()
        .and_then(|result| result.rows.into_iter().next())
        .and_then(|row| row.into_iter().next())
        .is_some_and(|value| matches!(value, Value::Integer(count) if count != 0))
}

/// Runs `EXPLAIN QUERY PLAN` and returns the detail lines.
fn explain(pager: &mut Pager, query: &str) -> rusty_sqlite::Result<Vec<String>> {
    let sql = format!("EXPLAIN QUERY PLAN {query}");
    let result = executor::execute(pager, &sql)?;
    Ok(result
        .rows
        .iter()
        .filter_map(|row| match row.last() {
            Some(Value::Text(detail)) => Some(detail.clone()),
            _ => None,
        })
        .filter(|detail| !detail.starts_with('-'))
        .collect())
}

/// SQLite reports a covering index when an index contains every column a
/// query reads; the engine is more conservative for `SELECT *`. Correct the
/// expert's plan text for the single-table case when the candidate covers all
/// needed columns.
fn fix_covering_plan(
    pager: &mut Pager,
    select: &Select,
    created: &[Candidate],
    plan: &mut [String],
) -> rusty_sqlite::Result<()> {
    if select.from.len() != 1 {
        return Ok(());
    }
    let Some(table_name) = select.from[0].table_name() else {
        return Ok(());
    };
    let Some(table_columns) = table_columns(pager, table_name)? else {
        return Ok(());
    };
    let Some(needed) = needed_columns(select, &table_columns) else {
        return Ok(());
    };
    for line in plan.iter_mut() {
        let Some(name) = used_index_name(line) else {
            continue;
        };
        let Some(candidate) = created.iter().find(|candidate| candidate.name == name) else {
            continue;
        };
        if !needed
            .iter()
            .all(|column| candidate.columns.contains(column))
        {
            continue;
        }
        let plain_pattern = format!(" USING INDEX {name}");
        let covering = format!(" USING COVERING INDEX {name}");
        if let Some(position) = line.find(&plain_pattern) {
            let after = position + plain_pattern.len();
            if line.len() == after || line[after..].starts_with(' ') {
                line.replace_range(position..after, &covering);
            }
        }
    }
    Ok(())
}

/// The table column indices a single-table SELECT reads, or `None` when the
/// expression is not understood.
fn needed_columns(select: &Select, columns: &[ColumnMeta]) -> Option<Vec<usize>> {
    let mut needed = Vec::new();
    let add_expr = |expr: &Expr, needed: &mut Vec<usize>| -> bool {
        let mut ok = true;
        visit_columns(expr, &mut |_table, name| {
            if !ok {
                return;
            }
            if name == "*" {
                for index in 0..columns.len() {
                    if !needed.contains(&index) {
                        needed.push(index);
                    }
                }
                return;
            }
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "rowid" | "_rowid_" | "oid"
            ) {
                return;
            }
            match columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))
            {
                Some(index) => {
                    if !needed.contains(&index) {
                        needed.push(index);
                    }
                }
                None => ok = false,
            }
        });
        ok
    };
    for item in &select.items {
        match item {
            rusty_sqlite::sql::ast::SelectItem::Wildcard(_) => {
                for index in 0..columns.len() {
                    if !needed.contains(&index) {
                        needed.push(index);
                    }
                }
            }
            rusty_sqlite::sql::ast::SelectItem::Expr { expr, .. } => {
                if !add_expr(expr, &mut needed) {
                    return None;
                }
            }
        }
    }
    if let Some(filter) = &select.filter
        && !add_expr(filter, &mut needed)
    {
        return None;
    }
    for expr in &select.group_by {
        if !add_expr(expr, &mut needed) {
            return None;
        }
    }
    if let Some(having) = &select.having
        && !add_expr(having, &mut needed)
    {
        return None;
    }
    for term in &select.order_by {
        if !add_expr(&term.expr, &mut needed) {
            return None;
        }
    }
    Some(needed)
}

/// Extracts an index name from an EXPLAIN QUERY PLAN detail line.
fn used_index_name(line: &str) -> Option<String> {
    let rest = if let Some(position) = line.find(" USING INDEX ") {
        &line[position + " USING INDEX ".len()..]
    } else {
        let position = line.find(" USING COVERING INDEX ")?;
        &line[position + " USING COVERING INDEX ".len()..]
    };
    let end = rest.find(" (").unwrap_or(rest.len());
    let name = rest[..end].trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

/// True when an identifier needs quoting.
fn identifier_requires_quotes(name: &str) -> bool {
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return true;
    }
    if matches!(
        lexer::tokenize(name),
        Ok(tokens) if matches!(tokens.first().map(|token| &token.kind), Some(TokenKind::Keyword(_)))
    ) {
        return true;
    }
    !name
        .chars()
        .all(|character| character == '_' || character.is_ascii_alphanumeric())
}

/// The expert's column identifier quoting: only quote when required, using
/// SQL single quotes like the reference's `%Q`.
fn quote_expert_identifier(name: &str) -> String {
    if identifier_requires_quotes(name) {
        format!("'{}'", name.replace('\'', "''"))
    } else {
        name.to_owned()
    }
}

/// Quotes an identifier for internal PRAGMA/query text.
fn quote_identifier(name: &str) -> String {
    if identifier_requires_quotes(name) {
        format!("\"{}\"", name.replace('"', "\"\""))
    } else {
        name.to_owned()
    }
}

fn quote_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn text_at(row: &[Value], index: usize) -> String {
    match row.get(index) {
        Some(Value::Text(text)) => text.clone(),
        Some(Value::Integer(number)) => number.to_string(),
        Some(Value::Real(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn integer_at(row: &[Value], index: usize) -> i64 {
    match row.get(index) {
        Some(Value::Integer(number)) => *number,
        Some(Value::Real(number)) => *number as i64,
        _ => 0,
    }
}
