//! Recursive-descent SQL parser.

use std::collections::HashMap;

use crate::{
    error::{Error, Result},
    sql::{
        ast::{
            AlterTable, AlterTableAction, Assignment, Attach, AutoIndex, BinaryOp,
            CheckConstraint, ColumnDef,
            Compound, CompoundOp, ConflictAction, CreateIndex, CreateTable, CreateTableAs,
            CreateTrigger, CreateView, CreateVirtualTable, Cte, Delete, Detach, DropIndex,
            DropTable, DropTrigger, DropView, Expr, ForeignKey, ForeignKeyAction, FrameBound,
            FrameExclude, FrameSpec, FrameUnits, GeneratedColumn, GeneratedKind, IndexChoice,
            IndexOrigin, IndexTerm, IndexedColumn, Insert, InsertSource, JoinConstraint, JoinKind,
            Literal, NullsOrder, OrderTerm, ParameterKind, ParameterRef, Pragma, PragmaValue,
            Query, RaiseAction, Select, SelectItem, Statement, TableDef, TableRef, TableSource,
            TransactionMode, TriggerEvent, TriggerTiming, UnaryOp, Update, Upsert, UpsertAction,
            UpsertTarget, Vacuum, Values, WindowDef, WindowSpec, With,
        },
        lexer::{self, Keyword, ParameterToken, Punct, Token, TokenKind},
    },
};

/// SQLite's default compile-time limits (`PRAGMA compile_options` of the
/// reference build).
const MAX_SQL_LENGTH: usize = 1_000_000_000;
const MAX_EXPR_DEPTH: usize = 1000;
const MAX_COMPOUND_SELECT: usize = 500;
const MAX_COLUMN: usize = 2000;
const MAX_SRCLIST: usize = 200;
const MAX_FUNCTION_ARG: usize = 1000;
/// Recursion budget for the recursive-descent parser, standing in for
/// SQLite's bounded LALR stack (`SQLITE_MAX_PARSER_DEPTH`).
const MAX_PARSER_DEPTH: usize = 1200;
/// Nested expression-subquery limit. SQLite's expression-height accounting
/// is cumulative across nested SELECTs, so it rejects at 44 levels.
const MAX_SELECT_NESTING: usize = 43;
/// Nested FROM/CTE subquery limit (the reference parser's stack runs out at
/// these points).
const MAX_SUBQUERY_NESTING: usize = 498;
const MAX_FROM_SUBQUERY_NESTING: usize = 415;
/// Nested function calls before the reference parser reports "Recursion limit".
const MAX_FUNCTION_NESTING: usize = 831;
/// Nested CASE expressions before the reference parser reports "Recursion limit".
const MAX_CASE_NESTING: usize = 498;
/// Longest run of redundant parentheses the reference parser accepts before
/// its LALR stack overflows (`SQLITE_MAX_PARSER_DEPTH` 2500).
const MAX_PAREN_RUN: usize = 2493;
/// Stack size of the parser thread used for deep token streams.
const PARSER_STACK_SIZE: usize = 128 * 1024 * 1024;
/// Token count above which parsing runs on the large parser stack.
const PARSER_STACK_THRESHOLD: usize = 128;

/// Rejects SQL longer than SQLite's `SQLITE_MAX_SQL_LENGTH`.
fn check_sql_length(sql: &str) -> Result<()> {
    check_sql_length_bytes(sql.len())
}

/// Checks a byte length against `SQLITE_MAX_SQL_LENGTH`.
fn check_sql_length_bytes(length: usize) -> Result<()> {
    if length > MAX_SQL_LENGTH {
        return Err(Error::Message("statement too long".to_owned()));
    }
    Ok(())
}

/// Runs the parser on a large-stack helper thread for deep token streams, so
/// the recursive descent reaches the explicit SQLite limits instead of
/// overflowing the caller's stack.
fn parse_with_stack<T: Send>(
    needs_big_stack: bool,
    parse: impl FnOnce() -> Result<T> + Send,
) -> Result<T> {
    if !needs_big_stack {
        return parse();
    }
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .stack_size(PARSER_STACK_SIZE)
            .spawn_scoped(scope, parse)
            .map_err(|_| Error::Message("out of memory".to_owned()))?;
        handle
            .join()
            .map_err(|_| Error::Message("parser thread panicked".to_owned()))?
    })
}

/// Whether a statement with this many tokens needs the large parser stack.
fn needs_big_stack(token_count: usize) -> bool {
    token_count > PARSER_STACK_THRESHOLD
}

/// Parses a single SQL statement.
pub fn parse_statement(sql: &str) -> Result<Statement> {
    check_sql_length(sql)?;
    let tokens = lexer::tokenize(sql)?;
    parse_with_stack(needs_big_stack(tokens.len()), || {
        Parser::new(tokens, sql).parse_statement()
    })
}

/// Parses every statement in the input.
///
/// The stored schema text of created objects is the statement's own slice,
/// not the whole input.
pub fn parse_statements(sql: &str) -> Result<Vec<Statement>> {
    let mut statements = Statements::new(sql)?;
    let mut out = Vec::new();
    while let Some(statement) = statements.next_statement()? {
        out.push(statement);
    }
    Ok(out)
}

/// Parses statements one at a time, so callers can execute as they go.
pub struct Statements<'a> {
    parser: Parser<'a>,
}

impl<'a> Statements<'a> {
    /// Starts parsing `sql`.
    pub fn new(sql: &'a str) -> Result<Self> {
        check_sql_length(sql)?;
        Ok(Self {
            parser: Parser::new(lexer::tokenize(sql)?, sql),
        })
    }

    /// Returns the next statement, or `None` at the end.
    pub fn next_statement(&mut self) -> Result<Option<Statement>> {
        while self.parser.eat_punct(Punct::Semicolon) {}
        if matches!(self.parser.peek(), TokenKind::Eof) {
            return Ok(None);
        }
        self.parser.reset_parameters();
        let start = self.parser.start();
        let deep = self.parser.current_statement_is_deep();
        let mut statement = parse_with_stack(deep, || self.parser.parse_one_statement())?;
        let end = self.parser.start();
        let text = self.parser.input.get(start..end).unwrap_or("").trim();
        match &mut statement {
            Statement::CreateTable(create) => {
                create.sql = stored_sql(text, &create.name, create.schema.as_deref());
            }
            Statement::CreateIndex(create) => {
                create.sql = stored_sql(text, &create.name, create.schema.as_deref());
            }
            Statement::CreateView(create) => {
                create.sql = stored_sql(text, &create.name, create.schema.as_deref());
            }
            Statement::CreateTrigger(create) => {
                create.sql = stored_sql(text, &create.name, create.schema.as_deref());
            }
            Statement::CreateVirtualTable(create) => {
                create.sql = stored_sql(text, &create.name, create.schema.as_deref());
            }
            _ => {}
        }
        Ok(Some(statement))
    }
}

/// Parses the column list of a `CREATE TABLE` statement.
pub fn parse_table_def(sql: &str) -> Result<TableDef> {
    check_sql_length(sql)?;
    let tokens = lexer::tokenize(sql)?;
    let deep = needs_big_stack(tokens.len());
    parse_with_stack(deep, || {
        match Parser::new(tokens, sql).parse_create_table()? {
            CreateTableParsed::Table(_, _, def, _, _) => Ok(def),
            CreateTableParsed::As(_) => Err(Error::Unsupported("CREATE TABLE AS")),
        }
    })
}

/// Parses a `CREATE INDEX` statement from stored schema SQL.
pub fn parse_index_def(sql: &str) -> Result<CreateIndex> {
    check_sql_length(sql)?;
    let tokens = lexer::tokenize(sql)?;
    let deep = needs_big_stack(tokens.len());
    parse_with_stack(deep, || Parser::new(tokens, sql).parse_create_index())
}

/// Parses a `CREATE VIEW` statement from stored schema SQL.
pub fn parse_view_def(sql: &str) -> Result<CreateView> {
    check_sql_length(sql)?;
    let tokens = lexer::tokenize(sql)?;
    let deep = needs_big_stack(tokens.len());
    parse_with_stack(deep, || Parser::new(tokens, sql).parse_create_view())
}

/// Parses a `CREATE TRIGGER` statement from stored schema SQL.
pub fn parse_trigger_def(sql: &str) -> Result<CreateTrigger> {
    check_sql_length(sql)?;
    let tokens = lexer::tokenize(sql)?;
    let deep = needs_big_stack(tokens.len());
    parse_with_stack(deep, || Parser::new(tokens, sql).parse_create_trigger())
}

/// Whether a schema qualifier names the TEMP database.
fn is_temp_schema(schema: Option<&str>) -> bool {
    schema.is_some_and(|schema| schema.eq_ignore_ascii_case("temp"))
}

/// Resolves the schema of a `CREATE TEMP` object.
///
/// `TEMP` without a qualifier means the temp database, a `temp.` qualifier
/// is redundant and accepted, and any other qualifier is an error, exactly as
/// SQLite words it.
fn temporary_schema(schema: Option<String>, temporary: bool, kind: &str) -> Result<Option<String>> {
    if !temporary {
        return Ok(schema);
    }
    match schema {
        None => Ok(Some("temp".to_owned())),
        Some(schema) if schema.eq_ignore_ascii_case("temp") => Ok(Some(schema)),
        Some(_) => Err(Error::Message(format!(
            "temporary {kind} name must be unqualified"
        ))),
    }
}

/// The SQL stored in the schema for an object, with the TEMP keyword and any
/// schema qualifier on the object's own name removed like SQLite does.
fn stored_sql(text: &str, name: &str, schema: Option<&str>) -> String {
    let mut text = text.to_owned();
    if is_temp_schema(schema) {
        text = strip_temp_keyword(&text);
    }
    if let Some(schema) = schema {
        text = strip_object_schema(&text, schema, name);
    }
    text
}

/// Drops the TEMP/TEMPORARY keyword right after CREATE.
fn strip_temp_keyword(sql: &str) -> String {
    let mut text = sql.to_owned();
    let lower = text.to_ascii_lowercase();
    if let Some(create) = lower.find("create") {
        let after_create = create + "create".len();
        let rest = text[after_create..].trim_start();
        let skipped = text[after_create..].len() - rest.len();
        for keyword in ["temporary", "temp"] {
            if rest.len() >= keyword.len()
                && rest[..keyword.len()].eq_ignore_ascii_case(keyword)
                && rest[keyword.len()..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
            {
                let start = after_create + skipped;
                let mut end = start + keyword.len();
                while text[end..].starts_with(char::is_whitespace) {
                    end += text[end..].chars().next().map_or(0, char::len_utf8);
                }
                text.replace_range(start..end, "");
                break;
            }
        }
    }
    text
}

/// Drops `schema.` from the object name in a CREATE statement.
///
/// The first `schema.name` token pair is the object's own name: for a trigger
/// this is the trigger name, leaving `ON schema.table` and view bodies alone.
fn strip_object_schema(sql: &str, schema: &str, name: &str) -> String {
    fn token_matches(kind: &TokenKind, expected: &str) -> bool {
        match kind {
            TokenKind::Ident(text) => text.eq_ignore_ascii_case(expected),
            TokenKind::Keyword(keyword) => keyword
                .identifier_text()
                .is_some_and(|text| text.eq_ignore_ascii_case(expected)),
            _ => false,
        }
    }
    let Ok(tokens) = lexer::tokenize(sql) else {
        return sql.to_owned();
    };
    for index in 1..tokens.len().saturating_sub(1) {
        if matches!(tokens[index].kind, TokenKind::Punct(Punct::Dot))
            && token_matches(&tokens[index - 1].kind, schema)
            && token_matches(&tokens[index + 1].kind, name)
        {
            let mut text = sql.to_owned();
            text.replace_range(tokens[index - 1].start..tokens[index + 1].start, "");
            return text;
        }
    }
    sql.to_owned()
}

struct Parser<'a> {
    tokens: Vec<Token>,
    pos: usize,
    input: &'a str,
    /// Whether the statement being parsed is a trigger body, where `RAISE`
    /// is legal.
    in_trigger: bool,
    /// Whether an INSERT is being parsed, where `RETURNING` must not be
    /// mistaken for a SELECT item alias.
    in_insert: bool,
    /// Highest parameter index seen so far in the current statement.
    max_param: u32,
    /// Named parameters of the current statement, keyed by sigil and name.
    named_params: HashMap<String, u32>,
    /// Current recursion depth of the parser.
    stack_depth: usize,
    /// Nesting depth of expression subqueries being parsed.
    select_depth: usize,
    /// Nesting depth of FROM/CTE and other non-expression subqueries.
    subquery_depth: usize,
    /// Nesting depth of subqueries in FROM clauses.
    from_depth: usize,
    /// Nesting depth of function calls being parsed.
    function_depth: usize,
    /// Nesting depth of CASE expressions being parsed.
    case_depth: usize,
}

/// A column declaration while the column list is being classified.
#[allow(clippy::struct_excessive_bools)]
struct PendingColumn {
    name: String,
    integer_type: bool,
    column_pk: bool,
    /// Whether the column-level `PRIMARY KEY` was written `DESC`.
    pk_descending: bool,
    column_unique: bool,
    collation: Option<String>,
    type_name: Option<String>,
    generated: Option<GeneratedColumn>,
}

/// An indexed column inside a table-level `PRIMARY KEY` or `UNIQUE`.
struct PendingIndexedColumn {
    name: String,
    collation: Option<String>,
    descending: bool,
}

/// A table-level constraint while the column list is being classified.
struct PendingConstraint {
    origin: IndexOrigin,
    columns: Vec<PendingIndexedColumn>,
}

/// A foreign key while the column list is being classified, before its
/// child column names are resolved to indexes.
struct PendingForeignKey {
    columns: Vec<String>,
    parent_table: String,
    parent_columns: Vec<String>,
    on_delete: ForeignKeyAction,
    on_update: ForeignKeyAction,
    match_type: Option<String>,
    deferrable: bool,
    initially_deferred: bool,
}

/// What follows `IN`: a value list or a subquery.
#[allow(clippy::large_enum_variant)]
enum InTarget {
    List(Vec<Expr>),
    Subquery(Query),
}

/// The result of parsing a `CREATE TABLE`: a column list or a query body.
enum CreateTableParsed {
    Table(Option<String>, String, TableDef, bool, bool),
    As(CreateTableAs),
}

impl<'a> Parser<'a> {
    fn new(tokens: Vec<Token>, input: &'a str) -> Self {
        Self {
            tokens,
            pos: 0,
            input,
            in_trigger: false,
            in_insert: false,
            max_param: 0,
            named_params: HashMap::new(),
            stack_depth: 0,
            select_depth: 0,
            subquery_depth: 0,
            from_depth: 0,
            function_depth: 0,
            case_depth: 0,
        }
    }

    /// Whether the statement starting at the current token exceeds the
    /// parser-stack threshold (tokens up to the next semicolon).
    fn current_statement_is_deep(&self) -> bool {
        let count = self.tokens[self.pos..]
            .iter()
            .take_while(|token| !matches!(token.kind, TokenKind::Punct(Punct::Semicolon)))
            .count();
        needs_big_stack(count)
    }

    /// Restarts parameter numbering for a new statement.
    fn reset_parameters(&mut self) {
        self.max_param = 0;
        self.named_params.clear();
    }

    fn peek(&self) -> &TokenKind {
        &self.tokens[self.pos].kind
    }

    fn peek_at(&self, offset: usize) -> &TokenKind {
        let index = (self.pos + offset).min(self.tokens.len() - 1);
        &self.tokens[index].kind
    }

    /// Whether the token just consumed by `advance` was written as a quoted
    /// identifier.
    ///
    /// The lexer keeps the unquoted text of `"x"`, `` `x` `` and `[x]` in the
    /// same token as a bare word, so the source text distinguishes keywords
    /// like `CURRENT_DATE` from quoted column names with the same spelling.
    fn consumed_token_is_quoted(&self) -> bool {
        self.pos
            .checked_sub(1)
            .and_then(|index| self.tokens.get(index))
            .and_then(|token| self.input.as_bytes().get(token.start))
            .is_some_and(|byte| matches!(byte, b'"' | b'`' | b'['))
    }

    fn start(&self) -> usize {
        self.tokens[self.pos].start
    }

    fn advance(&mut self) -> TokenKind {
        // Tokens are only read forwards, so move the kind out instead of
        // cloning its owned strings; consumed tokens keep their offsets.
        let kind = std::mem::replace(&mut self.tokens[self.pos].kind, TokenKind::Eof);
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        kind
    }

