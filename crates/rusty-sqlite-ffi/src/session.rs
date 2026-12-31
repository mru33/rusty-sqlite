//! Session extension: record row changes and produce/apply changesets.
//!
//! A session listens to the pager's pre-update notifications and records the
//! original and current image of every changed row in the attached tables.
//! `sqlite3session_changeset` encodes them in SQLite's changeset format
//! (table headers `'T'`, per-field type-prefixed records) and
//! `sqlite3changeset_apply` applies those changes back to a database using
//! normal SQL statements. Patchsets use the `'P'` table header and the more
//! compact single-record layout.

use core::ffi::{c_char, c_int, c_void};
use std::{
    collections::HashMap,
    ffi::{CStr, CString},
    ptr,
};

use rusty_sqlite::{
    exec::{
        executor,
        params::Params,
    },
    error::Error as EngineError,
    sql::ast::TableDef,
    storage::{
        pager::{ChangeOp, PreupdateEvent, Pager},
        record::Value,
        varint,
    },
};

use crate::{
    SQLITE_ABORT,
    SQLITE_CORRUPT,
    SQLITE_DONE,
    SQLITE_ERROR,
    SQLITE_MISUSE,
    SQLITE_OK,
    SQLITE_RANGE,
    SQLITE_ROW,
    db::sqlite3,
    value::sqlite3_value,
};

/// Type byte of an INSERT change in a changeset.
const SQLITE_INSERT: u8 = 18;
/// Type byte of an UPDATE change in a changeset.
const SQLITE_UPDATE: u8 = 23;
/// Type byte of a DELETE change in a changeset.
const SQLITE_DELETE: u8 = 9;

/// Session object configuration option: enable changeset-size query.
pub const SQLITE_SESSION_OBJCONFIG_SIZE: c_int = 1;
/// Session object configuration option: treat tables without a PRIMARY KEY as
/// having an implicit rowid primary key.
pub const SQLITE_SESSION_OBJCONFIG_ROWID: c_int = 2;
/// Session configuration option: streaming chunk size.
pub const SQLITE_SESSION_CONFIG_STRMSIZE: c_int = 1;

/// Changeset iterator flag: invert the changeset while iterating.
pub const SQLITE_CHANGESETSTART_INVERT: c_int = 0x0002;

/// Changeset conflict type: row exists but non-PK values differ.
pub const SQLITE_CHANGESET_DATA: c_int = 1;
/// Changeset conflict type: no matching row exists.
pub const SQLITE_CHANGESET_NOTFOUND: c_int = 2;
/// Changeset conflict type: INSERT conflicts on a primary key.
pub const SQLITE_CHANGESET_CONFLICT: c_int = 3;
/// Changeset conflict type: another constraint failed.
pub const SQLITE_CHANGESET_CONSTRAINT: c_int = 4;
/// Changeset conflict type: foreign key violations remain.
pub const SQLITE_CHANGESET_FOREIGN_KEY: c_int = 5;
/// Conflict resolution: omit the change.
pub const SQLITE_CHANGESET_OMIT: c_int = 0;
/// Conflict resolution: replace the conflicting row.
pub const SQLITE_CHANGESET_REPLACE: c_int = 1;
/// Conflict resolution: abort applying the changeset.
pub const SQLITE_CHANGESET_ABORT: c_int = 2;

/// A session table-filter callback (`xFilter` of `sqlite3session_table_filter`).
pub type TableFilterCallback = Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int>;
/// A changeset conflict handler (`xConflict` of `sqlite3changeset_apply`).
pub type ConflictCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *mut sqlite3_changeset_iter) -> c_int>;

/// Metadata of one attached table.
#[derive(Clone)]
struct TableMeta {
    name: String,
    columns: Vec<String>,
    pk: Vec<bool>,
}

/// One recorded row in a session.
struct SessionRow {
    key: Vec<Value>,
    original: Option<Vec<Value>>,
    current: Option<Vec<Value>>,
    indirect: bool,
}

/// One attached table and its recorded rows.
struct SessionTable {
    meta: TableMeta,
    rows: Vec<SessionRow>,
}

/// A session object, the C-side `sqlite3_session`.
pub struct sqlite3_session {
    db: *mut sqlite3,
    tables: Vec<SessionTable>,
    attach_all: bool,
    filter: Option<(unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int, *mut c_void)>,
    enabled: bool,
    indirect: bool,
    config_size: bool,
    config_rowid: bool,
}

/***
 * Changeset parsing and encoding.
 */

#[derive(Clone)]
struct Change {
    table: String,
    n_col: usize,
    pk: Vec<bool>,
    op: u8,
    indirect: u8,
    old: Vec<Option<Value>>,
    new: Vec<Option<Value>>,
}

fn corrupt() -> c_int {
    SQLITE_CORRUPT
}

fn read_record(bytes: &[u8], pos: &mut usize, n_col: usize) -> Result<Vec<Option<Value>>, c_int> {
    let mut values = Vec::with_capacity(n_col);
    for _ in 0..n_col {
        let tag = *bytes.get(*pos).ok_or_else(corrupt)?;
        *pos += 1;
        let value = match tag {
            0 => None,
            1 => {
                if bytes.len().saturating_sub(*pos) < 8 {
                    return Err(corrupt());
                }
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&bytes[*pos..*pos + 8]);
                *pos += 8;
                Some(Value::Integer(i64::from_be_bytes(raw)))
            }
            2 => {
                if bytes.len().saturating_sub(*pos) < 8 {
                    return Err(corrupt());
                }
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&bytes[*pos..*pos + 8]);
                *pos += 8;
                Some(Value::Real(f64::from_bits(u64::from_be_bytes(raw))))
            }
            3 | 4 => {
                let (length, used) =
                    varint::read(bytes.get(*pos..).ok_or_else(corrupt)?).map_err(|_| corrupt())?;
                *pos += used;
                let length = usize::try_from(length).map_err(|_| corrupt())?;
                if bytes.len().saturating_sub(*pos) < length {
                    return Err(corrupt());
                }
                let payload = &bytes[*pos..*pos + length];
                *pos += length;
                if tag == 3 {
                    Some(Value::Text(
                        String::from_utf8(payload.to_vec()).map_err(|_| corrupt())?,
                    ))
                } else {
                    Some(Value::Blob(payload.to_vec()))
                }
            }
            5 => Some(Value::Null),
            _ => return Err(corrupt()),
        };
        values.push(value);
    }
    Ok(values)
}

fn parse_changeset(bytes: &[u8]) -> Result<Vec<Change>, c_int> {
    let mut changes = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let marker = bytes[pos];
        if marker != b'T' && marker != b'P' {
            return Err(corrupt());
        }
        let patchset = marker == b'P';
        pos += 1;
        let (n_col, used) =
            varint::read(bytes.get(pos..).ok_or_else(corrupt)?).map_err(|_| corrupt())?;
        pos += used;
        let n_col = usize::try_from(n_col).map_err(|_| corrupt())?;
        if bytes.len().saturating_sub(pos) < n_col {
            return Err(corrupt());
        }
        let pk: Vec<bool> = bytes[pos..pos + n_col].iter().map(|byte| *byte != 0).collect();
        pos += n_col;
        let name_start = pos;
        while pos < bytes.len() && bytes[pos] != 0 {
            pos += 1;
        }
        if pos >= bytes.len() {
            return Err(corrupt());
        }
        let table = String::from_utf8(bytes[name_start..pos].to_vec()).map_err(|_| corrupt())?;
        pos += 1;
        while pos < bytes.len() && bytes[pos] != b'T' && bytes[pos] != b'P' {
            let op = bytes[pos];
            pos += 1;
            let indirect = *bytes.get(pos).ok_or_else(corrupt)?;
            pos += 1;
            if !matches!(op, SQLITE_INSERT | SQLITE_UPDATE | SQLITE_DELETE) {
                return Err(corrupt());
            }
            let (old, new) = if patchset {
                let record = read_record(bytes, &mut pos, n_col)?;
                match op {
                    SQLITE_INSERT => (
                        vec![None; n_col],
                        record,
                    ),
                    SQLITE_DELETE => {
                        let mut old = vec![None; n_col];
                        for (index, is_pk) in pk.iter().enumerate() {
                            if *is_pk {
                                old[index] = record[index].clone();
                            }
                        }
                        (old, vec![None; n_col])
                    }
                    _ => {
                        let mut old = vec![None; n_col];
                        let mut new = vec![None; n_col];
                        for (index, is_pk) in pk.iter().enumerate() {
                            if *is_pk {
                                old[index] = record[index].clone();
                            } else {
                                new[index] = record[index].clone();
                            }
                        }
                        (old, new)
                    }
                }
            } else {
                match op {
                    SQLITE_INSERT => (vec![None; n_col], read_record(bytes, &mut pos, n_col)?),
                    SQLITE_DELETE => (read_record(bytes, &mut pos, n_col)?, vec![None; n_col]),
                    _ => (
                        read_record(bytes, &mut pos, n_col)?,
                        read_record(bytes, &mut pos, n_col)?,
                    ),
                }
            };
            changes.push(Change {
                table: table.clone(),
                n_col,
                pk: pk.clone(),
                op,
                indirect,
                old,
                new,
            });
        }
    }
    Ok(changes)
}

