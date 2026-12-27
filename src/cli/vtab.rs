//! Shell-only virtual tables: `fsdir`, `zipfile` and `completion`.
//!
//! SQLite registers these modules only in the `sqlite3` shell, not in the
//! library. They are therefore installed by the CLI binary rather than in
//! [`rusty_sqlite::exec::executor::vtab::ensure_builtins`].

use std::{fs, os::unix::fs::MetadataExt, path::Path};

use rusty_sqlite::{
    Error,
    ext::{
        Column, Constraint, ConstraintOp, Cursor, IndexInfo, Module, OrderBy, Table, TableSchema,
        register_module,
    },
    storage::{pager::Pager, record::Value, schema},
};

use super::inflate::raw_decompress;

/// Registers the shell-only virtual-table modules on this thread.
pub fn register() {
    register_module(&FSDIR);
    register_module(&ZIPFILE);
    register_module(&COMPLETION);
}

// ---------------------------------------------------------------------------
// fsdir
// ---------------------------------------------------------------------------

static FSDIR: Fsdir = Fsdir;

/// The `fsdir` table-valued function.
pub struct Fsdir;

/// One `fsdir` connection.
pub struct FsdirTable {
    schema: TableSchema,
}

/// One row of `fsdir`.
struct FsdirRow {
    name: String,
    mode: i64,
    mtime: i64,
    data: Value,
    level: i64,
}

/// Cursor over the files under one path.
pub struct FsdirCursor {
    rows: Vec<FsdirRow>,
    position: usize,
}

fn fsdir_schema() -> TableSchema {
    TableSchema::new(vec![
        Column::new("name", ""),
        Column::new("mode", ""),
        Column::new("mtime", ""),
        Column::new("data", ""),
        Column::new("level", "BLOB"),
        Column::hidden("path", ""),
        Column::hidden("dir", ""),
    ])
}

impl Module for Fsdir {
    fn name(&self) -> &'static str {
        "fsdir"
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn eponymous_only(&self) -> bool {
        true
    }

    fn connect(&self, _args: &[Value]) -> rusty_sqlite::Result<Box<dyn Table>> {
        Ok(Box::new(FsdirTable {
            schema: fsdir_schema(),
        }))
    }
}

impl Table for FsdirTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> rusty_sqlite::Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: 1.0e9,
            estimated_rows: 1_000_000,
            ..IndexInfo::default()
        };
        let mut path = None;
        let mut dir = None;
        let mut level = None;
        let mut level_op: Option<ConstraintOp> = None;
        for (position, constraint) in constraints.iter().enumerate() {
            if !constraint.usable {
                continue;
            }
            match (constraint.column, constraint.op) {
                (5, ConstraintOp::Eq) if path.is_none() => path = Some(position),
                (6, ConstraintOp::Eq) if dir.is_none() => dir = Some(position),
                (4, ConstraintOp::Eq | ConstraintOp::Le | ConstraintOp::Lt) if level.is_none() => {
                    level = Some(position);
                    level_op = Some(constraint.op);
                }
                _ => {}
            }
        }
        if let Some(position) = path {
            info.used.push(position);
            info.omit.push(position);
            info.idx_num |= 0x01;
        }
        if let Some(position) = dir {
            info.used.push(position);
            info.omit.push(position);
            info.idx_num |= 0x02;
        }
        if let Some(position) = level {
            info.used.push(position);
            info.idx_num |= match level_op {
                Some(ConstraintOp::Lt) => 0x04,
                Some(ConstraintOp::Eq) => 0x08,
                Some(ConstraintOp::Le) => 0x10,
                _ => 0,
            };
        }
        Ok(info)
    }

    fn open(&mut self) -> rusty_sqlite::Result<Box<dyn Cursor>> {
        Ok(Box::new(FsdirCursor {
            rows: Vec::new(),
            position: 0,
        }))
    }
}

