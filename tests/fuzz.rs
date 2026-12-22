//! Deterministic, dependency-free fuzz/stress suite.
//!
//! Two properties are checked:
//!
//! 1. A random SQL program built from a fixed grammar never panics, never
//!    corrupts the database (`PRAGMA integrity_check` stays `ok`) and leaves
//!    the simple modelled tables matching an in-memory model.
//! 2. The parser only ever returns `Ok` or `Err` for arbitrary token soup.
//!
//! Every random choice comes from a seeded xorshift64, so a failure prints
//! the seed and the exact statement list that reproduces it.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::{Path, PathBuf},
};

use rusty_sqlite::{
    Result,
    exec::executor::{self, QueryResult},
    sql::parser,
    storage::{pager::Pager, record::Value},
};

/// Database programs to run. Each seed is an independent, reproducible run.
const PROGRAM_SEEDS: &[u64] = &[0x5eed_0001, 0x5eed_0002, 0x5eed_0003];
/// Statements per program, counted across transaction blocks.
const STATEMENTS_PER_PROGRAM: usize = 300;
/// Reopen the database and verify it after this many statements.
const CHECKPOINT_EVERY: usize = 25;

/// Parser seeds for the token-soup fuzzing.
const PARSER_SEEDS: &[u64] = &[0x0bad_c0de, 0x1234_5678];
/// Token-soup inputs per parser seed.
const SOUPS_PER_SEED: usize = 2_000;

const COLUMN_TYPES: &[&str] = &[
    "INTEGER",
    "TEXT",
    "REAL",
    "BLOB",
    "NUMERIC",
    "INT",
    "VARCHAR(8)",
    "",
];

const TEXT_VALUES: &[&str] = &["a", "b", "hello", "x y", "", "it's", "z"];

const SQL_FRAGMENTS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "GROUP",
    "BY",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "JOIN",
    "LEFT",
    "INNER",
    "ON",
    "CREATE",
    "TABLE",
    "INDEX",
    "VIEW",
    "TRIGGER",
    "INSERT",
    "OR",
    "IGNORE",
    "REPLACE",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "DROP",
    "IF",
    "EXISTS",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "RELEASE",
    "TO",
    "WITH",
    "AS",
    "UNION",
    "ALL",
    "DISTINCT",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "PRAGMA",
    "PRIMARY",
    "KEY",
    "UNIQUE",
    "NOT",
    "NULL",
    "DEFAULT",
    "CHECK",
    "INTEGER",
    "TEXT",
    "REAL",
    "WITHOUT",
    "ROWID",
    "AFTER",
    "BEFORE",
    "FOR",
    "EACH",
    "RAISE",
    "AND",
    "IS",
    "IN",
    "BETWEEN",
    "LIKE",
    "CAST",
    "OVER",
    "PARTITION",
    "HAVING",
    "DESC",
    "ASC",
    "(",
    ")",
    ",",
    ";",
    "'",
    "\"",
    "*",
    "+",
    "-",
    "/",
    "%",
    "=",
    "<",
    ">",
    "<=",
    ">=",
    "<>",
    "||",
    ".",
    "?",
    ":",
    "[",
    "]",
    "{",
    "}",
    "`",
    "--",
    "/*",
    "*/",
    "x'",
    "1",
    "42",
    "3.14",
    "1e9",
    "0x10",
    "'abc'",
    "'it''s'",
    "\"id\"",
    "t",
    "t1",
    " ",
    "\n",
    "\t",
    "SELECT * FROM",
    "CREATE TABLE t(",
    "VALUES(1,",
    "é",
    "日本",
    "\u{0}",
];

/// A small xorshift64 PRNG: deterministic and dependency-free.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // xorshift64 is degenerate for a zero state.
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut state = self.0;
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        self.0 = state;
        state
    }

    /// A number in `0..n` (`n` must be non-zero).
    fn below(&mut self, n: usize) -> usize {
        let span = u64::try_from(n).unwrap();
        usize::try_from(self.next_u64() % span).unwrap()
    }

    /// True with probability `1 / one_in`.
    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    /// A number in `low..high`.
    fn range_i64(&mut self, low: i64, high: i64) -> i64 {
        let span = u64::try_from(high - low).unwrap();
        low + i64::try_from(self.next_u64() % span).unwrap()
    }

    fn byte(&mut self) -> u8 {
        u8::try_from(self.next_u64() % 256).unwrap()
    }
}

