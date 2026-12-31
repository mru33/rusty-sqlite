//! Prepared statements: prepare/step/finalize/reset, columns and bindings.
//!
//! The engine executes whole SQL strings, so a statement keeps its SQL text
//! and executes it on the first `sqlite3_step`, caching the result rows for
//! the following steps. `sqlite3_reset` returns the statement to the
//! pre-execution state while keeping bound parameters, like SQLite.

use core::ffi::{c_char, c_int, c_void};
use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    slice, str,
    sync::OnceLock,
};

use rusty_sqlite::{
    exec::{executor, params::Params},
    sql::{
        ast::{InsertSource, Statement},
        lexer::{self, ParameterToken, TokenKind},
        parser,
    },
    storage::record::Value,
};

use crate::{
    SQLITE_BLOB, SQLITE_FLOAT, SQLITE_INTEGER, SQLITE_NULL, SQLITE_STMTSTATUS_MEMUSED,
    SQLITE_STMTSTATUS_RUNS, SQLITE_TEXT,
    config::{
        BusyWait, SQLITE_LIMIT_LENGTH, SQLITE_LIMIT_SQL_LENGTH, SQLITE_LIMIT_VARIABLE_NUMBER,
        limit, retry_busy,
    },
    db::sqlite3,
    error::{
        SQLITE_DONE, SQLITE_ERROR, SQLITE_INTERRUPT, SQLITE_MISUSE, SQLITE_OK, SQLITE_RANGE,
        SQLITE_ROW, SQLITE_TOOBIG, code_for, cstring,
    },
    hooks::{SQLITE_TRACE_PROFILE, SQLITE_TRACE_ROW, SQLITE_TRACE_STMT},
    memory::alloc_bytes,
    sqlite3_destructor_type,
    value::{
        sqlite3_value, utf16_native_nul, utf16_to_utf8, value_blob_bytes, value_text_bytes,
        value_text16_bytes, value_to_f64, value_to_i64,
    },
};

/// A prepared statement, the C-side `sqlite3_stmt` handle.
///
/// Created by [`sqlite3_prepare_v2`], destroyed by [`sqlite3_finalize`]. It
/// holds a raw pointer to its connection; the connection must outlive it.
pub struct sqlite3_stmt {
    db: *mut sqlite3,
    sql: String,
    /// The original SQL, NUL-terminated for `sqlite3_sql`.
    sql_c: CString,
    /// SQL actually executed. It equals `sql` unless the FFI layer appended
    /// `RETURNING rowid` to observe the change count.
    exec_sql: String,
    /// Whether `exec_sql` has a hidden `RETURNING` clause whose rows are used
    /// for `sqlite3_changes`/`sqlite3_last_insert_rowid` and not exposed.
    track_rows: bool,
    /// The kind of DML statement, when this is one.
    dml: Option<DmlKind>,
    /// Change-count fallback for DML that cannot be tracked with `RETURNING`.
    changes_hint: i64,
    param_count: c_int,
    param_names: HashMap<String, c_int>,
    /// Reverse of `param_names`, NUL-terminated for
    /// `sqlite3_bind_parameter_name`.
    param_names_rev: HashMap<c_int, CString>,
    /// Bound values by 1-based parameter index.
    slots: Vec<Option<Value>>,
    rows: Vec<Vec<Value>>,
    next_row: usize,
    current: Option<usize>,
    executed: bool,
    done: bool,
    failed: bool,
    last_code: c_int,
    column_names: Vec<CString>,
    text_cache: Vec<Option<Vec<u8>>>,
    /// UTF-16 (native endian, NUL-terminated) text forms of the current row.
    text16_cache: Vec<Option<Vec<u8>>>,
    blob_cache: Vec<Option<Vec<u8>>>,
    value_cache: Vec<sqlite3_value>,
    /// UTF-16 column names, NUL-terminated, for `sqlite3_column_name16`.
    column_names16: Vec<Vec<u8>>,
    /// Pointer bindings by 1-based parameter index with their destructors.
    /// The engine value model has no pointer type, so the SQL slot holds NULL.
    pointers: Vec<Option<(*mut c_void, sqlite3_destructor_type)>>,
    /// Doubly linked list of the connection's live statements.
    pub(crate) next: *mut sqlite3_stmt,
    pub(crate) prev: *mut sqlite3_stmt,
    /// Whether the statement only reads the database (`sqlite3_stmt_readonly`).
    readonly: bool,
    /// Number of times the statement has been stepped (`sqlite3_stmt_status`).
    runs: u64,
    /// Cached normalized SQL (`sqlite3_normalized_sql`).
    normalized: Option<CString>,
    /// Strings handed out by `sqlite3_stmt_scanstatus` (NAME, EXPLAIN), kept
    /// alive until the statement is reset or finalized.
    scan_cache: Vec<CString>,
}

impl Drop for sqlite3_stmt {
    fn drop(&mut self) {
        for slot in &mut self.pointers {
            if let Some((pointer, destructor)) = slot.take() {
                // SAFETY: the destructor was registered with this pointer and
                // runs once, when the binding is replaced or the statement is
                // finalized.
                unsafe { crate::invoke_destructor(pointer, destructor) };
            }
        }
    }
}

/// The DML kind, used to update the change counters.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DmlKind {
    Insert,
    Update,
    Delete,
}

impl sqlite3_stmt {
    fn new(
        db: *mut sqlite3,
        sql: String,
        param_count: c_int,
        param_names: HashMap<String, c_int>,
    ) -> Self {
        let sql_c = CString::new(sql.as_str()).unwrap_or_default();
        let mut param_names_rev = HashMap::new();
        for (name, index) in &param_names {
            param_names_rev
                .entry(*index)
                .or_insert_with(|| CString::new(name.as_str()).unwrap_or_default());
        }
        Self {
            db,
            exec_sql: sql.clone(),
            sql,
            sql_c,
            track_rows: false,
            dml: None,
            changes_hint: 0,
            param_count,
            param_names,
            param_names_rev,
            slots: vec![None; param_count.max(0) as usize],
            rows: Vec::new(),
            next_row: 0,
            current: None,
            executed: false,
            done: false,
            failed: false,
            last_code: SQLITE_OK,
            column_names: Vec::new(),
            text_cache: Vec::new(),
            text16_cache: Vec::new(),
            blob_cache: Vec::new(),
            value_cache: Vec::new(),
            column_names16: Vec::new(),
            pointers: vec![None; param_count.max(0) as usize],
            next: std::ptr::null_mut(),
            prev: std::ptr::null_mut(),
            readonly: true,
            runs: 0,
            normalized: None,
            scan_cache: Vec::new(),
        }
    }

    /// Runs and forgets the destructor of the pointer bound at `index`.
    fn clear_pointer(&mut self, index: c_int) {
        let Some(slot) = usize::try_from(index)
            .ok()
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| self.pointers.get_mut(index))
        else {
            return;
        };
        if let Some((pointer, destructor)) = slot.take() {
            // SAFETY: see `Drop for sqlite3_stmt`.
            unsafe { crate::invoke_destructor(pointer, destructor) };
        }
    }

    fn value_at(&self, index: c_int) -> Option<&Value> {
        let index = usize::try_from(index).ok()?;
        let row = self.rows.get(self.current?)?;
        row.get(index)
    }

    fn build_params(&self) -> Params {
        let mut params = Params::new();
        for slot in &self.slots {
            // Push a value for every index, including unbound ones: the
            // engine substitutes NULL for unbound parameters and relies on
            // positions to match ?NNN numbering.
            params.push(slot.clone().unwrap_or(Value::Null));
        }
        params
    }

    fn refresh_caches(&mut self) {
        self.text_cache.clear();
        self.text16_cache.clear();
        self.blob_cache.clear();
        self.value_cache.clear();
        let Some(row) = self.current.and_then(|index| self.rows.get(index)) else {
            return;
        };
        for value in row {
            self.text_cache.push(value_text_bytes(value));
            self.text16_cache.push(value_text16_bytes(value));
            self.blob_cache.push(value_blob_bytes(value));
            self.value_cache.push(sqlite3_value::new(value.clone()));
        }
    }
}

impl sqlite3_stmt {
    /// Approximate heap bytes held by this statement (`sqlite3_db_status`).
    pub(crate) fn memory_used(&self) -> usize {
        let row_cells: usize = self.rows.iter().map(Vec::len).sum();
        self.sql.len()
            + self.exec_sql.len()
            + self
                .column_names
                .iter()
                .map(|name| name.as_bytes().len() + 1)
                .sum::<usize>()
            + self.column_names16.iter().map(Vec::len).sum::<usize>()
            + row_cells * std::mem::size_of::<Value>()
            + self.slots.len() * std::mem::size_of::<Option<Value>>()
            + std::mem::size_of::<Self>()
    }
}

/// Sets an error on both the statement and (when available) its connection.
fn set_error(stmt: &mut sqlite3_stmt, code: c_int, message: impl AsRef<str>) -> c_int {
    stmt.last_code = code;
    if stmt.db.is_null() {
        return code;
    }
    // SAFETY: the connection outlives its statements per the C API
    // contract; stmt.db was set from a live handle at prepare time.
    unsafe { (*stmt.db).report_error(code, message) }
}

/// Looks up a mutable statement, or `None` for a NULL handle.
///
/// # Safety
///
/// `stmt` must be NULL or a valid pointer to a live `sqlite3_stmt`.
unsafe fn stmt_mut<'a>(stmt: *mut sqlite3_stmt) -> Option<&'a mut sqlite3_stmt> {
    if stmt.is_null() {
        None
    } else {
        // SAFETY: non-null and valid per the caller contract.
        Some(unsafe { &mut *stmt })
    }
}

/// Finds the end (one past the semicolon) of the first SQL statement.
///
/// The scan is quote- and comment-aware so semicolons inside strings,
/// identifiers and comments do not split a statement.
fn scan_statement_end(bytes: &[u8]) -> usize {
    #[derive(Clone, Copy)]
    enum State {
        Normal,
        Single,
        Double,
        Backtick,
        Bracket,
        LineComment,
        BlockComment,
    }

    let mut state = State::Normal;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        match state {
            State::Normal => match byte {
                b';' => return index + 1,
                b'\'' => state = State::Single,
                b'"' => state = State::Double,
                b'`' => state = State::Backtick,
                b'[' => state = State::Bracket,
                b'-' if bytes.get(index + 1) == Some(&b'-') => {
                    state = State::LineComment;
                    index += 1;
                }
                b'/' if bytes.get(index + 1) == Some(&b'*') => {
                    state = State::BlockComment;
                    index += 1;
                }
                _ => {}
            },
            State::Single => {
                if byte == b'\'' {
                    if bytes.get(index + 1) == Some(&b'\'') {
                        index += 1;
                    } else {
                        state = State::Normal;
                    }
                }
            }
            State::Double => {
                if byte == b'"' {
                    if bytes.get(index + 1) == Some(&b'"') {
                        index += 1;
                    } else {
                        state = State::Normal;
                    }
                }
            }
            State::Backtick => {
                if byte == b'`' {
                    state = State::Normal;
                }
            }
            State::Bracket => {
                if byte == b']' {
                    state = State::Normal;
                }
            }
            State::LineComment => {
                if byte == b'\n' {
                    state = State::Normal;
                }
            }
            State::BlockComment => {
                if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    state = State::Normal;
                    index += 1;
                }
            }
        }
        index += 1;
    }
    bytes.len()
}

/// Finds the byte offset of an identifier in SQL, for `sqlite3_error_offset`
/// on an unknown-column error. For a qualified name, the qualifier's position
/// is reported when present.
fn identifier_offset(sql: &str, name: &str) -> Option<usize> {
    let (target, qualified) = match name.rsplit_once('.') {
        Some((table, column)) => (column, Some(table)),
        None => (name, None),
    };
    let Ok(tokens) = lexer::tokenize(sql) else {
        return None;
    };
    if let Some(table) = qualified {
        let mut index = 0usize;
        while index + 2 < tokens.len() {
            if let (
                TokenKind::Ident(ident),
                TokenKind::Punct(rusty_sqlite::sql::lexer::Punct::Dot),
                TokenKind::Ident(column),
            ) = (&tokens[index].kind, &tokens[index + 1].kind, &tokens[index + 2].kind)
                && ident.eq_ignore_ascii_case(table)
                && column.eq_ignore_ascii_case(target)
            {
                return Some(tokens[index].start);
            }
            index += 1;
        }
    }
    tokens.iter().find_map(|token| match &token.kind {
        TokenKind::Ident(ident) if ident.eq_ignore_ascii_case(target) => Some(token.start),
        _ => None,
    })
}

