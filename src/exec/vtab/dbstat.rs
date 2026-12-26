//! The `dbstat` and `sqlite_dbpage` modules.

use crate::{
    ext::{
        Column, Constraint, ConstraintOp, Cursor, IndexInfo, Module, OrderBy, Table, TableSchema,
    },
    storage::{pager::Pager, record::Value, schema, varint},
};

use super::Result;

/// `dbstat`.
pub struct Dbstat;
/// `sqlite_dbpage`.
pub struct Dbpage;

/// One `dbstat` row.
#[derive(Clone)]
struct StatRow {
    name: String,
    path: String,
    pageno: u32,
    page_type: &'static str,
    ncell: u32,
    payload: i64,
    unused: u32,
    mx_payload: i64,
    pgsize: u32,
}

/// `dbstat` table instance.
pub struct DbstatTable {
    schema: TableSchema,
    rows: Vec<StatRow>,
}

/// `dbstat` cursor.
pub struct DbstatCursor {
    all_rows: Vec<StatRow>,
    rows: Vec<StatRow>,
    position: usize,
    aggregate: bool,
}

/// `sqlite_dbpage` table instance.
pub struct DbpageTable {
    schema: TableSchema,
    pages: Vec<(u32, Vec<u8>)>,
}

/// `sqlite_dbpage` cursor.
pub struct DbpageCursor {
    pages: Vec<(u32, Vec<u8>)>,
    position: usize,
}

fn dbstat_schema() -> TableSchema {
    TableSchema::new(vec![
        Column::new("name", "TEXT"),
        Column::new("path", "TEXT"),
        Column::new("pageno", "INTEGER"),
        Column::new("pagetype", "TEXT"),
        Column::new("ncell", "INTEGER"),
        Column::new("payload", "INTEGER"),
        Column::new("unused", "INTEGER"),
        Column::new("mx_payload", "INTEGER"),
        Column::new("pgoffset", "INTEGER"),
        Column::new("pgsize", "INTEGER"),
        Column::hidden("schema", "TEXT"),
        Column::hidden("aggregate", "BOOLEAN"),
    ])
}

impl Module for Dbstat {
    fn name(&self) -> &'static str {
        "dbstat"
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn connect(&self, _args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(DbstatTable {
            schema: dbstat_schema(),
            rows: Vec::new(),
        }))
    }

    fn connect_with_pager(&self, pager: &mut Pager, _args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(DbstatTable {
            schema: dbstat_schema(),
            rows: collect_dbstat(pager)?,
        }))
    }
}

impl Table for DbstatTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: self.rows.len() as f64,
            ..IndexInfo::default()
        };
        for (position, constraint) in constraints.iter().enumerate() {
            if constraint.usable && constraint.column == 10 && constraint.op == ConstraintOp::Eq {
                info.used.push(position);
            }
            if constraint.usable && constraint.column == 11 && constraint.op == ConstraintOp::Eq {
                info.used.push(position);
            }
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(DbstatCursor {
            all_rows: self.rows.clone(),
            rows: self.rows.clone(),
            position: 0,
            aggregate: false,
        }))
    }
}

impl Cursor for DbstatCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        let mut rows = self.all_rows.clone();
        let mut aggregate = false;
        for arg in args {
            match arg {
                Value::Text(schema_name) => {
                    rows.retain(|_| schema_name.eq_ignore_ascii_case("main"));
                }
                Value::Integer(v) => {
                    aggregate = *v != 0;
                }
                Value::Real(v) => {
                    aggregate = *v != 0.0;
                }
                _ => {}
            }
        }
        self.aggregate = aggregate;
        self.rows = if aggregate { aggregate_rows(&rows) } else { rows };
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
        let page_size = row.pgsize;
        Ok(match column {
            0 => Value::Text(row.name.clone()),
            1 => {
                if self.aggregate {
                    Value::Null
                } else {
                    Value::Text(row.path.clone())
                }
            }
            2 => Value::Integer(i64::from(row.pageno)),
            3 => {
                if self.aggregate {
                    Value::Null
                } else {
                    Value::Text(row.page_type.to_owned())
                }
            }
            4 => Value::Integer(i64::from(row.ncell)),
            5 => Value::Integer(row.payload),
            6 => Value::Integer(i64::from(row.unused)),
            7 => Value::Integer(row.mx_payload),
            8 => {
                if self.aggregate {
                    Value::Null
                } else {
                    Value::Integer(i64::from(row.pageno - 1) * i64::from(page_size))
                }
            }
            9 => Value::Integer(i64::from(page_size)),
            10 => Value::Text("main".to_owned()),
            11 => Value::Integer(i64::from(self.aggregate)),
            _ => Value::Null,
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self
            .rows
            .get(self.position)
            .map_or(0, |row| i64::from(row.pageno)))
    }
}

