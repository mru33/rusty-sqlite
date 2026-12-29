//! The FTS5 full-text search module.
//!
//! The index lives in the module's shadow tables: `_data` stores the term
//! list of each document, `_docsize` the per-column token counts, `_content`
//! the documents of a normal table and `_config` the format version. External
//! content and contentless tables omit `_content`.

mod query;
mod tokenizer;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    rc::Rc,
};

use crate::{
    error::{Error, Result},
    exec::{
        eval::{self, RowContext, SubqueryHooks},
        executor,
    },
    ext::{
        Column, Constraint, ConstraintOp, Cursor, IndexInfo, Module, OrderBy, ShadowTable, Table,
        TableSchema,
    },
    sql::ast::Expr,
    storage::{pager::Pager, record::Value, varint},
};

use self::{
    query::{Instance, Query},
    tokenizer::{Token, Tokenizer},
};

/// The `fts5` module.
pub struct Fts5;

/// What backs the text of an FTS5 table.
#[derive(Debug, Clone)]
enum Content {
    /// Text stored in the module's own `_content` shadow table.
    Internal,
    /// Text read from another table.
    External { table: String, rowid: String },
    /// No text stored at all.
    Contentless,
}

/// Parsed `CREATE VIRTUAL TABLE ... USING fts5(...)` arguments.
#[derive(Debug, Clone)]
struct Config {
    columns: Vec<String>,
    tokenizer: Tokenizer,
    content: Content,
    prefix: Vec<usize>,
    _columnsize: bool,
    contentless_delete: bool,
    _detail: String,
}

impl Config {
    #[allow(clippy::too_many_lines)]
    fn parse(args: &[Value]) -> Result<Self> {
        let mut columns = Vec::new();
        let mut tokenizer = Tokenizer::default();
        let mut tokenize_seen = false;
        let mut content: Option<String> = None;
        let mut content_rowid: Option<String> = None;
        let mut prefix = Vec::new();
        let mut columnsize = true;
        let mut contentless_delete = false;
        let mut detail = "full".to_owned();

        for arg in args {
            let Some(text) = text_of(arg) else {
                continue;
            };
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            let Some((key, value)) = text.split_once('=') else {
                let column = if text.starts_with(['"', '\'', '`', '[']) {
                    dequote(text)
                } else {
                    text.split_whitespace().next().unwrap_or(text).to_owned()
                };
                columns.push(column);
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = dequote(value.trim());
            match key.as_str() {
                "tokenize" => {
                    if tokenize_seen {
                        return Err(Error::Message(
                            "multiple tokenize=... directives".to_owned(),
                        ));
                    }
                    tokenize_seen = true;
                    tokenizer = Tokenizer::parse(&value).map_err(Error::Message)?;
                }
                "content" => {
                    if content.is_some() {
                        return Err(Error::Message("multiple content=... directives".to_owned()));
                    }
                    content = Some(value);
                }
                "content_rowid" => {
                    if content_rowid.is_some() {
                        return Err(Error::Message(
                            "multiple content_rowid=... directives".to_owned(),
                        ));
                    }
                    content_rowid = Some(value);
                }
                "prefix" => {
                    prefix = parse_prefix(&value)?;
                }
                "columnsize" => {
                    if value != "0" && value != "1" {
                        return Err(Error::Message(
                            "malformed columnsize=... directive".to_owned(),
                        ));
                    }
                    columnsize = value == "1";
                }
                "contentless_delete" => {
                    if value != "0" && value != "1" {
                        return Err(Error::Message(
                            "malformed contentless_delete=... directive".to_owned(),
                        ));
                    }
                    contentless_delete = value == "1";
                }
                "detail" => {
                    if !matches!(value.as_str(), "none" | "full" | "columns") {
                        return Err(Error::Message("malformed detail=... directive".to_owned()));
                    }
                    detail = value;
                }
                "contentless_unindexed" | "locale" | "tokendata" => {}
                _ => {
                    return Err(Error::Message(format!("unrecognized option: \"{key}\"")));
                }
            }
        }
        if columns.is_empty() {
            return Err(Error::Message(
                "vtable constructor failed: fts5 requires at least one column".to_owned(),
            ));
        }
        let content = match content.as_deref() {
            None => Content::Internal,
            Some("") => Content::Contentless,
            Some(external) => Content::External {
                table: external.to_owned(),
                rowid: content_rowid.unwrap_or_else(|| "rowid".to_owned()),
            },
        };
        Ok(Self {
            columns,
            tokenizer,
            content,
            prefix,
            _columnsize: columnsize,
            contentless_delete,
            _detail: detail,
        })
    }

    fn schema(&self, table: &str) -> TableSchema {
        let mut columns: Vec<Column> = self
            .columns
            .iter()
            .map(|name| Column::new(name.clone(), ""))
            .collect();
        columns.push(Column::hidden(table.to_owned(), "BLOB"));
        columns.push(Column::hidden("rank", ""));
        TableSchema::new(columns)
    }
}

fn parse_prefix(value: &str) -> Result<Vec<usize>> {
    let mut prefix = Vec::new();
    for part in value
        .split([' ', ',', '\t'])
        .filter(|part| !part.is_empty())
    {
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Message("malformed prefix=... directive".to_owned()));
        }
        let length = part
            .parse::<usize>()
            .map_err(|_| Error::Message("prefix length out of range (max 999)".to_owned()))?;
        if length == 0 || length >= 1000 {
            return Err(Error::Message(
                "prefix length out of range (max 999)".to_owned(),
            ));
        }
        prefix.push(length);
    }
    if prefix.len() > 31 {
        return Err(Error::Message(
            "too many prefix indexes (max 31)".to_owned(),
        ));
    }
    Ok(prefix)
}

fn dequote(text: &str) -> String {
    let text = text.trim();
    let bytes = text.as_bytes();
    if bytes.len() >= 2 {
        let close = match bytes[0] {
            b'[' => b']',
            b'\'' | b'"' | b'`' => bytes[0],
            _ => 0,
        };
        if close != 0 && bytes[bytes.len() - 1] == close {
            let inner = &text[1..text.len() - 1];
            let quote = if close == b']' { ']' } else { close as char };
            return inner.replace(&format!("{quote}{quote}"), &quote.to_string());
        }
    }
    text.to_owned()
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_table(name: &str) -> String {
    if let Some((schema, table)) = name.split_once('.') {
        format!("{}.{}", quote(schema), quote(table))
    } else {
        quote(name)
    }
}

fn quote_rowid(column: &str) -> String {
    if ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|name| column.eq_ignore_ascii_case(name))
    {
        column.to_owned()
    } else {
        quote(column)
    }
}

/// Term -> sorted documents -> sorted columns -> sorted positions.
type TermPostings = Vec<(i64, Vec<(usize, Vec<usize>)>)>;

/// One document in the index.
#[derive(Debug, Clone, Default)]
struct Document {
    /// Values of the user columns, when they are stored or read.
    values: Vec<Value>,
    /// Tokens per column.
    tokens: Vec<Vec<String>>,
}

impl Document {
    fn length(&self) -> usize {
        self.tokens.iter().map(Vec::len).sum()
    }
}

/// The in-memory mirror of an FTS5 index.
#[derive(Debug, Clone, Default)]
struct Index {
    documents: BTreeMap<i64, Document>,
    indexed: BTreeSet<i64>,
    visible: Vec<i64>,
}

/// One `fts5` table connection.
pub struct Fts5Table {
    table: String,
    alias: String,
    config: Config,
    schema: TableSchema,
    index: Rc<Index>,
}

/// A cursor over the rows selected by a MATCH query.
pub struct Fts5Cursor {
    table: String,
    alias: String,
    config: Config,
    index: Rc<Index>,
    rows: Vec<CursorRow>,
    position: usize,
    plan_value: i64,
}

struct CursorRow {
    rowid: i64,
    values: Vec<Value>,
    rank: Option<f64>,
}

/// Text stats shared with the auxiliary functions while a query runs.
struct MatchContext {
    table: String,
    alias: String,
    columns: Vec<String>,
    tokenizer: Tokenizer,
    query: Query,
    index: Rc<Index>,
    stats: Vec<LeafStats>,
    average: f64,
    total: usize,
    matched: BTreeSet<i64>,
}

/// One query leaf's document frequency.
#[derive(Clone, Copy, Default)]
struct LeafStats {
    document_frequency: usize,
}

/// Registered FTS5 table state, used to evaluate MATCH expressions that the
/// planner could not turn into an xBestIndex constraint (for example inside
/// an SQL `OR`).
struct TableInfo {
    table: String,
    alias: String,
    columns: Vec<String>,
    tokenizer: Tokenizer,
    index: Rc<Index>,
}

thread_local! {
    static CONTEXTS: RefCell<HashMap<String, Rc<MatchContext>>> =
        RefCell::new(HashMap::new());
    static TABLE_INFOS: RefCell<HashMap<String, Rc<TableInfo>>> =
        RefCell::new(HashMap::new());
}

fn context_for(name: &str) -> Option<Rc<MatchContext>> {
    CONTEXTS.with(|contexts| {
        let contexts = contexts.borrow();
        if let Some(context) = contexts.get(&name.to_ascii_lowercase()) {
            return Some(Rc::clone(context));
        }
        let mut matched = None;
        for context in contexts.values() {
            if context.alias.eq_ignore_ascii_case(name)
                || context.table.eq_ignore_ascii_case(name)
                || context
                    .columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
            {
                if matched.is_some() {
                    return None;
                }
                matched = Some(Rc::clone(context));
            }
        }
        matched
    })
}

fn set_context(context: MatchContext) {
    CONTEXTS.with(|contexts| {
        contexts
            .borrow_mut()
            .insert(context.table.to_ascii_lowercase(), Rc::new(context));
    });
}

fn clear_context(table: &str) {
    CONTEXTS.with(|contexts| {
        contexts.borrow_mut().remove(&table.to_ascii_lowercase());
    });
}

/// Clears per-statement FTS5 state at the start of a statement.
pub(in crate::exec) fn clear_state() {
    CONTEXTS.with(|contexts| contexts.borrow_mut().clear());
    TABLE_INFOS.with(|infos| infos.borrow_mut().clear());
}

fn table_info_for(name: &str) -> Option<Rc<TableInfo>> {
    TABLE_INFOS.with(|infos| {
        let infos = infos.borrow();
        if let Some(info) = infos.get(&name.to_ascii_lowercase()) {
            return Some(Rc::clone(info));
        }
        let mut matched = None;
        for info in infos.values() {
            if info.alias.eq_ignore_ascii_case(name)
                || info.table.eq_ignore_ascii_case(name)
                || info
                    .columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
            {
                if matched.is_some() {
                    return None;
                }
                matched = Some(Rc::clone(info));
            }
        }
        matched
    })
}

/// Evaluates a MATCH against the rows already produced by an FTS5 cursor.
pub(in crate::exec) fn match_active_row(
    reference: &str,
    column: &str,
    row_context: &RowContext<'_>,
) -> Option<bool> {
    let context = context_for(reference).or_else(|| context_for(column))?;
    let row = find_row(Some(&context), reference, row_context)?;
    let rowid = row.rowid?;
    Some(context.matched.contains(&rowid))
}

