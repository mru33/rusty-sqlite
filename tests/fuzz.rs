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
//!
//! `FUZZ_SEED` (comma-separated integers, decimal or `0x` hex) replaces the
//! default seed lists and `FUZZ_ROUNDS` replaces the default statement/soup
//! counts, so a run can be widened or narrowed without editing the file.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    path::{Path, PathBuf},
};

use rusty_sqlite::{
    Result,
    exec::{
        executor::{self, QueryResult},
        params::Params,
    },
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
    "ON",
    "CONFLICT",
    "DO",
    "NOTHING",
    "EXCLUDED",
    "RETURNING",
    "WINDOW",
    "ROWS",
    "RANGE",
    "GROUPS",
    "PRECEDING",
    "FOLLOWING",
    "CURRENT",
    "ROW",
    "UNBOUNDED",
    "NATURAL",
    "USING",
    "RIGHT",
    "FULL",
    "OUTER",
    "COLLATE",
    "NOCASE",
    "INDEXED",
    "RECURSIVE",
    "ABORT",
    "FAIL",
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
    // Grammar constructs: windows, CTEs, upserts, triggers, views,
    // savepoints, pragmas, rowid tables, collations and parameters.
    "FILTER",
    "EXCLUDE",
    "TIES",
    "OTHERS",
    "NO",
    "ESCAPE",
    "GLOB",
    "MATCH",
    "REGEXP",
    "ISNULL",
    "NOTNULL",
    "RTRIM",
    "STRICT",
    "GENERATED",
    "ALWAYS",
    "STORED",
    "VIRTUAL",
    "DEFERRABLE",
    "INITIALLY",
    "DEFERRED",
    "IMMEDIATE",
    "EXCLUSIVE",
    "TEMP",
    "TEMPORARY",
    "AUTOINCREMENT",
    "REFERENCES",
    "FOREIGN",
    "CASCADE",
    "RESTRICT",
    "ACTION",
    "LAG",
    "LEAD",
    "NTILE",
    "FIRST_VALUE",
    "LAST_VALUE",
    "NTH_VALUE",
    "CUME_DIST",
    "PERCENT_RANK",
    "GROUP_CONCAT",
    "NULLS",
    "FIRST",
    "LAST",
    "MATERIALIZED",
    "->",
    "->>",
    "?",
    "?1",
    ":p",
    "@p",
    "$p",
    "COLLATE BINARY",
    "COLLATE NOCASE",
    "COLLATE RTRIM",
    "WITHOUT ROWID",
    "ON CONFLICT",
    "DO UPDATE",
    "DO NOTHING",
    "SAVEPOINT s",
    "RELEASE s",
    "ROLLBACK TO s",
    "PRAGMA",
    "PRAGMA foreign_keys = ON",
    "PRAGMA table_info(t)",
    "MATERIALIZED",
    "INDEXED BY",
    "NOT INDEXED",
    "BEGIN IMMEDIATE",
    "END",
    "IS NOT",
    "IS DISTINCT FROM",
    "NOT NULL",
    "CHECK (",
    "REFERENCES t(",
    "ON DELETE CASCADE",
    "GENERATED ALWAYS AS (",
    ") STORED",
    ") VIRTUAL",
    "WITH RECURSIVE",
    "UNION ALL",
    "VALUES (1, 2)",
    "CREATE VIEW v AS",
    "CREATE TRIGGER g AFTER INSERT ON t BEGIN",
    "INSERT INTO t DEFAULT VALUES",
    "UPDATE t SET",
    "DELETE FROM t WHERE",
    "EXPLAIN",
    "EXPLAIN QUERY PLAN",
    "CAST(",
    " AS INTEGER)",
    "AS (",
    "OVER (",
    "FILTER (WHERE",
    "PARTITION BY",
    "ORDER BY",
    "ROWS BETWEEN",
    "UNBOUNDED PRECEDING",
    "CURRENT ROW",
    "FOLLOWING",
    "WINDOW w AS (",
    "NULLS FIRST",
    "NULLS LAST",
    "1_000",
    "0b101",
    ".5",
    "1.",
    "1e-3",
    "x''",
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
#[derive(Clone)]
struct StressTable {
    name: String,
    columns: Vec<String>,
    rowid: bool,
    /// Single-column `UNIQUE` constraints, so duplicates can be ruled out.
    unique_columns: Vec<String>,
    /// For a simple one-column `INTEGER` table, the rows the harness can track
    /// exactly, keyed by rowid. Arbitrary tables leave this `None`.
    shadow: Option<BTreeMap<i64, Cell>>,
}

/// An index the harness created, remembered so it can be cross-checked.
#[derive(Clone)]
struct IndexInfo {
    name: String,
    table: String,
    column: String,
    unique: bool,
    /// Whether the indexed expression forces an explicit collation, which can
    /// make equality probes differ from a plain column comparison.
    collated: bool,
}

/// Modelled tables: `table -> (rowid -> value)`.
type Model = BTreeMap<String, BTreeMap<i64, Cell>>;

/// Everything the harness tracks, captured at `BEGIN` and restored on
/// `ROLLBACK` (the engine undoes the DDL too).
#[derive(Clone)]
struct TransactionSnapshot {
    model: Model,
    stress: Vec<StressTable>,
    views: Vec<String>,
    indexes: Vec<IndexInfo>,
}

/// One stateful run: the pager, the modelled tables and the statement log.
struct Fuzzer {
    seed: u64,
    rng: Rng,
    db: PathBuf,
    pager: Option<Pager>,
    /// Modelled tables mirrored in memory as `rowid -> value`.
    model: Model,
    stress: Vec<StressTable>,
    views: Vec<String>,
    indexes: Vec<IndexInfo>,
    /// Model and schema snapshots taken at `BEGIN`, restored on `ROLLBACK`.
    transaction_snapshot: Option<TransactionSnapshot>,
    /// Whether the engine understands `INDEXED BY`/`NOT INDEXED`, probed once.
    indexed_by_supported: Option<bool>,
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
            transaction_snapshot: None,
            indexed_by_supported: None,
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

    /// Like `execute_logged`, with bound parameters.
    fn execute_logged_with_params(&mut self, sql: &str, params: &Params) -> Result<QueryResult> {
        self.log.push(format!("{sql} -- params {params:?}"));
        let pager = self.pager.as_mut().expect("the pager is open");
        executor::execute_with_params(pager, sql, params)
    }

    /// Rolls back a transaction a previous statement left open, so a
    /// checkpoint never silently discards uncommitted work.
    fn close_open_transaction(&mut self) {
        for _ in 0..2 {
            let open = self.pager.as_ref().is_some_and(Pager::in_transaction);
            if !open {
                break;
            }
            if self.execute_logged("ROLLBACK").is_ok() {
                self.restore_transaction();
            }
        }
    }

    /// A copy of the harness state, used at `BEGIN` and at savepoints.
    fn snapshot(&self) -> TransactionSnapshot {
        TransactionSnapshot {
            model: self.model.clone(),
            stress: self.stress.clone(),
            views: self.views.clone(),
            indexes: self.indexes.clone(),
        }
    }

    fn restore_snapshot(&mut self, snapshot: TransactionSnapshot) {
        self.model = snapshot.model;
        self.stress = snapshot.stress;
        self.views = snapshot.views;
        self.indexes = snapshot.indexes;
    }

    /// Remembers the modelled state so a rollback can restore it.
    fn snapshot_transaction(&mut self) {
        self.transaction_snapshot = Some(self.snapshot());
    }

    /// Puts the modelled state back the way it was at `BEGIN`.
    fn restore_transaction(&mut self) {
        if let Some(snapshot) = self.transaction_snapshot.take() {
            self.restore_snapshot(snapshot);
        }
    }

    fn commit_transaction(&mut self) {
        if self.execute_logged("COMMIT").is_ok() {
            self.transaction_snapshot = None;
        } else {
            let _ = self.execute_logged("ROLLBACK");
            self.restore_transaction();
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
        self.check_shadows();
        self.check_indexes();
        self.check_uniqueness();
        self.check_window_invariants();
    }

    /// Compares each modelled table against the engine's `(rowid, value)` rows.
    fn check_model(&mut self) {
        let names: Vec<String> = self.model.keys().cloned().collect();
        for name in names {
            let result = self
                .execute_logged(&format!("SELECT rowid, a FROM {name} ORDER BY rowid"))
                .expect("select from a modelled table failed");
            let mut actual = BTreeMap::new();
            for row in &result.rows {
                match row.as_slice() {
                    [Value::Integer(rowid), value] => {
                        let cell = model_value(value).unwrap_or_else(|| {
                            panic!(
                                "modelled table {name} returned an unexpected value {value:?} \
                                 for seed {:#x}\nstatements:\n{}",
                                self.seed,
                                self.log.join("\n"),
                            )
                        });
                        let previous = actual.insert(*rowid, cell);
                        assert!(
                            previous.is_none(),
                            "modelled table {name} returned rowid {rowid} twice \
                             for seed {:#x}\nstatements:\n{}",
                            self.seed,
                            self.log.join("\n"),
                        );
                    }
                    other => panic!(
                        "modelled table {name} returned a row {other:?} with the wrong shape \
                         for seed {:#x}\nstatements:\n{}",
                        self.seed,
                        self.log.join("\n"),
                    ),
                }
            }
            let expected = self.model.get(&name).cloned().unwrap_or_default();
            assert_eq!(
                actual,
                expected,
                "model mismatch for {name} on seed {:#x}\nstatements:\n{}",
                self.seed,
                self.log.join("\n"),
            );
        }
    }

    /// Compares each shadowed stress table with `SELECT rowid, *`.
    fn check_shadows(&mut self) {
        let shadows: Vec<(String, BTreeMap<i64, Cell>)> = self
            .stress
            .iter()
            .filter_map(|table| {
                table
                    .shadow
                    .as_ref()
                    .map(|shadow| (table.name.clone(), shadow.clone()))
            })
            .collect();
        for (name, expected) in shadows {
            let result = self
                .execute_logged(&format!("SELECT rowid, * FROM {name} ORDER BY rowid"))
                .expect("select from a shadowed table failed");
            let mut actual = BTreeMap::new();
            for row in &result.rows {
                match row.as_slice() {
                    [Value::Integer(rowid), value] => {
                        let cell = model_value(value).unwrap_or_else(|| {
                            panic!(
                                "shadowed table {name} returned an unexpected value {value:?} \
                                 for seed {:#x}\nstatements:\n{}",
                                self.seed,
                                self.log.join("\n"),
                            )
                        });
                        assert!(
                            actual.insert(*rowid, cell).is_none(),
                            "shadowed table {name} returned rowid {rowid} twice \
                             for seed {:#x}\nstatements:\n{}",
                            self.seed,
                            self.log.join("\n"),
                        );
                    }
                    other => panic!(
                        "shadowed table {name} returned a row {other:?} with the wrong shape \
                         for seed {:#x}\nstatements:\n{}",
                        self.seed,
                        self.log.join("\n"),
                    ),
                }
            }
            assert_eq!(
                actual,
                expected,
                "shadow mismatch for {name} on seed {:#x}\nstatements:\n{}",
                self.seed,
                self.log.join("\n"),
            );
        }
    }

    /// Cross-checks every live index against a full table scan.
    ///
    /// `INDEXED BY`/`NOT INDEXED` are tried first (the engine may support them
    /// later); when it does not, an equality probe compares rows found through
    /// the index-friendly `WHERE column = value` path with the rows a scan
    /// finds.
    fn check_indexes(&mut self) {
        let indexes: Vec<IndexInfo> = self
            .indexes
            .iter()
            .filter(|index| self.stress.iter().any(|table| table.name == index.table))
            .cloned()
            .collect();
        for index in indexes {
            let supported = if let Some(supported) = self.indexed_by_supported {
                supported
            } else {
                let attempt = self.execute_logged(&format!(
                    "SELECT {} FROM {} INDEXED BY {} ORDER BY {}",
                    index.column, index.table, index.name, index.column
                ));
                let supported = attempt.is_ok();
                self.indexed_by_supported = Some(supported);
                supported
            };
            if supported {
                let by_index = self
                    .execute_logged(&format!(
                        "SELECT {} FROM {} INDEXED BY {} ORDER BY {}",
                        index.column, index.table, index.name, index.column
                    ))
                    .expect("INDEXED BY query failed after it had succeeded once");
                let by_scan = self
                    .execute_logged(&format!(
                        "SELECT {} FROM {} NOT INDEXED ORDER BY {}",
                        index.column, index.table, index.column
                    ))
                    .expect("NOT INDEXED query failed");
                assert_eq!(
                    by_index.rows,
                    by_scan.rows,
                    "index {} on {}({}) disagrees with a full scan for seed {:#x}\nstatements:\n{}",
                    index.name,
                    index.table,
                    index.column,
                    self.seed,
                    self.log.join("\n"),
                );
            } else if !index.collated {
                self.check_index_probe(&index);
            }
        }
    }

    /// Checks that `WHERE column = value` returns exactly the scanned rows.
    fn check_index_probe(&mut self, index: &IndexInfo) {
        let all = match self.execute_logged(&format!(
            "SELECT rowid, {} FROM {} ORDER BY rowid",
            index.column, index.table
        )) {
            Ok(result) => result.rows,
            Err(_) => return,
        };
        let mut probes: Vec<(Value, Vec<i64>)> = Vec::new();
        for row in all {
            let [Value::Integer(rowid), value] = row.as_slice() else {
                return;
            };
            if matches!(value, Value::Null | Value::Real(_) | Value::Blob(_)) {
                continue;
            }
            if let Some((_, rowids)) = probes.iter_mut().find(|(probe, _)| probe == value) {
                rowids.push(*rowid);
            } else if probes.len() < 2 {
                probes.push((value.clone(), vec![*rowid]));
            }
        }
        for (value, mut expected) in probes {
            expected.sort_unstable();
            let literal = value_literal(&value);
            let result = self
                .execute_logged(&format!(
                    "SELECT rowid FROM {} WHERE {} = {literal} ORDER BY rowid",
                    index.table, index.column
                ))
                .expect("equality probe failed");
            let actual: Vec<i64> = result
                .rows
                .iter()
                .filter_map(|row| match row.as_slice() {
                    [Value::Integer(rowid)] => Some(*rowid),
                    _ => None,
                })
                .collect();
            assert_eq!(
                actual,
                expected,
                "index {} on {}({}) returned the wrong rows for {value:?} on seed {:#x}\nstatements:\n{}",
                index.name,
                index.table,
                index.column,
                self.seed,
                self.log.join("\n"),
            );
        }
    }

    /// Checks that every tracked `UNIQUE` constraint still rejects duplicates.
    ///
    /// Only rowid tables are checked, with a self-join whose `=` comparison
    /// matches the collation of a plain column index; an explicitly collated
    /// index is skipped because `=` may disagree with its ordering.
    fn check_uniqueness(&mut self) {
        let mut checks: Vec<(String, String)> = Vec::new();
        for table in &self.stress {
            if !table.rowid {
                continue;
            }
            for column in &table.unique_columns {
                checks.push((table.name.clone(), column.clone()));
            }
        }
        for index in &self.indexes {
            if index.unique && !index.collated {
                checks.push((index.table.clone(), index.column.clone()));
            }
        }
        for (table, column) in checks {
            let sql = format!(
                "SELECT count(*) FROM {table} AS x, {table} AS y \
                 WHERE x.rowid < y.rowid AND x.{column} = y.{column}"
            );
            let Ok(result) = self.execute_logged(&sql) else {
                continue;
            };
            if let Some([Value::Integer(duplicates)]) = result.rows.first().map(Vec::as_slice) {
                assert_eq!(
                    *duplicates,
                    0,
                    "UNIQUE constraint on {table}({column}) is violated for seed {:#x}\nstatements:\n{}",
                    self.seed,
                    self.log.join("\n"),
                );
            }
        }
    }

    /// Cheap window invariants: `row_number()` is a gap-free permutation of
    /// `1..=n` and `count(*) OVER ()` is always the total row count.
    fn check_window_invariants(&mut self) {
        let Some((name, column)) = self.stress.iter().find_map(|table| {
            table
                .columns
                .first()
                .map(|column| (table.name.clone(), column.clone()))
        }) else {
            return;
        };
        let sql =
            format!("SELECT row_number() OVER (ORDER BY {column}), count(*) OVER () FROM {name}");
        let Ok(result) = self.execute_logged(&sql) else {
            return;
        };
        let total = result.rows.len();
        let expected_count = i64::try_from(total).unwrap();
        let mut numbers = Vec::with_capacity(total);
        for row in &result.rows {
            let [Value::Integer(number), Value::Integer(count)] = row.as_slice() else {
                return;
            };
            assert_eq!(
                *count,
                expected_count,
                "count(*) OVER () disagreed with the row count for seed {:#x}\nstatements:\n{}",
                self.seed,
                self.log.join("\n"),
            );
            numbers.push(*number);
        }
        numbers.sort_unstable();
        let expected: Vec<i64> = (1..=expected_count).collect();
        assert_eq!(
            numbers,
            expected,
            "row_number() OVER (ORDER BY ...) has gaps or duplicates for seed {:#x}\nstatements:\n{}",
            self.seed,
            self.log.join("\n"),
        );
    }

    /// Asserts a `RETURNING` statement produced the number of rows the harness
    /// expected to change.
    fn check_returning(&self, result: &QueryResult, expected: usize, what: &str) {
        assert_eq!(
            result.rows.len(),
            expected,
            "{what} RETURNING returned the wrong number of rows for seed {:#x}\nstatements:\n{}",
            self.seed,
            self.log.join("\n"),
        );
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
        // A third of the statements exercise the modelled tables, so the
        // oracle sees real mutation traffic instead of a rare corner.
        if !self.model.is_empty() && self.rng.chance(3) {
            self.modelled_op();
            return;
        }
        match self.rng.below(14) {
            0 => self.create_stress_table(),
            1 | 2 => self.insert_stress(),
            3 => self.update_stress(),
            4 => self.delete_stress(),
            5 | 6 => self.select_stress(),
            7 => self.create_index(),
            8 => self.create_view(),
            9 => self.create_trigger(),
            10 => self.drop_something(),
            11 => self.pragma_op(),
            12 => self.param_op(),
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
        if self.execute_logged("BEGIN").is_err() {
            return;
        }
        self.snapshot_transaction();
        let mut savepoints: Vec<(String, TransactionSnapshot)> = Vec::new();
        let count = 1 + self.rng.below(8);
        for _ in 0..count {
            match self.rng.below(9) {
                0 => {
                    let name = self.next_name("s");
                    if self.execute_logged(&format!("SAVEPOINT {name}")).is_ok() {
                        savepoints.push((name, self.snapshot()));
                    }
                }
                1 if !savepoints.is_empty() => {
                    let index = self.rng.below(savepoints.len());
                    let name = savepoints[index].0.clone();
                    if self.rng.bool() {
                        if self.execute_logged(&format!("RELEASE {name}")).is_ok() {
                            savepoints.truncate(index);
                        }
                    } else if self.execute_logged(&format!("ROLLBACK TO {name}")).is_ok() {
                        let snapshot = savepoints[index].1.clone();
                        self.restore_snapshot(snapshot);
                        savepoints.truncate(index + 1);
                    }
                }
                2 => self.insert_stress(),
                3 => self.update_stress(),
                4 => self.delete_stress(),
                5 => self.modelled_op(),
                6 => self.select_stress(),
                7 => self.pragma_op(),
                _ => self.param_op(),
            }
        }
        if self.rng.bool() {
            self.commit_transaction();
        } else if self.execute_logged("ROLLBACK").is_ok() {
            self.restore_transaction();
        }
    }

    /// Runs a safe `PRAGMA`, either introspective or a header setting.
    fn pragma_op(&mut self) {
        let table = self.stress.first().map(|table| table.name.clone());
        match self.rng.below(8) {
            0 => {
                let _ = self.execute_logged("PRAGMA integrity_check");
            }
            1 => {
                let version = self.rng.range_i64(0, 100);
                let _ = self.execute_logged(&format!("PRAGMA user_version = {version}"));
            }
            2 => {
                let _ = self.execute_logged("PRAGMA user_version");
            }
            3 => {
                if let Some(table) = table {
                    let _ = self.execute_logged(&format!("PRAGMA table_info({table})"));
                }
            }
            4 => {
                if let Some(table) = table {
                    let _ = self.execute_logged(&format!("PRAGMA index_list({table})"));
                }
            }
            5 => {
                let _ = self.execute_logged("PRAGMA foreign_keys");
            }
            6 => {
                let id = self.rng.range_i64(0, 1000);
                let _ = self.execute_logged(&format!("PRAGMA application_id = {id}"));
            }
            _ => {
                let _ = self.execute_logged("PRAGMA encoding");
            }
        }
    }

    /// Runs a parameterized read, exercising `?`, `?NNN` and named bindings.
    fn param_op(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let (name, columns, _) = self.pick_stress();
        let column = self.rng.pick(&columns).clone();
        let value = match self.rng.below(3) {
            0 => Value::Integer(self.rng.range_i64(-10, 10)),
            1 => Value::Text((*self.rng.pick(TEXT_VALUES)).to_string()),
            _ => Value::Null,
        };
        let (sql, params) = match self.rng.below(4) {
            0 => (format!("SELECT count(*) FROM {name} WHERE {column} = ?"), {
                let mut params = Params::new();
                params.push(value);
                params
            }),
            1 => (
                format!("SELECT count(*) FROM {name} WHERE {column} = ?1"),
                {
                    let mut params = Params::new();
                    params.push(value);
                    params
                },
            ),
            2 => (
                format!("SELECT count(*) FROM {name} WHERE {column} = :v"),
                {
                    let mut params = Params::new();
                    params.bind(":v", value);
                    params
                },
            ),
            _ => (
                format!("SELECT count(*) FROM {name} WHERE {column} = @v"),
                {
                    let mut params = Params::new();
                    params.bind("@v", value);
                    params
                },
            ),
        };
        let _ = self.execute_logged_with_params(&sql, &params);
    }

    fn create_stress_table(&mut self) {
        let name = self.next_name("t");
        // A simple one-column table the harness can shadow exactly.
        if self.rng.chance(4) {
            let sql = format!("CREATE TABLE {name} (a INTEGER)");
            if self.execute_logged(&sql).is_ok() {
                self.stress.push(StressTable {
                    name,
                    columns: vec!["a".to_owned()],
                    rowid: true,
                    unique_columns: Vec::new(),
                    shadow: Some(BTreeMap::new()),
                });
            }
            return;
        }
        let column_count = 1 + self.rng.below(4);
        let mut columns = Vec::with_capacity(column_count);
        let mut definitions = Vec::new();
        let mut unique_columns = Vec::new();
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
                unique_columns.push(column.clone());
            }
            if self.rng.chance(8) {
                let collation = *self.rng.pick(&["BINARY", "NOCASE", "RTRIM"]);
                write!(definition, " COLLATE {collation}").unwrap();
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
            unique_columns.push(column);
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
                unique_columns,
                shadow: None,
            });
        }
    }

    fn create_modelled_table(&mut self) {
        let name = self.next_name("m");
        let sql = format!("CREATE TABLE {name} (a INTEGER)");
        if self.execute_logged(&sql).is_ok() {
            // An index on the modelled table keeps index maintenance in the
            // path of every modelled mutation.
            let _ = self.execute_logged(&format!("CREATE INDEX {name}_a ON {name} (a)"));
            self.model.insert(name, BTreeMap::new());
        }
    }

    fn random_cell(&mut self) -> Cell {
        if self.rng.chance(5) {
            Cell::Null
        } else {
            Cell::Int(self.rng.range_i64(-5, 10))
        }
    }

    /// A rowid that is not used yet, preferring random ones.
    fn fresh_rowid(&mut self, used: &[i64]) -> i64 {
        for _ in 0..20 {
            let candidate = self.rng.range_i64(1, 1000);
            if !used.contains(&candidate) {
                return candidate;
            }
        }
        used.iter().max().map_or(1, |max| max.saturating_add(1))
    }

    fn modelled_op(&mut self) {
        if self.model.is_empty() {
            self.create_modelled_table();
            return;
        }
        let index = self.rng.below(self.model.len());
        let name = self.model.keys().nth(index).unwrap().clone();
        let rowids: Vec<i64> = self.model.get(&name).unwrap().keys().copied().collect();
        match self.rng.below(6) {
            0 | 1 => {
                let used: Vec<i64> = self.model.get(&name).unwrap().keys().copied().collect();
                let rowid = self.fresh_rowid(&used);
                let value = self.random_cell();
                let returning = self.rng.chance(3);
                let suffix = if returning { " RETURNING rowid, a" } else { "" };
                let sql = format!(
                    "INSERT INTO {name} (rowid, a) VALUES ({rowid}, {}){suffix}",
                    value.to_literal()
                );
                if let Ok(result) = self.execute_logged(&sql) {
                    if returning {
                        self.check_returning(&result, 1, "INSERT");
                    }
                    self.model.get_mut(&name).unwrap().insert(rowid, value);
                }
            }
            2 | 3 => {
                let Some(rowid) = self.pick_rowid(&rowids) else {
                    return;
                };
                let old = self.model[&name][&rowid];
                let (expression, new) = match self.rng.below(4) {
                    0 => {
                        let value = self.random_cell();
                        (value.to_literal(), value)
                    }
                    1 => ("a + 1".to_owned(), old.add_one()),
                    2 => ("NULL".to_owned(), Cell::Null),
                    _ => ("a".to_owned(), old),
                };
                let returning = self.rng.chance(3);
                let suffix = if returning { " RETURNING rowid, a" } else { "" };
                let sql =
                    format!("UPDATE {name} SET a = {expression} WHERE rowid = {rowid}{suffix}");
                if let Ok(result) = self.execute_logged(&sql) {
                    if returning {
                        self.check_returning(&result, 1, "UPDATE");
                    }
                    self.model.get_mut(&name).unwrap().insert(rowid, new);
                }
            }
            4 => {
                let Some(rowid) = self.pick_rowid(&rowids) else {
                    return;
                };
                let returning = self.rng.chance(3);
                let suffix = if returning { " RETURNING rowid, a" } else { "" };
                let sql = format!("DELETE FROM {name} WHERE rowid = {rowid}{suffix}");
                if let Ok(result) = self.execute_logged(&sql) {
                    if returning {
                        self.check_returning(&result, 1, "DELETE");
                    }
                    self.model.get_mut(&name).unwrap().remove(&rowid);
                }
            }
            _ => {
                let returning = self.rng.chance(3);
                let suffix = if returning { " RETURNING rowid, a" } else { "" };
                if self.rng.bool() {
                    let sql = format!("UPDATE {name} SET a = a + 1{suffix}");
                    if let Ok(result) = self.execute_logged(&sql) {
                        if returning {
                            self.check_returning(&result, rowids.len(), "UPDATE all");
                        }
                        for value in self.model.get_mut(&name).unwrap().values_mut() {
                            *value = value.add_one();
                        }
                    }
                } else {
                    let sql = format!("DELETE FROM {name}{suffix}");
                    if let Ok(result) = self.execute_logged(&sql) {
                        if returning {
                            self.check_returning(&result, rowids.len(), "DELETE all");
                        }
                        self.model.get_mut(&name).unwrap().clear();
                    }
                }
            }
        }
    }

    fn pick_rowid(&mut self, rowids: &[i64]) -> Option<i64> {
        if rowids.is_empty() {
            None
        } else {
            Some(rowids[self.rng.below(rowids.len())])
        }
    }

    fn insert_stress(&mut self) {
        if self.stress.is_empty() {
            self.create_stress_table();
            return;
        }
        let selected = self.rng.below(self.stress.len());
        if self.stress[selected].shadow.is_some() {
            self.insert_shadow(selected);
            return;
        }
        let (name, columns, rowid, unique) = {
            let table = &self.stress[selected];
            (
                table.name.clone(),
                table.columns.clone(),
                table.rowid,
                table.unique_columns.clone(),
            )
        };
        let rows = 1 + self.rng.below(3);
        let mut tuples = Vec::with_capacity(rows);
        for _ in 0..rows {
            let values: Vec<String> = (0..columns.len()).map(|_| self.literal()).collect();
            tuples.push(format!("({})", values.join(", ")));
        }
        let returning = if self.rng.chance(3) {
            format!(" RETURNING {}", self.returning_expression(&columns))
        } else {
            String::new()
        };
        let sql = match self.rng.below(9) {
            0 => format!("INSERT INTO {name} VALUES {}{returning}", tuples.join(", ")),
            1 => {
                let mut chosen = columns.clone();
                if chosen.len() > 1 && self.rng.bool() {
                    chosen.pop();
                }
                let values: Vec<String> = (0..chosen.len()).map(|_| self.literal()).collect();
                format!(
                    "INSERT INTO {name} ({}) VALUES ({}){returning}",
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
                    "INSERT INTO {name} (rowid, {}) VALUES ({rid}, {}){returning}",
                    columns.join(", "),
                    values.join(", ")
                )
            }
            3 => format!("INSERT OR IGNORE INTO {name} VALUES {}", tuples.join(", ")),
            4 => format!("INSERT OR REPLACE INTO {name} VALUES {}", tuples.join(", ")),
            5 => format!("INSERT OR FAIL INTO {name} VALUES {}", tuples.join(", ")),
            6 => format!("INSERT OR ABORT INTO {name} VALUES {}", tuples.join(", ")),
            7 => {
                let target = if unique.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", self.rng.pick(&unique))
                };
                if self.rng.bool() {
                    format!(
                        "INSERT INTO {name} VALUES {} ON CONFLICT{target} DO NOTHING",
                        tuples.join(", ")
                    )
                } else {
                    let column = self.rng.pick(&columns).clone();
                    let filter = if self.rng.chance(2) {
                        format!(" WHERE {column} IS NOT NULL")
                    } else {
                        String::new()
                    };
                    format!(
                        "INSERT INTO {name} VALUES {} ON CONFLICT{target} \
                         DO UPDATE SET {column} = excluded.{column}{filter}{returning}",
                        tuples.join(", ")
                    )
                }
            }
            _ => format!(
                "INSERT OR REPLACE INTO {name} VALUES {}{returning}",
                tuples.join(", ")
            ),
        };
        let _ = self.execute_logged(&sql);
    }

    fn update_stress(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let selected = self.rng.below(self.stress.len());
        if self.stress[selected].shadow.is_some() {
            self.update_shadow(selected);
            return;
        }
        let (name, columns) = {
            let table = &self.stress[selected];
            (table.name.clone(), table.columns.clone())
        };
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
        let returning = if self.rng.chance(3) {
            format!(" RETURNING {}", self.returning_expression(&columns))
        } else {
            String::new()
        };
        let sql = match self.rng.below(5) {
            0 => format!("UPDATE OR IGNORE {name} SET {target} = {expression}{filter}{returning}"),
            1 => format!("UPDATE OR REPLACE {name} SET {target} = {expression}{filter}{returning}"),
            2 => format!("UPDATE OR FAIL {name} SET {target} = {expression}{filter}{returning}"),
            _ => format!("UPDATE {name} SET {target} = {expression}{filter}{returning}"),
        };
        let _ = self.execute_logged(&sql);
    }

    fn delete_stress(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let selected = self.rng.below(self.stress.len());
        if self.stress[selected].shadow.is_some() {
            self.delete_shadow(selected);
            return;
        }
        let (name, columns) = {
            let table = &self.stress[selected];
            (table.name.clone(), table.columns.clone())
        };
        let returning = if self.rng.chance(3) {
            format!(" RETURNING {}", self.returning_expression(&columns))
        } else {
            String::new()
        };
        let sql = if self.rng.chance(4) {
            format!("DELETE FROM {name}{returning}")
        } else {
            format!(
                "DELETE FROM {name} WHERE {}{returning}",
                self.where_clause(&columns)
            )
        };
        let _ = self.execute_logged(&sql);
    }

    /// A `RETURNING` expression over `columns`.
    fn returning_expression(&mut self, columns: &[String]) -> String {
        let column = self.rng.pick(columns).clone();
        match self.rng.below(5) {
            0 => "*".to_owned(),
            1 => column,
            2 => "rowid".to_owned(),
            3 => format!("{column} + 1"),
            _ => format!("coalesce({column}, 0)"),
        }
    }

    /// Inserts into a shadowed table, keeping the shadow in step.
    fn insert_shadow(&mut self, index: usize) {
        let name = self.stress[index].name.clone();
        let value = self.random_cell();
        let explicit = self.rng.bool();
        let rowid = if explicit {
            let used: Vec<i64> = self.stress[index]
                .shadow
                .as_ref()
                .unwrap()
                .keys()
                .copied()
                .collect();
            self.fresh_rowid(&used)
        } else {
            self.stress[index]
                .shadow
                .as_ref()
                .unwrap()
                .keys()
                .next_back()
                .map_or(1, |max| max.saturating_add(1))
        };
        let returning = self.rng.chance(3);
        let suffix = if returning { " RETURNING rowid, a" } else { "" };
        let sql = if explicit {
            format!(
                "INSERT INTO {name} (rowid, a) VALUES ({rowid}, {}){suffix}",
                value.to_literal()
            )
        } else {
            format!(
                "INSERT INTO {name} (a) VALUES ({}){suffix}",
                value.to_literal()
            )
        };
        if let Ok(result) = self.execute_logged(&sql) {
            if returning {
                self.check_returning(&result, 1, "INSERT");
            }
            self.stress[index]
                .shadow
                .as_mut()
                .unwrap()
                .insert(rowid, value);
        }
    }

    /// Updates one shadowed row by rowid, keeping the shadow in step.
    fn update_shadow(&mut self, index: usize) {
        let name = self.stress[index].name.clone();
        let rowids: Vec<i64> = self.stress[index]
            .shadow
            .as_ref()
            .unwrap()
            .keys()
            .copied()
            .collect();
        let Some(rowid) = self.pick_rowid(&rowids) else {
            return;
        };
        let old = self.stress[index].shadow.as_ref().unwrap()[&rowid];
        let (expression, new) = match self.rng.below(4) {
            0 => {
                let value = self.random_cell();
                (value.to_literal(), value)
            }
            1 => ("a + 1".to_owned(), old.add_one()),
            2 => ("NULL".to_owned(), Cell::Null),
            _ => ("a".to_owned(), old),
        };
        let returning = self.rng.chance(3);
        let suffix = if returning { " RETURNING rowid, a" } else { "" };
        let sql = format!("UPDATE {name} SET a = {expression} WHERE rowid = {rowid}{suffix}");
        if let Ok(result) = self.execute_logged(&sql) {
            if returning {
                self.check_returning(&result, 1, "UPDATE");
            }
            self.stress[index]
                .shadow
                .as_mut()
                .unwrap()
                .insert(rowid, new);
        }
    }

    /// Deletes from a shadowed table, keeping the shadow in step.
    fn delete_shadow(&mut self, index: usize) {
        let name = self.stress[index].name.clone();
        let rowids: Vec<i64> = self.stress[index]
            .shadow
            .as_ref()
            .unwrap()
            .keys()
            .copied()
            .collect();
        let returning = self.rng.chance(3);
        let suffix = if returning { " RETURNING rowid, a" } else { "" };
        if self.rng.chance(4) {
            if let Ok(result) = self.execute_logged(&format!("DELETE FROM {name}{suffix}")) {
                if returning {
                    self.check_returning(&result, rowids.len(), "DELETE all");
                }
                self.stress[index].shadow.as_mut().unwrap().clear();
            }
        } else if let Some(rowid) = self.pick_rowid(&rowids) {
            let sql = format!("DELETE FROM {name} WHERE rowid = {rowid}{suffix}");
            if let Ok(result) = self.execute_logged(&sql) {
                if returning {
                    self.check_returning(&result, 1, "DELETE");
                }
                self.stress[index].shadow.as_mut().unwrap().remove(&rowid);
            }
        }
    }

    fn select_stress(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let (name, columns, _) = self.pick_stress();
        let column = self.rng.pick(&columns).clone();
        let sql = match self.rng.below(20) {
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
            9 => format!("SELECT * FROM {name} ORDER BY {column} DESC LIMIT 2 OFFSET 1"),
            10 | 11 => self.window_select(&name, &columns),
            12 | 13 => self.join_select(&name, &columns),
            14 => {
                let (other, other_columns, _) = self.pick_stress();
                let other_column = self.rng.pick(&other_columns).clone();
                format!(
                    "WITH a AS (SELECT {column} FROM {name}), \
                     b AS (SELECT {other_column} FROM {other}) \
                     SELECT * FROM a UNION ALL SELECT * FROM b LIMIT 5"
                )
            }
            15 => {
                let (other, other_columns, _) = self.pick_stress();
                let other_column = self.rng.pick(&other_columns).clone();
                format!(
                    "SELECT {column} FROM {name} INTERSECT \
                     SELECT {other_column} FROM {other} LIMIT 5"
                )
            }
            16 => format!(
                "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 4) \
                 SELECT n, {column} FROM c, {name} LIMIT 5"
            ),
            17 => {
                let (other, other_columns, _) = self.pick_stress();
                let other_column = self.rng.pick(&other_columns).clone();
                format!(
                    "SELECT {column} FROM {name} \
                     WHERE EXISTS (SELECT 1 FROM {other} WHERE {other_column} IS NOT NULL) LIMIT 5"
                )
            }
            18 => format!(
                "SELECT CASE WHEN {column} IS NULL THEN 'n' ELSE 'v' END, \
                 CAST({column} AS TEXT) FROM {name} LIMIT 5"
            ),
            _ => {
                let indexes = self.indexes.clone();
                if indexes.is_empty() {
                    format!("SELECT rowid, {column} FROM {name} WHERE {column} IS NOT NULL LIMIT 3")
                } else {
                    let index = self.rng.pick(&indexes).clone();
                    let literal = self.literal();
                    format!(
                        "SELECT rowid, {} FROM {} WHERE {} = {literal} ORDER BY rowid LIMIT 3",
                        index.column, index.table, index.column
                    )
                }
            }
        };
        let _ = self.execute_logged(&sql);
    }

    /// A window-function query over `name`.
    fn window_select(&mut self, name: &str, columns: &[String]) -> String {
        let column = self.rng.pick(columns).clone();
        let partition = self.rng.pick(columns).clone();
        let order = self.rng.pick(columns).clone();
        match self.rng.below(6) {
            0 => format!(
                "SELECT row_number() OVER (PARTITION BY {partition} ORDER BY {order} \
                 ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM {name} LIMIT 5"
            ),
            1 => format!(
                "SELECT rank() OVER (ORDER BY {column}), \
                 dense_rank() OVER (ORDER BY {column}) FROM {name} LIMIT 5"
            ),
            2 => format!(
                "SELECT sum({column}) OVER (PARTITION BY {partition} ORDER BY {order} \
                 ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM {name} LIMIT 5"
            ),
            3 => format!(
                "SELECT {column}, count(*) OVER (PARTITION BY {partition}) \
                 FROM {name} ORDER BY {column} LIMIT 5"
            ),
            4 => format!(
                "SELECT sum({column}) FILTER (WHERE {column} IS NOT NULL) \
                 OVER (PARTITION BY {partition}) FROM {name} LIMIT 5"
            ),
            _ => format!(
                "SELECT {column}, sum({column}) OVER w FROM {name} \
                 WINDOW w AS (PARTITION BY {partition} ORDER BY {order}) LIMIT 5"
            ),
        }
    }

    /// A RIGHT/FULL/NATURAL/USING join between two stress tables.
    fn join_select(&mut self, name: &str, columns: &[String]) -> String {
        let (other, other_columns, _) = self.pick_stress();
        let column = self.rng.pick(columns).clone();
        let other_column = self.rng.pick(&other_columns).clone();
        match self.rng.below(4) {
            0 => format!(
                "SELECT a.{column}, b.{other_column} FROM {name} AS a \
                 RIGHT JOIN {other} AS b ON a.{column} = b.{other_column} LIMIT 5"
            ),
            1 => format!(
                "SELECT a.{column}, b.{other_column} FROM {name} AS a \
                 FULL JOIN {other} AS b ON a.{column} = b.{other_column} LIMIT 5"
            ),
            2 => format!("SELECT * FROM {name} NATURAL LEFT JOIN {other} LIMIT 5"),
            _ => {
                let common: Vec<String> = columns
                    .iter()
                    .filter(|column| other_columns.contains(column))
                    .cloned()
                    .collect();
                if common.is_empty() {
                    format!("SELECT * FROM {name} CROSS JOIN {other} LIMIT 5")
                } else {
                    let using = self.rng.pick(&common).clone();
                    format!("SELECT * FROM {name} FULL JOIN {other} USING ({using}) LIMIT 5")
                }
            }
        }
    }

    fn create_index(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let (name, columns, _) = self.pick_stress();
        let column = self.rng.pick(&columns).clone();
        let index_name = self.next_name("i");
        let unique = self.rng.chance(4);
        let (definition, collated) = match self.rng.below(4) {
            0 => (column.clone(), false),
            1 => (format!("{column} DESC"), false),
            2 => (format!("{column} COLLATE NOCASE"), true),
            _ => (format!("{column} COLLATE BINARY"), true),
        };
        let unique_keyword = if unique { "UNIQUE " } else { "" };
        let sql = format!("CREATE {unique_keyword}INDEX {index_name} ON {name} ({definition})");
        if self.execute_logged(&sql).is_ok() {
            self.indexes.push(IndexInfo {
                name: index_name,
                table: name,
                column,
                unique,
                collated,
            });
        }
    }

    fn create_view(&mut self) {
        if self.stress.is_empty() {
            return;
        }
        let (name, columns, _) = self.pick_stress();
        let column = self.rng.pick(&columns).clone();
        let view = self.next_name("v");
        let sql = match self.rng.below(4) {
            0 => {
                let filter = self.where_clause(&columns);
                format!("CREATE VIEW {view} AS SELECT * FROM {name} WHERE {filter}")
            }
            1 => {
                let (other, other_columns, _) = self.pick_stress();
                let other_column = self.rng.pick(&other_columns).clone();
                format!(
                    "CREATE VIEW {view}(x, y) AS SELECT a.{column}, b.{other_column} \
                     FROM {name} AS a JOIN {other} AS b ON a.{column} = b.{other_column}"
                )
            }
            2 => format!(
                "CREATE VIEW {view} AS SELECT {column} FROM {name} \
                 WHERE {column} IS NOT NULL ORDER BY {column} DESC"
            ),
            _ => format!("CREATE VIEW {view} AS SELECT * FROM {name} LIMIT 5"),
        };
        if self.execute_logged(&sql).is_ok() {
            self.views.push(view);
        }
    }

    fn create_trigger(&mut self) {
        let candidates: Vec<usize> = self
            .stress
            .iter()
            .enumerate()
            .filter(|(_, table)| table.rowid && table.shadow.is_none() && table.columns.len() >= 2)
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
        let sql = match self.rng.below(4) {
            0 => format!(
                "CREATE TRIGGER {trigger} AFTER INSERT ON {name} BEGIN \
                 UPDATE {name} SET {target} = {target} + 1 WHERE rowid = NEW.rowid; END"
            ),
            1 => format!(
                "CREATE TRIGGER {trigger} AFTER UPDATE ON {name} WHEN NEW.rowid > 0 BEGIN \
                 UPDATE {name} SET {target} = {target} WHERE rowid = NEW.rowid; END"
            ),
            2 => format!(
                "CREATE TRIGGER {trigger} BEFORE INSERT ON {name} \
                 WHEN NEW.{target} IS NOT NULL BEGIN \
                 UPDATE {name} SET {target} = {target} WHERE rowid = NEW.rowid; END"
            ),
            _ => format!(
                "CREATE TRIGGER {trigger} AFTER INSERT ON {name} BEGIN \
                 UPDATE {name} SET {target} = {target} + 1 WHERE rowid = NEW.rowid; \
                 UPDATE {name} SET {target} = {target} - 1 WHERE rowid = NEW.rowid; END"
            ),
        };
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
                    self.indexes.retain(|index| index.table != name);
                }
            }
            1 if !self.indexes.is_empty() => {
                let index = self.rng.below(self.indexes.len());
                let name = self.indexes[index].name.clone();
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

    fn add_one(self) -> Self {
        match self {
            Self::Null => Self::Null,
            Self::Int(number) => Self::Int(number.wrapping_add(1)),
        }
    }
}