/// Rejects parameter numbers outside SQLite's `?1`..`?32766` range.
fn check_index(index: u32) -> Result<(), String> {
    if index == 0 || index > 32_766 {
        Err("variable number must be between ?1 and ?32766".to_owned())
    } else {
        Ok(())
    }
}

/// Numbers parameters exactly like the engine's parser and records named
/// parameters, so `sqlite3_bind_parameter_count`/`_index` agree with `?NNN`
/// and `:name` references.
fn analyze_params(tokens: &[lexer::Token]) -> Result<(c_int, HashMap<String, c_int>), String> {
    let mut max = 0u32;
    let mut named = HashMap::new();
    for token in tokens {
        match &token.kind {
            TokenKind::Parameter(ParameterToken::Question) => {
                max = max.saturating_add(1);
                check_index(max)?;
            }
            TokenKind::Parameter(ParameterToken::Numbered(index)) => {
                max = max.max(*index);
                check_index(max)?;
            }
            TokenKind::Parameter(ParameterToken::Named { sigil, name }) => {
                let key = format!("{sigil}{name}");
                named.entry(key).or_insert_with(|| {
                    max = max.saturating_add(1);
                    max
                });
                check_index(max)?;
            }
            TokenKind::Eof => break,
            _ => {}
        }
    }
    let count = c_int::try_from(max).unwrap_or(c_int::MAX);
    let named = named
        .into_iter()
        .map(|(key, index)| (key, c_int::try_from(index).unwrap_or(c_int::MAX)))
        .collect();
    Ok((count, named))
}

/// The DML target and kind of a statement, if it is INSERT/UPDATE/DELETE.
fn dml_info(statement: &Statement) -> Option<(&str, DmlKind)> {
    match statement {
        Statement::Insert(insert) => Some((&insert.table, DmlKind::Insert)),
        Statement::Update(update) => Some((&update.table, DmlKind::Update)),
        Statement::Delete(delete) => Some((&delete.table, DmlKind::Delete)),
        _ => None,
    }
}

/// Whether a statement makes no direct changes to the database file
/// (`sqlite3_stmt_readonly`).
fn statement_readonly(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_)
        | Statement::Compound(_)
        | Statement::Begin(_)
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::Release(_)
        | Statement::RollbackTo(_)
        | Statement::Attach(_)
        | Statement::Detach(_)
        | Statement::Reindex { .. } => true,
        Statement::Pragma(pragma) => {
            let name = pragma.name.to_ascii_lowercase();
            // Oracle (SQLite 3.55.0): these pragmas are not readonly in
            // either read or set form.
            if matches!(name.as_str(), "journal_mode" | "wal_checkpoint") {
                return false;
            }
            pragma.value.is_none()
        }
        // EXPLAIN reports the readonlyness of the statement it describes.
        Statement::Explain { statement, .. } => statement_readonly(statement),
        _ => false,
    }
}

/// Whether a parsed statement has an explicit `RETURNING` list.
fn has_returning(statement: &Statement) -> bool {
    match statement {
        Statement::Insert(insert) => !insert.returning.is_empty(),
        Statement::Update(update) => !update.returning.is_empty(),
        Statement::Delete(delete) => !delete.returning.is_empty(),
        _ => false,
    }
}

/// Appends `RETURNING rowid` before a trailing semicolon.
fn append_returning(sql: &str) -> String {
    let trimmed = sql.trim_end();
    if let Some(stripped) = trimmed.strip_suffix(';') {
        format!("{} RETURNING rowid;", stripped.trim_end())
    } else {
        format!("{trimmed} RETURNING rowid")
    }
}

/// Whether `name` is an ordinary rowid table in the main schema.
///
/// Views (whose writes are intercepted by INSTEAD OF triggers),
/// `WITHOUT ROWID` tables and virtual tables have no usable `rowid` for a
/// `RETURNING` clause, so the FFI layer leaves them alone.
fn table_has_rowid(db: &mut sqlite3, name: &str) -> bool {
    let Some(pager) = db.pager.as_mut() else {
        return false;
    };
    let mut params = Params::new();
    params.push(Value::Text(name.to_owned()));
    let Ok(result) = executor::execute_with_params(
        pager,
        "SELECT type, sql FROM sqlite_master WHERE name = ?1",
        &params,
    ) else {
        return false;
    };
    let Some(row) = result.rows.first() else {
        return false;
    };
    let kind = row.first().map(Value::to_cli_string).unwrap_or_default();
    let definition = row
        .get(1)
        .map(Value::to_cli_string)
        .unwrap_or_default()
        .to_ascii_uppercase();
    kind == "table"
        && !definition.contains("WITHOUT ROWID")
        && !definition.contains("VIRTUAL TABLE")
}

/// Prepares a statement from the first SQL statement in `z_sql`
/// (`sqlite3_prepare_v2`).
///
/// On success `*pp_stmt` receives a statement (or NULL when the input holds
/// only whitespace/comments) and `*pz_tail` points just past the statement.
/// Column metadata becomes available after the first [`sqlite3_step`],
/// because the engine reports it as part of execution.
///
/// # Safety
///
/// `db` must be a live connection, `z_sql` must point to at least `n_byte`
/// readable bytes (or be NUL-terminated when `n_byte` is negative),
/// `pp_stmt` must be NULL or writable, and `pz_tail` must be NULL or
/// writable.
unsafe fn sqlite3_prepare_v2_inner(
    db: *mut sqlite3,
    z_sql: *const c_char,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    if db.is_null() || pp_stmt.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: pp_stmt is non-null and writable per the caller contract.
    unsafe { *pp_stmt = std::ptr::null_mut() };
    // SAFETY: db is a live handle per the caller contract.
    let db_ref = unsafe { &mut *db };
    if db_ref.pager.is_none() {
        db_ref.set_error(SQLITE_MISUSE, "database connection is not open");
        return SQLITE_MISUSE;
    }
    if z_sql.is_null() {
        db_ref.set_error(SQLITE_MISUSE, "SQL text is NULL");
        return SQLITE_MISUSE;
    }
    if !pz_tail.is_null() {
        // SAFETY: pz_tail is non-null and writable.
        unsafe { *pz_tail = z_sql };
    }

    // SAFETY: z_sql points to readable bytes per the caller contract.
    let raw = unsafe {
        if n_byte < 0 {
            CStr::from_ptr(z_sql).to_bytes()
        } else {
            slice::from_raw_parts(z_sql.cast::<u8>(), n_byte as usize)
        }
    };
    // SQL text cannot contain NUL; callers often pass sizeof(literal), which
    // includes the terminator.
    let length = raw.iter().position(|&byte| byte == 0).unwrap_or(raw.len());
    let bytes = &raw[..length];
    if let Some(max) = limit(db_ref, SQLITE_LIMIT_SQL_LENGTH)
        && max >= 0
        && bytes.len() > max as usize
    {
        return db_ref.report_error(SQLITE_TOOBIG, "string or blob too big");
    }

    let Ok(sql) = str::from_utf8(bytes) else {
        db_ref.set_error(SQLITE_ERROR, "SQL text is not valid UTF-8");
        return SQLITE_ERROR;
    };

    let end = scan_statement_end(bytes);
    if !pz_tail.is_null() {
        // SAFETY: end is within the buffer the caller gave us.
        unsafe { *pz_tail = z_sql.add(end) };
    }
    let statement_sql = &sql[..end];

    let tokens = match lexer::tokenize(statement_sql) {
        Ok(tokens) => tokens,
        Err(err) => {
            return db_ref.set_engine_error(&err);
        }
    };
    if tokens
        .iter()
        .all(|token| matches!(token.kind, TokenKind::Eof))
    {
        db_ref.clear_error();
        return SQLITE_OK;
    }

    let parsed = match parser::parse_statement(statement_sql) {
        Ok(statement) => statement,
        Err(err) => {
            let code = db_ref.set_engine_error(&err);
            // The engine reports the end of the offending token for
            // `near "X"` syntax errors; SQLite's sqlite3_error_offset()
            // reports its start, and -1 for incomplete input.
            if let rusty_sqlite::Error::Syntax { message, offset } = &err {
                if message == "incomplete input" {
                    db_ref.last_error_offset = -1;
                } else if message.starts_with("near \"") {
                    if let Some(token) = tokens
                        .iter()
                        .rev()
                        .find(|token| {
                            !matches!(token.kind, TokenKind::Eof) && token.end == *offset
                        })
                    {
                        db_ref.last_error_offset =
                            c_int::try_from(token.start).unwrap_or(c_int::MAX);
                    }
                }
            }
            return code;
        }
    };

    if let Err(code) = crate::authorize::check_authorizer(db_ref, &parsed) {
        return db_ref.visible_code(code);
    }
    if let Err((code, message)) = crate::limits::check_statement_limits(db_ref, &parsed) {
        return db_ref.report_error(code, message);
    }

    let (param_count, param_names) = match analyze_params(&tokens) {
        Ok(parameters) => parameters,
        Err(message) => {
            return db_ref.report_error(SQLITE_ERROR, message);
        }
    };
    if let Some(max) = limit(db_ref, SQLITE_LIMIT_VARIABLE_NUMBER)
        && max >= 0
        && param_count > max
    {
        return db_ref.report_error(
            SQLITE_ERROR,
            format!("variable number must be between ?1 and ?{max}"),
        );
    }

    // The engine reports no change count. For ordinary rowid tables, run the
    // DML with a hidden `RETURNING rowid` so both the affected-row count and
    // the last insert rowid can be recovered from its rows.
    let mut exec_sql = statement_sql.to_owned();
    let mut track_rows = false;
    let mut changes_hint = 0;
    let dml = dml_info(&parsed).map(|(_, kind)| kind);
    if let Some((table, _)) = dml_info(&parsed)
        && !has_returning(&parsed)
    {
        if table_has_rowid(db_ref, table) {
            let candidate = append_returning(&exec_sql);
            if let Ok(parsed_candidate) = parser::parse_statement(&candidate)
                && has_returning(&parsed_candidate)
            {
                exec_sql = candidate;
                track_rows = true;
            }
        }
        if !track_rows
            && let Statement::Insert(insert) = &parsed
            && insert.conflict.is_none()
            && insert.upserts.is_empty()
            && let InsertSource::Values(rows) = &insert.source
        {
            changes_hint = i64::try_from(rows.len()).unwrap_or(i64::MAX);
        }
    }

    let mut statement = Box::new(sqlite3_stmt::new(
        db,
        statement_sql.to_owned(),
        param_count,
        param_names,
    ));
    statement.exec_sql = exec_sql;
    statement.track_rows = track_rows;
    statement.dml = dml;
    statement.changes_hint = changes_hint;
    statement.readonly = statement_readonly(&parsed);
    let raw = Box::into_raw(statement);
    // Link the statement into the connection's registry so sqlite3_close can
    // refuse to free a connection with live statements and sqlite3_next_stmt
    // can walk them.
    // SAFETY: raw is a fresh heap allocation, db_ref is live, and pp_stmt is
    // writable per the caller contract.
    unsafe {
        (*raw).next = db_ref.stmts;
        if !db_ref.stmts.is_null() {
            (*db_ref.stmts).prev = raw;
        }
        db_ref.stmts = raw;
        *pp_stmt = raw;
    }
    db_ref.clear_error();
    SQLITE_OK
}

/// Panic-guarded `sqlite3_prepare_v2` entry point. A Rust panic from the
/// engine is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare_v2(
    db: *mut sqlite3,
    z_sql: *const c_char,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_prepare_v2_inner(db, z_sql, n_byte, pp_stmt, pz_tail)
    })
}