fn encode_field(out: &mut Vec<u8>, value: &Option<Value>) {
    match value {
        None => out.push(0),
        Some(Value::Null) => out.push(5),
        Some(Value::Integer(integer)) => {
            out.push(1);
            out.extend_from_slice(&integer.to_be_bytes());
        }
        Some(Value::Real(real)) => {
            out.push(2);
            out.extend_from_slice(&real.to_bits().to_be_bytes());
        }
        Some(Value::Text(text)) => {
            out.push(3);
            varint::encode_into(text.len() as u64, out);
            out.extend_from_slice(text.as_bytes());
        }
        Some(Value::Blob(blob)) => {
            out.push(4);
            varint::encode_into(blob.len() as u64, out);
            out.extend_from_slice(blob);
        }
    }
}

fn encode_record(out: &mut Vec<u8>, fields: &[Option<Value>]) {
    for field in fields {
        encode_field(out, field);
    }
}

/***
 * Session recording and changeset generation.
 */

fn load_table_meta(pager: &mut Pager, name: &str) -> Option<TableMeta> {
    let def: std::rc::Rc<TableDef> = pager.table_def(name).ok().flatten()?;
    let columns: Vec<String> = def.columns.iter().map(|column| column.name.clone()).collect();
    let mut pk = vec![false; def.columns.len()];
    let mut has_pk = false;
    for indexed in &def.primary_key {
        if let Some(slot) = pk.get_mut(indexed.column) {
            *slot = true;
            has_pk = true;
        }
    }
    for (index, column) in def.columns.iter().enumerate() {
        if column.rowid_alias {
            pk[index] = true;
            has_pk = true;
        }
    }
    if !has_pk {
        return None;
    }
    Some(TableMeta {
        name: def_original_name(pager, name).unwrap_or_else(|| name.to_owned()),
        columns,
        pk,
    })
}

fn def_original_name(pager: &mut Pager, name: &str) -> Option<String> {
    let entries = pager.schema_entries().ok()?;
    entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        .map(|entry| entry.name.clone())
}

fn normalize_row(values: &[Value], columns: usize) -> Vec<Value> {
    let mut row = vec![Value::Null; columns];
    for (slot, value) in row.iter_mut().zip(values) {
        *slot = value.clone();
    }
    row
}

fn primary_key(row: &[Value], pk: &[bool]) -> Option<Vec<Value>> {
    let mut key = Vec::new();
    for (value, is_pk) in row.iter().zip(pk) {
        if *is_pk {
            if value.is_null() {
                return None;
            }
            key.push(value.clone());
        }
    }
    if key.is_empty() { None } else { Some(key) }
}

fn record_row(
    table: &mut SessionTable,
    op: ChangeOp,
    key: Vec<Value>,
    old: Option<Vec<Value>>,
    new: Option<Vec<Value>>,
    indirect: bool,
) {
    if let Some(row) = table.rows.iter_mut().find(|row| row.key == key) {
        match op {
            ChangeOp::Insert | ChangeOp::Update => row.current = new,
            ChangeOp::Delete => row.current = None,
        }
        if !indirect {
            row.indirect = false;
        }
        return;
    }
    let (original, current) = match op {
        ChangeOp::Insert => (None, new),
        ChangeOp::Update => (old, new),
        ChangeOp::Delete => (old, None),
    };
    table.rows.push(SessionRow {
        key,
        original,
        current,
        indirect,
    });
}

/// Records one row change into a session.
///
/// # Safety
///
/// `session` must be a live pointer created by [`sqlite3session_create`].
pub(crate) unsafe fn record_event(session: *mut sqlite3_session, event: &PreupdateEvent<'_>) {
    if session.is_null() {
        return;
    }
    // SAFETY: session is live per the caller contract.
    let session = unsafe { &mut *session };
    if !session.enabled {
        return;
    }
    let Some(index) = session
        .tables
        .iter()
        .position(|table| table.meta.name.eq_ignore_ascii_case(event.table))
    else {
        return;
    };
    let table = &mut session.tables[index];
    let n_col = table.meta.columns.len();
    let old = event.old.map(|values| normalize_row(values, n_col));
    let new = event.new.map(|values| normalize_row(values, n_col));
    let indirect = session.indirect || event.depth > 0;

    match event.op {
        ChangeOp::Insert => {
            if let Some(new) = new
                && let Some(key) = primary_key(&new, &table.meta.pk)
            {
                record_row(table, ChangeOp::Insert, key, None, Some(new), indirect);
            }
        }
        ChangeOp::Delete => {
            if let Some(old) = old
                && let Some(key) = primary_key(&old, &table.meta.pk)
            {
                record_row(table, ChangeOp::Delete, key, Some(old), None, indirect);
            }
        }
        ChangeOp::Update => {
            let old_key = old.as_ref().and_then(|row| primary_key(row, &table.meta.pk));
            let new_key = new.as_ref().and_then(|row| primary_key(row, &table.meta.pk));
            match (old_key, new_key) {
                (Some(old_key), Some(new_key)) if old_key != new_key => {
                    if let Some(old) = old {
                        record_row(table, ChangeOp::Delete, old_key, Some(old), None, indirect);
                    }
                    if let Some(new) = new {
                        record_row(table, ChangeOp::Insert, new_key, None, Some(new), indirect);
                    }
                }
                (Some(key), Some(_)) => {
                    record_row(table, ChangeOp::Update, key, old, new, indirect);
                }
                (Some(key), None) => {
                    record_row(table, ChangeOp::Delete, key, old, None, indirect);
                }
                (None, Some(key)) => {
                    record_row(table, ChangeOp::Insert, key, None, new, indirect);
                }
                (None, None) => {}
            }
        }
    }
}