impl Cursor for FsdirCursor {
    fn filter(
        &mut self,
        idx_num: i64,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> rusty_sqlite::Result<()> {
        self.rows.clear();
        self.position = 0;
        if idx_num & 0x01 == 0 {
            return Err(Error::Message(
                "table function fsdir requires an argument".to_owned(),
            ));
        }
        let path = match args.first() {
            Some(Value::Text(text)) => text.clone(),
            Some(Value::Null) | None => {
                return Err(Error::Message(
                    "table function fsdir requires a non-NULL argument".to_owned(),
                ));
            }
            Some(other) => other.to_cli_string(),
        };
        let mut arg = 1usize;
        let base = if idx_num & 0x02 != 0 {
            let value = args.get(arg).cloned();
            arg += 1;
            match value {
                Some(Value::Null) | None => None,
                Some(Value::Text(text)) => Some(text),
                Some(other) => Some(other.to_cli_string()),
            }
        } else {
            None
        };
        let mut min_level = 0i64;
        let mut max_level = 1_000_000_000i64;
        let mut impossible = false;
        if idx_num & 0x1c != 0
            && let Some(bound) = args.get(arg)
        {
            match bound {
                Value::Null => {
                    // level = NULL is never true; level </<= NULL is never true.
                    impossible = true;
                }
                Value::Integer(number) => {
                    let (min, max) = level_bounds(*number as f64, idx_num);
                    min_level = min;
                    max_level = max;
                }
                Value::Real(number) => {
                    let (min, max) = level_bounds(*number, idx_num);
                    min_level = min;
                    max_level = max;
                }
                Value::Text(_) | Value::Blob(_) => {
                    // SQLite ordering: INTEGER < TEXT < BLOB. A level is INTEGER.
                    if idx_num & 0x08 != 0 {
                        // Eq: an integer is never equal to text/blob.
                        impossible = true;
                    }
                    // Lt/Le: every integer is < text/blob, so no bound.
                }
            }
        }
        if impossible {
            return Ok(());
        }
        let (full, base_len) = match &base {
            Some(base) => (format!("{base}/{path}"), base.len() + 1),
            None => (path, 0),
        };
        collect_fsdir(&full, base_len, 1, max_level, min_level, &mut self.rows)?;
        Ok(())
    }

    fn next(&mut self) -> rusty_sqlite::Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.rows.len()
    }

    fn column(&mut self, column: usize) -> rusty_sqlite::Result<Value> {
        let Some(row) = self.rows.get(self.position) else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => Value::Text(row.name.clone()),
            1 => Value::Integer(row.mode),
            2 => Value::Integer(row.mtime),
            3 => row.data.clone(),
            4 => Value::Integer(row.level),
            _ => Value::Null,
        })
    }

    fn rowid(&mut self) -> rusty_sqlite::Result<i64> {
        Ok(self.position as i64 + 1)
    }
}

/// Minimum and maximum levels included for a numeric `level` bound.
fn level_bounds(limit: f64, idx_num: i64) -> (i64, i64) {
    if idx_num & 0x08 != 0 {
        // Eq
        if limit.fract() != 0.0 || !(1.0..1.0e9).contains(&limit) {
            return (1, 0); // impossible
        }
        let n = limit as i64;
        (n, n)
    } else if idx_num & 0x04 != 0 {
        // Lt
        if limit < 1.0 {
            (1, 0)
        } else if limit < 1.0e9 {
            let max = if (limit as i64 as f64) < limit {
                limit as i64
            } else {
                limit as i64 - 1
            };
            (0, max.max(0))
        } else {
            (0, 1_000_000_000)
        }
    } else {
        // Le
        if limit < 1.0 {
            (1, 0)
        } else if limit < 1.0e9 {
            (0, limit as i64)
        } else {
            (0, 1_000_000_000)
        }
    }
}

/// Collects one path and, when it is a directory, its descendants.
fn collect_fsdir(
    path: &str,
    base_len: usize,
    level: i64,
    max_level: i64,
    min_level: i64,
    rows: &mut Vec<FsdirRow>,
) -> rusty_sqlite::Result<()> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|_| Error::Message(format!("cannot stat file: {path}")))?;
    if level >= min_level && level <= max_level {
        let name = path.get(base_len..).unwrap_or(path).to_owned();
        let data = entry_data(Path::new(path), &metadata);
        rows.push(FsdirRow {
            name,
            mode: i64::from(metadata.mode()),
            mtime: metadata.mtime(),
            data,
            level,
        });
    }
    if metadata.is_dir() && level < max_level {
        let entries = fs::read_dir(path)
            .map_err(|_| Error::Message(format!("cannot read directory: {path}")))?;
        for entry in entries {
            let entry =
                entry.map_err(|_| Error::Message(format!("cannot read directory: {path}")))?;
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let child = format!("{path}/{}", name.to_string_lossy());
            collect_fsdir(&child, base_len, level + 1, max_level, min_level, rows)?;
        }
    }
    Ok(())
}