/// Prepares a statement (`sqlite3_prepare`), an alias of
/// [`sqlite3_prepare_v2`].
///
/// # Safety
///
/// See [`sqlite3_prepare_v2`].
unsafe fn sqlite3_prepare_inner(
    db: *mut sqlite3,
    z_sql: *const c_char,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_prepare_v2(db, z_sql, n_byte, pp_stmt, pz_tail) }
}

/// Panic-guarded `sqlite3_prepare` entry point. A Rust panic from the
/// engine is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_prepare_v2`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare(
    db: *mut sqlite3,
    z_sql: *const c_char,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_prepare_inner(db, z_sql, n_byte, pp_stmt, pz_tail)
    })
}

/// Prepares a statement with flags (`sqlite3_prepare_v3`).
///
/// The flags select statement caching and size hints, which are accepted and
/// ignored; behaviour equals [`sqlite3_prepare_v2`].
///
/// # Safety
///
/// See [`sqlite3_prepare_v2`].
unsafe fn sqlite3_prepare_v3_inner(
    db: *mut sqlite3,
    z_sql: *const c_char,
    n_byte: c_int,
    _flags: u32,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_prepare_v2(db, z_sql, n_byte, pp_stmt, pz_tail) }
}

/// Panic-guarded `sqlite3_prepare_v3` entry point. A Rust panic from the
/// engine is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_prepare_v2`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare_v3(
    db: *mut sqlite3,
    z_sql: *const c_char,
    n_byte: c_int,
    _flags: u32,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_prepare_v3_inner(db, z_sql, n_byte, _flags, pp_stmt, pz_tail)
    })
}

/// Shared body of the `sqlite3_prepare16*` family.
///
/// # Safety
///
/// `db` must be live, `z_sql` must point to `n_byte` readable bytes (or be
/// NUL-terminated when negative), and the output pointers follow the
/// [`sqlite3_prepare_v2`] contract but for UTF-16.
unsafe fn prepare16(
    db: *mut sqlite3,
    z_sql: *const c_void,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_void,
) -> c_int {
    if z_sql.is_null() {
        // SAFETY: prepare_v2 reports MISUSE for a NULL SQL pointer.
        return unsafe {
            sqlite3_prepare_v2(db, std::ptr::null(), 0, pp_stmt, std::ptr::null_mut())
        };
    }
    let length = if n_byte < 0 {
        let mut units = 0usize;
        loop {
            // Bound the NUL scan so a missing terminator cannot read past the
            // shared UTF-16 length cap.
            if !crate::utf16_scan_within_limit(units, crate::MAX_UTF16_UNITS) {
                if db.is_null() {
                    return SQLITE_TOOBIG;
                }
                // SAFETY: db is non-null and live per the prepare contract.
                let db_ref = unsafe { &mut *db };
                return db_ref.report_error(SQLITE_TOOBIG, "string or blob too big");
            }
            // SAFETY: z_sql is NUL-terminated UTF-16 per the caller contract.
            let unit = unsafe { z_sql.cast::<u16>().add(units).read() };
            if unit == 0 {
                break;
            }
            units += 1;
        }
        units * 2
    } else {
        n_byte as usize
    };
    if !length.is_multiple_of(2) {
        return SQLITE_ERROR;
    }
    // SAFETY: z_sql has length readable bytes per the caller contract.
    let bytes = unsafe { slice::from_raw_parts(z_sql.cast::<u8>(), length) };
    let Some(text) = utf16_to_utf8(bytes, crate::value::native_big_endian()) else {
        return SQLITE_ERROR;
    };
    let Ok(c_text) = CString::new(text) else {
        return SQLITE_ERROR;
    };
    let mut tail: *const c_char = std::ptr::null();
    // SAFETY: c_text is a valid NUL-terminated SQL string and db is live.
    let code = unsafe { sqlite3_prepare_v2(db, c_text.as_ptr(), -1, pp_stmt, &mut tail) };
    if !pz_tail.is_null() {
        let offset = if tail.is_null() {
            0
        } else {
            // SAFETY: tail points into c_text's buffer.
            unsafe { tail.offset_from(c_text.as_ptr()) }.max(0) as usize
        };
        let units = std::str::from_utf8(&c_text.as_bytes()[..offset])
            .map_or(0, |prefix| prefix.encode_utf16().count());
        // SAFETY: the UTF-16 input has at least `units` code units before the
        // tail position; z_sql is readable for `length` bytes.
        unsafe { *pz_tail = z_sql.cast::<u8>().add(units * 2).cast() };
    }
    code
}

/// Prepares a statement from UTF-16 SQL (`sqlite3_prepare16`).
///
/// # Safety
///
/// See the `sqlite3_prepare16_v2` contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare16(
    db: *mut sqlite3,
    z_sql: *const c_void,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_void,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        prepare16(db, z_sql, n_byte, pp_stmt, pz_tail)
    })
}

/// Prepares a statement from UTF-16 SQL (`sqlite3_prepare16_v2`).
///
/// # Safety
///
/// `db` must be live, `z_sql` must point to `n_byte` readable bytes (or be
/// NUL-terminated when negative), `pp_stmt` must be NULL or writable, and
/// `pz_tail` must be NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare16_v2(
    db: *mut sqlite3,
    z_sql: *const c_void,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_void,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        prepare16(db, z_sql, n_byte, pp_stmt, pz_tail)
    })
}

/// Prepares a statement from UTF-16 SQL with flags (`sqlite3_prepare16_v3`).
///
/// Flags are accepted and ignored.
///
/// # Safety
///
/// See [`sqlite3_prepare16_v2`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare16_v3(
    db: *mut sqlite3,
    z_sql: *const c_void,
    n_byte: c_int,
    _flags: u32,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_void,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        prepare16(db, z_sql, n_byte, pp_stmt, pz_tail)
    })
}

/// Executes a prepared statement (`sqlite3_step`).
///
/// Returns `SQLITE_ROW` for each result row and `SQLITE_DONE` at the end.
/// Errors are reported once and repeated on further calls until reset.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_step_inner(stmt: *mut sqlite3_stmt) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return SQLITE_MISUSE;
    };
    if stmt.db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: the connection outlives its statements per the C API contract.
    let interrupted = unsafe {
        (*stmt.db)
            .interrupted
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    if interrupted {
        // SAFETY: as above.
        let db = unsafe { &mut *stmt.db };
        db.interrupted
            .store(false, std::sync::atomic::Ordering::Relaxed);
        db.set_error(SQLITE_INTERRUPT, "interrupted");
        stmt.failed = true;
        stmt.last_code = SQLITE_INTERRUPT;
        return SQLITE_INTERRUPT;
    }
    if stmt.failed {
        return stmt.last_code;
    }
    if stmt.done {
        return SQLITE_DONE;
    }
    stmt.runs = stmt.runs.saturating_add(1);

    if !stmt.executed {
        let params = stmt.build_params();
        let sql = stmt.exec_sql.clone();
        // SAFETY: the connection outlives its statements per the C API
        // contract; stmt.db was set from a live handle at prepare time.
        let db = unsafe { &mut *stmt.db };
        let stmt_pointer = (stmt as *mut sqlite3_stmt).cast::<c_void>();
        db.trace(
            SQLITE_TRACE_STMT,
            stmt_pointer,
            stmt.sql_c.as_ptr().cast_mut().cast(),
        );
        db.trace_statement(stmt.sql_c.as_ptr());
        crate::session::refresh_sessions(db);
        let started = std::time::Instant::now();
        let mut wait = BusyWait::new();
        let outcome = loop {
            let Some(pager) = db.pager.as_mut() else {
                return SQLITE_MISUSE;
            };
            pager.reset_scan_stats();
            match executor::execute_with_params(pager, &sql, &params) {
                Err(err) if code_for(&err) == crate::SQLITE_BUSY => {
                    if db.interrupted.load(std::sync::atomic::Ordering::Relaxed) {
                        break Err(rusty_sqlite::Error::Interrupted);
                    }
                    if retry_busy(db, &mut wait) {
                        continue;
                    }
                    if db.interrupted.load(std::sync::atomic::Ordering::Relaxed) {
                        break Err(rusty_sqlite::Error::Interrupted);
                    }
                    break Err(err);
                }
                other => break other,
            }
        };
        let mut elapsed = i64::try_from(started.elapsed().as_nanos()).unwrap_or(i64::MAX);
        db.trace(
            SQLITE_TRACE_PROFILE,
            stmt_pointer,
            (&raw mut elapsed).cast(),
        );
        db.profile_statement(stmt.sql_c.as_ptr(), u64::try_from(elapsed).unwrap_or(u64::MAX));
        match outcome {
            Ok(result) => {
                let returning = !result.columns.is_empty();
                let row_count = i64::try_from(result.rows.len()).unwrap_or(i64::MAX);
                let rowid_index = result
                    .columns
                    .iter()
                    .position(|name| name.eq_ignore_ascii_case("rowid"));
                if stmt.dml == Some(DmlKind::Insert)
                    && let Some(rowid) = rowid_index.and_then(|index| {
                        result
                            .rows
                            .last()
                            .and_then(|row| row.get(index))
                            .map(value_to_i64)
                    })
                {
                    db.last_insert_rowid = rowid;
                }
                if stmt.track_rows {
                    // Rows exist only to observe the change count.
                    db.changes = row_count;
                    db.total_changes = db.total_changes.saturating_add(row_count);
                    stmt.rows.clear();
                    stmt.column_names.clear();
                    stmt.column_names16.clear();
                    stmt.next_row = 0;
                    stmt.executed = true;
                    stmt.done = true;
                } else {
                    if stmt.dml.is_some() {
                        let changes = if returning {
                            row_count
                        } else {
                            stmt.changes_hint
                        };
                        db.changes = changes;
                        db.total_changes = db.total_changes.saturating_add(changes);
                    }
                    stmt.column_names = result.columns.iter().map(cstring).collect();
                    stmt.column_names16 = result
                        .columns
                        .iter()
                        .map(|name| utf16_native_nul(name))
                        .collect();
                    stmt.rows = result.rows;
                    stmt.next_row = 0;
                    stmt.executed = true;
                    stmt.done = stmt.rows.is_empty();
                }
            }
            Err(err) => {
                if code_for(&err) == SQLITE_INTERRUPT {
                    // The interrupt has taken effect; clear it so the next
                    // statement runs normally and `sqlite3_is_interrupted`
                    // reports false again.
                    db.interrupted
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                }
                let visible = db.set_engine_error(&err);
                if db.last_error_offset < 0
                    && stmt.readonly
                    && let rusty_sqlite::Error::NoSuchColumn(name) = &err
                    && let Some(offset) = identifier_offset(&stmt.sql, name)
                {
                    db.last_error_offset = c_int::try_from(offset).unwrap_or(c_int::MAX);
                }
                let code = db.last_code;
                stmt.failed = true;
                stmt.executed = true;
                stmt.last_code = code;
                return visible;
            }
        }
    }

    if stmt.next_row < stmt.rows.len() {
        // An interrupt also stops a statement that is midway through a
        // result set.
        // SAFETY: the connection outlives its statements per the C API.
        let interrupted = unsafe {
            (*stmt.db)
                .interrupted
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        if interrupted {
            // SAFETY: as above.
            let db = unsafe { &mut *stmt.db };
            db.interrupted
                .store(false, std::sync::atomic::Ordering::Relaxed);
            db.set_error(SQLITE_INTERRUPT, "interrupted");
            stmt.failed = true;
            stmt.last_code = SQLITE_INTERRUPT;
            return SQLITE_INTERRUPT;
        }
        let index = stmt.next_row;
        stmt.next_row += 1;
        stmt.current = Some(index);
        stmt.refresh_caches();
        // The row is fully readable when the trace callback runs.
        // SAFETY: the connection outlives its statements per the C API.
        let db = unsafe { &mut *stmt.db };
        db.trace(
            SQLITE_TRACE_ROW,
            (stmt as *mut sqlite3_stmt).cast(),
            std::ptr::null_mut(),
        );
        SQLITE_ROW
    } else {
        stmt.done = true;
        stmt.current = None;
        SQLITE_DONE
    }
}

/// Panic-guarded `sqlite3_step` entry point. A Rust panic from the engine is
/// converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_step(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_step_inner(stmt)
    })
}

