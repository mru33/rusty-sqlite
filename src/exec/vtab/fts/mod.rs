//! FTS3 and FTS4 virtual tables.
//!
//! Shadow tables use SQLite's on-disk layout: `%_content` stores the
//! documents, `%_segdir` stores segment leaves (a single level-0 leaf is
//! kept in `root`), `%_segments` is reserved for multi-block leaves,
//! `%_docsize` stores per-document column token counts and `%_stat` stores the
//! table-wide totals. The inverted index uses SQLite's FTS3 leaf and doclist
//! encoding so an oracle SQLite build can read databases written here.

#![allow(clippy::too_many_lines, clippy::type_complexity)]

mod query;
pub(crate) mod tokenizer;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    rc::Rc,
};

use crate::{
    ext::{
        Auxiliary, Column, Constraint, ConstraintOp, Cursor, IndexInfo, Module, OrderBy,
        ShadowTable, Table, TableSchema,
    },
    storage::{
        btree_write::BtreeWriter,
        pager::Pager,
        record::{self, Value},
        schema, table,
    },
};

use super::{Error, Result};

use query::{Atom, CompiledQuery, Node, TermSpec};
use tokenizer::{Token, Tokenizer};

/// The `fts3` module.
pub static FTS3: FtsModule = FtsModule { fts4: false };
/// The `fts4` module.
pub static FTS4: FtsModule = FtsModule { fts4: true };

/// FTS3 or FTS4.
pub struct FtsModule {
    fts4: bool,
}

/// How document content is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ContentMode {
    /// Content lives in `%_content`.
    Contentful,
    /// Content is read from an external table.
    External(String),
    /// Only the index is stored (`content=''`).
    Contentless,
}

/// Parsed module arguments.
#[derive(Debug, Clone)]
struct FtsConfig {
    fts4: bool,
    columns: Vec<String>,
    tokenizer: Tokenizer,
    content: ContentMode,
    /// Name of the hidden language-id column when `languageid=` was given.
    languageid: Option<String>,
    notindexed: Vec<usize>,
    #[allow(dead_code)]
    prefix: Vec<usize>,
}

impl FtsConfig {
    fn languageid_name(&self) -> &str {
        self.languageid.as_deref().unwrap_or("__langid")
    }

    fn visible_columns(&self) -> usize {
        self.columns.len()
    }
}

fn strip_quotes(raw: &str) -> String {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
            || (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"'))
    {
        let quote = char::from(bytes[0]);
        let inner = &trimmed[1..trimmed.len() - 1];
        inner.replace(&format!("{quote}{quote}"), &quote.to_string())
    } else {
        trimmed.to_owned()
    }
}

/// Splits a tokenizer specification into whitespace-separated words,
/// respecting single and double quotes.
fn split_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    if chars.peek() == Some(&q) {
                        current.push(ch);
                        chars.next();
                    } else {
                        quote = None;
                    }
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                } else if ch.is_whitespace() {
                    if !current.is_empty() {
                        words.push(std::mem::take(&mut current));
                    }
                } else {
                    current.push(ch);
                }
            }
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn parse_tokenizer(raw: &str) -> Result<Tokenizer> {
    let words = split_words(raw);
    let Some(name) = words.first() else {
        return Ok(Tokenizer::Simple);
    };
    match name.to_ascii_lowercase().as_str() {
        "simple" => Ok(Tokenizer::Simple),
        "porter" => Ok(Tokenizer::Porter),
        "unicode61" => {
            let mut remove_diacritics = 1u8;
            for word in words.iter().skip(1) {
                if let Some((key, value)) = word.split_once('=')
                    && key.eq_ignore_ascii_case("remove_diacritics")
                {
                    remove_diacritics = value.trim().parse::<u8>().unwrap_or(1);
                }
            }
            Ok(Tokenizer::Unicode61 { remove_diacritics })
        }
        other => Err(Error::Message(format!("unknown tokenizer: {other}"))),
    }
}

fn parse_config(fts4: bool, args: &[Value]) -> Result<FtsConfig> {
    let mut columns = Vec::new();
    let mut tokenizer = Tokenizer::Simple;
    let mut content = ContentMode::Contentful;
    let mut languageid = None;
    let mut notindexed_names = Vec::new();
    let mut prefix = Vec::new();
    for arg in args {
        let Value::Text(raw) = arg else {
            continue;
        };
        let trimmed = raw.trim();
        let option = trimmed.split_once('=').and_then(|(key, value)| {
            let key = key.trim().to_ascii_lowercase();
            if matches!(
                key.as_str(),
                "tokenize"
                    | "content"
                    | "languageid"
                    | "prefix"
                    | "notindexed"
                    | "compress"
                    | "uncompress"
                    | "matchinfo"
                    | "order"
                    | "automerge"
                    | "integrity-check"
            ) {
                Some((key, value.trim()))
            } else {
                None
            }
        });
        if let Some((key, value)) = option {
            match key.as_str() {
                "tokenize" => tokenizer = parse_tokenizer(value)?,
                "content" => {
                    if !fts4 {
                        // FTS3 always stores content.
                        continue;
                    }
                    let value = strip_quotes(value);
                    if value.is_empty() {
                        content = ContentMode::Contentless;
                    } else {
                        content = ContentMode::External(value);
                    }
                }
                "languageid" => {
                    let value = strip_quotes(value);
                    languageid = Some(value);
                }
                "prefix" => {
                    for item in strip_quotes(value).split(',') {
                        if let Ok(size) = item.trim().parse::<usize>() {
                            prefix.push(size);
                        }
                    }
                }
                "notindexed" => notindexed_names.push(strip_quotes(value)),
                _ => {}
            }
        } else {
            let name = strip_quotes(trimmed);
            if !name.is_empty() {
                columns.push(name);
            }
        }
    }
    if columns.is_empty() {
        return Err(Error::Message("no columns specified".to_owned()));
    }
    let mut notindexed = Vec::new();
    for name in notindexed_names {
        if let Some(index) = columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(&name))
        {
            notindexed.push(index);
        } else {
            return Err(Error::Message(format!("no such column: {name}")));
        }
    }
    Ok(FtsConfig {
        fts4,
        columns,
        tokenizer,
        content,
        languageid,
        notindexed,
        prefix,
    })
}

fn shadow_declaration(config: &FtsConfig) -> Vec<ShadowTable> {
    let mut tables = Vec::new();
    if config.content == ContentMode::Contentful {
        let mut declaration = String::from("docid INTEGER PRIMARY KEY");
        for (index, column) in config.columns.iter().enumerate() {
            let _ = write!(declaration, ", 'c{index}{}'", column.replace('\'', "''"));
        }
        if config.languageid.is_some() {
            declaration.push_str(", langid");
        }
        tables.push(ShadowTable {
            suffix: "content".to_owned(),
            declaration,
        });
    }
    tables.push(ShadowTable {
        suffix: "segments".to_owned(),
        declaration: "blockid INTEGER PRIMARY KEY, block BLOB".to_owned(),
    });
    tables.push(ShadowTable {
        suffix: "segdir".to_owned(),
        declaration: "level INTEGER,idx INTEGER,start_block INTEGER,leaves_end_block INTEGER,end_block INTEGER,root BLOB,PRIMARY KEY(level, idx)".to_owned(),
    });
    if config.fts4 {
        tables.push(ShadowTable {
            suffix: "docsize".to_owned(),
            declaration: "docid INTEGER PRIMARY KEY, size BLOB".to_owned(),
        });
        tables.push(ShadowTable {
            suffix: "stat".to_owned(),
            declaration: "id INTEGER PRIMARY KEY, value BLOB".to_owned(),
        });
    }
    tables
}

fn build_schema(table_name: &str, config: &FtsConfig) -> TableSchema {
    let mut columns: Vec<Column> = config
        .columns
        .iter()
        .map(|column| Column::new(column.clone(), ""))
        .collect();
    columns.push(Column::hidden(table_name.to_owned(), ""));
    columns.push(Column::hidden("docid", ""));
    columns.push(Column::hidden(config.languageid_name(), ""));
    TableSchema::new(columns)
}

