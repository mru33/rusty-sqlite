//! The `sqlite_stmt` virtual table and the per-thread statement registry
//! that feeds it.
//!
//! The engine executes statements directly instead of keeping prepared
//! statements alive, so the registry records the statement currently being
//! executed. A query against `sqlite_stmt` therefore reports itself, matching
//! the row SQLite reports for the statement that is running.

use std::cell::RefCell;

use crate::ext::{Column, Constraint, Cursor, IndexInfo, Module, OrderBy, Table, TableSchema};
use crate::storage::record::Value;

use super::Result;

/// One statement currently executing on this thread.
#[derive(Debug, Clone)]
pub(in crate::exec) struct ActiveStatement {
    /// Original SQL text.
    pub sql: String,
    /// Number of result columns.
    pub ncol: i64,
    /// Whether the statement is read-only.
    pub readonly: bool,
}

thread_local! {
    static ACTIVE: RefCell<Vec<ActiveStatement>> = const { RefCell::new(Vec::new()) };
}

/// Pops the statement pushed when it was created.
pub(in crate::exec) struct StatementGuard;

impl Drop for StatementGuard {
    fn drop(&mut self) {
        ACTIVE.with(|active| {
            active.borrow_mut().pop();
        });
    }
}

/// Records `statement` as executing until the guard is dropped.
pub(in crate::exec) fn enter_statement(statement: ActiveStatement) -> StatementGuard {
    ACTIVE.with(|active| active.borrow_mut().push(statement));
    StatementGuard
}

/// The statements currently executing, outermost first.
pub(in crate::exec) fn active_statements() -> Vec<ActiveStatement> {
    ACTIVE.with(|active| active.borrow().clone())
}

/// The `sqlite_stmt` module.
pub struct SqliteStmt;

/// One `sqlite_stmt` table instance.
pub struct SqliteStmtTable {
    schema: TableSchema,
}

/// One row of `sqlite_stmt`.
struct StmtRow {
    rowid: i64,
    sql: String,
    columns: [i64; 10],
}

/// Cursor over the active statements.
pub struct SqliteStmtCursor {
    rows: Vec<StmtRow>,
    position: usize,
}

fn stmt_schema() -> TableSchema {
    TableSchema::new(vec![
        Column::new("sql", ""),
        Column::new("ncol", ""),
        Column::new("ro", ""),
        Column::new("busy", ""),
        Column::new("nscan", ""),
        Column::new("nsort", ""),
        Column::new("naidx", ""),
        Column::new("nstep", ""),
        Column::new("reprep", ""),
        Column::new("run", ""),
        Column::new("mem", ""),
    ])
}

impl Module for SqliteStmt {
    fn name(&self) -> &'static str {
        "sqlite_stmt"
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn eponymous_only(&self) -> bool {
        true
    }

    fn connect(&self, _args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(SqliteStmtTable {
            schema: stmt_schema(),
        }))
    }
}

impl Table for SqliteStmtTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        _constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        Ok(IndexInfo {
            estimated_cost: 500.0,
            estimated_rows: 500,
            ..IndexInfo::default()
        })
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(SqliteStmtCursor {
            rows: Vec::new(),
            position: 0,
        }))
    }
}

impl Cursor for SqliteStmtCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, _args: &[Value]) -> Result<()> {
        self.rows.clear();
        for (index, statement) in active_statements().into_iter().enumerate() {
            // SQLite reports ncol, ro, busy, the statement status counters
            // and memory used. This engine runs the statement directly, so
            // the current statement is busy and has run once; counters that
            // have no equivalent stay zero.
            let mem = statement.sql.len() as i64 + 1;
            self.rows.push(StmtRow {
                rowid: index as i64 + 1,
                sql: statement.sql,
                columns: [
                    statement.ncol,
                    i64::from(statement.readonly),
                    1,
                    0,
                    0,
                    0,
                    0,
                    0,
                    1,
                    mem,
                ],
            });
        }
        self.position = 0;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.rows.len()
    }

    fn column(&mut self, column: usize) -> Result<Value> {
        let Some(row) = self.rows.get(self.position) else {
            return Ok(Value::Null);
        };
        if column == 0 {
            return Ok(Value::Text(row.sql.clone()));
        }
        Ok(row
            .columns
            .get(column - 1)
            .copied()
            .map_or(Value::Null, Value::Integer))
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.rows.get(self.position).map_or(0, |row| row.rowid))
    }
}
