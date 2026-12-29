//! SQL abstract syntax tree.

use std::fmt;

/// A literal value in an expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// NULL.
    Null,
    /// Integer literal.
    Integer(i64),
    /// Floating point literal.
    Real(f64),
    /// String literal.
    Text(String),
    /// Blob literal.
    Blob(Vec<u8>),
    /// A value computed by an uncorrelated subquery.
    ///
    /// It evaluates exactly like the wrapped literal, but remembers the
    /// subquery result column's affinity and collation so comparisons against
    /// it follow SQLite's rules. The affinity is stored as a declared type
    /// name (for example `"INTEGER"`) to keep the AST independent of storage.
    SubqueryValue {
        /// The computed value.
        value: Box<Self>,
        /// Affinity of the subquery's result column, as a type name.
        affinity: Option<String>,
        /// Collation of the subquery's result column.
        collation: Option<String>,
    },
}

/// Prefix operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// Unary plus.
    Plus,
    /// Unary minus.
    Minus,
    /// Logical NOT.
    Not,
    /// Bitwise NOT (`~`).
    BitNot,
}

/// Infix and comparison operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Rem,
    /// `||`
    Concat,
    /// `=`, `==`
    Eq,
    /// `!=`, `<>`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `IS`
    Is,
    /// `IS NOT`
    IsNot,
    /// `AND`
    And,
    /// `OR`
    Or,
    /// `GLOB`
    Glob,
    /// `&`
    BitAnd,
    /// `|`
    BitOr,
    /// `<<`
    ShiftLeft,
    /// `>>`
    ShiftRight,
    /// `->`
    JsonExtract,
    /// `->>`
    JsonExtractText,
    /// `MATCH`
    Match,
    /// `REGEXP`
    Regexp,
}

/// How a bound parameter was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParameterKind {
    /// `?`, numbered by position.
    Question,
    /// `?NNN`, with an explicit index.
    Numbered(u32),
    /// `:name`, `@name` or `$name`.
    Named {
        /// The leading `:`, `@` or `$`.
        sigil: char,
        /// The binding name, without the sigil.
        name: String,
    },
}

/// A bound parameter, resolved to its index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterRef {
    /// 1-based parameter index.
    pub index: u32,
    /// How it was written.
    pub kind: ParameterKind,
}

/// An expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A literal.
    Literal(Literal),
    /// A bound parameter.
    Parameter(ParameterRef),
    /// A value substituted for `OLD.column` / `NEW.column` in a trigger body.
    ///
    /// Carries the column's declared collation and, for `rowid` and the
    /// `INTEGER PRIMARY KEY` alias, its `INTEGER` affinity. An explicit
    /// `COLLATE` on either operand still takes precedence.
    TriggerValue {
        /// The substituted value.
        literal: Literal,
        /// The column's declared collation, when it is not `BINARY`.
        collation: Option<String>,
        /// The column's affinity, when it affects comparisons.
        affinity: Option<String>,
    },
    /// A column reference, optionally qualified by a table name.
    Column {
        /// Table or alias qualifier.
        table: Option<String>,
        /// Column name.
        name: String,
    },
    /// A prefix operation.
    Unary {
        /// Operator.
        op: UnaryOp,
        /// Operand.
        expr: Box<Expr>,
    },
    /// An infix operation.
    Binary {
        /// Left operand.
        left: Box<Expr>,
        /// Operator.
        op: BinaryOp,
        /// Right operand.
        right: Box<Expr>,
    },
    /// `expr [NOT] BETWEEN low AND high`
    Between {
        /// Tested expression.
        expr: Box<Expr>,
        /// Lower bound.
        low: Box<Expr>,
        /// Upper bound.
        high: Box<Expr>,
        /// Whether this is `NOT BETWEEN`.
        not: bool,
    },
    /// `expr [NOT] IN (list)`
    InList {
        /// Tested expression.
        expr: Box<Expr>,
        /// Candidate values.
        list: Vec<Expr>,
        /// Whether this is `NOT IN`.
        not: bool,
    },
    /// A function call.
    Function {
        /// Function name.
        name: String,
        /// Arguments.
        args: Vec<Expr>,
        /// Whether the aggregate was written with DISTINCT.
        distinct: bool,
        /// `ORDER BY` inside an aggregate's argument list.
        order_by: Vec<OrderTerm>,
    },
    /// `expr LIKE pattern [ESCAPE escape]`.
    Like {
        /// The text to match.
        expr: Box<Expr>,
        /// The pattern.
        pattern: Box<Expr>,
        /// Optional escape character expression.
        escape: Option<Box<Expr>>,
    },
    /// A scalar subquery: `(SELECT ...)`.
    Subquery(Box<Query>),
    /// `[NOT] EXISTS (SELECT ...)`.
    Exists {
        /// The subquery.
        subquery: Box<Query>,
        /// Whether this is `NOT EXISTS`.
        not: bool,
    },
    /// `expr [NOT] IN (SELECT ...)`.
    InSubquery {
        /// Tested expression.
        expr: Box<Expr>,
        /// The subquery.
        subquery: Box<Query>,
        /// Whether this is `NOT IN`.
        not: bool,
    },
    /// `expr [NOT] IN table` or `expr [NOT] IN table_function(args)`.
    InTable {
        /// Tested expression.
        expr: Box<Expr>,
        /// Table name, possibly schema-qualified as written.
        table: String,
        /// Arguments when the target is a table-valued function.
        function_args: Option<Vec<Expr>>,
        /// Whether this is `NOT IN`.
        not: bool,
    },
    /// A row value: `(a, b, ...)`, used by multi-column `IN`.
    Row(Vec<Expr>),
    /// A parenthesized expression.
    Parenthesized(Box<Expr>),
    /// `expr COLLATE name`.
    Collate {
        /// The expression.
        expr: Box<Expr>,
        /// Collation name.
        collation: String,
    },
    /// `CAST(expr AS type)`.
    Cast {
        /// The expression.
        expr: Box<Expr>,
        /// Target type name.
        type_name: String,
    },
    /// `CASE [base] WHEN .. THEN .. [ELSE ..] END`.
    Case {
        /// Optional base expression compared with each `WHEN`.
        base: Option<Box<Expr>>,
        /// `WHEN`/`THEN` pairs.
        whens: Vec<(Expr, Expr)>,
        /// Optional `ELSE` result.
        else_expr: Option<Box<Expr>>,
    },
    /// `RAISE(action[, message])`, only inside a trigger program.
    Raise {
        /// What the raise does.
        action: RaiseAction,
        /// Optional message expression.
        message: Option<Box<Expr>>,
    },
    /// A non-window aggregate with a `FILTER (WHERE ...)` clause:
    /// `func(args) FILTER (WHERE expr)`.
    Filter {
        /// The function call, normally [`Expr::Function`].
        function: Box<Expr>,
        /// The filter condition.
        filter: Box<Expr>,
    },
    /// A window function call:
    /// `func(args) [FILTER (WHERE expr)] OVER ( ... )`.
    Window {
        /// The function call, normally [`Expr::Function`].
        function: Box<Expr>,
        /// Optional `FILTER (WHERE ...)` clause.
        filter: Option<Box<Expr>>,
        /// The window specification after `OVER`.
        window: WindowSpec,
    },
}