impl Module for FtsModule {
    fn name(&self) -> &'static str {
        if self.fts4 { "fts4" } else { "fts3" }
    }

    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        let config = parse_config(self.fts4, args)?;
        Ok(Box::new(FtsTable {
            name: String::new(),
            schema: build_schema("", &config),
            config,
        }))
    }

    fn connect_named(
        &self,
        _pager: &mut Pager,
        table: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        let config = parse_config(self.fts4, args)?;
        Ok(Box::new(FtsTable {
            name: table.to_owned(),
            schema: build_schema(table, &config),
            config,
        }))
    }

    fn create_named(
        &self,
        pager: &mut Pager,
        table: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        self.connect_named(pager, table, args)
    }

    fn shadow_tables(&self, args: &[Value]) -> Vec<ShadowTable> {
        match parse_config(self.fts4, args) {
            Ok(config) => shadow_declaration(&config),
            Err(_) => Vec::new(),
        }
    }
}

/// One FTS3/FTS4 virtual table connection.
pub struct FtsTable {
    name: String,
    schema: TableSchema,
    config: FtsConfig,
}

impl Table for FtsTable {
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
            estimated_rows: 10,
            ..IndexInfo::default()
        };
        let match_position = constraints
            .iter()
            .position(|constraint| constraint.usable && constraint.op == ConstraintOp::Match);
        if let Some(position) = match_position {
            info.used.push(position);
            // Encode the column constrained by MATCH; hidden table columns
            // (table name, docid, langid) mean a table-wide match.
            info.idx_num = constraints[position].column as i64;
            info.idx_str = Some("match".to_owned());
            info.estimated_cost = 1.0;
            info.estimated_rows = 1;
            let ncols = self.config.visible_columns();
            let langid_column = ncols + 2;
            if let Some(langid_position) = constraints.iter().position(|constraint| {
                constraint.usable
                    && constraint.op == ConstraintOp::Eq
                    && constraint.column == langid_column
            }) {
                info.used.push(langid_position);
                info.idx_str = Some("match-langid".to_owned());
            }
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(FtsCursor {
            name: self.name.clone(),
            config: self.config.clone(),
            rows: Vec::new(),
            position: 0,
            aux: None,
        }))
    }

    fn open_with_pager(&mut self, _pager: &mut Pager) -> Result<Box<dyn Cursor>> {
        self.open()
    }

    fn update(&mut self, _args: &[Value]) -> Result<Option<i64>> {
        Err(Error::Unsupported("FTS writes without database access"))
    }

    fn update_with_pager(&mut self, pager: &mut Pager, args: &[Value]) -> Result<Option<i64>> {
        update_fts(pager, &self.name, &self.config, args)
    }
}

// ---------------------------------------------------------------------------
// Shadow-table storage
// ---------------------------------------------------------------------------

fn table_root(pager: &mut Pager, name: &str) -> Result<Option<u32>> {
    let entries = schema::load(pager)?;
    Ok(entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        .map(|entry| entry.root_page))
}

fn read_shadow(pager: &mut Pager, name: &str) -> Result<Vec<(i64, Vec<Value>)>> {
    match table_root(pager, name)? {
        Some(root) => table::scan(pager, root),
        None => Ok(Vec::new()),
    }
}

fn write_shadow(pager: &mut Pager, name: &str, rows: &[(i64, Vec<Value>)]) -> Result<()> {
    let root =
        table_root(pager, name)?.ok_or_else(|| Error::Message(format!("no such table: {name}")))?;
    let existing = table::scan(pager, root)?;
    let def = pager.table_def(name)?;
    let indexes = match &def {
        Some(def) => crate::exec::executor::load_indexes(pager, name, def)?,
        None => Vec::new(),
    };
    for (rowid, values) in &existing {
        if !indexes.is_empty() {
            let def = def.as_ref().expect("indexes require a table definition");
            crate::exec::executor::delete_index_entries(
                pager,
                &indexes,
                values,
                Some(*rowid),
                def,
            )?;
        }
    }
    let encoding = pager.header().text_encoding;
    let mut writer = BtreeWriter::table(pager, root);
    for (rowid, _) in existing {
        writer.delete_row(rowid)?;
    }
    for (rowid, values) in rows {
        writer.insert_row(*rowid, &record::encode_with(values, encoding))?;
    }
    drop(writer);
    for (rowid, values) in rows {
        if !indexes.is_empty() {
            let def = def.as_ref().expect("indexes require a table definition");
            crate::exec::executor::insert_index_entries(
                pager,
                &indexes,
                values,
                Some(*rowid),
                def,
            )?;
        }
    }
    Ok(())
}

/// One indexed document in the in-memory view of an FTS table.
#[derive(Debug, Clone)]
struct DocRecord {
    values: Vec<Value>,
    langid: Value,
    size: Vec<u32>,
}

/// In-memory view of an FTS table's stored content and inverted index.
#[derive(Debug, Clone, Default)]
struct FtsState {
    docs: BTreeMap<i64, DocRecord>,
    /// term -> docid -> (column, position) occurrences
    terms: BTreeMap<String, BTreeMap<i64, Vec<(usize, usize)>>>,
}

fn value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Text(text) => text.clone(),
        Value::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        other => other.to_cli_string(),
    }
}

fn doc_sizes(config: &FtsConfig, values: &[Value]) -> Vec<u32> {
    (0..config.visible_columns())
        .map(|column| {
            let value = values.get(column).unwrap_or(&Value::Null);
            if config.notindexed.contains(&column) {
                0
            } else {
                config.tokenizer.terms(&value_text(value)).len() as u32
            }
        })
        .collect()
}