/// Evaluates a MATCH expression directly against a registered FTS5 table.
pub(in crate::exec) fn match_value(
    reference: &str,
    column: &str,
    pattern: &Value,
    row_context: &RowContext<'_>,
) -> Option<Result<bool>> {
    let info = table_info_for(reference).or_else(|| table_info_for(column))?;
    let text = match pattern {
        Value::Null => String::new(),
        Value::Text(text) => text.clone(),
        other => other.to_cli_string(),
    };
    let mut query = match query::parse(&text, &info.tokenizer) {
        Ok(query) => query,
        Err(error) => return Some(Err(Error::Message(error))),
    };
    if let Err(error) = validate_columns(&query, &info.columns) {
        return Some(Err(error));
    }
    if info
        .columns
        .iter()
        .any(|name| name.eq_ignore_ascii_case(column))
    {
        query = Query::Column {
            columns: vec![column.to_owned()],
            exclude: false,
            inner: Box::new(query),
        };
    }
    let row = row_context
        .tables
        .iter()
        .find(|row| row.name.eq_ignore_ascii_case(&info.alias))
        .or_else(|| {
            row_context
                .tables
                .iter()
                .find(|row| row.name.eq_ignore_ascii_case(&info.table))
        })
        .or_else(|| {
            row_context.tables.iter().find(|row| {
                row.columns
                    .iter()
                    .take(info.columns.len())
                    .zip(info.columns.iter())
                    .all(|(left, right)| left.eq_ignore_ascii_case(right))
            })
        });
    let Some(row) = row else {
        return Some(Ok(false));
    };
    if let Some(rowid) = row.rowid
        && let Some(document) = info.index.documents.get(&rowid)
    {
        return Some(Ok(query::instances(
            &query,
            &info.columns,
            &document.tokens,
        )
        .is_some()));
    }
    let values = row.values;
    let tokens = tokenize_document(&info.tokenizer, values);
    Some(Ok(
        query::instances(&query, &info.columns, &tokens).is_some()
    ))
}

impl Module for Fts5 {
    fn name(&self) -> &'static str {
        "fts5"
    }

    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        let config = Config::parse(args)?;
        Ok(Box::new(Fts5Table {
            table: String::new(),
            alias: String::new(),
            schema: config.schema(""),
            config,
            index: Rc::new(Index::default()),
        }))
    }

    fn connect_named(
        &self,
        pager: &mut Pager,
        table: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        let config = Config::parse(args)?;
        let index = load_index(pager, table, &config)?;
        let table = Fts5Table {
            table: table.to_owned(),
            alias: table.to_owned(),
            schema: config.schema(table),
            config,
            index: Rc::new(index),
        };
        table.register_info();
        Ok(Box::new(table))
    }

    fn create_named(
        &self,
        _pager: &mut Pager,
        table: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        let config = Config::parse(args)?;
        let table = Fts5Table {
            table: table.to_owned(),
            alias: table.to_owned(),
            schema: config.schema(table),
            config,
            index: Rc::new(Index::default()),
        };
        table.register_info();
        Ok(Box::new(table))
    }

    fn schema_named(&self, table: &str, args: &[Value]) -> Result<TableSchema> {
        Ok(Config::parse(args)?.schema(table))
    }

    fn shadow_tables(&self, args: &[Value]) -> Vec<ShadowTable> {
        let Ok(config) = Config::parse(args) else {
            return Vec::new();
        };
        let mut shadows = vec![
            ShadowTable {
                suffix: "data".to_owned(),
                declaration: "id INTEGER PRIMARY KEY, block BLOB".to_owned(),
            },
            ShadowTable {
                suffix: "idx".to_owned(),
                declaration: "segid, term, pgno, PRIMARY KEY(segid, term) WITHOUT ROWID".to_owned(),
            },
        ];
        if matches!(config.content, Content::Internal) {
            let columns: Vec<String> = std::iter::once("id INTEGER PRIMARY KEY".to_owned())
                .chain((0..config.columns.len()).map(|index| format!("c{index}")))
                .collect();
            shadows.push(ShadowTable {
                suffix: "content".to_owned(),
                declaration: columns.join(", "),
            });
        }
        shadows.push(ShadowTable {
            suffix: "docsize".to_owned(),
            declaration: "id INTEGER PRIMARY KEY, sz BLOB".to_owned(),
        });
        shadows.push(ShadowTable {
            suffix: "config".to_owned(),
            declaration: "k PRIMARY KEY, v WITHOUT ROWID".to_owned(),
        });
        shadows
    }

    fn shadow_name(&self, table: &str, suffix: &str) -> String {
        format!("{table}_{suffix}")
    }

    fn initialize_shadow_tables(
        &self,
        pager: &mut Pager,
        table: &str,
        args: &[Value],
    ) -> Result<()> {
        exec_sql(
            pager,
            &format!(
                "INSERT INTO {} (k, v) VALUES ('version', 4)",
                quote(&format!("{table}_config"))
            ),
            &[],
        )?;
        let config = Config::parse(args)?;
        exec_sql(
            pager,
            &format!("DELETE FROM {}", quote(&format!("{table}_data"))),
            &[],
        )?;
        exec_sql(
            pager,
            &format!(
                "INSERT INTO {} (id, block) VALUES (1, ?)",
                quote(&format!("{table}_data"))
            ),
            &[Value::Blob(Vec::new())],
        )?;
        let mut structure = vec![0u8, 0, 0, 0];
        if config.contentless_delete {
            structure.extend_from_slice(&[0xFF, 0x00, 0x00, 0x01]);
        }
        structure.extend_from_slice(&[0, 0, 0]);
        exec_sql(
            pager,
            &format!(
                "INSERT INTO {} (id, block) VALUES (10, ?)",
                quote(&format!("{table}_data"))
            ),
            &[Value::Blob(structure)],
        )
    }
}

impl Table for Fts5Table {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn set_alias(&mut self, alias: &str) {
        self.alias = if alias.is_empty() {
            self.table.clone()
        } else {
            alias.to_owned()
        };
        self.register_info();
    }

    fn refresh(&mut self, pager: &mut Pager) -> Result<()> {
        let index = load_index(pager, &self.table, &self.config)?;
        self.index = Rc::new(index);
        self.register_info();
        Ok(())
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: 1.0,
            estimated_rows: self.index.indexed.len() as i64,
            ..IndexInfo::default()
        };
        let mut columns = Vec::new();
        for (position, constraint) in constraints.iter().enumerate() {
            if constraint.usable && constraint.op == ConstraintOp::Match {
                info.used.push(position);
                columns.push(constraint.column.to_string());
            }
        }
        if !columns.is_empty() {
            info.idx_str = Some(columns.join(","));
            info.estimated_cost = info.estimated_rows.max(1) as f64;
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(Fts5Cursor {
            table: self.table.clone(),
            alias: self.alias.clone(),
            config: self.config.clone(),
            index: Rc::clone(&self.index),
            rows: Vec::new(),
            position: 0,
            plan_value: 1,
        }))
    }

    fn update_with_pager(&mut self, pager: &mut Pager, args: &[Value]) -> Result<Option<i64>> {
        let old = match args.first() {
            Some(Value::Integer(rowid)) => Some(*rowid),
            _ => None,
        };
        let new = match args.get(1) {
            Some(Value::Integer(rowid)) => Some(*rowid),
            _ => None,
        };
        let width = self.config.columns.len();
        let values = args.get(2..).unwrap_or_default();
        let command = values.get(width).and_then(text_of).map(str::to_owned);
        if old.is_none()
            && let Some(command) = command.as_deref()
        {
            return self.run_command(pager, new, command, values);
        }
        match (old, new) {
            (None, new) => {
                let rowid = match new {
                    Some(rowid) => rowid,
                    None => next_rowid(pager, &self.table),
                };
                self.insert_row(pager, rowid, values)?;
                Ok(Some(rowid))
            }
            (Some(rowid), None) => {
                self.delete_row(pager, rowid)?;
                Ok(None)
            }
            (Some(old_rowid), Some(new_rowid)) => {
                self.update_row(pager, old_rowid, new_rowid, values)?;
                Ok(Some(new_rowid))
            }
        }
    }

    fn disconnect(&mut self) -> Result<()> {
        Ok(())
    }

    fn rename(&mut self, new_name: &str) -> Result<()> {
        new_name.clone_into(&mut self.table);
        new_name.clone_into(&mut self.alias);
        self.schema = self.config.schema(new_name);
        self.register_info();
        Ok(())
    }
}

impl Fts5Table {
    fn register_info(&self) {
        let info = Rc::new(TableInfo {
            table: self.table.clone(),
            alias: self.alias.clone(),
            columns: self.config.columns.clone(),
            tokenizer: self.config.tokenizer.clone(),
            index: Rc::clone(&self.index),
        });
        TABLE_INFOS.with(|infos| {
            infos
                .borrow_mut()
                .insert(self.table.to_ascii_lowercase(), info);
        });
    }

    fn user_values(&self, values: &[Value]) -> Vec<Value> {
        let count = self.config.columns.len();
        (0..count)
            .map(|index| values.get(index).cloned().unwrap_or(Value::Null))
            .collect()
    }

    fn insert_row(&mut self, pager: &mut Pager, rowid: i64, values: &[Value]) -> Result<()> {
        if document_exists(pager, &self.table, rowid)? {
            return Err(Error::Message("constraint failed".to_owned()));
        }
        let user_values = self.user_values(values);
        let tokens = tokenize_document(&self.config.tokenizer, &user_values);
        if matches!(self.config.content, Content::Internal) {
            write_content(pager, &self.table, &self.config, rowid, &user_values)?;
        }
        write_index(pager, &self.table, &self.config, rowid, &tokens)?;
        sync_real_index(pager, &self.table, &self.config)?;
        self.refresh(pager)
    }

    fn delete_row(&mut self, pager: &mut Pager, rowid: i64) -> Result<()> {
        if matches!(self.config.content, Content::Contentless) && !self.config.contentless_delete {
            return Err(Error::Message(format!(
                "cannot DELETE from contentless fts5 table: {}",
                self.table
            )));
        }
        match &self.config.content {
            Content::Internal => {
                delete_content(pager, &self.table, rowid)?;
                delete_index(pager, &self.table, rowid)?;
            }
            Content::External { table, rowid: key } => {
                let old = external_row(pager, table, key, &self.config.columns, rowid)?;
                if let Some(values) = old {
                    remove_document_terms(
                        pager,
                        &self.table,
                        rowid,
                        &self.config.tokenizer,
                        &values,
                    )?;
                }
                delete_docsize(pager, &self.table, rowid)?;
            }
            Content::Contentless => {
                delete_index(pager, &self.table, rowid)?;
            }
        }
        sync_real_index(pager, &self.table, &self.config)?;
        self.refresh(pager)
    }