/// A stress table: exercised by arbitrary SQL but not part of the model.
struct StressTable {
    name: String,
    columns: Vec<String>,
    rowid: bool,
}

/// One stateful run: the pager, the modelled tables and the statement log.
struct Fuzzer {
    seed: u64,
    rng: Rng,
    db: PathBuf,
    pager: Option<Pager>,
    /// Simple one-column tables mirrored in memory.
    model: BTreeMap<String, Vec<Cell>>,
    stress: Vec<StressTable>,
    views: Vec<String>,
    indexes: Vec<String>,
    counter: u32,
    since_checkpoint: usize,
    log: Vec<String>,
}

impl Fuzzer {
    fn new(seed: u64, db: &Path) -> Self {
        let pager = Pager::open_or_create(db).expect("failed to create the fuzz database");
        Self {
            seed,
            rng: Rng::new(seed),
            db: db.to_path_buf(),
            pager: Some(pager),
            model: BTreeMap::new(),
            stress: Vec::new(),
            views: Vec::new(),
            indexes: Vec::new(),
            counter: 0,
            since_checkpoint: 0,
            log: Vec::new(),
        }
    }

    fn run(&mut self, statements: usize) {
        let mut executed = 0;
        while executed < statements {
            self.close_open_transaction();
            if self.since_checkpoint >= CHECKPOINT_EVERY {
                self.checkpoint();
                self.since_checkpoint = 0;
            }
            let before = self.log.len();
            if self.rng.chance(5) {
                self.run_transaction();
            } else {
                self.run_autocommit();
            }
            let delta = self.log.len() - before;
            executed += delta;
            self.since_checkpoint += delta;
        }
        self.close_open_transaction();
        self.checkpoint();
    }

    /// Executes `sql`, records it in the reproduction log and returns the
    /// engine's result. Errors are expected and acceptable: only panics are
    /// failures.
    fn execute_logged(&mut self, sql: &str) -> Result<QueryResult> {
        self.log.push(sql.to_owned());
        let pager = self.pager.as_mut().expect("the pager is open");
        executor::execute(pager, sql)
    }

    /// Rolls back a transaction a previous statement left open, so a
    /// checkpoint never silently discards uncommitted work.
    fn close_open_transaction(&mut self) {
        for _ in 0..2 {
            let open = self.pager.as_ref().is_some_and(Pager::in_transaction);
            if !open {
                break;
            }
            let _ = self.execute_logged("ROLLBACK");
        }
    }

    /// Reopens the database from disk and verifies it.
    fn checkpoint(&mut self) {
        self.pager = None;
        let reopened = Pager::open_rw(&self.db).expect("failed to reopen the fuzz database");
        self.pager = Some(reopened);

        let result = self
            .execute_logged("PRAGMA integrity_check")
            .expect("integrity_check itself failed");
        let healthy = result.rows.len() == 1
            && matches!(result.rows[0].as_slice(), [Value::Text(text)] if text == "ok");
        assert!(
            healthy,
            "integrity_check failed for seed {:#x}: {:?}\nstatements:\n{}",
            self.seed,
            result.rows,
            self.log.join("\n"),
        );

        self.check_model();
    }

    /// Compares each modelled table against the engine's rows.
    fn check_model(&mut self) {
        let names: Vec<String> = self.model.keys().cloned().collect();
        for name in names {
            let result = self
                .execute_logged(&format!("SELECT a FROM {name}"))
                .expect("select from a modelled table failed");
            let mut actual = Vec::with_capacity(result.rows.len());
            for row in &result.rows {
                match row.as_slice() {
                    [value] => actual.push(model_value(value).unwrap_or_else(|| {
                        panic!(
                            "modelled table {name} returned an unexpected value {value:?} \
                             for seed {:#x}\nstatements:\n{}",
                            self.seed,
                            self.log.join("\n"),
                        )
                    })),
                    other => panic!(
                        "modelled table {name} returned a row {other:?} with the wrong width \
                         for seed {:#x}\nstatements:\n{}",
                        self.seed,
                        self.log.join("\n"),
                    ),
                }
            }
            actual.sort_unstable();
            let mut expected = self.model.get(&name).cloned().unwrap_or_default();
            expected.sort_unstable();
            assert_eq!(
                actual,
                expected,
                "model mismatch for {name} on seed {:#x}\nstatements:\n{}",
                self.seed,
                self.log.join("\n"),
            );
        }
    }