/// The `data` column for one filesystem entry.
fn entry_data(path: &Path, metadata: &fs::Metadata) -> Value {
    if metadata.is_dir() {
        return Value::Null;
    }
    if metadata.file_type().is_symlink() {
        return fs::read_link(path).map_or(Value::Null, |target| {
            Value::Text(target.to_string_lossy().into_owned())
        });
    }
    if metadata.is_file() {
        return fs::read(path).map_or(Value::Null, Value::Blob);
    }
    Value::Null
}

// ---------------------------------------------------------------------------
// completion
// ---------------------------------------------------------------------------

static COMPLETION: Completion = Completion;

/// The `completion` table-valued function.
pub struct Completion;

/// One `completion` connection.
pub struct CompletionTable {
    schema: TableSchema,
    candidates: Vec<(String, i64)>,
}

/// Cursor over matching completion candidates.
pub struct CompletionCursor {
    candidates: Vec<(String, i64)>,
    rows: Vec<(String, i64)>,
    prefix: Option<String>,
    wholeline: Option<String>,
    position: usize,
}

/// SQLite's keyword list, in the order `sqlite3_keyword_name()` reports it.
const KEYWORDS: [&str; 147] = [
    "REINDEX",
    "INDEXED",
    "INDEX",
    "DESC",
    "ESCAPE",
    "EACH",
    "CHECK",
    "KEY",
    "BEFORE",
    "FOREIGN",
    "FOR",
    "IGNORE",
    "REGEXP",
    "EXPLAIN",
    "INSTEAD",
    "ADD",
    "DATABASE",
    "AS",
    "SELECT",
    "TABLE",
    "LEFT",
    "THEN",
    "END",
    "DEFERRABLE",
    "ELSE",
    "EXCLUDE",
    "DELETE",
    "TEMPORARY",
    "TEMP",
    "OR",
    "ISNULL",
    "NULLS",
    "SAVEPOINT",
    "INTERSECT",
    "TIES",
    "NOTNULL",
    "NOT",
    "NO",
    "NULL",
    "LIKE",
    "EXCEPT",
    "TRANSACTION",
    "ACTION",
    "ON",
    "NATURAL",
    "ALTER",
    "RAISE",
    "EXCLUSIVE",
    "EXISTS",
    "CONSTRAINT",
    "INTO",
    "OFFSET",
    "OF",
    "SET",
    "TRIGGER",
    "RANGE",
    "GENERATED",
    "DETACH",
    "HAVING",
    "GLOB",
    "BEGIN",
    "INNER",
    "REFERENCES",
    "UNIQUE",
    "QUERY",
    "WITHOUT",
    "WITH",
    "OUTER",
    "RELEASE",
    "ATTACH",
    "BETWEEN",
    "NOTHING",
    "GROUPS",
    "GROUP",
    "CASCADE",
    "ASC",
    "DEFAULT",
    "CASE",
    "COLLATE",
    "CREATE",
    "CURRENT_DATE",
    "IMMEDIATE",
    "JOIN",
    "INSERT",
    "MATCH",
    "PLAN",
    "ANALYZE",
    "PRAGMA",
    "MATERIALIZED",
    "DEFERRED",
    "DISTINCT",
    "IS",
    "UPDATE",
    "VALUES",
    "VIRTUAL",
    "ALWAYS",
    "WHEN",
    "WHERE",
    "RECURSIVE",
    "ABORT",
    "AFTER",
    "RENAME",
    "AND",
    "DROP",
    "PARTITION",
    "AUTOINCREMENT",
    "TO",
    "IN",
    "CAST",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CROSS",
    "CURRENT_TIMESTAMP",
    "CURRENT_TIME",
    "CURRENT",
    "PRECEDING",
    "FAIL",
    "LAST",
    "FILTER",
    "REPLACE",
    "FIRST",
    "FOLLOWING",
    "FROM",
    "FULL",
    "LIMIT",
    "IF",
    "ORDER",
    "RESTRICT",
    "OTHERS",
    "OVER",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROWS",
    "ROW",
    "UNBOUNDED",
    "UNION",
    "USING",
    "VACUUM",
    "VIEW",
    "WINDOW",
    "DO",
    "BY",
    "INITIALLY",
    "ALL",
    "PRIMARY",
];