/// FTS3/FTS4 variable-length integers are unsigned LEB128 (low 7-bit
/// groups first), unlike the big-endian varints used elsewhere in SQLite.
fn encode_fts_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn read_fts_varint(buf: &[u8], offset: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let Some(&byte) = buf.get(*offset) else {
            return Err(Error::InvalidDatabase("truncated varint"));
        };
        *offset += 1;
        if shift >= 64 {
            return Err(Error::InvalidDatabase("varint overflow"));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn encode_size(size: &[u32]) -> Vec<u8> {
    let mut out = Vec::new();
    for &count in size {
        encode_fts_varint(u64::from(count), &mut out);
    }
    out
}

fn decode_size(blob: &[u8], columns: usize) -> Result<Vec<u32>> {
    let mut out = vec![0u32; columns];
    let mut offset = 0;
    for slot in &mut out {
        if offset >= blob.len() {
            break;
        }
        let value = read_fts_varint(blob, &mut offset)?;
        *slot = u32::try_from(value).unwrap_or(u32::MAX);
    }
    Ok(out)
}

/// Curiously, SQLite's FTS3/FTS4 leaf entries start with the shared prefix
/// length against the previous term. This is the encoder.
fn common_prefix(left: &str, right: &str) -> usize {
    left.as_bytes()
        .iter()
        .zip(right.as_bytes())
        .take_while(|(a, b)| a == b)
        .count()
}

fn encode_positions(occurrences: &[(usize, usize)], out: &mut Vec<u8>) {
    let mut grouped: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &(column, position) in occurrences {
        grouped.entry(column).or_default().push(position);
    }
    for (column, mut positions) in grouped {
        positions.sort_unstable();
        positions.dedup();
        if column > 0 {
            encode_fts_varint(1, out);
            encode_fts_varint(column as u64, out);
        }
        let mut previous = 0usize;
        for position in positions {
            let delta = position.saturating_sub(previous);
            encode_fts_varint((delta + 2) as u64, out);
            previous = position;
        }
    }
    // Terminator for the document's position list.
    out.push(0);
}

fn encode_leaf(terms: &BTreeMap<String, BTreeMap<i64, Vec<(usize, usize)>>>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut previous_term = String::new();
    for (term, docs) in terms {
        let prefix = common_prefix(&previous_term, term);
        let suffix = &term.as_bytes()[prefix..];
        encode_fts_varint(prefix as u64, &mut out);
        encode_fts_varint(suffix.len() as u64, &mut out);
        out.extend_from_slice(suffix);
        let mut doclist = Vec::new();
        let mut previous_docid = 0i64;
        for (&docid, occurrences) in docs {
            let delta = docid.saturating_sub(previous_docid);
            encode_fts_varint(delta.max(0) as u64, &mut doclist);
            encode_positions(occurrences, &mut doclist);
            previous_docid = docid;
        }
        encode_fts_varint(doclist.len() as u64, &mut out);
        out.extend_from_slice(&doclist);
        previous_term.clone_from(term);
    }
    out
}

/// One term entry decoded from a leaf.
struct LeafEntry {
    term: String,
    docs: Vec<(i64, Vec<(usize, usize)>)>,
}

fn read_varint(buf: &[u8], offset: &mut usize) -> Result<u64> {
    read_fts_varint(buf, offset)
}

fn parse_leaf(blob: &[u8]) -> Result<Vec<LeafEntry>> {
    let mut entries = Vec::new();
    let mut offset = 0usize;
    let mut previous_term = String::new();
    while offset < blob.len() {
        let prefix = read_varint(blob, &mut offset)? as usize;
        let suffix_len = read_varint(blob, &mut offset)? as usize;
        if offset + suffix_len > blob.len() {
            return Err(Error::InvalidDatabase("truncated FTS term"));
        }
        let suffix = String::from_utf8_lossy(&blob[offset..offset + suffix_len]).into_owned();
        offset += suffix_len;
        let prefix_bytes = previous_term
            .as_bytes()
            .get(..prefix.min(previous_term.len()))
            .unwrap_or(&[]);
        let mut term_bytes = prefix_bytes.to_vec();
        term_bytes.extend_from_slice(suffix.as_bytes());
        let term = String::from_utf8_lossy(&term_bytes).into_owned();
        let doclist_len = read_varint(blob, &mut offset)? as usize;
        if offset + doclist_len > blob.len() {
            return Err(Error::InvalidDatabase("truncated FTS doclist"));
        }
        let doclist = &blob[offset..offset + doclist_len];
        offset += doclist_len;
        let docs = parse_doclist(doclist)?;
        entries.push(LeafEntry {
            term: term.clone(),
            docs,
        });
        previous_term = term;
    }
    Ok(entries)
}

fn parse_doclist(doclist: &[u8]) -> Result<Vec<(i64, Vec<(usize, usize)>)>> {
    let mut docs = Vec::new();
    let mut offset = 0usize;
    let mut previous_docid = 0i64;
    while offset < doclist.len() {
        let delta = read_varint(doclist, &mut offset)? as i64;
        let docid = previous_docid + delta;
        previous_docid = docid;
        let mut occurrences = Vec::new();
        let mut column = 0usize;
        let mut previous_position = 0i64;
        loop {
            if offset >= doclist.len() {
                return Err(Error::InvalidDatabase("truncated FTS positions"));
            }
            let value = read_varint(doclist, &mut offset)?;
            if value == 0 {
                break;
            }
            if value == 1 {
                column = read_varint(doclist, &mut offset)? as usize;
                previous_position = 0;
                continue;
            }
            let position = previous_position + (value as i64 - 2);
            if position < 0 {
                return Err(Error::InvalidDatabase("negative FTS position"));
            }
            previous_position = position;
            occurrences.push((column, position as usize));
        }
        docs.push((docid, occurrences));
    }
    Ok(docs)
}

fn tokenize_document(
    config: &FtsConfig,
    values: &[Value],
) -> BTreeMap<String, Vec<(usize, usize)>> {
    let mut terms: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    for (column, value) in values.iter().enumerate() {
        if column >= config.visible_columns() || config.notindexed.contains(&column) {
            continue;
        }
        let text = value_text(value);
        for (position, term) in config.tokenizer.terms(&text).into_iter().enumerate() {
            terms.entry(term).or_default().push((column, position));
        }
    }
    terms
}

fn load_state(pager: &mut Pager, table: &str, config: &FtsConfig) -> Result<FtsState> {
    let mut state = FtsState::default();
    let ncols = config.visible_columns();
    if config.content == ContentMode::Contentful {
        for (rowid, fields) in read_shadow(pager, &format!("{table}_content"))? {
            let mut values = vec![Value::Null; ncols];
            for (index, value) in fields.iter().skip(1).take(ncols).enumerate() {
                values[index] = value.clone();
            }
            let langid = if config.languageid.is_some() {
                coerce_languageid(&fields.get(1 + ncols).cloned().unwrap_or(Value::Null))
            } else {
                Value::Integer(0)
            };
            state.docs.insert(
                rowid,
                DocRecord {
                    values,
                    langid,
                    size: Vec::new(),
                },
            );
        }
    }
    if config.fts4 {
        // `%_docsize` gives the indexed document set and token counts.
        for (rowid, fields) in read_shadow(pager, &format!("{table}_docsize"))? {
            let blob = match fields.get(1) {
                Some(Value::Blob(bytes)) => bytes.clone(),
                _ => Vec::new(),
            };
            let size = decode_size(&blob, ncols)?;
            state
                .docs
                .entry(rowid)
                .and_modify(|doc| doc.size.clone_from(&size))
                .or_insert(DocRecord {
                    values: vec![Value::Null; ncols],
                    langid: Value::Null,
                    size,
                });
        }
    }
    // Segments stored in the `%_segments` table, by block id.
    let segment_blocks: HashMap<i64, Vec<u8>> = read_shadow(pager, &format!("{table}_segments"))?
        .into_iter()
        .filter_map(|(rowid, fields)| match fields.get(1) {
            Some(Value::Blob(bytes)) => Some((rowid, bytes.clone())),
            _ => None,
        })
        .collect();
    let slots = 1 + config.prefix.len() as i64;
    for (_rowid, fields) in read_shadow(pager, &format!("{table}_segdir"))? {
        let level = match fields.first() {
            Some(Value::Integer(level)) => *level,
            _ => 0,
        };
        // Levels are grouped as (language_id * slots + prefix_slot) * 1024 plus
        // the merge level. Only slot 0 (the full-term index) is read; prefix
        // indexes are derived data.
        if level < 0 || (level / 1024) % slots != 0 {
            continue;
        }
        let start_block = match fields.get(2) {
            Some(Value::Integer(value)) => *value,
            _ => 0,
        };
        let leaves_end_block = match fields.get(3) {
            Some(Value::Integer(value)) => *value,
            _ => 0,
        };
        let mut leaves = Vec::new();
        if start_block > 0 && leaves_end_block >= start_block {
            for blockid in start_block..=leaves_end_block {
                if let Some(bytes) = segment_blocks.get(&blockid) {
                    leaves.push(bytes.clone());
                }
            }
        } else if let Some(Value::Blob(bytes)) = fields.get(5)
            && !bytes.is_empty()
        {
            leaves.push(bytes.clone());
        }
        for leaf in leaves {
            let Ok(entries) = parse_leaf(&leaf) else {
                continue;
            };
            for entry in entries {
                for (docid, occurrences) in entry.docs {
                    state
                        .terms
                        .entry(entry.term.clone())
                        .or_default()
                        .entry(docid)
                        .or_default()
                        .extend(occurrences);
                }
            }
        }
    }
    // Fill in missing sizes (FTS3 has no docsize shadow table).
    for doc in state.docs.values_mut() {
        if doc.size.len() != ncols {
            if config.content == ContentMode::Contentful {
                doc.size = doc_sizes(config, &doc.values);
            } else {
                doc.size = vec![0; ncols];
            }
        }
    }
    // Any doc referenced only by the index (e.g. a damaged or external table)
    // still appears in the doc set.
    let term_docids: HashSet<i64> = state
        .terms
        .values()
        .flat_map(|docs| docs.keys().copied())
        .collect();
    for docid in term_docids {
        state.docs.entry(docid).or_insert_with(|| DocRecord {
            values: vec![Value::Null; ncols],
            langid: Value::Null,
            size: vec![0; ncols],
        });
    }
    Ok(state)
}

/// Loads every row of an external content table through the FTS columns.
fn load_external_content(
    pager: &mut Pager,
    content_table: &str,
    config: &FtsConfig,
) -> Result<BTreeMap<i64, (Vec<Value>, Value)>> {
    let entries = schema::load(pager)?;
    let Some(entry) = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(content_table))
    else {
        return Err(Error::TableNotFound(content_table.to_owned()));
    };
    let def = pager
        .table_def(&entry.name)?
        .ok_or_else(|| Error::TableNotFound(content_table.to_owned()))?;
    let (columns, rows) =
        crate::exec::executor::load_rows_with_alias(pager, entry.root_page, &def)?;
    let positions: Vec<Option<usize>> = config
        .columns
        .iter()
        .map(|column| {
            columns
                .iter()
                .position(|name| name.eq_ignore_ascii_case(column))
        })
        .collect();
    let langid_position = config.languageid.as_ref().and_then(|name| {
        columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name))
    });
    let mut out = BTreeMap::new();
    for (rowid, row) in rows {
        let values: Vec<Value> = positions
            .iter()
            .map(|position| {
                position
                    .and_then(|index| row.get(index).cloned())
                    .unwrap_or(Value::Null)
            })
            .collect();
        let langid = coerce_languageid(
            &langid_position
                .and_then(|index| row.get(index).cloned())
                .unwrap_or(Value::Null),
        );
        out.insert(rowid, (values, langid));
    }
    Ok(out)
}