    fn eat_punct(&mut self, punct: Punct) -> bool {
        if matches!(self.peek(), TokenKind::Punct(p) if *p == punct) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn eat_keyword(&mut self, keyword: Keyword) -> bool {
        if self.peek_is_keyword(keyword) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn peek_is_keyword(&self, keyword: Keyword) -> bool {
        matches!(self.peek(), TokenKind::Keyword(k) if *k == keyword)
    }

    /// Whether the next token is the bare word `word`, case-insensitively.
    fn peek_is_word(&self, word: &str) -> bool {
        matches!(self.peek(), TokenKind::Ident(name) if name.eq_ignore_ascii_case(word))
    }

    /// Whether the cursor starts a `WINDOW name AS (...)` clause, which must
    /// not be mistaken for an alias named `window`.
    /// Whether the current token is a non-reserved keyword that may follow a
    /// table reference as its alias. Join-introducing keywords are excluded:
    /// they start the next table of a join, not an alias.
    fn peek_is_alias_keyword(&self) -> bool {
        match self.peek() {
            TokenKind::Keyword(keyword) => {
                !matches!(
                    keyword,
                    Keyword::Left
                        | Keyword::Right
                        | Keyword::Full
                        | Keyword::Inner
                        | Keyword::Cross
                        | Keyword::Natural
                ) && keyword.identifier_text().is_some()
            }
            _ => false,
        }
    }

    fn peek_is_window_clause(&self) -> bool {
        self.peek_is_word("window")
            && matches!(self.peek_at(1), TokenKind::Ident(_))
            && self.peek_at_is_keyword(2, Keyword::As)
    }

    fn peek_at_is_word(&self, offset: usize, word: &str) -> bool {
        matches!(self.peek_at(offset), TokenKind::Ident(name) if name.eq_ignore_ascii_case(word))
    }

    fn eat_word(&mut self, word: &str) -> bool {
        if self.peek_is_word(word) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.eat_word(word) {
            Ok(())
        } else {
            self.syntax_near(&self.peek().clone())
        }
    }

    fn peek_at_is_keyword(&self, offset: usize, keyword: Keyword) -> bool {
        matches!(self.peek_at(offset), TokenKind::Keyword(k) if *k == keyword)
    }

    fn expect_keyword(&mut self, keyword: Keyword) -> Result<()> {
        if self.eat_keyword(keyword) {
            Ok(())
        } else {
            self.syntax_near(&self.peek().clone())
        }
    }

    fn expect_punct(&mut self, punct: Punct) -> Result<()> {
        if self.eat_punct(punct) {
            Ok(())
        } else {
            self.syntax_near(&self.peek().clone())
        }
    }

    fn ident(&mut self) -> Result<String> {
        let index = self.pos;
        match self.advance() {
            TokenKind::Ident(name) => {
                if is_reserved_isnull(&name) {
                    self.syntax(format!("near \"{name}\": syntax error"))
                } else {
                    Ok(name)
                }
            }
            // SQLite's `nm` nonterminal accepts its non-reserved keywords as
            // identifiers anywhere a name is expected.
            TokenKind::Keyword(keyword) => match keyword.identifier_text() {
                Some(name) => Ok(name.to_owned()),
                None => self.syntax_near_at(index, &TokenKind::Keyword(keyword)),
            },
            // SQLite accepts a single-quoted string as an identifier in
            // schema SQL (its own shadow tables are stored that way).
            TokenKind::String(name) => Ok(name),
            other => self.syntax_near_at(index, &other),
        }
    }

    /// Parses a schema name in `ATTACH`/`DETACH`, where `temp` is a keyword.
    fn schema_name(&mut self) -> Result<String> {
        if self.eat_keyword(Keyword::Temp) {
            return Ok("temp".to_owned());
        }
        self.ident()
    }

    /// Parses one part of a dotted name.
    ///
    /// `temp` is a keyword but is also the reserved name of the TEMP
    /// database, so it is accepted as a qualifier (`temp.t`).
    fn name_part(&mut self) -> Result<String> {
        if self.peek_is_keyword(Keyword::Temp)
            && matches!(self.peek_at(1), TokenKind::Punct(Punct::Dot))
        {
            self.advance();
            return Ok("temp".to_owned());
        }
        self.ident()
    }

    /// Parses a table name in a CREATE TABLE statement.
    ///
    /// SQLite stores shadow tables with their names in single quotes, e.g.
    /// `CREATE TABLE 't_data'(...)`, so a string token is accepted here as
    /// the table name.
    fn create_table_name_part(&mut self) -> Result<String> {
        if let TokenKind::String(name) = self.peek().clone() {
            self.advance();
            return Ok(name);
        }
        self.name_part()
    }

    fn create_table_qualified_name(&mut self) -> Result<(Option<String>, String)> {
        let mut parts = vec![self.create_table_name_part()?];
        while self.eat_punct(Punct::Dot) {
            parts.push(self.create_table_name_part()?);
        }
        let name = parts.pop().expect("qualified_name starts with one part");
        let schema = parts.pop();
        Ok((schema, name))
    }

    /// Parses a possibly dotted name, returning `(schema, name)`.
    ///
    /// SQLite keeps at most the last two parts: `a.b.c` is `b.c` in schema
    /// `a`'s sense of a table named `c` qualified by `b`.
    fn qualified_name(&mut self) -> Result<(Option<String>, String)> {
        let mut parts = vec![self.name_part()?];
        while self.eat_punct(Punct::Dot) {
            parts.push(self.name_part()?);
        }
        let name = parts.pop().expect("qualified_name starts with one part");
        let schema = parts.pop();
        Ok((schema, name))
    }

    fn syntax<T>(&self, message: impl Into<String>) -> Result<T> {
        Err(Error::Syntax {
            message: message.into(),
            offset: self.start(),
        })
    }

    /// SQLite's token-level error vocabulary: `near "X": syntax error`, or
    /// `incomplete input` at the end of the statement.
    fn syntax_near<T>(&self, kind: &TokenKind) -> Result<T> {
        self.syntax_near_at(self.pos, kind)
    }

    /// Like [`Self::syntax_near`] for a token just consumed from `self.pos - 1`.
    fn syntax_near_consumed<T>(&self, kind: &TokenKind) -> Result<T> {
        self.syntax_near_at(self.pos.saturating_sub(1), kind)
    }

    /// Reports a syntax error at a specific token index.
    ///
    /// The reported offset is the end of the offending token so callers that
    /// resolve it against the source text (including repeated tokens such as
    /// two `SELECT`s) land on the right one.
    fn syntax_near_at<T>(&self, index: usize, kind: &TokenKind) -> Result<T> {
        match kind {
            TokenKind::Eof => self.syntax("incomplete input"),
            other => {
                let text = if matches!(other, TokenKind::Real(_)) {
                    self.tokens
                        .get(index)
                        .and_then(|token| self.input.get(token.start..token.end))
                        .unwrap_or_default()
                        .to_owned()
                } else {
                    near_token_text(other)
                };
                let offset = self
                    .tokens
                    .get(index)
                    .map_or_else(|| self.start(), |token| token.end);
                Err(Error::Syntax {
                    message: format!("near \"{text}\": syntax error"),
                    offset,
                })
            }
        }
    }

    fn parse_one_statement(&mut self) -> Result<Statement> {
        if self.peek_is_keyword(Keyword::With) {
            self.advance();
            let with = self.parse_with()?;
            return self.parse_after_with(with);
        }
        self.parse_statement_start()
    }

    /// Parses the statement that follows an already-consumed `WITH`.
    fn parse_after_with(&mut self, with: With) -> Result<Statement> {
        if self.peek_is_keyword(Keyword::Select) || self.peek_is_keyword(Keyword::Values) {
            return self.parse_select_statement_with(Some(with));
        }
        if self.eat_keyword(Keyword::Insert) {
            let mut insert = self.parse_insert()?;
            insert.with = Some(with);
            return Ok(Statement::Insert(insert));
        }
        if self.peek_is_word("replace") && self.peek_at_is_keyword(1, Keyword::Into) {
            self.advance();
            let mut insert = self.parse_replace()?;
            insert.with = Some(with);
            return Ok(Statement::Insert(insert));
        }
        if self.eat_keyword(Keyword::Update) {
            let mut update = self.parse_update()?;
            update.with = Some(with);
            return Ok(Statement::Update(update));
        }
        if self.eat_keyword(Keyword::Delete) {
            let mut delete = self.parse_delete()?;
            delete.with = Some(with);
            return Ok(Statement::Delete(delete));
        }
        self.syntax_near(&self.peek().clone())
    }

    #[allow(clippy::too_many_lines)]
    fn parse_statement_start(&mut self) -> Result<Statement> {
        if self.peek_is_keyword(Keyword::Select) {
            return self.parse_select_statement();
        }
        if self.peek_is_keyword(Keyword::Values) {
            let rows = self.parse_values_rows()?;
            if self.compound_op_name().is_some() {
                return self.parse_compound_statement(None, Select::values(rows));
            }
            return Ok(Statement::Values(Values { rows }));
        }
        if self.eat_keyword(Keyword::Insert) {
            return Ok(Statement::Insert(self.parse_insert()?));
        }
        if self.peek_is_word("replace") && self.peek_at_is_keyword(1, Keyword::Into) {
            self.advance();
            return Ok(Statement::Insert(self.parse_replace()?));
        }
        if self.peek_is_word("explain") {
            self.advance();
            let query_plan = if self.peek_is_word("query") && self.peek_at_is_word(1, "plan") {
                self.advance();
                self.advance();
                true
            } else {
                false
            };
            let statement = Box::new(self.parse_one_statement()?);
            return Ok(Statement::Explain {
                query_plan,
                statement,
            });
        }
        if self.peek_is_word("analyze") {
            self.advance();
            let (schema, name) = self.parse_optional_object_name()?;
            return Ok(Statement::Analyze { schema, name });
        }
        if self.peek_is_word("reindex") {
            self.advance();
            let (schema, name) = self.parse_optional_object_name()?;
            return Ok(Statement::Reindex { schema, name });
        }
        if self.peek_is_keyword(Keyword::Create) {
            let index = self.peek_at_is_keyword(1, Keyword::Index)
                || (self.peek_at_is_temp(1) && self.peek_at_is_keyword(2, Keyword::Index))
                || (self.peek_at_is_keyword(1, Keyword::Unique)
                    && self.peek_at_is_keyword(2, Keyword::Index));
            let trigger = self.peek_at_is_word(1, "trigger")
                || (self.peek_at_is_temp(1) && self.peek_at_is_word(2, "trigger"));
            let view = self.peek_at_is_keyword(1, Keyword::View)
                || (self.peek_at_is_temp(1) && self.peek_at_is_keyword(2, Keyword::View));
            if self.peek_at_is_word(1, "virtual")
                || (self.peek_at_is_temp(1) && self.peek_at_is_word(2, "virtual"))
            {
                return Ok(Statement::CreateVirtualTable(
                    self.parse_create_virtual_table()?,
                ));
            }
            if trigger {
                return Ok(Statement::CreateTrigger(self.parse_create_trigger()?));
            }
            if view {
                return Ok(Statement::CreateView(self.parse_create_view()?));
            }
            if index {
                return Ok(Statement::CreateIndex(self.parse_create_index()?));
            }
            match self.parse_create_table()? {
                CreateTableParsed::Table(schema, name, def, if_not_exists, temp) => {
                    let sql = self.input.trim().trim_end_matches(';').trim().to_owned();
                    let sql = stored_sql(&sql, &name, schema.as_deref());
                    return Ok(Statement::CreateTable(CreateTable {
                        name,
                        schema,
                        def,
                        sql,
                        if_not_exists,
                        temp,
                    }));
                }
                CreateTableParsed::As(create) => {
                    return Ok(Statement::CreateTableAs(create));
                }
            }
        }
        let statement = if self.peek_is_word("alter") {
            Statement::AlterTable(self.parse_alter_table()?)
        } else if self.eat_keyword(Keyword::Drop) {
            if self.eat_word("trigger") {
                Statement::DropTrigger(self.parse_drop_trigger()?)
            } else if self.eat_keyword(Keyword::Index) {
                Statement::DropIndex(self.parse_drop_index()?)
            } else if self.eat_keyword(Keyword::View) {
                Statement::DropView(self.parse_drop_view()?)
            } else {
                Statement::DropTable(self.parse_drop_table()?)
            }
        } else if self.eat_keyword(Keyword::Update) {
            Statement::Update(self.parse_update()?)
        } else if self.eat_keyword(Keyword::Delete) {
            Statement::Delete(self.parse_delete()?)
        } else if self.eat_keyword(Keyword::Begin) {
            let mut mode = self.parse_transaction_mode();
            self.eat_keyword(Keyword::Transaction);
            if mode.is_none() {
                mode = self.parse_transaction_mode();
            }
            Statement::Begin(mode.unwrap_or(TransactionMode::Deferred))
        } else if self.eat_keyword(Keyword::Commit) || self.eat_keyword(Keyword::End) {
            self.eat_keyword(Keyword::Transaction);
            Statement::Commit
        } else if self.eat_keyword(Keyword::Rollback) {
            self.eat_keyword(Keyword::Transaction);
            if self.eat_keyword(Keyword::To) {
                self.eat_keyword(Keyword::Savepoint);
                Statement::RollbackTo(self.ident()?)
            } else {
                Statement::Rollback
            }
        } else if self.eat_keyword(Keyword::Savepoint) {
            Statement::Savepoint(self.ident()?)
        } else if self.eat_keyword(Keyword::Release) {
            self.eat_keyword(Keyword::Savepoint);
            Statement::Release(self.ident()?)
        } else if self.eat_keyword(Keyword::Pragma) {
            Statement::Pragma(self.parse_pragma()?)
        } else if self.peek_is_word("attach") {
            self.advance();
            self.eat_word("database");
            let expr = self.parse_expr()?;
            self.expect_keyword(Keyword::As)?;
            let name = self.schema_name()?;
            Statement::Attach(Attach { expr, name })
        } else if self.peek_is_word("detach") {
            self.advance();
            self.eat_word("database");
            let name = self.schema_name()?;
            Statement::Detach(Detach { name })
        } else if self.eat_keyword(Keyword::Vacuum) {
            Statement::Vacuum(self.parse_vacuum()?)
        } else {
            return self.syntax_near(&self.peek().clone());
        };
        Ok(statement)
    }

    fn peek_at_is_temp(&self, offset: usize) -> bool {
        self.peek_at_is_keyword(offset, Keyword::Temp)
            || self.peek_at_is_keyword(offset, Keyword::Temporary)
    }

    /// The optional mode word of a `BEGIN`.
    fn parse_transaction_mode(&mut self) -> Option<TransactionMode> {
        if self.eat_word("deferred") {
            Some(TransactionMode::Deferred)
        } else if self.eat_word("immediate") {
            Some(TransactionMode::Immediate)
        } else if self.eat_word("exclusive") {
            Some(TransactionMode::Exclusive)
        } else {
            None
        }
    }

    /// A name after `ANALYZE`/`REINDEX`, which may be schema-qualified.
    fn parse_optional_object_name(&mut self) -> Result<(Option<String>, Option<String>)> {
        if matches!(self.peek(), TokenKind::Ident(_)) {
            let (schema, name) = self.qualified_name()?;
            Ok((schema, Some(name)))
        } else {
            Ok((None, None))
        }
    }

    fn parse_statement(&mut self) -> Result<Statement> {
        self.reset_parameters();
        let statement = self.parse_one_statement()?;
        self.eat_punct(Punct::Semicolon);
        if !matches!(self.peek(), TokenKind::Eof) {
            return self.syntax_near(&self.peek().clone());
        }
        Ok(statement)
    }

    fn parse_select_statement(&mut self) -> Result<Statement> {
        let with = if self.eat_keyword(Keyword::With) {
            Some(self.parse_with()?)
        } else {
            None
        };
        self.parse_select_statement_with(with)
    }

    fn parse_select_statement_with(&mut self, with: Option<With>) -> Result<Statement> {
        let first = self.parse_select_part()?;
        self.parse_compound_statement(with, first)
    }

    /// Parses the rest of a query after its first SELECT or VALUES term.
    fn parse_compound_statement(
        &mut self,
        with: Option<With>,
        first: Select,
    ) -> Result<Statement> {
        let mut parts = vec![first];
        let mut ops = Vec::new();
        while let Some(op) = self.eat_compound_op() {
            ops.push(op);
            parts.push(self.parse_select_part()?);
            if parts.len() > MAX_COMPOUND_SELECT {
                return Err(Error::Message(
                    "too many terms in compound SELECT".to_owned(),
                ));
            }
        }

        // A compound whose last term is VALUES cannot take ORDER BY or LIMIT;
        // SQLite reports the keyword itself as a syntax error instead.
        let last_is_values = parts.last().is_some_and(|part| part.values.is_some());
        let (order_by, limit, offset) = if last_is_values {
            (Vec::new(), None, None)
        } else {
            self.parse_select_tail()?
        };
        if (!order_by.is_empty() || limit.is_some())
            && let Some(op) = self.compound_op_name()
        {
            let clause = if order_by.is_empty() {
                "LIMIT"
            } else {
                "ORDER BY"
            };
            return Err(Error::Syntax {
                message: format!("{clause} clause should come after {op} not before"),
                offset: self.input.len(),
            });
        }

        if ops.is_empty() {
            let mut select = parts.pop().expect("there is always one part");
            select.with = with;
            select.order_by = order_by;
            select.limit = limit;
            select.offset = offset;
            Ok(Statement::Select(select))
        } else {
            Ok(Statement::Compound(Compound {
                with,
                parts,
                ops,
                order_by,
                limit,
                offset,
            }))
        }
    }

    /// Consumes one compound SELECT operator, if present.
    fn eat_compound_op(&mut self) -> Option<CompoundOp> {
        if self.eat_keyword(Keyword::Union) {
            if self.eat_keyword(Keyword::All) {
                Some(CompoundOp::UnionAll)
            } else {
                Some(CompoundOp::Union)
            }
        } else if self.eat_keyword(Keyword::Intersect) {
            Some(CompoundOp::Intersect)
        } else if self.eat_keyword(Keyword::Except) {
            Some(CompoundOp::Except)
        } else {
            None
        }
    }

    /// The name SQLite uses for a compound operator at the current token.
    fn compound_op_name(&self) -> Option<&'static str> {
        if self.peek_is_keyword(Keyword::Union) {
            if self.peek_at_is_keyword(1, Keyword::All) {
                Some("UNION ALL")
            } else {
                Some("UNION")
            }
        } else if self.peek_is_keyword(Keyword::Intersect) {
            Some("INTERSECT")
        } else if self.peek_is_keyword(Keyword::Except) {
            Some("EXCEPT")
        } else {
            None
        }
    }

    /// One term of a query: a SELECT core or a `VALUES` list.
    fn parse_select_part(&mut self) -> Result<Select> {
        if self.peek_is_keyword(Keyword::Values) {
            let rows = self.parse_values_rows()?;
            return Ok(Select::values(rows));
        }
        self.expect_keyword(Keyword::Select)?;
        self.parse_select_core()
    }

    /// Parses `VALUES (expr, ...), ...`.
    fn parse_values_rows(&mut self) -> Result<Vec<Vec<Expr>>> {
        self.expect_keyword(Keyword::Values)?;
        let mut rows = Vec::new();
        loop {
            self.expect_punct(Punct::LParen)?;
            let mut row = vec![self.parse_expr()?];
            while self.eat_punct(Punct::Comma) {
                row.push(self.parse_expr()?);
            }
            if row.len() > MAX_COLUMN {
                return Err(Error::Message("too many columns in result set".to_owned()));
            }
            self.expect_punct(Punct::RParen)?;
            rows.push(row);
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(rows)
    }

    fn parse_with(&mut self) -> Result<With> {
        let recursive = self.eat_keyword(Keyword::Recursive);
        let mut ctes = Vec::new();
        loop {
            let name = self.ident()?;
            let mut columns = Vec::new();
            if self.eat_punct(Punct::LParen) {
                columns.push(self.ident()?);
                while self.eat_punct(Punct::Comma) {
                    columns.push(self.ident()?);
                }
                self.expect_punct(Punct::RParen)?;
            }
            self.expect_keyword(Keyword::As)?;
            let materialized = if self.eat_keyword(Keyword::Not) {
                self.expect_word("materialized")?;
                Some(false)
            } else if self.eat_word("materialized") {
                Some(true)
            } else {
                None
            };
            self.expect_punct(Punct::LParen)?;
            let body = Box::new(self.parse_subquery_body()?);
            self.expect_punct(Punct::RParen)?;
            ctes.push(Cte {
                name,
                columns,
                body,
                materialized,
            });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(With { recursive, ctes })
    }

    fn parse_select_core(&mut self) -> Result<Select> {
        let distinct = if self.eat_keyword(Keyword::Distinct) {
            true
        } else {
            self.eat_keyword(Keyword::All);
            false
        };

        let mut items = vec![self.parse_select_item()?];
        while self.eat_punct(Punct::Comma) {
            items.push(self.parse_select_item()?);
        }
        if items.len() > MAX_COLUMN {
            return Err(Error::Message("too many columns in result set".to_owned()));
        }

        let from = if self.eat_keyword(Keyword::From) {
            self.parse_from()?
        } else {
            Vec::new()
        };

        let filter = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.eat_keyword(Keyword::Group) {
            self.expect_keyword(Keyword::By)?;
            group_by.push(self.parse_expr()?);
            while self.eat_punct(Punct::Comma) {
                group_by.push(self.parse_expr()?);
            }
        }
        let having = if self.eat_keyword(Keyword::Having) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let window_defs = if self.peek_is_window_clause() {
            self.advance();
            self.parse_window_defs()?
        } else {
            Vec::new()
        };

        Ok(Select {
            with: None,
            distinct,
            items,
            from,
            filter,
            group_by,
            having,
            window_defs,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            values: None,
        })
    }

    fn parse_select_tail(&mut self) -> Result<(Vec<OrderTerm>, Option<Expr>, Option<Expr>)> {
        let mut order_by = Vec::new();
        if self.eat_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            order_by.push(self.parse_order_term()?);
            while self.eat_punct(Punct::Comma) {
                order_by.push(self.parse_order_term()?);
            }
        }

        let mut limit = None;
        let mut offset = None;
        if self.eat_keyword(Keyword::Limit) {
            let first = self.parse_expr()?;
            if self.eat_punct(Punct::Comma) {
                offset = Some(first);
                limit = Some(self.parse_expr()?);
            } else {
                limit = Some(first);
                if self.eat_keyword(Keyword::Offset) {
                    offset = Some(self.parse_expr()?);
                }
            }
        }
        Ok((order_by, limit, offset))
    }

    fn parse_select_item(&mut self) -> Result<SelectItem> {
        if self.eat_punct(Punct::Star) {
            return Ok(SelectItem::Wildcard(None));
        }
        if matches!(self.peek(), TokenKind::Ident(_))
            && matches!(self.peek_at(1), TokenKind::Punct(Punct::Dot))
            && matches!(self.peek_at(2), TokenKind::Punct(Punct::Star))
        {
            let TokenKind::Ident(qualifier) = self.advance() else {
                unreachable!("just checked for an identifier");
            };
            self.advance();
            self.advance();
            return Ok(SelectItem::Wildcard(Some(qualifier)));
        }
        let expr = self.parse_expr()?;
        let returning_boundary = self.in_insert && self.peek_is_word("returning");
        let alias = if !returning_boundary
            && !self.peek_is_window_clause()
            && (self.eat_keyword(Keyword::As)
                || matches!(self.peek(), TokenKind::Ident(_) | TokenKind::String(_))
                || matches!(self.peek(), TokenKind::Keyword(keyword) if keyword.identifier_text().is_some()))
        {
            match self.advance() {
                TokenKind::Ident(name) => {
                    if is_reserved_isnull(&name) {
                        return self.syntax(format!("near \"{name}\": syntax error"));
                    }
                    Some(name)
                }
                TokenKind::Keyword(keyword) => keyword.identifier_text().map(str::to_owned),
                TokenKind::String(text) => Some(text),
                other => {
                    return self.syntax(format!("expected an identifier, found {other:?}"));
                }
            }
        } else {
            None
        };
        Ok(SelectItem::Expr { expr, alias })
    }

    fn parse_from(&mut self) -> Result<Vec<TableRef>> {
        let mut tables = vec![self.parse_table_ref(JoinKind::Plain, false, false)?];
        loop {
            let natural = self.eat_keyword(Keyword::Natural);
            let join = if self.eat_punct(Punct::Comma) {
                if natural {
                    return self.syntax("a comma join may not be NATURAL");
                }
                JoinKind::Plain
            } else if self.eat_keyword(Keyword::Join) {
                JoinKind::Inner
            } else if self.eat_keyword(Keyword::Inner) {
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Inner
            } else if self.eat_keyword(Keyword::Cross) {
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Cross
            } else if self.eat_keyword(Keyword::Left) {
                self.eat_keyword(Keyword::Outer);
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Left
            } else if self.eat_keyword(Keyword::Right) {
                self.eat_keyword(Keyword::Outer);
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Right
            } else if self.eat_keyword(Keyword::Full) {
                self.eat_keyword(Keyword::Outer);
                self.expect_keyword(Keyword::Join)?;
                JoinKind::Full
            } else if natural {
                return self.syntax("expected JOIN after NATURAL");
            } else {
                break;
            };
            tables.push(self.parse_table_ref(join, natural, true)?);
        }
        if tables.iter().map(table_ref_count).sum::<usize>() > MAX_SRCLIST {
            return Err(Error::Message(format!(
                "too many FROM clause terms, max: {MAX_SRCLIST}"
            )));
        }
        Ok(tables)
    }

    #[allow(clippy::too_many_lines)]
    fn parse_table_ref(
        &mut self,
        join: JoinKind,
        natural: bool,
        allow_constraint: bool,
    ) -> Result<TableRef> {
        let (source, schema) = if matches!(self.peek(), TokenKind::Punct(Punct::LParen)) {
            if self.peek_at_is_keyword(1, Keyword::Select)
                || self.peek_at_is_keyword(1, Keyword::With)
                || self.peek_at_is_keyword(1, Keyword::Values)
            {
                self.expect_punct(Punct::LParen)?;
                let select = self.parse_from_subquery()?;
                self.expect_punct(Punct::RParen)?;
                (TableSource::Subquery(Box::new(select)), None)
            } else {
                // Parenthesized join: `(t1 JOIN t2 ON ...)` or `(t1, t2)`.
                self.expect_punct(Punct::LParen)?;
                let mut tables = self.parse_from()?;
                self.expect_punct(Punct::RParen)?;
                if let Some(first) = tables.first_mut() {
                    first.join = join;
                }
                (TableSource::Join(tables), None)
            }
        } else {
            let (schema, name) = self.qualified_name()?;
            if self.eat_punct(Punct::LParen) {
                let mut args = Vec::new();
                if !self.eat_punct(Punct::RParen) {
                    args.push(self.parse_expr()?);
                    while self.eat_punct(Punct::Comma) {
                        args.push(self.parse_expr()?);
                    }
                    self.expect_punct(Punct::RParen)?;
                }
                check_function_args(&name, args.len())?;
                (
                    TableSource::Function {
                        schema: schema.clone(),
                        name,
                        args,
                    },
                    None,
                )
            } else {
                (TableSource::Table(name), schema)
            }
        };
        let returning_boundary = self.in_insert && self.peek_is_word("returning");
        let alias = if !returning_boundary
            && !self.peek_is_window_clause()
            && !(self.peek_is_word("indexed")
                && (self.peek_at_is_keyword(1, Keyword::By) || self.peek_at_is_word(1, "not")))
            && !(self.peek_is_keyword(Keyword::Not) && self.peek_at_is_word(1, "indexed"))
            && (self.eat_keyword(Keyword::As)
                || matches!(self.peek(), TokenKind::Ident(_))
                || self.peek_is_alias_keyword())
        {
            Some(self.ident()?)
        } else {
            None
        };
        let indexed_start = self.start();
        let indexed_token = self.peek().clone();
        let indexed_by = if self.peek_is_word("indexed") && self.peek_at_is_keyword(1, Keyword::By)
        {
            self.advance();
            self.advance();
            Some(IndexChoice::Index(self.ident()?))
        } else if self.peek_is_keyword(Keyword::Not) && self.peek_at_is_word(1, "indexed") {
            self.advance();
            self.advance();
            Some(IndexChoice::NotIndexed)
        } else {
            None
        };
        if indexed_by.is_some() && !matches!(source, TableSource::Table(_)) {
            return Err(Error::Syntax {
                message: format!("near \"{}\": syntax error", near_token_text(&indexed_token)),
                offset: indexed_start,
            });
        }
        let constraint = if natural {
            if self.peek_is_keyword(Keyword::On) || self.peek_is_keyword(Keyword::Using) {
                return Err(Error::Syntax {
                    message: "a NATURAL join may not have an ON or USING clause".to_owned(),
                    offset: self.start(),
                });
            }
            JoinConstraint::None
        } else if self.eat_keyword(Keyword::On) {
            if !allow_constraint {
                return self.syntax("a JOIN clause is required before ON");
            }
            JoinConstraint::On(self.parse_expr()?)
        } else if self.eat_keyword(Keyword::Using) {
            if !allow_constraint {
                return self.syntax("a JOIN clause is required before USING");
            }
            self.expect_punct(Punct::LParen)?;
            if self.eat_punct(Punct::RParen) {
                return self.syntax("expected a column name in USING");
            }
            let mut columns = vec![self.ident()?];
            while self.eat_punct(Punct::Comma) {
                columns.push(self.ident()?);
            }
            self.expect_punct(Punct::RParen)?;
            JoinConstraint::Using(columns)
        } else {
            JoinConstraint::None
        };
        let on = match &constraint {
            JoinConstraint::On(expr) => Some(expr.clone()),
            JoinConstraint::None | JoinConstraint::Using(_) => None,
        };
        Ok(TableRef {
            source,
            schema,
            alias,
            join,
            natural,
            constraint,
            on,
            column_aliases: Vec::new(),
            is_view: false,
            indexed_by,
        })
    }

    fn parse_conflict_action(&mut self) -> Result<Option<ConflictAction>> {
        if !self.eat_keyword(Keyword::Or) {
            return Ok(None);
        }
        let action = if self.eat_keyword(Keyword::Rollback) {
            ConflictAction::Rollback
        } else if self.eat_word("abort") {
            ConflictAction::Abort
        } else if self.eat_word("fail") {
            ConflictAction::Fail
        } else if self.eat_word("ignore") {
            ConflictAction::Ignore
        } else if self.eat_word("replace") {
            ConflictAction::Replace
        } else {
            return self.syntax(format!("unknown conflict action, found {:?}", self.peek()));
        };
        Ok(Some(action))
    }

    fn parse_upserts(&mut self) -> Result<Vec<Upsert>> {
        let mut upserts = Vec::new();
        while self.peek_is_keyword(Keyword::On) && self.peek_at_is_word(1, "conflict") {
            self.advance();
            self.advance();
            let target = if self.eat_punct(Punct::LParen) {
                let mut columns = vec![self.ident()?];
                while self.eat_punct(Punct::Comma) {
                    columns.push(self.ident()?);
                }
                self.expect_punct(Punct::RParen)?;
                let filter = if self.eat_keyword(Keyword::Where) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                Some(UpsertTarget { columns, filter })
            } else {
                None
            };
            self.expect_word("do")?;
            let action = if self.eat_word("nothing") {
                UpsertAction::DoNothing
            } else {
                self.expect_keyword(Keyword::Update)?;
                self.expect_keyword(Keyword::Set)?;
                let mut assignments = Vec::new();
                loop {
                    let column = self.ident()?;
                    self.expect_punct(Punct::Eq)?;
                    assignments.push((column, self.parse_expr()?));
                    if !self.eat_punct(Punct::Comma) {
                        break;
                    }
                }
                let filter = if self.eat_keyword(Keyword::Where) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                UpsertAction::DoUpdate {
                    assignments,
                    filter,
                }
            };
            if target.is_none()
                && self.peek_is_keyword(Keyword::On)
                && self.peek_at_is_word(1, "conflict")
            {
                return self.syntax("near \"ON\": syntax error");
            }
            upserts.push(Upsert { target, action });
        }
        Ok(upserts)
    }

    fn parse_returning(&mut self) -> Result<Vec<SelectItem>> {
        if !self.eat_word("returning") {
            return Ok(Vec::new());
        }
        let mut items = vec![self.parse_select_item()?];
        while self.eat_punct(Punct::Comma) {
            items.push(self.parse_select_item()?);
        }
        if items
            .iter()
            .any(|item| matches!(item, SelectItem::Wildcard(Some(_))))
        {
            return Err(Error::Message(
                "RETURNING may not use \"TABLE.*\" wildcards".to_owned(),
            ));
        }
        Ok(items)
    }

    fn parse_insert(&mut self) -> Result<Insert> {
        let was_in_insert = self.in_insert;
        self.in_insert = true;
        let result = self.parse_insert_body();
        self.in_insert = was_in_insert;
        result
    }

    fn parse_insert_body(&mut self) -> Result<Insert> {
        let conflict = self.parse_conflict_action()?;
        self.parse_insert_tail(conflict)
    }

    /// `REPLACE INTO` is an INSERT with the REPLACE conflict action.
    fn parse_replace(&mut self) -> Result<Insert> {
        self.parse_insert_tail(Some(ConflictAction::Replace))
    }

    fn parse_insert_tail(&mut self, conflict: Option<ConflictAction>) -> Result<Insert> {
        self.expect_keyword(Keyword::Into)?;
        let (schema, table) = self.qualified_name()?;
        let alias = if self.eat_keyword(Keyword::As) {
            Some(self.ident()?)
        } else {
            None
        };

        let mut columns = Vec::new();
        if self.eat_punct(Punct::LParen) {
            columns.push(self.ident()?);
            while self.eat_punct(Punct::Comma) {
                columns.push(self.ident()?);
            }
            self.expect_punct(Punct::RParen)?;
        }

        let source = if self.peek_is_keyword(Keyword::Select) || self.peek_is_keyword(Keyword::With)
        {
            InsertSource::Select(Box::new(self.parse_subquery_body()?))
        } else if self.eat_keyword(Keyword::Default) {
            self.expect_keyword(Keyword::Values)?;
            InsertSource::DefaultValues
        } else {
            self.expect_keyword(Keyword::Values)?;
            let mut rows = Vec::new();
            loop {
                self.expect_punct(Punct::LParen)?;
                let mut row = vec![self.parse_expr()?];
                while self.eat_punct(Punct::Comma) {
                    row.push(self.parse_expr()?);
                }
                self.expect_punct(Punct::RParen)?;
                rows.push(row);
                if !self.eat_punct(Punct::Comma) {
                    break;
                }
            }
            InsertSource::Values(rows)
        };

        let upserts = if matches!(source, InsertSource::DefaultValues) {
            // SQLite only allows ON CONFLICT after a VALUES or SELECT source.
            Vec::new()
        } else {
            self.parse_upserts()?
        };
        let returning = self.parse_returning()?;

        Ok(Insert {
            table,
            schema,
            alias,
            with: None,
            columns,
            source,
            conflict,
            upserts,
            returning,
        })
    }

    fn parse_update(&mut self) -> Result<Update> {
        let conflict = self.parse_conflict_action()?;
        let (schema, table) = self.qualified_name()?;
        let alias = if self.eat_keyword(Keyword::As) {
            Some(self.ident()?)
        } else {
            None
        };
        self.expect_keyword(Keyword::Set)?;
        let mut assignments = Vec::new();
        loop {
            if self.eat_punct(Punct::LParen) {
                let mut columns = vec![self.ident()?];
                while self.eat_punct(Punct::Comma) {
                    columns.push(self.ident()?);
                }
                self.expect_punct(Punct::RParen)?;
                self.expect_punct(Punct::Eq)?;
                let value = self.parse_expr()?;
                assignments.push(Assignment { columns, value });
            } else {
                let column = self.ident()?;
                self.expect_punct(Punct::Eq)?;
                let value = self.parse_expr()?;
                assignments.push(Assignment {
                    columns: vec![column],
                    value,
                });
            }
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        let from = if self.eat_keyword(Keyword::From) {
            self.parse_from()?
        } else {
            Vec::new()
        };
        let filter = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = self.parse_returning()?;
        Ok(Update {
            table,
            schema,
            alias,
            with: None,
            from,
            assignments,
            filter,
            conflict,
            returning,
        })
    }

    fn parse_delete(&mut self) -> Result<Delete> {
        self.expect_keyword(Keyword::From)?;
        let (schema, table) = self.qualified_name()?;
        let alias = if self.eat_keyword(Keyword::As) {
            Some(self.ident()?)
        } else {
            None
        };
        let filter = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = self.parse_returning()?;
        Ok(Delete {
            table,
            schema,
            alias,
            with: None,
            filter,
            returning,
        })
    }

    fn parse_create_virtual_table(&mut self) -> Result<CreateVirtualTable> {
        self.expect_keyword(Keyword::Create)?;
        if self.eat_keyword(Keyword::Temp) || self.eat_keyword(Keyword::Temporary) {
            // TEMP virtual tables are accepted by the grammar; storage of a
            // temp database is handled elsewhere.
        }
        self.expect_word("virtual")?;
        self.expect_keyword(Keyword::Table)?;
        let if_not_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let (schema, name) = self.qualified_name()?;
        self.expect_keyword(Keyword::Using)?;
        let module = self.ident()?;
        let args = if self.eat_punct(Punct::LParen) {
            self.parse_module_args()?
        } else {
            Vec::new()
        };
        let sql = self.input.trim().trim_end_matches(';').trim().to_owned();
        Ok(CreateVirtualTable {
            name,
            schema,
            module,
            args,
            sql,
            if_not_exists,
        })
    }

    /// Raw comma-separated arguments of a virtual-table module, up to the
    /// closing parenthesis.
    fn parse_module_args(&mut self) -> Result<Vec<String>> {
        let mut args = Vec::new();
        let mut depth = 0usize;
        let mut start = self.start();
        let mut last_end = start;
        loop {
            match self.peek() {
                TokenKind::Eof => return self.syntax("incomplete input"),
                TokenKind::Punct(Punct::RParen) if depth == 0 => {
                    let text = self.input.get(start..last_end).unwrap_or("").trim();
                    if !text.is_empty() {
                        args.push(text.to_owned());
                    }
                    self.advance();
                    return Ok(args);
                }
                TokenKind::Punct(Punct::Comma) if depth == 0 => {
                    let text = self.input.get(start..last_end).unwrap_or("").trim();
                    args.push(text.to_owned());
                    self.advance();
                    start = self.start();
                    last_end = start;
                }
                TokenKind::Punct(Punct::LParen) => {
                    depth += 1;
                    last_end = self.tokens[self.pos].end;
                    self.advance();
                }
                TokenKind::Punct(Punct::RParen) => {
                    depth -= 1;
                    last_end = self.tokens[self.pos].end;
                    self.advance();
                }
                _ => {
                    last_end = self.tokens[self.pos].end;
                    self.advance();
                }
            }
        }
    }

    fn parse_create_index(&mut self) -> Result<CreateIndex> {
        self.expect_keyword(Keyword::Create)?;
        if self.eat_keyword(Keyword::Temp) || self.eat_keyword(Keyword::Temporary) {
            // SQLite has no `CREATE TEMP INDEX`; it reports the INDEX token.
            return self.syntax_near(&self.peek().clone());
        }
        let unique = self.eat_keyword(Keyword::Unique);
        self.expect_keyword(Keyword::Index)?;
        let if_not_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let (schema, name) = self.qualified_name()?;
        self.expect_keyword(Keyword::On)?;
        let (_table_schema, table) = self.qualified_name()?;
        self.expect_punct(Punct::LParen)?;
        let mut columns = Vec::new();
        loop {
            let name = self.ident()?;
            let mut collation = None;
            let mut descending = false;
            loop {
                if self.eat_keyword(Keyword::Collate) {
                    collation = Some(self.ident()?);
                } else if self.eat_keyword(Keyword::Asc) {
                    descending = false;
                } else if self.eat_keyword(Keyword::Desc) {
                    descending = true;
                } else {
                    break;
                }
            }
            columns.push(IndexTerm {
                name,
                collation,
                descending,
            });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        if columns.len() > MAX_COLUMN {
            return Err(Error::Message("too many columns in index".to_owned()));
        }
        self.expect_punct(Punct::RParen)?;
        let filter = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let sql = self.input.trim().trim_end_matches(';').trim().to_owned();
        Ok(CreateIndex {
            name,
            schema,
            table,
            columns,
            unique,
            sql,
            if_not_exists,
            filter,
        })
    }

    fn parse_drop_view(&mut self) -> Result<DropView> {
        let if_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let (schema, name) = self.qualified_name()?;
        Ok(DropView {
            name,
            schema,
            if_exists,
        })
    }

    fn parse_create_view(&mut self) -> Result<CreateView> {
        self.expect_keyword(Keyword::Create)?;
        let temp = self.eat_keyword(Keyword::Temp) || self.eat_keyword(Keyword::Temporary);
        self.expect_keyword(Keyword::View)?;
        let if_not_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let (schema, name) = self.qualified_name()?;
        let schema = temporary_schema(schema, temp, "table")?;
        let mut columns = Vec::new();
        if self.eat_punct(Punct::LParen) {
            columns.push(self.ident()?);
            while self.eat_punct(Punct::Comma) {
                columns.push(self.ident()?);
            }
            self.expect_punct(Punct::RParen)?;
        }
        self.expect_keyword(Keyword::As)?;
        let select = Box::new(self.parse_subquery_body()?);
        let sql = self.input.trim().trim_end_matches(';').trim().to_owned();
        let sql = stored_sql(&sql, &name, schema.as_deref());
        Ok(CreateView {
            name,
            schema,
            columns,
            select,
            sql,
            if_not_exists,
            temp,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn parse_create_trigger(&mut self) -> Result<CreateTrigger> {
        self.expect_keyword(Keyword::Create)?;
        let temp = self.eat_keyword(Keyword::Temp) || self.eat_keyword(Keyword::Temporary);
        self.expect_word("trigger")?;
        let if_not_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let (schema, name) = self.qualified_name()?;
        let schema = if temp {
            if schema.is_some() {
                return Err(Error::Message(
                    "temporary trigger may not have qualified name".to_owned(),
                ));
            }
            Some("temp".to_owned())
        } else {
            schema
        };

        let timing = if self.eat_word("before") {
            TriggerTiming::Before
        } else if self.eat_word("after") {
            TriggerTiming::After
        } else if self.eat_word("instead") {
            self.expect_word("of")?;
            TriggerTiming::InsteadOf
        } else {
            TriggerTiming::Before
        };

        let event = if self.eat_keyword(Keyword::Insert) {
            TriggerEvent::Insert
        } else if self.eat_keyword(Keyword::Delete) {
            TriggerEvent::Delete
        } else if self.eat_keyword(Keyword::Update) {
            let mut columns = Vec::new();
            if self.eat_word("of") {
                columns.push(self.ident()?);
                while self.eat_punct(Punct::Comma) {
                    columns.push(self.ident()?);
                }
            }
            TriggerEvent::Update(columns)
        } else {
            return self.syntax(format!(
                "expected INSERT, UPDATE or DELETE, found {:?}",
                self.peek()
            ));
        };

        self.expect_keyword(Keyword::On)?;
        let (table_schema, table) = self.qualified_name()?;
        if self.eat_word("for") {
            self.expect_word("each")?;
            self.expect_word("row")?;
        }
        let when = if self.eat_keyword(Keyword::When) {
            let was_in_trigger = self.in_trigger;
            self.in_trigger = true;
            let when = self.parse_expr();
            self.in_trigger = was_in_trigger;
            Some(when?)
        } else {
            None
        };

        self.expect_keyword(Keyword::Begin)?;
        let was_in_trigger = self.in_trigger;
        self.in_trigger = true;
        let mut body = Vec::new();
        loop {
            if self.eat_keyword(Keyword::End) {
                break;
            }
            let statement = self.parse_one_statement()?;
            let uses_returning = match &statement {
                Statement::Insert(insert) => !insert.returning.is_empty(),
                Statement::Update(update) => !update.returning.is_empty(),
                Statement::Delete(delete) => !delete.returning.is_empty(),
                _ => false,
            };
            if uses_returning {
                return Err(Error::Message(
                    "cannot use RETURNING in a trigger".to_owned(),
                ));
            }
            match &statement {
                Statement::Insert(_)
                | Statement::Update(_)
                | Statement::Delete(_)
                | Statement::Select(_)
                | Statement::Values(_)
                | Statement::Compound(_) => {}
                _ => return self.syntax("unsupported statement in a trigger body"),
            }
            body.push(statement);
            self.expect_punct(Punct::Semicolon)?;
        }
        self.in_trigger = was_in_trigger;

        let sql = self.input.trim().trim_end_matches(';').trim().to_owned();
        let sql = stored_sql(&sql, &name, schema.as_deref());
        Ok(CreateTrigger {
            name,
            schema,
            table_schema,
            table,
            timing,
            event,
            when,
            body,
            sql,
            if_not_exists,
            temp,
        })
    }

    fn parse_drop_trigger(&mut self) -> Result<DropTrigger> {
        let if_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let (schema, name) = self.qualified_name()?;
        Ok(DropTrigger {
            name,
            schema,
            if_exists,
        })
    }

    fn parse_drop_index(&mut self) -> Result<DropIndex> {
        let if_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let (schema, name) = self.qualified_name()?;
        Ok(DropIndex {
            name,
            schema,
            if_exists,
        })
    }

    fn parse_pragma(&mut self) -> Result<Pragma> {
        let first = self.pragma_name()?;
        let (schema, name) = if self.eat_punct(Punct::Dot) {
            (Some(first), self.pragma_name()?)
        } else {
            (None, first)
        };
        let value = if self.eat_punct(Punct::Eq) {
            Some(self.parse_pragma_value()?)
        } else if self.eat_punct(Punct::LParen) {
            let value = self.parse_pragma_value()?;
            self.expect_punct(Punct::RParen)?;
            Some(value)
        } else {
            None
        };
        Ok(Pragma {
            schema,
            name,
            value,
        })
    }

    fn parse_vacuum(&mut self) -> Result<Vacuum> {
        let schema =
            if matches!(self.peek(), TokenKind::Ident(_)) && !self.peek_is_keyword(Keyword::Into) {
                Some(self.ident()?)
            } else {
                None
            };
        let into = if self.eat_keyword(Keyword::Into) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Vacuum { schema, into })
    }

    fn pragma_name(&mut self) -> Result<String> {
        match self.advance() {
            TokenKind::Ident(name) => Ok(name),
            TokenKind::Keyword(keyword) => Ok(format!("{keyword:?}").to_ascii_lowercase()),
            other => self.syntax(format!("expected a pragma name, found {other:?}")),
        }
    }

    fn parse_pragma_value(&mut self) -> Result<PragmaValue> {
        // SQLite's grammar allows a sign only in front of a number, not in
        // front of a bare name (`PRAGMA synchronous=+FULL` is an error).
        if matches!(self.peek(), TokenKind::Punct(Punct::Minus | Punct::Plus)) {
            let negative = self.eat_punct(Punct::Minus);
            if !negative {
                self.eat_punct(Punct::Plus);
            }
            return match self.advance() {
                TokenKind::Integer(value) => Ok(PragmaValue::Integer(if negative {
                    value.wrapping_neg()
                } else {
                    value
                })),
                TokenKind::IntegerText { text, hex } => {
                    let expr = if negative {
                        Self::negative_integer_text(&text, hex)?
                    } else {
                        Self::integer_text_expr(&text, hex)?
                    };
                    match expr {
                        Expr::Literal(Literal::Integer(value)) => Ok(PragmaValue::Integer(value)),
                        Expr::Literal(Literal::Real(value)) => Ok(PragmaValue::Real(value)),
                        _ => unreachable!("integer text always yields a literal"),
                    }
                }
                TokenKind::Real(value) => {
                    Ok(PragmaValue::Real(if negative { -value } else { value }))
                }
                other => self.syntax(format!("unexpected pragma value: {other:?}")),
            };
        }
        match self.advance() {
            TokenKind::Integer(value) => Ok(PragmaValue::Integer(value)),
            TokenKind::IntegerText { text, hex } => match Self::integer_text_expr(&text, hex)? {
                Expr::Literal(Literal::Integer(value)) => Ok(PragmaValue::Integer(value)),
                Expr::Literal(Literal::Real(value)) => Ok(PragmaValue::Real(value)),
                _ => unreachable!("integer text always yields a literal"),
            },
            TokenKind::Real(value) => Ok(PragmaValue::Real(value)),
            TokenKind::String(text) => Ok(PragmaValue::Text(text)),
            TokenKind::Blob(bytes) => {
                use std::fmt::Write as _;
                let mut digits = String::with_capacity(bytes.len() * 2);
                for byte in bytes {
                    let _ = write!(digits, "{byte:02x}");
                }
                self.syntax(format!("near \"x'{digits}'\": syntax error"))
            }
            TokenKind::Ident(name) => Ok(PragmaValue::Name(name)),
            TokenKind::Keyword(keyword) => Ok(PragmaValue::Name(pragma_keyword(keyword)?)),
            other => self.syntax(format!("unexpected pragma value: {other:?}")),
        }
    }

    fn parse_drop_table(&mut self) -> Result<DropTable> {
        self.expect_keyword(Keyword::Table)?;
        let if_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let (schema, name) = self.qualified_name()?;
        Ok(DropTable {
            name,
            schema,
            if_exists,
        })
    }

    fn parse_alter_table(&mut self) -> Result<AlterTable> {
        self.expect_word("alter")?;
        self.expect_keyword(Keyword::Table)?;
        let (schema, table) = self.qualified_name()?;
        let action = if self.eat_word("rename") {
            if self.eat_keyword(Keyword::To) {
                AlterTableAction::RenameTo(self.ident()?)
            } else {
                self.eat_word("column");
                let old = self.ident()?;
                self.expect_keyword(Keyword::To)?;
                let start = self.start();
                let new = self.ident()?;
                let new_quoted = self
                    .input
                    .as_bytes()
                    .get(start)
                    .is_some_and(|byte| matches!(*byte, b'"' | b'\'' | b'[' | b'`'));
                AlterTableAction::RenameColumn {
                    old,
                    new,
                    new_quoted,
                }
            }
        } else if self.eat_word("add") {
            self.eat_word("column");
            let start = self.start();
            let mut last_end = start;
            let mut depth = 0i32;
            loop {
                match self.peek() {
                    TokenKind::Eof => break,
                    TokenKind::Punct(Punct::Semicolon) if depth == 0 => break,
                    TokenKind::Punct(Punct::LParen) => depth += 1,
                    TokenKind::Punct(Punct::RParen) => depth -= 1,
                    _ => {}
                }
                last_end = self.tokens[self.pos].end;
                self.advance();
            }
            if last_end <= start {
                return self.syntax("expected a column definition");
            }
            AlterTableAction::AddColumn(self.input[start..last_end].to_owned())
        } else if self.eat_keyword(Keyword::Drop) {
            self.eat_word("column");
            AlterTableAction::DropColumn(self.ident()?)
        } else {
            return self.syntax(format!(
                "expected ALTER TABLE action, found {:?}",
                self.peek()
            ));
        };
        Ok(AlterTable {
            table,
            schema,
            action,
        })
    }

    fn parse_order_term(&mut self) -> Result<OrderTerm> {
        let expr = self.parse_expr()?;
        let descending = if self.eat_keyword(Keyword::Desc) {
            true
        } else {
            self.eat_keyword(Keyword::Asc);
            false
        };
        let nulls = if self.peek_is_word("nulls") {
            self.advance();
            if self.eat_word("first") {
                Some(NullsOrder::First)
            } else if self.eat_word("last") {
                Some(NullsOrder::Last)
            } else {
                return self.syntax("expected FIRST or LAST after NULLS");
            }
        } else {
            None
        };
        Ok(OrderTerm {
            expr,
            descending,
            nulls,
        })
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.stack_depth += 1;
        if self.stack_depth > MAX_PARSER_DEPTH {
            self.stack_depth -= 1;
            return Err(Error::Message("Recursion limit".to_owned()));
        }
        let result = self.parse_or().and_then(Self::ensure_height);
        self.stack_depth -= 1;
        result
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut left = self.parse_and()?;
        while self.eat_keyword(Keyword::Or) {
            let right = self.parse_and()?;
            left = Self::binary_expr(left, BinaryOp::Or, right)?;
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut left = self.parse_not()?;
        while self.eat_keyword(Keyword::And) {
            let right = self.parse_not()?;
            left = Self::binary_expr(left, BinaryOp::And, right)?;
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr> {
        let mut nots = 0;
        while self.eat_keyword(Keyword::Not) {
            nots += 1;
            if nots >= MAX_EXPR_DEPTH {
                return Err(Error::Message(
                    "Expression tree is too large (maximum depth 1000)".to_owned(),
                ));
            }
        }
        let mut expr = self.parse_comparison()?;
        for _ in 0..nots {
            expr = Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(expr),
            };
        }
        Ok(expr)
    }

    #[allow(clippy::too_many_lines)]
    fn parse_comparison(&mut self) -> Result<Expr> {
        let mut left = self.parse_relational()?;
        loop {
            if self.eat_punct(Punct::Eq) {
                left = self.binary_right(left, BinaryOp::Eq)?;
            } else if self.eat_punct(Punct::NotEq) {
                left = self.binary_right(left, BinaryOp::NotEq)?;
            } else if self.eat_keyword(Keyword::Is) {
                if self.eat_keyword(Keyword::Distinct) {
                    // `a IS DISTINCT FROM b` is `NOT (a IS b)`.
                    self.expect_keyword(Keyword::From)?;
                    let right = self.parse_relational()?;
                    let is = Self::binary_expr(left, BinaryOp::Is, right)?;
                    left = Expr::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(is),
                    };
                } else if self.eat_keyword(Keyword::Not) {
                    if self.eat_keyword(Keyword::Distinct) {
                        // `a IS NOT DISTINCT FROM b` is `a IS b`.
                        self.expect_keyword(Keyword::From)?;
                        let right = self.parse_relational()?;
                        left = Self::binary_expr(left, BinaryOp::Is, right)?;
                    } else {
                        left = self.binary_right(left, BinaryOp::IsNot)?;
                    }
                } else {
                    left = self.binary_right(left, BinaryOp::Is)?;
                }
            } else if self.eat_keyword(Keyword::Like) {
                let pattern = self.parse_relational()?;
                left = self.finish_like(left, pattern)?;
            } else if self.eat_keyword(Keyword::Glob) {
                left = self.binary_right(left, BinaryOp::Glob)?;
            } else if self.peek_is_word("match") {
                self.advance();
                left = self.binary_right(left, BinaryOp::Match)?;
            } else if self.peek_is_word("regexp") {
                self.advance();
                left = self.binary_right(left, BinaryOp::Regexp)?;
            } else if self.eat_keyword(Keyword::Between) {
                let low = self.parse_relational()?;
                self.expect_keyword(Keyword::And)?;
                let high = self.parse_relational()?;
                left = Expr::Between {
                    expr: Box::new(left),
                    low: Box::new(low),
                    high: Box::new(high),
                    not: false,
                };
            } else if self.eat_keyword(Keyword::In) {
                left = self.finish_in(left, false)?;
            } else if self.peek_is_keyword(Keyword::Not)
                && self.peek_at_is_keyword(1, Keyword::Between)
            {
                self.advance();
                self.advance();
                let low = self.parse_relational()?;
                self.expect_keyword(Keyword::And)?;
                let high = self.parse_relational()?;
                left = Expr::Between {
                    expr: Box::new(left),
                    low: Box::new(low),
                    high: Box::new(high),
                    not: true,
                };
            } else if self.peek_is_keyword(Keyword::Not) && self.peek_at_is_keyword(1, Keyword::In)
            {
                self.advance();
                self.advance();
                left = self.finish_in(left, true)?;
            } else if self.peek_is_keyword(Keyword::Not)
                && self.peek_at_is_keyword(1, Keyword::Like)
            {
                self.advance();
                self.advance();
                let pattern = self.parse_relational()?;
                let like = self.finish_like(left, pattern)?;
                left = Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(like),
                };
            } else if self.peek_is_keyword(Keyword::Not)
                && self.peek_at_is_keyword(1, Keyword::Glob)
            {
                self.advance();
                self.advance();
                let right = self.parse_relational()?;
                let glob = Self::binary_expr(left, BinaryOp::Glob, right)?;
                left = Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(glob),
                };
            } else if self.peek_is_keyword(Keyword::Not) && self.peek_at_is_word(1, "match") {
                self.advance();
                self.advance();
                let right = self.parse_relational()?;
                let matched = Self::binary_expr(left, BinaryOp::Match, right)?;
                left = Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(matched),
                };
            } else if self.peek_is_keyword(Keyword::Not) && self.peek_at_is_word(1, "regexp") {
                self.advance();
                self.advance();
                let right = self.parse_relational()?;
                let matched = Self::binary_expr(left, BinaryOp::Regexp, right)?;
                left = Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(matched),
                };
            } else if self.peek_is_word("isnull") {
                self.advance();
                left = Self::binary_expr(left, BinaryOp::Is, Expr::Literal(Literal::Null))?;
                left = self.parse_high_precedence(left)?;
            } else if self.peek_is_word("notnull") {
                self.advance();
                left = Self::binary_expr(left, BinaryOp::IsNot, Expr::Literal(Literal::Null))?;
                left = self.parse_high_precedence(left)?;
            } else if self.peek_is_keyword(Keyword::Not)
                && self.peek_at_is_keyword(1, Keyword::Null)
            {
                self.advance();
                self.advance();
                left = Self::binary_expr(left, BinaryOp::IsNot, Expr::Literal(Literal::Null))?;
                left = self.parse_high_precedence(left)?;
            } else {
                break;
            }
            left = Self::ensure_height(left)?;
        }
        Ok(left)
    }

    /// Continues parsing operators that bind tighter than the comparison tier
    /// after a postfix such as `ISNULL`.
    ///
    /// SQLite's precedence rules make `1 ISNULL + 1` parse as
    /// `(1 ISNULL) + 1`: once the postfix is reduced, a following
    /// higher-precedence operator applies to its result.
    fn parse_high_precedence(&mut self, mut left: Expr) -> Result<Expr> {
        loop {
            match self.peek().clone() {
                TokenKind::Punct(Punct::Concat) => {
                    self.advance();
                    let right = self.parse_collate()?;
                    left = Self::binary_expr(left, BinaryOp::Concat, right)?;
                }
                TokenKind::Punct(Punct::Arrow) => {
                    self.advance();
                    let right = self.parse_collate()?;
                    left = Self::binary_expr(left, BinaryOp::JsonExtract, right)?;
                }
                TokenKind::Punct(Punct::ArrowText) => {
                    self.advance();
                    let right = self.parse_collate()?;
                    left = Self::binary_expr(left, BinaryOp::JsonExtractText, right)?;
                }
                TokenKind::Punct(Punct::Amp) => {
                    self.advance();
                    let right = self.parse_additive()?;
                    left = Self::binary_expr(left, BinaryOp::BitAnd, right)?;
                }
                TokenKind::Punct(Punct::Pipe) => {
                    self.advance();
                    let right = self.parse_additive()?;
                    left = Self::binary_expr(left, BinaryOp::BitOr, right)?;
                }
                TokenKind::Punct(Punct::Shl) => {
                    self.advance();
                    let right = self.parse_additive()?;
                    left = Self::binary_expr(left, BinaryOp::ShiftLeft, right)?;
                }
                TokenKind::Punct(Punct::Shr) => {
                    self.advance();
                    let right = self.parse_additive()?;
                    left = Self::binary_expr(left, BinaryOp::ShiftRight, right)?;
                }
                TokenKind::Punct(Punct::Star) => {
                    self.advance();
                    let right = self.parse_concat()?;
                    left = Self::binary_expr(left, BinaryOp::Mul, right)?;
                }
                TokenKind::Punct(Punct::Slash) => {
                    self.advance();
                    let right = self.parse_concat()?;
                    left = Self::binary_expr(left, BinaryOp::Div, right)?;
                }
                TokenKind::Punct(Punct::Percent) => {
                    self.advance();
                    let right = self.parse_concat()?;
                    left = Self::binary_expr(left, BinaryOp::Rem, right)?;
                }
                TokenKind::Punct(Punct::Plus) => {
                    self.advance();
                    let right = self.parse_multiplicative()?;
                    left = Self::binary_expr(left, BinaryOp::Add, right)?;
                }
                TokenKind::Punct(Punct::Minus) => {
                    self.advance();
                    let right = self.parse_multiplicative()?;
                    left = Self::binary_expr(left, BinaryOp::Sub, right)?;
                }
                TokenKind::Punct(Punct::Lt) => {
                    self.advance();
                    let right = self.parse_additive()?;
                    left = Self::binary_expr(left, BinaryOp::Lt, right)?;
                }
                TokenKind::Punct(Punct::LtEq) => {
                    self.advance();
                    let right = self.parse_additive()?;
                    left = Self::binary_expr(left, BinaryOp::LtEq, right)?;
                }
                TokenKind::Punct(Punct::Gt) => {
                    self.advance();
                    let right = self.parse_additive()?;
                    left = Self::binary_expr(left, BinaryOp::Gt, right)?;
                }
                TokenKind::Punct(Punct::GtEq) => {
                    self.advance();
                    let right = self.parse_additive()?;
                    left = Self::binary_expr(left, BinaryOp::GtEq, right)?;
                }
                TokenKind::Keyword(Keyword::Collate) => {
                    self.advance();
                    let collation = self.ident()?;
                    left = Expr::Collate {
                        expr: Box::new(left),
                        collation,
                    };
                    left = Self::ensure_height(left)?;
                }
                _ => return Ok(left),
            }
        }
    }

    /// Builds a binary expression and enforces `SQLITE_MAX_EXPR_DEPTH` before
    /// the tree can grow past the limit.
    fn binary_expr(left: Expr, op: BinaryOp, right: Expr) -> Result<Expr> {
        let expr = Expr::Binary {
            left: Box::new(left),
            op,
            right: Box::new(right),
        };
        Self::ensure_height(expr)
    }

    /// Drops an expression tree iteratively so deep trees do not overflow
    /// the stack during unwinding.
    fn safe_drop_expr(expr: Expr) {
        let mut stack = vec![expr];
        while let Some(node) = stack.pop() {
            match node {
                Expr::Binary { left, right, .. } => {
                    stack.push(*left);
                    stack.push(*right);
                }
                Expr::Unary { expr, .. }
                | Expr::Parenthesized(expr)
                | Expr::Collate { expr, .. }
                | Expr::Cast { expr, .. } => stack.push(*expr),
                Expr::Between {
                    expr, low, high, ..
                } => {
                    stack.push(*expr);
                    stack.push(*low);
                    stack.push(*high);
                }
                Expr::InList { expr, list, .. } => {
                    stack.push(*expr);
                    stack.extend(list);
                }
                Expr::InSubquery { expr, .. } | Expr::InTable { expr, .. } => {
                    stack.push(*expr);
                }
                Expr::Like {
                    expr,
                    pattern,
                    escape,
                } => {
                    stack.push(*expr);
                    stack.push(*pattern);
                    if let Some(escape) = escape {
                        stack.push(*escape);
                    }
                }
                Expr::Function { args, order_by, .. } => {
                    stack.extend(args);
                    for term in order_by {
                        stack.push(term.expr);
                    }
                }
                Expr::Case {
                    base,
                    whens,
                    else_expr,
                } => {
                    if let Some(base) = base {
                        stack.push(*base);
                    }
                    for (when, then_expr) in whens {
                        stack.push(when);
                        stack.push(then_expr);
                    }
                    if let Some(else_expr) = else_expr {
                        stack.push(*else_expr);
                    }
                }
                Expr::Row(items) => stack.extend(items),
                Expr::Raise { message, .. } => {
                    if let Some(message) = message {
                        stack.push(*message);
                    }
                }
                Expr::Filter { function, filter } => {
                    stack.push(*function);
                    stack.push(*filter);
                }
                Expr::Window {
                    function,
                    filter,
                    window,
                } => {
                    stack.push(*function);
                    if let Some(filter) = filter {
                        stack.push(*filter);
                    }
                    stack.extend(window.partition_by);
                    for term in window.order_by {
                        stack.push(term.expr);
                    }
                    if let Some(frame) = window.frame {
                        let mut bounds = vec![frame.start, frame.end];
                        while let Some(bound) = bounds.pop() {
                            match bound {
                                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                                    stack.push(*expr);
                                }
                                FrameBound::UnboundedPreceding
                                | FrameBound::CurrentRow
                                | FrameBound::UnboundedFollowing => {}
                            }
                        }
                    }
                }
                Expr::Exists { .. }
                | Expr::Subquery(_)
                | Expr::Literal(_)
                | Expr::Parameter(_)
                | Expr::TriggerValue { .. }
                | Expr::Column { .. } => {}
            }
        }
    }

    /// Ensures an expression is within the depth limit, dropping it safely on error.
    fn ensure_height(expr: Expr) -> Result<Expr> {
        if expr_height(&expr) > MAX_EXPR_DEPTH {
            Self::safe_drop_expr(expr);
            return Err(Error::Message(
                "Expression tree is too large (maximum depth 1000)".to_owned(),
            ));
        }
        Ok(expr)
    }

    fn binary_right(&mut self, left: Expr, op: BinaryOp) -> Result<Expr> {
        let right = self.parse_relational()?;
        Self::binary_expr(left, op, right)
    }

    fn parse_relational(&mut self) -> Result<Expr> {
        let mut left = self.parse_bitwise()?;
        loop {
            let op = if self.eat_punct(Punct::Lt) {
                BinaryOp::Lt
            } else if self.eat_punct(Punct::LtEq) {
                BinaryOp::LtEq
            } else if self.eat_punct(Punct::Gt) {
                BinaryOp::Gt
            } else if self.eat_punct(Punct::GtEq) {
                BinaryOp::GtEq
            } else {
                break;
            };
            let right = self.parse_bitwise()?;
            left = Self::binary_expr(left, op, right)?;
        }
        Ok(left)
    }

    fn parse_bitwise(&mut self) -> Result<Expr> {
        let mut left = self.parse_additive()?;
        loop {
            let op = if self.eat_punct(Punct::Amp) {
                BinaryOp::BitAnd
            } else if self.eat_punct(Punct::Pipe) {
                BinaryOp::BitOr
            } else if self.eat_punct(Punct::Shl) {
                BinaryOp::ShiftLeft
            } else if self.eat_punct(Punct::Shr) {
                BinaryOp::ShiftRight
            } else {
                break;
            };
            let right = self.parse_additive()?;
            left = Self::binary_expr(left, op, right)?;
        }
        Ok(left)
    }

    fn parse_additive(&mut self) -> Result<Expr> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = if self.eat_punct(Punct::Plus) {
                BinaryOp::Add
            } else if self.eat_punct(Punct::Minus) {
                BinaryOp::Sub
            } else {
                break;
            };
            let right = self.parse_multiplicative()?;
            left = Self::binary_expr(left, op, right)?;
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr> {
        let mut left = self.parse_concat()?;
        loop {
            let op = if self.eat_punct(Punct::Star) {
                BinaryOp::Mul
            } else if self.eat_punct(Punct::Slash) {
                BinaryOp::Div
            } else if self.eat_punct(Punct::Percent) {
                BinaryOp::Rem
            } else {
                break;
            };
            let right = self.parse_concat()?;
            left = Self::binary_expr(left, op, right)?;
        }
        Ok(left)
    }

    fn parse_concat(&mut self) -> Result<Expr> {
        let mut left = self.parse_collate()?;
        loop {
            let op = if self.eat_punct(Punct::Concat) {
                BinaryOp::Concat
            } else if self.eat_punct(Punct::Arrow) {
                BinaryOp::JsonExtract
            } else if self.eat_punct(Punct::ArrowText) {
                BinaryOp::JsonExtractText
            } else {
                break;
            };
            let right = self.parse_collate()?;
            left = Self::binary_expr(left, op, right)?;
        }
        Ok(left)
    }

    fn parse_collate(&mut self) -> Result<Expr> {
        let mut expr = self.parse_unary()?;
        while self.eat_keyword(Keyword::Collate) {
            let collation = self.ident()?;
            expr = Expr::Collate {
                expr: Box::new(expr),
                collation,
            };
            expr = Self::ensure_height(expr)?;
        }
        Ok(expr)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        let mut ops: Vec<UnaryOp> = Vec::new();
        let mut counted = 0usize;
        let mut pluses = 0usize;
        loop {
            if self.eat_punct(Punct::Plus) {
                pluses += 1;
                if pluses > MAX_PAREN_RUN + 1 {
                    return Err(Error::Message("Recursion limit".to_owned()));
                }
            } else if self.eat_punct(Punct::Minus) {
                if let TokenKind::IntegerText { text, hex } = self.peek().clone() {
                    self.advance();
                    let folded = Self::negative_integer_text(&text, hex)?;
                    return Ok(apply_unary_ops(ops, folded));
                }
                if let Some((opens, text, hex)) = self.parenthesized_integer_text() {
                    for _ in 0..opens {
                        self.advance();
                    }
                    self.advance();
                    for _ in 0..opens {
                        self.advance();
                    }
                    let folded = Self::negative_integer_text(&text, hex)?;
                    return Ok(apply_unary_ops(ops, folded));
                }
                counted += 1;
                ops.push(UnaryOp::Minus);
            } else if self.eat_punct(Punct::Tilde) {
                counted += 1;
                ops.push(UnaryOp::BitNot);
            } else {
                break;
            }
            if counted >= MAX_EXPR_DEPTH {
                return Err(Error::Message(
                    "Expression tree is too large (maximum depth 1000)".to_owned(),
                ));
            }
            if ops.len() > MAX_PAREN_RUN {
                return Err(Error::Message("Recursion limit".to_owned()));
            }
        }
        Ok(apply_unary_ops(ops, self.parse_primary()?))
    }

    /// Number of leading parentheses that can be stripped at once.
    ///
    /// The token at `pos - 1` is an already consumed `(`. When the matching
    /// closes form one consecutive run at the end, every open but the
    /// innermost is redundant, so parsing them all at once keeps pure
    /// nesting like `((((1))))` from recursing per level.
    fn paren_run(&self) -> Option<usize> {
        let start = self.pos - 1;
        // The already consumed LParen at `start` was moved out by `advance`.
        let mut opens = 1;
        while matches!(
            self.tokens.get(start + opens).map(|token| &token.kind),
            Some(TokenKind::Punct(Punct::LParen))
        ) {
            opens += 1;
        }
        if opens < 2 {
            return None;
        }
        let mut depth = 1usize;
        let mut end = None;
        for (index, token) in self.tokens.iter().enumerate().skip(start + 1) {
            match token.kind {
                TokenKind::Punct(Punct::LParen) => depth += 1,
                TokenKind::Punct(Punct::RParen) => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(index);
                        break;
                    }
                }
                TokenKind::Eof => break,
                _ => {}
            }
        }
        let end = end?;
        if end + 1 < start + 2 * opens {
            return None;
        }
        for token in &self.tokens[(end + 1 - opens)..=end] {
            if !matches!(token.kind, TokenKind::Punct(Punct::RParen)) {
                return None;
            }
        }
        let mut depth = opens;
        for token in &self.tokens[(start + opens)..(end + 1 - opens)] {
            match token.kind {
                TokenKind::Punct(Punct::LParen) => depth += 1,
                TokenKind::Punct(Punct::RParen) => {
                    depth -= 1;
                    if depth < opens {
                        return None;
                    }
                }
                _ => {}
            }
        }
        Some(opens)
    }