impl Module for Completion {
    fn name(&self) -> &'static str {
        "completion"
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn eponymous_only(&self) -> bool {
        true
    }

    fn connect(&self, _args: &[Value]) -> rusty_sqlite::Result<Box<dyn Table>> {
        Ok(Box::new(CompletionTable {
            schema: completion_schema(),
            candidates: Vec::new(),
        }))
    }

    fn connect_with_pager(
        &self,
        pager: &mut Pager,
        _args: &[Value],
    ) -> rusty_sqlite::Result<Box<dyn Table>> {
        Ok(Box::new(CompletionTable {
            schema: completion_schema(),
            candidates: gather_candidates(pager)?,
        }))
    }
}

fn completion_schema() -> TableSchema {
    TableSchema::new(vec![
        Column::new("candidate", "TEXT"),
        Column::hidden("prefix", "TEXT"),
        Column::hidden("wholeline", "TEXT"),
        Column::hidden("phase", "INT"),
    ])
}

/// Collects every completion candidate with its phase number.
fn gather_candidates(pager: &mut Pager) -> rusty_sqlite::Result<Vec<(String, i64)>> {
    fn push(candidates: &mut Vec<(String, i64)>, name: String, phase: i64) {
        // Oracle keeps duplicate column candidates (phase 9) but does not
        // repeat the same schema/database name when it appears in more than
        // one attached schema (for example a temp table shadowing main).
        if phase != 9 && candidates.iter().any(|(n, p)| *p == phase && *n == name) {
            return;
        }
        candidates.push((name, phase));
    }

    let mut candidates: Vec<(String, i64)> = Vec::new();
    for word in KEYWORDS {
        push(&mut candidates, word.to_owned(), 1);
    }
    for (_, name, _) in pager.database_list() {
        push(&mut candidates, name, 7);
    }
    let entries = schema::load(pager)?;
    for entry in entries.iter() {
        push(&mut candidates, entry.name.clone(), 8);
    }
    for entry in entries.iter() {
        if entry.kind != "table" {
            continue;
        }
        if let Ok(Some(def)) = pager.table_def(&entry.name) {
            for column in &def.columns {
                push(&mut candidates, column.name.clone(), 9);
            }
        }
    }
    if let Some(temp_entries) = pager.temp_schema_entries()? {
        for entry in temp_entries.iter() {
            push(&mut candidates, entry.name.clone(), 8);
        }
        for entry in temp_entries.iter() {
            if entry.kind != "table" {
                continue;
            }
            let Some(sql) = entry.sql.as_deref() else {
                continue;
            };
            if schema::is_create_virtual_table(sql) {
                continue;
            }
            if let Ok(def) = rusty_sqlite::sql::parser::parse_table_def(sql) {
                for column in &def.columns {
                    push(&mut candidates, column.name.clone(), 9);
                }
            }
        }
    }
    Ok(candidates)
}

impl Table for CompletionTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> rusty_sqlite::Result<IndexInfo> {
        let mut info = IndexInfo::default();
        let mut n_arg = 0i64;
        let mut prefix = None;
        let mut wholeline = None;
        for (position, constraint) in constraints.iter().enumerate() {
            if !constraint.usable || constraint.op != ConstraintOp::Eq {
                continue;
            }
            match constraint.column {
                1 if prefix.is_none() => prefix = Some(position),
                2 if wholeline.is_none() => wholeline = Some(position),
                _ => {}
            }
        }
        if let Some(position) = prefix {
            info.used.push(position);
            info.omit.push(position);
            info.idx_num |= 1;
            n_arg += 1;
        }
        if let Some(position) = wholeline {
            info.used.push(position);
            info.omit.push(position);
            info.idx_num |= 2;
            n_arg += 1;
        }
        info.estimated_cost = 5000.0 - 1000.0 * n_arg as f64;
        info.estimated_rows = 500 - 100 * n_arg;
        Ok(info)
    }

    fn open(&mut self) -> rusty_sqlite::Result<Box<dyn Cursor>> {
        Ok(Box::new(CompletionCursor {
            candidates: self.candidates.clone(),
            rows: Vec::new(),
            prefix: None,
            wholeline: None,
            position: 0,
        }))
    }
}