/// Destroys a prepared statement (`sqlite3_finalize`).
///
/// Returns the statement's last result code, or `SQLITE_OK`. A NULL handle is
/// accepted and returns `SQLITE_OK`.
///
/// # Safety
///
/// `stmt` must be NULL or a pointer from `sqlite3_prepare_v2` that has not
/// been finalized yet.
/// Panic-guarded `sqlite3_finalize` entry point. A Rust panic from the engine is
/// converted to `SQLITE_OK` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_finalize(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(SQLITE_OK, || unsafe {
        sqlite3_finalize_inner(stmt)
    })
}

/// Destroys a prepared statement (`sqlite3_finalize`).
///
/// Returns the statement's last result code, or `SQLITE_OK`. A NULL handle is
/// accepted and returns `SQLITE_OK`.
///
/// # Safety
///
/// `stmt` must be NULL or a pointer from `sqlite3_prepare_v2` that has not
/// been finalized yet.
unsafe fn sqlite3_finalize_inner(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return SQLITE_OK;
    }
    // SAFETY: stmt came from Box::into_raw and is finalized once.
    let statement = unsafe { Box::from_raw(stmt) };
    let code = if statement.failed {
        statement.last_code
    } else {
        SQLITE_OK
    };
    let db = statement.db;
    // Unlink from the connection's statement registry.
    let visible = if db.is_null() {
        code
    } else {
        // SAFETY: the connection outlives its statements per the C contract.
        let handle = unsafe { &mut *db };
        if statement.prev.is_null() {
            handle.stmts = statement.next;
        } else {
            // SAFETY: prev is a live statement of the same connection.
            unsafe { (*statement.prev).next = statement.next };
        }
        if !statement.next.is_null() {
            // SAFETY: next is a live statement of the same connection.
            unsafe { (*statement.next).prev = statement.prev };
        }
        // If this statement is the one `sqlite3_exec_inner` is currently
        // stepping, its row callback rediscovered and finalized it. Flag
        // that on the connection (which outlives the statement freed below)
        // so exec can stop without touching the dangling pointer.
        if handle.exec_active_stmt == stmt {
            handle.exec_stmt_finalized = true;
        }
        let visible = handle.visible_code(code);
        if code == SQLITE_OK {
            handle.clear_error();
        }
        visible
    };
    drop(statement);
    // A connection closed with sqlite3_close_v2 is freed when the last
    // statement goes away.
    // SAFETY: db is still live (zombie) or was a normal connection that the
    // caller has not freed while this statement existed.
    unsafe { crate::db::finish_zombie(db) };
    visible
}

/// Resets a statement so it can run again (`sqlite3_reset`).
///
/// Bound parameters are kept. Returns the error code of the most recent
/// step (if any), like SQLite. A NULL statement is a no-op that returns
/// `SQLITE_OK`, as SQLite does.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
unsafe fn sqlite3_reset_inner(stmt: *mut sqlite3_stmt) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return SQLITE_OK;
    };
    let code = if stmt.db.is_null() {
        stmt.last_code
    } else {
        // SAFETY: the connection outlives its statements per the C API contract.
        unsafe { (*stmt.db).visible_code(stmt.last_code) }
    };
    stmt.rows.clear();
    stmt.next_row = 0;
    stmt.current = None;
    stmt.executed = false;
    stmt.done = false;
    stmt.failed = false;
    stmt.last_code = SQLITE_OK;
    stmt.column_names.clear();
    stmt.column_names16.clear();
    stmt.text_cache.clear();
    stmt.text16_cache.clear();
    stmt.blob_cache.clear();
    stmt.value_cache.clear();
    stmt.scan_cache.clear();
    code
}

/// Panic-guarded `sqlite3_reset` entry point. A Rust panic from the engine is
/// converted to `SQLITE_OK` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_reset(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(SQLITE_OK, || unsafe {
        sqlite3_reset_inner(stmt)
    })
}

unsafe fn sqlite3_column_count_inner(stmt: *mut sqlite3_stmt) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return 0;
    };
    c_int::try_from(stmt.column_names.len()).unwrap_or(c_int::MAX)
}

/// Panic-guarded `sqlite3_column_count` entry point. A Rust panic from the engine is
/// converted to 0 instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_count(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe {
        sqlite3_column_count_inner(stmt)
    })
}

/// Name of result column `index` (`sqlite3_column_name`).
///
/// The pointer is owned by the statement. Returns NULL when out of range.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_name_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null();
    };
    usize::try_from(index)
        .ok()
        .and_then(|index| stmt.column_names.get(index))
        .map_or(std::ptr::null(), |name| name.as_ptr())
}

/// Panic-guarded `sqlite3_column_name` entry point. A Rust panic from the engine is
/// converted to NULL instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_name_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_name(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_column_name_inner(stmt, index)
    })
}

/// UTF-16 name of result column `index` (`sqlite3_column_name16`).
///
/// The bytes are in the platform byte order and owned by the statement.
/// Returns NULL when out of range.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_name16_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null();
    };
    usize::try_from(index)
        .ok()
        .and_then(|index| stmt.column_names16.get(index))
        .map_or(std::ptr::null(), |name| name.as_ptr().cast::<c_void>())
}

/// Panic-guarded `sqlite3_column_name16` entry point. A Rust panic from the engine is
/// converted to NULL instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_name16_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_name16(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_column_name16_inner(stmt, index)
    })
}

/// Storage class of result column `index` (`sqlite3_column_type`).
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_type_inner(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return SQLITE_NULL;
    };
    match stmt.value_at(index) {
        Some(Value::Integer(_)) => SQLITE_INTEGER,
        Some(Value::Real(_)) => SQLITE_FLOAT,
        Some(Value::Text(_)) => SQLITE_TEXT,
        Some(Value::Blob(_)) => SQLITE_BLOB,
        Some(Value::Null) | None => SQLITE_NULL,
    }
}

/// Panic-guarded `sqlite3_column_type` entry point. A Rust panic from the engine is
/// converted to 0 instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_type_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_type(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe {
        sqlite3_column_type_inner(stmt, index)
    })
}

/// Text form of result column `index` (`sqlite3_column_text`).
///
/// Valid until the next step/reset/finalize. NULL for SQL NULL or an
/// out-of-range index.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_text_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null();
    };
    usize::try_from(index)
        .ok()
        .and_then(|index| stmt.text_cache.get(index))
        .and_then(Option::as_ref)
        .map_or(std::ptr::null(), |bytes| bytes.as_ptr().cast::<c_char>())
}

/// Panic-guarded `sqlite3_column_text` entry point. A Rust panic from the engine is
/// converted to NULL instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_text_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_text(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_column_text_inner(stmt, index)
    })
}

/// UTF-16 text form of result column `index` (`sqlite3_column_text16`).
///
/// The bytes are in the platform byte order and NUL-terminated. Valid until
/// the next step/reset/finalize. NULL for SQL NULL or an out-of-range index.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_text16_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null();
    };
    usize::try_from(index)
        .ok()
        .and_then(|index| stmt.text16_cache.get(index))
        .and_then(Option::as_ref)
        .map_or(std::ptr::null(), |bytes| bytes.as_ptr().cast::<c_void>())
}

/// Panic-guarded `sqlite3_column_text16` entry point. A Rust panic from the engine is
/// converted to NULL instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_text16_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_text16(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_column_text16_inner(stmt, index)
    })
}

/// Blob form of result column `index` (`sqlite3_column_blob`).
///
/// Returns bytes for BLOB and TEXT columns and NULL otherwise.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_blob_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null();
    };
    usize::try_from(index)
        .ok()
        .and_then(|index| stmt.blob_cache.get(index))
        .and_then(Option::as_ref)
        .map_or(std::ptr::null(), |bytes| bytes.as_ptr().cast::<c_void>())
}

/// Panic-guarded `sqlite3_column_blob` entry point. A Rust panic from the engine is
/// converted to NULL instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_blob_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_blob(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_column_blob_inner(stmt, index)
    })
}

/// Size in bytes of result column `index` (`sqlite3_column_bytes`).
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_bytes_inner(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return 0;
    };
    let length = usize::try_from(index)
        .ok()
        .and_then(|index| stmt.text_cache.get(index))
        .and_then(Option::as_ref)
        .map_or(0, |bytes| bytes.len().saturating_sub(1));
    c_int::try_from(length).unwrap_or(c_int::MAX)
}

/// Panic-guarded `sqlite3_column_bytes` entry point. A Rust panic from the engine is
/// converted to 0 instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_bytes_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_bytes(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe {
        sqlite3_column_bytes_inner(stmt, index)
    })
}

/// Size in bytes of the UTF-16 form of result column `index`
/// (`sqlite3_column_bytes16`), excluding the terminator.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_bytes16_inner(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return 0;
    };
    let length = usize::try_from(index)
        .ok()
        .and_then(|index| stmt.text16_cache.get(index))
        .and_then(Option::as_ref)
        .map_or(0, |bytes| bytes.len().saturating_sub(2));
    c_int::try_from(length).unwrap_or(c_int::MAX)
}

/// Panic-guarded `sqlite3_column_bytes16` entry point. A Rust panic from the engine is
/// converted to 0 instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_bytes16_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_bytes16(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe {
        sqlite3_column_bytes16_inner(stmt, index)
    })
}

/// 32-bit integer value of result column `index` (`sqlite3_column_int`).
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_int_inner(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return 0;
    };
    stmt.value_at(index)
        .map_or(0, |value| value_to_i64(value) as c_int)
}

/// Panic-guarded `sqlite3_column_int` entry point. A Rust panic from the engine is
/// converted to 0 instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_int_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_int(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe {
        sqlite3_column_int_inner(stmt, index)
    })
}

/// 64-bit integer value of result column `index` (`sqlite3_column_int64`).
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_int64_inner(stmt: *mut sqlite3_stmt, index: c_int) -> i64 {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return 0;
    };
    stmt.value_at(index).map_or(0, value_to_i64)
}

/// Panic-guarded `sqlite3_column_int64` entry point. A Rust panic from the engine is
/// converted to 0 instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_int64_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_int64(stmt: *mut sqlite3_stmt, index: c_int) -> i64 {
    crate::ffi_catch_unwind(0, || unsafe {
        sqlite3_column_int64_inner(stmt, index)
    })
}

/// Double value of result column `index` (`sqlite3_column_double`).
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_double_inner(stmt: *mut sqlite3_stmt, index: c_int) -> f64 {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return 0.0;
    };
    stmt.value_at(index).map_or(0.0, value_to_f64)
}

/// Panic-guarded `sqlite3_column_double` entry point. A Rust panic from the engine is
/// converted to 0.0 instead of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same contract as `sqlite3_column_double_inner`:
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_double(stmt: *mut sqlite3_stmt, index: c_int) -> f64 {
    crate::ffi_catch_unwind(0.0, || unsafe {
        sqlite3_column_double_inner(stmt, index)
    })
}

/// Value handle for result column `index` (`sqlite3_column_value`).
///
/// The pointer is owned by the statement and stays valid until the next
/// step/reset/finalize; do not free it. Use `sqlite3_value_dup` to keep a copy.
/// Returns NULL for an out-of-range index or before the first row.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
unsafe fn sqlite3_column_value_inner(stmt: *mut sqlite3_stmt, index: c_int) -> *mut sqlite3_value {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null_mut();
    };
    usize::try_from(index)
        .ok()
        .and_then(|index| stmt.value_cache.get_mut(index))
        .map_or(std::ptr::null_mut(), std::ptr::from_mut)
}

/// Panic-guarded `sqlite3_column_value` entry point. A Rust panic from the engine is
/// converted to `std::ptr::null_mut()` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_value(stmt: *mut sqlite3_stmt, index: c_int) -> *mut sqlite3_value {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_column_value_inner(stmt, index)
    })
}

