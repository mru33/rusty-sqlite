//! The `bytecode()` table-valued function.
//!
//! SQLite's VDBE exposes its compiled program through this table. This
//! engine interprets the statement tree directly, so the table describes the
//! engine's execution plan with an opcode-shaped row per step.

use crate::ext::{
    Column, Constraint, ConstraintOp, Cursor, IndexInfo, Module, OrderBy, Table, TableSchema,
};
use crate::sql::{
    ast::{Expr, Literal, Select, SelectItem, Statement, TableSource},
    parser,
};
use crate::storage::record::Value;

use super::{Error, Result};

/// The `bytecode()` module.
pub struct Bytecode;

/// One `bytecode()` table instance.
pub struct BytecodeTable {
    schema: TableSchema,
}

/// One pseudo-opcode row.
struct OpcodeRow {
    addr: i64,
    opcode: String,
    p1: i64,
    p2: i64,
    p3: i64,
    p4: Option<String>,
    p5: i64,
    comment: Option<String>,
    subprog: Option<String>,
    nexec: i64,
    ncycle: i64,
}

/// Cursor over a statement's opcode-like plan rows.
pub struct BytecodeCursor {
    sql: String,
    rows: Vec<OpcodeRow>,
    position: usize,
}

fn bytecode_schema() -> TableSchema {
    TableSchema::new(vec![
        Column::new("addr", "INT"),
        Column::new("opcode", "TEXT"),
        Column::new("p1", "INT"),
        Column::new("p2", "INT"),
        Column::new("p3", "INT"),
        Column::new("p4", "TEXT"),
        Column::new("p5", "INT"),
        Column::new("comment", "TEXT"),
        Column::new("subprog", "TEXT"),
        Column::new("nexec", "INT"),
        Column::new("ncycle", "INT"),
        Column::hidden("stmt", ""),
    ])
}

const STMT_COLUMN: usize = 11;
const SUBPROG_COLUMN: usize = 8;

impl Module for Bytecode {
    fn name(&self) -> &'static str {
        "bytecode"
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn eponymous_only(&self) -> bool {
        true
    }

    fn connect(&self, _args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(BytecodeTable {
            schema: bytecode_schema(),
        }))
    }
}

impl Table for BytecodeTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: 100.0,
            estimated_rows: 100,
            ..IndexInfo::default()
        };
        let mut has_stmt = false;
        for (position, constraint) in constraints.iter().enumerate() {
            if !constraint.usable {
                continue;
            }
            if constraint.column == STMT_COLUMN && constraint.op == ConstraintOp::Eq && !has_stmt {
                info.used.push(position);
                info.omit.push(position);
                has_stmt = true;
            } else if constraint.column == SUBPROG_COLUMN && constraint.op == ConstraintOp::IsNull {
                info.omit.push(position);
            }
        }
        if !has_stmt {
            return Err(Error::Message("no query solution".to_owned()));
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(BytecodeCursor {
            sql: String::new(),
            rows: Vec::new(),
            position: 0,
        }))
    }
}

impl Cursor for BytecodeCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.rows.clear();
        self.position = 0;
        self.sql.clear();
        let Some(Value::Text(sql)) = args.first() else {
            return Err(Error::Message(
                "argument to bytecode() is not a valid SQL statement".to_owned(),
            ));
        };
        self.sql.clone_from(sql);
        let parsed =
            parser::Statements::new(sql).and_then(|mut statements| statements.next_statement());
        let Ok(Some(statement)) = parsed else {
            return Err(Error::Message(
                "argument to bytecode() is not a valid SQL statement".to_owned(),
            ));
        };
        self.rows = plan_ops(&statement);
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
        Ok(match column {
            0 => Value::Integer(row.addr),
            1 => Value::Text(row.opcode.clone()),
            2 => Value::Integer(row.p1),
            3 => Value::Integer(row.p2),
            4 => Value::Integer(row.p3),
            5 => row
                .p4
                .as_ref()
                .map_or(Value::Null, |text| Value::Text(text.clone())),
            6 => Value::Integer(row.p5),
            7 => row
                .comment
                .as_ref()
                .map_or(Value::Null, |text| Value::Text(text.clone())),
            8 => row
                .subprog
                .as_ref()
                .map_or(Value::Null, |text| Value::Text(text.clone())),
            9 => Value::Integer(row.nexec),
            10 => Value::Integer(row.ncycle),
            _ => Value::Text(self.sql.clone()),
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.position as i64 + 1)
    }
}