    /// Looks ahead for `((...9223372036854775808...))` after a unary `-`.
    ///
    /// SQLite's grammar makes parentheses transparent, so the sign folds
    /// through them. Returns the number of opening parentheses and the
    /// literal when the whole run is just parentheses around one literal.
    fn parenthesized_integer_text(&self) -> Option<(usize, String, bool)> {
        let mut opens = 0;
        while matches!(self.peek_at(opens), TokenKind::Punct(Punct::LParen)) {
            opens += 1;
        }
        let TokenKind::IntegerText { text, hex } = self.peek_at(opens).clone() else {
            return None;
        };
        for offset in 1..=opens {
            if !matches!(
                self.peek_at(opens + offset),
                TokenKind::Punct(Punct::RParen)
            ) {
                return None;
            }
        }
        Some((opens, text, hex))
    }

    /// A wide integer literal with no sign in front of it.
    fn integer_text_expr(text: &str, hex: bool) -> Result<Expr> {
        if hex {
            let digits: String = text[2..].chars().filter(|c| *c != '_').collect();
            let significant = digits.trim_start_matches('0');
            let value = u64::from_str_radix(significant, 16).ok();
            match value {
                Some(value) if significant.len() <= 16 => {
                    Ok(Expr::Literal(Literal::Integer(value as i64)))
                }
                _ if significant.is_empty() => Ok(Expr::Literal(Literal::Integer(0))),
                _ => Err(Error::Message(format!("hex literal too big: {text}"))),
            }
        } else {
            let digits: String = text.chars().filter(|c| *c != '_').collect();
            let value = digits
                .parse::<f64>()
                .map_err(|_| Error::Message(format!("unrecognized token: \"{text}\"")))?;
            Ok(Expr::Literal(Literal::Real(value)))
        }
    }