/// Refreshes attach-all sessions with tables created since the last call.
pub(crate) fn refresh_sessions(db: &mut sqlite3) {
    if db.sessions.is_empty() {
        return;
    }
    let sessions = db.sessions.clone();
    for session_pointer in sessions {
        // SAFETY: every pointer in db.sessions is a live session.
        let session = unsafe { &mut *session_pointer };
        if !session.attach_all {
            continue;
        }
        let names = match db.pager.as_mut() {
            Some(pager) => match pager.schema_entries() {
                Ok(entries) => entries
                    .iter()
                    .filter(|entry| entry.kind == "table" && !entry.name.starts_with("sqlite_"))
                    .map(|entry| entry.name.clone())
                    .collect::<Vec<_>>(),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        };
        for name in names {
            if session
                .tables
                .iter()
                .any(|table| table.meta.name.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            if let Some((callback, arg)) = session.filter {
                let c_name = CString::new(name.as_str()).unwrap_or_default();
                // SAFETY: the callback was registered by the C caller.
                if unsafe { callback(arg, c_name.as_ptr()) } == 0 {
                    continue;
                }
            }
            let meta = match db.pager.as_mut() {
                Some(pager) => load_table_meta(pager, &name),
                None => None,
            };
            if let Some(meta) = meta {
                session.tables.push(SessionTable {
                    meta,
                    rows: Vec::new(),
                });
            }
        }
    }
}

fn build_changes(table: &SessionTable, patchset: bool) -> Vec<Change> {
    let n_col = table.meta.columns.len();
    let pk = &table.meta.pk;
    let mut changes = Vec::new();
    for row in &table.rows {
        match (&row.original, &row.current) {
            (None, Some(current)) => {
                let new = current.iter().cloned().map(Some).collect();
                changes.push(Change {
                    table: table.meta.name.clone(),
                    n_col,
                    pk: pk.clone(),
                    op: SQLITE_INSERT,
                    indirect: u8::from(row.indirect),
                    old: vec![None; n_col],
                    new,
                });
            }
            (Some(original), None) => {
                let mut old = vec![None; n_col];
                for (index, value) in original.iter().enumerate() {
                    if !patchset || pk.get(index).copied().unwrap_or(false) {
                        old[index] = Some(value.clone());
                    }
                }
                changes.push(Change {
                    table: table.meta.name.clone(),
                    n_col,
                    pk: pk.clone(),
                    op: SQLITE_DELETE,
                    indirect: u8::from(row.indirect),
                    old,
                    new: vec![None; n_col],
                });
            }
            (Some(original), Some(current)) => {
                let mut old = vec![None; n_col];
                let mut new = vec![None; n_col];
                let mut changed = false;
                for index in 0..n_col {
                    let is_pk = pk.get(index).copied().unwrap_or(false);
                    if is_pk {
                        old[index] = Some(original[index].clone());
                    } else if original[index] != current[index] {
                        changed = true;
                        if !patchset {
                            old[index] = Some(original[index].clone());
                        }
                        new[index] = Some(current[index].clone());
                    }
                }
                if changed {
                    changes.push(Change {
                        table: table.meta.name.clone(),
                        n_col,
                        pk: pk.clone(),
                        op: SQLITE_UPDATE,
                        indirect: u8::from(row.indirect),
                        old,
                        new,
                    });
                }
            }
            (None, None) => {}
        }
    }
    changes
}

fn encode_table(out: &mut Vec<u8>, table: &SessionTable, changes: &[Change], patchset: bool) {
    if changes.is_empty() {
        return;
    }
    out.push(if patchset { b'P' } else { b'T' });
    varint::encode_into(table.meta.columns.len() as u64, out);
    for is_pk in &table.meta.pk {
        out.push(u8::from(*is_pk));
    }
    out.extend_from_slice(table.meta.name.as_bytes());
    out.push(0);
    for change in changes {
        out.push(change.op);
        out.push(change.indirect);
        if patchset {
            let mut record = vec![None; change.n_col];
            match change.op {
                SQLITE_INSERT => record = change.new.clone(),
                SQLITE_DELETE => {
                    for (index, is_pk) in change.pk.iter().enumerate() {
                        if *is_pk {
                            record[index] = change.old[index].clone();
                        }
                    }
                }
                _ => {
                    for index in 0..change.n_col {
                        if change.pk.get(index).copied().unwrap_or(false) {
                            record[index] = change.old[index].clone();
                        } else {
                            record[index] = change.new[index].clone();
                        }
                    }
                }
            }
            encode_record(out, &record);
        } else {
            if change.op != SQLITE_INSERT {
                encode_record(out, &change.old);
            }
            if change.op != SQLITE_DELETE {
                encode_record(out, &change.new);
            }
        }
    }
}

fn generate_changeset(session: &sqlite3_session, patchset: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for table in &session.tables {
        let changes = build_changes(table, patchset);
        encode_table(&mut out, table, &changes, patchset);
    }
    out
}

fn session_has_rows(session: &sqlite3_session) -> bool {
    session.tables.iter().any(|table| !table.rows.is_empty())
}

fn session_memory_used(session: &sqlite3_session) -> i64 {
    let mut bytes = core::mem::size_of::<sqlite3_session>() as i64;
    for table in &session.tables {
        bytes += (table.meta.name.len()
            + table.meta.columns.iter().map(String::len).sum::<usize>()
            + table.rows.len() * core::mem::size_of::<SessionRow>()) as i64;
    }
    bytes
}

fn table_index(session: &sqlite3_session, name: &str) -> Option<usize> {
    session
        .tables
        .iter()
        .position(|table| table.meta.name.eq_ignore_ascii_case(name))
}

/***
 * Exported session API.
 */

unsafe fn sqlite3session_create_inner(
    db: *mut sqlite3,
    z_db: *const c_char,
    pp_session: *mut *mut sqlite3_session,
) -> c_int {
    if !pp_session.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pp_session = ptr::null_mut() };
    }
    if db.is_null() || z_db.is_null() || pp_session.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: z_db is a valid C string per caller contract.
    let name = unsafe { CStr::from_ptr(z_db) }.to_bytes();
    if !name.eq_ignore_ascii_case(b"main") {
        // SAFETY: db is live.
        unsafe { &mut *db }.set_error(SQLITE_ERROR, "only the main database is supported");
        return SQLITE_ERROR;
    }
    let session = Box::new(sqlite3_session {
        db,
        tables: Vec::new(),
        attach_all: false,
        filter: None,
        enabled: true,
        indirect: false,
        config_size: false,
        config_rowid: false,
    });
    let raw = Box::into_raw(session);
    // SAFETY: db is live.
    let handle = unsafe { &mut *db };
    handle.sessions.push(raw);
    crate::hooks::refresh_change_hooks(handle);
    // SAFETY: pp_session is writable per caller contract.
    unsafe { *pp_session = raw };
    SQLITE_OK
}

/// Creates a session object (`sqlite3session_create`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `db` must be NULL or a live connection; `z_db` must be NULL or a valid C
/// string; `pp_session` must be NULL or writable for one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_create(
    db: *mut sqlite3,
    z_db: *const c_char,
    pp_session: *mut *mut sqlite3_session,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3session_create_inner(db, z_db, pp_session) })
}

unsafe fn sqlite3session_delete_inner(session: *mut sqlite3_session) {
    if session.is_null() {
        return;
    }
    // SAFETY: session is live per caller contract.
    let db = unsafe { &*session }.db;
    if !db.is_null() {
        // SAFETY: db outlives its sessions per the C API contract.
        let handle = unsafe { &mut *db };
        if let Some(position) = handle.sessions.iter().position(|entry| *entry == session) {
            handle.sessions.remove(position);
        }
        crate::hooks::refresh_change_hooks(handle);
    }
    // SAFETY: session came from Box::into_raw and is deleted once.
    drop(unsafe { Box::from_raw(session) });
    if !db.is_null() {
        // A connection closed with sqlite3_close_v2 is freed when its last
        // session handle goes away.
        // SAFETY: db is still live (zombie) or an ordinary open connection.
        unsafe { crate::db::finish_zombie(db) };
    }
}

/// Destroys a session object (`sqlite3session_delete`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a pointer returned by [`sqlite3session_create`]
/// that has not been deleted.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_delete(session: *mut sqlite3_session) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3session_delete_inner(session) })
}

unsafe fn sqlite3session_object_config_inner(
    session: *mut sqlite3_session,
    op: c_int,
    p_arg: *mut c_void,
) -> c_int {
    if session.is_null() || p_arg.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: session is live per caller contract.
    let session = unsafe { &mut *session };
    // SAFETY: p_arg points to a writable int per contract.
    let arg = unsafe { &mut *p_arg.cast::<c_int>() };
    match op {
        SQLITE_SESSION_OBJCONFIG_SIZE => {
            if *arg >= 0 {
                if !session.tables.is_empty() {
                    return SQLITE_MISUSE;
                }
                session.config_size = *arg != 0;
            }
            *arg = c_int::from(session.config_size);
            SQLITE_OK
        }
        SQLITE_SESSION_OBJCONFIG_ROWID => {
            if *arg >= 0 {
                if !session.tables.is_empty() {
                    return SQLITE_MISUSE;
                }
                session.config_rowid = *arg != 0;
            }
            *arg = c_int::from(session.config_rowid);
            SQLITE_OK
        }
        _ => SQLITE_ERROR,
    }
}

/// Configures a session object (`sqlite3session_object_config`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session; `p_arg` must be NULL or point to
/// a writable `int`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_object_config(
    session: *mut sqlite3_session,
    op: c_int,
    p_arg: *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3session_object_config_inner(session, op, p_arg) })
}

unsafe fn sqlite3session_enable_inner(session: *mut sqlite3_session, enable: c_int) -> c_int {
    if session.is_null() {
        return 0;
    }
    // SAFETY: session is live per caller contract.
    let session = unsafe { &mut *session };
    if enable >= 0 {
        session.enabled = enable != 0;
    }
    c_int::from(session.enabled)
}

/// Enables, disables or queries a session (`sqlite3session_enable`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_enable(session: *mut sqlite3_session, enable: c_int) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3session_enable_inner(session, enable) })
}

unsafe fn sqlite3session_indirect_inner(
    session: *mut sqlite3_session,
    indirect: c_int,
) -> c_int {
    if session.is_null() {
        return 0;
    }
    // SAFETY: session is live per caller contract.
    let session = unsafe { &mut *session };
    if indirect >= 0 {
        session.indirect = indirect != 0;
    }
    c_int::from(session.indirect)
}

/// Sets or queries the indirect-change flag (`sqlite3session_indirect`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_indirect(
    session: *mut sqlite3_session,
    indirect: c_int,
) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3session_indirect_inner(session, indirect) })
}