/// How a window frame is measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameUnits {
    /// `ROWS`: positions in the partition.
    Rows,
    /// `RANGE`: values of the ORDER BY expression.
    Range,
    /// `GROUPS`: peer groups.
    Groups,
}

/// One end of a window frame.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameBound {
    /// `UNBOUNDED PRECEDING`.
    UnboundedPreceding,
    /// `expr PRECEDING`.
    Preceding(Box<Expr>),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `expr FOLLOWING`.
    Following(Box<Expr>),
    /// `UNBOUNDED FOLLOWING`.
    UnboundedFollowing,
}

/// Rows removed from a window frame after it is computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameExclude {
    /// `EXCLUDE NO OTHERS` (the default).
    NoOthers,
    /// `EXCLUDE CURRENT ROW`.
    CurrentRow,
    /// `EXCLUDE GROUP`.
    Group,
    /// `EXCLUDE TIES`.
    Ties,
}

/// A window frame: `ROWS|RANGE|GROUPS BETWEEN start AND end [EXCLUDE ...]`.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameSpec {
    /// What the offsets count.
    pub units: FrameUnits,
    /// First row of the frame.
    pub start: FrameBound,
    /// Last row of the frame.
    pub end: FrameBound,
    /// Rows removed afterwards.
    pub exclude: FrameExclude,
}

impl FrameBound {
    /// A rank ordering the bounds, used to reject impossible frames.
    #[must_use]
    pub fn rank(&self) -> u8 {
        match self {
            Self::UnboundedPreceding => 0,
            Self::Preceding(_) => 1,
            Self::CurrentRow => 2,
            Self::Following(_) => 3,
            Self::UnboundedFollowing => 4,
        }
    }
}

/// The specification after `OVER`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowSpec {
    /// Optional base window name.
    pub base: Option<String>,
    /// `PARTITION BY` expressions.
    pub partition_by: Vec<Expr>,
    /// `ORDER BY` terms.
    pub order_by: Vec<OrderTerm>,
    /// Optional frame.
    pub frame: Option<FrameSpec>,
}

/// A named window from a `WINDOW` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowDef {
    /// Window name.
    pub name: String,
    /// Its specification.
    pub spec: WindowSpec,
}

/// The action of a `RAISE(...)` expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaiseAction {
    /// Stop the trigger program; a `BEFORE` row change is skipped.
    Ignore,
    /// Abort the statement and roll back its changes.
    Abort,
    /// Abort the statement but keep its changes.
    Fail,
    /// Roll back the whole transaction.
    Rollback,
}

impl RaiseAction {
    /// SQL text of the action.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Ignore => "IGNORE",
            Self::Abort => "ABORT",
            Self::Fail => "FAIL",
            Self::Rollback => "ROLLBACK",
        }
    }
}

impl fmt::Display for Expr {
    #[allow(clippy::too_many_lines)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Literal(literal) | Self::TriggerValue { literal, .. } => write!(f, "{literal}"),
            Self::Parameter(parameter) => match &parameter.kind {
                ParameterKind::Question => write!(f, "?"),
                ParameterKind::Numbered(index) => write!(f, "?{index}"),
                ParameterKind::Named { sigil, name } => write!(f, "{sigil}{name}"),
            },
            Self::Column {
                table: Some(table),
                name,
            } => write!(f, "{table}.{name}"),
            Self::Column { table: None, name } => write!(f, "{name}"),
            Self::Unary { op, expr } => match op {
                UnaryOp::Plus => write!(f, "+{expr}"),
                UnaryOp::Minus => write!(f, "-{expr}"),
                UnaryOp::Not => write!(f, "NOT {expr}"),
                UnaryOp::BitNot => write!(f, "~{expr}"),
            },
            Self::Binary { left, op, right } => match op {
                // SQLite renders word operators with spaces but symbolic
                // operators without, and result-column names use that form.
                BinaryOp::Is
                | BinaryOp::IsNot
                | BinaryOp::And
                | BinaryOp::Or
                | BinaryOp::Glob
                | BinaryOp::Match
                | BinaryOp::Regexp => write!(f, "{left} {op} {right}"),
                _ => write!(f, "{left}{op}{right}"),
            },
            Self::Between {
                expr,
                low,
                high,
                not,
            } => {
                write!(
                    f,
                    "{expr} {}BETWEEN {low} AND {high}",
                    if *not { "NOT " } else { "" }
                )
            }
            Self::InList { expr, list, not } => {
                let list = list
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "{expr} {}IN ({list})", if *not { "NOT " } else { "" })
            }
            Self::Function {
                name,
                args,
                distinct,
                order_by,
            } => {
                let args = args
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "{name}({}{args})",
                    if *distinct { "DISTINCT " } else { "" }
                )?;
                if !order_by.is_empty() {
                    let terms = order_by
                        .iter()
                        .map(|term| {
                            if term.descending {
                                format!("{} DESC", term.expr)
                            } else {
                                term.expr.to_string()
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    write!(f, " ORDER BY {terms}")?;
                }
                Ok(())
            }
            Self::Like {
                expr,
                pattern,
                escape,
            } => {
                write!(f, "{expr} LIKE {pattern}")?;
                if let Some(escape) = escape {
                    write!(f, " ESCAPE {escape}")?;
                }
                Ok(())
            }
            Self::Subquery(_) => write!(f, "(SELECT ...)"),
            Self::Exists { not, .. } => {
                write!(f, "{}EXISTS (SELECT ...)", if *not { "NOT " } else { "" })
            }
            Self::InSubquery { expr, not, .. } => {
                write!(
                    f,
                    "{expr} {}IN (SELECT ...)",
                    if *not { "NOT " } else { "" }
                )
            }
            Self::InTable {
                expr,
                table,
                function_args,
                not,
            } => {
                write!(f, "{expr} {}IN {table}", if *not { "NOT " } else { "" })?;
                if let Some(args) = function_args {
                    let args = args
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    write!(f, "({args})")?;
                }
                Ok(())
            }
            Self::Row(items) => {
                let items = items
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "({items})")
            }
            Self::Parenthesized(expr) => write!(f, "({expr})"),
            Self::Collate { expr, collation } => write!(f, "{expr} COLLATE {collation}"),
            Self::Cast { expr, type_name } => write!(f, "CAST({expr} AS {type_name})"),
            Self::Case {
                base,
                whens,
                else_expr,
            } => {
                write!(f, "CASE")?;
                if let Some(base) = base {
                    write!(f, " {base}")?;
                }
                for (when, then) in whens {
                    write!(f, " WHEN {when} THEN {then}")?;
                }
                if let Some(else_expr) = else_expr {
                    write!(f, " ELSE {else_expr}")?;
                }
                write!(f, " END")
            }
            Self::Raise { action, message } => {
                write!(f, "RAISE({}", action.name())?;
                if let Some(message) = message {
                    write!(f, ", {message}")?;
                }
                write!(f, ")")
            }
            Self::Filter { function, filter } => {
                write!(f, "{function} FILTER (WHERE {filter})")
            }
            Self::Window {
                function,
                filter,
                window,
            } => {
                write!(f, "{function}")?;
                if let Some(filter) = filter {
                    write!(f, " FILTER (WHERE {filter})")?;
                }
                write!(f, " OVER {window}")
            }
        }
    }
}