    /// The literal after a unary `-` when it does not fit in `i64`.
    ///
    /// Mirrors SQLite's `codeInteger`: a negated hexadecimal literal whose
    /// wrapped value is `i64::MIN` (or that has too many digits) is an error,
    /// while `-9223372036854775808` is exactly `i64::MIN`.
    fn negative_integer_text(text: &str, hex: bool) -> Result<Expr> {
        if hex {
            let digits: String = text[2..].chars().filter(|c| *c != '_').collect();
            let significant = digits.trim_start_matches('0');
            let value = u64::from_str_radix(significant, 16).ok();
            match value {
                Some(value) if significant.len() <= 16 && value != i64::MIN as u64 => Ok(
                    Expr::Literal(Literal::Integer((value as i64).wrapping_neg())),
                ),
                _ => Err(Error::Message(format!("hex literal too big: -{text}"))),
            }
        } else {
            let digits: String = text.chars().filter(|c| *c != '_').collect();
            let magnitude = digits.trim_start_matches('0').parse::<u128>();
            if matches!(magnitude, Ok(9_223_372_036_854_775_808)) {
                return Ok(Expr::Literal(Literal::Integer(i64::MIN)));
            }
            let value = digits
                .parse::<f64>()
                .map_err(|_| Error::Message(format!("unrecognized token: \"{text}\"")))?;
            Ok(Expr::Literal(Literal::Real(-value)))
        }
    }