unsafe fn sqlite3session_attach_inner(
    session: *mut sqlite3_session,
    z_tab: *const c_char,
) -> c_int {
    if session.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: session is live per caller contract.
    let session = unsafe { &mut *session };
    if z_tab.is_null() {
        session.attach_all = true;
        return SQLITE_OK;
    }
    // SAFETY: z_tab is a valid C string per contract.
    let name = unsafe { CStr::from_ptr(z_tab) }.to_string_lossy().into_owned();
    if table_index(session, &name).is_some() {
        return SQLITE_OK;
    }
    let db = session.db;
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: db is live per the session contract.
    if let Some(pager) = unsafe { &mut *db }.pager.as_mut()
        && let Some(meta) = load_table_meta(pager, &name)
    {
        session.tables.push(SessionTable {
            meta,
            rows: Vec::new(),
        });
    }
    SQLITE_OK
}

/// Attaches one table, or every table when `z_tab` is NULL
/// (`sqlite3session_attach`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session; `z_tab` must be NULL or a valid C
/// string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_attach(
    session: *mut sqlite3_session,
    z_tab: *const c_char,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3session_attach_inner(session, z_tab) })
}

unsafe fn sqlite3session_table_filter_inner(
    session: *mut sqlite3_session,
    callback: TableFilterCallback,
    arg: *mut c_void,
) {
    if session.is_null() {
        return;
    }
    // SAFETY: session is live per caller contract.
    let session = unsafe { &mut *session };
    session.filter = callback.map(|callback| (callback, arg));
}

/// Sets a table filter (`sqlite3session_table_filter`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session; `callback` must be NULL or a
/// valid function pointer and `arg` must remain valid while registered.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_table_filter(
    session: *mut sqlite3_session,
    callback: TableFilterCallback,
    arg: *mut c_void,
) {
    crate::ffi_catch_unwind((), || unsafe { sqlite3session_table_filter_inner(session, callback, arg) })
}

unsafe fn sqlite3session_changeset_inner(
    session: *mut sqlite3_session,
    pn_changeset: *mut c_int,
    pp_changeset: *mut *mut c_void,
) -> c_int {
    if pn_changeset.is_null() || pp_changeset.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: writable per caller contract.
    unsafe {
        *pn_changeset = 0;
        *pp_changeset = ptr::null_mut();
    }
    if session.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: session is live per caller contract.
    let session = unsafe { &*session };
    let bytes = generate_changeset(session, false);
    if bytes.is_empty() {
        return SQLITE_OK;
    }
    let Ok(size) = c_int::try_from(bytes.len()) else {
        return SQLITE_ERROR;
    };
    let buffer = crate::memory::alloc_bytes(&bytes);
    if buffer.is_null() {
        return crate::SQLITE_NOMEM;
    }
    // SAFETY: writable per caller contract.
    unsafe {
        *pn_changeset = size;
        *pp_changeset = buffer.cast();
    }
    SQLITE_OK
}

/// Produces a changeset (`sqlite3session_changeset`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session; `pn_changeset` and
/// `pp_changeset` must be NULL or writable for `int` and `void*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_changeset(
    session: *mut sqlite3_session,
    pn_changeset: *mut c_int,
    pp_changeset: *mut *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3session_changeset_inner(session, pn_changeset, pp_changeset) })
}

unsafe fn sqlite3session_patchset_inner(
    session: *mut sqlite3_session,
    pn_patchset: *mut c_int,
    pp_patchset: *mut *mut c_void,
) -> c_int {
    if pn_patchset.is_null() || pp_patchset.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: writable per caller contract.
    unsafe {
        *pn_patchset = 0;
        *pp_patchset = ptr::null_mut();
    }
    if session.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: session is live per caller contract.
    let session = unsafe { &*session };
    let bytes = generate_changeset(session, true);
    if bytes.is_empty() {
        return SQLITE_OK;
    }
    let Ok(size) = c_int::try_from(bytes.len()) else {
        return SQLITE_ERROR;
    };
    let buffer = crate::memory::alloc_bytes(&bytes);
    if buffer.is_null() {
        return crate::SQLITE_NOMEM;
    }
    // SAFETY: writable per caller contract.
    unsafe {
        *pn_patchset = size;
        *pp_patchset = buffer.cast();
    }
    SQLITE_OK
}

/// Produces a patchset (`sqlite3session_patchset`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// See [`sqlite3session_changeset`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_patchset(
    session: *mut sqlite3_session,
    pn_patchset: *mut c_int,
    pp_patchset: *mut *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3session_patchset_inner(session, pn_patchset, pp_patchset) })
}

unsafe fn sqlite3session_isempty_inner(session: *mut sqlite3_session) -> c_int {
    if session.is_null() {
        return 1;
    }
    // SAFETY: session is live per caller contract.
    c_int::from(!session_has_rows(unsafe { &*session }))
}

/// Whether a session is empty (`sqlite3session_isempty`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_isempty(session: *mut sqlite3_session) -> c_int {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3session_isempty_inner(session) })
}

unsafe fn sqlite3session_changeset_size_inner(session: *mut sqlite3_session) -> i64 {
    if session.is_null() {
        return 0;
    }
    // SAFETY: session is live per caller contract.
    let session = unsafe { &*session };
    if !session.config_size {
        return 0;
    }
    i64::try_from(generate_changeset(session, false).len()).unwrap_or(i64::MAX)
}

/// Upper bound on the changeset size (`sqlite3session_changeset_size`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_changeset_size(session: *mut sqlite3_session) -> i64 {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3session_changeset_size_inner(session) })
}

unsafe fn sqlite3session_memory_used_inner(session: *mut sqlite3_session) -> i64 {
    if session.is_null() {
        return 0;
    }
    // SAFETY: session is live per caller contract.
    session_memory_used(unsafe { &*session })
}

/// Heap memory attributed to a session (`sqlite3session_memory_used`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_memory_used(session: *mut sqlite3_session) -> i64 {
    crate::ffi_catch_unwind(0, || unsafe { sqlite3session_memory_used_inner(session) })
}

unsafe fn sqlite3session_diff_inner(
    session: *mut sqlite3_session,
    _from_db: *const c_char,
    _z_tab: *const c_char,
    _z_from: *const c_char,
    _pz_err_msg: *mut *mut c_char,
) -> c_int {
    if session.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: session is live per caller contract.
    let db = unsafe { &mut *(*session).db };
    db.set_error(SQLITE_ERROR, "sqlite3session_diff is not supported");
    SQLITE_ERROR
}

/// Compares a table in another database with the session
/// (`sqlite3session_diff`).
///
/// Cross-database diffing is not implemented; returns `SQLITE_ERROR` with an
/// explanatory message on the connection.
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `session` must be NULL or a live session; `from_db`, `z_tab`, `z_from`
/// must be NULL or valid C strings; `pz_err_msg` must be NULL or writable for
/// one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_diff(
    session: *mut sqlite3_session,
    _from_db: *const c_char,
    _z_tab: *const c_char,
    _z_from: *const c_char,
    _pz_err_msg: *mut *mut c_char,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3session_diff_inner(session, _from_db, _z_tab, _z_from, _pz_err_msg) })
}

/***
 * Changeset iterator.
 */

/// Changeset iterator, the C-side `sqlite3_changeset_iter`.
pub struct sqlite3_changeset_iter {
    changes: Vec<Change>,
    next_index: usize,
    current: Option<usize>,
    table_c: CString,
    pk_bytes: Vec<u8>,
    old_values: Vec<Option<sqlite3_value>>,
    new_values: Vec<Option<sqlite3_value>>,
    conflict_values: Vec<Option<sqlite3_value>>,
    conflict_type: c_int,
    fk_conflicts: c_int,
    error: c_int,
}

impl sqlite3_changeset_iter {
    fn load_current(&mut self) {
        self.table_c = CString::default();
        self.pk_bytes.clear();
        self.old_values.clear();
        self.new_values.clear();
        let Some(index) = self.current else {
            return;
        };
        let Some(change) = self.changes.get(index).cloned() else {
            return;
        };
        self.table_c = CString::new(change.table).unwrap_or_default();
        self.pk_bytes = change.pk.iter().map(|is_pk| u8::from(*is_pk)).collect();
        self.old_values = change
            .old
            .into_iter()
            .map(|value| value.map(sqlite3_value::new))
            .collect();
        self.new_values = change
            .new
            .into_iter()
            .map(|value| value.map(sqlite3_value::new))
            .collect();
    }

    fn current_change(&self) -> Option<&Change> {
        self.current.and_then(|index| self.changes.get(index))
    }
}