    fn update_row(
        &mut self,
        pager: &mut Pager,
        old_rowid: i64,
        new_rowid: i64,
        values: &[Value],
    ) -> Result<()> {
        if matches!(self.config.content, Content::Contentless) && !self.config.contentless_delete {
            return Err(Error::Message(format!(
                "cannot UPDATE contentless fts5 table: {}",
                self.table
            )));
        }
        let user_values = self.user_values(values);
        match &self.config.content {
            Content::Internal => {
                if old_rowid != new_rowid {
                    delete_content(pager, &self.table, old_rowid)?;
                }
                write_content(pager, &self.table, &self.config, new_rowid, &user_values)?;
            }
            Content::External { table, rowid: key } => {
                let old = external_row(pager, table, key, &self.config.columns, old_rowid)?;
                if let Some(old_values) = old
                    && old_rowid == new_rowid
                {
                    remove_document_terms(
                        pager,
                        &self.table,
                        old_rowid,
                        &self.config.tokenizer,
                        &old_values,
                    )?;
                }
            }
            Content::Contentless => {}
        }
        let tokens = tokenize_document(&self.config.tokenizer, &user_values);
        delete_index(pager, &self.table, old_rowid)?;
        write_index(pager, &self.table, &self.config, new_rowid, &tokens)?;
        sync_real_index(pager, &self.table, &self.config)?;
        self.refresh(pager)
    }

    fn run_command(
        &mut self,
        pager: &mut Pager,
        rowid: Option<i64>,
        command: &str,
        values: &[Value],
    ) -> Result<Option<i64>> {
        let name = command.trim().to_ascii_lowercase();
        match name.as_str() {
            "integrity-check" => {
                check_integrity(pager, &self.table, &self.config)?;
                self.refresh(pager)?;
                Ok(None)
            }
            "rebuild" => {
                rebuild(pager, &self.table, &self.config)?;
                self.refresh(pager)?;
                Ok(None)
            }
            "delete" => {
                if matches!(self.config.content, Content::Internal) {
                    return Err(Error::Message("SQL logic error".to_owned()));
                }
                if self.config.contentless_delete {
                    return Err(Error::Message(
                        "'delete' may not be used with a contentless_delete=1 table".to_owned(),
                    ));
                }
                let rowid = rowid.ok_or_else(|| Error::Message("SQL logic error".to_owned()))?;
                let width = self.config.columns.len();
                let old_values: Vec<Value> = (0..width)
                    .map(|index| values.get(index).cloned().unwrap_or(Value::Null))
                    .collect();
                if old_values.iter().any(|value| !value.is_null()) {
                    remove_document_terms(
                        pager,
                        &self.table,
                        rowid,
                        &self.config.tokenizer,
                        &old_values,
                    )?;
                }
                delete_docsize(pager, &self.table, rowid)?;
                sync_real_index(pager, &self.table, &self.config)?;
                self.refresh(pager)?;
                Ok(None)
            }
            "delete-all" => {
                if matches!(self.config.content, Content::Internal) {
                    return Err(Error::Message(
                        "'delete-all' may only be used with a contentless or external content fts5 table"
                            .to_owned(),
                    ));
                }
                exec_sql(
                    pager,
                    &format!("DELETE FROM {}", quote(&format!("{}_data", self.table))),
                    &[],
                )?;
                exec_sql(
                    pager,
                    &format!("DELETE FROM {}", quote(&format!("{}_idx", self.table))),
                    &[],
                )?;
                exec_sql(
                    pager,
                    &format!("DELETE FROM {}", quote(&format!("{}_docsize", self.table))),
                    &[],
                )?;
                sync_real_index(pager, &self.table, &self.config)?;
                self.refresh(pager)?;
                Ok(None)
            }
            "optimize" | "automerge" | "usermerge" | "crisismerge" | "secure-delete" | "merge" => {
                Ok(None)
            }
            _ => Err(Error::Message("SQL logic error".to_owned())),
        }
    }
}

fn validate_columns(query: &Query, columns: &[String]) -> Result<()> {
    match query {
        Query::Column {
            columns: names,
            inner,
            ..
        } => {
            for name in names {
                if !columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
                {
                    return Err(Error::Message(format!("no such column: {name}")));
                }
            }
            validate_columns(inner, columns)
        }
        Query::And(parts) | Query::Or(parts) => {
            for part in parts {
                validate_columns(part, columns)?;
            }
            Ok(())
        }
        Query::Near { children, .. } => {
            for child in children {
                validate_columns(child, columns)?;
            }
            Ok(())
        }
        Query::Not(inner) | Query::Anchor(inner) => validate_columns(inner, columns),
        Query::Term { .. } | Query::Phrase { .. } => Ok(()),
    }
}