    #[allow(clippy::too_many_lines)]
    fn parse_primary(&mut self) -> Result<Expr> {
        match self.advance() {
            TokenKind::Integer(value) => Ok(Expr::Literal(Literal::Integer(value))),
            TokenKind::IntegerText { text, hex } => Self::integer_text_expr(&text, hex),
            TokenKind::Real(value) => Ok(Expr::Literal(Literal::Real(value))),
            TokenKind::String(value) => Ok(Expr::Literal(Literal::Text(value))),
            TokenKind::Blob(value) => Ok(Expr::Literal(Literal::Blob(value))),
            TokenKind::Parameter(token) => self.parameter_expr(token),
            TokenKind::Keyword(Keyword::Null) => Ok(Expr::Literal(Literal::Null)),
            TokenKind::Keyword(Keyword::True) => Ok(Expr::Literal(Literal::Integer(1))),
            TokenKind::Keyword(Keyword::False) => Ok(Expr::Literal(Literal::Integer(0))),
            TokenKind::Keyword(Keyword::Cast) => {
                self.expect_punct(Punct::LParen)?;
                let expr = self.parse_expr()?;
                self.expect_keyword(Keyword::As)?;
                let mut type_name = String::new();
                let mut depth = 0usize;
                loop {
                    match self.advance() {
                        TokenKind::Punct(Punct::RParen) if depth == 0 => break,
                        TokenKind::Punct(Punct::LParen) => {
                            depth += 1;
                            type_name.push('(');
                        }
                        TokenKind::Punct(Punct::RParen) => {
                            depth -= 1;
                            type_name.push(')');
                        }
                        TokenKind::Punct(Punct::Comma) => type_name.push(','),
                        TokenKind::Ident(name) => type_name.push_str(&name),
                        TokenKind::Keyword(keyword) => {
                            type_name.push_str(keyword.identifier_text().unwrap_or(""));
                        }
                        TokenKind::Integer(value) => type_name.push_str(&value.to_string()),
                        TokenKind::IntegerText { text, .. } => type_name.push_str(&text),
                        TokenKind::Eof => return self.syntax("unterminated CAST"),
                        other => {
                            return self.syntax(format!("unexpected token in CAST: {other:?}"));
                        }
                    }
                }
                Ok(Expr::Cast {
                    expr: Box::new(expr),
                    type_name,
                })
            }
            TokenKind::Keyword(Keyword::Case) => self.parse_case_expr(),
            TokenKind::Keyword(Keyword::Exists) => {
                self.expect_punct(Punct::LParen)?;
                let query = self.parse_expr_subquery()?;
                self.expect_punct(Punct::RParen)?;
                Ok(Expr::Exists {
                    subquery: Box::new(query),
                    not: false,
                })
            }
            TokenKind::Keyword(Keyword::Like)
                if matches!(self.peek(), TokenKind::Punct(Punct::LParen)) =>
            {
                self.advance();
                self.parse_function_call("like".to_owned())
            }
            TokenKind::Keyword(Keyword::Glob)
                if matches!(self.peek(), TokenKind::Punct(Punct::LParen)) =>
            {
                self.advance();
                self.parse_function_call("glob".to_owned())
            }
            TokenKind::Keyword(Keyword::If)
                if matches!(self.peek(), TokenKind::Punct(Punct::LParen)) =>
            {
                self.advance();
                self.parse_function_call("if".to_owned())
            }
            TokenKind::Keyword(keyword) => match keyword.identifier_text() {
                Some(name) => Ok(Expr::Column {
                    table: None,
                    name: name.to_owned(),
                }),
                None => self.syntax_near_consumed(&TokenKind::Keyword(keyword)),
            },
            TokenKind::Ident(name) => {
                let quoted = self.consumed_token_is_quoted();
                if is_reserved_isnull(&name) {
                    return self.syntax(format!("near \"{name}\": syntax error"));
                }
                if !quoted
                    && name.eq_ignore_ascii_case("raise")
                    && matches!(self.peek(), TokenKind::Punct(Punct::LParen))
                {
                    if !self.in_trigger {
                        return Err(Error::Message(
                            "RAISE() may only be used within a trigger-program".to_owned(),
                        ));
                    }
                    self.advance();
                    let word = match self.advance() {
                        // ROLLBACK is a keyword; the other actions are bare words.
                        TokenKind::Keyword(Keyword::Rollback) => "ROLLBACK".to_owned(),
                        TokenKind::Ident(word) => word,
                        other => {
                            return self
                                .syntax(format!("expected a RAISE action, found {other:?}"));
                        }
                    };
                    let action = match word.to_ascii_uppercase().as_str() {
                        "IGNORE" => RaiseAction::Ignore,
                        "ABORT" => RaiseAction::Abort,
                        "FAIL" => RaiseAction::Fail,
                        "ROLLBACK" => RaiseAction::Rollback,
                        _ => return self.syntax(format!("unknown RAISE action: {word}")),
                    };
                    let message = if self.eat_punct(Punct::Comma) {
                        if action == RaiseAction::Ignore {
                            return self.syntax("near \",\": syntax error");
                        }
                        Some(Box::new(self.parse_expr()?))
                    } else {
                        None
                    };
                    self.expect_punct(Punct::RParen)?;
                    if action != RaiseAction::Ignore && message.is_none() {
                        return self.syntax("RAISE() with an action requires a message");
                    }
                    return Ok(Expr::Raise { action, message });
                }
                if self.eat_punct(Punct::LParen) {
                    self.parse_function_call(name)
                } else if self.eat_punct(Punct::Dot) {
                    let column = self.ident()?;
                    if self.eat_punct(Punct::Dot) {
                        // schema.table.column: the schema is implicit in the
                        // FROM clause, so keep the table qualifier and column.
                        let name = self.ident()?;
                        Ok(Expr::Column {
                            table: Some(column),
                            name,
                        })
                    } else {
                        Ok(Expr::Column {
                            table: Some(name),
                            name: column,
                        })
                    }
                } else if !quoted && is_current_time_function(&name) {
                    Ok(Expr::Function {
                        name: name.to_ascii_lowercase(),
                        args: Vec::new(),
                        distinct: false,
                        order_by: Vec::new(),
                    })
                } else {
                    Ok(Expr::Column { table: None, name })
                }
            }
            TokenKind::Punct(Punct::LParen) => {
                if self.peek_is_keyword(Keyword::Select) || self.peek_is_keyword(Keyword::With) {
                    let query = self.parse_expr_subquery()?;
                    self.expect_punct(Punct::RParen)?;
                    Ok(Expr::Subquery(Box::new(query)))
                } else {
                    // Pure nested parentheses are collapsed into one level.
                    let closes = self.paren_run().unwrap_or(1);
                    if closes > MAX_PAREN_RUN {
                        return Err(Error::Message("Recursion limit".to_owned()));
                    }
                    let select_at = matches!(
                        self.peek_at(closes - 1),
                        TokenKind::Keyword(Keyword::Select | Keyword::With)
                    );
                    for _ in 1..closes {
                        self.advance();
                    }
                    if select_at {
                        let query = self.parse_expr_subquery()?;
                        for _ in 0..closes {
                            self.expect_punct(Punct::RParen)?;
                        }
                        return Ok(Expr::Subquery(Box::new(query)));
                    }
                    let expr = self.parse_expr()?;
                    if self.eat_punct(Punct::Comma) {
                        let mut items = vec![expr];
                        loop {
                            items.push(self.parse_expr()?);
                            if !self.eat_punct(Punct::Comma) {
                                break;
                            }
                        }
                        for _ in 0..closes {
                            self.expect_punct(Punct::RParen)?;
                        }
                        Ok(Expr::Row(items))
                    } else {
                        for _ in 0..closes {
                            self.expect_punct(Punct::RParen)?;
                        }
                        Ok(expr)
                    }
                }
            }
            other => self.syntax_near_consumed(&other),
        }
    }

    /// Numbers a parameter and turns it into an AST node.
    fn parameter_expr(&mut self, token: ParameterToken) -> Result<Expr> {
        const MAX_VARIABLE: u32 = 32766;
        let (index, kind) = match token {
            ParameterToken::Question => {
                let next = self.max_param.saturating_add(1);
                if next > MAX_VARIABLE {
                    return Err(Error::Syntax {
                        message: "too many SQL variables".to_owned(),
                        offset: self.input.len(),
                    });
                }
                self.max_param = next;
                (next, ParameterKind::Question)
            }
            ParameterToken::Numbered(index) => {
                if index == 0 || index > MAX_VARIABLE {
                    return Err(Error::Syntax {
                        message: "variable number must be between ?1 and ?32766".to_owned(),
                        offset: self.input.len(),
                    });
                }
                self.max_param = self.max_param.max(index);
                (index, ParameterKind::Numbered(index))
            }
            ParameterToken::Named { sigil, name } => {
                let key = format!("{sigil}{name}");
                let index = if let Some(&index) = self.named_params.get(&key) {
                    index
                } else {
                    let next = self.max_param.saturating_add(1);
                    if next > MAX_VARIABLE {
                        return Err(Error::Syntax {
                            message: "too many SQL variables".to_owned(),
                            offset: self.input.len(),
                        });
                    }
                    self.max_param = next;
                    self.named_params.insert(key, next);
                    next
                };
                (index, ParameterKind::Named { sigil, name })
            }
        };
        Ok(Expr::Parameter(ParameterRef { index, kind }))
    }

    /// Parses a scalar/IN/EXISTS subquery, which contributes to SQLite's
    /// cumulative expression height.
    fn parse_expr_subquery(&mut self) -> Result<Query> {
        self.select_depth += 1;
        if self.select_depth > MAX_SELECT_NESTING {
            self.select_depth -= 1;
            return Err(Error::Message(
                "Expression tree is too large (maximum depth 1000)".to_owned(),
            ));
        }
        let result = self.parse_subquery_body();
        self.select_depth -= 1;
        result
    }

    /// Parses a subquery in a FROM clause.
    fn parse_from_subquery(&mut self) -> Result<Query> {
        self.from_depth += 1;
        if self.from_depth > MAX_FROM_SUBQUERY_NESTING {
            self.from_depth -= 1;
            return Err(Error::Message("Recursion limit".to_owned()));
        }
        let result = self.parse_subquery_body();
        self.from_depth -= 1;
        result
    }

    /// Parses any other subquery (CTE, INSERT, view, table).
    fn parse_subquery_body(&mut self) -> Result<Query> {
        self.subquery_depth += 1;
        if self.subquery_depth > MAX_SUBQUERY_NESTING {
            self.subquery_depth -= 1;
            return Err(Error::Message("Recursion limit".to_owned()));
        }
        let result = (|| match self.parse_select_statement()? {
            Statement::Select(select) => Ok(Query::Select(select)),
            Statement::Compound(compound) => Ok(Query::Compound(compound)),
            _ => self.syntax("expected a SELECT"),
        })();
        self.subquery_depth -= 1;
        result
    }

    /// Parses a `CASE ... END` expression with a nesting guard.
    fn parse_case_expr(&mut self) -> Result<Expr> {
        self.case_depth += 1;
        if self.case_depth > MAX_CASE_NESTING {
            self.case_depth -= 1;
            return Err(Error::Message("Recursion limit".to_owned()));
        }
        let result = (|| {
            let base = if self.peek_is_keyword(Keyword::When) {
                None
            } else {
                Some(Box::new(self.parse_expr()?))
            };
            let mut whens = Vec::new();
            while self.eat_keyword(Keyword::When) {
                let condition = self.parse_expr()?;
                self.expect_keyword(Keyword::Then)?;
                let result = self.parse_expr()?;
                whens.push((condition, result));
            }
            let else_expr = if self.eat_keyword(Keyword::Else) {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            self.expect_keyword(Keyword::End)?;
            Ok(Expr::Case {
                base,
                whens,
                else_expr,
            })
        })();
        self.case_depth -= 1;
        result
    }

    /// Parses a function call whose opening parenthesis was already consumed.
    fn parse_function_call(&mut self, name: String) -> Result<Expr> {
        self.function_depth += 1;
        if self.function_depth > MAX_FUNCTION_NESTING {
            self.function_depth -= 1;
            return Err(Error::Message("Recursion limit".to_owned()));
        }
        let result = self.parse_function_call_body(name);
        self.function_depth -= 1;
        result
    }

    fn parse_function_call_body(&mut self, name: String) -> Result<Expr> {
        // CURRENT_DATE and friends take no parentheses.
        if is_current_time_function(&name) {
            return self.syntax("near \"(\": syntax error");
        }
        let distinct = self.eat_keyword(Keyword::Distinct);
        // `ALL` is the default aggregate mode. It is accepted anywhere
        // `DISTINCT` could appear, but not after it, and `*` cannot follow it.
        let all = !distinct && self.eat_keyword(Keyword::All);
        let mut args = Vec::new();
        let mut order_by = Vec::new();
        if !self.eat_punct(Punct::RParen) {
            if self.eat_punct(Punct::Star) {
                if distinct || all {
                    return self.syntax("near \"*\": syntax error");
                }
                args.push(Expr::Column {
                    table: None,
                    name: "*".to_owned(),
                });
            } else {
                args.push(self.parse_expr()?);
                while self.eat_punct(Punct::Comma) {
                    args.push(self.parse_expr()?);
                }
            }
            if self.eat_keyword(Keyword::Order) {
                self.expect_keyword(Keyword::By)?;
                order_by.push(self.parse_order_term()?);
                while self.eat_punct(Punct::Comma) {
                    order_by.push(self.parse_order_term()?);
                }
            }
            self.expect_punct(Punct::RParen)?;
        }
        check_function_args(&name, args.len())?;
        let function = Expr::Function {
            name,
            args,
            distinct,
            order_by,
        };
        self.parse_function_suffix(function)
    }

    /// Parses `[FILTER (WHERE ...)] [OVER ...]` after a function call.
    fn parse_function_suffix(&mut self, function: Expr) -> Result<Expr> {
        let filter = if self.peek_is_word("filter")
            && matches!(self.peek_at(1), TokenKind::Punct(Punct::LParen))
            && self.peek_at_is_keyword(2, Keyword::Where)
        {
            self.advance(); // FILTER
            self.advance(); // (
            self.expect_keyword(Keyword::Where)?;
            let expr = self.parse_expr()?;
            self.expect_punct(Punct::RParen)?;
            Some(Box::new(expr))
        } else {
            None
        };
        if self.eat_word("over") {
            let window = self.parse_window_spec()?;
            return Ok(Expr::Window {
                function: Box::new(function),
                filter,
                window,
            });
        }
        if let Some(filter) = filter {
            return Ok(Expr::Filter {
                function: Box::new(function),
                filter,
            });
        }
        Ok(function)
    }

    /// Parses what follows `OVER`: a window name or a parenthesized spec.
    fn parse_window_spec(&mut self) -> Result<WindowSpec> {
        if self.eat_punct(Punct::LParen) {
            let spec = self.parse_window_body()?;
            self.expect_punct(Punct::RParen)?;
            Ok(spec)
        } else {
            Ok(WindowSpec {
                base: Some(self.ident()?),
                ..WindowSpec::default()
            })
        }
    }

    /// Parses the definitions of a `WINDOW name AS (...), ...` clause.
    fn parse_window_defs(&mut self) -> Result<Vec<WindowDef>> {
        let mut defs = Vec::new();
        loop {
            let name = self.ident()?;
            self.expect_keyword(Keyword::As)?;
            self.expect_punct(Punct::LParen)?;
            let spec = self.parse_window_body()?;
            self.expect_punct(Punct::RParen)?;
            defs.push(WindowDef { name, spec });
            if !self.eat_punct(Punct::Comma) {
                break;
            }
        }
        Ok(defs)
    }

    /// Parses the inside of a parenthesized window specification.
    fn parse_window_body(&mut self) -> Result<WindowSpec> {
        let mut spec = WindowSpec::default();
        if matches!(self.peek(), TokenKind::Ident(_))
            && !["partition", "order", "rows", "range", "groups"]
                .iter()
                .any(|word| self.peek_is_word(word))
        {
            spec.base = Some(self.ident()?);
        }
        if self.eat_word("partition") {
            self.expect_keyword(Keyword::By)?;
            spec.partition_by.push(self.parse_expr()?);
            while self.eat_punct(Punct::Comma) {
                spec.partition_by.push(self.parse_expr()?);
            }
        }
        if self.eat_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            spec.order_by.push(self.parse_order_term()?);
            while self.eat_punct(Punct::Comma) {
                spec.order_by.push(self.parse_order_term()?);
            }
        }
        if self.peek_is_word("rows") || self.peek_is_word("range") || self.peek_is_word("groups") {
            spec.frame = Some(self.parse_frame_spec()?);
        } else if self.peek_is_word("exclude") {
            return self.syntax("EXCLUDE requires a frame specification");
        }
        Ok(spec)
    }

    /// Parses `ROWS|RANGE|GROUPS ... [EXCLUDE ...]`.
    fn parse_frame_spec(&mut self) -> Result<FrameSpec> {
        let units = if self.eat_word("rows") {
            FrameUnits::Rows
        } else if self.eat_word("range") {
            FrameUnits::Range
        } else {
            self.expect_word("groups")?;
            FrameUnits::Groups
        };
        let (start, end) = if self.eat_keyword(Keyword::Between) {
            let start = self.parse_frame_bound()?;
            self.expect_keyword(Keyword::And)?;
            let end = self.parse_frame_bound()?;
            (start, end)
        } else {
            let start = self.parse_frame_bound()?;
            (start, FrameBound::CurrentRow)
        };
        if matches!(start, FrameBound::UnboundedFollowing) {
            return self.syntax("near \"FOLLOWING\": syntax error");
        }
        if matches!(end, FrameBound::UnboundedPreceding) {
            return self.syntax("near \"PRECEDING\": syntax error");
        }
        if start.rank() > end.rank() {
            return Err(Error::Message("unsupported frame specification".to_owned()));
        }
        let exclude = if self.eat_word("exclude") {
            if self.eat_word("no") {
                self.expect_word("others")?;
                FrameExclude::NoOthers
            } else if self.eat_word("current") {
                self.expect_word("row")?;
                FrameExclude::CurrentRow
            } else if self.eat_word("group") || self.eat_keyword(Keyword::Group) {
                FrameExclude::Group
            } else if self.eat_word("ties") {
                FrameExclude::Ties
            } else {
                return self.syntax("expected NO OTHERS, CURRENT ROW, GROUP or TIES after EXCLUDE");
            }
        } else {
            FrameExclude::NoOthers
        };
        Ok(FrameSpec {
            units,
            start,
            end,
            exclude,
        })
    }

    /// Parses one end of a frame: `UNBOUNDED ...`, `CURRENT ROW` or
    /// `expr PRECEDING|FOLLOWING`.
    fn parse_frame_bound(&mut self) -> Result<FrameBound> {
        if self.eat_word("unbounded") {
            if self.eat_word("preceding") {
                Ok(FrameBound::UnboundedPreceding)
            } else if self.eat_word("following") {
                Ok(FrameBound::UnboundedFollowing)
            } else {
                self.syntax("expected PRECEDING or FOLLOWING after UNBOUNDED")
            }
        } else if self.eat_word("current") {
            self.expect_word("row")?;
            Ok(FrameBound::CurrentRow)
        } else {
            // Offset expressions stop before `AND` so BETWEEN separates the
            // two bounds.
            let expr = self.parse_additive()?;
            if self.eat_word("preceding") {
                Ok(FrameBound::Preceding(Box::new(expr)))
            } else if self.eat_word("following") {
                Ok(FrameBound::Following(Box::new(expr)))
            } else {
                self.syntax("expected PRECEDING or FOLLOWING")
            }
        }
    }

    fn finish_like(&mut self, expr: Expr, pattern: Expr) -> Result<Expr> {
        let escape = if self.eat_keyword(Keyword::Escape) {
            Some(Box::new(self.parse_relational()?))
        } else {
            None
        };
        Ok(Expr::Like {
            expr: Box::new(expr),
            pattern: Box::new(pattern),
            escape,
        })
    }