fn invert_changes(changes: &mut [Change]) -> Result<(), c_int> {
    for change in changes {
        match change.op {
            SQLITE_INSERT => {
                change.op = SQLITE_DELETE;
                change.old = change.new.clone();
                change.new = vec![None; change.n_col];
            }
            SQLITE_DELETE => {
                change.op = SQLITE_INSERT;
                change.new = change.old.clone();
                change.old = vec![None; change.n_col];
            }
            SQLITE_UPDATE => {
                let mut inverted_old = vec![None; change.n_col];
                let mut inverted_new = vec![None; change.n_col];
                for index in 0..change.n_col {
                    if change.pk.get(index).copied().unwrap_or(false) {
                        inverted_old[index] = change.old[index].clone();
                    } else if change.new[index].is_some() {
                        inverted_old[index] = change.new[index].clone();
                        inverted_new[index] = change.old[index].clone();
                    }
                }
                change.old = inverted_old;
                change.new = inverted_new;
            }
            _ => return Err(corrupt()),
        }
    }
    Ok(())
}

/// Creates a changeset iterator (`sqlite3changeset_start`).
///
/// # Safety
///
/// `pp` must be NULL or writable for one pointer; `changeset` must point to
/// `n_changeset` readable bytes.
unsafe fn sqlite3changeset_start_inner(
    pp: *mut *mut sqlite3_changeset_iter,
    n_changeset: c_int,
    changeset: *mut c_void,
) -> c_int {
    // SAFETY: forwarded contract from the caller.
    unsafe { sqlite3changeset_start_v2(pp, n_changeset, changeset, 0) }
}

/// Panic-guarded `sqlite3changeset_start` entry point. A Rust panic while
/// parsing untrusted changeset bytes is converted to `SQLITE_ERROR` instead
/// of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same pointer, length, and lifetime contract
/// as `sqlite3changeset_start_inner`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_start(
    pp: *mut *mut sqlite3_changeset_iter,
    n_changeset: c_int,
    changeset: *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3changeset_start_inner(pp, n_changeset, changeset)
    })
}

/// Creates a changeset iterator with flags (`sqlite3changeset_start_v2`).
///
/// # Safety
///
/// See [`sqlite3changeset_start`].
unsafe fn sqlite3changeset_start_v2_inner(
    pp: *mut *mut sqlite3_changeset_iter,
    n_changeset: c_int,
    changeset: *mut c_void,
    flags: c_int,
) -> c_int {
    if !pp.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pp = ptr::null_mut() };
    }
    if pp.is_null() || n_changeset < 0 || (n_changeset > 0 && changeset.is_null()) {
        return SQLITE_MISUSE;
    }
    let bytes: &[u8] = if n_changeset == 0 {
        &[]
    } else {
        // SAFETY: changeset points to n_changeset readable bytes per contract.
        unsafe { core::slice::from_raw_parts(changeset.cast::<u8>(), n_changeset as usize) }
    };
    let patchset = bytes.first() == Some(&b'P');
    let mut changes = match parse_changeset(bytes) {
        Ok(changes) => changes,
        Err(code) => return code,
    };
    if flags & SQLITE_CHANGESETSTART_INVERT != 0 {
        if patchset {
            return SQLITE_ERROR;
        }
        if let Err(code) = invert_changes(&mut changes) {
            return code;
        }
    }
    let iterator = Box::new(sqlite3_changeset_iter {
        changes,
        next_index: 0,
        current: None,
        table_c: CString::default(),
        pk_bytes: Vec::new(),
        old_values: Vec::new(),
        new_values: Vec::new(),
        conflict_values: Vec::new(),
        conflict_type: 0,
        fk_conflicts: 0,
        error: SQLITE_OK,
    });
    // SAFETY: pp is writable per caller contract.
    unsafe { *pp = Box::into_raw(iterator) };
    SQLITE_OK
}

/// Panic-guarded `sqlite3changeset_start_v2` entry point. A Rust panic while
/// parsing untrusted changeset bytes is converted to `SQLITE_ERROR` instead
/// of unwinding across the C ABI.
///
/// # Safety
///
/// The caller must uphold the same pointer, length, and lifetime contract
/// as `sqlite3changeset_start_v2_inner`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_start_v2(
    pp: *mut *mut sqlite3_changeset_iter,
    n_changeset: c_int,
    changeset: *mut c_void,
    flags: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe {
        sqlite3changeset_start_v2_inner(pp, n_changeset, changeset, flags)
    })
}

unsafe fn sqlite3changeset_next_inner(iterator: *mut sqlite3_changeset_iter) -> c_int {
    if iterator.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: iterator is live per caller contract.
    let iterator = unsafe { &mut *iterator };
    if iterator.error != SQLITE_OK {
        return iterator.error;
    }
    if iterator.next_index < iterator.changes.len() {
        iterator.current = Some(iterator.next_index);
        iterator.next_index += 1;
        iterator.load_current();
        SQLITE_ROW
    } else {
        iterator.current = None;
        SQLITE_DONE
    }
}

/// Advances a changeset iterator (`sqlite3changeset_next`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `iterator` must be NULL or a live changeset iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_next(iterator: *mut sqlite3_changeset_iter) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_next_inner(iterator) })
}

unsafe fn sqlite3changeset_op_inner(
    iterator: *mut sqlite3_changeset_iter,
    pz_tab: *mut *const c_char,
    pn_col: *mut c_int,
    p_op: *mut c_int,
    pb_indirect: *mut c_int,
) -> c_int {
    if iterator.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: iterator is live per caller contract.
    let iterator = unsafe { &mut *iterator };
    let Some(change) = iterator.current_change().cloned() else {
        return SQLITE_MISUSE;
    };
    if !pz_tab.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pz_tab = iterator.table_c.as_ptr() };
    }
    if !pn_col.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pn_col = c_int::try_from(change.n_col).unwrap_or(c_int::MAX) };
    }
    if !p_op.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *p_op = c_int::from(change.op) };
    }
    if !pb_indirect.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pb_indirect = c_int::from(change.indirect != 0) };
    }
    SQLITE_OK
}

/// Describes the current change (`sqlite3changeset_op`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `iterator` must be NULL or a live iterator; every non-NULL output pointer
/// must be writable for its type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_op(
    iterator: *mut sqlite3_changeset_iter,
    pz_tab: *mut *const c_char,
    pn_col: *mut c_int,
    p_op: *mut c_int,
    pb_indirect: *mut c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_op_inner(iterator, pz_tab, pn_col, p_op, pb_indirect) })
}

unsafe fn sqlite3changeset_pk_inner(
    iterator: *mut sqlite3_changeset_iter,
    pab_pk: *mut *mut u8,
    pn_col: *mut c_int,
) -> c_int {
    if iterator.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: iterator is live per caller contract.
    let iterator = unsafe { &mut *iterator };
    if iterator.current.is_none() {
        return SQLITE_MISUSE;
    }
    if !pab_pk.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pab_pk = iterator.pk_bytes.as_mut_ptr() };
    }
    if !pn_col.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pn_col = c_int::try_from(iterator.pk_bytes.len()).unwrap_or(c_int::MAX) };
    }
    SQLITE_OK
}

/// Reports the primary-key columns of the current change
/// (`sqlite3changeset_pk`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `iterator` must be NULL or a live iterator; `pab_pk` and `pn_col` must be
/// NULL or writable for a pointer and an int.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_pk(
    iterator: *mut sqlite3_changeset_iter,
    pab_pk: *mut *mut u8,
    pn_col: *mut c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_pk_inner(iterator, pab_pk, pn_col) })
}

unsafe fn sqlite3changeset_old_inner(
    iterator: *mut sqlite3_changeset_iter,
    index: c_int,
    pp_value: *mut *mut sqlite3_value,
) -> c_int {
    if !pp_value.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pp_value = ptr::null_mut() };
    }
    if iterator.is_null() || pp_value.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: iterator is live per caller contract.
    let iterator = unsafe { &mut *iterator };
    let Some(change) = iterator.current_change().cloned() else {
        return SQLITE_MISUSE;
    };
    if change.op == SQLITE_INSERT {
        return SQLITE_MISUSE;
    }
    let Ok(index) = usize::try_from(index) else {
        return SQLITE_RANGE;
    };
    if index >= change.n_col {
        return SQLITE_RANGE;
    }
    if let Some(Some(value)) = iterator.old_values.get_mut(index) {
        // SAFETY: writable per caller contract.
        unsafe { *pp_value = std::ptr::from_mut(value) };
    }
    SQLITE_OK
}

/// Reads an old.* value from the current change (`sqlite3changeset_old`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `iterator` must be NULL or a live iterator; `pp_value` must be NULL or
/// writable for one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_old(
    iterator: *mut sqlite3_changeset_iter,
    index: c_int,
    pp_value: *mut *mut sqlite3_value,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_old_inner(iterator, index, pp_value) })
}