impl fmt::Display for WindowSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(base) = &self.base
            && self.partition_by.is_empty()
            && self.order_by.is_empty()
            && self.frame.is_none()
        {
            return write!(f, "{base}");
        }
        write!(f, "(")?;
        let mut written = false;
        if let Some(base) = &self.base {
            write!(f, "{base}")?;
            written = true;
        }
        if !self.partition_by.is_empty() {
            if written {
                write!(f, " ")?;
            }
            let list = self
                .partition_by
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            write!(f, "PARTITION BY {list}")?;
            written = true;
        }
        if !self.order_by.is_empty() {
            if written {
                write!(f, " ")?;
            }
            let list = self
                .order_by
                .iter()
                .map(|term| {
                    let mut text = if term.descending {
                        format!("{} DESC", term.expr)
                    } else {
                        term.expr.to_string()
                    };
                    match term.nulls {
                        Some(NullsOrder::First) => text.push_str(" NULLS FIRST"),
                        Some(NullsOrder::Last) => text.push_str(" NULLS LAST"),
                        None => {}
                    }
                    text
                })
                .collect::<Vec<_>>()
                .join(", ");
            write!(f, "ORDER BY {list}")?;
            written = true;
        }
        if let Some(frame) = &self.frame {
            if written {
                write!(f, " ")?;
            }
            write!(f, "{frame}")?;
        }
        write!(f, ")")
    }
}

impl fmt::Display for FrameSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let units = match self.units {
            FrameUnits::Rows => "ROWS",
            FrameUnits::Range => "RANGE",
            FrameUnits::Groups => "GROUPS",
        };
        write!(f, "{units} BETWEEN ")?;
        display_bound(f, &self.start)?;
        write!(f, " AND ")?;
        display_bound(f, &self.end)?;
        match self.exclude {
            FrameExclude::NoOthers => Ok(()),
            FrameExclude::CurrentRow => write!(f, " EXCLUDE CURRENT ROW"),
            FrameExclude::Group => write!(f, " EXCLUDE GROUP"),
            FrameExclude::Ties => write!(f, " EXCLUDE TIES"),
        }
    }
}

fn display_bound(f: &mut fmt::Formatter<'_>, bound: &FrameBound) -> fmt::Result {
    match bound {
        FrameBound::UnboundedPreceding => write!(f, "UNBOUNDED PRECEDING"),
        FrameBound::Preceding(expr) => write!(f, "{expr} PRECEDING"),
        FrameBound::CurrentRow => write!(f, "CURRENT ROW"),
        FrameBound::Following(expr) => write!(f, "{expr} FOLLOWING"),
        FrameBound::UnboundedFollowing => write!(f, "UNBOUNDED FOLLOWING"),
    }
}

impl fmt::Display for Literal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => write!(f, "NULL"),
            Self::Integer(value) => write!(f, "{value}"),
            Self::Real(value) => write!(f, "{value}"),
            Self::Text(value) => write!(f, "'{}'", value.replace('\'', "''")),
            Self::Blob(value) => {
                write!(f, "X'")?;
                for byte in value {
                    write!(f, "{byte:02x}")?;
                }
                write!(f, "'")
            }
            Self::SubqueryValue { value, .. } => write!(f, "{value}"),
        }
    }
}

impl fmt::Display for BinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Rem => "%",
            Self::Concat => "||",
            Self::Eq => "=",
            Self::NotEq => "!=",
            Self::Lt => "<",
            Self::LtEq => "<=",
            Self::Gt => ">",
            Self::GtEq => ">=",
            Self::Is => "IS",
            Self::IsNot => "IS NOT",
            Self::And => "AND",
            Self::Or => "OR",
            Self::Glob => "GLOB",
            Self::BitAnd => "&",
            Self::BitOr => "|",
            Self::ShiftLeft => "<<",
            Self::ShiftRight => ">>",
            Self::JsonExtract => "->",
            Self::JsonExtractText => "->>",
            Self::Match => "MATCH",
            Self::Regexp => "REGEXP",
        };
        f.write_str(text)
    }
}

/// One item in a SELECT list.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// `*`, or `table.*` with a qualifier.
    Wildcard(Option<String>),
    /// An expression with an optional alias.
    Expr {
        /// The expression.
        expr: Expr,
        /// Output name override.
        alias: Option<String>,
    },
}