/// Declared type of result column `index` (`sqlite3_column_decltype`).
///
/// The engine's result metadata carries only column names, not declared
/// types, so this returns NULL for every column (SQLite also returns NULL for
/// expressions). Documented limitation until the engine exposes types.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_column_decltype_inner(stmt: *mut sqlite3_stmt, index: c_int) -> *const c_char {
    let _ = (stmt, index);
    std::ptr::null()
}

/// Panic-guarded `sqlite3_column_decltype` entry point. A Rust panic from the engine is
/// converted to `std::ptr::null()` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_decltype(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_column_decltype_inner(stmt, index)
    })
}

/// Name of the database result column `index` came from
/// (`sqlite3_column_database_name`).
///
/// Only the main database is addressable for statement results today, so a
/// valid column index returns `"main"`.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
unsafe fn sqlite3_column_database_name_inner(stmt: *mut sqlite3_stmt, index: c_int) -> *const c_char {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null();
    };
    let in_range = usize::try_from(index).is_ok_and(|index| index < stmt.column_names.len());
    if in_range {
        c"main".as_ptr()
    } else {
        std::ptr::null()
    }
}

/// Panic-guarded `sqlite3_column_database_name` entry point. A Rust panic from the engine is
/// converted to `std::ptr::null()` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_database_name(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_column_database_name_inner(stmt, index)
    })
}

/// Table name of result column `index` (`sqlite3_column_table_name`).
///
/// The engine does not track the source table of each result column, so this
/// returns NULL. Documented limitation.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_column_table_name`].
unsafe fn sqlite3_column_table_name_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    let _ = (stmt, index);
    std::ptr::null()
}

/// Panic-guarded `sqlite3_column_table_name` entry point. A Rust panic from the
/// engine is converted to `std::ptr::null()` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_column_table_name`].
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_table_name(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_column_table_name_inner(stmt, index)
    })
}

/// Cached UTF-16 form of the main database name.
static MAIN_NAME16: OnceLock<Vec<u8>> = OnceLock::new();

unsafe fn sqlite3_column_database_name16_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    // SAFETY: forwarded contract; the UTF-8 variant checks the handle.
    if unsafe { sqlite3_column_database_name_inner(stmt, index) }.is_null() {
        return std::ptr::null();
    }
    MAIN_NAME16
        .get_or_init(|| utf16_native_nul("main"))
        .as_ptr()
        .cast()
}

/// UTF-16 name of the database result column `index` came from
/// (`sqlite3_column_database_name16`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_column_database_name16_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_database_name16(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_column_database_name16_inner(stmt, index)
    })
}

unsafe fn sqlite3_column_decltype16_inner(
    _stmt: *mut sqlite3_stmt,
    _index: c_int,
) -> *const c_void {
    std::ptr::null()
}

/// Declared type of result column `index` as UTF-16
/// (`sqlite3_column_decltype16`).
///
/// The engine does not track declared types, so this returns NULL.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_column_decltype16_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_decltype16(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_column_decltype16_inner(stmt, index)
    })
}

unsafe fn sqlite3_column_table_name16_inner(
    _stmt: *mut sqlite3_stmt,
    _index: c_int,
) -> *const c_void {
    std::ptr::null()
}

/// Table name of result column `index` as UTF-16
/// (`sqlite3_column_table_name16`).
///
/// The engine does not track result-column origin metadata, so this returns
/// NULL.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_column_table_name16_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_table_name16(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_column_table_name16_inner(stmt, index)
    })
}

unsafe fn sqlite3_column_origin_name16_inner(
    _stmt: *mut sqlite3_stmt,
    _index: c_int,
) -> *const c_void {
    std::ptr::null()
}

/// Origin column name of result column `index` as UTF-16
/// (`sqlite3_column_origin_name16`).
///
/// The engine does not track result-column origin metadata, so this returns
/// NULL.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_column_origin_name16_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_origin_name16(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_void {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_column_origin_name16_inner(stmt, index)
    })
}

unsafe fn sqlite3_column_origin_name_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    let _ = (stmt, index);
    std::ptr::null()
}

/// Origin column name of result column `index` (`sqlite3_column_origin_name`).
///
/// The engine does not track origin metadata, so this returns NULL.
/// Documented limitation.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_column_origin_name_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_origin_name(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_column_origin_name_inner(stmt, index)
    })
}

unsafe fn sqlite3_data_count_inner(stmt: *mut sqlite3_stmt) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return 0;
    };
    if stmt.current.is_none() {
        return 0;
    }
    c_int::try_from(stmt.column_names.len()).unwrap_or(c_int::MAX)
}

/// Number of columns available in the current row (`sqlite3_data_count`).
///
/// Returns 0 when no row is current (before the first `sqlite3_step` or after
/// `SQLITE_DONE`), unlike `sqlite3_column_count`, which reports the statement's
/// output width once it has executed.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_data_count_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_data_count(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_data_count_inner(stmt) })
}

unsafe fn sqlite3_sql_inner(stmt: *mut sqlite3_stmt) -> *const c_char {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null();
    };
    stmt.sql_c.as_ptr()
}

/// The SQL text used to create a statement (`sqlite3_sql`).
///
/// Returns the text exactly as passed to `sqlite3_prepare_v2`, even when the
/// FFI layer executed a rewritten statement internally.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_sql_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_sql(stmt: *mut sqlite3_stmt) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe { sqlite3_sql_inner(stmt) })
}

unsafe fn sqlite3_expanded_sql_inner(stmt: *mut sqlite3_stmt) -> *mut c_char {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null_mut();
    };
    expanded_sql(stmt).map_or(std::ptr::null_mut(), |text| {
        alloc_bytes(text.as_bytes_with_nul())
    })
}

/// SQL text with bound parameters expanded into literals
/// (`sqlite3_expanded_sql`).
///
/// The returned string is allocated by this crate and must be released with
/// [`crate::sqlite3_free`]. REAL values use Rust's shortest round-trip
/// formatting, which can differ from SQLite's text form (documented
/// limitation). Returns NULL on a NULL handle or an interior NUL.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_expanded_sql_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_expanded_sql(stmt: *mut sqlite3_stmt) -> *mut c_char {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_expanded_sql_inner(stmt)
    })
}

/// Renders the statement's SQL with its bound parameters substituted.
fn expanded_sql(stmt: &sqlite3_stmt) -> Option<CString> {
    let tokens = lexer::tokenize(&stmt.sql).ok()?;
    let mut out = String::new();
    let mut last = 0usize;
    let mut max = 0u32;
    let mut named: HashMap<String, u32> = HashMap::new();
    for token in &tokens {
        let TokenKind::Parameter(parameter) = &token.kind else {
            continue;
        };
        let index = match parameter {
            ParameterToken::Question => {
                max = max.saturating_add(1);
                max
            }
            ParameterToken::Numbered(number) => {
                max = max.max(*number);
                *number
            }
            ParameterToken::Named { sigil, name } => {
                let key = format!("{sigil}{name}");
                if let Some(index) = named.get(&key) {
                    *index
                } else {
                    max = max.saturating_add(1);
                    named.insert(key, max);
                    max
                }
            }
        };
        out.push_str(&stmt.sql[last..token.start]);
        let value = usize::try_from(index)
            .ok()
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| stmt.slots.get(index))
            .and_then(Option::as_ref);
        out.push_str(&literal_sql(value));
        last = token.end;
    }
    out.push_str(&stmt.sql[last..]);
    CString::new(out).ok()
}

/// Renders one value as a SQL literal for `sqlite3_expanded_sql`.
fn literal_sql(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "NULL".to_owned(),
        Some(Value::Integer(integer)) => integer.to_string(),
        Some(Value::Real(real)) => {
            if real.is_nan() {
                "NULL".to_owned()
            } else if *real == f64::INFINITY {
                "9e999".to_owned()
            } else if *real == f64::NEG_INFINITY {
                "-9e999".to_owned()
            } else if real.fract() == 0.0 && real.abs() < 1e15 {
                format!("{real:.1}")
            } else {
                format!("{real}")
            }
        }
        Some(Value::Text(text)) => format!("'{}'", text.replace('\'', "''")),
        Some(Value::Blob(blob)) => {
            let mut out = String::from("X'");
            for byte in blob {
                out.push_str(&format!("{byte:02X}"));
            }
            out.push('\'');
            out
        }
    }
}

/// Stores `value` at 1-based parameter `index`.
fn bind_value(stmt: &mut sqlite3_stmt, index: c_int, value: Value) -> c_int {
    if index < 1 || index > stmt.param_count {
        return SQLITE_RANGE;
    }
    let db = stmt.db;
    if !db.is_null()
        && let Some(max) = limit(unsafe { &*db }, SQLITE_LIMIT_LENGTH)
        && max >= 0
    {
        let length = match &value {
            Value::Text(text) => text.len(),
            Value::Blob(blob) => blob.len(),
            Value::Null | Value::Integer(_) | Value::Real(_) => 0,
        };
        if length > max as usize {
            return set_error(stmt, SQLITE_TOOBIG, "string or blob too big");
        }
    }
    stmt.clear_pointer(index);
    let slot = (index - 1) as usize;
    if let Some(entry) = stmt.slots.get_mut(slot) {
        *entry = Some(value);
        SQLITE_OK
    } else {
        SQLITE_RANGE
    }
}

unsafe fn sqlite3_bind_pointer_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    pointer: *mut c_void,
    _type_name: *const c_char,
    destructor: sqlite3_destructor_type,
) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        // SAFETY: SQLite invokes the destructor even when the bind fails.
        unsafe { crate::invoke_destructor(pointer, destructor) };
        return SQLITE_MISUSE;
    };
    if index < 1 || index > stmt.param_count {
        // SAFETY: SQLite invokes the destructor even when the bind fails.
        unsafe { crate::invoke_destructor(pointer, destructor) };
        return SQLITE_RANGE;
    }
    stmt.clear_pointer(index);
    let slot = (index - 1) as usize;
    stmt.slots[slot] = Some(Value::Null);
    stmt.pointers[slot] = Some((pointer, destructor));
    SQLITE_OK
}

/// Binds an application pointer to parameter `index` (`sqlite3_bind_pointer`).
///
/// The pointer and its destructor are stored on the statement; the engine's
/// value model has no pointer type, so the SQL parameter evaluates to NULL.
/// The destructor runs when the binding is replaced, cleared, or the statement
/// is finalized. The engine's value model has no pointer type, so the pointer
/// cannot be observed by a SQL callback (see `sqlite3_value_pointer`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_bind_pointer_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_pointer(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    pointer: *mut c_void,
    type_name: *const c_char,
    destructor: sqlite3_destructor_type,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_bind_pointer_inner(stmt, index, pointer, type_name, destructor)
    })
}

/// Binds SQL NULL to parameter `index` (`sqlite3_bind_null`).
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_bind_null_inner(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    match unsafe { stmt_mut(stmt) } {
        Some(stmt) => bind_value(stmt, index, Value::Null),
        None => SQLITE_MISUSE,
    }
}

/// Panic-guarded `sqlite3_bind_null` entry point. A Rust panic from the engine is
/// converted to `SQLITE_MISUSE` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_null(stmt: *mut sqlite3_stmt, index: c_int) -> c_int {
    crate::ffi_catch_unwind(SQLITE_MISUSE, || unsafe {
        sqlite3_bind_null_inner(stmt, index)
    })
}

/// Binds a 32-bit integer (`sqlite3_bind_int`).
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_bind_int_inner(stmt: *mut sqlite3_stmt, index: c_int, value: c_int) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    match unsafe { stmt_mut(stmt) } {
        Some(stmt) => bind_value(stmt, index, Value::Integer(i64::from(value))),
        None => SQLITE_MISUSE,
    }
}

/// Panic-guarded `sqlite3_bind_int` entry point. A Rust panic from the engine is
/// converted to `SQLITE_MISUSE` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_int(stmt: *mut sqlite3_stmt, index: c_int, value: c_int) -> c_int {
    crate::ffi_catch_unwind(SQLITE_MISUSE, || unsafe {
        sqlite3_bind_int_inner(stmt, index, value)
    })
}