impl Cursor for Fts5Cursor {
    #[allow(clippy::too_many_lines)]
    fn filter(&mut self, _idx_num: i64, idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.position = 0;
        self.rows.clear();
        self.plan_value = 1;
        clear_context(&self.table);
        let column_indexes: Vec<usize> = idx_str
            .map(|text| {
                text.split(',')
                    .filter_map(|item| item.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        let mut query: Option<Query> = None;
        for (position, arg) in args.iter().enumerate() {
            let Some(text) = text_of(arg) else {
                continue;
            };
            let parsed = query::parse(text, &self.config.tokenizer).map_err(Error::Message)?;
            validate_columns(&parsed, &self.config.columns)?;
            let column = column_indexes.get(position).copied();
            let parsed = match column {
                Some(index) if index < self.config.columns.len() => Query::Column {
                    columns: vec![self.config.columns[index].clone()],
                    exclude: false,
                    inner: Box::new(parsed),
                },
                _ => parsed,
            };
            query = Some(match query {
                None => parsed,
                Some(existing) => Query::And(vec![existing, parsed]),
            });
        }
        let Some(query) = query else {
            for rowid in &self.index.visible {
                let values = self.index.documents.get(rowid).map_or_else(
                    || vec![Value::Null; self.config.columns.len()],
                    |document| document.values.clone(),
                );
                self.rows.push(CursorRow {
                    rowid: *rowid,
                    values,
                    rank: None,
                });
            }
            return Ok(());
        };
        self.plan_value = 2;
        let leaves = leaf_queries(&query);
        let stats: Vec<LeafStats> = leaves
            .iter()
            .map(|leaf| LeafStats {
                document_frequency: self
                    .index
                    .indexed
                    .iter()
                    .filter(|rowid| {
                        self.index.documents.get(rowid).is_some_and(|document| {
                            query::instances(leaf, &self.config.columns, &document.tokens).is_some()
                        })
                    })
                    .count(),
            })
            .collect();
        let total = self.index.indexed.len();
        let total_tokens: usize = self
            .index
            .indexed
            .iter()
            .filter_map(|rowid| self.index.documents.get(rowid))
            .map(Document::length)
            .sum();
        let average = if total == 0 {
            0.0
        } else {
            total_tokens as f64 / total as f64
        };
        let mut matched = BTreeSet::new();
        for rowid in &self.index.indexed {
            let Some(document) = self.index.documents.get(rowid) else {
                continue;
            };
            let Some(instances) = query::instances(&query, &self.config.columns, &document.tokens)
            else {
                continue;
            };
            let rank = bm25_document_score(&instances, document, &stats, total, average, &[]);
            matched.insert(*rowid);
            self.rows.push(CursorRow {
                rowid: *rowid,
                values: document.values.clone(),
                rank: Some(rank),
            });
        }
        set_context(MatchContext {
            table: self.table.clone(),
            alias: self.alias.clone(),
            columns: self.config.columns.clone(),
            tokenizer: self.config.tokenizer.clone(),
            query,
            index: Rc::clone(&self.index),
            stats,
            average,
            total,
            matched,
        });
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
        let width = self.config.columns.len();
        Ok(match column {
            index if index < width => row.values.get(index).cloned().unwrap_or(Value::Null),
            index if index == width => Value::Integer(self.plan_value),
            _ => match row.rank {
                Some(rank) => Value::Real(rank),
                None => Value::Null,
            },
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.rows.get(self.position).map_or(0, |row| row.rowid))
    }
}

/// Builds one leaf query per phrase, keeping column and anchor filters around
/// each leaf so document frequencies match the reference implementation.
fn leaf_queries(query: &Query) -> Vec<Query> {
    let mut out = Vec::new();
    let mut wrappers = Vec::new();
    collect_leaf_queries(query, &mut wrappers, &mut out);
    out
}

#[derive(Clone)]
enum Wrapper {
    Column { columns: Vec<String>, exclude: bool },
    Anchor,
}

fn collect_leaf_queries(query: &Query, wrappers: &mut Vec<Wrapper>, out: &mut Vec<Query>) {
    match query {
        Query::Term { .. } | Query::Phrase { .. } => {
            let mut leaf = query.clone();
            for wrapper in wrappers.iter().rev() {
                leaf = match wrapper {
                    Wrapper::Column { columns, exclude } => Query::Column {
                        columns: columns.clone(),
                        exclude: *exclude,
                        inner: Box::new(leaf),
                    },
                    Wrapper::Anchor => Query::Anchor(Box::new(leaf)),
                };
            }
            out.push(leaf);
        }
        Query::And(parts) | Query::Or(parts) => {
            for part in parts {
                collect_leaf_queries(part, wrappers, out);
            }
        }
        Query::Near { children, .. } => {
            for child in children {
                collect_leaf_queries(child, wrappers, out);
            }
        }
        Query::Not(inner) => collect_leaf_queries(inner, wrappers, out),
        Query::Column {
            columns,
            exclude,
            inner,
        } => {
            wrappers.push(Wrapper::Column {
                columns: columns.clone(),
                exclude: *exclude,
            });
            collect_leaf_queries(inner, wrappers, out);
            wrappers.pop();
        }
        Query::Anchor(inner) => {
            wrappers.push(Wrapper::Anchor);
            collect_leaf_queries(inner, wrappers, out);
            wrappers.pop();
        }
    }
}

fn bm25_document_score(
    instances: &[Instance],
    document: &Document,
    stats: &[LeafStats],
    total: usize,
    average: f64,
    weights: &[f64],
) -> f64 {
    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    let mut frequencies = vec![0.0f64; stats.len()];
    for instance in instances {
        let weight = weights.get(instance.column).copied().unwrap_or(1.0);
        if let Some(frequency) = frequencies.get_mut(instance.phrase) {
            *frequency += weight;
        }
    }
    let average = if average > 0.0 { average } else { 1.0 };
    let length = document.length() as f64;
    let mut score = 0.0f64;
    for (index, stat) in stats.iter().enumerate() {
        let frequency = frequencies[index];
        if frequency == 0.0 {
            continue;
        }
        let hits = stat.document_frequency as f64;
        let mut idf = ((total as f64 - hits + 0.5) / (hits + 0.5)).ln();
        if idf <= 0.0 {
            idf = 1e-6;
        }
        score +=
            idf * ((frequency * (K1 + 1.0)) / (frequency + K1 * (1.0 - B + B * length / average)));
    }
    -score
}

fn text_of(value: &Value) -> Option<&str> {
    match value {
        Value::Text(text) => Some(text),
        _ => None,
    }
}

fn run_sql(pager: &mut Pager, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>> {
    let mut bound = crate::exec::params::Params::new();
    for value in params {
        bound.push(value.clone());
    }
    let results = executor::execute_all_with_params(pager, sql, &bound)?;
    Ok(results.into_iter().flat_map(|result| result.rows).collect())
}

fn exec_sql(pager: &mut Pager, sql: &str, params: &[Value]) -> Result<()> {
    run_sql(pager, sql, params).map(|_| ())
}

fn shadow(pager: &mut Pager, name: &str, columns: &str) -> Result<Vec<Vec<Value>>> {
    run_sql(
        pager,
        &format!("SELECT {columns} FROM {}", quote(name)),
        &[],
    )
}

fn tokenize_document(tokenizer: &Tokenizer, values: &[Value]) -> Vec<Vec<String>> {
    values
        .iter()
        .map(|value| {
            if value.is_null() {
                Vec::new()
            } else {
                tokenizer
                    .tokenize(&value.to_cli_string())
                    .into_iter()
                    .map(|token| token.term)
                    .collect()
            }
        })
        .collect()
}

fn tokenize_values(tokenizer: &Tokenizer, values: &[Value]) -> Vec<Vec<String>> {
    tokenize_document(tokenizer, values)
}

fn encode_postings(tokens: &[Vec<String>]) -> Vec<u8> {
    let mut out = String::new();
    for (column, terms) in tokens.iter().enumerate() {
        for (position, term) in terms.iter().enumerate() {
            if term.is_empty() {
                continue;
            }
            let _ = writeln!(out, "{column}\x1f{position}\x1f{term}");
        }
    }
    out.into_bytes()
}

fn encode_custom_row(rowid: i64, block: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + block.len());
    out.extend_from_slice(&rowid.to_be_bytes());
    out.extend_from_slice(block);
    out
}

fn custom_row_parts(bytes: &[u8], pgno: i64) -> (i64, &[u8]) {
    if bytes.len() >= 8 {
        let mut rowid = [0u8; 8];
        rowid.copy_from_slice(&bytes[..8]);
        (i64::from_be_bytes(rowid), &bytes[8..])
    } else {
        (pgno, bytes)
    }
}

fn decode_postings(bytes: &[u8], width: usize) -> Vec<Vec<String>> {
    let mut tokens = vec![Vec::new(); width];
    let text = String::from_utf8_lossy(bytes);
    for line in text.split('\n') {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.splitn(3, '\x1f');
        let (Some(column), Some(position), Some(term)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(column), Ok(position)) = (column.parse::<usize>(), position.parse::<usize>())
        else {
            continue;
        };
        if column >= width {
            continue;
        }
        let column_tokens = &mut tokens[column];
        if column_tokens.len() <= position {
            column_tokens.resize(position + 1, String::new());
        }
        term.clone_into(&mut column_tokens[position]);
    }
    tokens
}

fn encode_lengths(tokens: &[Vec<String>]) -> Vec<u8> {
    let mut out = Vec::new();
    for column in tokens {
        varint::encode_into(column.len() as u64, &mut out);
    }
    out
}

fn decode_lengths(bytes: &[u8]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let Ok((length, used)) = varint::read(&bytes[offset..]) else {
            break;
        };
        out.push(length as usize);
        offset += used;
    }
    out
}

fn bytes_of(value: &Value) -> Option<&[u8]> {
    match value {
        Value::Blob(bytes) => Some(bytes),
        Value::Text(text) => Some(text.as_bytes()),
        _ => None,
    }
}

fn content_rows(pager: &mut Pager, table: &str, config: &Config) -> Result<Vec<(i64, Vec<Value>)>> {
    match &config.content {
        Content::Internal => {
            let columns: Vec<String> = (0..config.columns.len())
                .map(|index| format!("c{index}"))
                .collect();
            let sql = format!(
                "SELECT id, {} FROM {}",
                columns.join(", "),
                quote(&format!("{table}_content"))
            );
            Ok(run_sql(pager, &sql, &[])?
                .into_iter()
                .filter_map(|row| match row.first() {
                    Some(Value::Integer(rowid)) => Some((*rowid, row[1..].to_vec())),
                    _ => None,
                })
                .collect())
        }
        Content::External {
            table: external,
            rowid,
        } => external_rows(pager, external, rowid, &config.columns),
        Content::Contentless => Ok(Vec::new()),
    }
}

fn external_rows(
    pager: &mut Pager,
    external: &str,
    rowid: &str,
    columns: &[String],
) -> Result<Vec<(i64, Vec<Value>)>> {
    let columns: Vec<String> = columns.iter().map(|column| quote(column)).collect();
    let sql = format!(
        "SELECT {}, {} FROM {}",
        quote_rowid(rowid),
        columns.join(", "),
        quote_table(external)
    );
    Ok(run_sql(pager, &sql, &[])?
        .into_iter()
        .filter_map(|row| match row.first() {
            Some(Value::Integer(rowid)) => Some((*rowid, row[1..].to_vec())),
            _ => None,
        })
        .collect())
}

fn external_row(
    pager: &mut Pager,
    external: &str,
    rowid_column: &str,
    columns: &[String],
    rowid: i64,
) -> Result<Option<Vec<Value>>> {
    let quoted: Vec<String> = columns.iter().map(|column| quote(column)).collect();
    let sql = format!(
        "SELECT {} FROM {} WHERE {} = ?",
        quoted.join(", "),
        quote_table(external),
        quote_rowid(rowid_column)
    );
    let rows = run_sql(pager, &sql, &[Value::Integer(rowid)])?;
    Ok(rows.into_iter().next().map(|mut row| {
        row.truncate(columns.len());
        row
    }))
}

fn load_index(pager: &mut Pager, table: &str, config: &Config) -> Result<Index> {
    let width = config.columns.len();
    let content: BTreeMap<i64, Vec<Value>> =
        content_rows(pager, table, config)?.into_iter().collect();
    let postings = read_all_postings(pager, table, width)?;
    let mut docsize_ids = BTreeSet::new();
    for row in shadow(pager, &format!("{table}_docsize"), "id")? {
        if let Some(Value::Integer(rowid)) = row.first() {
            docsize_ids.insert(*rowid);
        }
    }
    let mut indexed: BTreeSet<i64> = docsize_ids.clone();
    indexed.extend(postings.keys().copied());
    let mut ids: BTreeSet<i64> = BTreeSet::new();
    ids.extend(content.keys().copied());
    ids.extend(postings.keys().copied());
    ids.extend(docsize_ids.iter().copied());
    let mut documents = BTreeMap::new();
    for rowid in ids {
        let values = content
            .get(&rowid)
            .cloned()
            .unwrap_or_else(|| vec![Value::Null; width]);
        let tokens = postings
            .get(&rowid)
            .cloned()
            .unwrap_or_else(|| vec![Vec::new(); width]);
        documents.insert(rowid, Document { values, tokens });
    }
    let visible: Vec<i64> = match &config.content {
        Content::Internal | Content::External { .. } => content.keys().copied().collect(),
        Content::Contentless => docsize_ids.into_iter().collect(),
    };
    Ok(Index {
        documents,
        indexed,
        visible,
    })
}

fn read_all_postings(
    pager: &mut Pager,
    table: &str,
    width: usize,
) -> Result<BTreeMap<i64, Vec<Vec<String>>>> {
    let mut postings = BTreeMap::new();
    let rows = run_sql(
        pager,
        &format!(
            "SELECT pgno, term FROM {} WHERE segid = -1",
            quote(&format!("{table}_idx"))
        ),
        &[],
    )?;
    for row in rows {
        let (Some(Value::Integer(rowid)), Some(block)) = (row.first(), row.get(1)) else {
            continue;
        };
        let Some(bytes) = bytes_of(block) else {
            continue;
        };
        let (rowid, block) = custom_row_parts(bytes, *rowid);
        postings.insert(rowid, decode_postings(block, width));
    }
    if postings.is_empty() {
        return read_real_postings(pager, table, width);
    }
    Ok(postings)
}

struct VarintReader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> VarintReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn read(&mut self) -> Option<u64> {
        let (value, used) = varint::read(&self.data[self.offset..]).ok()?;
        self.offset += used;
        Some(value)
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.offset)
    }
}

/// Reads a standard FTS5 segment b-tree (as written by SQLite itself) into the
/// same term-position form used by the module's own postings.
#[allow(clippy::too_many_lines)]
fn read_real_postings(
    pager: &mut Pager,
    table: &str,
    width: usize,
) -> Result<BTreeMap<i64, Vec<Vec<String>>>> {
    let mut records: BTreeMap<i64, Vec<u8>> = BTreeMap::new();
    for row in shadow(pager, &format!("{table}_data"), "id, block")? {
        let Some(Value::Integer(rowid)) = row.first() else {
            continue;
        };
        let Some(bytes) = row.get(1).and_then(bytes_of) else {
            continue;
        };
        records.insert(*rowid, bytes.to_vec());
    }
    let Some(structure) = records.get(&10) else {
        return Ok(BTreeMap::new());
    };
    if structure.len() < 7 {
        return Ok(BTreeMap::new());
    }
    let mut reader = VarintReader {
        data: &structure[4..],
        offset: 0,
    };
    let v2 = structure.get(4..8) == Some(&[0xFF, 0x00, 0x00, 0x01]);
    if v2 {
        reader.offset = 4;
    }
    let Some(levels) = reader.read() else {
        return Ok(BTreeMap::new());
    };
    let Some(_segments) = reader.read() else {
        return Ok(BTreeMap::new());
    };
    let Some(_write_counter) = reader.read() else {
        return Ok(BTreeMap::new());
    };
    let mut segments = Vec::new();
    for _ in 0..levels {
        let Some(_merge) = reader.read() else {
            break;
        };
        let Some(count) = reader.read() else {
            break;
        };
        for _ in 0..count {
            let (Some(segid), Some(first), Some(last)) =
                (reader.read(), reader.read(), reader.read())
            else {
                break;
            };
            if v2 {
                for _ in 0..5 {
                    if reader.read().is_none() {
                        break;
                    }
                }
            }
            segments.push((segid, first, last));
        }
    }
    let mut postings: BTreeMap<i64, Vec<Vec<String>>> = BTreeMap::new();
    for (segid, first, last) in segments {
        for page_number in first..=last {
            let rowid = ((segid as i64) << 37) + page_number as i64;
            let Some(block) = records.get(&rowid) else {
                continue;
            };
            parse_real_leaf(block, width, &mut postings);
        }
    }
    Ok(postings)
}

#[allow(clippy::too_many_lines)]
fn parse_real_leaf(block: &[u8], width: usize, postings: &mut BTreeMap<i64, Vec<Vec<String>>>) {
    if block.len() < 4 {
        return;
    }
    let size_leaf = u16::from_be_bytes([block[2], block[3]]) as usize;
    if size_leaf < 4 || size_leaf > block.len() {
        return;
    }
    // Footer: delta-encoded byte offsets of each term on the leaf.
    let mut footer = VarintReader::new(&block[size_leaf..]);
    let mut offsets = Vec::new();
    let mut offset = 0usize;
    while footer.remaining() > 0 {
        let Some(delta) = footer.read() else {
            break;
        };
        offset += delta as usize;
        offsets.push(offset);
    }
    let mut previous_term: Vec<u8> = Vec::new();
    for (term_index, &term_start) in offsets.iter().enumerate() {
        let term_end = offsets.get(term_index + 1).copied().unwrap_or(size_leaf);
        if term_start >= term_end || term_start >= size_leaf {
            continue;
        }
        let mut cursor = VarintReader::new(&block[term_start..term_end]);
        let term = if term_index == 0 {
            let Some(length) = cursor.read() else {
                continue;
            };
            let length = length as usize;
            if cursor.offset + length > cursor.data.len() {
                continue;
            }
            let term = cursor.data[cursor.offset..cursor.offset + length].to_vec();
            cursor.offset += length;
            term
        } else {
            let (Some(prefix), Some(suffix)) = (cursor.read(), cursor.read()) else {
                continue;
            };
            let prefix = prefix as usize;
            let suffix = suffix as usize;
            if prefix > previous_term.len() || cursor.offset + suffix > cursor.data.len() {
                continue;
            }
            let mut term = previous_term[..prefix].to_vec();
            term.extend_from_slice(&cursor.data[cursor.offset..cursor.offset + suffix]);
            cursor.offset += suffix;
            term
        };
        previous_term.clone_from(&term);
        let doclist = &cursor.data[cursor.offset..];
        let main = term.first() == Some(&b'0');
        let term_text = if main && term.len() > 1 {
            Some(String::from_utf8_lossy(&term[1..]).into_owned())
        } else {
            None
        };
        let mut reader = VarintReader::new(doclist);
        let mut rowid = 0i64;
        while reader.remaining() > 0 {
            let Some(delta) = reader.read() else {
                break;
            };
            rowid += delta as i64;
            let Some(size) = reader.read() else {
                break;
            };
            let poslen = (size >> 1) as usize;
            if reader.offset + poslen > reader.data.len() {
                break;
            }
            let poslist = &reader.data[reader.offset..reader.offset + poslen];
            reader.offset += poslen;
            if let Some(term_text) = &term_text {
                let mut column = 0usize;
                let mut previous = 0usize;
                let mut first = true;
                let mut pos_reader = VarintReader::new(poslist);
                while pos_reader.remaining() > 0 {
                    let Some(value) = pos_reader.read() else {
                        break;
                    };
                    if value == 1 {
                        let Some(next_column) = pos_reader.read() else {
                            break;
                        };
                        column = next_column as usize;
                        previous = 0;
                        first = true;
                    } else {
                        let delta = (value as usize).saturating_sub(2);
                        let position = if first { delta } else { previous + delta };
                        first = false;
                        previous = position;
                        if column < width {
                            let document = postings
                                .entry(rowid)
                                .or_insert_with(|| vec![Vec::new(); width]);
                            let tokens = &mut document[column];
                            if tokens.len() <= position {
                                tokens.resize(position + 1, String::new());
                            }
                            term_text.clone_into(&mut tokens[position]);
                        }
                    }
                }
            }
        }
    }
}

fn read_postings_for(pager: &mut Pager, table: &str, rowid: i64) -> Result<Option<Value>> {
    let rows = run_sql(
        pager,
        &format!(
            "SELECT term FROM {} WHERE segid = -1 AND pgno = ?",
            quote(&format!("{table}_idx"))
        ),
        &[Value::Integer(rowid)],
    )?;
    Ok(rows.into_iter().next().and_then(|row| {
        row.into_iter().next().and_then(|value| {
            bytes_of(&value).map(|bytes| {
                let (_, block) = custom_row_parts(bytes, rowid);
                Value::Blob(block.to_vec())
            })
        })
    }))
}

fn document_exists(pager: &mut Pager, table: &str, rowid: i64) -> Result<bool> {
    let rows = run_sql(
        pager,
        &format!(
            "SELECT 1 FROM {} WHERE id = ? LIMIT 1",
            quote(&format!("{table}_docsize"))
        ),
        &[Value::Integer(rowid)],
    )?;
    if !rows.is_empty() {
        return Ok(true);
    }
    let rows = run_sql(
        pager,
        &format!(
            "SELECT 1 FROM {} WHERE segid = -1 AND pgno = ? LIMIT 1",
            quote(&format!("{table}_idx"))
        ),
        &[Value::Integer(rowid)],
    )?;
    Ok(!rows.is_empty())
}

fn next_rowid(pager: &mut Pager, table: &str) -> i64 {
    let mut max = 0i64;
    let queries = [
        format!("SELECT max(id) FROM {}", quote(&format!("{table}_docsize"))),
        format!(
            "SELECT max(pgno) FROM {} WHERE segid = -1",
            quote(&format!("{table}_idx"))
        ),
        format!("SELECT max(id) FROM {}", quote(&format!("{table}_content"))),
    ];
    for sql in queries {
        let Ok(rows) = run_sql(pager, &sql, &[]) else {
            continue;
        };
        for row in rows {
            if let Some(Value::Integer(value)) = row.first()
                && *value > max
            {
                max = *value;
            }
        }
    }
    max.saturating_add(1)
}

fn write_content(
    pager: &mut Pager,
    table: &str,
    config: &Config,
    rowid: i64,
    values: &[Value],
) -> Result<()> {
    let mut sql = format!(
        "INSERT OR REPLACE INTO {} (id",
        quote(&format!("{table}_content"))
    );
    for index in 0..config.columns.len() {
        let _ = write!(sql, ", c{index}");
    }
    sql.push_str(") VALUES (?");
    sql.push_str(&", ?".repeat(config.columns.len()));
    sql.push(')');
    let mut params = vec![Value::Integer(rowid)];
    params.extend(values.iter().cloned());
    exec_sql(pager, &sql, &params)
}

fn delete_content(pager: &mut Pager, table: &str, rowid: i64) -> Result<()> {
    exec_sql(
        pager,
        &format!(
            "DELETE FROM {} WHERE id = ?",
            quote(&format!("{table}_content"))
        ),
        &[Value::Integer(rowid)],
    )
}

fn delete_docsize(pager: &mut Pager, table: &str, rowid: i64) -> Result<()> {
    exec_sql(
        pager,
        &format!(
            "DELETE FROM {} WHERE id = ?",
            quote(&format!("{table}_docsize"))
        ),
        &[Value::Integer(rowid)],
    )
}

fn delete_index(pager: &mut Pager, table: &str, rowid: i64) -> Result<()> {
    exec_sql(
        pager,
        &format!(
            "DELETE FROM {} WHERE segid = -1 AND pgno = ?",
            quote(&format!("{table}_idx"))
        ),
        &[Value::Integer(rowid)],
    )?;
    delete_docsize(pager, table, rowid)
}

fn write_index(
    pager: &mut Pager,
    table: &str,
    _config: &Config,
    rowid: i64,
    tokens: &[Vec<String>],
) -> Result<()> {
    let encoded = encode_postings(tokens);
    if encoded.is_empty() {
        exec_sql(
            pager,
            &format!(
                "DELETE FROM {} WHERE segid = -1 AND pgno = ?",
                quote(&format!("{table}_idx"))
            ),
            &[Value::Integer(rowid)],
        )?;
    } else {
        exec_sql(
            pager,
            &format!(
                "INSERT OR REPLACE INTO {} (segid, term, pgno) VALUES (-1, ?, ?)",
                quote(&format!("{table}_idx"))
            ),
            &[
                Value::Blob(encode_custom_row(rowid, &encoded)),
                Value::Integer(rowid),
            ],
        )?;
    }
    exec_sql(
        pager,
        &format!(
            "INSERT OR REPLACE INTO {} (id, sz) VALUES (?, ?)",
            quote(&format!("{table}_docsize"))
        ),
        &[Value::Integer(rowid), Value::Blob(encode_lengths(tokens))],
    )
}

/// Removes the terms of one column value list from a document's stored
/// postings, leaving unrelated (stale) terms in place.
fn remove_document_terms(
    pager: &mut Pager,
    table: &str,
    rowid: i64,
    tokenizer: &Tokenizer,
    old_values: &[Value],
) -> Result<()> {
    let stored = read_postings_for(pager, table, rowid)?;
    let Some(stored) = stored else {
        return Ok(());
    };
    let Some(bytes) = bytes_of(&stored) else {
        return Ok(());
    };
    let width = old_values.len().max(1);
    let mut tokens = decode_postings(bytes, width);
    let old_tokens = tokenize_values(tokenizer, old_values);
    for (column, old) in old_tokens.iter().enumerate() {
        let Some(column_tokens) = tokens.get_mut(column) else {
            continue;
        };
        for term in old {
            if let Some(position) = column_tokens.iter().position(|token| token == term) {
                column_tokens.remove(position);
            }
        }
        while column_tokens.last().is_some_and(String::is_empty) {
            column_tokens.pop();
        }
    }
    let encoded = encode_postings(&tokens);
    if encoded.is_empty() {
        exec_sql(
            pager,
            &format!(
                "DELETE FROM {} WHERE segid = -1 AND pgno = ?",
                quote(&format!("{table}_idx"))
            ),
            &[Value::Integer(rowid)],
        )?;
    } else {
        exec_sql(
            pager,
            &format!(
                "INSERT OR REPLACE INTO {} (segid, term, pgno) VALUES (-1, ?, ?)",
                quote(&format!("{table}_idx"))
            ),
            &[
                Value::Blob(encode_custom_row(rowid, &encoded)),
                Value::Integer(rowid),
            ],
        )?;
    }
    Ok(())
}

fn common_prefix(left: &[u8], right: &[u8]) -> usize {
    left.iter().zip(right).take_while(|(a, b)| a == b).count()
}

/// Writes the standard FTS5 index records (`_data` ids 1, 10 and the segment
/// leaves, plus the segment's `_idx` entries) for the current table contents.
///
/// The engine's own postings live in `_idx` rows with segid -1, which the
/// reference implementation ignores.
#[allow(clippy::too_many_lines)]
fn sync_real_index(pager: &mut Pager, table: &str, config: &Config) -> Result<()> {
    const AVERAGES_ROWID: i64 = 1;
    const STRUCTURE_ROWID: i64 = 10;
    const PAGE_SIZE: usize = 4050;
    let index = load_index(pager, table, config)?;
    let width = config.columns.len();
    let mut terms: BTreeMap<Vec<u8>, TermPostings> = BTreeMap::new();
    let mut column_totals = vec![0u64; width];
    for rowid in &index.indexed {
        let Some(document) = index.documents.get(rowid) else {
            continue;
        };
        for (column, tokens) in document.tokens.iter().enumerate() {
            if column < width {
                column_totals[column] += tokens.len() as u64;
            }
            for (position, term) in tokens.iter().enumerate() {
                if term.is_empty() {
                    continue;
                }
                let mut keys = vec![{
                    let mut key = Vec::with_capacity(term.len() + 1);
                    key.push(b'0');
                    key.extend_from_slice(term.as_bytes());
                    key
                }];
                for (prefix_index, &length) in config.prefix.iter().enumerate() {
                    if let Some(bytes) = char_prefix(term, length) {
                        let mut key = Vec::with_capacity(bytes.len() + 1);
                        key.push(b'0' + (prefix_index as u8) + 1);
                        key.extend_from_slice(bytes);
                        keys.push(key);
                    }
                }
                for key in keys {
                    let documents = terms.entry(key).or_default();
                    let entry = match documents.last_mut() {
                        Some((last_rowid, columns)) if *last_rowid == *rowid => columns,
                        _ => {
                            documents.push((*rowid, Vec::new()));
                            &mut documents.last_mut().expect("just pushed").1
                        }
                    };
                    match entry.last_mut() {
                        Some((last_column, positions)) if *last_column == column => {
                            positions.push(position);
                        }
                        _ => entry.push((column, vec![position])),
                    }
                }
            }
        }
    }
    exec_sql(
        pager,
        &format!("DELETE FROM {}", quote(&format!("{table}_data"))),
        &[],
    )?;
    exec_sql(
        pager,
        &format!(
            "DELETE FROM {} WHERE segid <> -1",
            quote(&format!("{table}_idx"))
        ),
        &[],
    )?;

    let averages = if index.indexed.is_empty() {
        Vec::new()
    } else {
        let mut buf = Vec::new();
        varint::encode_into(index.indexed.len() as u64, &mut buf);
        for total in column_totals {
            varint::encode_into(total, &mut buf);
        }
        buf
    };
    if !averages.is_empty() {
        exec_sql(
            pager,
            &format!(
                "INSERT INTO {} (id, block) VALUES (?, ?)",
                quote(&format!("{table}_data"))
            ),
            &[Value::Integer(AVERAGES_ROWID), Value::Blob(averages)],
        )?;
    }

    if terms.is_empty() {
        let mut structure = vec![0u8, 0, 0, 0];
        if config.contentless_delete {
            structure.extend_from_slice(&[0xFF, 0x00, 0x00, 0x01]);
        }
        structure.extend_from_slice(&[0, 0, 0]);
        exec_sql(
            pager,
            &format!(
                "INSERT INTO {} (id, block) VALUES (?, ?)",
                quote(&format!("{table}_data"))
            ),
            &[Value::Integer(STRUCTURE_ROWID), Value::Blob(structure)],
        )?;
        return Ok(());
    }

    let mut leaf_blobs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut page = vec![0u8, 0, 0, 0];
    let mut footer: Vec<u8> = Vec::new();
    let mut previous_term: Vec<u8> = Vec::new();
    let mut previous_offset = 0usize;
    let mut first_term: Option<Vec<u8>> = None;

    for (term, documents) in terms {
        // Build the term/doclist entry. Prefix compression is applied below,
        // once the page boundary is known.
        let mut doclist = Vec::new();
        let mut previous_rowid = 0i64;
        let mut first_row = true;
        for (rowid, columns) in &documents {
            let delta = if first_row {
                *rowid
            } else {
                *rowid - previous_rowid
            };
            varint::encode_into(delta as u64, &mut doclist);
            previous_rowid = *rowid;
            first_row = false;
            let mut positions = Vec::new();
            for (column, offsets) in columns {
                if *column != 0 {
                    positions.push(0x01);
                    varint::encode_into(*column as u64, &mut positions);
                }
                let mut previous = None;
                for position in offsets {
                    let value = match previous {
                        None => *position as u64 + 2,
                        Some(previous) => (*position - previous) as u64 + 2,
                    };
                    varint::encode_into(value, &mut positions);
                    previous = Some(*position);
                }
            }
            varint::encode_into((positions.len() * 2) as u64, &mut doclist);
            doclist.extend_from_slice(&positions);
        }
        let worst_case = 5 + term.len() + doclist.len();
        if page.len() > 4 && page.len() + footer.len() + worst_case + 2 >= PAGE_SIZE {
            let leaf_size = page.len();
            if leaf_size > usize::from(u16::MAX) {
                return Err(Error::Unsupported("FTS5 index larger than one leaf page"));
            }
            page[2] = ((leaf_size >> 8) & 0xff) as u8;
            page[3] = (leaf_size & 0xff) as u8;
            page.extend_from_slice(&footer);
            leaf_blobs.push((
                std::mem::replace(&mut page, vec![0u8, 0, 0, 0]),
                first_term.take().unwrap_or_default(),
            ));
            footer.clear();
            previous_term.clear();
            previous_offset = 0;
        }
        if first_term.is_none() {
            first_term = Some(term.clone());
        }
        let offset = page.len();
        varint::encode_into((offset - previous_offset) as u64, &mut footer);
        previous_offset = offset;
        if previous_term.is_empty() {
            varint::encode_into(term.len() as u64, &mut page);
            page.extend_from_slice(&term);
        } else {
            let prefix = common_prefix(&previous_term, &term);
            varint::encode_into(prefix as u64, &mut page);
            varint::encode_into((term.len() - prefix) as u64, &mut page);
            page.extend_from_slice(&term[prefix..]);
        }
        previous_term.clone_from(&term);
        page.extend_from_slice(&doclist);
    }
    let leaf_size = page.len();
    if leaf_size > usize::from(u16::MAX) {
        return Err(Error::Unsupported("FTS5 index larger than one leaf page"));
    }
    page[2] = ((leaf_size >> 8) & 0xff) as u8;
    page[3] = (leaf_size & 0xff) as u8;
    page.extend_from_slice(&footer);
    leaf_blobs.push((page, first_term.unwrap_or_default()));

    for (page_index, (blob, _)) in leaf_blobs.iter().enumerate() {
        let rowid = (1i64 << 37) + (page_index as i64 + 1);
        exec_sql(
            pager,
            &format!(
                "INSERT INTO {} (id, block) VALUES (?, ?)",
                quote(&format!("{table}_data"))
            ),
            &[Value::Integer(rowid), Value::Blob(blob.clone())],
        )?;
    }
    let mut structure = vec![0u8, 0, 0, 0];
    if config.contentless_delete {
        structure.extend_from_slice(&[0xFF, 0x00, 0x00, 0x01]);
    }
    varint::encode_into(1, &mut structure);
    varint::encode_into(1, &mut structure);
    varint::encode_into(leaf_blobs.len() as u64, &mut structure);
    varint::encode_into(0, &mut structure);
    varint::encode_into(1, &mut structure);
    varint::encode_into(1, &mut structure);
    varint::encode_into(1, &mut structure);
    varint::encode_into(leaf_blobs.len() as u64, &mut structure);
    if config.contentless_delete {
        varint::encode_into(1, &mut structure); // origin1
        varint::encode_into(1, &mut structure); // origin2
        varint::encode_into(0, &mut structure); // nPgTombstone
        varint::encode_into(0, &mut structure); // nEntryTombstone
        varint::encode_into(index.indexed.len() as u64, &mut structure); // nEntry
    }
    exec_sql(
        pager,
        &format!(
            "INSERT INTO {} (id, block) VALUES (?, ?)",
            quote(&format!("{table}_data"))
        ),
        &[Value::Integer(STRUCTURE_ROWID), Value::Blob(structure)],
    )?;
    for (page_index, (_, page_term)) in leaf_blobs.iter().enumerate() {
        let term = if page_index == 0 || page_term.is_empty() {
            Value::Blob(Vec::new())
        } else {
            Value::Blob(page_term.clone())
        };
        exec_sql(
            pager,
            &format!(
                "INSERT INTO {} (segid, term, pgno) VALUES (1, ?, ?)",
                quote(&format!("{table}_idx"))
            ),
            &[term, Value::Integer(((page_index as i64) + 1) << 1)],
        )?;
    }
    Ok(())
}

fn char_prefix(term: &str, characters: usize) -> Option<&[u8]> {
    let mut count = 0usize;
    for (offset, _) in term.char_indices() {
        if count == characters {
            return Some(&term.as_bytes()[..offset]);
        }
        count += 1;
    }
    if count == characters {
        Some(term.as_bytes())
    } else {
        None
    }
}

fn check_integrity(pager: &mut Pager, table: &str, config: &Config) -> Result<()> {
    let index = load_index(pager, table, config)?;
    let malformed = || Error::Message("database disk image is malformed".to_owned());
    for row in shadow(pager, &format!("{table}_docsize"), "id, sz")? {
        let Some(Value::Integer(rowid)) = row.first() else {
            continue;
        };
        let Some(document) = index.documents.get(rowid) else {
            return Err(malformed());
        };
        let Some(bytes) = row.get(1).and_then(bytes_of) else {
            continue;
        };
        let lengths = decode_lengths(bytes);
        let actual: Vec<usize> = document.tokens.iter().map(Vec::len).collect();
        if lengths.len() > actual.len()
            || lengths
                .iter()
                .zip(&actual)
                .any(|(expected, actual)| expected != actual)
        {
            return Err(malformed());
        }
    }
    if !matches!(config.content, Content::Contentless) {
        for (rowid, values) in content_rows(pager, table, config)? {
            if let Some(document) = index.documents.get(&rowid)
                && index.indexed.contains(&rowid)
            {
                let expected = tokenize_document(&config.tokenizer, &values);
                if document.tokens != expected {
                    return Err(malformed());
                }
            }
        }
    }
    // The standard FTS5 records written to %_data must agree with the index.
    let structure_exists = shadow(pager, &format!("{table}_data"), "id")?
        .iter()
        .any(|row| row.first() == Some(&Value::Integer(10)));
    if !structure_exists {
        return Err(malformed());
    }
    let real = read_real_postings(pager, table, config.columns.len())?;
    for rowid in &index.indexed {
        let Some(document) = index.documents.get(rowid) else {
            return Err(malformed());
        };
        let actual = real.get(rowid);
        for (column, expected) in document.tokens.iter().enumerate() {
            let actual_column = actual.and_then(|tokens| tokens.get(column));
            let trimmed: Vec<&String> = actual_column
                .map(|tokens| tokens.iter().filter(|term| !term.is_empty()).collect())
                .unwrap_or_default();
            let expected: Vec<&String> = expected.iter().filter(|term| !term.is_empty()).collect();
            if trimmed != expected {
                return Err(malformed());
            }
        }
    }
    for (rowid, tokens) in &real {
        if !index.indexed.contains(rowid)
            && tokens
                .iter()
                .any(|column| column.iter().any(|term| !term.is_empty()))
        {
            return Err(malformed());
        }
    }
    Ok(())
}

fn rebuild(pager: &mut Pager, table: &str, config: &Config) -> Result<()> {
    if matches!(config.content, Content::Contentless) {
        return Err(Error::Message(
            "'rebuild' may not be used with a contentless fts5 table".to_owned(),
        ));
    }
    let documents = content_rows(pager, table, config)?;
    exec_sql(
        pager,
        &format!("DELETE FROM {}", quote(&format!("{table}_data"))),
        &[],
    )?;
    exec_sql(
        pager,
        &format!("DELETE FROM {}", quote(&format!("{table}_idx"))),
        &[],
    )?;
    exec_sql(
        pager,
        &format!("DELETE FROM {}", quote(&format!("{table}_docsize"))),
        &[],
    )?;
    for (rowid, values) in documents {
        let tokens = tokenize_document(&config.tokenizer, &values);
        write_index(pager, table, config, rowid, &tokens)?;
    }
    sync_real_index(pager, table, config)
}

/// Runs an FTS5 auxiliary function, either in an active MATCH context or,
/// when the first argument names an FTS5 table, outside MATCH.
pub(in crate::exec) fn auxiliary<H: SubqueryHooks>(
    name: &str,
    args: &[Expr],
    row_context: &RowContext<'_>,
    hooks: &mut H,
) -> Option<std::result::Result<Value, Error>> {
    let lower = name.to_ascii_lowercase();
    if !matches!(lower.as_str(), "bm25" | "highlight" | "snippet") {
        return None;
    }
    let count_ok = match lower.as_str() {
        "highlight" => args.is_empty() || args.len() == 4,
        "snippet" => args.is_empty() || args.len() == 6,
        _ => true,
    };
    if !count_ok {
        return Some(Err(Error::Message(format!(
            "wrong number of arguments to function {lower}()"
        ))));
    }
    let reference = match args.first() {
        Some(Expr::Column { name, .. }) => name.clone(),
        _ => String::new(),
    };
    let context = context_for(&reference);
    // Outside a MATCH, SQLite still evaluates auxiliary functions whose first
    // argument names an FTS5 table: bm25() returns 0.0, highlight() returns
    // the column text unchanged and snippet() fails with an out-of-memory
    // error. Calls whose first argument is not an FTS5 table are rejected.
    if context.is_none() && (reference.is_empty() || table_info_for(&reference).is_none()) {
        return Some(Err(Error::Message(format!(
            "unable to use function {lower} in the requested context"
        ))));
    }
    let context = context.as_deref();
    Some(match lower.as_str() {
        "bm25" => bm25_aux(context, args, row_context, hooks),
        "highlight" => highlight_aux(context, &reference, args, row_context, hooks, false),
        _ => highlight_aux(context, &reference, args, row_context, hooks, true),
    })
}

fn find_row<'a>(
    context: Option<&MatchContext>,
    reference: &str,
    row_context: &'a RowContext<'a>,
) -> Option<&'a eval::TableRow<'a>> {
    if let Some(context) = context {
        if let Some(row) = row_context
            .tables
            .iter()
            .find(|row| row.name.eq_ignore_ascii_case(&context.alias))
        {
            return Some(row);
        }
        if let Some(row) = row_context
            .tables
            .iter()
            .find(|row| row.name.eq_ignore_ascii_case(&context.table))
        {
            return Some(row);
        }
        if let Some(row) = row_context.tables.iter().find(|row| {
            row.columns
                .iter()
                .take(context.columns.len())
                .zip(context.columns.iter())
                .all(|(left, right)| left.eq_ignore_ascii_case(right))
        }) {
            return Some(row);
        }
    }
    row_context
        .tables
        .iter()
        .find(|row| row.name.eq_ignore_ascii_case(reference))
}