/// Join type of a table in the FROM clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// The first table, or one joined by a comma.
    Plain,
    /// `INNER JOIN` or bare `JOIN`.
    Inner,
    /// `LEFT [OUTER] JOIN`.
    Left,
    /// `RIGHT [OUTER] JOIN`.
    Right,
    /// `FULL [OUTER] JOIN`.
    Full,
    /// `CROSS JOIN`.
    Cross,
}

/// How the rows of a join are matched.
#[derive(Debug, Clone, PartialEq)]
pub enum JoinConstraint {
    /// No `ON` or `USING` clause.
    None,
    /// `ON <expr>`.
    On(Expr),
    /// `USING (col, ...)`, in the order written.
    Using(Vec<String>),
}

/// A recursive common table expression, split into its setup and recursive
/// arms by the CTE resolver.
#[derive(Debug, Clone, PartialEq)]
pub struct RecursiveCte {
    /// CTE name.
    pub name: String,
    /// Explicit column names; empty when none were written.
    pub columns: Vec<String>,
    /// The non-recursive arms, run once to seed the queue.
    pub initial: Box<Query>,
    /// The recursive arms, run for every queued row.
    pub term: Box<Query>,
    /// Whether the arms are combined with `UNION ALL` (no deduplication).
    pub union_all: bool,
    /// `ORDER BY` ordering the queue rather than the result.
    pub order_by: Vec<OrderTerm>,
    /// Optional `LIMIT` on the rows the CTE outputs.
    pub limit: Option<Expr>,
    /// Optional `OFFSET` on the rows the CTE outputs.
    pub offset: Option<Expr>,
}

/// What a FROM item reads from.
#[derive(Debug, Clone, PartialEq)]
pub enum TableSource {
    /// A named table (or view).
    Table(String),
    /// A parenthesized subquery: `(SELECT ...)`.
    Subquery(Box<Query>),
    /// A table-valued function: `[schema.]func(args)`.
    Function {
        /// Optional database qualifier.
        schema: Option<String>,
        /// Function name.
        name: String,
        /// Call arguments.
        args: Vec<Expr>,
    },
    /// A parenthesized join: `(t1 JOIN t2 ON ...)`.
    Join(Vec<TableRef>),
    /// A recursive CTE reference, materialized by the executor.
    RecursiveCte(Box<RecursiveCte>),
    /// A reference to the recursive table inside its own recursive arm.
    CteRef(String),
    /// A table-valued function: `name(args...)`.
    TableValuedFunction {
        /// Function (module) name.
        name: String,
        /// Argument expressions.
        args: Vec<Expr>,
    },
}

/// An index hint on a FROM item: `INDEXED BY name` or `NOT INDEXED`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexChoice {
    /// `INDEXED BY name`.
    Index(String),
    /// `NOT INDEXED`.
    NotIndexed,
}

/// A table in the FROM clause.
#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    /// Named table or derived subquery.
    pub source: TableSource,
    /// Optional database qualifier: `aux.t`.
    pub schema: Option<String>,
    /// Optional alias.
    pub alias: Option<String>,
    /// How the table is joined to the previous ones.
    pub join: JoinKind,
    /// Whether this is a `NATURAL` join.
    pub natural: bool,
    /// How the rows are matched: `ON`, `USING` or nothing.
    pub constraint: JoinConstraint,
    /// The `ON` expression, mirrored for code that rewrites it in place.
    /// Kept in sync with [`JoinConstraint::On`] by the parser.
    pub on: Option<Expr>,
    /// Column names given by a view or CTE definition.
    pub column_aliases: Vec<String>,
    /// Whether this FROM item is an expanded view: a view body resolves on
    /// its own and never sees the enclosing query's scope.
    pub is_view: bool,
    /// `INDEXED BY` / `NOT INDEXED` hint.
    pub indexed_by: Option<IndexChoice>,
}

impl TableRef {
    /// The underlying table name, if this is not a derived table.
    #[must_use]
    pub fn table_name(&self) -> Option<&str> {
        match &self.source {
            TableSource::Table(name) => Some(name),
            TableSource::Subquery(_)
            | TableSource::Function { .. }
            | TableSource::Join(_)
            | TableSource::RecursiveCte(_)
            | TableSource::CteRef(_)
            | TableSource::TableValuedFunction { .. } => None,
        }
    }

    /// The `ON` expression, if this join has one.
    #[must_use]
    pub fn join_on(&self) -> Option<&Expr> {
        match &self.constraint {
            JoinConstraint::On(expr) => Some(expr),
            JoinConstraint::None | JoinConstraint::Using(_) => None,
        }
    }

    /// Alias, else table name, else empty for an unaliased subquery.
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.alias
            .as_deref()
            .or_else(|| self.table_name())
            .unwrap_or("")
    }
}

/// One ORDER BY term.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderTerm {
    /// Sort key expression.
    pub expr: Expr,
    /// Whether the order is descending.
    pub descending: bool,
    /// Explicit `NULLS FIRST` / `NULLS LAST`.
    pub nulls: Option<NullsOrder>,
}

/// Where NULLs sort in an ORDER BY term.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NullsOrder {
    /// `NULLS FIRST`.
    First,
    /// `NULLS LAST`.
    Last,
}

/// One common table expression: `name [(cols)] AS (SELECT ...)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    /// CTE name.
    pub name: String,
    /// Explicit column names; empty when none were written.
    pub columns: Vec<String>,
    /// The CTE's query.
    pub body: Box<Query>,
    /// `AS MATERIALIZED` (`Some(true)`) or `AS NOT MATERIALIZED`
    /// (`Some(false)`); `None` when neither was written.
    pub materialized: Option<bool>,
}

/// A `WITH` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct With {
    /// Whether `RECURSIVE` was written. SQLite accepts recursive CTEs either
    /// way, so this does not change how the bodies are resolved.
    pub recursive: bool,
    /// The CTEs, in declaration order.
    pub ctes: Vec<Cte>,
}