impl Cursor for CompletionCursor {
    fn filter(
        &mut self,
        idx_num: i64,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> rusty_sqlite::Result<()> {
        self.rows.clear();
        self.position = 0;
        let mut arg = 0usize;
        let mut prefix: Option<String> = None;
        if idx_num & 1 != 0 {
            if let Some(value) = args.get(arg)
                && let Some(text) = text_value(value)
                && !text.is_empty()
            {
                prefix = Some(text);
            }
            arg += 1;
        }
        let mut wholeline: Option<String> = None;
        if idx_num & 2 != 0
            && let Some(value) = args.get(arg)
            && let Some(text) = text_value(value)
            && !text.is_empty()
        {
            wholeline = Some(text);
        }
        if prefix.is_none()
            && let Some(line) = &wholeline
        {
            let bytes = line.as_bytes();
            let mut start = bytes.len();
            while start > 0
                && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
            {
                start -= 1;
            }
            if start < bytes.len() {
                prefix = Some(line[start..].to_owned());
            }
        }
        let rows = self
            .candidates
            .iter()
            .filter(|(candidate, _)| matches_prefix(candidate, prefix.as_deref()))
            .cloned()
            .collect();
        self.rows = rows;
        self.prefix = prefix;
        self.wholeline = wholeline;
        Ok(())
    }

    fn next(&mut self) -> rusty_sqlite::Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.rows.len()
    }

    fn column(&mut self, column: usize) -> rusty_sqlite::Result<Value> {
        let Some((candidate, phase)) = self.rows.get(self.position) else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => Value::Text(candidate.clone()),
            1 => self
                .prefix
                .as_ref()
                .map_or(Value::Null, |text| Value::Text(text.clone())),
            2 => self
                .wholeline
                .as_ref()
                .map_or(Value::Null, |text| Value::Text(text.clone())),
            _ => Value::Integer(*phase),
        })
    }

    fn rowid(&mut self) -> rusty_sqlite::Result<i64> {
        Ok(self.position as i64 + 1)
    }
}

/// Case-insensitive prefix match, like `sqlite3_strnicmp`.
fn matches_prefix(candidate: &str, prefix: Option<&str>) -> bool {
    let Some(prefix) = prefix else {
        return true;
    };
    if candidate.len() < prefix.len() {
        return false;
    }
    candidate.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Converts a value to text the way `sqlite3_value_text` does, with NULL
/// mapping to `None`.
fn text_value(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Text(text) => Some(text.clone()),
        other => Some(other.to_cli_string()),
    }
}

// ---------------------------------------------------------------------------
// zipfile
// ---------------------------------------------------------------------------

static ZIPFILE: Zipfile = Zipfile;

/// The `zipfile` virtual table and table-valued function.
pub struct Zipfile;

/// One `zipfile` connection.
pub struct ZipfileTable {
    schema: TableSchema,
    file: Option<String>,
    next_cursor: i64,
}

/// One entry read from a ZIP archive.
struct ZipEntry {
    name: String,
    mode: i64,
    mtime: i64,
    size: i64,
    raw: Vec<u8>,
    method: i64,
}

/// Cursor over a ZIP archive's entries.
pub struct ZipfileCursor {
    rows: Vec<ZipEntry>,
    file: Option<String>,
    position: usize,
    cursor_id: i64,
}

fn zipfile_schema() -> TableSchema {
    TableSchema::new(vec![
        Column::new("name", "").primary_key().not_null(),
        Column::new("mode", ""),
        Column::new("mtime", ""),
        Column::new("sz", ""),
        Column::new("rawdata", ""),
        Column::new("data", ""),
        Column::new("method", ""),
        Column::hidden("z", ""),
    ])
}

impl Module for Zipfile {
    fn name(&self) -> &'static str {
        "zipfile"
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn connect(&self, args: &[Value]) -> rusty_sqlite::Result<Box<dyn Table>> {
        let file = args.first().and_then(text_value).map(|text| dequote(&text));
        Ok(Box::new(ZipfileTable {
            schema: zipfile_schema(),
            file,
            next_cursor: 0,
        }))
    }

    fn create(&self, args: &[Value]) -> rusty_sqlite::Result<Box<dyn Table>> {
        if args.len() != 1 {
            return Err(Error::Message(
                "zipfile constructor requires one argument".to_owned(),
            ));
        }
        self.connect(args)
    }
}