/// Evaluates an integer argument like SQLite's `sqlite3_value_int64`.
fn value_int(value: &Value) -> i64 {
    match value {
        Value::Integer(number) => *number,
        Value::Real(number) => *number as i64,
        Value::Text(text) => text.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// Evaluates a floating point argument like `sqlite3_value_double`.
fn value_double(value: &Value) -> f64 {
    match value {
        Value::Integer(number) => *number as f64,
        Value::Real(number) => *number,
        Value::Text(text) => text.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn bm25_aux<H: SubqueryHooks>(
    context: Option<&MatchContext>,
    args: &[Expr],
    row_context: &RowContext<'_>,
    hooks: &mut H,
) -> std::result::Result<Value, Error> {
    let mut weights = Vec::new();
    for arg in &args[1..] {
        weights.push(value_double(&eval::eval_with(arg, row_context, hooks)?));
    }
    let Some(context) = context else {
        return Ok(Value::Real(0.0));
    };
    let Some(row) = find_row(Some(context), "", row_context) else {
        return Ok(Value::Real(0.0));
    };
    let Some(rowid) = row.rowid else {
        return Ok(Value::Real(0.0));
    };
    let Some(document) = context.index.documents.get(&rowid) else {
        return Ok(Value::Real(0.0));
    };
    let Some(instances) = query::instances(&context.query, &context.columns, &document.tokens)
    else {
        return Ok(Value::Real(0.0));
    };
    Ok(Value::Real(bm25_document_score(
        &instances,
        document,
        &context.stats,
        context.total,
        context.average,
        &weights,
    )))
}

/// Returns the value of a column of the current row as text.
fn column_text(row: &eval::TableRow<'_>, column: usize) -> Option<Value> {
    row.values.get(column).cloned()
}

fn highlight_aux<H: SubqueryHooks>(
    context: Option<&MatchContext>,
    reference: &str,
    args: &[Expr],
    row_context: &RowContext<'_>,
    hooks: &mut H,
    snippet: bool,
) -> std::result::Result<Value, Error> {
    let column_arg = eval::eval_with(&args[1], row_context, hooks)?;
    let column = value_int(&column_arg).max(-1);
    let open_arg = eval::eval_with(&args[2], row_context, hooks)?;
    let close_arg = eval::eval_with(&args[3], row_context, hooks)?;
    let open = if open_arg.is_null() {
        String::new()
    } else {
        open_arg.to_cli_string()
    };
    let close = if close_arg.is_null() {
        String::new()
    } else {
        close_arg.to_cli_string()
    };
    let row = find_row(context, reference, row_context);
    let Some(row) = row else {
        return Ok(Value::Null);
    };
    let width = context.map_or_else(
        || row.columns.len().saturating_sub(2),
        |context| context.columns.len(),
    );
    if snippet {
        let ellipsis_arg = eval::eval_with(&args[4], row_context, hooks)?;
        let ellipsis = if ellipsis_arg.is_null() {
            String::new()
        } else {
            ellipsis_arg.to_cli_string()
        };
        let tokens_arg = eval::eval_with(&args[5], row_context, hooks)?;
        let token_limit = value_int(&tokens_arg).clamp(0, 64) as usize;
        if column < -1 || column >= width as i64 {
            return Err(Error::Message("column index out of range".to_owned()));
        }
        let Some(context) = context else {
            return Err(Error::Message("out of memory".to_owned()));
        };
        return snippet_aux(context, row, column, &open, &close, &ellipsis, token_limit);
    }
    if column < 0 || column >= width as i64 {
        return Ok(Value::Text(String::new()));
    }
    let Some(value) = column_text(row, column as usize) else {
        return Ok(Value::Null);
    };
    if value.is_null() {
        return Ok(Value::Null);
    }
    let text = value.to_cli_string();
    let Some(context) = context else {
        return Ok(Value::Text(text));
    };
    let Some(rowid) = row.rowid else {
        return Ok(Value::Text(text));
    };
    let tokens = context.tokenizer.tokenize(&text);
    let instances = row_instances(context, rowid);
    let ranges = coalesced_ranges(&instances, column as usize);
    let output = render_highlights(&text, &tokens, &ranges, -1, None, &open, &close, None);
    Ok(Value::Text(output))
}

fn row_instances(context: &MatchContext, rowid: i64) -> Vec<Instance> {
    let Some(document) = context.index.documents.get(&rowid) else {
        return Vec::new();
    };
    let mut instances =
        query::instances(&context.query, &context.columns, &document.tokens).unwrap_or_default();
    instances.sort_by_key(|instance| (instance.column, instance.start, instance.phrase));
    instances
}

fn coalesced_ranges(instances: &[Instance], column: usize) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for instance in instances {
        if instance.column != column {
            continue;
        }
        let start = instance.start;
        let end = instance.start + instance.size.saturating_sub(1);
        if let Some(last) = ranges.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
            continue;
        }
        ranges.push((start, end));
    }
    ranges
}

#[allow(clippy::too_many_arguments)]
fn render_highlights(
    text: &str,
    tokens: &[Token],
    ranges: &[(usize, usize)],
    range_start: i64,
    range_end: Option<i64>,
    open: &str,
    close: &str,
    ellipsis_tail: Option<&str>,
) -> String {
    let mut out = String::new();
    let mut open_flag = false;
    let mut copy_offset = 0usize;
    let mut range_index = 0usize;
    if range_start > 0 {
        while range_index < ranges.len() && (ranges[range_index].0 as i64) < range_start {
            range_index += 1;
        }
    }
    for (position, token) in tokens.iter().enumerate() {
        let position = position as i64;
        let token_start = token.start;
        let token_end = token.end;
        if let Some(end) = range_end
            && end >= 0
            && (position < range_start || position > end)
        {
            continue;
        }
        if range_start != 0 && position == range_start {
            copy_offset = token_start;
        }
        let (instance_start, instance_end) = ranges
            .get(range_index)
            .map_or((-1i64, -1i64), |(start, end)| (*start as i64, *end as i64));
        if open_flag
            && (position <= instance_start || instance_start < 0)
            && token_start > copy_offset
        {
            out.push_str(close);
            open_flag = false;
        }
        if position == instance_start && !open_flag {
            out.push_str(&text[copy_offset..token_start]);
            out.push_str(open);
            copy_offset = token_start;
            open_flag = true;
        }
        if position == instance_end {
            if !open_flag {
                out.push_str(open);
                open_flag = true;
            }
            out.push_str(&text[copy_offset..token_end]);
            copy_offset = token_end;
            range_index += 1;
        }
        if let Some(end) = range_end
            && end >= 0
            && position == end
        {
            let next_start = ranges
                .get(range_index)
                .map_or(-1i64, |(start, _)| *start as i64);
            if open_flag {
                if next_start >= 0 && position >= next_start {
                    out.push_str(&text[copy_offset..token_end]);
                    copy_offset = token_end;
                }
                out.push_str(close);
                open_flag = false;
            }
            out.push_str(&text[copy_offset..token_end]);
            copy_offset = token_end;
        }
    }
    if open_flag {
        out.push_str(close);
    }
    if let Some(ellipsis) = ellipsis_tail {
        out.push_str(ellipsis);
    } else {
        out.push_str(&text[copy_offset..]);
    }
    out
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn snippet_aux(
    context: &MatchContext,
    row: &eval::TableRow<'_>,
    column: i64,
    open: &str,
    close: &str,
    ellipsis: &str,
    token_limit: usize,
) -> std::result::Result<Value, Error> {
    let width = context.columns.len();
    let instances = row
        .rowid
        .map(|rowid| row_instances(context, rowid))
        .unwrap_or_default();
    let n_phrase = leaf_queries(&context.query).len();
    let mut best_column = if column >= 0 { column as usize } else { 0 };
    let mut best_start = 0usize;
    let mut best_score = 0usize;
    let mut best_column_size = 0usize;
    for candidate in 0..width {
        if column >= 0 && column as usize != candidate {
            continue;
        }
        let text = match row.values.get(candidate) {
            Some(Value::Null) | None => String::new(),
            Some(value) => value.to_cli_string(),
        };
        let column_tokens = context.tokenizer.tokenize(&text);
        let firsts = sentence_starts(&text, &column_tokens);
        let docsize = context
            .index
            .documents
            .get(&row.rowid.unwrap_or(0))
            .and_then(|document| document.tokens.get(candidate))
            .map_or(column_tokens.len(), Vec::len);
        for instance in &instances {
            if instance.column != candidate {
                continue;
            }
            if instance.start > docsize {
                return Err(Error::Message(
                    "database disk image is malformed".to_owned(),
                ));
            }
            let mut seen = vec![false; n_phrase];
            let (score, adjusted) = snippet_score(
                &instances,
                &mut seen,
                candidate,
                instance.start,
                token_limit,
                docsize,
            );
            if score > best_score {
                best_score = score;
                best_column = candidate;
                best_start = adjusted;
                best_column_size = docsize;
            }
            if !firsts.is_empty() && docsize > token_limit {
                let mut sentence = 0usize;
                while sentence + 1 < firsts.len() && firsts[sentence + 1] <= instance.start {
                    sentence += 1;
                }
                if firsts[sentence] < instance.start {
                    let mut seen = vec![false; n_phrase];
                    let (mut sentence_score, _) = snippet_score(
                        &instances,
                        &mut seen,
                        candidate,
                        firsts[sentence],
                        token_limit,
                        docsize,
                    );
                    sentence_score += if firsts[sentence] == 0 { 120 } else { 100 };
                    if sentence_score > best_score {
                        best_score = sentence_score;
                        best_column = candidate;
                        best_start = firsts[sentence];
                        best_column_size = docsize;
                    }
                }
            }
        }
    }
    let text = match row.values.get(best_column) {
        Some(Value::Null) | None => return Ok(Value::Null),
        Some(value) => value.to_cli_string(),
    };
    if best_column_size == 0 {
        best_column_size = context
            .index
            .documents
            .get(&row.rowid.unwrap_or(0))
            .and_then(|document| document.tokens.get(best_column))
            .map_or(0, Vec::len);
    }
    let tokens = context.tokenizer.tokenize(&text);
    let ranges = coalesced_ranges(&instances, best_column);
    let range_end = best_start as i64 + token_limit as i64 - 1;
    let output = render_highlights(
        &text,
        &tokens,
        &ranges,
        best_start as i64,
        if range_end >= 0 {
            Some(range_end)
        } else {
            Some(-1)
        },
        open,
        close,
        if range_end >= best_column_size as i64 - 1 {
            None
        } else {
            Some(ellipsis)
        },
    );
    let mut result = String::new();
    if best_start > 0 {
        result.push_str(ellipsis);
    }
    result.push_str(&output);
    Ok(Value::Text(result))
}

fn sentence_starts(text: &str, tokens: &[Token]) -> Vec<usize> {
    let mut firsts = Vec::new();
    let bytes = text.as_bytes();
    for (position, token) in tokens.iter().enumerate() {
        if position == 0 {
            firsts.push(0);
            continue;
        }
        let mut index = token.start as isize - 1;
        let mut c = 0u8;
        while index >= 0 {
            c = bytes[index as usize];
            if c != b' ' && c != b'\t' && c != b'\n' && c != b'\r' {
                break;
            }
            index -= 1;
        }
        if index != token.start as isize - 1 && (c == b'.' || c == b':') {
            firsts.push(position);
        }
    }
    firsts
}

fn snippet_score(
    instances: &[Instance],
    seen: &mut [bool],
    column: usize,
    start: usize,
    token_limit: usize,
    docsize: usize,
) -> (usize, usize) {
    let end = start + token_limit;
    let mut score = 0usize;
    let mut first = -1i64;
    let mut last = 0i64;
    for instance in instances {
        if instance.column == column && instance.start >= start && instance.start < end {
            score += if seen[instance.phrase] { 1 } else { 1000 };
            seen[instance.phrase] = true;
            if first < 0 {
                first = instance.start as i64;
            }
            last = (instance.start + instance.size) as i64;
        }
    }
    let mut adjusted = first - (token_limit as i64 - (last - first)) / 2;
    if adjusted + token_limit as i64 > docsize as i64 {
        adjusted = docsize as i64 - token_limit as i64;
    }
    if adjusted < 0 {
        adjusted = 0;
    }
    (score, adjusted as usize)
}

/// The `fts5vocab` module.
pub struct Fts5Vocab;

/// The kind of vocabulary table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VocabMode {
    Row,
    Col,
    Instance,
}

fn vocab_mode(args: &[Value]) -> Result<VocabMode> {
    if args.len() != 2 {
        return Err(Error::Message(
            "wrong number of vtable arguments".to_owned(),
        ));
    }
    let mode = args
        .get(1)
        .and_then(text_of)
        .map(dequote)
        .unwrap_or_default();
    match mode.to_ascii_lowercase().as_str() {
        "row" => Ok(VocabMode::Row),
        "col" => Ok(VocabMode::Col),
        "instance" => Ok(VocabMode::Instance),
        _ => Err(Error::Message(format!(
            "fts5vocab: unknown table type: '{}'",
            mode.replace('\'', "''")
        ))),
    }
}

fn vocab_schema(mode: VocabMode) -> TableSchema {
    let mut columns = vec![Column::new("term", "")];
    match mode {
        VocabMode::Row => {
            columns.push(Column::new("doc", ""));
            columns.push(Column::new("cnt", ""));
        }
        VocabMode::Col => {
            columns.push(Column::new("col", ""));
            columns.push(Column::new("doc", ""));
            columns.push(Column::new("cnt", ""));
        }
        VocabMode::Instance => {
            columns.push(Column::new("doc", ""));
            columns.push(Column::new("col", ""));
            columns.push(Column::new("offset", ""));
        }
    }
    TableSchema::new(columns)
}

/// One `fts5vocab` connection.
pub struct Fts5VocabTable {
    target: String,
    mode: VocabMode,
    schema: TableSchema,
    rows: Vec<Vec<Value>>,
}

/// Cursor over vocabulary rows.
pub struct Fts5VocabCursor {
    rows: Vec<Vec<Value>>,
    position: usize,
}

impl Fts5VocabTable {
    fn reload(&mut self, pager: &mut Pager) -> Result<()> {
        let vtab = super::virtual_target(pager, None, &self.target)?
            .ok_or_else(|| Error::Message(format!("no such fts5 table: main.{}", self.target)))?;
        if !vtab.module.eq_ignore_ascii_case("fts5") {
            return Err(Error::Message(format!(
                "no such fts5 table: main.{}",
                self.target
            )));
        }
        let config = Config::parse(&vtab.args)?;
        let index = load_index(pager, &vtab.table, &config)?;
        self.rows = vocab_rows(&index, self.mode, &config.columns);
        Ok(())
    }
}

impl Module for Fts5Vocab {
    fn name(&self) -> &'static str {
        "fts5vocab"
    }

    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        let mode = vocab_mode(args)?;
        Ok(Box::new(Fts5VocabTable {
            target: args
                .first()
                .and_then(text_of)
                .map(dequote)
                .unwrap_or_default(),
            mode,
            schema: vocab_schema(mode),
            rows: Vec::new(),
        }))
    }

    fn connect_named(
        &self,
        pager: &mut Pager,
        _table: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        let mode = vocab_mode(args)?;
        let target = args
            .first()
            .and_then(text_of)
            .map(dequote)
            .unwrap_or_default();
        let mut table = Fts5VocabTable {
            target,
            mode,
            schema: vocab_schema(mode),
            rows: Vec::new(),
        };
        table.reload(pager)?;
        Ok(Box::new(table))
    }

    fn create_named(
        &self,
        _pager: &mut Pager,
        _table: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        let mode = vocab_mode(args)?;
        Ok(Box::new(Fts5VocabTable {
            target: args
                .first()
                .and_then(text_of)
                .map(dequote)
                .unwrap_or_default(),
            mode,
            schema: vocab_schema(mode),
            rows: Vec::new(),
        }))
    }

    fn schema_named(&self, _table: &str, args: &[Value]) -> Result<TableSchema> {
        Ok(vocab_schema(vocab_mode(args)?))
    }

    fn initialize_shadow_tables(
        &self,
        pager: &mut Pager,
        _table: &str,
        args: &[Value],
    ) -> Result<()> {
        let _mode = vocab_mode(args)?;
        let target = args
            .first()
            .and_then(text_of)
            .map(dequote)
            .unwrap_or_default();
        let vtab = super::virtual_target(pager, None, &target)?
            .ok_or_else(|| Error::Message(format!("no such fts5 table: main.{target}")))?;
        if !vtab.module.eq_ignore_ascii_case("fts5") {
            return Err(Error::Message(format!("no such fts5 table: main.{target}")));
        }
        let _config = Config::parse(&vtab.args)?;
        Ok(())
    }
}