/// A SELECT statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// Optional `WITH` clause.
    pub with: Option<With>,
    /// Whether duplicates are removed.
    pub distinct: bool,
    /// Output columns.
    pub items: Vec<SelectItem>,
    /// Source tables.
    pub from: Vec<TableRef>,
    /// WHERE clause.
    pub filter: Option<Expr>,
    /// GROUP BY expressions.
    pub group_by: Vec<Expr>,
    /// HAVING clause.
    pub having: Option<Expr>,
    /// Named windows from a `WINDOW` clause.
    pub window_defs: Vec<WindowDef>,
    /// ORDER BY terms.
    pub order_by: Vec<OrderTerm>,
    /// LIMIT expression.
    pub limit: Option<Expr>,
    /// OFFSET expression.
    pub offset: Option<Expr>,
    /// Rows of a `VALUES (...), ...` term, when this select is one.
    ///
    /// A VALUES term has no select list or FROM clause; the rows are
    /// evaluated positionally and the columns are named `column1`, ...
    pub values: Option<Vec<Vec<Expr>>>,
}

impl Select {
    /// A SELECT-shaped term holding only `VALUES` rows.
    #[must_use]
    pub fn values(rows: Vec<Vec<Expr>>) -> Self {
        Self {
            with: None,
            distinct: false,
            items: Vec::new(),
            from: Vec::new(),
            filter: None,
            group_by: Vec::new(),
            having: None,
            window_defs: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            values: Some(rows),
        }
    }
}

/// Where an INSERT gets its rows.
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// `VALUES (...), (...)`
    Values(Vec<Vec<Expr>>),
    /// `INSERT ... SELECT ...`
    Select(Box<Query>),
    /// `INSERT ... DEFAULT VALUES`
    DefaultValues,
}

/// What a constraint violation does to a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    /// `OR ROLLBACK`: undo the whole transaction.
    Rollback,
    /// `OR ABORT` (the default): undo the statement.
    Abort,
    /// `OR FAIL`: keep the changes already made, then stop.
    Fail,
    /// `OR IGNORE`: skip the offending row.
    Ignore,
    /// `OR REPLACE`: delete the conflicting rows, then insert.
    Replace,
}

/// The conflict target of an UPSERT clause.
#[derive(Debug, Clone, PartialEq)]
pub struct UpsertTarget {
    /// Indexed columns named by the target.
    pub columns: Vec<String>,
    /// Optional target `WHERE` (ignored for full indexes).
    pub filter: Option<Expr>,
}

/// What an UPSERT clause does when its target conflicts.
#[derive(Debug, Clone, PartialEq)]
pub enum UpsertAction {
    /// `DO NOTHING`.
    DoNothing,
    /// `DO UPDATE SET ... [WHERE ...]`.
    DoUpdate {
        /// Column assignments.
        assignments: Vec<(String, Expr)>,
        /// Optional filter on the update.
        filter: Option<Expr>,
    },
}

/// One `ON CONFLICT` clause of an INSERT.
#[derive(Debug, Clone, PartialEq)]
pub struct Upsert {
    /// Conflict target; `None` for a targetless clause.
    pub target: Option<UpsertTarget>,
    /// Action taken on a matching conflict.
    pub action: UpsertAction,
}

/// An INSERT statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    /// Target table.
    pub table: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Optional table alias (`INSERT INTO t AS x`).
    pub alias: Option<String>,
    /// Optional leading `WITH` clause.
    pub with: Option<With>,
    /// Column list; empty when omitted.
    pub columns: Vec<String>,
    /// Rows of values or a SELECT.
    pub source: InsertSource,
    /// `INSERT OR ...` action.
    pub conflict: Option<ConflictAction>,
    /// `ON CONFLICT` clauses.
    pub upserts: Vec<Upsert>,
    /// `RETURNING` items; empty when omitted.
    pub returning: Vec<SelectItem>,
}

/// A CREATE TABLE statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    /// Table name.
    pub name: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Parsed columns and rowid alias information.
    pub def: TableDef,
    /// The original statement text, stored in `sqlite_schema`.
    pub sql: String,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// Whether the table was declared `TEMP`/`TEMPORARY`.
    pub temp: bool,
}

/// A `CREATE VIRTUAL TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateVirtualTable {
    /// Table name.
    pub name: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// The module name after `USING`.
    pub module: String,
    /// The module arguments, kept as their original SQL text.
    pub args: Vec<String>,
    /// The original statement text, stored in `sqlite_schema`.
    pub sql: String,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
}

/// A DROP TABLE statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DropTable {
    /// Table name.
    pub name: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// An `ALTER TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTable {
    /// Table being altered.
    pub table: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// What to do to it.
    pub action: AlterTableAction,
}

/// The action of an `ALTER TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableAction {
    /// `RENAME TO new`.
    RenameTo(String),
    /// `ADD [COLUMN] <column-def>`, keeping the definition text verbatim.
    AddColumn(String),
    /// `DROP [COLUMN] name`.
    DropColumn(String),
    /// `RENAME [COLUMN] old TO new`.
    RenameColumn {
        /// Current column name.
        old: String,
        /// New column name.
        new: String,
        /// Whether the new name was written quoted.
        new_quoted: bool,
    },
}

/// One `SET` assignment of an UPDATE.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    /// Assigned columns: one for `SET a = ...`, several for `SET (a,b) = ...`.
    pub columns: Vec<String>,
    /// The assigned value: an expression, a row value or a subquery.
    pub value: Expr,
}

/// An UPDATE statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    /// Target table.
    pub table: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Optional table alias (`UPDATE t AS x SET`).
    pub alias: Option<String>,
    /// Optional leading `WITH` clause.
    pub with: Option<With>,
    /// Additional tables in an `UPDATE ... FROM` clause.
    pub from: Vec<TableRef>,
    /// Column assignments.
    pub assignments: Vec<Assignment>,
    /// Optional WHERE clause.
    pub filter: Option<Expr>,
    /// `UPDATE OR ...` action.
    pub conflict: Option<ConflictAction>,
    /// `RETURNING` items; empty when omitted.
    pub returning: Vec<SelectItem>,
}

/// A DELETE statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    /// Target table.
    pub table: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Optional table alias (`DELETE FROM t AS x`).
    pub alias: Option<String>,
    /// Optional leading `WITH` clause.
    pub with: Option<With>,
    /// Optional WHERE clause.
    pub filter: Option<Expr>,
    /// `RETURNING` items; empty when omitted.
    pub returning: Vec<SelectItem>,
}

/// One term of a `CREATE INDEX` column list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexTerm {
    /// Column name.
    pub name: String,
    /// Explicit `COLLATE` name, if written.
    pub collation: Option<String>,
    /// Whether the term was written `DESC`.
    pub descending: bool,
}