    fn finish_in(&mut self, left: Expr, not: bool) -> Result<Expr> {
        if !matches!(self.peek(), TokenKind::Punct(Punct::LParen)) {
            let (schema, name) = self.qualified_name()?;
            let table = match schema {
                Some(schema) => format!("{schema}.{name}"),
                None => name,
            };
            let function_args = if self.eat_punct(Punct::LParen) {
                let mut args = Vec::new();
                if !self.eat_punct(Punct::RParen) {
                    args.push(self.parse_expr()?);
                    while self.eat_punct(Punct::Comma) {
                        args.push(self.parse_expr()?);
                    }
                    self.expect_punct(Punct::RParen)?;
                }
                Some(args)
            } else {
                None
            };
            return Ok(Expr::InTable {
                expr: Box::new(left),
                table,
                function_args,
                not,
            });
        }
        match self.parse_in_target()? {
            InTarget::List(list) => Ok(Expr::InList {
                expr: Box::new(left),
                list,
                not,
            }),
            InTarget::Subquery(select) => Ok(Expr::InSubquery {
                expr: Box::new(left),
                subquery: Box::new(select),
                not,
            }),
        }
    }

    fn parse_in_target(&mut self) -> Result<InTarget> {
        self.expect_punct(Punct::LParen)?;
        if self.peek_is_keyword(Keyword::Select) || self.peek_is_keyword(Keyword::With) {
            let select = self.parse_expr_subquery()?;
            self.expect_punct(Punct::RParen)?;
            return Ok(InTarget::Subquery(select));
        }
        if self.peek_is_keyword(Keyword::Values) {
            let rows = self.parse_values_rows()?;
            self.expect_punct(Punct::RParen)?;
            return Ok(InTarget::Subquery(Query::Select(Select::values(rows))));
        }
        let mut list = Vec::new();
        if !self.eat_punct(Punct::RParen) {
            list.push(self.parse_expr()?);
            while self.eat_punct(Punct::Comma) {
                list.push(self.parse_expr()?);
            }
            self.expect_punct(Punct::RParen)?;
        }
        Ok(InTarget::List(list))
    }

    #[allow(clippy::too_many_lines, clippy::match_same_arms)]
    fn parse_create_table(&mut self) -> Result<CreateTableParsed> {
        self.expect_keyword(Keyword::Create)?;
        let temp = self.eat_keyword(Keyword::Temp) || self.eat_keyword(Keyword::Temporary);
        self.expect_keyword(Keyword::Table)?;
        let if_not_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let (schema, name) = self.create_table_qualified_name()?;
        let schema = temporary_schema(schema, temp, "table")?;
        if self.eat_keyword(Keyword::As) {
            let select = Box::new(self.parse_subquery_body()?);
            let sql = self.input.trim().trim_end_matches(';').trim().to_owned();
            let sql = stored_sql(&sql, &name, schema.as_deref());
            return Ok(CreateTableParsed::As(CreateTableAs {
                name,
                schema,
                if_not_exists,
                temp,
                select,
                sql,
            }));
        }
        self.expect_punct(Punct::LParen)?;

        // Split the column list on top-level commas, keeping token spans so
        // CHECK constraint source text can be recovered verbatim.
        let mut segments: Vec<Vec<Token>> = vec![Vec::new()];
        let mut depth = 1usize;
        loop {
            let start = self.start();
            let end = self.tokens[self.pos].end;
            match self.advance() {
                TokenKind::Eof => return self.syntax("incomplete input"),
                TokenKind::Punct(Punct::LParen) => {
                    depth += 1;
                    segments
                        .last_mut()
                        .expect("segments is never empty")
                        .push(Token {
                            kind: TokenKind::Punct(Punct::LParen),
                            start,
                            end,
                        });
                }
                TokenKind::Punct(Punct::RParen) => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    segments
                        .last_mut()
                        .expect("segments is never empty")
                        .push(Token {
                            kind: TokenKind::Punct(Punct::RParen),
                            start,
                            end,
                        });
                }
                TokenKind::Punct(Punct::Comma) if depth == 1 => segments.push(Vec::new()),
                other => segments
                    .last_mut()
                    .expect("segments is never empty")
                    .push(Token {
                        kind: other,
                        start,
                        end,
                    }),
            }
        }

        let mut pending: Vec<PendingColumn> = Vec::new();
        let mut table_pk: Vec<String> = Vec::new();
        let mut primary_key: Vec<IndexedColumn> = Vec::new();
        let mut table_constraints: Vec<PendingConstraint> = Vec::new();
        let mut pending_foreign_keys: Vec<PendingForeignKey> = Vec::new();
        let mut not_null: Vec<usize> = Vec::new();
        let mut defaults: Vec<(usize, Expr)> = Vec::new();
        let mut checks: Vec<CheckConstraint> = Vec::new();
        let mut column_autoincrement: Option<usize> = None;
        let table_pk_autoincrement = false;

        let segment_count = segments.len();
        for (segment_index, mut segment_tokens) in segments.into_iter().enumerate() {
            let mut segment: Vec<TokenKind> = segment_tokens
                .iter()
                .map(|token| token.kind.clone())
                .collect();
            // `CONSTRAINT name <constraint>`: skip only the name.
            let mut constraint_name = None;
            if matches!(
                segment.first(),
                Some(TokenKind::Keyword(Keyword::Constraint))
            ) && segment.len() > 2
            {
                constraint_name = token_identifier(&segment[1]);
                segment.drain(..2);
                segment_tokens.drain(..2);
            }
            let Some(first) = segment.first() else {
                // An empty entry means `()`, a leading comma or a trailing
                // comma; SQLite reports the separator it ran into.
                return if segment_index + 1 < segment_count {
                    self.syntax("near \",\": syntax error")
                } else {
                    self.syntax("near \")\": syntax error")
                };
            };
            if let Some(position) = segment
                .iter()
                .position(|token| matches!(token, TokenKind::Parameter(_)))
            {
                let TokenKind::Parameter(parameter) = &segment[position] else {
                    unreachable!("position found a parameter token")
                };
                // The nearest preceding DEFAULT, CHECK or AS decides the
                // message, matching SQLite's errors.
                let context = segment[..position]
                    .iter()
                    .rev()
                    .find_map(|token| match token {
                        TokenKind::Keyword(Keyword::Check) => Some("check"),
                        TokenKind::Keyword(Keyword::Default) => Some("default"),
                        TokenKind::Keyword(Keyword::As | Keyword::Generated) => Some("generated"),
                        _ => None,
                    });
                match context {
                    Some("check") => {
                        return Err(Error::Message(
                            "parameters prohibited in CHECK constraints".to_owned(),
                        ));
                    }
                    Some("generated") => {
                        return Err(Error::Message(
                            "parameters prohibited in generated columns".to_owned(),
                        ));
                    }
                    _ => {}
                }
                return Err(Error::Syntax {
                    message: format!("near \"{}\": syntax error", parameter_text(parameter)),
                    offset: self.start(),
                });
            }
            match first {
                TokenKind::Keyword(Keyword::Constraint) => {}
                TokenKind::Keyword(Keyword::Primary) => {
                    let columns = indexed_columns(&segment)?;
                    if segment
                        .iter()
                        .any(|token| matches!(token, TokenKind::Keyword(Keyword::Autoincrement)))
                    {
                        // AUTOINCREMENT is a column constraint only.
                        return self.syntax("near \"AUTOINCREMENT\": syntax error");
                    }
                    if table_pk.is_empty() {
                        table_pk.extend(columns.iter().map(|column| column.name.clone()));
                    }
                    table_constraints.push(PendingConstraint {
                        origin: IndexOrigin::PrimaryKey,
                        columns,
                    });
                }
                TokenKind::Keyword(Keyword::Unique) => {
                    table_constraints.push(PendingConstraint {
                        origin: IndexOrigin::Unique,
                        columns: indexed_columns(&segment)?,
                    });
                }
                TokenKind::Keyword(Keyword::Foreign) => {
                    if let Some(foreign) = parse_table_foreign_key(&segment) {
                        pending_foreign_keys.push(foreign);
                    }
                }
                TokenKind::Keyword(Keyword::Check) => {
                    checks.extend(parse_checks(
                        &segment_tokens,
                        self.input,
                        constraint_name.take(),
                    ));
                }
                other => {
                    let Some(name) = token_identifier(other) else {
                        continue;
                    };
                    if is_reserved_isnull(&name) {
                        return self.syntax(format!("near \"{name}\": syntax error"));
                    }
                    let mut index = 1;
                    let mut type_tokens = Vec::new();
                    while index < segment.len() {
                        match &segment[index] {
                            TokenKind::Keyword(
                                Keyword::Primary
                                | Keyword::Not
                                | Keyword::Unique
                                | Keyword::Check
                                | Keyword::Default
                                | Keyword::Collate
                                | Keyword::References
                                | Keyword::Generated
                                | Keyword::Constraint
                                | Keyword::As
                                | Keyword::Autoincrement
                                | Keyword::On,
                            ) => break,
                            token => {
                                type_tokens.push(token.clone());
                                index += 1;
                            }
                        }
                    }
                    // SQLite only makes a column a rowid alias when its type
                    // is exactly INTEGER.
                    // SQLite compares the declared type text, so a quoted
                    // "INTEGER" counts too.
                    validate_column_conflict_clauses(&segment_tokens[index..])?;
                    let integer_type = type_tokens.len() == 1
                        && type_tokens
                            .first()
                            .is_some_and(|token| token_text(token).eq_ignore_ascii_case("integer"));
                    let column_pk = segment[index..].windows(2).any(|window| {
                        matches!(window[0], TokenKind::Keyword(Keyword::Primary))
                            && matches!(window[1], TokenKind::Keyword(Keyword::Key))
                    });
                    let pk_descending = segment[index..].windows(3).any(|window| {
                        matches!(window[0], TokenKind::Keyword(Keyword::Primary))
                            && matches!(window[1], TokenKind::Keyword(Keyword::Key))
                            && matches!(window[2], TokenKind::Keyword(Keyword::Desc))
                    });
                    let column_unique = segment[index..]
                        .iter()
                        .any(|token| matches!(token, TokenKind::Keyword(Keyword::Unique)));
                    let autoincrement = segment[index..]
                        .iter()
                        .any(|token| matches!(token, TokenKind::Keyword(Keyword::Autoincrement)));
                    if autoincrement {
                        if !column_pk {
                            return self.syntax("near AUTOINCREMENT: syntax error");
                        }
                        // `AUTOINCREMENT` must end the constraint.
                        let position = segment[index..]
                            .iter()
                            .position(|token| {
                                matches!(token, TokenKind::Keyword(Keyword::Autoincrement))
                            })
                            .unwrap_or(0);
                        let invalid =
                            segment[index + position + 1..]
                                .iter()
                                .any(|token| match token {
                                    TokenKind::Keyword(
                                        Keyword::Asc | Keyword::Desc | Keyword::On,
                                    ) => true,
                                    TokenKind::Ident(name) => name.eq_ignore_ascii_case("conflict"),
                                    _ => false,
                                });
                        if invalid {
                            return self.syntax("near \"AUTOINCREMENT\": syntax error");
                        }
                    }
                    let mut collation = None;
                    for window in segment[index..].windows(2) {
                        if matches!(window[0], TokenKind::Keyword(Keyword::Collate)) {
                            collation = token_identifier(&window[1]);
                            break;
                        }
                    }
                    let generated = parse_generated(&name, &segment[index..])?;
                    let column_index = pending.len();
                    if autoincrement {
                        column_autoincrement = Some(column_index);
                    }
                    if column_pk {
                        primary_key.push(IndexedColumn {
                            column: column_index,
                            collation: collation.clone(),
                            descending: pk_descending,
                        });
                    }
                    if segment[index..].windows(2).any(|window| {
                        matches!(window[0], TokenKind::Keyword(Keyword::Not))
                            && matches!(window[1], TokenKind::Keyword(Keyword::Null))
                    }) {
                        not_null.push(column_index);
                    }
                    if let Some(default) = parse_default(&segment)? {
                        defaults.push((column_index, default));
                    }
                    checks.extend(parse_checks(&segment_tokens, self.input, None));
                    if let Some(foreign) = parse_column_foreign_key(&segment[index..], &name) {
                        pending_foreign_keys.push(foreign);
                    }
                    pending.push(PendingColumn {
                        name,
                        integer_type,
                        column_pk,
                        pk_descending,
                        column_unique,
                        collation,
                        type_name: if type_tokens.is_empty() {
                            None
                        } else {
                            Some(type_tokens.iter().map(token_text).collect())
                        },
                        generated,
                    });
                }
            }
        }

        let single_table_pk = if table_pk.len() == 1 {
            table_pk.first()
        } else {
            None
        };
        if pending.len() > MAX_COLUMN {
            return Err(Error::Message(format!("too many columns on {name}")));
        }
        let column_names: Vec<String> = pending.iter().map(|column| column.name.clone()).collect();
        let mut columns: Vec<ColumnDef> = Vec::with_capacity(pending.len());
        let mut auto_indexes: Vec<AutoIndex> = Vec::new();
        for (index, column) in pending.into_iter().enumerate() {
            let table_pk_match =
                single_table_pk.is_some_and(|name| name.eq_ignore_ascii_case(&column.name));
            let rowid_alias = column.integer_type
                && ((column.column_pk && !column.pk_descending) || table_pk_match);
            if column.column_pk && !rowid_alias {
                add_auto_index(
                    &mut auto_indexes,
                    AutoIndex {
                        columns: vec![IndexedColumn {
                            column: index,
                            collation: column.collation.clone(),
                            descending: column.pk_descending,
                        }],
                        origin: IndexOrigin::PrimaryKey,
                    },
                );
            }
            if column.column_unique {
                add_auto_index(
                    &mut auto_indexes,
                    AutoIndex {
                        columns: vec![IndexedColumn {
                            column: index,
                            collation: column.collation.clone(),
                            descending: false,
                        }],
                        origin: IndexOrigin::Unique,
                    },
                );
            }
            columns.push(ColumnDef {
                name: column.name,
                rowid_alias,
                collation: column.collation,
                type_name: column.type_name,
                generated: column.generated,
            });
        }
        for constraint in table_constraints {
            let mut indexed = Vec::with_capacity(constraint.columns.len());
            for pending_column in constraint.columns {
                let Some(index) = column_names
                    .iter()
                    .position(|name| name.eq_ignore_ascii_case(&pending_column.name))
                else {
                    return Err(Error::NoSuchColumn(pending_column.name));
                };
                let collation = pending_column
                    .collation
                    .or_else(|| columns[index].collation.clone());
                indexed.push(IndexedColumn {
                    column: index,
                    collation,
                    descending: pending_column.descending,
                });
            }
            // A single-column table-level PRIMARY KEY on an INTEGER column is
            // the rowid alias, so it gets no automatic index.
            if constraint.origin == IndexOrigin::PrimaryKey {
                // Recorded even for the alias: WITHOUT ROWID uses it as its
                // storage key.
                primary_key.clone_from(&indexed);
                if indexed.len() == 1 && columns[indexed[0].column].rowid_alias {
                    continue;
                }
            }
            add_auto_index(
                &mut auto_indexes,
                AutoIndex {
                    columns: indexed,
                    origin: constraint.origin,
                },
            );
        }

        let mut foreign_keys = Vec::with_capacity(pending_foreign_keys.len());
        for pending_fk in pending_foreign_keys {
            let mut child_columns = Vec::with_capacity(pending_fk.columns.len());
            for name in &pending_fk.columns {
                let Some(index) = column_names
                    .iter()
                    .position(|column| column.eq_ignore_ascii_case(name))
                else {
                    return Err(Error::NoSuchColumn(name.clone()));
                };
                child_columns.push(index);
            }
            if !pending_fk.parent_columns.is_empty()
                && pending_fk.parent_columns.len() != child_columns.len()
            {
                return Err(Error::Message(
                    "number of columns in foreign key does not match the number of columns \
                     in the referenced table"
                        .to_owned(),
                ));
            }
            foreign_keys.push(ForeignKey {
                columns: child_columns,
                parent_table: pending_fk.parent_table,
                parent_columns: pending_fk.parent_columns,
                on_delete: pending_fk.on_delete,
                on_update: pending_fk.on_update,
                match_type: pending_fk.match_type,
                deferrable: pending_fk.deferrable,
                initially_deferred: pending_fk.initially_deferred,
            });
        }

        let mut without_rowid = false;
        let mut strict = false;
        // Table options may appear in either order, separated by commas.
        loop {
            if self.eat_keyword(Keyword::Without) {
                match self.advance() {
                    TokenKind::Ident(name) if name.eq_ignore_ascii_case("rowid") => {
                        without_rowid = true;
                    }
                    _ => return self.syntax("expected ROWID after WITHOUT"),
                }
            } else if self.eat_keyword(Keyword::Strict) {
                strict = true;
            } else {
                break;
            }
            if self.eat_punct(Punct::Comma) {
                if !matches!(
                    self.peek(),
                    TokenKind::Keyword(Keyword::Without | Keyword::Strict)
                ) {
                    return self.syntax_near(&self.peek().clone());
                }
            } else if matches!(
                self.peek(),
                TokenKind::Keyword(Keyword::Without | Keyword::Strict)
            ) {
                return self.syntax_near(&self.peek().clone());
            } else {
                break;
            }
        }
        if without_rowid {
            for column in &mut columns {
                column.rowid_alias = false;
            }
            // An INTEGER PRIMARY KEY is not a rowid alias here, but the
            // parser skipped its automatic index while rowid_alias was still
            // set. Keep an entry for metadata (table_info's pk column)
            // without disturbing the numbering of UNIQUE autoindexes.
            if !primary_key.is_empty()
                && !auto_indexes
                    .iter()
                    .any(|auto| auto.origin == IndexOrigin::PrimaryKey)
            {
                auto_indexes.push(AutoIndex {
                    columns: primary_key.clone(),
                    origin: IndexOrigin::PrimaryKey,
                });
            }
        }

        let autoincrement_requested = column_autoincrement.is_some() || table_pk_autoincrement;
        if autoincrement_requested && without_rowid {
            return Err(Error::Constraint(
                "AUTOINCREMENT not allowed on WITHOUT ROWID tables".to_owned(),
            ));
        }
        if let Some(index) = column_autoincrement
            && !columns.get(index).is_some_and(|column| column.rowid_alias)
        {
            return Err(only_integer_pk());
        }
        if table_pk_autoincrement {
            let Some(name) = single_table_pk else {
                return Err(only_integer_pk());
            };
            let index = column_names
                .iter()
                .position(|column| column.eq_ignore_ascii_case(name))
                .ok_or_else(only_integer_pk)?;
            if !columns.get(index).is_some_and(|column| column.rowid_alias) {
                return Err(only_integer_pk());
            }
        }

        if strict {
            for pk in &primary_key {
                if !columns
                    .get(pk.column)
                    .is_some_and(|column| column.rowid_alias)
                    && !not_null.contains(&pk.column)
                {
                    not_null.push(pk.column);
                }
            }
        }

        let def = TableDef {
            columns,
            without_rowid,
            strict,
            primary_key,
            not_null,
            defaults,
            checks,
            auto_indexes,
            autoincrement: autoincrement_requested,
            foreign_keys,
        };
        validate_table_def(&name, &def)?;
        Ok(CreateTableParsed::Table(
            schema,
            name,
            def,
            if_not_exists,
            temp,
        ))
    }
}

fn only_integer_pk() -> Error {
    Error::Message("AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY".to_owned())
}

/// Validates a parsed table definition that the grammar alone cannot judge:
/// `STRICT` datatypes and generated-column restrictions.
fn validate_table_def(name: &str, def: &TableDef) -> Result<()> {
    if def.strict {
        for column in &def.columns {
            match column.type_name.as_deref() {
                None => {
                    return Err(Error::Message(format!(
                        "missing datatype for {name}.{}",
                        column.name
                    )));
                }
                Some(type_name) if !strict_type_name(type_name) => {
                    return Err(Error::Message(format!(
                        "unknown datatype for {name}.{}: \"{type_name}\"",
                        column.name
                    )));
                }
                Some(_) => {}
            }
        }
    }

    for (index, column) in def.columns.iter().enumerate() {
        if column.generated.is_none() {
            continue;
        }
        if def.defaults.iter().any(|(target, _)| *target == index) {
            return Err(Error::Message(
                "cannot use DEFAULT on a generated column".to_owned(),
            ));
        }
        if def.primary_key.iter().any(|pk| pk.column == index) {
            return Err(Error::Message(
                "generated columns cannot be part of the PRIMARY KEY".to_owned(),
            ));
        }
    }
    if !def.columns.is_empty() && def.columns.iter().all(|column| column.generated.is_some()) {
        return Err(Error::Message(
            "must have at least one non-generated column".to_owned(),
        ));
    }
    for column in &def.columns {
        if let Some(generated) = &column.generated {
            validate_generated_expr(def, &generated.expr)?;
        }
    }
    if let Err(column) = def.generated_order() {
        return Err(Error::Message(format!(
            "generated column loop on \"{column}\""
        )));
    }
    for check in &def.checks {
        let mut names = Vec::new();
        crate::sql::ast::collect_column_names(&check.expr, &mut names);
        for name in names {
            if !def
                .columns
                .iter()
                .any(|column| column.name.eq_ignore_ascii_case(&name))
            {
                return Err(Error::NoSuchColumn(name));
            }
        }
    }
    Ok(())
}

/// Whether `type_name` is one of the datatypes `STRICT` tables accept.
pub(crate) fn strict_type_name(type_name: &str) -> bool {
    ["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"]
        .iter()
        .any(|allowed| type_name.eq_ignore_ascii_case(allowed))
}