fn aggregate_rows(rows: &[StatRow]) -> Vec<StatRow> {
    let mut out: Vec<StatRow> = Vec::new();
    for row in rows {
        if let Some(acc) = out.iter_mut().find(|r| r.name == row.name) {
            acc.ncell += row.ncell;
            acc.payload += row.payload;
            acc.unused += row.unused;
            acc.mx_payload = acc.mx_payload.max(row.mx_payload);
        } else {
            out.push(StatRow {
                name: row.name.clone(),
                path: String::new(),
                pageno: 1,
                page_type: "",
                ncell: row.ncell,
                payload: row.payload,
                unused: row.unused,
                mx_payload: row.mx_payload,
                pgsize: row.pgsize,
            });
        }
    }
    out
}

fn collect_dbstat(pager: &mut Pager) -> Result<Vec<StatRow>> {
    let entries = schema::load(pager)?;
    let page_size = pager.header().page_size;
    let mut rows = Vec::new();
    walk(pager, 1, "/", "sqlite_schema", page_size, &mut rows)?;
    for entry in entries.iter() {
        if entry.root_page > 0 {
            walk(
                pager,
                entry.root_page,
                "/",
                &entry.name,
                page_size,
                &mut rows,
            )?;
        }
    }
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    pager: &mut Pager,
    pageno: u32,
    path: &str,
    name: &str,
    page_size: u32,
    rows: &mut Vec<StatRow>,
) -> Result<()> {
    let page = pager.read_page(pageno)?;
    let header = if pageno == 1 { 100 } else { 0 };
    let page_type = page[header];
    let interior = matches!(page_type, 2 | 5);
    let leaf = matches!(page_type, 10 | 13);
    if !interior && !leaf {
        return Ok(());
    }
    let ncell = u32::from(u16::from_be_bytes([page[header + 3], page[header + 4]]));
    let mut payload = 0i64;
    let mut max_payload = 0i64;
    let mut cell_bytes = 0u64;
    let mut children = Vec::new();
    let mut overflow = Vec::new();
    let pointer_base = header + if interior { 12 } else { 8 };
    for index in 0..ncell as usize {
        let pointer_at = pointer_base + index * 2;
        let cell = u16::from_be_bytes([page[pointer_at], page[pointer_at + 1]]) as usize;
        let (local, full, size, child) = cell_info(&page, cell, page_type, page_size)?;
        payload += i64::from(local);
        max_payload = max_payload.max(i64::from(full));
        cell_bytes += u64::from(size);
        if let Some(child) = child {
            children.push(child);
        }
        if full > local {
            // The 4-byte first overflow page number is the last part of
            // the cell, after the local payload.
            let at = cell + size as usize - 4;
            let first = u32::from_be_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]]);
            overflow.push((index, first, u64::from(full - local)));
        }
    }
    if interior {
        let right = header + 8;
        children.push(u32::from_be_bytes([
            page[right],
            page[right + 1],
            page[right + 2],
            page[right + 3],
        ]));
    }
    let header_size = if interior { 12 } else { 8 };
    let unused =
        u64::from(page_size) - header as u64 - header_size - u64::from(ncell) * 2 - cell_bytes;
    rows.push(StatRow {
        name: name.to_owned(),
        path: path.to_owned(),
        pageno,
        page_type: if interior { "internal" } else { "leaf" },
        ncell,
        payload,
        unused: unused as u32,
        mx_payload: max_payload,
        pgsize: page_size,
    });
    for (index, child) in children.into_iter().enumerate() {
        let child_path = format!("{path}{index:03x}/");
        walk(pager, child, &child_path, name, page_size, rows)?;
    }
    for (index, page, remaining) in overflow {
        let mut page = page;
        let mut remaining = remaining;
        let mut number = 0;
        while page != 0 && remaining > 0 {
            let data = pager.read_page(page)?;
            let payload = remaining.min(u64::from(page_size) - 4);
            // Only the final overflow page of a chain has unused space; the
            // earlier pages are filled completely.
            let unused = if remaining <= payload {
                u64::from(page_size) - 4 - payload
            } else {
                0
            };
            rows.push(StatRow {
                name: name.to_owned(),
                path: format!("{path}{index:03x}+{number:06x}"),
                pageno: page,
                page_type: "overflow",
                ncell: 0,
                payload: payload as i64,
                unused: unused as u32,
                mx_payload: 0,
                pgsize: page_size,
            });
            remaining -= payload;
            page = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
            number += 1;
        }
    }
    Ok(())
}