fn doc_langid(doc: &DocRecord) -> i64 {
    match &doc.langid {
        Value::Integer(value) => *value,
        Value::Real(value) => *value as i64,
        Value::Text(text) => text.trim().parse::<i64>().unwrap_or(0),
        Value::Null | Value::Blob(_) => 0,
    }
}

fn stat_blob(state: &FtsState, config: &FtsConfig) -> Vec<u8> {
    let ncols = config.visible_columns();
    let mut totals = vec![0u64; ncols];
    let mut text_bytes = 0u64;
    for doc in state.docs.values() {
        for (column, &count) in doc.size.iter().enumerate().take(ncols) {
            totals[column] += u64::from(count);
        }
        for value in &doc.values {
            text_bytes += value_text(value).len() as u64;
        }
    }
    let mut out = Vec::new();
    encode_fts_varint(state.docs.len() as u64, &mut out);
    for total in totals {
        encode_fts_varint(total, &mut out);
    }
    encode_fts_varint(text_bytes, &mut out);
    out
}

fn persist_state(
    pager: &mut Pager,
    table: &str,
    config: &FtsConfig,
    state: &FtsState,
) -> Result<()> {
    let ncols = config.visible_columns();
    match &config.content {
        ContentMode::Contentful => {
            let mut rows = Vec::with_capacity(state.docs.len());
            for (&docid, doc) in &state.docs {
                let mut fields = Vec::with_capacity(2 + ncols);
                fields.push(Value::Null);
                for column in 0..ncols {
                    fields.push(doc.values.get(column).cloned().unwrap_or(Value::Null));
                }
                if config.languageid.is_some() {
                    fields.push(doc.langid.clone());
                }
                rows.push((docid, fields));
            }
            write_shadow(pager, &format!("{table}_content"), &rows)?;
        }
        ContentMode::External(_) | ContentMode::Contentless => {}
    }
    if config.fts4 {
        let mut docsize = Vec::with_capacity(state.docs.len());
        for (&docid, doc) in &state.docs {
            docsize.push((
                docid,
                vec![Value::Null, Value::Blob(encode_size(&doc.size))],
            ));
        }
        write_shadow(pager, &format!("{table}_docsize"), &docsize)?;
        let stat_rows = if state.docs.is_empty() {
            Vec::new()
        } else {
            vec![(0, vec![Value::Null, Value::Blob(stat_blob(state, config))])]
        };
        write_shadow(pager, &format!("{table}_stat"), &stat_rows)?;
    }
    let slots = 1 + config.prefix.len();
    let language_ids: BTreeSet<i64> = state.docs.values().map(doc_langid).collect();
    let mut segdir_rows = Vec::new();
    let mut next_rowid = 1i64;
    for language_id in language_ids {
        for slot in 0..slots {
            let prefix_len = if slot == 0 {
                None
            } else {
                config.prefix.get(slot - 1).copied()
            };
            let mut terms: BTreeMap<String, BTreeMap<i64, Vec<(usize, usize)>>> = BTreeMap::new();
            for (term, docs) in &state.terms {
                let key = match prefix_len {
                    None => term.clone(),
                    Some(length) => {
                        if term.len() < length {
                            continue;
                        }
                        let mut end = length;
                        while end > 0 && !term.is_char_boundary(end) {
                            end -= 1;
                        }
                        if end == 0 {
                            continue;
                        }
                        term[..end].to_owned()
                    }
                };
                for (&docid, occurrences) in docs {
                    let Some(doc) = state.docs.get(&docid) else {
                        continue;
                    };
                    if doc_langid(doc) != language_id {
                        continue;
                    }
                    terms
                        .entry(key.clone())
                        .or_default()
                        .entry(docid)
                        .or_default()
                        .extend(occurrences.iter().copied());
                }
            }
            if terms.is_empty() {
                continue;
            }
            let leaf = encode_leaf(&terms);
            if leaf.is_empty() {
                continue;
            }
            let level = (language_id * slots as i64 + slot as i64) * 1024;
            segdir_rows.push((
                next_rowid,
                vec![
                    Value::Integer(level),
                    Value::Integer(0),
                    Value::Integer(0),
                    Value::Integer(0),
                    Value::Integer(0),
                    Value::Blob(leaf),
                ],
            ));
            next_rowid += 1;
        }
    }
    write_shadow(pager, &format!("{table}_segdir"), &segdir_rows)?;
    // Multi-block leaves are never written; keep any stale segments out of the
    // way of the fresh index.
    write_shadow(pager, &format!("{table}_segments"), &[])?;
    Ok(())
}

fn update_fts(
    pager: &mut Pager,
    table: &str,
    config: &FtsConfig,
    args: &[Value],
) -> Result<Option<i64>> {
    let ncols = config.visible_columns();
    let old = match args.first() {
        Some(Value::Integer(rowid)) => Some(*rowid),
        _ => None,
    };
    let new_rowid = match args.get(1) {
        Some(Value::Integer(rowid)) => Some(*rowid),
        _ => None,
    };
    let values = args.get(2..).unwrap_or(&[]);
    let table_value = values.get(ncols).cloned().unwrap_or(Value::Null);
    let docid_value = values.get(ncols + 1).cloned().unwrap_or(Value::Null);
    let langid_value = values.get(ncols + 2).cloned().unwrap_or(Value::Null);
    let mut state = load_state(pager, table, config)?;

    // `INSERT INTO t(t) VALUES('optimize')` and friends.
    if old.is_none()
        && let Value::Text(command) = &table_value
    {
        let command = command.trim();
        let lower = command.to_ascii_lowercase();
        if lower == "optimize" || lower.starts_with("merge") {
            persist_state(pager, table, config, &state)?;
            return Ok(None);
        }
        if lower == "integrity-check" {
            verify_state(&state, config)?;
            return Ok(None);
        }
        if lower == "rebuild" {
            state = rebuild_state(pager, table, config)?;
            persist_state(pager, table, config, &state)?;
            return Ok(None);
        }
        return Err(Error::Message(format!("unknown command: {command}")));
    }

    // Determine the document id: explicit rowid wins, then the hidden docid
    // column, then max+1.
    let docid_from_column = match &docid_value {
        Value::Integer(rowid) => Some(*rowid),
        _ => None,
    };
    match (old, new_rowid) {
        (None, _) => {
            let docid = new_rowid
                .or(docid_from_column)
                .unwrap_or_else(|| state.docs.keys().next_back().copied().unwrap_or(0) + 1);
            let values: Vec<Value> = (0..ncols)
                .map(|column| values.get(column).cloned().unwrap_or(Value::Null))
                .collect();
            let langid = if config.languageid.is_some() {
                coerce_languageid(&langid_value)
            } else {
                Value::Integer(0)
            };
            set_document(&mut state, docid, &values, langid, config);
            persist_state(pager, table, config, &state)?;
            Ok(Some(docid))
        }
        (Some(old), None) => {
            // DELETE
            remove_document(&mut state, old);
            persist_state(pager, table, config, &state)?;
            Ok(None)
        }
        (Some(old), Some(_new)) => {
            // UPDATE: the hidden docid column may carry a new rowid.
            let target = match &docid_value {
                Value::Integer(rowid) if *rowid != old => *rowid,
                _ => new_rowid.unwrap_or(old),
            };
            let values: Vec<Value> = (0..ncols)
                .map(|column| values.get(column).cloned().unwrap_or(Value::Null))
                .collect();
            let langid = if config.languageid.is_some() {
                coerce_languageid(&langid_value)
            } else {
                Value::Integer(0)
            };
            remove_document(&mut state, old);
            set_document(&mut state, target, &values, langid, config);
            persist_state(pager, table, config, &state)?;
            Ok(Some(target))
        }
    }
}