unsafe fn sqlite3changeset_new_inner(
    iterator: *mut sqlite3_changeset_iter,
    index: c_int,
    pp_value: *mut *mut sqlite3_value,
) -> c_int {
    if !pp_value.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pp_value = ptr::null_mut() };
    }
    if iterator.is_null() || pp_value.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: iterator is live per caller contract.
    let iterator = unsafe { &mut *iterator };
    let Some(change) = iterator.current_change().cloned() else {
        return SQLITE_MISUSE;
    };
    if change.op == SQLITE_DELETE {
        return SQLITE_MISUSE;
    }
    let Ok(index) = usize::try_from(index) else {
        return SQLITE_RANGE;
    };
    if index >= change.n_col {
        return SQLITE_RANGE;
    }
    if let Some(Some(value)) = iterator.new_values.get_mut(index) {
        // SAFETY: writable per caller contract.
        unsafe { *pp_value = std::ptr::from_mut(value) };
    }
    SQLITE_OK
}

/// Reads a new.* value from the current change (`sqlite3changeset_new`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `iterator` must be NULL or a live iterator; `pp_value` must be NULL or
/// writable for one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_new(
    iterator: *mut sqlite3_changeset_iter,
    index: c_int,
    pp_value: *mut *mut sqlite3_value,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_new_inner(iterator, index, pp_value) })
}

unsafe fn sqlite3changeset_conflict_inner(
    iterator: *mut sqlite3_changeset_iter,
    index: c_int,
    pp_value: *mut *mut sqlite3_value,
) -> c_int {
    if !pp_value.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pp_value = ptr::null_mut() };
    }
    if iterator.is_null() || pp_value.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: iterator is live per caller contract.
    let iterator = unsafe { &mut *iterator };
    if iterator.conflict_type != SQLITE_CHANGESET_DATA
        && iterator.conflict_type != SQLITE_CHANGESET_CONFLICT
    {
        return SQLITE_MISUSE;
    }
    let Ok(index) = usize::try_from(index) else {
        return SQLITE_RANGE;
    };
    if index >= iterator.conflict_values.len() {
        return SQLITE_RANGE;
    }
    if let Some(Some(value)) = iterator.conflict_values.get_mut(index) {
        // SAFETY: writable per caller contract.
        unsafe { *pp_value = std::ptr::from_mut(value) };
    }
    SQLITE_OK
}

/// Reads a conflicting-row value (`sqlite3changeset_conflict`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `iterator` must be NULL or a live iterator; `pp_value` must be NULL or
/// writable for one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_conflict(
    iterator: *mut sqlite3_changeset_iter,
    index: c_int,
    pp_value: *mut *mut sqlite3_value,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_conflict_inner(iterator, index, pp_value) })
}

unsafe fn sqlite3changeset_fk_conflicts_inner(
    iterator: *mut sqlite3_changeset_iter,
    pn_out: *mut c_int,
) -> c_int {
    if iterator.is_null() || pn_out.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: iterator is live per caller contract.
    let iterator = unsafe { &*iterator };
    if iterator.conflict_type != SQLITE_CHANGESET_FOREIGN_KEY {
        return SQLITE_MISUSE;
    }
    // SAFETY: writable per caller contract.
    unsafe { *pn_out = iterator.fk_conflicts };
    SQLITE_OK
}

/// Number of foreign-key violations during apply
/// (`sqlite3changeset_fk_conflicts`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `iterator` must be NULL or a live iterator; `pn_out` must be NULL or
/// writable for an int.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_fk_conflicts(
    iterator: *mut sqlite3_changeset_iter,
    pn_out: *mut c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_fk_conflicts_inner(iterator, pn_out) })
}

unsafe fn sqlite3changeset_finalize_inner(iterator: *mut sqlite3_changeset_iter) -> c_int {
    if iterator.is_null() {
        return SQLITE_OK;
    }
    // SAFETY: iterator came from Box::into_raw and is finalized once.
    let iterator = unsafe { Box::from_raw(iterator) };
    iterator.error
}

/// Destroys a changeset iterator (`sqlite3changeset_finalize`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `iterator` must be NULL or an iterator from [`sqlite3changeset_start`] that
/// has not been finalized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_finalize(iterator: *mut sqlite3_changeset_iter) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_finalize_inner(iterator) })
}

/// Allocates and copies `bytes` for a changeset output parameter.
fn allocate_changeset(bytes: &[u8], pn: *mut c_int, pp: *mut *mut c_void) -> c_int {
    if !pn.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pn = 0 };
    }
    if !pp.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pp = ptr::null_mut() };
    }
    if bytes.is_empty() {
        return SQLITE_OK;
    }
    let Ok(size) = c_int::try_from(bytes.len()) else {
        return SQLITE_ERROR;
    };
    let buffer = crate::memory::alloc_bytes(bytes);
    if buffer.is_null() {
        return crate::SQLITE_NOMEM;
    }
    if !pn.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pn = size };
    }
    if !pp.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pp = buffer.cast() };
    }
    SQLITE_OK
}

/***
 * Changeset apply.
 */

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn table_columns(pager: &mut Pager, name: &str) -> Option<Vec<String>> {
    let def = pager.table_def(name).ok().flatten()?;
    Some(def.columns.iter().map(|column| column.name.clone()).collect())
}

fn conflict_kind(err: &EngineError) -> c_int {
    match err {
        EngineError::PrimaryKey(_) => SQLITE_CHANGESET_CONFLICT,
        EngineError::Conflict { primary_key: true, .. } => SQLITE_CHANGESET_CONFLICT,
        EngineError::Constraint(message) | EngineError::Conflict { message, .. } => {
            if message.starts_with("UNIQUE constraint failed") {
                SQLITE_CHANGESET_CONFLICT
            } else {
                SQLITE_CHANGESET_CONSTRAINT
            }
        }
        _ => 0,
    }
}

unsafe fn invoke_conflict(
    callback: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut sqlite3_changeset_iter) -> c_int>,
    arg: *mut c_void,
    kind: c_int,
    change: &Change,
    conflict: Vec<Option<Value>>,
) -> c_int {
    if change.op == SQLITE_DELETE && kind == SQLITE_CHANGESET_NOTFOUND {
        // no conflicting row
    }
    if change.op == SQLITE_UPDATE && kind == SQLITE_CHANGESET_NOTFOUND {
        // no conflicting row
    }
    let Some(callback) = callback else {
        return SQLITE_CHANGESET_ABORT;
    };
    let mut iter = Box::new(sqlite3_changeset_iter {
        changes: vec![change.clone()],
        next_index: 1,
        current: Some(0),
        table_c: CString::new(change.table.clone()).unwrap_or_default(),
        pk_bytes: change.pk.iter().map(|is_pk| u8::from(*is_pk)).collect(),
        old_values: change
            .old
            .iter()
            .cloned()
            .map(|value| value.map(sqlite3_value::new))
            .collect(),
        new_values: change
            .new
            .iter()
            .cloned()
            .map(|value| value.map(sqlite3_value::new))
            .collect(),
        conflict_values: conflict
            .into_iter()
            .map(|value| value.map(sqlite3_value::new))
            .collect(),
        conflict_type: kind,
        fk_conflicts: 0,
        error: SQLITE_OK,
    });
    // SAFETY: callback registered by caller; iterator lives for the call.
    unsafe { callback(arg, kind, &mut *iter) }
}

fn sql_error(db: &mut sqlite3, err: &EngineError) -> c_int {
    db.set_engine_error(err)
}

unsafe fn sqlite3changeset_apply_inner(
    db: *mut sqlite3,
    n_changeset: c_int,
    p_changeset: *mut c_void,
    x_filter: Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int>,
    x_conflict: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *mut sqlite3_changeset_iter) -> c_int,
    >,
    p_ctx: *mut c_void,
) -> c_int {
    // SAFETY: forwarded contract to v2.
    unsafe {
        sqlite3changeset_apply_v2(
            db,
            n_changeset,
            p_changeset,
            x_filter,
            x_conflict,
            p_ctx,
            ptr::null_mut(),
            ptr::null_mut(),
            0,
        )
    }
}

/// Applies a changeset or patchset to a database (`sqlite3changeset_apply`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `db` must be NULL or a live connection; `p_changeset` must point to
/// `n_changeset` readable bytes; `x_filter` and `x_conflict` must be NULL or
/// valid function pointers and `p_ctx` must remain valid during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_apply(
    db: *mut sqlite3,
    n_changeset: c_int,
    p_changeset: *mut c_void,
    x_filter: Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int>,
    x_conflict: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *mut sqlite3_changeset_iter) -> c_int,
    >,
    p_ctx: *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_apply_inner(db, n_changeset, p_changeset, x_filter, x_conflict, p_ctx) })
}