/// unsafe fn sqlite3_bind_int64_inner(stmt: *mut sqlite3_stmt, index: c_int, value: i64) -> c_int {
unsafe fn sqlite3_bind_int64_inner(stmt: *mut sqlite3_stmt, index: c_int, value: i64) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    match unsafe { stmt_mut(stmt) } {
        Some(stmt) => bind_value(stmt, index, Value::Integer(value)),
        None => SQLITE_MISUSE,
    }
}

/// Panic-guarded `sqlite3_bind_int64` entry point. A Rust panic from the engine is
/// converted to `SQLITE_MISUSE` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_int64(stmt: *mut sqlite3_stmt, index: c_int, value: i64) -> c_int {
    crate::ffi_catch_unwind(SQLITE_MISUSE, || unsafe {
        sqlite3_bind_int64_inner(stmt, index, value)
    })
}

/// Binds a double (`sqlite3_bind_double`).
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_bind_double_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    value: f64,
) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    match unsafe { stmt_mut(stmt) } {
        Some(stmt) => bind_value(stmt, index, Value::Real(value)),
        None => SQLITE_MISUSE,
    }
}

/// Panic-guarded `sqlite3_bind_double` entry point. A Rust panic from the engine is
/// converted to `SQLITE_MISUSE` instead of unwinding across the C ABI.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_double(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    value: f64,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_MISUSE, || unsafe {
        sqlite3_bind_double_inner(stmt, index, value)
    })
}

/// Binds UTF-8 text (`sqlite3_bind_text`).
///
/// `n` is the byte count, or negative to use the NUL terminator. The bytes
/// are always copied, then a custom `destructor` is invoked (even when the
/// bind fails), matching SQLite. `SQLITE_STATIC` and `SQLITE_TRANSIENT` are
/// never invoked and a NULL pointer binds NULL. Non-UTF-8 text is refused
/// with `SQLITE_ERROR` because the engine stores text as Rust `String`.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement; `text` must be NULL or
/// point to at least `n` readable bytes (or a NUL-terminated string when
/// `n` is negative).
unsafe fn sqlite3_bind_text_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    text: *const c_char,
    n: c_int,
    destructor: sqlite3_destructor_type,
) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return SQLITE_MISUSE;
    };
    let result = (|| -> c_int {
        if text.is_null() {
            return bind_value(stmt, index, Value::Null);
        }
        // SAFETY: text points to readable bytes per the caller contract.
        let bytes = unsafe {
            if n < 0 {
                CStr::from_ptr(text).to_bytes()
            } else {
                slice::from_raw_parts(text.cast::<u8>(), n as usize)
            }
        };
        match str::from_utf8(bytes) {
            Ok(text) => bind_value(stmt, index, Value::Text(text.to_owned())),
            Err(_) => set_error(stmt, SQLITE_ERROR, "bound text is not valid UTF-8"),
        }
    })();
    // SAFETY: the bytes were copied (or the bind failed); SQLite's contract
    // requires the destructor to run even on failure. NULL and SQLITE_TRANSIENT
    // are excluded by the helper.
    unsafe { crate::invoke_destructor(text.cast_mut().cast(), destructor) };
    result
}

/// Panic-guarded `sqlite3_bind_text` entry point. A Rust panic from the engine is
/// converted to `SQLITE_MISUSE` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract: `stmt` must be NULL or a live
/// prepared statement; `text` must be NULL or point to at least `n` readable
/// bytes (or a NUL-terminated string when `n` is negative).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_text(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    text: *const c_char,
    n: c_int,
    destructor: sqlite3_destructor_type,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_MISUSE, || unsafe {
        sqlite3_bind_text_inner(stmt, index, text, n, destructor)
    })
}

/// Binds UTF-16 text in the platform byte order (`sqlite3_bind_text16`).
///
/// `n` is the byte count, or negative to stop at the first NUL code unit.
/// The text is converted to UTF-8 and stored through the engine's UTF-8 text
/// type; invalid surrogate pairs are refused with `SQLITE_ERROR`. The bytes
/// are copied, then a custom `destructor` is invoked, like
/// [`sqlite3_bind_text`].
///
/// # Safety
///
/// Callers must uphold the inner contract: `stmt` must be NULL or a live
/// prepared statement; `text` must be NULL or point to at least `n` readable
/// bytes (or a NUL-terminated UTF-16 string when `n` is negative).
unsafe fn sqlite3_bind_text16_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    text: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) -> c_int {
    let result = (|| -> c_int {
        // SAFETY: stmt is NULL or valid per the caller contract.
        let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
            return SQLITE_MISUSE;
        };
        if text.is_null() {
            return bind_value(stmt, index, Value::Null);
        }
        // SAFETY: text points to readable bytes per the caller contract.
        let bytes = unsafe {
            if n < 0 {
                let mut units = 0usize;
                loop {
                    // Bound the NUL scan; a missing terminator is reported as
                    // too big instead of causing an unbounded read.
                    if !crate::utf16_scan_within_limit(units, crate::MAX_UTF16_UNITS) {
                        return set_error(stmt, SQLITE_TOOBIG, "string or blob too big");
                    }
                    let length = units * 2;
                    let unit = slice::from_raw_parts(text.cast::<u8>().add(length), 2);
                    if unit[0] == 0 && unit[1] == 0 {
                        break;
                    }
                    units += 1;
                }
                slice::from_raw_parts(text.cast::<u8>(), units * 2)
            } else {
                slice::from_raw_parts(text.cast::<u8>(), n as usize)
            }
        };
        let big_endian = cfg!(target_endian = "big");
        match utf16_to_utf8(bytes, big_endian) {
            Some(text) => bind_value(stmt, index, Value::Text(text)),
            None => set_error(stmt, SQLITE_ERROR, "bound text is not valid UTF-16"),
        }
    })();
    // SAFETY: the bytes were copied (or the bind failed); run the destructor
    // per SQLite's bind contract.
    unsafe { crate::invoke_destructor(text.cast_mut(), destructor) };
    result
}

/// Panic-guarded `sqlite3_bind_text16` entry point. A Rust panic from the engine is
/// converted to `SQLITE_MISUSE` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract: `stmt` must be NULL or a live
/// prepared statement; `text` must be NULL or point to at least `n` readable
/// bytes (or a NUL-terminated UTF-16 string when `n` is negative).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_text16(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    text: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_MISUSE, || unsafe {
        sqlite3_bind_text16_inner(stmt, index, text, n, destructor)
    })
}

/// Binds a blob (`sqlite3_bind_blob`).
///
/// `n` is the byte count, or negative to use the NUL terminator. The bytes
/// are always copied, then a custom `destructor` is invoked (even when the
/// bind fails), matching SQLite. `SQLITE_STATIC` and `SQLITE_TRANSIENT` are
/// never invoked and a NULL pointer binds NULL.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement; `blob` must be NULL or
/// point to at least `n` readable bytes.
unsafe fn sqlite3_bind_blob_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    blob: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return SQLITE_MISUSE;
    };
    let result = (|| -> c_int {
        if blob.is_null() {
            return bind_value(stmt, index, Value::Null);
        }
        // SAFETY: blob points to readable bytes per the caller contract.
        let bytes = unsafe {
            if n < 0 {
                CStr::from_ptr(blob.cast::<c_char>()).to_bytes()
            } else {
                slice::from_raw_parts(blob.cast::<u8>(), n as usize)
            }
        };
        bind_value(stmt, index, Value::Blob(bytes.to_vec()))
    })();
    // SAFETY: the bytes were copied (or the bind failed); run the destructor
    // per SQLite's bind contract.
    unsafe { crate::invoke_destructor(blob.cast_mut(), destructor) };
    result
}

/// Panic-guarded `sqlite3_bind_blob` entry point. A Rust panic from the engine is
/// converted to `SQLITE_MISUSE` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract: `stmt` must be NULL or a live
/// prepared statement; `blob` must be NULL or point to at least `n` readable
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_blob(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    blob: *const c_void,
    n: c_int,
    destructor: sqlite3_destructor_type,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_MISUSE, || unsafe {
        sqlite3_bind_blob_inner(stmt, index, blob, n, destructor)
    })
}

/// Binds a copy of another value (`sqlite3_bind_value`).
///
/// A NULL value pointer binds SQL NULL.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement, and `value` must be NULL
/// or a live `sqlite3_value`.
unsafe fn sqlite3_bind_value_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    value: *const sqlite3_value,
) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return SQLITE_MISUSE;
    };
    if value.is_null() {
        return bind_value(stmt, index, Value::Null);
    }
    // SAFETY: value is a live handle per the caller contract.
    let value = unsafe { &*value }.value.clone();
    bind_value(stmt, index, value)
}

/// Binds a zero-filled blob of `n` bytes (`sqlite3_bind_zeroblob`).
///
/// A negative length is treated as zero.
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_bind_zeroblob_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    n: c_int,
) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return SQLITE_MISUSE;
    };
    let length = n.max(0) as usize;
    if let Some(max) = limit(unsafe { &*stmt.db }, SQLITE_LIMIT_LENGTH)
        && max >= 0
        && length > max as usize
    {
        return set_error(stmt, SQLITE_TOOBIG, "string or blob too big");
    }
    bind_value(stmt, index, Value::Blob(vec![0; length]))
}

/// Binds a zero-filled blob with a 64-bit length
/// (`sqlite3_bind_zeroblob64`).
///
/// # Safety
///
/// `stmt` must be NULL or a live prepared statement.
unsafe fn sqlite3_bind_zeroblob64_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    n: u64,
) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return SQLITE_MISUSE;
    };
    let Ok(length) = usize::try_from(n) else {
        return set_error(stmt, SQLITE_TOOBIG, "string or blob too big");
    };
    if let Some(max) = limit(unsafe { &*stmt.db }, SQLITE_LIMIT_LENGTH)
        && max >= 0
        && length > max as usize
    {
        return set_error(stmt, SQLITE_TOOBIG, "string or blob too big");
    }
    bind_value(stmt, index, Value::Blob(vec![0; length]))
}

/// Binds text with a 64-bit length and an explicit encoding
/// (`sqlite3_bind_text64`).
///
/// UTF-8 is bound directly; UTF-16 (little endian, big endian or native) is
/// converted to UTF-8 first, as the engine stores text as UTF-8.
///
/// # Safety
///
/// See [`sqlite3_bind_text`]; `n` is the byte count.
unsafe fn sqlite3_bind_text64_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    text: *const c_char,
    n: u64,
    destructor: sqlite3_destructor_type,
    encoding: u8,
) -> c_int {
    if encoding == crate::SQLITE_UTF8 as u8 {
        let Ok(n) = c_int::try_from(n) else {
            // SAFETY: the oversized bind fails; SQLite still runs the
            // destructor.
            unsafe { crate::invoke_destructor(text.cast_mut().cast(), destructor) };
            return crate::SQLITE_TOOBIG;
        };
        // SAFETY: forwarded contract from the caller.
        return unsafe { sqlite3_bind_text(stmt, index, text, n, destructor) };
    }
    let result = (|| -> c_int {
        // SAFETY: stmt is NULL or valid.
        let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
            return SQLITE_MISUSE;
        };
        if text.is_null() {
            return bind_value(stmt, index, Value::Null);
        }
        let Ok(n) = usize::try_from(n) else {
            return crate::SQLITE_TOOBIG;
        };
        let big_endian = match encoding as c_int {
            crate::SQLITE_UTF16LE => false,
            crate::SQLITE_UTF16BE => true,
            crate::SQLITE_UTF16 => cfg!(target_endian = "big"),
            _ => return set_error(stmt, SQLITE_ERROR, "unsupported text encoding"),
        };
        // SAFETY: text points to n readable bytes per the caller contract.
        let bytes = unsafe { slice::from_raw_parts(text.cast::<u8>(), n) };
        match utf16_to_utf8(bytes, big_endian) {
            Some(text) => bind_value(stmt, index, Value::Text(text)),
            None => set_error(stmt, SQLITE_ERROR, "bound text is not valid UTF-16"),
        }
    })();
    // SAFETY: the bytes were copied (or the bind failed); run the destructor
    // per SQLite's bind contract.
    unsafe { crate::invoke_destructor(text.cast_mut().cast(), destructor) };
    result
}