#[allow(clippy::too_many_lines)]
fn vocab_rows(index: &Index, mode: VocabMode, column_names: &[String]) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    let mut terms: BTreeMap<String, BTreeMap<usize, BTreeMap<i64, Vec<usize>>>> = BTreeMap::new();
    for (rowid, document) in &index.documents {
        if !index.indexed.contains(rowid) {
            continue;
        }
        for (column, tokens) in document.tokens.iter().enumerate() {
            for (position, term) in tokens.iter().enumerate() {
                if term.is_empty() {
                    continue;
                }
                terms
                    .entry(term.clone())
                    .or_default()
                    .entry(column)
                    .or_default()
                    .entry(*rowid)
                    .or_default()
                    .push(position);
            }
        }
    }
    for (term, columns) in terms {
        match mode {
            VocabMode::Row => {
                let mut documents: BTreeMap<i64, usize> = BTreeMap::new();
                for postings in columns.values() {
                    for (rowid, positions) in postings {
                        *documents.entry(*rowid).or_default() += positions.len();
                    }
                }
                let count: usize = documents.values().sum();
                rows.push(vec![
                    Value::Text(term),
                    Value::Integer(documents.len() as i64),
                    Value::Integer(count as i64),
                ]);
            }
            VocabMode::Col => {
                for (column, postings) in &columns {
                    let count: usize = postings.values().map(Vec::len).sum();
                    rows.push(vec![
                        Value::Text(term.clone()),
                        Value::Text(
                            column_names
                                .get(*column)
                                .cloned()
                                .unwrap_or_else(|| column.to_string()),
                        ),
                        Value::Integer(postings.len() as i64),
                        Value::Integer(count as i64),
                    ]);
                }
            }
            VocabMode::Instance => {
                let mut entries: Vec<(i64, usize, usize)> = Vec::new();
                for (column, postings) in &columns {
                    for (rowid, positions) in postings {
                        for position in positions {
                            entries.push((*rowid, *column, *position));
                        }
                    }
                }
                entries.sort_unstable();
                for (rowid, column, position) in entries {
                    rows.push(vec![
                        Value::Text(term.clone()),
                        Value::Integer(rowid),
                        Value::Text(
                            column_names
                                .get(column)
                                .cloned()
                                .unwrap_or_else(|| column.to_string()),
                        ),
                        Value::Integer(position as i64),
                    ]);
                }
            }
        }
    }
    rows
}

impl Table for Fts5VocabTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn refresh(&mut self, pager: &mut Pager) -> Result<()> {
        self.reload(pager)
    }

    fn best_index(
        &mut self,
        _constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        Ok(IndexInfo {
            estimated_rows: self.rows.len() as i64,
            estimated_cost: self.rows.len() as f64,
            ..IndexInfo::default()
        })
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(Fts5VocabCursor {
            rows: self.rows.clone(),
            position: 0,
        }))
    }
}

impl Cursor for Fts5VocabCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, _args: &[Value]) -> Result<()> {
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
        Ok(self
            .rows
            .get(self.position)
            .and_then(|row| row.get(column))
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.position as i64 + 1)
    }
}