impl Table for ZipfileTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> rusty_sqlite::Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: 1000.0,
            estimated_rows: 1000,
            ..IndexInfo::default()
        };
        for (position, constraint) in constraints.iter().enumerate() {
            if constraint.usable && constraint.column == 7 && constraint.op == ConstraintOp::Eq {
                info.used.push(position);
                info.omit.push(position);
                info.idx_num = 1;
                break;
            }
        }
        Ok(info)
    }

    fn open(&mut self) -> rusty_sqlite::Result<Box<dyn Cursor>> {
        self.next_cursor += 1;
        Ok(Box::new(ZipfileCursor {
            rows: Vec::new(),
            file: self.file.clone(),
            position: 0,
            cursor_id: self.next_cursor,
        }))
    }
}

impl Cursor for ZipfileCursor {
    fn filter(
        &mut self,
        _idx_num: i64,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> rusty_sqlite::Result<()> {
        self.rows.clear();
        self.position = 0;
        if let Some(file) = &self.file {
            self.rows = read_zip_path(file)?;
            return Ok(());
        }
        let Some(source) = args.first() else {
            return Err(Error::Message(
                "zipfile() function requires an argument".to_owned(),
            ));
        };
        match source {
            Value::Blob(bytes) => self.rows = read_zip(bytes)?,

            Value::Text(path) => self.rows = read_zip_path(path)?,
            Value::Null => {
                return Err(Error::Message("cannot open file: ".to_owned()));
            }
            other => {
                let path = other.to_cli_string();
                self.rows = read_zip_path(&path)?;
            }
        }
        Ok(())
    }

    fn next(&mut self) -> rusty_sqlite::Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.rows.len()
    }

    fn column(&mut self, column: usize) -> rusty_sqlite::Result<Value> {
        let Some(entry) = self.rows.get(self.position) else {
            return Ok(Value::Null);
        };
        let is_dir = (entry.mode & 0o040_000) != 0 || entry.name.ends_with('/');
        Ok(match column {
            0 => Value::Text(entry.name.clone()),
            1 => Value::Integer(entry.mode),
            2 => Value::Integer(entry.mtime),
            3 => Value::Integer(entry.size),
            4 => {
                if entry.size == 0 && is_dir {
                    Value::Null
                } else {
                    Value::Blob(entry.raw.clone())
                }
            }
            5 => {
                if entry.method != 0 && entry.method != 8 {
                    Value::Null
                } else if entry.size == 0 {
                    if is_dir {
                        Value::Null
                    } else {
                        Value::Blob(Vec::new())
                    }
                } else if entry.method == 0 {
                    Value::Blob(entry.raw.clone())
                } else {
                    Value::Blob(raw_decompress(&entry.raw).map_err(Error::Message)?)
                }
            }
            6 => Value::Integer(entry.method),
            _ => Value::Integer(self.cursor_id),
        })
    }

    fn rowid(&mut self) -> rusty_sqlite::Result<i64> {
        Ok(self.position as i64 + 1)
    }
}

/// Reads a ZIP archive from a file path.
fn read_zip_path(path: &str) -> rusty_sqlite::Result<Vec<ZipEntry>> {
    let bytes = fs::read(path).map_err(|_| Error::Message(format!("cannot open file: {path}")))?;
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    read_zip(&bytes)
}