    fn next_name(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}{}", self.counter)
    }

    fn literal(&mut self) -> String {
        match self.rng.below(6) {
            0 => self.rng.range_i64(-10, 10).to_string(),
            1 => format!("{}.5", self.rng.range_i64(-3, 3)),
            2 => {
                let text = *self.rng.pick(TEXT_VALUES);
                format!("'{}'", text.replace('\'', "''"))
            }
            3 => "NULL".to_owned(),
            4 => self.rng.range_i64(0, 100).to_string(),
            _ => format!("-{}", self.rng.range_i64(1, 9)),
        }
    }

    fn where_clause(&mut self, columns: &[String]) -> String {
        if columns.is_empty() {
            return "1".to_owned();
        }
        let column = self.rng.pick(columns).clone();
        match self.rng.below(8) {
            0 => format!("{column} = {}", self.literal()),
            1 => format!("{column} <> {}", self.literal()),
            2 => format!("{column} IS NULL"),
            3 => format!("{column} IS NOT NULL"),
            4 => format!("{column} BETWEEN {} AND {}", self.literal(), self.literal()),
            5 => format!("{column} IN ({}, {})", self.literal(), self.literal()),
            6 => {
                let other = self.rng.pick(columns).clone();
                format!(
                    "({column} = {} OR {other} < {})",
                    self.literal(),
                    self.literal()
                )
            }
            _ => format!("NOT ({column} = {})", self.literal()),
        }
    }

    fn pick_stress(&mut self) -> (String, Vec<String>, bool) {
        let len = self.stress.len();
        let index = self.rng.below(len);
        let table = &self.stress[index];
        (table.name.clone(), table.columns.clone(), table.rowid)
    }

    fn run_autocommit(&mut self) {
        match self.rng.below(12) {
            0 => self.create_stress_table(),
            1 | 2 => self.insert_stress(),
            3 => self.update_stress(),
            4 => self.delete_stress(),
            5 | 6 => self.select_stress(),
            7 => self.create_index(),
            8 => self.create_view(),
            9 => self.create_trigger(),
            10 => self.drop_something(),
            _ => {
                if self.model.is_empty() {
                    self.create_modelled_table();
                } else {
                    self.modelled_op();
                }
            }
        }
    }

    fn run_transaction(&mut self) {
        let _ = self.execute_logged("BEGIN");
        let count = 1 + self.rng.below(6);
        for _ in 0..count {
            match self.rng.below(4) {
                0 => self.insert_stress(),
                1 => self.update_stress(),
                2 => self.delete_stress(),
                _ => self.select_stress(),
            }
        }
        if self.rng.bool() {
            if self.execute_logged("COMMIT").is_err() {
                let _ = self.execute_logged("ROLLBACK");
            }
        } else {
            let _ = self.execute_logged("ROLLBACK");
        }
    }

    fn create_stress_table(&mut self) {
        let name = self.next_name("t");
        let column_count = 1 + self.rng.below(4);
        let mut columns = Vec::with_capacity(column_count);
        let mut definitions = Vec::new();
        let mut has_primary_key = false;
        for index in 0..column_count {
            let column = format!("c{index}");
            let type_name = *self.rng.pick(COLUMN_TYPES);
            let mut definition = format!("{column} {type_name}");
            if self.rng.chance(6) && !has_primary_key {
                definition.push_str(" PRIMARY KEY");
                has_primary_key = true;
            } else if self.rng.chance(6) {
                definition.push_str(" UNIQUE");
            }
            if self.rng.chance(5) {
                definition.push_str(" NOT NULL");
            }
            if self.rng.chance(6) {
                let default = self.literal();
                write!(definition, " DEFAULT {default}").unwrap();
            }
            if self.rng.chance(8) {
                write!(
                    definition,
                    " CHECK ({column} IS NOT NULL OR {column} IS NULL)"
                )
                .unwrap();
            }
            columns.push(column);
            definitions.push(definition);
        }
        if !has_primary_key && self.rng.chance(3) {
            let first = self.rng.pick(&columns).clone();
            let second = self.rng.pick(&columns).clone();
            definitions.push(format!("PRIMARY KEY ({first}, {second})"));
            has_primary_key = true;
        } else if self.rng.chance(4) {
            let column = self.rng.pick(&columns).clone();
            definitions.push(format!("UNIQUE ({column})"));
        }
        let without_rowid = has_primary_key && self.rng.chance(4);
        let mut sql = format!("CREATE TABLE {name} ({})", definitions.join(", "));
        if without_rowid {
            sql.push_str(" WITHOUT ROWID");
        }
        if self.execute_logged(&sql).is_ok() {
            self.stress.push(StressTable {
                name,
                columns,
                rowid: !without_rowid,
            });
        }
    }

    fn create_modelled_table(&mut self) {
        let name = self.next_name("m");
        let sql = format!("CREATE TABLE {name} (a INTEGER)");
        if self.execute_logged(&sql).is_ok() {
            self.model.insert(name, Vec::new());
        }
    }

    fn modelled_op(&mut self) {
        let index = self.rng.below(self.model.len());
        let name = self.model.keys().nth(index).unwrap().clone();
        match self.rng.below(3) {
            0 => {
                let count = 1 + self.rng.below(3);
                let values: Vec<Cell> = (0..count)
                    .map(|_| {
                        if self.rng.chance(5) {
                            Cell::Null
                        } else {
                            Cell::Int(self.rng.range_i64(-5, 10))
                        }
                    })
                    .collect();
                let tuples: Vec<String> = values.iter().map(|value| value.to_literal()).collect();
                let sql = format!("INSERT INTO {name} VALUES ({})", tuples.join("), ("));
                if self.execute_logged(&sql).is_ok() {
                    self.model.get_mut(&name).unwrap().extend(values);
                }
            }
            1 => {
                let value = if self.rng.chance(4) {
                    Cell::Null
                } else {
                    Cell::Int(self.rng.range_i64(-5, 10))
                };
                let literal = value.to_literal();
                let sql = format!("UPDATE {name} SET a = {literal}");
                if self.execute_logged(&sql).is_ok() {
                    self.model.get_mut(&name).unwrap().fill(value);
                }
            }
            _ => {
                let sql = format!("DELETE FROM {name}");
                if self.execute_logged(&sql).is_ok() {
                    self.model.get_mut(&name).unwrap().clear();
                }
            }
        }
    }

    fn insert_stress(&mut self) {
        if self.stress.is_empty() {
            self.create_stress_table();
            return;
        }
        let (name, columns, rowid) = self.pick_stress();
        let rows = 1 + self.rng.below(3);
        let mut tuples = Vec::with_capacity(rows);
        for _ in 0..rows {
            let values: Vec<String> = (0..columns.len()).map(|_| self.literal()).collect();
            tuples.push(format!("({})", values.join(", ")));
        }
        let sql = match self.rng.below(5) {
            0 => format!("INSERT INTO {name} VALUES {}", tuples.join(", ")),
            1 => {
                let mut chosen = columns.clone();
                if chosen.len() > 1 && self.rng.bool() {
                    chosen.pop();
                }
                let values: Vec<String> = (0..chosen.len()).map(|_| self.literal()).collect();
                format!(
                    "INSERT INTO {name} ({}) VALUES ({})",
                    chosen.join(", "),
                    values.join(", ")
                )
            }
            2 if rowid => {
                let rid = if self.rng.bool() {
                    "NULL".to_owned()
                } else {
                    self.rng.range_i64(1, 1000).to_string()
                };
                let values: Vec<String> = (0..columns.len()).map(|_| self.literal()).collect();
                format!(
                    "INSERT INTO {name} (rowid, {}) VALUES ({rid}, {})",
                    columns.join(", "),
                    values.join(", ")
                )
            }
            3 => format!("INSERT OR IGNORE INTO {name} VALUES {}", tuples.join(", ")),
            _ => format!("INSERT OR REPLACE INTO {name} VALUES {}", tuples.join(", ")),
        };
        let _ = self.execute_logged(&sql);
    }

    fn update_stress(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let (name, columns, _) = self.pick_stress();
        let target = self.rng.pick(&columns).clone();
        let expression = match self.rng.below(4) {
            0 => self.literal(),
            1 => format!("{target} + 1"),
            2 => "NULL".to_owned(),
            _ => format!("{target} || 'x'"),
        };
        let filter = if self.rng.chance(3) {
            String::new()
        } else {
            format!(" WHERE {}", self.where_clause(&columns))
        };
        let sql = format!("UPDATE {name} SET {target} = {expression}{filter}");
        let _ = self.execute_logged(&sql);
    }

    fn delete_stress(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let (name, columns, _) = self.pick_stress();
        let sql = if self.rng.chance(4) {
            format!("DELETE FROM {name}")
        } else {
            format!("DELETE FROM {name} WHERE {}", self.where_clause(&columns))
        };
        let _ = self.execute_logged(&sql);
    }

    fn select_stress(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let (name, columns, _) = self.pick_stress();
        let column = self.rng.pick(&columns).clone();
        let sql = match self.rng.below(10) {
            0 => {
                let limit = self.rng.below(5) + 1;
                let filter = self.where_clause(&columns);
                format!("SELECT * FROM {name} WHERE {filter} ORDER BY {column} LIMIT {limit}")
            }
            1 => format!(
                "SELECT count(*), {column} FROM {name} GROUP BY {column} HAVING count(*) >= 0"
            ),
            2 => {
                let (other, other_columns, _) = self.pick_stress();
                let other_column = self.rng.pick(&other_columns).clone();
                format!(
                    "SELECT a.{column}, b.{other_column} FROM {name} AS a \
                     JOIN {other} AS b ON a.{column} = b.{other_column} LIMIT 5"
                )
            }
            3 => {
                let (other, _, _) = self.pick_stress();
                format!(
                    "SELECT {column} FROM {name} \
                     WHERE {column} IN (SELECT {column} FROM {other}) LIMIT 5"
                )
            }
            4 => format!("WITH cte AS (SELECT {column} FROM {name}) SELECT * FROM cte LIMIT 3"),
            5 => format!("SELECT DISTINCT {column} FROM {name} ORDER BY {column} DESC"),
            6 => {
                let (other, _, _) = self.pick_stress();
                format!("SELECT {column} FROM {name} UNION SELECT {column} FROM {other} LIMIT 5")
            }
            7 => format!("SELECT (SELECT max({column}) FROM {name}) AS m LIMIT 2"),
            8 => {
                if self.views.is_empty() {
                    format!("SELECT * FROM {name} LIMIT 3")
                } else {
                    let views = self.views.clone();
                    let view = self.rng.pick(&views).clone();
                    format!("SELECT * FROM {view} LIMIT 3")
                }
            }
            _ => format!("SELECT * FROM {name} ORDER BY {column} DESC LIMIT 2 OFFSET 1"),
        };
        let _ = self.execute_logged(&sql);
    }

    fn create_index(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let (name, columns, _) = self.pick_stress();
        let column = self.rng.pick(&columns).clone();
        let index = self.next_name("i");
        let unique = if self.rng.chance(4) { "UNIQUE " } else { "" };
        let sql = format!("CREATE {unique}INDEX {index} ON {name} ({column})");
        if self.execute_logged(&sql).is_ok() {
            self.indexes.push(index);
        }
    }

    fn create_view(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let (name, columns, _) = self.pick_stress();
        let view = self.next_name("v");
        let filter = self.where_clause(&columns);
        let sql = format!("CREATE VIEW {view} AS SELECT * FROM {name} WHERE {filter}");
        if self.execute_logged(&sql).is_ok() {
            self.views.push(view);
        }
    }

    fn create_trigger(&mut self) {
        let candidates: Vec<usize> = self
            .stress
            .iter()
            .enumerate()
            .filter(|(_, table)| table.rowid && table.columns.len() >= 2)
            .map(|(index, _)| index)
            .collect();
        if candidates.is_empty() {
            return;
        }
        let index = *self.rng.pick(&candidates);
        let (name, columns) = {
            let table = &self.stress[index];
            (table.name.clone(), table.columns.clone())
        };
        let trigger = self.next_name("g");
        let target = columns[1].clone();
        let sql = format!(
            "CREATE TRIGGER {trigger} AFTER INSERT ON {name} BEGIN \
             UPDATE {name} SET {target} = {target} + 1 WHERE rowid = NEW.rowid; END"
        );
        let _ = self.execute_logged(&sql);
    }

    fn drop_something(&mut self) {
        match self.rng.below(4) {
            0 if !self.stress.is_empty() => {
                let index = self.rng.below(self.stress.len());
                let name = self.stress[index].name.clone();
                if self
                    .execute_logged(&format!("DROP TABLE IF EXISTS {name}"))
                    .is_ok()
                {
                    self.stress.remove(index);
                }
            }
            1 if !self.indexes.is_empty() => {
                let index = self.rng.below(self.indexes.len());
                let name = self.indexes[index].clone();
                if self
                    .execute_logged(&format!("DROP INDEX IF EXISTS {name}"))
                    .is_ok()
                {
                    self.indexes.remove(index);
                }
            }
            2 if !self.views.is_empty() => {
                let index = self.rng.below(self.views.len());
                let name = self.views[index].clone();
                if self
                    .execute_logged(&format!("DROP VIEW IF EXISTS {name}"))
                    .is_ok()
                {
                    self.views.remove(index);
                }
            }
            _ => {
                let _ = self.execute_logged("DROP TABLE IF EXISTS no_such_table");
            }
        }
    }
}