/// Parses one cell: (local payload, full payload, cell size, child page).
fn cell_info(
    page: &[u8],
    cell: usize,
    page_type: u8,
    page_size: u32,
) -> Result<(u32, u32, u32, Option<u32>)> {
    let usable = page_size;
    match page_type {
        // Interior table: left child then a rowid.
        5 => {
            let child =
                u32::from_be_bytes([page[cell], page[cell + 1], page[cell + 2], page[cell + 3]]);
            let (_, key_len) = varint::read(&page[cell + 4..])?;
            Ok((0, 0, 4 + key_len as u32, Some(child)))
        }
        // Leaf table: payload length, rowid, payload.
        13 => {
            let (payload, len) = varint::read(&page[cell..])?;
            let (_, rowid_len) = varint::read(&page[cell + len..])?;
            let local = local_payload(payload as u32, usable, true);
            let overflow = if payload as u32 > local { 4 } else { 0 };
            Ok((
                local,
                payload as u32,
                len as u32 + rowid_len as u32 + local + overflow,
                None,
            ))
        }
        // Interior index.
        2 => {
            let child =
                u32::from_be_bytes([page[cell], page[cell + 1], page[cell + 2], page[cell + 3]]);
            let (payload, len) = varint::read(&page[cell + 4..])?;
            let local = local_payload(payload as u32, usable, false);
            let overflow = if payload as u32 > local { 4 } else { 0 };
            Ok((
                local,
                payload as u32,
                4 + len as u32 + local + overflow,
                Some(child),
            ))
        }
        // Leaf index.
        _ => {
            let (payload, len) = varint::read(&page[cell..])?;
            let local = local_payload(payload as u32, usable, false);
            let overflow = if payload as u32 > local { 4 } else { 0 };
            Ok((local, payload as u32, len as u32 + local + overflow, None))
        }
    }
}

/// SQLite's local payload size for an overflowing cell.
fn local_payload(payload: u32, usable: u32, table_leaf: bool) -> u32 {
    let max_local = if table_leaf {
        usable - 35
    } else {
        ((usable - 12) * 64 / 255) - 23
    };
    if payload <= max_local {
        return payload;
    }
    let min_local = ((usable - 12) * 32 / 255) - 23;
    let surplus = min_local + ((payload - min_local) % (usable - 4));
    if surplus <= max_local {
        surplus
    } else {
        min_local
    }
}

impl Module for Dbpage {
    fn name(&self) -> &'static str {
        "sqlite_dbpage"
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn connect(&self, _args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(DbpageTable {
            schema: TableSchema::new(vec![
                Column::new("pgno", "INTEGER"),
                Column::new("data", "BLOB"),
                Column::hidden("schema", "TEXT"),
            ]),
            pages: Vec::new(),
        }))
    }

    fn connect_with_pager(&self, pager: &mut Pager, _args: &[Value]) -> Result<Box<dyn Table>> {
        let count = pager.db_size_pages();
        let mut snapshot = Vec::with_capacity(count as usize);
        for pageno in 1..=count {
            snapshot.push((pageno, pager.read_page(pageno)?));
        }
        Ok(Box::new(DbpageTable {
            schema: TableSchema::new(vec![
                Column::new("pgno", "INTEGER"),
                Column::new("data", "BLOB"),
                Column::hidden("schema", "TEXT"),
            ]),
            pages: snapshot,
        }))
    }
}

impl Table for DbpageTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo::default();
        for (position, constraint) in constraints.iter().enumerate() {
            if constraint.usable && constraint.column == 0 && constraint.op == ConstraintOp::Eq {
                info.used.push(position);
            }
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(DbpageCursor {
            pages: self.pages.clone(),
            position: 0,
        }))
    }
}

impl Cursor for DbpageCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        if let Some(Value::Integer(pgno)) = args.first() {
            self.pages.retain(|(entry, _)| i64::from(*entry) == *pgno);
        }
        self.position = 0;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.pages.len()
    }

    fn column(&mut self, column: usize) -> Result<Value> {
        let Some((pgno, data)) = self.pages.get(self.position) else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => Value::Integer(i64::from(*pgno)),
            1 => Value::Blob(data.clone()),
            _ => Value::Text("main".to_owned()),
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self
            .pages
            .get(self.position)
            .map_or(0, |(pgno, _)| i64::from(*pgno)))
    }
}