/// Renders a value as a SQL literal, for equality probes.
fn value_literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Integer(number) => number.to_string(),
        Value::Real(real) => format!("{real:?}"),
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Blob(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                write!(hex, "{byte:02x}").unwrap();
            }
            format!("x'{hex}'")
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

/// A temporary directory that is removed on drop, or checked by `cleanup`.
struct TempDir {
    path: Option<PathBuf>,
}

impl TempDir {
    fn create(path: PathBuf) -> Self {
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("failed to create the fuzz temp directory");
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("the temp directory is gone")
    }

    /// Removes the directory and asserts that it really worked.
    fn cleanup(mut self) {
        let path = self.path.take().expect("the temp directory is gone");
        fs::remove_dir_all(&path).expect("failed to remove the fuzz temp directory");
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn parse_seed(text: &str) -> u64 {
    let parsed = match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse(),
    };
    parsed.unwrap_or_else(|_| panic!("invalid seed {text:?}; FUZZ_SEED takes integers"))
}

/// Reads a comma-separated seed list from `variable`, or the default.
fn env_seeds(variable: &str, default: &[u64]) -> Vec<u64> {
    let Ok(text) = std::env::var(variable) else {
        return default.to_vec();
    };
    let seeds = text
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(parse_seed)
        .collect::<Vec<_>>();
    if seeds.is_empty() {
        default.to_vec()
    } else {
        seeds
    }
}

/// Reads a round count from `variable`, or the default.
fn env_rounds(variable: &str, default: usize) -> usize {
    match std::env::var(variable) {
        Ok(text) => text
            .parse()
            .unwrap_or_else(|_| panic!("invalid round count {text:?} in {variable}")),
        Err(_) => default,
    }
}

fn run_program(seed: u64, statements: usize) {
    let dir = TempDir::create(std::env::temp_dir().join(format!(
        "rusty-sqlite-fuzz-{}-{seed:016x}",
        std::process::id()
    )));
    let db = dir.path().join("fuzz.db");

    let mut fuzzer = Fuzzer::new(seed, &db);
    let outcome = catch_unwind(AssertUnwindSafe(|| fuzzer.run(statements)));
    if let Err(payload) = outcome {
        eprintln!(
            "fuzz failure for seed {seed:#x}\n\
             reproduce: FUZZ_SEED={seed:#x} FUZZ_ROUNDS={statements} cargo test --test fuzz\n\
             statement log:"
        );
        for statement in &fuzzer.log {
            eprintln!("  {statement}");
        }
        resume_unwind(payload);
    }
    drop(fuzzer);
    dir.cleanup();
}

#[test]
fn random_sql_programs_never_panic_or_corrupt_the_database() {
    let statements = env_rounds("FUZZ_ROUNDS", STATEMENTS_PER_PROGRAM);
    for seed in env_seeds("FUZZ_SEED", PROGRAM_SEEDS) {
        run_program(seed, statements);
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
    let soups = env_rounds("FUZZ_ROUNDS", SOUPS_PER_SEED);
    for seed in env_seeds("FUZZ_SEED", PARSER_SEEDS) {
        let mut rng = Rng::new(seed);
        for round in 0..soups {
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