/// Binds a blob with a 64-bit length (`sqlite3_bind_blob64`).
///
/// # Safety
///
/// See [`sqlite3_bind_blob`]; `n` is the byte count.
unsafe fn sqlite3_bind_blob64_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    blob: *const c_void,
    n: u64,
    destructor: sqlite3_destructor_type,
) -> c_int {
    let Ok(n) = c_int::try_from(n) else {
        // SAFETY: the oversized bind fails; SQLite still runs the destructor.
        unsafe { crate::invoke_destructor(blob.cast_mut(), destructor) };
        return crate::SQLITE_TOOBIG;
    };
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3_bind_blob(stmt, index, blob, n, destructor) }
}

unsafe fn sqlite3_bind_parameter_name_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return std::ptr::null();
    };
    stmt.param_names_rev
        .get(&index)
        .map_or(std::ptr::null(), |name| name.as_ptr())
}

/// Name of parameter `index`, including its sigil (`sqlite3_bind_parameter_name`).
///
/// Returns NULL for anonymous `?` parameters and out-of-range indexes.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_bind_parameter_name_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_parameter_name(
    stmt: *mut sqlite3_stmt,
    index: c_int,
) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_bind_parameter_name_inner(stmt, index)
    })
}

unsafe fn sqlite3_bind_parameter_count_inner(stmt: *mut sqlite3_stmt) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    match unsafe { stmt_mut(stmt) } {
        Some(stmt) => stmt.param_count,
        None => 0,
    }
}

/// Total number of parameters in the statement
/// (`sqlite3_bind_parameter_count`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_bind_parameter_count_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_parameter_count(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_bind_parameter_count_inner(stmt) })
}

unsafe fn sqlite3_bind_parameter_index_inner(
    stmt: *mut sqlite3_stmt,
    name: *const c_char,
) -> c_int {
    if name.is_null() {
        return 0;
    }
    // SAFETY: stmt is NULL or valid, name is a valid C string.
    let Some(stmt) = (unsafe { stmt_mut(stmt) }) else {
        return 0;
    };
    // SAFETY: name is a valid NUL-terminated string per the caller contract.
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
    if let Some(index) = stmt.param_names.get(name.as_ref()) {
        return *index;
    }
    // `?NNN` is a positional reference even though it is written like a name.
    if let Some(digits) = name.strip_prefix('?')
        && let Ok(index) = digits.parse::<c_int>()
    {
        return if index >= 1 && index <= stmt.param_count {
            index
        } else {
            0
        };
    }
    0
}

/// 1-based index of named parameter `name`, or 0 if it does not exist
/// (`sqlite3_bind_parameter_index`).
///
/// `name` includes its sigil, for example `":id"`.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_bind_parameter_index_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_parameter_index(
    stmt: *mut sqlite3_stmt,
    name: *const c_char,
) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe {
        sqlite3_bind_parameter_index_inner(stmt, name)
    })
}

unsafe fn sqlite3_clear_bindings_inner(stmt: *mut sqlite3_stmt) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    match unsafe { stmt_mut(stmt) } {
        Some(stmt) => {
            let count = stmt.param_count;
            for index in 1..=count {
                stmt.clear_pointer(index);
            }
            stmt.slots.fill(None);
            SQLITE_OK
        }
        None => SQLITE_MISUSE,
    }
}

/// Clears every bound parameter (`sqlite3_clear_bindings`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_clear_bindings_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_clear_bindings(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe { sqlite3_clear_bindings_inner(stmt) })
}

/// Builds the normalized form of a SQL statement.
///
/// Comments and redundant whitespace are removed, a single space is kept
/// where two tokens would otherwise merge, and every literal or parameter is
/// replaced by `?`. Token spelling is otherwise preserved, matching the
/// documented minimum of `sqlite3_normalized_sql` (the exact normalization is
/// unspecified by SQLite).
fn normalize_sql(sql: &str) -> String {
    let Ok(tokens) = lexer::tokenize(sql) else {
        return sql.to_owned();
    };
    let mut out = String::new();
    for token in tokens {
        let text = match &token.kind {
            TokenKind::Eof => break,
            TokenKind::String(_)
            | TokenKind::Blob(_)
            | TokenKind::Integer(_)
            | TokenKind::Real(_)
            | TokenKind::Parameter(_) => "?".to_owned(),
            _ => sql
                .get(token.start..token.end)
                .unwrap_or_default()
                .to_owned(),
        };
        let needs_space = out
            .chars()
            .next_back()
            .zip(text.chars().next())
            .is_some_and(|(left, right)| {
                (left.is_alphanumeric() || left == '_') && (right.is_alphanumeric() || right == '_')
            });
        if needs_space {
            out.push(' ');
        }
        out.push_str(&text);
    }
    out
}

unsafe fn sqlite3_normalized_sql_inner(stmt: *mut sqlite3_stmt) -> *const c_char {
    if stmt.is_null() {
        return std::ptr::null();
    }
    // SAFETY: stmt is live per the caller contract.
    let stmt = unsafe { &mut *stmt };
    if stmt.normalized.is_none() {
        stmt.normalized = Some(CString::new(normalize_sql(&stmt.sql)).unwrap_or_default());
    }
    stmt.normalized
        .as_ref()
        .map_or(std::ptr::null(), |sql| sql.as_ptr())
}

/// Normalized SQL text for a statement (`sqlite3_normalized_sql`).
///
/// The returned pointer is managed by the statement and stays valid until it
/// is finalized. Returns NULL for a NULL statement.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_normalized_sql_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_normalized_sql(stmt: *mut sqlite3_stmt) -> *const c_char {
    crate::ffi_catch_unwind(std::ptr::null(), || unsafe {
        sqlite3_normalized_sql_inner(stmt)
    })
}

unsafe fn sqlite3_db_handle_inner(stmt: *mut sqlite3_stmt) -> *mut sqlite3 {
    if stmt.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: stmt is live per the caller contract.
    unsafe { (*stmt).db }
}

/// The connection that prepared a statement (`sqlite3_db_handle`).
///
/// Returns NULL for a NULL statement.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_db_handle_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_handle(stmt: *mut sqlite3_stmt) -> *mut sqlite3 {
    crate::ffi_catch_unwind(std::ptr::null_mut(), || unsafe {
        sqlite3_db_handle_inner(stmt)
    })
}

unsafe fn sqlite3_stmt_busy_inner(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    // SAFETY: stmt is live per the caller contract.
    let stmt = unsafe { &*stmt };
    c_int::from(stmt.executed && !stmt.done && !stmt.failed)
}

/// Whether a statement has been stepped and has not finished or been reset
/// (`sqlite3_stmt_busy`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_stmt_busy_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_busy(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_stmt_busy_inner(stmt) })
}

unsafe fn sqlite3_stmt_readonly_inner(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return 1;
    }
    // SAFETY: stmt is live per the caller contract.
    c_int::from(unsafe { &*stmt }.readonly)
}

/// Whether a statement only reads the database (`sqlite3_stmt_readonly`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_stmt_readonly_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_readonly(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(1, || unsafe { sqlite3_stmt_readonly_inner(stmt) })
}

unsafe fn sqlite3_stmt_isexplain_inner(_stmt: *mut sqlite3_stmt) -> c_int {
    0
}

/// Whether a statement is running in EXPLAIN mode (`sqlite3_stmt_isexplain`).
///
/// Always 0: the engine has no EXPLAIN execution mode.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_stmt_isexplain_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_isexplain(stmt: *mut sqlite3_stmt) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_stmt_isexplain_inner(stmt) })
}

unsafe fn sqlite3_stmt_explain_inner(stmt: *mut sqlite3_stmt, mode: c_int) -> c_int {
    if stmt.is_null() {
        return SQLITE_MISUSE;
    }
    if mode == 0 {
        return SQLITE_OK;
    }
    set_error(
        // SAFETY: stmt is live per the caller contract.
        unsafe { &mut *stmt },
        SQLITE_ERROR,
        "EXPLAIN execution is not supported",
    )
}

/// Switches a statement into or out of EXPLAIN mode (`sqlite3_stmt_explain`).
///
/// Mode 0 (normal) always succeeds. Modes 1 and 2 need EXPLAIN output from
/// the engine, which it does not provide, so they return `SQLITE_ERROR`.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_stmt_explain_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_explain(stmt: *mut sqlite3_stmt, mode: c_int) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_stmt_explain_inner(stmt, mode)
    })
}

unsafe fn sqlite3_stmt_status_inner(
    stmt: *mut sqlite3_stmt,
    op: c_int,
    reset: c_int,
) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    // SAFETY: stmt is live per the caller contract.
    let stmt = unsafe { &mut *stmt };
    if op == SQLITE_STMTSTATUS_MEMUSED {
        return c_int::try_from(stmt.memory_used()).unwrap_or(c_int::MAX);
    }
    if op != SQLITE_STMTSTATUS_RUNS {
        return 0;
    }
    let value = c_int::try_from(stmt.runs).unwrap_or(c_int::MAX);
    if reset != 0 {
        stmt.runs = 0;
    }
    value
}

/// Per-statement counters (`sqlite3_stmt_status`).
///
/// `SQLITE_STMTSTATUS_RUNS` reports the number of steps and
/// `SQLITE_STMTSTATUS_MEMUSED` reports the approximate heap bytes held by
/// the statement; the remaining counters return 0 because the engine does not
/// expose their VM-level quantities. `reset` clears the RUNS counter after
/// reading it.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_stmt_status_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_status(
    stmt: *mut sqlite3_stmt,
    op: c_int,
    reset: c_int,
) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3_stmt_status_inner(stmt, op, reset) })
}

unsafe fn sqlite3_table_column_metadata_inner(
    db: *mut sqlite3,
    db_name: *const c_char,
    table: *const c_char,
    column: *const c_char,
    data_type: *mut *const c_char,
    collation: *mut *const c_char,
    not_null: *mut c_int,
    primary_key: *mut c_int,
    autoincrement: *mut c_int,
) -> c_int {
    // SAFETY: every output pointer is NULL or writable per the contract.
    unsafe {
        if !data_type.is_null() {
            *data_type = std::ptr::null();
        }
        if !collation.is_null() {
            *collation = std::ptr::null();
        }
        if !not_null.is_null() {
            *not_null = 0;
        }
        if !primary_key.is_null() {
            *primary_key = 0;
        }
        if !autoincrement.is_null() {
            *autoincrement = 0;
        }
    }
    if db.is_null() || table.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is live per the caller contract.
    let db = unsafe { &mut *db };
    if !db_name.is_null()
        && !unsafe { CStr::from_ptr(db_name) }
            .to_bytes()
            .eq_ignore_ascii_case(b"main")
    {
        db.set_error(SQLITE_ERROR, "no such table");
        return SQLITE_ERROR;
    }
    // SAFETY: table is a valid C string per the caller contract.
    let table_name = unsafe { CStr::from_ptr(table) }
        .to_string_lossy()
        .into_owned();
    let column_name = if column.is_null() {
        None
    } else {
        // SAFETY: column is a valid C string per the caller contract.
        Some(
            unsafe { CStr::from_ptr(column) }
                .to_string_lossy()
                .into_owned(),
        )
    };

    let schema_sql = {
        let Some(pager) = db.pager.as_mut() else {
            return SQLITE_MISUSE;
        };
        let mut params = Params::new();
        params.push(Value::Text(table_name.clone()));
        match executor::execute_with_params(
            pager,
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            &params,
        ) {
            Ok(result) => result
                .rows
                .first()
                .and_then(|row| row.first())
                .map(Value::to_cli_string),
            Err(err) => {
                return db.set_engine_error(&err);
            }
        }
    };
    let Some(schema_sql) = schema_sql else {
        db.set_error(SQLITE_ERROR, format!("no such table: {table_name}"));
        return SQLITE_ERROR;
    };
    let def = match parser::parse_statement(&schema_sql) {
        Ok(Statement::CreateTable(create)) => create.def,
        _ => {
            db.set_error(SQLITE_ERROR, "could not read the table definition");
            return SQLITE_ERROR;
        }
    };
    let Some(column_name) = column_name else {
        return SQLITE_OK;
    };
    let Some(index) = def
        .columns
        .iter()
        .position(|definition| definition.name.eq_ignore_ascii_case(&column_name))
    else {
        db.set_error(SQLITE_ERROR, format!("no such column: {column_name}"));
        return SQLITE_ERROR;
    };
    let definition = &def.columns[index];
    let is_primary_key =
        definition.rowid_alias || def.primary_key.iter().any(|key| key.column == index);
    let key = (
        table_name.to_ascii_lowercase(),
        column_name.to_ascii_lowercase(),
    );
    let declared = definition.type_name.clone().map(cstring);
    let collation_name = definition
        .collation
        .clone()
        .unwrap_or_else(|| "BINARY".to_owned());
    let entry = db
        .metadata_cache
        .entry(key)
        .or_insert_with(|| (declared, cstring(collation_name)));
    // SAFETY: every output pointer is NULL or writable per the contract.
    unsafe {
        if !data_type.is_null() {
            *data_type = entry
                .0
                .as_ref()
                .map_or(std::ptr::null(), |name| name.as_ptr());
        }
        if !collation.is_null() {
            *collation = entry.1.as_ptr();
        }
        if !not_null.is_null() {
            *not_null = c_int::from(
                definition.rowid_alias
                    || def.not_null.contains(&index)
                    || (def.without_rowid && is_primary_key),
            );
        }
        if !primary_key.is_null() {
            *primary_key = c_int::from(is_primary_key);
        }
        if !autoincrement.is_null() {
            *autoincrement = c_int::from(
                def.autoincrement && definition.rowid_alias && def.primary_key.len() <= 1,
            );
        }
    }
    SQLITE_OK
}