/// One opcode-shaped step before addresses are assigned.
struct Step {
    opcode: &'static str,
    p1: i64,
    p2: i64,
    p3: i64,
    p4: Option<String>,
    p5: i64,
    comment: Option<String>,
}

impl Step {
    fn new(opcode: &'static str) -> Self {
        Self {
            opcode,
            p1: 0,
            p2: 0,
            p3: 0,
            p4: None,
            p5: 0,
            comment: None,
        }
    }

    fn p1(mut self, value: i64) -> Self {
        self.p1 = value;
        self
    }

    fn p2(mut self, value: i64) -> Self {
        self.p2 = value;
        self
    }

    fn p4(mut self, value: String) -> Self {
        self.p4 = Some(value);
        self
    }

    fn comment(mut self, value: String) -> Self {
        self.comment = Some(value);
        self
    }
}

/// Describes a statement as an opcode-shaped plan.
#[allow(clippy::too_many_lines)]
fn plan_ops(statement: &Statement) -> Vec<OpcodeRow> {
    let mut steps = Vec::new();
    match statement {
        Statement::Select(select) => {
            if let Some(constant) = constant_select_steps(select) {
                steps = constant;
            } else {
                select_steps(select, &mut steps);
            }
        }
        Statement::Compound(compound) => {
            if let Some(first) = compound.parts.first() {
                select_steps(first, &mut steps);
            }
        }
        Statement::Insert(insert) => {
            steps.push(Step::new("OpenWrite").p4(insert.table.clone()));
            steps.push(Step::new("Insert").p4(insert.table.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::Update(update) => {
            steps.push(Step::new("OpenWrite").p4(update.table.clone()));
            steps.push(Step::new("Update").p4(update.table.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::Delete(delete) => {
            steps.push(Step::new("OpenWrite").p4(delete.table.clone()));
            steps.push(Step::new("Delete").p4(delete.table.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::CreateTable(create) => {
            steps.push(Step::new("CreateBtree").p4(create.name.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::CreateVirtualTable(create) => {
            steps.push(Step::new("CreateBtree").p4(create.name.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::CreateIndex(create) => {
            steps.push(Step::new("CreateBtree").p4(create.name.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::CreateView(create) => {
            steps.push(Step::new("CreateBtree").p4(create.name.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::CreateTrigger(create) => {
            steps.push(Step::new("CreateBtree").p4(create.name.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::DropTable(drop) => {
            steps.push(Step::new("Destroy").p4(drop.name.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::DropIndex(drop) => {
            steps.push(Step::new("Destroy").p4(drop.name.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::DropView(drop) => {
            steps.push(Step::new("Destroy").p4(drop.name.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::DropTrigger(drop) => {
            steps.push(Step::new("Destroy").p4(drop.name.clone()));
            steps.push(Step::new("Halt"));
        }
        Statement::Begin(_)
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::Release(_)
        | Statement::RollbackTo(_) => {
            steps.push(Step::new("Transaction"));
            steps.push(Step::new("Halt"));
        }
        Statement::Pragma(_) => {
            steps.push(Step::new("Init"));
            steps.push(Step::new("ResultRow").p1(1).p2(1));
            steps.push(Step::new("Halt"));
        }
        Statement::Explain { .. } => {
            steps.push(Step::new("Explain"));
            steps.push(Step::new("Halt"));
        }
        _ => {
            steps.push(Step::new("Init"));
            steps.push(Step::new("Halt"));
        }
    }
    if steps.is_empty() {
        steps.push(Step::new("Init"));
        steps.push(Step::new("Halt"));
    }
    let last = steps.len() as i64 - 1;
    steps
        .into_iter()
        .enumerate()
        .map(|(addr, step)| {
            let is_init = step.opcode == "Init";
            OpcodeRow {
                addr: addr as i64,
                opcode: step.opcode.to_owned(),
                p1: step.p1,
                p2: if is_init && step.p2 == 0 {
                    last
                } else {
                    step.p2
                },
                p3: step.p3,
                p4: step.p4,
                p5: step.p5,
                comment: if is_init {
                    Some(format!("Start at {last}"))
                } else {
                    step.comment
                },
                subprog: None,
                nexec: 0,
                ncycle: 0,
            }
        })
        .collect()
}

/// Emits SQLite's opcode sequence for a SELECT made only of literals.
fn constant_select_steps(select: &Select) -> Option<Vec<Step>> {
    if select.with.is_some()
        || select.distinct
        || !select.from.is_empty()
        || select.filter.is_some()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
    {
        return None;
    }
    let expressions: Vec<&Expr> = if let Some(values) = &select.values {
        let row = values.first()?;
        if values.len() != 1 {
            return None;
        }
        row.iter().collect()
    } else {
        let mut out = Vec::new();
        for item in &select.items {
            let SelectItem::Expr { expr, .. } = item else {
                return None;
            };
            out.push(expr);
        }
        out
    };
    if expressions.is_empty() {
        return None;
    }
    let width = expressions.len() as i64;
    let mut steps = vec![Step::new("Init")];
    for (index, expr) in expressions.iter().enumerate() {
        let register = index as i64 + 1;
        match expr {
            Expr::Literal(Literal::Integer(value)) => {
                steps.push(
                    Step::new("Integer")
                        .p1(*value)
                        .p2(register)
                        .comment(format!("r[{register}]={value}")),
                );
            }
            Expr::Literal(Literal::Real(value)) => {
                steps.push(
                    Step::new("Real")
                        .p2(register)
                        .comment(format!("r[{register}]={value}")),
                );
            }
            Expr::Literal(Literal::Null) => {
                steps.push(
                    Step::new("Null")
                        .p2(register)
                        .comment(format!("r[{register}]=NULL")),
                );
            }
            Expr::Literal(Literal::Text(text)) => {
                steps.push(
                    Step::new("String8")
                        .p2(register)
                        .p4(text.clone())
                        .comment(format!("r[{register}]={}", quote_text(text))),
                );
            }
            _ => return None,
        }
    }
    let output = if width == 1 {
        "output=r[1]".to_owned()
    } else {
        format!("output=r[1..{width}]")
    };
    steps.push(Step::new("ResultRow").p1(1).p2(width).comment(output));
    steps.push(Step::new("Halt"));
    steps.push(Step::new("Goto").p2(1));
    Some(steps)
}

fn quote_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn select_steps(select: &Select, steps: &mut Vec<Step>) {
    steps.push(Step::new("Init"));
    for table_ref in &select.from {
        match &table_ref.source {
            TableSource::Table(name) => {
                steps.push(
                    Step::new("OpenRead")
                        .p4(name.clone())
                        .comment(format!("SCAN {name}")),
                );
                steps.push(Step::new("Rewind").p4(name.clone()));
            }
            TableSource::Join(tables) => {
                for table in tables {
                    if let TableSource::Table(name) = &table.source {
                        steps.push(
                            Step::new("OpenRead")
                                .p4(name.clone())
                                .comment(format!("SCAN {name}")),
                        );
                    }
                }
            }
            _ => {
                steps.push(Step::new("Materialize"));
            }
        }
    }
    let width = select.items.len() as i64;
    if width > 0 {
        steps.push(
            Step::new("ResultRow")
                .p1(width)
                .p2(width)
                .comment(format!("output={width} columns")),
        );
    }
    steps.push(Step::new("Halt"));
}