#[allow(clippy::too_many_arguments)]
unsafe fn sqlite3changeset_apply_v2_inner(
    db: *mut sqlite3,
    n_changeset: c_int,
    p_changeset: *mut c_void,
    x_filter: Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int>,
    x_conflict: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *mut sqlite3_changeset_iter) -> c_int,
    >,
    p_ctx: *mut c_void,
    pp_rebase: *mut *mut c_void,
    pn_rebase: *mut c_int,
    flags: c_int,
) -> c_int {
    if !pp_rebase.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pp_rebase = ptr::null_mut() };
    }
    if !pn_rebase.is_null() {
        // SAFETY: writable per caller contract.
        unsafe { *pn_rebase = 0 };
    }
    if db.is_null() || n_changeset < 0 || (n_changeset > 0 && p_changeset.is_null()) {
        return SQLITE_MISUSE;
    }
    let bytes: &[u8] = if n_changeset == 0 {
        &[]
    } else {
        // SAFETY: p_changeset points to n_changeset readable bytes.
        unsafe { core::slice::from_raw_parts(p_changeset.cast::<u8>(), n_changeset as usize) }
    };
    let mut changes = match parse_changeset(bytes) {
        Ok(changes) => changes,
        Err(code) => return code,
    };
    if flags & SQLITE_CHANGESETSTART_INVERT != 0
        && let Err(code) = invert_changes(&mut changes)
    {
        return code;
    }
    // SAFETY: db is live per caller contract.
    let handle = unsafe { &mut *db };
    let Some(pager) = handle.pager.as_mut() else {
        return SQLITE_MISUSE;
    };
    if let Err(err) = executor::execute(pager, "SAVEPOINT rusty_changeset") {
        return sql_error(handle, &err);
    }

    let mut filter_cache: HashMap<String, bool> = HashMap::new();
    for change in &changes {
        if let Some(callback) = x_filter {
            let allowed = *filter_cache
                .entry(change.table.to_ascii_lowercase())
                .or_insert_with(|| {
                    let c_name = CString::new(change.table.as_str()).unwrap_or_default();
                    // SAFETY: callback registered by caller; c_name lives for
                    // the duration of the call.
                    unsafe { callback(p_ctx, c_name.as_ptr()) != 0 }
                });
            if !allowed {
                continue;
            }
        }
        let Some(pager) = handle.pager.as_mut() else {
            return sql_error(handle, &EngineError::Message("connection is not open".into()));
        };
        let Some(columns) = table_columns(pager, &change.table) else {
            // No compatible table: skip this change, as SQLite does.
            continue;
        };
        if columns.len() < change.n_col {
            continue;
        }
        let quoted_table = quote_identifier(&change.table);
        let result = match change.op {
            SQLITE_INSERT => {
                let names: Vec<String> = columns[..change.n_col]
                    .iter()
                    .map(|column| quote_identifier(column))
                    .collect();
                let placeholders: Vec<String> =
                    (1..=change.n_col).map(|n| format!("?{n}")).collect();
                let sql = format!(
                    "INSERT INTO {quoted_table}({}) VALUES({})",
                    names.join(", "),
                    placeholders.join(", ")
                );
                let mut params = Params::new();
                for value in &change.new {
                    params.push(value.clone().unwrap_or(Value::Null));
                }
                executor::execute_with_params(pager, &sql, &params)
            }
            SQLITE_DELETE => {
                let mut predicates = Vec::new();
                let mut params = Params::new();
                let mut placeholder = 0usize;
                for (index, (column, is_pk)) in
                    columns[..change.n_col].iter().zip(&change.pk).enumerate()
                {
                    if *is_pk {
                        placeholder += 1;
                        predicates.push(format!("{} = ?{placeholder}", quote_identifier(column)));
                        params.push(change.old[index].clone().unwrap_or(Value::Null));
                    }
                }
                let sql = format!(
                    "DELETE FROM {quoted_table} WHERE {} RETURNING 1",
                    predicates.join(" AND ")
                );
                executor::execute_with_params(pager, &sql, &params)
            }
            SQLITE_UPDATE => {
                let mut assignments = Vec::new();
                let mut params = Params::new();
                let mut placeholder = 0usize;
                for (index, (column, is_pk)) in
                    columns[..change.n_col].iter().zip(&change.pk).enumerate()
                {
                    if !*is_pk
                        && let Some(value) = &change.new[index]
                    {
                        placeholder += 1;
                        assignments.push(format!("{} = ?{placeholder}", quote_identifier(column)));
                        params.push(value.clone());
                    }
                }
                if assignments.is_empty() {
                    continue;
                }
                let mut predicates = Vec::new();
                for (index, (column, is_pk)) in
                    columns[..change.n_col].iter().zip(&change.pk).enumerate()
                {
                    if *is_pk {
                        placeholder += 1;
                        predicates.push(format!("{} = ?{placeholder}", quote_identifier(column)));
                        params.push(change.old[index].clone().unwrap_or(Value::Null));
                    }
                }
                let sql = format!(
                    "UPDATE {quoted_table} SET {} WHERE {} RETURNING 1",
                    assignments.join(", "),
                    predicates.join(" AND ")
                );
                executor::execute_with_params(pager, &sql, &params)
            }
            _ => continue,
        };

        match result {
            Ok(query_result) => {
                if matches!(change.op, SQLITE_DELETE | SQLITE_UPDATE)
                    && query_result.rows.is_empty()
                {
                    // SAFETY: x_conflict is the caller's callback and the
                    // temporary iterator lives for the duration of the call.
                    let resolution = unsafe {
                        invoke_conflict(
                            x_conflict,
                            p_ctx,
                            SQLITE_CHANGESET_NOTFOUND,
                            change,
                            Vec::new(),
                        )
                    };
                    if resolution == SQLITE_CHANGESET_ABORT {
                        let _ = executor::execute(pager, "ROLLBACK TO rusty_changeset");
                        let _ = executor::execute(pager, "RELEASE rusty_changeset");
                        return SQLITE_ABORT;
                    }
                }
            }
            Err(err) => {
                let kind = conflict_kind(&err);
                if kind == 0 {
                    let code = sql_error(handle, &err);
                    let _ = executor::execute(
                        handle.pager.as_mut().expect("pager is open"),
                        "ROLLBACK TO rusty_changeset",
                    );
                    let _ = executor::execute(
                        handle.pager.as_mut().expect("pager is open"),
                        "RELEASE rusty_changeset",
                    );
                    return code;
                }
                // SAFETY: x_conflict is the caller's callback and the
                // temporary iterator lives for the duration of the call.
                let resolution =
                    unsafe { invoke_conflict(x_conflict, p_ctx, kind, change, Vec::new()) };
                match resolution {
                    SQLITE_CHANGESET_OMIT => {}
                    SQLITE_CHANGESET_ABORT => {
                        let _ = executor::execute(pager, "ROLLBACK TO rusty_changeset");
                        let _ = executor::execute(pager, "RELEASE rusty_changeset");
                        return SQLITE_ABORT;
                    }
                    SQLITE_CHANGESET_REPLACE => {
                        // Retry an INSERT with REPLACE; other conflicts are
                        // accepted as handled.
                        if change.op == SQLITE_INSERT {
                            let names: Vec<String> = columns[..change.n_col]
                                .iter()
                                .map(|column| quote_identifier(column))
                                .collect();
                            let placeholders: Vec<String> =
                                (1..=change.n_col).map(|n| format!("?{n}")).collect();
                            let sql = format!(
                                "INSERT OR REPLACE INTO {quoted_table}({}) VALUES({})",
                                names.join(", "),
                                placeholders.join(", ")
                            );
                            let mut params = Params::new();
                            for value in &change.new {
                                params.push(value.clone().unwrap_or(Value::Null));
                            }
                            if let Some(pager) = handle.pager.as_mut()
                                && let Err(err) =
                                    executor::execute_with_params(pager, &sql, &params)
                            {
                                return sql_error(handle, &err);
                            }
                        }
                    }
                    _ => {
                        let _ = executor::execute(pager, "ROLLBACK TO rusty_changeset");
                        let _ = executor::execute(pager, "RELEASE rusty_changeset");
                        return SQLITE_MISUSE;
                    }
                }
            }
        }
    }
    let Some(pager) = handle.pager.as_mut() else {
        return SQLITE_MISUSE;
    };
    if let Err(err) = executor::execute(pager, "RELEASE rusty_changeset") {
        return sql_error(handle, &err);
    }
    SQLITE_OK
}