/// A CREATE INDEX statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    /// Index name.
    pub name: String,
    /// Optional database qualifier for the index.
    pub schema: Option<String>,
    /// Indexed table.
    pub table: String,
    /// Indexed columns, in index order.
    pub columns: Vec<IndexTerm>,
    /// Whether the index is UNIQUE.
    pub unique: bool,
    /// The original statement text, stored in `sqlite_schema`.
    pub sql: String,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// Partial-index filter (`WHERE expr`).
    pub filter: Option<Expr>,
}

/// How two SELECT results are combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompoundOp {
    /// `UNION`
    Union,
    /// `UNION ALL`
    UnionAll,
    /// `INTERSECT`
    Intersect,
    /// `EXCEPT`
    Except,
}

/// A compound SELECT (`UNION`, `INTERSECT`, `EXCEPT`).
#[derive(Debug, Clone, PartialEq)]
pub struct Compound {
    /// Optional `WITH` clause.
    pub with: Option<With>,
    /// The SELECT parts; `ops[i]` combines `parts[i]` with `parts[i + 1]`.
    pub parts: Vec<Select>,
    /// Operators between consecutive parts.
    pub ops: Vec<CompoundOp>,
    /// ORDER BY applied to the combined result.
    pub order_by: Vec<OrderTerm>,
    /// LIMIT applied to the combined result.
    pub limit: Option<Expr>,
    /// OFFSET applied to the combined result.
    pub offset: Option<Expr>,
}

/// A query body: a single SELECT or a compound SELECT.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Query {
    /// A plain SELECT.
    Select(Select),
    /// A compound SELECT combined with `UNION`, `INTERSECT` or `EXCEPT`.
    Compound(Compound),
}

/// A DROP INDEX statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DropIndex {
    /// Index name.
    pub name: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// A value in a PRAGMA statement.
#[derive(Debug, Clone, PartialEq)]
pub enum PragmaValue {
    /// A bare name, like `WAL` or `ON`.
    Name(String),
    /// A string literal.
    Text(String),
    /// An integer.
    Integer(i64),
    /// A real number.
    Real(f64),
    /// A blob literal.
    Blob(Vec<u8>),
}

impl PragmaValue {
    /// The value as text, as SQLite renders pragma arguments.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Name(name) => name.clone(),
            Self::Text(text) => text.clone(),
            Self::Integer(value) => value.to_string(),
            Self::Real(value) => value.to_string(),
            Self::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        }
    }

    /// The value as an integer.
    pub fn integer(&self) -> crate::error::Result<i64> {
        match self {
            Self::Integer(value) => Ok(*value),
            Self::Real(value) => Ok(*value as i64),
            Self::Name(name) | Self::Text(name) => name
                .parse()
                .map_err(|_| crate::error::Error::Message(format!("invalid pragma value: {name}"))),
            Self::Blob(_) => Err(crate::error::Error::Message(
                "invalid pragma value: blob".to_owned(),
            )),
        }
    }
}

/// A `PRAGMA name[(value)]` or `PRAGMA name = value` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Pragma {
    /// Optional database name: `PRAGMA aux.page_count`.
    pub schema: Option<String>,
    /// Pragma name, as written.
    pub name: String,
    /// Optional argument or new value.
    pub value: Option<PragmaValue>,
}

/// A `VACUUM [schema] [INTO expr]` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Vacuum {
    /// Optional database name; only `main` is valid.
    pub schema: Option<String>,
    /// Optional expression naming the output file (`VACUUM INTO`).
    pub into: Option<Expr>,
}

/// A CREATE VIEW statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateView {
    /// View name.
    pub name: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Optional column names.
    pub columns: Vec<String>,
    /// The view's query.
    pub select: Box<Query>,
    /// The original statement text, stored in `sqlite_schema`.
    pub sql: String,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// Whether the view was declared `TEMP`/`TEMPORARY`.
    pub temp: bool,
}

/// A DROP VIEW statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DropView {
    /// View name.
    pub name: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// When a trigger fires relative to the row change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    /// `BEFORE` (the default).
    Before,
    /// `AFTER`.
    After,
    /// `INSTEAD OF`, only on views.
    InsteadOf,
}

impl TriggerTiming {
    /// SQL text of the timing.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Before => "BEFORE",
            Self::After => "AFTER",
            Self::InsteadOf => "INSTEAD OF",
        }
    }
}

/// The row change a trigger reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerEvent {
    /// `INSERT`.
    Insert,
    /// `DELETE`.
    Delete,
    /// `UPDATE`, optionally restricted to some columns (`UPDATE OF`).
    Update(Vec<String>),
}

impl TriggerEvent {
    /// SQL text of the event.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Insert => "INSERT",
            Self::Delete => "DELETE",
            Self::Update(_) => "UPDATE",
        }
    }
}

/// A CREATE TRIGGER statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTrigger {
    /// Trigger name.
    pub name: String,
    /// Optional database qualifier for the trigger.
    pub schema: Option<String>,
    /// Optional database qualifier for the table.
    pub table_schema: Option<String>,
    /// Table or view the trigger is attached to.
    pub table: String,
    /// When it fires.
    pub timing: TriggerTiming,
    /// What it reacts to.
    pub event: TriggerEvent,
    /// Optional `WHEN` condition.
    pub when: Option<Expr>,
    /// The statements between `BEGIN` and `END`.
    pub body: Vec<Statement>,
    /// The original statement text, stored in `sqlite_schema`.
    pub sql: String,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// Whether the trigger was declared `TEMP`/`TEMPORARY`.
    pub temp: bool,
}

/// A DROP TRIGGER statement.
#[derive(Debug, Clone, PartialEq)]
pub struct DropTrigger {
    /// Trigger name.
    pub name: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Whether `IF EXISTS` was given.
    pub if_exists: bool,
}

/// An `ATTACH [DATABASE] expr AS name` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Attach {
    /// Expression naming the database file.
    pub expr: Expr,
    /// Name the database is attached under.
    pub name: String,
}

/// A `DETACH [DATABASE] name` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Detach {
    /// Name of the attached database.
    pub name: String,
}

