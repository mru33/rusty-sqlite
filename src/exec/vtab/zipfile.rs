//! The `zipfile` virtual table: a read-only view over a ZIP archive.
//!
//! Matches the columns and behavior of the shell's `ext/misc/zipfile.c` for
//! scanning archives (including archives produced by the `zipfile()`
//! aggregate function).

use crate::{
    ext::{
        Column, Constraint, ConstraintOp, Cursor, IndexInfo, Module, OrderBy, Table, TableSchema,
    },
    storage::record::Value,
};

use super::Result;

/// `zipfile` module.
pub struct Zipfile;

/// One connected `zipfile` table.
pub struct ZipfileTable {
    schema: TableSchema,
    filename: Option<String>,
}

struct ZipEntry {
    name: String,
    mode: u32,
    mtime: u32,
    sz: u32,
    rawdata: Vec<u8>,
    method: u16,
}

/// Cursor over the entries of one archive.
pub struct ZipfileCursor {
    entries: Vec<ZipEntry>,
    position: usize,
    id: i64,
    filename: Option<String>,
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

    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        if args.len() > 1 {
            return Err(crate::error::Error::Message(
                "zipfile constructor requires one argument".to_owned(),
            ));
        }
        let filename = args.first().and_then(|arg| {
            if arg.is_null() {
                None
            } else {
                Some(dequote(
                    &(match arg {
                        Value::Blob(blob) => String::from_utf8_lossy(blob).into_owned(),
                        other => other.to_cli_string(),
                    }),
                ))
            }
        });
        Ok(Box::new(ZipfileTable {
            schema: zipfile_schema(),
            filename,
        }))
    }

    fn create(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        if args.len() != 1 {
            return Err(crate::error::Error::Message(
                "zipfile constructor requires one argument".to_owned(),
            ));
        }
        self.connect(args)
    }
}

/// Port of `zipfileDequote`.
fn dequote(input: &str) -> String {
    let bytes = input.as_bytes();
    let Some(&first) = bytes.first() else {
        return String::new();
    };
    if !matches!(first, b'"' | b'\'' | b'`' | b'[') {
        return input.to_owned();
    }
    let quote = if first == b'[' { b']' } else { first };
    let mut out = Vec::new();
    let mut index = 1usize;
    while index < bytes.len() {
        let byte = bytes[index];
        index += 1;
        if byte == quote {
            if bytes.get(index) == Some(&quote) {
                index += 1;
            } else {
                break;
            }
        }
        out.push(byte);
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Table for ZipfileTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut idx: Option<usize> = None;
        let mut unusable = false;
        for (position, constraint) in constraints.iter().enumerate() {
            if constraint.column != 7 {
                continue;
            }
            if !constraint.usable {
                unusable = true;
            } else if constraint.op == ConstraintOp::Eq {
                idx = Some(position);
            }
        }
        let mut info = IndexInfo {
            estimated_cost: 1000.0,
            ..IndexInfo::default()
        };
        if let Some(position) = idx {
            info.used.push(position);
            info.omit.push(position);
            info.idx_num = 1;
        } else if unusable {
            return Err(crate::error::Error::Message("no query solution".to_owned()));
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(ZipfileCursor {
            entries: Vec::new(),
            position: 0,
            id: 1,
            filename: self.filename.clone(),
        }))
    }
}

fn load_file(filename: &str) -> Result<Vec<ZipEntry>> {
    let bytes = std::fs::read(filename)
        .map_err(|_| crate::error::Error::Message(format!("cannot open file: {filename}")))?;
    parse_archive(&bytes, true)
}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes([
        *data.get(offset)?,
        *data.get(offset + 1)?,
    ]))
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *data.get(offset)?,
        *data.get(offset + 1)?,
        *data.get(offset + 2)?,
        *data.get(offset + 3)?,
    ]))
}

/// Port of `zipfileMtime`.
fn dos_to_unix(mdate: u16, mtime: u16) -> u32 {
    let mut year = 1980 + i32::from((mdate >> 9) & 0x7f);
    let mut month = i32::from((mdate >> 5) & 0x0f);
    let day = i32::from(mdate & 0x1f);
    let sec = i32::from(mtime & 0x1f) * 2;
    let min = i32::from((mtime >> 5) & 0x3f);
    let hour = i32::from((mtime >> 11) & 0x1f);
    if month <= 2 {
        year -= 1;
        month += 12;
    }
    let x1 = 36525 * (year + 4716) / 100;
    let x2 = 306_001 * (month + 1) / 10_000;
    let a = year / 100;
    let b = 2 - a + a / 4;
    let jd_sec = ((f64::from(x1 + x2 + day + b) - 1524.5) * 86400.0) as i64
        + i64::from(hour * 3600 + min * 60 + sec);
    (jd_sec - 24_405_875i64 * 8640) as u32
}