fn coerce_languageid(value: &Value) -> Value {
    match value {
        Value::Integer(value) => Value::Integer(*value),
        Value::Real(value) => Value::Integer(*value as i64),
        Value::Text(text) => Value::Integer(text.trim().parse::<i64>().unwrap_or(0)),
        Value::Null | Value::Blob(_) => Value::Integer(0),
    }
}

fn remove_document(state: &mut FtsState, docid: i64) {
    state.docs.remove(&docid);
    let mut empty_terms = Vec::new();
    for (term, docs) in &mut state.terms {
        docs.remove(&docid);
        if docs.is_empty() {
            empty_terms.push(term.clone());
        }
    }
    for term in empty_terms {
        state.terms.remove(&term);
    }
}

fn set_document(
    state: &mut FtsState,
    docid: i64,
    values: &[Value],
    langid: Value,
    config: &FtsConfig,
) {
    if state.docs.contains_key(&docid) || state.terms.values().any(|docs| docs.contains_key(&docid))
    {
        remove_document(state, docid);
    }
    if let Some(existing) = state.docs.get_mut(&docid) {
        // Keep existing content for external/contentless shadow rows when
        // values are not stored; contentful updates replace it.
        if config.content == ContentMode::Contentful {
            existing.values = values.to_vec();
        }
        if config.languageid.is_some() {
            existing.langid = langid;
        }
    } else {
        state.docs.insert(
            docid,
            DocRecord {
                values: if config.content == ContentMode::Contentful {
                    values.to_vec()
                } else {
                    vec![Value::Null; config.visible_columns()]
                },
                langid: if config.languageid.is_some() {
                    langid
                } else {
                    Value::Integer(0)
                },
                size: Vec::new(),
            },
        );
    }
    let doc = state
        .docs
        .get_mut(&docid)
        .expect("document was just inserted");
    doc.size = doc_sizes(config, values);
    let terms = tokenize_document(config, values);
    for (term, occurrences) in terms {
        state
            .terms
            .entry(term)
            .or_default()
            .insert(docid, occurrences);
    }
}

fn rebuild_state(pager: &mut Pager, table: &str, config: &FtsConfig) -> Result<FtsState> {
    let mut state = FtsState::default();
    match &config.content {
        ContentMode::Contentful => {
            state = load_state(pager, table, config)?;
            // Re-tokenize every document from its stored content.
            let docs = state.docs.clone();
            state = FtsState::default();
            for (docid, doc) in docs {
                set_document(&mut state, docid, &doc.values, doc.langid.clone(), config);
            }
        }
        ContentMode::External(content_table) => {
            let content = load_external_content(pager, content_table, config)?;
            for (docid, (values, langid)) in content {
                set_document(&mut state, docid, &values, langid, config);
            }
        }
        ContentMode::Contentless => {
            return Err(Error::Message(
                "cannot rebuild contentless table".to_owned(),
            ));
        }
    }
    Ok(state)
}