/// Applies a changeset with flags and optional rebase output
/// (`sqlite3changeset_apply_v2`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// See [`sqlite3changeset_apply`].
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn sqlite3changeset_apply_v2(
    db: *mut sqlite3,
    n_changeset: c_int,
    p_changeset: *mut c_void,
    x_filter: Option<unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int>,
    x_conflict: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *mut sqlite3_changeset_iter) -> c_int,
    >,
    p_ctx: *mut c_void,
    pp_rebase: *mut *mut c_void,
    pn_rebase: *mut c_int,
    flags: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_apply_v2_inner(db, n_changeset, p_changeset, x_filter, x_conflict, p_ctx, pp_rebase, pn_rebase, flags) })
}

#[allow(clippy::too_many_arguments)]
unsafe fn sqlite3changeset_apply_v3_inner(
    db: *mut sqlite3,
    n_changeset: c_int,
    p_changeset: *mut c_void,
    x_filter: Option<
        unsafe extern "C" fn(*mut c_void, *mut sqlite3_changeset_iter) -> c_int,
    >,
    x_conflict: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *mut sqlite3_changeset_iter) -> c_int,
    >,
    p_ctx: *mut c_void,
    pp_rebase: *mut *mut c_void,
    pn_rebase: *mut c_int,
    flags: c_int,
) -> c_int {
    if x_filter.is_none() {
        // SAFETY: forwarded contract to v2.
        return unsafe {
            sqlite3changeset_apply_v2(
                db,
                n_changeset,
                p_changeset,
                None,
                x_conflict,
                p_ctx,
                pp_rebase,
                pn_rebase,
                flags,
            )
        };
    }
    if db.is_null() || n_changeset < 0 || (n_changeset > 0 && p_changeset.is_null()) {
        return SQLITE_MISUSE;
    }
    let bytes: &[u8] = if n_changeset == 0 {
        &[]
    } else {
        // SAFETY: p_changeset points to n_changeset readable bytes.
        unsafe { core::slice::from_raw_parts(p_changeset.cast::<u8>(), n_changeset as usize) }
    };
    let mut changes = match parse_changeset(bytes) {
        Ok(changes) => changes,
        Err(code) => return code,
    };
    if flags & SQLITE_CHANGESETSTART_INVERT != 0
        && let Err(code) = invert_changes(&mut changes)
    {
        return code;
    }
    let callback = x_filter.expect("checked above");
    let mut accepted = Vec::new();
    for change in &changes {
        let mut iter = Box::new(sqlite3_changeset_iter {
            changes: vec![change.clone()],
            next_index: 1,
            current: Some(0),
            table_c: CString::new(change.table.clone()).unwrap_or_default(),
            pk_bytes: change.pk.iter().map(|is_pk| u8::from(*is_pk)).collect(),
            old_values: change
                .old
                .iter()
                .cloned()
                .map(|value| value.map(sqlite3_value::new))
                .collect(),
            new_values: change
                .new
                .iter()
                .cloned()
                .map(|value| value.map(sqlite3_value::new))
                .collect(),
            conflict_values: Vec::new(),
            conflict_type: 0,
            fk_conflicts: 0,
            error: SQLITE_OK,
        });
        // SAFETY: callback registered by caller; iter lives for the call.
        if unsafe { callback(p_ctx, &mut *iter) } != 0 {
            accepted.push(change.clone());
        }
    }
    let mut filtered = Vec::new();
    let mut index = 0usize;
    while index < accepted.len() {
        let table_name = accepted[index].table.clone();
        let mut table_end = index;
        while table_end < accepted.len() && accepted[table_end].table == table_name {
            table_end += 1;
        }
        let table = SessionTable {
            meta: TableMeta {
                name: table_name,
                columns: vec![String::new(); accepted[index].n_col],
                pk: accepted[index].pk.clone(),
            },
            rows: Vec::new(),
        };
        encode_table(&mut filtered, &table, &accepted[index..table_end], false);
        index = table_end;
    }
    if filtered.is_empty() {
        return SQLITE_OK;
    }
    // SAFETY: filtered points to readable bytes for the call; the filter
    // already ran, so the invert flag is cleared.
    unsafe {
        sqlite3changeset_apply_v2(
            db,
            c_int::try_from(filtered.len()).unwrap_or(c_int::MAX),
            filtered.as_mut_ptr().cast(),
            None,
            x_conflict,
            p_ctx,
            pp_rebase,
            pn_rebase,
            flags & !SQLITE_CHANGESETSTART_INVERT,
        )
    }
}

/// Applies a changeset with an iterator filter (`sqlite3changeset_apply_v3`).
///
/// The iterator-filter variant falls back to the table filter form when
/// `x_filter` is NULL; otherwise each change is forwarded to `x_filter` as a
/// one-change iterator.
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// See [`sqlite3changeset_apply`].
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn sqlite3changeset_apply_v3(
    db: *mut sqlite3,
    n_changeset: c_int,
    p_changeset: *mut c_void,
    x_filter: Option<
        unsafe extern "C" fn(*mut c_void, *mut sqlite3_changeset_iter) -> c_int,
    >,
    x_conflict: Option<
        unsafe extern "C" fn(*mut c_void, c_int, *mut sqlite3_changeset_iter) -> c_int,
    >,
    p_ctx: *mut c_void,
    pp_rebase: *mut *mut c_void,
    pn_rebase: *mut c_int,
    flags: c_int,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_apply_v3_inner(db, n_changeset, p_changeset, x_filter, x_conflict, p_ctx, pp_rebase, pn_rebase, flags) })
}

unsafe fn sqlite3changeset_invert_inner(
    n_in: c_int,
    in_changeset: *mut c_void,
    pn_out: *mut c_int,
    p_out: *mut *mut c_void,
) -> c_int {
    if n_in < 0 || (n_in > 0 && in_changeset.is_null()) {
        return SQLITE_MISUSE;
    }
    let bytes: &[u8] = if n_in == 0 {
        &[]
    } else {
        // SAFETY: in_changeset points to n_in readable bytes.
        unsafe { core::slice::from_raw_parts(in_changeset.cast::<u8>(), n_in as usize) }
    };
    let mut changes = match parse_changeset(bytes) {
        Ok(changes) => changes,
        Err(code) => return code,
    };
    let patchset = bytes.first() == Some(&b'P');
    if let Err(code) = invert_changes(&mut changes) {
        return code;
    }
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < changes.len() {
        let table_end = {
            let name = changes[index].table.clone();
            let mut end = index;
            while end < changes.len() && changes[end].table == name {
                end += 1;
            }
            end
        };
        let table = SessionTable {
            meta: TableMeta {
                name: changes[index].table.clone(),
                columns: vec![String::new(); changes[index].n_col],
                pk: changes[index].pk.clone(),
            },
            rows: Vec::new(),
        };
        encode_table(&mut out, &table, &changes[index..table_end], patchset);
        index = table_end;
    }
    // SAFETY: outputs nullable per contract.
    allocate_changeset(&out, pn_out, p_out)
}

/// Inverts a changeset (`sqlite3changeset_invert`).
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `in_changeset` must point to `n_in` readable bytes; `pn_out` and `p_out`
/// must be NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3changeset_invert(
    n_in: c_int,
    in_changeset: *mut c_void,
    pn_out: *mut c_int,
    p_out: *mut *mut c_void,
) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3changeset_invert_inner(n_in, in_changeset, pn_out, p_out) })
}

unsafe fn sqlite3session_config_inner(op: c_int, p_arg: *mut c_void) -> c_int {
    if op != SQLITE_SESSION_CONFIG_STRMSIZE {
        return SQLITE_ERROR;
    }
    if p_arg.is_null() {
        return SQLITE_MISUSE;
    }
    // SAFETY: p_arg points to an int per contract.
    let value = unsafe { *p_arg.cast::<c_int>() };
    if value > 0 {
        STRM_SIZE.store(value, std::sync::atomic::Ordering::Relaxed);
    }
    SQLITE_OK
}

/// Configures the session extension (`sqlite3session_config`).
///
/// Only [`SQLITE_SESSION_CONFIG_STRMSIZE`] is defined; the streaming chunk
/// size is accepted and recorded.
///
/// # Safety
///
/// Callers must uphold the inner contract.
///
/// `p_arg` must be NULL or point to a readable `int`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3session_config(op: c_int, p_arg: *mut c_void) -> c_int {
    crate::ffi_catch_unwind(crate::SQLITE_ERROR, || unsafe { sqlite3session_config_inner(op, p_arg) })
}

static STRM_SIZE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(4096);