fn parse_archive(data: &[u8], allow_empty: bool) -> Result<Vec<ZipEntry>> {
    if data.is_empty() {
        if allow_empty {
            return Ok(Vec::new());
        }
        return Err(crate::error::Error::Message(
            "cannot find end of central directory record".to_owned(),
        ));
    }
    let mut eocd = None;
    if data.len() >= 22 {
        for offset in (0..=data.len() - 22).rev() {
            if data[offset..offset + 4] == [0x50, 0x4b, 0x05, 0x06] {
                eocd = Some(offset);
                break;
            }
        }
    }
    let Some(eocd) = eocd else {
        return Err(crate::error::Error::Message(
            "cannot find end of central directory record".to_owned(),
        ));
    };
    let n_entry = usize::from(u16_at(data, eocd + 8).unwrap_or(0));
    let cd_offset = u32_at(data, eocd + 16).unwrap_or(0) as usize;
    let mut entries = Vec::with_capacity(n_entry);
    let mut offset = cd_offset;
    for _ in 0..n_entry {
        if u32_at(data, offset) != Some(0x0201_4b50) {
            return Err(crate::error::Error::Message(
                "malformed central directory record".to_owned(),
            ));
        }
        let compression = u16_at(data, offset + 10).unwrap_or(0);
        let mtime = u16_at(data, offset + 12).unwrap_or(0);
        let mdate = u16_at(data, offset + 14).unwrap_or(0);
        let sz_compressed = u32_at(data, offset + 20).unwrap_or(0) as usize;
        let sz_uncompressed = u32_at(data, offset + 24).unwrap_or(0);
        let n_file = usize::from(u16_at(data, offset + 28).unwrap_or(0));
        let n_extra = usize::from(u16_at(data, offset + 30).unwrap_or(0));
        let n_comment = usize::from(u16_at(data, offset + 32).unwrap_or(0));
        let external_attr = u32_at(data, offset + 38).unwrap_or(0);
        let local_offset = u32_at(data, offset + 42).unwrap_or(0) as usize;
        let name_start = offset + 46;
        let name_end = name_start + n_file;
        let name =
            String::from_utf8_lossy(data.get(name_start..name_end).unwrap_or(&[])).into_owned();
        // Find the mtime in the extended-timestamp extra field if present.
        let extra_start = name_end;
        let extra_end = extra_start + n_extra;
        let mut mtime_unix = None;
        if let Some(extra) = data.get(extra_start..extra_end) {
            let mut pos = 0usize;
            while pos + 4 <= extra.len() {
                let tag = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
                let size = usize::from(u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]));
                pos += 4;
                if pos + size > extra.len() {
                    break;
                }
                if tag == 0x5455 && size >= 5 && extra[pos] & 1 != 0 {
                    mtime_unix = Some(u32::from_le_bytes([
                        extra[pos + 1],
                        extra[pos + 2],
                        extra[pos + 3],
                        extra[pos + 4],
                    ]));
                    break;
                }
                pos += size;
            }
        }
        let m_unix_time = mtime_unix.unwrap_or_else(|| dos_to_unix(mdate, mtime));
        if u32_at(data, local_offset) != Some(0x0403_4b50) {
            return Err(crate::error::Error::Message(
                "malformed local file header".to_owned(),
            ));
        }
        let lfh_n_file = usize::from(u16_at(data, local_offset + 26).unwrap_or(0));
        let lfh_n_extra = usize::from(u16_at(data, local_offset + 28).unwrap_or(0));
        let data_start = local_offset + 30 + lfh_n_file + lfh_n_extra;
        let rawdata = data
            .get(data_start..data_start + sz_compressed)
            .unwrap_or(&[])
            .to_vec();
        entries.push(ZipEntry {
            name,
            mode: external_attr >> 16,
            mtime: m_unix_time,
            sz: sz_uncompressed,
            rawdata,
            method: compression,
        });
        offset = extra_end + n_comment;
    }
    Ok(entries)
}

impl Cursor for ZipfileCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.entries.clear();
        self.position = 0;
        // The table's constructor argument wins over the hidden-column one.
        if let Some(filename) = &self.filename {
            self.entries = load_file(filename)?;
            return Ok(());
        }
        let Some(argument) = args.first() else {
            return Err(crate::error::Error::Message(
                "zipfile() function requires an argument".to_owned(),
            ));
        };
        self.entries = match argument {
            Value::Blob(blob) => parse_archive(blob, false)?,
            Value::Null => {
                return Err(crate::error::Error::Message(
                    "cannot open file: ".to_owned(),
                ));
            }
            other => {
                let text = other.to_cli_string();
                load_file(text.split('\0').next().unwrap_or(""))?
            }
        };
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.entries.len()
    }

    fn column(&mut self, column: usize) -> Result<Value> {
        let Some(entry) = self.entries.get(self.position) else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => Value::Text(entry.name.clone()),
            1 => Value::Integer(i64::from(entry.mode)),
            2 => Value::Integer(i64::from(entry.mtime)),
            3 => Value::Integer(i64::from(entry.sz)),
            4 => {
                if entry.sz > 0 || !is_directory(entry) {
                    Value::Blob(entry.rawdata.clone())
                } else {
                    Value::Null
                }
            }
            5 => {
                if entry.sz > 0 {
                    match entry.method {
                        0 => Value::Blob(entry.rawdata.clone()),
                        8 => {
                            let data =
                                crate::exec::eval::functions::zipfile::inflate_raw(&entry.rawdata)
                                    .map_err(|_| {
                                        crate::error::Error::Message("inflate() failed".to_owned())
                                    })?;
                            Value::Blob(data)
                        }
                        _ => Value::Null,
                    }
                } else if !is_directory(entry) {
                    Value::Blob(Vec::new())
                } else {
                    Value::Null
                }
            }
            6 => Value::Integer(i64::from(entry.method)),
            _ => Value::Integer(self.id),
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.position as i64 + 1)
    }
}

fn is_directory(entry: &ZipEntry) -> bool {
    entry.mode & 0o040_000 != 0 || entry.name.ends_with('/')
}