fn verify_state(state: &FtsState, config: &FtsConfig) -> Result<()> {
    // Recompute the expected per-document sizes and terms from the stored
    // content when it is available, and check the index contains every term.
    if config.content != ContentMode::Contentful {
        return Ok(());
    }
    for (&docid, doc) in &state.docs {
        let expected = doc_sizes(config, &doc.values);
        if doc.size != expected {
            return Err(Error::Message(
                "database disk image is malformed".to_owned(),
            ));
        }
        let terms = tokenize_document(config, &doc.values);
        for (term, occurrences) in terms {
            let stored = state
                .terms
                .get(&term)
                .and_then(|docs| docs.get(&docid))
                .cloned()
                .unwrap_or_default();
            let mut expected = occurrences;
            expected.sort_unstable();
            expected.dedup();
            let mut stored = stored;
            stored.sort_unstable();
            stored.dedup();
            if stored != expected {
                return Err(Error::Message(
                    "database disk image is malformed".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MATCH evaluation
// ---------------------------------------------------------------------------

/// One atom's matches in one document.
#[derive(Debug, Clone, Default)]
struct AtomMatches {
    per_col_hits: Vec<u32>,
    /// Occurrence groups: (column, token positions consumed by this match).
    occurrences: Vec<(usize, Vec<usize>)>,
}

/// Per-document evaluation results.
#[derive(Debug, Clone)]
struct DocEval {
    hit: bool,
    atom_hits: Vec<Vec<u32>>,
    /// (column, term index, token position) sorted by column/position.
    offsets: Vec<(usize, usize, usize)>,
}

/// Table-wide matchinfo totals.
#[derive(Debug, Clone, Default)]
struct MatchGlobals {
    n_docs: u32,
    avg_col_lengths: Vec<u32>,
    /// total hits and number of docs with a hit, per positive atom per column
    atom_totals: Vec<Vec<(u32, u32)>>,
}

struct MatchData {
    query: CompiledQuery,
    positive_atoms: Vec<usize>,
    evaluations: HashMap<i64, DocEval>,
    globals: MatchGlobals,
}

fn atom_positions_in_column(
    term: &TermSpec,
    terms: &BTreeMap<String, BTreeMap<i64, Vec<(usize, usize)>>>,
    docid: i64,
) -> Vec<(usize, usize)> {
    if term.prefix {
        let mut out = Vec::new();
        for (key, docs) in terms.range(term.text.clone()..) {
            if !key.starts_with(&term.text) {
                break;
            }
            if let Some(occurrences) = docs.get(&docid) {
                out.extend(occurrences.iter().copied());
            }
        }
        out
    } else {
        terms
            .get(&term.text)
            .and_then(|docs| docs.get(&docid))
            .cloned()
            .unwrap_or_default()
    }
}

fn evaluate_atom(
    atom: &Atom,
    terms: &BTreeMap<String, BTreeMap<i64, Vec<(usize, usize)>>>,
    docid: i64,
    ncols: usize,
    allowed_columns: Option<&[usize]>,
) -> AtomMatches {
    let allowed = |column: usize| allowed_columns.is_none_or(|cols| cols.contains(&column));
    let mut matches = AtomMatches {
        per_col_hits: vec![0; ncols],
        occurrences: Vec::new(),
    };
    if atom.terms.is_empty() {
        return matches;
    }
    if atom.terms.len() == 1 {
        let term = &atom.terms[0];
        for (column, position) in atom_positions_in_column(term, terms, docid) {
            if column >= ncols || !allowed(column) {
                continue;
            }
            matches.per_col_hits[column] += 1;
            matches.occurrences.push((column, vec![position]));
        }
        return matches;
    }
    // Phrase: find consecutive positions across the phrase's terms.
    let first = &atom.terms[0];
    let starts = atom_positions_in_column(first, terms, docid);
    let other_positions: Vec<Vec<(usize, usize)>> = atom.terms[1..]
        .iter()
        .map(|term| atom_positions_in_column(term, terms, docid))
        .collect();
    for (column, start) in starts {
        if column >= ncols || !allowed(column) {
            continue;
        }
        let mut ok = true;
        for (offset, positions) in other_positions.iter().enumerate() {
            let wanted = start + offset + 1;
            if !positions.iter().any(|&(c, p)| c == column && p == wanted) {
                ok = false;
                break;
            }
        }
        if ok {
            matches.per_col_hits[column] += 1;
            let positions = (0..atom.terms.len()).map(|offset| start + offset).collect();
            matches.occurrences.push((column, positions));
        }
    }
    matches
}

fn node_occurrences(node: &Node, matches: &[AtomMatches], out: &mut Vec<(usize, usize)>) {
    match node {
        Node::Atom(index) => {
            for (column, positions) in &matches[*index].occurrences {
                for &position in positions {
                    out.push((*column, position));
                }
            }
        }
        Node::Near { left, right, .. } => {
            node_occurrences(left, matches, out);
            node_occurrences(right, matches, out);
        }
        Node::And(items) | Node::Or(items) => {
            for item in items {
                node_occurrences(item, matches, out);
            }
        }
        Node::Not(_) => {}
    }
}

fn eval_node(node: &Node, matches: &[AtomMatches]) -> bool {
    match node {
        Node::Atom(index) => matches
            .get(*index)
            .is_some_and(|atom| atom.per_col_hits.iter().any(|&hits| hits > 0)),
        Node::Near {
            left,
            right,
            distance,
        } => {
            if !eval_node(left, matches) || !eval_node(right, matches) {
                return false;
            }
            let mut left_positions = Vec::new();
            let mut right_positions = Vec::new();
            node_occurrences(left, matches, &mut left_positions);
            node_occurrences(right, matches, &mut right_positions);
            let max_gap = *distance as i64 + 1;
            left_positions.iter().any(|&(lc, lp)| {
                right_positions
                    .iter()
                    .any(|&(rc, rp)| lc == rc && (lp as i64 - rp as i64).abs() <= max_gap)
            })
        }
        Node::And(items) => !items.is_empty() && items.iter().all(|item| eval_node(item, matches)),
        Node::Or(items) => items.iter().any(|item| eval_node(item, matches)),
        Node::Not(inner) => !eval_node(inner, matches),
    }
}

fn positive_atom_indices(root: &Node) -> Vec<usize> {
    fn walk(node: &Node, negated: bool, out: &mut Vec<usize>) {
        match node {
            Node::Atom(index) => {
                if !negated {
                    out.push(*index);
                }
            }
            Node::Near { left, right, .. } => {
                walk(left, negated, out);
                walk(right, negated, out);
            }
            Node::And(items) | Node::Or(items) => {
                for item in items {
                    walk(item, negated, out);
                }
            }
            Node::Not(inner) => walk(inner, true, out),
        }
    }
    let mut out = Vec::new();
    walk(root, false, &mut out);
    out
}

fn collect_atoms_under(node: &Node, out: &mut Vec<usize>) {
    match node {
        Node::Atom(index) => out.push(*index),
        Node::Near { left, right, .. } => {
            collect_atoms_under(left, out);
            collect_atoms_under(right, out);
        }
        Node::And(items) | Node::Or(items) => {
            for item in items {
                collect_atoms_under(item, out);
            }
        }
        Node::Not(_) => {}
    }
}

fn collect_node_tokens(node: &Node, raw: &[AtomMatches], out: &mut Vec<(usize, usize, usize)>) {
    match node {
        Node::Atom(index) => {
            if let Some(matches) = raw.get(*index) {
                for (column, positions) in &matches.occurrences {
                    for &position in positions {
                        out.push((*index, *column, position));
                    }
                }
            }
        }
        Node::Near { left, right, .. } => {
            collect_node_tokens(left, raw, out);
            collect_node_tokens(right, raw, out);
        }
        Node::And(items) | Node::Or(items) => {
            for item in items {
                collect_node_tokens(item, raw, out);
            }
        }
        Node::Not(_) => {}
    }
}

fn collect_near_pairs(
    node: &Node,
    raw: &[AtomMatches],
    near_atoms: &mut HashSet<usize>,
    paired: &mut HashSet<(usize, usize, usize)>,
) {
    match node {
        Node::Atom(_) | Node::Not(_) => {}
        Node::And(items) | Node::Or(items) => {
            for item in items {
                collect_near_pairs(item, raw, near_atoms, paired);
            }
        }
        Node::Near {
            left,
            right,
            distance,
        } => {
            let mut left_atoms = Vec::new();
            let mut right_atoms = Vec::new();
            collect_atoms_under(left, &mut left_atoms);
            collect_atoms_under(right, &mut right_atoms);
            near_atoms.extend(left_atoms);
            near_atoms.extend(right_atoms);
            if eval_node(node, raw) {
                let mut left_tokens = Vec::new();
                let mut right_tokens = Vec::new();
                collect_node_tokens(left, raw, &mut left_tokens);
                collect_node_tokens(right, raw, &mut right_tokens);
                let max_gap = *distance as i64 + 1;
                for &(la, lc, lp) in &left_tokens {
                    for &(ra, rc, rp) in &right_tokens {
                        if lc == rc && (lp as i64 - rp as i64).abs() <= max_gap {
                            paired.insert((la, lc, lp));
                            paired.insert((ra, rc, rp));
                        }
                    }
                }
            }
            collect_near_pairs(left, raw, near_atoms, paired);
            collect_near_pairs(right, raw, near_atoms, paired);
        }
    }
}

fn restrict_atom_matches(
    matches: &AtomMatches,
    atom_index: usize,
    paired: &HashSet<(usize, usize, usize)>,
) -> AtomMatches {
    let mut restricted = AtomMatches {
        per_col_hits: vec![0; matches.per_col_hits.len()],
        occurrences: Vec::new(),
    };
    for (column, positions) in &matches.occurrences {
        let included = positions
            .iter()
            .any(|&position| paired.contains(&(atom_index, *column, position)));
        if included {
            if *column < restricted.per_col_hits.len() {
                restricted.per_col_hits[*column] += 1;
            }
            restricted.occurrences.push((*column, positions.clone()));
        }
    }
    restricted
}

fn evaluate_match(
    state: &FtsState,
    config: &FtsConfig,
    mut query: CompiledQuery,
    match_column: Option<usize>,
) -> MatchData {
    let ncols = config.visible_columns();
    if let Some(column) = match_column
        && column < ncols
    {
        for atom in &mut query.atoms {
            atom.columns = Some(match atom.columns.take() {
                Some(existing) => existing
                    .into_iter()
                    .filter(|&index| index == column)
                    .collect(),
                None => vec![column],
            });
        }
    }
    let positive_atoms = positive_atom_indices(&query.root);
    let mut evaluations = HashMap::new();
    for &docid in state.docs.keys() {
        let atom_matches: Vec<AtomMatches> = query
            .atoms
            .iter()
            .map(|atom| evaluate_atom(atom, &state.terms, docid, ncols, atom.columns.as_deref()))
            .collect();
        let hit = eval_node(&query.root, &atom_matches);
        let mut near_atoms = HashSet::new();
        let mut paired = HashSet::new();
        collect_near_pairs(&query.root, &atom_matches, &mut near_atoms, &mut paired);
        let effective: Vec<AtomMatches> = atom_matches
            .iter()
            .enumerate()
            .map(|(index, matches)| {
                if near_atoms.contains(&index) {
                    restrict_atom_matches(matches, index, &paired)
                } else {
                    matches.clone()
                }
            })
            .collect();
        let atom_hits: Vec<Vec<u32>> = effective
            .iter()
            .map(|matches| matches.per_col_hits.clone())
            .collect();
        let mut offsets = Vec::new();
        for &atom_index in &positive_atoms {
            let atom = &query.atoms[atom_index];
            for (column, positions) in &effective[atom_index].occurrences {
                for (offset, &position) in positions.iter().enumerate() {
                    let term_index = atom.term_indices.get(offset).copied().unwrap_or(0);
                    offsets.push((*column, term_index, position));
                }
            }
        }
        offsets.sort_by_key(|&(column, term_index, position)| (column, position, term_index));
        offsets.dedup();
        evaluations.insert(
            docid,
            DocEval {
                hit,
                atom_hits,
                offsets,
            },
        );
    }
    let n_docs = state.docs.len() as u32;
    let p = positive_atoms.len();
    let mut atom_totals: Vec<Vec<(u32, u32)>> = Vec::with_capacity(p);
    for &atom_index in &positive_atoms {
        let mut per_col = vec![(0u32, 0u32); ncols];
        for evaluation in evaluations.values() {
            if let Some(hits) = evaluation.atom_hits.get(atom_index) {
                for (column, &count) in hits.iter().enumerate().take(ncols) {
                    if count > 0 {
                        per_col[column].0 += count;
                        per_col[column].1 += 1;
                    }
                }
            }
        }
        atom_totals.push(per_col);
    }
    let mut avg_col_lengths = vec![0u32; ncols];
    if n_docs > 0 {
        let mut totals = vec![0u64; ncols];
        for doc in state.docs.values() {
            for (column, &count) in doc.size.iter().enumerate().take(ncols) {
                totals[column] += u64::from(count);
            }
        }
        for (column, total) in totals.into_iter().enumerate() {
            avg_col_lengths[column] = ((total + u64::from(n_docs) / 2) / u64::from(n_docs)) as u32;
        }
    }
    MatchData {
        query,
        positive_atoms,
        evaluations,
        globals: MatchGlobals {
            n_docs,
            avg_col_lengths,
            atom_totals,
        },
    }
}

// ---------------------------------------------------------------------------
// Cursor and auxiliary functions
// ---------------------------------------------------------------------------

/// One row returned by an FTS scan.
#[derive(Debug, Clone)]
struct FtsRow {
    docid: i64,
    values: Vec<Value>,
    langid: Value,
}

/// The cursor over an FTS table.
pub struct FtsCursor {
    name: String,
    config: FtsConfig,
    rows: Vec<FtsRow>,
    position: usize,
    aux: Option<Rc<FtsAux>>,
}

struct FtsAux {
    config: FtsConfig,
    match_data: Option<MatchData>,
    sizes: HashMap<i64, Vec<u32>>,
}

impl Cursor for FtsCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, _args: &[Value]) -> Result<()> {
        self.rows.clear();
        self.position = 0;
        self.aux = None;
        Ok(())
    }

    fn filter_with_pager(
        &mut self,
        pager: &mut Pager,
        idx_num: i64,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        let ncols = self.config.visible_columns();
        let has_match = idx_str.is_some_and(|plan| plan.starts_with("match"));
        let query_text = if has_match {
            args.first().and_then(|value| match value {
                Value::Text(text) => Some(text.clone()),
                Value::Null => None,
                other => Some(other.to_cli_string()),
            })
        } else {
            None
        };
        let requested_langid = if idx_str == Some("match-langid") {
            match args.get(1) {
                Some(Value::Integer(value)) => *value,
                Some(Value::Real(value)) => *value as i64,
                Some(Value::Text(text)) => text.trim().parse::<i64>().unwrap_or(0),
                _ => 0,
            }
        } else {
            0
        };
        let mut state = load_state(pager, &self.name, &self.config)?;
        let external = match &self.config.content {
            ContentMode::External(content_table) => {
                let content = load_external_content(pager, content_table, &self.config)?;
                if self.config.languageid.is_some() {
                    for (&docid, (_, langid)) in &content {
                        if let Some(doc) = state.docs.get_mut(&docid) {
                            doc.langid = langid.clone();
                        }
                    }
                }
                Some(content)
            }
            _ => None,
        };
        let sizes: HashMap<i64, Vec<u32>> = state
            .docs
            .iter()
            .map(|(&docid, doc)| (docid, doc.size.clone()))
            .collect();
        let requires_match = query_text.is_some();
        let match_data = if let Some(query_text) = &query_text {
            let compiled = query::compile(query_text, &self.config.columns, &self.config.tokenizer)
                .map_err(Error::Message)?;
            let match_column = if idx_num >= 0 && (idx_num as usize) < ncols {
                Some(idx_num as usize)
            } else {
                None
            };
            Some(evaluate_match(&state, &self.config, compiled, match_column))
        } else {
            None
        };

        let mut rows = Vec::new();
        match &self.config.content {
            ContentMode::Contentful => {
                for (&docid, doc) in &state.docs {
                    if let Some(data) = &match_data
                        && (!data.evaluations.get(&docid).is_some_and(|eval| eval.hit)
                            || (self.config.languageid.is_some()
                                && doc_langid(doc) != requested_langid))
                    {
                        continue;
                    }
                    rows.push(FtsRow {
                        docid,
                        values: doc.values.clone(),
                        langid: doc.langid.clone(),
                    });
                }
            }
            ContentMode::External(_) => {
                let content = external.as_ref().expect("external content was loaded");
                if let Some(data) = &match_data {
                    for (&docid, doc) in &state.docs {
                        if !data.evaluations.get(&docid).is_some_and(|eval| eval.hit) {
                            continue;
                        }
                        if self.config.languageid.is_some() && doc_langid(doc) != requested_langid {
                            continue;
                        }
                        let (values, langid) = content
                            .get(&docid)
                            .cloned()
                            .unwrap_or_else(|| (vec![Value::Null; ncols], Value::Integer(0)));
                        rows.push(FtsRow {
                            docid,
                            values,
                            langid,
                        });
                    }
                } else {
                    for (&docid, (values, langid)) in content {
                        rows.push(FtsRow {
                            docid,
                            values: values.clone(),
                            langid: langid.clone(),
                        });
                    }
                }
            }
            ContentMode::Contentless => {
                if requires_match {
                    if let Some(data) = &match_data {
                        for (&docid, doc) in &state.docs {
                            if data.evaluations.get(&docid).is_some_and(|eval| eval.hit)
                                && (self.config.languageid.is_none()
                                    || doc_langid(doc) == requested_langid)
                            {
                                rows.push(FtsRow {
                                    docid,
                                    values: vec![Value::Null; ncols],
                                    langid: Value::Integer(0),
                                });
                            }
                        }
                    }
                } else {
                    for &docid in state.docs.keys() {
                        rows.push(FtsRow {
                            docid,
                            values: vec![Value::Null; ncols],
                            langid: Value::Integer(0),
                        });
                    }
                }
            }
        }
        self.rows = rows;
        self.position = 0;
        self.aux = Some(Rc::new(FtsAux {
            config: self.config.clone(),
            match_data,
            sizes,
        }));
        Ok(())
    }

    fn auxiliary(&self) -> Option<Rc<dyn Auxiliary>> {
        self.aux
            .as_ref()
            .map(|aux| Rc::clone(aux) as Rc<dyn Auxiliary>)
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
        let ncols = self.config.visible_columns();
        Ok(if column < ncols {
            row.values.get(column).cloned().unwrap_or(Value::Null)
        } else if column == ncols {
            Value::Text(self.name.clone())
        } else if column == ncols + 1 {
            Value::Integer(row.docid)
        } else if column == ncols + 2 {
            if row.langid.is_null() {
                Value::Integer(0)
            } else {
                row.langid.clone()
            }
        } else {
            Value::Null
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.rows.get(self.position).map_or(0, |row| row.docid))
    }
}

impl Auxiliary for FtsAux {
    fn call(&self, name: &str, rowid: i64, values: &[Value], args: &[Value]) -> Result<Value> {
        match name.to_ascii_lowercase().as_str() {
            "matchinfo" => self.matchinfo(rowid, args),
            "offsets" => Ok(self.offsets(rowid, values)),
            "snippet" => Ok(self.snippet(rowid, values, args)),
            _ => Err(Error::Function(name.to_owned())),
        }
    }

    fn matches(
        &self,
        rowid: i64,
        _values: &[Value],
        _column: Option<usize>,
        _query: &str,
    ) -> Result<bool> {
        let Some(data) = &self.match_data else {
            return Ok(true);
        };
        Ok(data
            .evaluations
            .get(&rowid)
            .is_some_and(|evaluation| evaluation.hit))
    }
}

impl FtsAux {
    fn ncols(&self) -> usize {
        self.config.visible_columns()
    }

    fn matchinfo(&self, rowid: i64, args: &[Value]) -> Result<Value> {
        let Some(data) = &self.match_data else {
            return Ok(Value::Blob(Vec::new()));
        };
        let Some(evaluation) = data.evaluations.get(&rowid) else {
            return Ok(Value::Blob(Vec::new()));
        };
        let format = match args.first() {
            Some(Value::Text(text)) => text.clone(),
            Some(Value::Null) | None => "pcx".to_owned(),
            Some(other) => other.to_cli_string(),
        };
        let ncols = self.ncols();
        let p = data.positive_atoms.len();
        let mut out = Vec::new();
        for ch in format.chars() {
            match ch {
                'p' => push_u32(&mut out, p as u32),
                'c' => push_u32(&mut out, ncols as u32),
                'n' => push_u32(&mut out, data.globals.n_docs),
                'a' => {
                    for &value in &data.globals.avg_col_lengths {
                        push_u32(&mut out, value);
                    }
                }
                'l' => {
                    let sizes = self
                        .sizes
                        .get(&rowid)
                        .cloned()
                        .unwrap_or_else(|| vec![0; ncols]);
                    for column in 0..ncols {
                        push_u32(&mut out, sizes.get(column).copied().unwrap_or(0));
                    }
                }
                'x' => {
                    for (position, &atom_index) in data.positive_atoms.iter().enumerate() {
                        for column in 0..ncols {
                            let current = evaluation
                                .atom_hits
                                .get(atom_index)
                                .and_then(|hits| hits.get(column))
                                .copied()
                                .unwrap_or(0);
                            let (total_hits, total_docs) = data
                                .globals
                                .atom_totals
                                .get(position)
                                .and_then(|cols| cols.get(column))
                                .copied()
                                .unwrap_or((0, 0));
                            push_u32(&mut out, current);
                            push_u32(&mut out, total_hits);
                            push_u32(&mut out, total_docs);
                        }
                    }
                }
                other => {
                    return Err(Error::Message(format!(
                        "unrecognized matchinfo request: {other}"
                    )));
                }
            }
        }
        Ok(Value::Blob(out))
    }

    fn offsets(&self, rowid: i64, values: &[Value]) -> Value {
        let Some(data) = &self.match_data else {
            return Value::Text(String::new());
        };
        let Some(evaluation) = data.evaluations.get(&rowid) else {
            return Value::Text(String::new());
        };
        let ncols = self.ncols();
        let tokens: Vec<Vec<Token>> = (0..ncols)
            .map(|column| {
                let value = values.get(column).unwrap_or(&Value::Null);
                self.config.tokenizer.tokenize(&value_text(value))
            })
            .collect();
        let mut out = String::new();
        let mut first = true;
        for &(column, term_index, position) in &evaluation.offsets {
            if column >= ncols {
                continue;
            }
            let Some(token) = tokens[column].get(position) else {
                continue;
            };
            if !first {
                out.push(' ');
            }
            first = false;
            let _ = write!(
                out,
                "{column} {term_index} {} {}",
                token.start,
                token.end - token.start
            );
        }
        Value::Text(out)
    }

    fn snippet(&self, rowid: i64, values: &[Value], args: &[Value]) -> Value {
        let Some(data) = &self.match_data else {
            return Value::Text(String::new());
        };
        let Some(evaluation) = data.evaluations.get(&rowid) else {
            return Value::Text(String::new());
        };
        let start_marker = args.first().map_or_else(|| "<b>".to_owned(), value_text);
        let end_marker = args.get(1).map_or_else(|| "</b>".to_owned(), value_text);
        let ellipsis = match args.get(2) {
            Some(value) => value_text(value),
            None => "<b>...</b>".to_owned(),
        };
        let ncols = self.ncols();
        let column_arg = match args.get(3) {
            Some(Value::Integer(value)) => Some(*value),
            _ => None,
        };
        let max_tokens = match args.get(4) {
            Some(Value::Integer(value)) => *value,
            _ => 15,
        };
        if max_tokens <= 0 {
            return Value::Text(String::new());
        }
        if evaluation.offsets.is_empty() {
            return Value::Text(String::new());
        }
        let explicit_column = matches!(column_arg, Some(column) if column >= 0);
        let chosen_columns: Vec<usize> = if let Some(column) = column_arg.filter(|c| *c >= 0) {
            vec![column as usize]
        } else {
            // Greedily cover each positive atom, preferring a column already
            // chosen for an earlier atom.
            let mut chosen: Vec<usize> = Vec::new();
            for &atom_index in &data.positive_atoms {
                let Some(atom) = data.query.atoms.get(atom_index) else {
                    continue;
                };
                let mut counts = vec![0usize; ncols];
                for &(column, term_index, _) in &evaluation.offsets {
                    if column < ncols && atom.term_indices.contains(&term_index) {
                        counts[column] += 1;
                    }
                }
                if chosen.iter().any(|&column| counts[column] > 0) {
                    continue;
                }
                let mut best = 0usize;
                for column in 1..ncols {
                    if counts[column] > counts[best] {
                        best = column;
                    }
                }
                if counts.get(best).copied().unwrap_or(0) > 0 && !chosen.contains(&best) {
                    chosen.push(best);
                }
            }
            if chosen.is_empty() {
                chosen.push(0);
            }
            chosen
        };
        if chosen_columns.iter().any(|&column| column >= ncols) {
            return Value::Text(String::new());
        }
        let max_tokens = usize::try_from(max_tokens).unwrap_or(usize::MAX);
        let budget = max_tokens.div_ceil(chosen_columns.len()).max(1);
        let mut ordered_columns = chosen_columns;
        ordered_columns.sort_by_key(|&column| {
            let hits = evaluation
                .offsets
                .iter()
                .filter(|(c, _, _)| *c == column)
                .count();
            (std::cmp::Reverse(hits), column)
        });
        let mut fragments: Vec<(bool, String, bool)> = Vec::new();
        for chosen_column in ordered_columns {
            let text = value_text(values.get(chosen_column).unwrap_or(&Value::Null));
            let tokens = self.config.tokenizer.tokenize(&text);
            if tokens.is_empty() {
                continue;
            }
            let highlights: HashSet<usize> = evaluation
                .offsets
                .iter()
                .filter(|(column, _, _)| *column == chosen_column)
                .map(|&(_, _, position)| position)
                .collect();
            if highlights.is_empty() && !explicit_column {
                continue;
            }
            let total = tokens.len();
            let (window_start, window_end) = if total <= budget {
                (0, total)
            } else {
                let first_hit = *highlights.iter().min().unwrap_or(&0);
                let centered = first_hit.saturating_sub(budget / 2).min(total - budget);
                let mut best_start = centered;
                let mut best_score = 0usize;
                let mut best_distance = usize::MAX;
                for start in 0..=(total - budget) {
                    let end = start + budget;
                    let score = (start..end)
                        .filter(|position| highlights.contains(position))
                        .count();
                    let distance = start.abs_diff(centered);
                    if score > best_score || (score == best_score && distance < best_distance) {
                        best_score = score;
                        best_distance = distance;
                        best_start = start;
                    }
                }
                (best_start, best_start + budget)
            };
            let mut body = String::new();
            if window_start == 0 {
                body.push_str(&text[..tokens[0].start]);
            }
            for token_index in window_start..window_end {
                if token_index > window_start {
                    body.push_str(&text[tokens[token_index - 1].end..tokens[token_index].start]);
                }
                let token_text = &text[tokens[token_index].start..tokens[token_index].end];
                if highlights.contains(&token_index) {
                    body.push_str(&start_marker);
                    body.push_str(token_text);
                    body.push_str(&end_marker);
                } else {
                    body.push_str(token_text);
                }
            }
            if window_end == total
                && let Some(last) = tokens.last()
            {
                body.push_str(&text[last.end..]);
            }
            fragments.push((window_start > 0, body, window_end < total));
        }
        if fragments.is_empty() {
            return Value::Text(String::new());
        }
        let mut out = String::new();
        for (index, (prefix, body, suffix)) in fragments.iter().enumerate() {
            if index == 0 {
                if *prefix {
                    out.push_str(&ellipsis);
                }
            } else {
                out.push_str(&ellipsis);
            }
            out.push_str(body);
            if index + 1 == fragments.len() && *suffix {
                out.push_str(&ellipsis);
            }
        }
        Value::Text(out)
    }
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_ne_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_configuration_options() {
        let args = vec![
            Value::Text("a".to_owned()),
            Value::Text("b".to_owned()),
            Value::Text("tokenize=porter".to_owned()),
            Value::Text("content='ext'".to_owned()),
            Value::Text("languageid='lid'".to_owned()),
            Value::Text("prefix='2,3'".to_owned()),
        ];
        let config = parse_config(true, &args).unwrap();
        assert_eq!(config.columns, vec!["a", "b"]);
        assert_eq!(config.tokenizer, Tokenizer::Porter);
        assert_eq!(config.content, ContentMode::External("ext".to_owned()));
        assert_eq!(config.languageid.as_deref(), Some("lid"));
        assert_eq!(config.prefix, vec![2, 3]);
    }
}