/// Rejects constructs that cannot appear in a generated-column expression.
#[allow(clippy::too_many_lines)]
fn validate_generated_expr(def: &TableDef, expr: &Expr) -> Result<()> {
    match expr {
        Expr::Literal(_) | Expr::TriggerValue { .. } => Ok(()),
        Expr::Parameter(_) => Err(Error::Message(
            "parameters prohibited in generated columns".to_owned(),
        )),
        Expr::Column { table, name } => {
            if table.is_some() {
                return Err(Error::Message(
                    "the \".\" operator prohibited in generated columns".to_owned(),
                ));
            }
            if def
                .columns
                .iter()
                .any(|column| column.name.eq_ignore_ascii_case(name))
            {
                Ok(())
            } else {
                Err(Error::NoSuchColumn(name.clone()))
            }
        }
        Expr::Unary { expr, .. } | Expr::Parenthesized(expr) | Expr::Collate { expr, .. } => {
            validate_generated_expr(def, expr)
        }
        Expr::Cast { expr, .. } => validate_generated_expr(def, expr),
        Expr::Binary { left, right, .. } => {
            validate_generated_expr(def, left)?;
            validate_generated_expr(def, right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_generated_expr(def, expr)?;
            validate_generated_expr(def, low)?;
            validate_generated_expr(def, high)
        }
        Expr::InList { expr, list, .. } => {
            validate_generated_expr(def, expr)?;
            for item in list {
                validate_generated_expr(def, item)?;
            }
            Ok(())
        }
        Expr::Function { name, args, .. } => {
            let lower = name.to_ascii_lowercase();
            if is_aggregate_function(&lower, args.len()) {
                return Err(Error::Message(format!(
                    "misuse of aggregate function {name}()"
                )));
            }
            if is_non_deterministic(&lower) {
                return Err(Error::Message(
                    "non-deterministic functions prohibited in generated columns".to_owned(),
                ));
            }
            for arg in args {
                validate_generated_expr(def, arg)?;
            }
            Ok(())
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            validate_generated_expr(def, expr)?;
            validate_generated_expr(def, pattern)?;
            if let Some(escape) = escape {
                validate_generated_expr(def, escape)?;
            }
            Ok(())
        }
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => Err(Error::Message(
            "subqueries prohibited in generated columns".to_owned(),
        )),
        Expr::Row(items) => {
            for item in items {
                validate_generated_expr(def, item)?;
            }
            Ok(())
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                validate_generated_expr(def, base)?;
            }
            for (when, then) in whens {
                validate_generated_expr(def, when)?;
                validate_generated_expr(def, then)?;
            }
            if let Some(else_expr) = else_expr {
                validate_generated_expr(def, else_expr)?;
            }
            Ok(())
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                validate_generated_expr(def, message)?;
            }
            Ok(())
        }
        Expr::Filter { function, filter } => {
            validate_generated_expr(def, function)?;
            validate_generated_expr(def, filter)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            validate_generated_expr(def, expr)?;
            for arg in function_args.iter().flatten() {
                validate_generated_expr(def, arg)?;
            }
            Ok(())
        }
        Expr::Window { function, .. } => {
            let name = match &**function {
                Expr::Function { name, .. } => name.as_str(),
                _ => "window",
            };
            Err(Error::Message(format!(
                "misuse of window function {name}()"
            )))
        }
    }
}

/// Whether a function name is an aggregate, for generated-column checks.
fn is_aggregate_function(name: &str, arg_count: usize) -> bool {
    match name {
        "count" | "sum" | "total" | "avg" | "group_concat" => true,
        "min" | "max" => arg_count <= 1,
        _ => false,
    }
}

/// Whether a function must not appear in a generated column.
fn is_non_deterministic(name: &str) -> bool {
    matches!(
        name,
        "random"
            | "randomblob"
            | "last_insert_rowid"
            | "changes"
            | "total_changes"
            | "sqlite_version"
            | "current_date"
            | "current_time"
            | "current_timestamp"
    )
}

/// Whether a function name is one of SQLite's zero-argument date/time
/// keywords, compared case-insensitively without allocating.
fn is_current_time_function(name: &str) -> bool {
    name.eq_ignore_ascii_case("current_date")
        || name.eq_ignore_ascii_case("current_time")
        || name.eq_ignore_ascii_case("current_timestamp")
}

/// Height of an expression tree, matching SQLite's `exprSetHeight` rules for
/// the node kinds this engine keeps: parentheses and unary `+` are
/// transparent, every other operator and function adds one level.
///
/// The recursion depth is bounded by the parser's own expression depth limit
/// (and the parser runs on a large stack for deep statements), so this avoids
/// allocating a work list for every expression checked.
#[allow(clippy::too_many_lines)]
fn expr_height(expr: &Expr) -> usize {
    match expr {
        Expr::Literal(_)
        | Expr::Parameter(_)
        | Expr::TriggerValue { .. }
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => 1,
        Expr::Parenthesized(inner) => expr_height(inner),
        Expr::Unary {
            op: UnaryOp::Plus,
            expr,
        } => expr_height(expr),
        Expr::Unary { expr, .. } | Expr::Collate { expr, .. } | Expr::Cast { expr, .. } => {
            expr_height(expr) + 1
        }
        Expr::Binary { left, right, .. } => expr_height(left).max(expr_height(right)) + 1,
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_height(expr)
                .max(expr_height(low))
                .max(expr_height(high))
                + 1
        }
        Expr::InList { expr, list, .. } => {
            1 + list
                .iter()
                .map(expr_height)
                .fold(expr_height(expr), usize::max)
        }
        Expr::Function { args, order_by, .. } => {
            let mut max = 0;
            for arg in args {
                max = max.max(expr_height(arg));
            }
            for term in order_by {
                max = max.max(expr_height(&term.expr));
            }
            max + 1
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            let mut max = expr_height(expr).max(expr_height(pattern));
            if let Some(escape) = escape {
                max = max.max(expr_height(escape));
            }
            max + 1
        }
        Expr::InSubquery { expr, .. } => expr_height(expr) + 1,
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            let mut max = expr_height(expr);
            if let Some(args) = function_args {
                for arg in args {
                    max = max.max(expr_height(arg));
                }
            }
            max + 1
        }
        Expr::Row(items) => 1 + items.iter().map(expr_height).max().unwrap_or(0),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            let mut max = 0;
            if let Some(base) = base {
                max = max.max(expr_height(base));
            }
            for (condition, result) in whens {
                max = max.max(expr_height(condition)).max(expr_height(result));
            }
            if let Some(else_expr) = else_expr {
                max = max.max(expr_height(else_expr));
            }
            max + 1
        }
        Expr::Raise { message, .. } => 1 + message.as_deref().map_or(0, expr_height),
        Expr::Filter { function, filter } => expr_height(function).max(expr_height(filter) + 1),
        Expr::Window {
            function,
            filter,
            window,
        } => {
            let mut max = expr_height(function);
            if let Some(filter) = filter {
                max = max.max(expr_height(filter) + 1);
            }
            for expr in &window.partition_by {
                max = max.max(expr_height(expr) + 1);
            }
            for term in &window.order_by {
                max = max.max(expr_height(&term.expr) + 1);
            }
            max
        }
    }
}

/// Applies collected prefix operators to an operand, innermost first.
fn apply_unary_ops(ops: Vec<UnaryOp>, mut expr: Expr) -> Expr {
    for op in ops.into_iter().rev() {
        expr = Expr::Unary {
            op,
            expr: Box::new(expr),
        };
    }
    expr
}

/// Number of FROM terms in a (possibly parenthesized) join list.
fn table_ref_count(table: &TableRef) -> usize {
    match &table.source {
        TableSource::Join(tables) => tables.iter().map(table_ref_count).sum(),
        _ => 1,
    }
}

/// Enforces `SQLITE_MAX_FUNCTION_ARG`.
fn check_function_args(name: &str, count: usize) -> Result<()> {
    if count > MAX_FUNCTION_ARG {
        return Err(Error::Message(format!(
            "too many arguments on function {name}"
        )));
    }
    Ok(())
}

/// Parses the parenthesized column list of a table-level `PRIMARY KEY` or
/// `UNIQUE` constraint, including per-column `COLLATE` and `ASC`/`DESC`.
fn indexed_columns(tokens: &[TokenKind]) -> Result<Vec<PendingIndexedColumn>> {
    let Some(open) = tokens
        .iter()
        .position(|token| matches!(token, TokenKind::Punct(Punct::LParen)))
    else {
        return Ok(Vec::new());
    };
    let mut items: Vec<Vec<TokenKind>> = vec![Vec::new()];
    let mut depth = 0usize;
    for token in &tokens[open..] {
        match token {
            TokenKind::Punct(Punct::LParen) => {
                depth += 1;
                if depth > 1 {
                    items
                        .last_mut()
                        .expect("items is never empty")
                        .push(token.clone());
                }
            }
            TokenKind::Punct(Punct::RParen) => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                items
                    .last_mut()
                    .expect("items is never empty")
                    .push(token.clone());
            }
            TokenKind::Punct(Punct::Comma) if depth == 1 => items.push(Vec::new()),
            other => items
                .last_mut()
                .expect("items is never empty")
                .push(other.clone()),
        }
    }

    let mut columns = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.first().and_then(token_identifier) else {
            continue;
        };
        let mut collation = None;
        let mut descending = false;
        let mut index = 0;
        while index < item.len() {
            match &item[index] {
                TokenKind::Keyword(Keyword::Collate) => {
                    collation = item.get(index + 1).and_then(token_identifier);
                    index += 2;
                }
                TokenKind::Keyword(Keyword::Desc) => {
                    descending = true;
                    index += 1;
                }
                TokenKind::Keyword(Keyword::Asc) => {
                    descending = false;
                    index += 1;
                }
                _ => index += 1,
            }
        }
        columns.push(PendingIndexedColumn {
            name,
            collation,
            descending,
        });
    }
    if columns.len() > MAX_COLUMN {
        return Err(Error::Message("too many columns in index".to_owned()));
    }
    Ok(columns)
}

/// Whether two collation declarations name the same collation.
fn same_collation(left: Option<&str>, right: Option<&str>) -> bool {
    left.unwrap_or("BINARY")
        .eq_ignore_ascii_case(right.unwrap_or("BINARY"))
}

/// Adds a constraint's index unless an identical one exists. A matching
/// `PRIMARY KEY` upgrades an existing `UNIQUE` index's origin; the first
/// declaration wins for sort order and collation.
fn add_auto_index(indexes: &mut Vec<AutoIndex>, candidate: AutoIndex) {
    if let Some(existing) = indexes.iter_mut().find(|existing| {
        existing.columns.len() == candidate.columns.len()
            && existing
                .columns
                .iter()
                .zip(&candidate.columns)
                .all(|(left, right)| {
                    left.column == right.column
                        && same_collation(left.collation.as_deref(), right.collation.as_deref())
                })
    }) {
        if candidate.origin == IndexOrigin::PrimaryKey {
            existing.origin = IndexOrigin::PrimaryKey;
        }
        return;
    }
    indexes.push(candidate);
}

/// An identifier, including keywords that may double as names.
fn token_identifier(kind: &TokenKind) -> Option<String> {
    match kind {
        TokenKind::Ident(name) | TokenKind::String(name) => Some(name.clone()),
        TokenKind::Keyword(keyword) => keyword.identifier_text().map(str::to_owned),
        _ => None,
    }
}

/// Parses an expression from a standalone token list.
fn expression_from_tokens(tokens: Vec<TokenKind>) -> Option<Expr> {
    let mut tokens: Vec<Token> = tokens
        .into_iter()
        .map(|kind| Token {
            kind,
            start: 0,
            end: 0,
        })
        .collect();
    tokens.push(Token {
        kind: TokenKind::Eof,
        start: 0,
        end: 0,
    });
    Parser::new(tokens, "").parse_expr().ok()
}

/// Extracts a `[GENERATED ALWAYS] AS (expr) [VIRTUAL|STORED]` column
/// constraint from the tokens after a column's type.
fn parse_generated(name: &str, tokens: &[TokenKind]) -> Result<Option<GeneratedColumn>> {
    let mut index = 0;
    match tokens.first() {
        Some(TokenKind::Keyword(Keyword::Generated)) => {
            index += 1;
            if tokens
                .get(index)
                .and_then(token_identifier)
                .is_some_and(|name| name.eq_ignore_ascii_case("always"))
            {
                index += 1;
            }
        }
        Some(TokenKind::Keyword(Keyword::As)) => {}
        _ => return Ok(None),
    }
    if !matches!(tokens.get(index), Some(TokenKind::Keyword(Keyword::As))) {
        return Ok(None);
    }
    index += 1;
    if !matches!(tokens.get(index), Some(TokenKind::Punct(Punct::LParen))) {
        return Ok(None);
    }
    index += 1;
    let mut depth = 1usize;
    let mut collected = Vec::new();
    while index < tokens.len() {
        match &tokens[index] {
            TokenKind::Punct(Punct::LParen) => {
                depth += 1;
                collected.push(tokens[index].clone());
            }
            TokenKind::Punct(Punct::RParen) => {
                depth -= 1;
                if depth == 0 {
                    index += 1;
                    break;
                }
                collected.push(tokens[index].clone());
            }
            token => collected.push(token.clone()),
        }
        index += 1;
    }
    let expr = expression_from_tokens(collected);
    // Only VIRTUAL or STORED may follow; a type written after AS is an error.
    let mut constraint_depth = 0i32;
    let mut trailing_type = false;
    for token in &tokens[index..] {
        match token {
            TokenKind::Punct(Punct::LParen) => constraint_depth += 1,
            TokenKind::Punct(Punct::RParen) => constraint_depth -= 1,
            TokenKind::Ident(text)
                if constraint_depth == 0
                    && !text.eq_ignore_ascii_case("virtual")
                    && !text.eq_ignore_ascii_case("stored") =>
            {
                trailing_type = true;
            }
            TokenKind::Keyword(
                Keyword::Text | Keyword::Integer | Keyword::Real | Keyword::Blob,
            ) if constraint_depth == 0 => {
                trailing_type = true;
            }
            _ => {}
        }
    }
    if trailing_type {
        return Err(Error::Message(format!(
            "error in generated column \"{name}\""
        )));
    }
    let Some(expr) = expr else {
        return Err(Error::Message(format!(
            "error in generated column \"{name}\""
        )));
    };
    let kind =
        tokens[index..]
            .iter()
            .find_map(token_identifier)
            .map_or(GeneratedKind::Virtual, |name| {
                if name.eq_ignore_ascii_case("stored") {
                    GeneratedKind::Stored
                } else {
                    GeneratedKind::Virtual
                }
            });
    Ok(Some(GeneratedColumn { expr, kind }))
}

/// Extracts the expression after `DEFAULT` in a column definition.
///
/// SQLite's grammar for a column default is `DEFAULT (expr)` or a bare term:
/// a literal, a signed numeric literal or `CURRENT_DATE`/`TIME`/`TIMESTAMP`. A
/// general expression, including any function call other than the CURRENT_*
/// keywords, requires the outer parentheses.
fn parse_default(tokens: &[TokenKind]) -> Result<Option<Expr>> {
    // A `SET DEFAULT` foreign key action also starts with DEFAULT; the real
    // column default follows it.
    let Some(start) = tokens.iter().enumerate().position(|(index, token)| {
        matches!(token, TokenKind::Keyword(Keyword::Default))
            && !(index > 0
                && matches!(
                    tokens.get(index - 1),
                    Some(TokenKind::Keyword(Keyword::Set))
                ))
    }) else {
        return Ok(None);
    };
    let start = start + 1;
    let mut depth = 0i32;
    let mut end = start;
    while end < tokens.len() {
        match &tokens[end] {
            TokenKind::Punct(Punct::LParen) => depth += 1,
            TokenKind::Punct(Punct::RParen) => depth -= 1,
            TokenKind::Keyword(keyword)
                if depth == 0
                    && matches!(
                        keyword,
                        Keyword::Not
                            | Keyword::Primary
                            | Keyword::Unique
                            | Keyword::Check
                            | Keyword::Collate
                            | Keyword::References
                            | Keyword::Generated
                            | Keyword::On
                            | Keyword::Constraint
                            | Keyword::Default
                    ) =>
            {
                break;
            }
            _ => {}
        }
        end += 1;
    }
    if end == start {
        return Ok(None);
    }
    let slice = &tokens[start..end];
    if let Some(token) = invalid_default_token(slice) {
        return Err(Error::Syntax {
            message: format!("near \"{}\": syntax error", near_token_text(token)),
            offset: 0,
        });
    }
    Ok(expression_from_tokens(slice.to_vec()))
}