/// A standalone `VALUES (expr, ...), ...` statement or term.
#[derive(Debug, Clone, PartialEq)]
pub struct Values {
    /// One expression list per row.
    pub rows: Vec<Vec<Expr>>,
}

/// `CREATE [TEMP] TABLE [IF NOT EXISTS] [schema.]t AS <query>`.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableAs {
    /// Table name.
    pub name: String,
    /// Optional database qualifier.
    pub schema: Option<String>,
    /// Whether `IF NOT EXISTS` was given.
    pub if_not_exists: bool,
    /// Whether the table was declared `TEMP`/`TEMPORARY`.
    pub temp: bool,
    /// The query whose result defines the table.
    pub select: Box<Query>,
    /// The original statement text, stored in `sqlite_schema`.
    pub sql: String,
}

/// The mode of a `BEGIN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionMode {
    /// `DEFERRED` (the default).
    Deferred,
    /// `IMMEDIATE`.
    Immediate,
    /// `EXCLUSIVE`.
    Exclusive,
}

/// A parsed statement.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Statement {
    /// A SELECT query.
    Select(Select),
    /// A compound SELECT.
    Compound(Compound),
    /// A standalone `VALUES` statement.
    Values(Values),
    /// An INSERT statement.
    Insert(Insert),
    /// A CREATE TABLE statement.
    CreateTable(CreateTable),
    /// `CREATE TABLE ... AS SELECT`.
    CreateTableAs(CreateTableAs),
    /// A CREATE VIRTUAL TABLE statement.
    CreateVirtualTable(CreateVirtualTable),
    /// A CREATE INDEX statement.
    CreateIndex(CreateIndex),
    /// A DROP TABLE statement.
    DropTable(DropTable),
    /// An ALTER TABLE statement.
    AlterTable(AlterTable),
    /// A DROP INDEX statement.
    DropIndex(DropIndex),
    /// A CREATE VIEW statement.
    CreateView(CreateView),
    /// A DROP VIEW statement.
    DropView(DropView),
    /// A CREATE TRIGGER statement.
    CreateTrigger(CreateTrigger),
    /// A DROP TRIGGER statement.
    DropTrigger(DropTrigger),
    /// An UPDATE statement.
    Update(Update),
    /// A DELETE statement.
    Delete(Delete),
    /// `BEGIN [TRANSACTION]`
    Begin(TransactionMode),
    /// `COMMIT [TRANSACTION]`
    Commit,
    /// `ROLLBACK [TRANSACTION]`
    Rollback,
    /// `SAVEPOINT name`
    Savepoint(String),
    /// `RELEASE [SAVEPOINT] name`
    Release(String),
    /// `ROLLBACK [TRANSACTION] TO [SAVEPOINT] name`
    RollbackTo(String),
    /// A `PRAGMA` statement.
    Pragma(Pragma),
    /// An `ATTACH` statement.
    Attach(Attach),
    /// A `DETACH` statement.
    Detach(Detach),
    /// A `VACUUM` statement.
    Vacuum(Vacuum),
    /// `EXPLAIN [QUERY PLAN] <statement>`.
    Explain {
        /// Whether `QUERY PLAN` was written.
        query_plan: bool,
        /// The wrapped statement.
        statement: Box<Statement>,
    },
    /// `ANALYZE [schema.]name`.
    Analyze {
        /// Optional database qualifier.
        schema: Option<String>,
        /// Optional table or index name.
        name: Option<String>,
    },
    /// `REINDEX [schema.]name`.
    Reindex {
        /// Optional database qualifier.
        schema: Option<String>,
        /// Optional table, index or collation name.
        name: Option<String>,
    },
}

/// How a generated column is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedKind {
    /// Computed on every read (`VIRTUAL`, the default).
    Virtual,
    /// Computed on write and stored in the record (`STORED`).
    Stored,
}

/// A `GENERATED ALWAYS AS (expr)` column definition.
#[derive(Debug, Clone, PartialEq)]
pub struct GeneratedColumn {
    /// The generating expression.
    pub expr: Expr,
    /// Whether the value is stored or computed on read.
    pub kind: GeneratedKind,
}

/// A column declaration from `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    /// Column name.
    pub name: String,
    /// Whether the column is an alias for the rowid (`INTEGER PRIMARY KEY`).
    pub rowid_alias: bool,
    /// Declared collation name, if any.
    pub collation: Option<String>,
    /// Declared type name, exactly as written, if any.
    pub type_name: Option<String>,
    /// Generated-column definition, if any.
    pub generated: Option<GeneratedColumn>,
}

/// One key column of an automatic index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedColumn {
    /// Index of the column in the table definition.
    pub column: usize,
    /// Declared collation, if any (otherwise BINARY).
    pub collation: Option<String>,
    /// Whether the key is stored in descending order.
    pub descending: bool,
}

/// What created an automatic index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexOrigin {
    /// A `UNIQUE` constraint.
    Unique,
    /// A `PRIMARY KEY` constraint.
    PrimaryKey,
}

/// An automatic index created by a `UNIQUE` or `PRIMARY KEY` constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoIndex {
    /// Key columns, in declaration order.
    pub columns: Vec<IndexedColumn>,
    /// Whether a `UNIQUE` or `PRIMARY KEY` constraint created it.
    pub origin: IndexOrigin,
}

/// What a foreign key action does when a parent key changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignKeyAction {
    /// `NO ACTION` (the default): checked at the end of the statement.
    NoAction,
    /// `RESTRICT`: checked as soon as the parent key changes.
    Restrict,
    /// `SET NULL`: child key columns become NULL.
    SetNull,
    /// `SET DEFAULT`: child key columns take their default values.
    SetDefault,
    /// `CASCADE`: child rows are deleted or updated with the parent.
    Cascade,
}

impl ForeignKeyAction {
    /// SQL text of the action.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::NoAction => "NO ACTION",
            Self::Restrict => "RESTRICT",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
            Self::Cascade => "CASCADE",
        }
    }
}

/// A foreign key constraint declared in `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    /// Child key columns, as indexes into [`TableDef::columns`].
    pub columns: Vec<usize>,
    /// Parent table name, as written.
    pub parent_table: String,
    /// Parent key column names; empty means the parent's primary key.
    pub parent_columns: Vec<String>,
    /// Action when a parent row is deleted.
    pub on_delete: ForeignKeyAction,
    /// Action when a parent key is updated.
    pub on_update: ForeignKeyAction,
    /// `MATCH` clause name, if written.
    pub match_type: Option<String>,
    /// Whether the constraint was declared `DEFERRABLE`.
    pub deferrable: bool,
    /// Whether a deferrable constraint starts `INITIALLY DEFERRED`.
    pub initially_deferred: bool,
}