/// One cell of a modelled table: exactly the values modelled statements
/// can produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Cell {
    Null,
    Int(i64),
}

impl Cell {
    fn to_literal(self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Int(number) => number.to_string(),
        }
    }
}

/// Projects an engine value onto the model's domain, or `None` when the
/// value cannot come from a modelled statement.
fn model_value(value: &Value) -> Option<Cell> {
    match value {
        Value::Null => Some(Cell::Null),
        Value::Integer(number) => Some(Cell::Int(*number)),
        _ => None,
    }
}

fn temp_dir() -> PathBuf {
    std::env::temp_dir().join(format!("rusty-sqlite-fuzz-{}", std::process::id()))
}

fn run_program(seed: u64) {
    let dir = temp_dir().join(format!("seed-{seed:016x}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("fuzz.db");

    let mut fuzzer = Fuzzer::new(seed, &db);
    let outcome = catch_unwind(AssertUnwindSafe(|| fuzzer.run(STATEMENTS_PER_PROGRAM)));
    if let Err(payload) = outcome {
        eprintln!("fuzz failure for seed {seed:#x}; statement log:");
        for statement in &fuzzer.log {
            eprintln!("  {statement}");
        }
        resume_unwind(payload);
    }
    drop(fuzzer);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn random_sql_programs_never_panic_or_corrupt_the_database() {
    for &seed in PROGRAM_SEEDS {
        run_program(seed);
    }
}

/// Builds a random SQL-ish string from fragments.
fn fragment_soup(rng: &mut Rng) -> String {
    let parts = rng.below(40);
    let mut soup = String::new();
    for _ in 0..parts {
        soup.push_str(rng.pick(SQL_FRAGMENTS));
    }
    soup
}

/// Builds a random byte soup, decoded lossily so it is always valid UTF-8.
fn byte_soup(rng: &mut Rng) -> String {
    let length = rng.below(200);
    let mut bytes = Vec::with_capacity(length);
    for _ in 0..length {
        let byte = if rng.chance(3) {
            // Printable ASCII keeps the soup SQL-ish.
            u8::try_from(rng.below(95)).unwrap() + 0x20
        } else {
            rng.byte()
        };
        bytes.push(byte);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[test]
fn parser_survives_random_token_soup() {
    for &seed in PARSER_SEEDS {
        let mut rng = Rng::new(seed);
        for round in 0..SOUPS_PER_SEED {
            let soup = if rng.bool() {
                fragment_soup(&mut rng)
            } else {
                byte_soup(&mut rng)
            };
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let _ = parser::parse_statements(&soup);
                let _ = parser::parse_statement(&soup);
                let _ = parser::parse_table_def(&soup);
            }));
            assert!(
                outcome.is_ok(),
                "parser panicked on seed {seed:#x} round {round} for input {soup:?}"
            );
        }
    }
}