/// Reads all entries from a ZIP archive image.
fn read_zip(bytes: &[u8]) -> rusty_sqlite::Result<Vec<ZipEntry>> {
    if bytes.len() < 20 {
        return Err(Error::Message(
            "cannot find end of central directory record".to_owned(),
        ));
    }
    let mut eocd = None;
    for position in (0..=bytes.len() - 20).rev() {
        if bytes[position..position + 4] == *b"PK\x05\x06" {
            eocd = Some(position);
            break;
        }
    }
    let Some(eocd) = eocd else {
        return Err(Error::Message(
            "cannot find end of central directory record".to_owned(),
        ));
    };
    if eocd + 20 > bytes.len() {
        return Err(Error::Message("zip archive is corrupt".to_owned()));
    }
    let count = usize::from(read_u16(bytes, eocd + 8));
    let directory_offset = read_u32(bytes, eocd + 16) as usize;
    let mut entries = Vec::with_capacity(count);
    let mut offset = directory_offset;
    for _ in 0..count {
        if offset + 46 > bytes.len() {
            return Err(Error::Message("zip archive is corrupt".to_owned()));
        }
        if read_u32(bytes, offset) != 0x0201_4b50 {
            return Err(Error::Message(format!(
                "failed to read CDS at offset {offset}"
            )));
        }
        let method = i64::from(read_u16(bytes, offset + 10));
        let dos_time = read_u16(bytes, offset + 12);
        let dos_date = read_u16(bytes, offset + 14);
        let compressed = read_u32(bytes, offset + 20) as usize;
        let size = i64::from(read_u32(bytes, offset + 24));
        let name_len = usize::from(read_u16(bytes, offset + 28));
        let extra_len = usize::from(read_u16(bytes, offset + 30));
        let comment_len = usize::from(read_u16(bytes, offset + 32));
        let external = read_u32(bytes, offset + 38);
        let local = read_u32(bytes, offset + 42) as usize;
        let name_start = offset + 46;
        let extra_start = name_start + name_len;
        let next = extra_start + extra_len + comment_len;
        if next > bytes.len() {
            return Err(Error::Message("zip archive is corrupt".to_owned()));
        }
        let name = String::from_utf8_lossy(&bytes[name_start..extra_start]).into_owned();
        let extra = &bytes[extra_start..extra_start + extra_len];
        let mtime = extra_timestamp(extra).unwrap_or_else(|| dos_mtime(dos_time, dos_date));
        if local + 30 > bytes.len() {
            return Err(Error::Message("zip archive is corrupt".to_owned()));
        }
        if read_u32(bytes, local) != 0x0403_4b50 {
            return Err(Error::Message(format!(
                "failed to read LFH at offset {local}"
            )));
        }
        let local_name = usize::from(read_u16(bytes, local + 26));
        let local_extra = usize::from(read_u16(bytes, local + 28));
        let data_start = local + 30 + local_name + local_extra;
        if data_start + compressed > bytes.len() {
            return Err(Error::Message("zip archive is corrupt".to_owned()));
        }
        entries.push(ZipEntry {
            name,
            mode: i64::from(external >> 16),
            mtime,
            size,
            raw: bytes[data_start..data_start + compressed].to_vec(),
            method,
        });
        offset = next;
    }
    Ok(entries)
}

/// Strips quotes from a module argument stored in the schema.
fn dequote(text: &str) -> String {
    let Some(first) = text.chars().next() else {
        return String::new();
    };
    let close = match first {
        '"' => '"',
        '\'' => '\'',
        '`' => '`',
        '[' => ']',
        _ => return text.to_owned(),
    };
    let inner = &text[first.len_utf8()..];
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(character) = chars.next() {
        if character == close {
            if chars.peek() == Some(&close) {
                out.push(close);
                chars.next();
            } else {
                break;
            }
        } else {
            out.push(character);
        }
    }
    out
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    let low = u16::from(*bytes.get(offset).unwrap_or(&0));
    let high = u16::from(*bytes.get(offset + 1).unwrap_or(&0));
    low | (high << 8)
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    let mut value = 0u32;
    for index in 0..4 {
        value |= u32::from(*bytes.get(offset + index).unwrap_or(&0)) << (index * 8);
    }
    value
}

/// Extracts a Unix modification time from a ZIP extra field.
fn extra_timestamp(extra: &[u8]) -> Option<i64> {
    let mut position = 0usize;
    while position + 9 <= extra.len() {
        let id = read_u16(extra, position);
        let size = usize::from(read_u16(extra, position + 2));
        if id == 0x5455 && size >= 5 {
            let flags = extra[position + 4];
            if flags & 0x01 != 0 {
                return Some(i64::from(read_u32(extra, position + 5)));
            }
        }
        position += 4 + size;
    }
    None
}

/// Converts an MS-DOS timestamp to Unix seconds, like shell.c.
fn dos_mtime(time: u16, date: u16) -> i64 {
    let mut year = i64::from(1980 + ((date >> 9) & 0x7F));
    let mut month = i64::from((date >> 5) & 0x0F);
    let day = i64::from(date & 0x1F);
    let second = i64::from((time & 0x1F) * 2);
    let minute = i64::from((time >> 5) & 0x3F);
    let hour = i64::from((time >> 11) & 0x1F);
    if month <= 2 {
        year -= 1;
        month += 12;
    }
    let x1 = 36_525 * (year + 4716) / 100;
    let x2 = 306_001 * (month + 1) / 10_000;
    let a = year / 100;
    let b = 2 - a + a / 4;
    let jd_sec = ((x1 + x2 + day + b) as f64 - 1524.5) * 86_400.0;
    (jd_sec as i64) + hour * 3600 + minute * 60 + second - 24_405_875 * 8640
}