impl ForeignKey {
    /// Whether this constraint may be deferred to the end of the
    /// transaction.
    #[must_use]
    pub fn is_deferred(&self) -> bool {
        self.deferrable && self.initially_deferred
    }
}

/// A `CHECK` constraint declared in `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckConstraint {
    /// Explicit `CONSTRAINT name`, if written.
    pub name: Option<String>,
    /// Parsed expression evaluated for each row.
    pub expr: Expr,
    /// Original expression text between the outer parentheses, trimmed.
    pub sql: String,
}

impl CheckConstraint {
    /// The text SQLite reports after `CHECK constraint failed: `.
    #[must_use]
    pub fn message_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.sql)
    }
}

/// The parts of a `CREATE TABLE` we need to interpret rows.
#[derive(Debug, Clone, PartialEq)]
pub struct TableDef {
    /// Declared columns, in order.
    pub columns: Vec<ColumnDef>,
    /// Whether the table is `WITHOUT ROWID` (stored as an index b-tree).
    pub without_rowid: bool,
    /// Whether the table was declared `STRICT`.
    pub strict: bool,
    /// Primary key columns in PK-clause order.
    pub primary_key: Vec<IndexedColumn>,
    /// Indexes of columns declared `NOT NULL`.
    pub not_null: Vec<usize>,
    /// Column defaults, as (column index, expression).
    pub defaults: Vec<(usize, Expr)>,
    /// `CHECK` constraints (column-level and table-level).
    pub checks: Vec<CheckConstraint>,
    /// Automatic indexes from `UNIQUE` and `PRIMARY KEY`, in creation order.
    pub auto_indexes: Vec<AutoIndex>,
    /// Whether the table uses `AUTOINCREMENT` rowid allocation.
    pub autoincrement: bool,
    /// Foreign key constraints, in declaration order.
    pub foreign_keys: Vec<ForeignKey>,
}

impl TableDef {
    /// Whether the column at `index` is generated.
    #[must_use]
    pub fn is_generated(&self, index: usize) -> bool {
        self.columns
            .get(index)
            .is_some_and(|column| column.generated.is_some())
    }

    /// Whether the column at `index` is a `VIRTUAL` generated column.
    #[must_use]
    pub fn is_virtual(&self, index: usize) -> bool {
        self.columns.get(index).is_some_and(|column| {
            matches!(
                column.generated,
                Some(GeneratedColumn {
                    kind: GeneratedKind::Virtual,
                    ..
                })
            )
        })
    }

    /// Columns stored in the record, in declaration order (virtual generated
    /// columns are omitted).
    #[must_use]
    pub fn stored_columns(&self) -> Vec<usize> {
        (0..self.columns.len())
            .filter(|&index| !self.is_virtual(index))
            .collect()
    }

    /// Generated columns in dependency order.
    ///
    /// Returns the offending column name when the dependencies form a loop.
    pub fn generated_order(&self) -> Result<Vec<usize>, String> {
        let mut order = Vec::new();
        let mut done = vec![false; self.columns.len()];
        let mut stack: Vec<usize> = Vec::new();
        for index in 0..self.columns.len() {
            if self.is_generated(index) {
                self.visit_generated(index, &mut done, &mut stack, &mut order)?;
            }
        }
        Ok(order)
    }

    fn visit_generated(
        &self,
        index: usize,
        done: &mut [bool],
        stack: &mut Vec<usize>,
        order: &mut Vec<usize>,
    ) -> Result<(), String> {
        if done[index] {
            return Ok(());
        }
        if let Some(position) = stack.iter().position(|&column| column == index) {
            let loop_columns = &stack[position..];
            let culprit = loop_columns.iter().copied().max().unwrap_or(index);
            return Err(self.columns[culprit].name.clone());
        }
        stack.push(index);
        let mut dependencies = Vec::new();
        if let Some(generated) = &self.columns[index].generated {
            collect_column_names(&generated.expr, &mut dependencies);
        }
        for dependency in dependencies {
            if let Some(position) = self
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&dependency))
                && self.is_generated(position)
            {
                self.visit_generated(position, done, stack, order)?;
            }
        }
        stack.pop();
        done[index] = true;
        order.push(index);
        Ok(())
    }
}

/// Collects the unqualified column names an expression reads.
#[allow(clippy::too_many_lines)]
pub fn collect_column_names(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. } => {}
        Expr::Column { name, .. } => out.push(name.clone()),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::InSubquery { expr, .. } => {
            collect_column_names(expr, out);
        }
        Expr::Binary { left, right, .. } => {
            collect_column_names(left, out);
            collect_column_names(right, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_column_names(expr, out);
            collect_column_names(low, out);
            collect_column_names(high, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_column_names(expr, out);
            for item in list {
                collect_column_names(item, out);
            }
        }
        Expr::Function { args, order_by, .. } => {
            for arg in args {
                collect_column_names(arg, out);
            }
            for term in order_by {
                collect_column_names(&term.expr, out);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_column_names(expr, out);
            collect_column_names(pattern, out);
            if let Some(escape) = escape {
                collect_column_names(escape, out);
            }
        }
        Expr::Row(items) => {
            for item in items {
                collect_column_names(item, out);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_column_names(base, out);
            }
            for (when, then) in whens {
                collect_column_names(when, out);
                collect_column_names(then, out);
            }
            if let Some(else_expr) = else_expr {
                collect_column_names(else_expr, out);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                collect_column_names(message, out);
            }
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            collect_column_names(expr, out);
            if let Some(args) = function_args {
                for arg in args {
                    collect_column_names(arg, out);
                }
            }
        }
        Expr::Filter { function, filter } => {
            collect_column_names(function, out);
            collect_column_names(filter, out);
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            collect_column_names(function, out);
            if let Some(filter) = filter {
                collect_column_names(filter, out);
            }
            for expr in &window.partition_by {
                collect_column_names(expr, out);
            }
            for term in &window.order_by {
                collect_column_names(&term.expr, out);
            }
        }
    }
}