/// The first token that makes an unparenthesized column default invalid, or
/// `None` when the default is a legal `(expr)` or bare term.
fn invalid_default_token(tokens: &[TokenKind]) -> Option<&TokenKind> {
    if tokens
        .first()
        .is_none_or(|token| !matches!(token, TokenKind::Punct(Punct::LParen)))
    {
        match tokens {
            [] => None,
            // A single literal, bare identifier or CURRENT_* keyword.
            [token] => match token {
                TokenKind::Punct(_) | TokenKind::Parameter(_) => Some(token),
                _ => None,
            },
            // A signed numeric literal, optionally with whitespace after the sign.
            [
                TokenKind::Punct(Punct::Plus | Punct::Minus),
                number,
                rest @ ..,
            ] => {
                if matches!(
                    number,
                    TokenKind::Integer(_) | TokenKind::IntegerText { .. } | TokenKind::Real(_)
                ) {
                    rest.first()
                } else {
                    Some(number)
                }
            }
            [_, second, ..] => Some(second),
        }
    } else {
        // A parenthesized default must end at the matching close parenthesis;
        // anything after it is the syntax error SQLite reports.
        let mut depth = 0i32;
        for (index, token) in tokens.iter().enumerate() {
            match token {
                TokenKind::Punct(Punct::LParen) => depth += 1,
                TokenKind::Punct(Punct::RParen) => {
                    depth -= 1;
                    if depth == 0 {
                        return tokens.get(index + 1);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// Index just past a balanced parenthesized group starting at `index`.
fn skip_parenthesized(tokens: &[Token], index: usize) -> usize {
    if !matches!(
        tokens.get(index).map(|token| &token.kind),
        Some(TokenKind::Punct(Punct::LParen))
    ) {
        return index;
    }
    let mut depth = 0i32;
    let mut cursor = index;
    while cursor < tokens.len() {
        match &tokens[cursor].kind {
            TokenKind::Punct(Punct::LParen) => depth += 1,
            TokenKind::Punct(Punct::RParen) => {
                depth -= 1;
                if depth == 0 {
                    return cursor + 1;
                }
            }
            _ => {}
        }
        cursor += 1;
    }
    tokens.len()
}

/// Rejects `ON CONFLICT` unless it follows a column constraint that accepts a
/// conflict clause (`PRIMARY KEY`, `NOT NULL` or `UNIQUE`).
fn validate_column_conflict_clauses(tokens: &[Token]) -> Result<()> {
    let is_conflict = |index: usize| {
        matches!(
            tokens.get(index).map(|token| &token.kind),
            Some(TokenKind::Ident(name)) if name.eq_ignore_ascii_case("conflict")
        )
    };
    let mut allowed_conflict = false;
    let mut index = 0usize;
    while index < tokens.len() {
        match &tokens[index].kind {
            TokenKind::Keyword(Keyword::Constraint) => {
                allowed_conflict = false;
                index += 2;
                continue;
            }
            TokenKind::Keyword(Keyword::Primary) => {
                if matches!(
                    tokens.get(index + 1).map(|token| &token.kind),
                    Some(TokenKind::Keyword(Keyword::Key))
                ) {
                    allowed_conflict = true;
                    index += 2;
                    if matches!(
                        tokens.get(index).map(|token| &token.kind),
                        Some(TokenKind::Keyword(Keyword::Asc | Keyword::Desc))
                    ) {
                        index += 1;
                    }
                    continue;
                }
                allowed_conflict = false;
            }
            TokenKind::Keyword(Keyword::Not) => {
                if matches!(
                    tokens.get(index + 1).map(|token| &token.kind),
                    Some(TokenKind::Keyword(Keyword::Null))
                ) {
                    allowed_conflict = true;
                    index += 2;
                    continue;
                }
                allowed_conflict = false;
            }
            TokenKind::Keyword(Keyword::Unique) => {
                allowed_conflict = true;
                index += 1;
                continue;
            }
            TokenKind::Keyword(Keyword::Check) => {
                allowed_conflict = false;
                index = skip_parenthesized(tokens, index + 1);
                continue;
            }
            TokenKind::Keyword(Keyword::Default) => {
                allowed_conflict = false;
                let after = skip_parenthesized(tokens, index + 1);
                if after != index + 1 {
                    index = after;
                    continue;
                }
            }
            TokenKind::Keyword(Keyword::Generated) => {
                allowed_conflict = false;
            }
            TokenKind::Keyword(Keyword::As) => {
                allowed_conflict = false;
                index = skip_parenthesized(tokens, index + 1);
                continue;
            }
            TokenKind::Keyword(Keyword::Collate | Keyword::References) => {
                allowed_conflict = false;
            }
            TokenKind::Keyword(Keyword::On) if is_conflict(index + 1) => {
                if !allowed_conflict {
                    return Err(Error::Syntax {
                        message: "near \"ON\": syntax error".to_owned(),
                        offset: tokens[index].end,
                    });
                }
                allowed_conflict = false;
                index += 2;
                if matches!(
                    tokens.get(index).map(|token| &token.kind),
                    Some(TokenKind::Ident(_))
                ) {
                    index += 1;
                }
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    Ok(())
}

/// Extracts every parenthesized expression of the `CHECK (...)` clauses in a
/// segment, associating each with its optional preceding `CONSTRAINT name`.
fn parse_checks(
    tokens: &[Token],
    input: &str,
    constraint_name: Option<String>,
) -> Vec<CheckConstraint> {
    let mut result = Vec::new();
    let mut constraint_name = constraint_name;
    let mut search = 0usize;
    while search < tokens.len() {
        let Some(relative) = tokens[search..]
            .iter()
            .position(|token| matches!(token.kind, TokenKind::Keyword(Keyword::Check)))
        else {
            break;
        };
        let check_index = search + relative;
        let local_name = if check_index >= 2
            && matches!(
                tokens[check_index - 2].kind,
                TokenKind::Keyword(Keyword::Constraint)
            )
        {
            token_identifier(&tokens[check_index - 1].kind)
        } else {
            None
        };
        let name = local_name.or_else(|| constraint_name.take());
        let start = check_index + 1;
        let mut depth = 0i32;
        let mut collected = Vec::new();
        let mut open_end = None;
        let mut close_start = None;
        let mut end = tokens.len();
        for (offset, token) in tokens[start..].iter().enumerate() {
            match &token.kind {
                TokenKind::Punct(Punct::LParen) => {
                    depth += 1;
                    if depth > 1 {
                        collected.push(token.kind.clone());
                    } else {
                        open_end = Some(token.end);
                    }
                }
                TokenKind::Punct(Punct::RParen) => {
                    depth -= 1;
                    if depth == 0 {
                        close_start = Some(token.start);
                        end = start + offset + 1;
                        break;
                    }
                    collected.push(token.kind.clone());
                }
                other => collected.push(other.clone()),
            }
        }
        search = end.max(check_index + 1);
        if collected.is_empty() {
            continue;
        }
        let Some(expr) = expression_from_tokens(collected) else {
            continue;
        };
        let sql = match (open_end, close_start) {
            (Some(start), Some(end)) if start <= end => input
                .get(start..end)
                .unwrap_or("")
                .trim()
                .to_owned(),
            _ => String::new(),
        };
        result.push(CheckConstraint { name, expr, sql });
    }
    result
}

/// Upper-case SQL text of a token that may name a clause keyword, so
/// constraint words are recognized whether they lex as keywords or as bare
/// identifiers (`CASCADE`, `DEFERRABLE`, ...).
fn token_word(kind: &TokenKind) -> Option<String> {
    match kind {
        TokenKind::Ident(name) => Some(name.to_ascii_uppercase()),
        TokenKind::Keyword(keyword) => Some(format!("{keyword:?}").to_ascii_uppercase()),
        _ => None,
    }
}

/// Parses one `ON DELETE`/`ON UPDATE` action, returning it and how many
/// tokens it consumed.
fn parse_fk_action(tokens: &[TokenKind]) -> (ForeignKeyAction, usize) {
    match tokens.first().and_then(token_word).as_deref() {
        Some("CASCADE") => (ForeignKeyAction::Cascade, 1),
        Some("RESTRICT") => (ForeignKeyAction::Restrict, 1),
        Some("SET") => match tokens.get(1).and_then(token_word).as_deref() {
            Some("NULL") => (ForeignKeyAction::SetNull, 2),
            Some("DEFAULT") => (ForeignKeyAction::SetDefault, 2),
            _ => (ForeignKeyAction::NoAction, 1),
        },
        Some("NO") => (ForeignKeyAction::NoAction, 2),
        _ => (ForeignKeyAction::NoAction, 0),
    }
}

/// Parses the `REFERENCES ...` clause of a column-level foreign key.
fn parse_column_foreign_key(tokens: &[TokenKind], column: &str) -> Option<PendingForeignKey> {
    let start = tokens
        .iter()
        .position(|token| matches!(token, TokenKind::Keyword(Keyword::References)))?;
    parse_references(tokens, start, vec![column.to_owned()])
}

/// Parses a table-level `FOREIGN KEY (cols) REFERENCES ...` constraint.
fn parse_table_foreign_key(tokens: &[TokenKind]) -> Option<PendingForeignKey> {
    let open = tokens
        .iter()
        .position(|token| matches!(token, TokenKind::Punct(Punct::LParen)))?;
    let mut columns = Vec::new();
    let mut index = open + 1;
    while let Some(token) = tokens.get(index) {
        match token {
            TokenKind::Punct(Punct::RParen) => {
                index += 1;
                break;
            }
            TokenKind::Punct(Punct::Comma) => index += 1,
            other => {
                if let Some(name) = token_identifier(other) {
                    columns.push(name);
                }
                index += 1;
            }
        }
    }
    let start = index
        + tokens[index..]
            .iter()
            .position(|token| matches!(token, TokenKind::Keyword(Keyword::References)))?;
    parse_references(tokens, start, columns)
}

/// Parses a `REFERENCES parent [(cols)]` clause and its trailing
/// `ON DELETE`/`ON UPDATE`/`MATCH`/`DEFERRABLE` options.
fn parse_references(
    tokens: &[TokenKind],
    start: usize,
    columns: Vec<String>,
) -> Option<PendingForeignKey> {
    let mut index = start + 1;
    let mut parent_table = token_identifier(tokens.get(index)?)?;
    index += 1;
    // A schema qualifier selects a database, not part of the table name.
    if matches!(tokens.get(index), Some(TokenKind::Punct(Punct::Dot))) {
        parent_table = token_identifier(tokens.get(index + 1)?)?;
        index += 2;
    }
    let mut parent_columns = Vec::new();
    if matches!(tokens.get(index), Some(TokenKind::Punct(Punct::LParen))) {
        index += 1;
        while let Some(token) = tokens.get(index) {
            match token {
                TokenKind::Punct(Punct::RParen) => {
                    index += 1;
                    break;
                }
                TokenKind::Punct(Punct::Comma) => index += 1,
                other => {
                    if let Some(name) = token_identifier(other) {
                        parent_columns.push(name);
                    }
                    index += 1;
                }
            }
        }
    }
    let mut foreign = PendingForeignKey {
        columns,
        parent_table,
        parent_columns,
        on_delete: ForeignKeyAction::NoAction,
        on_update: ForeignKeyAction::NoAction,
        match_type: None,
        deferrable: false,
        initially_deferred: false,
    };
    while index < tokens.len() {
        match token_word(&tokens[index]).as_deref() {
            Some("ON") => {
                let target = tokens.get(index + 1).and_then(token_word);
                let (action, used) = parse_fk_action(&tokens[index + 2..]);
                match target.as_deref() {
                    Some("DELETE") => foreign.on_delete = action,
                    Some("UPDATE") => foreign.on_update = action,
                    _ => {}
                }
                index += 2 + used;
            }
            Some("MATCH") => {
                foreign.match_type = tokens.get(index + 1).and_then(token_word);
                index += 2;
            }
            Some("NOT")
                if tokens.get(index + 1).and_then(token_word).as_deref() == Some("DEFERRABLE") =>
            {
                foreign.deferrable = false;
                index += 2;
            }
            Some("DEFERRABLE") => {
                foreign.deferrable = true;
                index += 1;
            }
            Some("INITIALLY") => {
                match tokens.get(index + 1).and_then(token_word).as_deref() {
                    Some("DEFERRED") => foreign.initially_deferred = true,
                    Some("IMMEDIATE") => foreign.initially_deferred = false,
                    _ => {}
                }
                index += 2;
            }
            _ => index += 1,
        }
    }
    Some(foreign)
}

/// SQL text of a keyword used as a pragma value.
///
/// SQLite's pragma-value grammar accepts a bare name, and its `nm`
/// nonterminal admits most (but not all) keywords. This list mirrors what the
/// reference SQLite accepts: `FULL`, `ON`, `TRUE`, `DEFAULT`, ... parse, while
/// `NULL`, `JOIN`, `SELECT`, ... are syntax errors.
fn pragma_keyword(keyword: Keyword) -> Result<String> {
    let accepted = matches!(
        keyword,
        Keyword::Asc
            | Keyword::Begin
            | Keyword::Blob
            | Keyword::By
            | Keyword::Cast
            | Keyword::Cross
            | Keyword::Default
            | Keyword::Delete
            | Keyword::Desc
            | Keyword::End
            | Keyword::False
            | Keyword::Full
            | Keyword::Generated
            | Keyword::Glob
            | Keyword::If
            | Keyword::Inner
            | Keyword::Integer
            | Keyword::Key
            | Keyword::Left
            | Keyword::Like
            | Keyword::Natural
            | Keyword::Numeric
            | Keyword::Offset
            | Keyword::On
            | Keyword::Outer
            | Keyword::Pragma
            | Keyword::Real
            | Keyword::Recursive
            | Keyword::Release
            | Keyword::Right
            | Keyword::Rollback
            | Keyword::Savepoint
            | Keyword::Strict
            | Keyword::Temp
            | Keyword::Temporary
            | Keyword::Text
            | Keyword::True
            | Keyword::Vacuum
            | Keyword::View
            | Keyword::With
            | Keyword::Without
    );
    if accepted {
        Ok(format!("{keyword:?}").to_ascii_lowercase())
    } else {
        Err(Error::Syntax {
            message: format!("unexpected pragma value: {keyword:?}"),
            offset: 0,
        })
    }
}

/// SQL text of a parameter token, as written.
fn parameter_text(token: &ParameterToken) -> String {
    match token {
        ParameterToken::Question => "?".to_owned(),
        ParameterToken::Numbered(index) => format!("?{index}"),
        ParameterToken::Named { sigil, name } => format!("{sigil}{name}"),
    }
}

/// SQL text of a token, used to rebuild declared type names.
fn token_text(kind: &TokenKind) -> String {
    match kind {
        TokenKind::Ident(name) => name.clone(),
        TokenKind::Keyword(keyword) => keyword.identifier_text().unwrap_or("").to_ascii_uppercase(),
        TokenKind::Integer(value) => value.to_string(),
        TokenKind::IntegerText { text, .. } => text.clone(),
        TokenKind::Punct(Punct::LParen) => "(".to_owned(),
        TokenKind::Punct(Punct::RParen) => ")".to_owned(),
        TokenKind::Punct(Punct::Comma) => ",".to_owned(),
        _ => String::new(),
    }
}

/// Whether a bare word is one of SQLite's reserved postfix operators, which
/// may not be used as an identifier.
fn is_reserved_isnull(name: &str) -> bool {
    name.eq_ignore_ascii_case("isnull") || name.eq_ignore_ascii_case("notnull")
}

/// SQL text of a token for `near "X": syntax error` messages.
fn near_token_text(kind: &TokenKind) -> String {
    match kind {
        TokenKind::Ident(name) => name.clone(),
        TokenKind::Keyword(keyword) => format!("{keyword:?}").to_ascii_uppercase(),
        TokenKind::Integer(value) => value.to_string(),
        TokenKind::IntegerText { text, .. } => text.clone(),
        TokenKind::Real(value) => value.to_string(),
        TokenKind::String(value) => value.clone(),
        TokenKind::Blob(bytes) => {
            use std::fmt::Write as _;
            let mut digits = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                let _ = write!(digits, "{byte:02x}");
            }
            format!("x'{digits}'")
        }
        TokenKind::Parameter(token) => parameter_text(token),
        TokenKind::Punct(punct) => match punct {
            Punct::LParen => "(",
            Punct::RParen => ")",
            Punct::Comma => ",",
            Punct::Semicolon => ";",
            Punct::Dot => ".",
            Punct::Star => "*",
            Punct::Plus => "+",
            Punct::Minus => "-",
            Punct::Slash => "/",
            Punct::Percent => "%",
            Punct::Eq => "=",
            Punct::NotEq => "!=",
            Punct::Lt => "<",
            Punct::LtEq => "<=",
            Punct::Gt => ">",
            Punct::GtEq => ">=",
            Punct::Concat => "||",
            Punct::Amp => "&",
            Punct::Pipe => "|",
            Punct::Shl => "<<",
            Punct::Shr => ">>",
            Punct::Tilde => "~",
            Punct::Arrow => "->",
            Punct::ArrowText => "->>",
        }
        .to_owned(),
        TokenKind::Eof => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(sql: &str) -> Select {
        match parse_statement(sql).unwrap() {
            Statement::Select(select) => select,
            other => panic!("expected a SELECT statement, got {other:?}"),
        }
    }

    #[test]
    fn create_virtual_table_keeps_module_arguments() {
        let statement =
            parse_statement("CREATE VIRTUAL TABLE t USING toy(1, 'two', x + 3)").unwrap();
        let Statement::CreateVirtualTable(create) = statement else {
            panic!("expected CREATE VIRTUAL TABLE");
        };
        assert_eq!(create.name, "t");
        assert_eq!(create.module, "toy");
        assert_eq!(create.args, ["1", "'two'", "x + 3"]);
    }

    #[test]
    fn generate_series_parses_as_a_table_valued_function() {
        let select = select("SELECT value FROM generate_series(1, 5)");
        assert!(matches!(
            select.from[0].source,
            TableSource::Function { .. }
        ));
    }

    #[test]
    fn table_valued_functions_parse_in_from() {
        let select = select("SELECT * FROM json_each(data, '$.a') AS j");
        assert_eq!(select.from.len(), 1);
        let TableSource::Function { name, args, .. } = &select.from[0].source else {
            panic!("expected a table-valued function");
        };
        assert_eq!(name, "json_each");
        assert_eq!(args.len(), 2);
        assert_eq!(select.from[0].alias.as_deref(), Some("j"));
    }

    fn first_item(select: &Select) -> &Expr {
        match &select.items[0] {
            SelectItem::Expr { expr, .. } => expr,
            SelectItem::Wildcard(_) => panic!("expected an expression"),
        }
    }

    #[test]
    fn multiplication_binds_tighter_than_addition() {
        let select = select("SELECT 1 + 2 * 3");
        let Expr::Binary { op, right, .. } = first_item(&select) else {
            panic!("expected a binary expression");
        };
        assert_eq!(*op, BinaryOp::Add);
        assert!(matches!(
            **right,
            Expr::Binary {
                op: BinaryOp::Mul,
                ..
            }
        ));
    }

    #[test]
    fn concat_binds_tighter_than_multiplication() {
        let select = select("SELECT a || b * c");
        let Expr::Binary { op, left, .. } = first_item(&select) else {
            panic!("expected a binary expression");
        };
        assert_eq!(*op, BinaryOp::Mul);
        assert!(matches!(
            **left,
            Expr::Binary {
                op: BinaryOp::Concat,
                ..
            }
        ));
    }

    #[test]
    fn not_binds_looser_than_comparison() {
        let select = select("SELECT NOT a = 1");
        let Expr::Unary { op, expr } = first_item(&select) else {
            panic!("expected a unary expression");
        };
        assert_eq!(*op, UnaryOp::Not);
        assert!(matches!(
            **expr,
            Expr::Binary {
                op: BinaryOp::Eq,
                ..
            }
        ));
    }

    #[test]
    fn parses_where_order_limit() {
        let select = select(
            "SELECT a, b AS x FROM t WHERE a = 1 AND b IS NOT NULL ORDER BY x DESC LIMIT 2 OFFSET 1",
        );
        assert_eq!(select.items.len(), 2);
        assert_eq!(select.from[0].table_name(), Some("t"));
        assert!(select.filter.is_some());
        assert_eq!(select.order_by.len(), 1);
        assert!(select.order_by[0].descending);
        assert!(select.limit.is_some());
        assert!(select.offset.is_some());
    }

    #[test]
    fn parses_limit_comma_offset() {
        let select = select("SELECT a FROM t LIMIT 5, 10");
        assert!(select.limit.is_some());
        assert!(select.offset.is_some());
    }

    #[test]
    fn parses_between_in_like() {
        for sql in [
            "SELECT * FROM t WHERE a BETWEEN 1 AND 2",
            "SELECT * FROM t WHERE a NOT BETWEEN 1 AND 2",
            "SELECT * FROM t WHERE a IN (1, 2, 3)",
            "SELECT * FROM t WHERE a NOT IN (1, 2)",
            "SELECT * FROM t WHERE a LIKE 'x%'",
            "SELECT * FROM t WHERE a NOT LIKE 'x%'",
            "SELECT * FROM t WHERE a IS NULL",
            "SELECT * FROM t WHERE a IS NOT NULL",
        ] {
            select(sql);
        }
    }

    #[test]
    fn rejects_trailing_input() {
        assert!(parse_statement("SELECT 1 garbage garbage").is_err());
    }

    #[test]
    fn parses_column_definitions() {
        let def =
            parse_table_def("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT NOT NULL, x REAL)")
                .unwrap();
        assert_eq!(
            def.columns,
            vec![
                ColumnDef {
                    name: "id".into(),
                    rowid_alias: true,
                    collation: None,
                    type_name: Some("INTEGER".into()),
                    generated: None,
                },
                ColumnDef {
                    name: "name".into(),
                    rowid_alias: false,
                    collation: None,
                    type_name: Some("TEXT".into()),
                    generated: None,
                },
                ColumnDef {
                    name: "x".into(),
                    rowid_alias: false,
                    collation: None,
                    type_name: Some("REAL".into()),
                    generated: None,
                },
            ]
        );
        assert!(!def.without_rowid);
    }

    #[test]
    fn integer_type_must_be_exact_for_the_rowid_alias() {
        let def = parse_table_def("CREATE TABLE t(a INT PRIMARY KEY, b INTEGER)").unwrap();
        assert!(def.columns.iter().all(|column| !column.rowid_alias));
    }

    #[test]
    fn table_level_primary_key_is_a_rowid_alias() {
        let def = parse_table_def("CREATE TABLE t(a INTEGER, b TEXT, PRIMARY KEY(a))").unwrap();
        assert!(def.columns[0].rowid_alias);
        assert!(!def.columns[1].rowid_alias);
    }

    #[test]
    fn multi_column_primary_key_is_not_a_rowid_alias() {
        let def =
            parse_table_def("CREATE TABLE t(a INTEGER, b INTEGER, PRIMARY KEY(a, b))").unwrap();
        assert!(def.columns.iter().all(|column| !column.rowid_alias));
    }

    #[test]
    fn detects_without_rowid() {
        let def =
            parse_table_def("CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT) WITHOUT ROWID").unwrap();
        assert!(def.without_rowid);
        assert!(!def.columns[0].rowid_alias);
    }

    #[test]
    fn parses_a_create_table_statement() {
        let statement =
            parse_statement("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);").unwrap();
        let Statement::CreateTable(create) = statement else {
            panic!("expected a CREATE TABLE statement");
        };
        assert_eq!(create.name, "t");
        assert_eq!(create.def.columns.len(), 2);
        assert!(create.def.columns[0].rowid_alias);
        assert!(create.sql.starts_with("CREATE TABLE t("));
    }

    #[test]
    fn quoted_integer_primary_key_is_the_rowid_alias() {
        let def = parse_table_def("CREATE TABLE t(a \"INTEGER\" PRIMARY KEY)").unwrap();
        assert!(def.columns[0].rowid_alias);
        let def = parse_table_def("CREATE TABLE t(a INTEGER CONSTRAINT c PRIMARY KEY)").unwrap();
        assert!(def.columns[0].rowid_alias);
    }

    #[test]
    fn handles_commas_inside_constraints() {
        let def =
            parse_table_def("CREATE TABLE t(a INTEGER, b TEXT CHECK (b IN ('x', 'y')))").unwrap();
        assert_eq!(def.columns.len(), 2);
        assert_eq!(def.columns[1].name, "b");
    }

    fn parameter_indexes(sql: &str) -> Vec<u32> {
        let select = select(sql);
        select
            .items
            .iter()
            .map(|item| match item {
                SelectItem::Expr {
                    expr: Expr::Parameter(parameter),
                    ..
                } => parameter.index,
                other => panic!("expected a parameter, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn numbers_parameters() {
        assert_eq!(parameter_indexes("SELECT ?"), [1]);
        assert_eq!(parameter_indexes("SELECT ?, ?"), [1, 2]);
        assert_eq!(parameter_indexes("SELECT ?2, ?"), [2, 3]);
        assert_eq!(parameter_indexes("SELECT ?1, ?, ?1"), [1, 2, 1]);
        assert_eq!(parameter_indexes("SELECT :a, @a, :a"), [1, 2, 1]);
        assert_eq!(parameter_indexes("SELECT :a, ?1"), [1, 1]);
        assert_eq!(parameter_indexes("SELECT ?3, ?, ?"), [3, 4, 5]);
    }

    #[test]
    fn named_parameters_are_case_sensitive() {
        assert_eq!(parameter_indexes("SELECT :a, :A, :a"), [1, 2, 1]);
        assert_eq!(parameter_indexes("SELECT $a, $A, @a"), [1, 2, 3]);
    }

    #[test]
    fn parameter_numbering_resets_per_statement() {
        let statements = parse_statements("SELECT ?; SELECT ?2, ?;").unwrap();
        let indexes: Vec<Vec<u32>> = statements
            .iter()
            .map(|statement| {
                let Statement::Select(select) = statement else {
                    panic!("expected a SELECT statement");
                };
                select
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        SelectItem::Expr {
                            expr: Expr::Parameter(parameter),
                            ..
                        } => Some(parameter.index),
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        assert_eq!(indexes, [vec![1], vec![2, 3]]);
    }

    #[test]
    fn rejects_out_of_range_parameters() {
        for sql in ["SELECT ?0", "SELECT ?32767"] {
            let error = parse_statement(sql).unwrap_err();
            assert_eq!(
                error.to_string(),
                "variable number must be between ?1 and ?32766"
            );
        }
        assert!(parse_statement("SELECT ?32766").is_ok());
    }

    #[test]
    fn parameter_display_keeps_its_spelling() {
        let select = select("SELECT ?, ?5, :x, @y, $z");
        let text: Vec<String> = select
            .items
            .iter()
            .map(|item| match item {
                SelectItem::Expr { expr, .. } => expr.to_string(),
                SelectItem::Wildcard(_) => panic!("expected an expression"),
            })
            .collect();
        assert_eq!(text, ["?", "?5", ":x", "@y", "$z"]);
    }

    #[test]
    fn rejects_parameters_in_schema_definitions() {
        assert!(matches!(
            parse_statement("CREATE TABLE t(a DEFAULT ?1)"),
            Err(Error::Syntax { .. })
        ));
        let error = parse_statement("CREATE TABLE t(a CHECK(a > ?1))").unwrap_err();
        assert_eq!(
            error.to_string(),
            "parameters prohibited in CHECK constraints"
        );
    }

    #[test]
    fn parameters_are_not_identifiers() {
        assert!(parse_statement("SELECT * FROM ?1").is_err());
        assert!(parse_statement("SELECT ?1 AS ?2").is_err());
    }

    #[test]
    fn sql_length_limit_is_one_billion_bytes() {
        assert!(check_sql_length_bytes(0).is_ok());
        assert!(check_sql_length_bytes(1_000_000_000).is_ok());
        let error = check_sql_length_bytes(1_000_000_001).unwrap_err();
        assert_eq!(error.to_string(), "statement too long");
    }

    #[test]
    fn deep_expression_chain_is_rejected_gracefully() {
        let expr = vec!["1"; 1500].join("+");
        let sql = format!("SELECT {expr}");
        let error = parse_statement(&sql).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Expression tree is too large (maximum depth 1000)"
        );
    }

    #[test]
    fn deep_nested_parentheses_do_not_overflow() {
        let expr = format!("{}1{}", "(".repeat(1001), ")".repeat(1001));
        let sql = format!("SELECT {expr}");
        let stmt = parse_statement(&sql).unwrap();
        match stmt {
            Statement::Select(select) => match &select.items[0] {
                SelectItem::Expr { expr, .. } => {
                    assert!(matches!(expr, Expr::Literal(Literal::Integer(1))));
                }
                _ => panic!("expected expression item"),
            },
            _ => panic!("expected select"),
        }
    }

    #[test]
    fn deep_nested_expression_is_rejected_gracefully() {
        let mut expr = "1".to_owned();
        for _ in 0..1100 {
            expr = format!("(1+{expr})");
        }
        let sql = format!("SELECT {expr}");
        let error = parse_statement(&sql).unwrap_err();
        let msg = error.to_string();
        assert!(
            msg == "Expression tree is too large (maximum depth 1000)"
                || msg == "Recursion limit",
            "unexpected error: {msg}"
        );
    }
}