/// Metadata about a table column (`sqlite3_table_column_metadata`).
///
/// The declared type and collation sequence strings are cached on the
/// connection and stay valid until it closes. A NULL `column` returns
/// `SQLITE_OK` when the table exists. A missing table or column returns
/// `SQLITE_ERROR` and sets the connection error.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_table_column_metadata_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_table_column_metadata(
    db: *mut sqlite3,
    db_name: *const c_char,
    table: *const c_char,
    column: *const c_char,
    data_type: *mut *const c_char,
    collation: *mut *const c_char,
    not_null: *mut c_int,
    primary_key: *mut c_int,
    autoincrement: *mut c_int,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_table_column_metadata_inner(
            db,
            db_name,
            table,
            column,
            data_type,
            collation,
            not_null,
            primary_key,
            autoincrement,
        )
    })
}

unsafe fn sqlite3_transfer_bindings_inner(
    from: *mut sqlite3_stmt,
    to: *mut sqlite3_stmt,
) -> c_int {
    if from.is_null() || to.is_null() || from == to {
        return SQLITE_MISUSE;
    }
    // SAFETY: both handles are live and distinct per the caller contract.
    let (from, to) = unsafe { (&mut *from, &mut *to) };
    if from.param_count != to.param_count {
        return SQLITE_ERROR;
    }
    for index in 1..=to.param_count {
        to.clear_pointer(index);
    }
    for (index, slot) in from.slots.iter_mut().enumerate() {
        to.slots[index] = slot.take();
    }
    for (index, pointer) in from.pointers.iter_mut().enumerate() {
        to.pointers[index] = pointer.take();
    }
    SQLITE_OK
}

/// Moves every parameter binding from one statement to another
/// (`sqlite3_transfer_bindings`).
///
/// Both statements must have the same number of parameters, otherwise
/// `SQLITE_ERROR` is returned and nothing changes.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_transfer_bindings_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_transfer_bindings(
    from: *mut sqlite3_stmt,
    to: *mut sqlite3_stmt,
) -> c_int {
    crate::ffi_catch_unwind(SQLITE_ERROR, || unsafe {
        sqlite3_transfer_bindings_inner(from, to)
    })
}

/// `sqlite3_stmt_scanstatus` op: number of times the loop ran.
pub const SQLITE_SCANSTAT_NLOOP: c_int = 0;
/// `sqlite3_stmt_scanstatus` op: number of rows visited.
pub const SQLITE_SCANSTAT_NVISIT: c_int = 1;
/// `sqlite3_stmt_scanstatus` op: estimated rows.
pub const SQLITE_SCANSTAT_EST: c_int = 2;
/// `sqlite3_stmt_scanstatus` op: loop name.
pub const SQLITE_SCANSTAT_NAME: c_int = 3;
/// `sqlite3_stmt_scanstatus` op: loop description.
pub const SQLITE_SCANSTAT_EXPLAIN: c_int = 4;
/// `sqlite3_stmt_scanstatus` op: SELECT id.
pub const SQLITE_SCANSTAT_SELECTID: c_int = 5;
/// `sqlite3_stmt_scanstatus` op: enclosing loop id.
pub const SQLITE_SCANSTAT_PARENTID: c_int = 6;
/// `sqlite3_stmt_scanstatus` op: cycles spent.
pub const SQLITE_SCANSTAT_NCYCLE: c_int = 7;
/// `sqlite3_stmt_scanstatus_v2` flag: include complex queries.
pub const SQLITE_SCANSTAT_COMPLEX: c_int = 0x0001;

unsafe fn sqlite3_stmt_scanstatus_v2_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    op: c_int,
    _flags: c_int,
    out: *mut c_void,
) -> c_int {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(statement) = (unsafe { stmt_mut(stmt) }) else {
        return 0;
    };
    if out.is_null() || statement.db.is_null() {
        return 0;
    }
    // SAFETY: the connection outlives its statements per the C API contract.
    let db = unsafe { &mut *statement.db };
    let Some(pager) = db.pager.as_ref() else {
        return 0;
    };
    let Ok(index) = usize::try_from(index) else {
        return 0;
    };
    let Some(stat) = pager.scan_stats().get(index) else {
        return 0;
    };
    match op {
        SQLITE_SCANSTAT_NLOOP => {
            // SAFETY: out points to an int per the status code contract.
            unsafe { *out.cast::<c_int>() = c_int::try_from(stat.n_loop).unwrap_or(c_int::MAX) };
        }
        SQLITE_SCANSTAT_NVISIT => {
            // SAFETY: as above.
            unsafe { *out.cast::<c_int>() = c_int::try_from(stat.n_visit).unwrap_or(c_int::MAX) };
        }
        SQLITE_SCANSTAT_EST => {
            // No planner estimate exists; the visited count is the best
            // available figure.
            // SAFETY: out points to a double per the status code contract.
            unsafe { *out.cast::<f64>() = stat.n_visit as f64 };
        }
        SQLITE_SCANSTAT_NAME | SQLITE_SCANSTAT_EXPLAIN => {
            let text = if op == SQLITE_SCANSTAT_NAME {
                stat.name.clone()
            } else {
                format!("SCAN {}", stat.name)
            };
            statement
                .scan_cache
                .push(CString::new(text).unwrap_or_default());
            let pointer = statement
                .scan_cache
                .last()
                .map_or(std::ptr::null(), |text| text.as_ptr());
            // SAFETY: out points to a char* per the status code contract; the
            // string lives in the statement cache.
            unsafe { *out.cast::<*const c_char>() = pointer };
        }
        SQLITE_SCANSTAT_SELECTID => {
            // SAFETY: out points to an int per the status code contract.
            unsafe { *out.cast::<c_int>() = 0 };
        }
        SQLITE_SCANSTAT_PARENTID => {
            let parent = stat
                .parent
                .map_or(-1, |parent| c_int::try_from(parent).unwrap_or(c_int::MAX));
            // SAFETY: out points to an int per the status code contract.
            unsafe { *out.cast::<c_int>() = parent };
        }
        SQLITE_SCANSTAT_NCYCLE => {
            // SAFETY: out points to a sqlite3_int64 per the status code
            // contract.
            unsafe { *out.cast::<i64>() = 0 };
        }
        _ => return 0,
    }
    1
}

unsafe fn sqlite3_stmt_scanstatus_inner(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    op: c_int,
    out: *mut c_void,
) -> c_int {
    // SAFETY: forwarded contract from the caller; flags are ignored.
    unsafe { sqlite3_stmt_scanstatus_v2_inner(stmt, index, op, 0, out) }
}

/// Status of one loop of a statement's query plan
/// (`sqlite3_stmt_scanstatus`).
///
/// Returns non-zero when the requested status was written, zero when the
/// loop index or status code is not available. The loops recorded are the
/// table scans the executor ran, with their visit counts and nesting.
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_stmt_scanstatus_v2_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_scanstatus(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    op: c_int,
    out: *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe {
        sqlite3_stmt_scanstatus_inner(stmt, index, op, out)
    })
}

/// Like [`sqlite3_stmt_scanstatus`] with a flags argument
/// (`sqlite3_stmt_scanstatus_v2`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_stmt_scanstatus_v2_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_scanstatus_v2(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    op: c_int,
    flags: c_int,
    out: *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe {
        sqlite3_stmt_scanstatus_v2_inner(stmt, index, op, flags, out)
    })
}

unsafe fn sqlite3_stmt_scanstatus_reset_inner(stmt: *mut sqlite3_stmt) {
    // SAFETY: stmt is NULL or valid per the caller contract.
    let Some(statement) = (unsafe { stmt_mut(stmt) }) else {
        return;
    };
    statement.scan_cache.clear();
    if statement.db.is_null() {
        return;
    }
    // SAFETY: the connection outlives its statements per the C API contract.
    let db = unsafe { &mut *statement.db };
    if let Some(pager) = db.pager.as_mut() {
        pager.reset_scan_stats();
    }
}

/// Resets a statement's scan statistics (`sqlite3_stmt_scanstatus_reset`).
///
/// # Safety
///
/// Callers must uphold the inner contract; see [`sqlite3_stmt_scanstatus_reset_inner`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_scanstatus_reset(stmt: *mut sqlite3_stmt) {
    crate::ffi_catch_unwind((), || unsafe {
        sqlite3_stmt_scanstatus_reset_inner(stmt)
    });
}

/// Panic-guarded `sqlite3_bind_null` entry point. A Rust panic from the engine
/// is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_value(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    value: *const sqlite3_value,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_bind_value_inner(stmt, index, value)
    })
}

/// Panic-guarded `sqlite3_bind_zeroblob` entry point. A Rust panic from the
/// engine is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract: `stmt` must be NULL or a live
/// prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_zeroblob(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    n: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_bind_zeroblob_inner(stmt, index, n)
    })
}

/// Panic-guarded `sqlite3_bind_zeroblob64` entry point. A Rust panic from the
/// engine is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract: `stmt` must be NULL or a live
/// prepared statement.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_zeroblob64(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    n: u64,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_bind_zeroblob64_inner(stmt, index, n)
    })
}

/// Panic-guarded `sqlite3_bind_text64` entry point. A Rust panic from the
/// engine is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract: `stmt` must be NULL or a live
/// prepared statement; `text` must be NULL or point to at least `n` readable
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_text64(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    text: *const c_char,
    n: u64,
    destructor: sqlite3_destructor_type,
    encoding: u8,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_bind_text64_inner(stmt, index, text, n, destructor, encoding)
    })
}

/// Panic-guarded `sqlite3_bind_blob64` entry point. A Rust panic from the
/// engine is converted to `SQLITE_ERROR` instead of unwinding across the C ABI.
///
/// # Safety
///
/// Callers must uphold the inner contract: `stmt` must be NULL or a live
/// prepared statement; `blob` must be NULL or point to at least `n` readable
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_blob64(
    stmt: *mut sqlite3_stmt,
    index: c_int,
    blob: *const c_void,
    n: u64,
    destructor: sqlite3_destructor_type,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3_bind_blob64_inner(stmt, index, blob, n, destructor)
    })
}
