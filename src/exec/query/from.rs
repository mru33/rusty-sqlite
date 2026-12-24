#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::IndexChoice;

use crate::storage::pager::TextEncoding;

/// Combined column count across all source tables.
pub(in crate::exec) fn column_count(tables: &[SourceTable]) -> usize {
    tables.iter().map(|table| table.columns.len()).sum()
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn table_info(pager: &mut Pager, table_ref: &TableRef) -> Result<TableInfo> {
    let Some(table_name) = table_ref.table_name() else {
        return Err(Error::Unsupported("table metadata for a derived table"));
    };
    if table_name.eq_ignore_ascii_case("sqlite_schema")
        || table_name.eq_ignore_ascii_case("sqlite_master")
        || table_name.eq_ignore_ascii_case("sqlite_temp_schema")
        || table_name.eq_ignore_ascii_case("sqlite_temp_master")
    {
        return Ok(TableInfo {
            name: table_ref
                .alias
                .clone()
                .unwrap_or_else(|| "sqlite_schema".to_owned()),
            root: 1,
            columns: ["type", "name", "tbl_name", "rootpage", "sql"]
                .map(str::to_owned)
                .to_vec(),
            collations: vec![Collation::Binary; 5],
            affinities: vec![
                Affinity::Text,
                Affinity::Text,
                Affinity::Text,
                Affinity::Integer,
                Affinity::Text,
            ],
            types: ["TEXT", "TEXT", "TEXT", "INT", "TEXT"]
                .map(|name| Some(name.to_owned()))
                .to_vec(),
            alias_indices: Vec::new(),
            indexes: Vec::new(),
            index_names: Vec::new(),
            stats: Statistics::default(),
            index_choice: None,
            without_rowid: false,
            defaults: Vec::new(),
            def: None,
            vtab: None,
        });
    }

    let entries = schema::load(pager)?;
    let entry = entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(table_name));

    let Some(entry) = entry else {
        // A bare eponymous module name is usable as a table.
        ensure_builtins();
        let Some(module) = crate::ext::find_module(table_name) else {
            return Err(Error::TableNotFound(table_name.to_owned()));
        };
        if !module.eponymous() {
            return Err(Error::TableNotFound(table_name.to_owned()));
        }
        let vtab_schema = table_schema_cached(pager, table_name, module.name(), &[])?;
        let width = vtab_schema.columns.len();
        return Ok(TableInfo {
            name: table_ref
                .alias
                .clone()
                .unwrap_or_else(|| table_name.to_owned()),
            root: 0,
            columns: vtab_schema
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            collations: vec![Collation::Binary; width],
            affinities: vtab_schema
                .columns
                .iter()
                .map(|column| Affinity::of_type(Some(&column.decl_type)))
                .collect(),
            types: vtab_schema
                .columns
                .iter()
                .map(|column| (!column.decl_type.is_empty()).then(|| column.decl_type.clone()))
                .collect(),
            alias_indices: Vec::new(),
            indexes: Vec::new(),
            index_names: Vec::new(),
            stats: Statistics::default(),
            index_choice: table_ref.indexed_by.clone(),
            without_rowid: false,
            defaults: Vec::new(),
            def: None,
            vtab: Some(VTabInfo {
                table: table_name.to_owned(),
                module: module.name().to_owned(),
                args: Vec::new(),
            }),
        });
    };

    if let Some(sql) = entry.sql.as_deref()
        && schema::is_create_virtual_table(sql)
    {
        let create =
            parse_virtual_sql(sql).ok_or(Error::Unsupported("this virtual table declaration"))?;
        let args = stored_args(&create.args);
        let vtab_schema = table_schema_cached(pager, &entry.name, &create.module, &args)?;
        let columns: Vec<String> = vtab_schema
            .columns
            .iter()
            .map(|column| column.name.clone())
            .collect();
        let width = columns.len();
        return Ok(TableInfo {
            name: table_ref
                .alias
                .clone()
                .unwrap_or_else(|| table_name.to_owned()),
            root: 0,
            columns,
            collations: vec![Collation::Binary; width],
            affinities: vtab_schema
                .columns
                .iter()
                .map(|column| Affinity::of_type(Some(&column.decl_type)))
                .collect(),
            types: vtab_schema
                .columns
                .iter()
                .map(|column| (!column.decl_type.is_empty()).then(|| column.decl_type.clone()))
                .collect(),
            alias_indices: Vec::new(),
            indexes: Vec::new(),
            index_names: Vec::new(),
            stats: Statistics::default(),
            index_choice: table_ref.indexed_by.clone(),
            without_rowid: false,
            defaults: Vec::new(),
            def: None,
            vtab: Some(VTabInfo {
                table: entry.name.clone(),
                module: create.module,
                args,
            }),
        });
    }

    let def = pager
        .table_def(&entry.name)?
        .ok_or(Error::Unsupported("table without a definition"))?;

    let columns: Vec<String> = def
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let collations = column_collations(&def)?;
    let affinities = column_affinities(&def);
    let alias_indices: Vec<usize> = def
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.rowid_alias)
        .map(|(index, _)| index)
        .collect();
    let mut indexes = if def.without_rowid {
        // Secondary indexes on WITHOUT ROWID tables end with primary key
        // columns instead of a rowid, which the read path does not model yet.
        Vec::new()
    } else {
        readable_indexes(&entries, table_name, &def, pager.header().text_encoding)
    };
    match &table_ref.indexed_by {
        Some(IndexChoice::NotIndexed) => indexes.clear(),
        Some(IndexChoice::Index(name)) => {
            let root = entries
                .iter()
                .find(|entry| entry.kind == "index" && entry.name.eq_ignore_ascii_case(name))
                .map(|entry| entry.root_page)
                .ok_or_else(|| Error::Message(format!("no such index: {name}")))?;
            indexes.retain(|index| index.root == root);
            if indexes.is_empty() {
                return Err(Error::Message(format!("no such index: {name}")));
            }
        }
        None => {}
    }

    Ok(TableInfo {
        name: table_ref
            .alias
            .clone()
            .unwrap_or_else(|| table_name.to_owned()),
        root: entry.root_page,
        columns,
        collations,
        affinities,
        types: def
            .columns
            .iter()
            .map(|column| column.type_name.clone())
            .collect(),
        alias_indices,
        indexes,
        index_names: entries
            .iter()
            .filter(|entry| entry.kind == "index")
            .map(|entry| (entry.root_page, entry.name.clone()))
            .collect(),
        stats: Statistics::load(pager)?,
        index_choice: table_ref.indexed_by.clone(),
        without_rowid: def.without_rowid,
        defaults: def.defaults.clone(),
        def: Some(def),
        vtab: None,
    })
}

pub(in crate::exec) fn scan_table(
    pager: &mut Pager,
    info: &TableInfo,
    filter: Option<&Expr>,
    order: &[(Expr, bool)],
    needed: Option<&NeededColumns>,
) -> Result<Source> {
    if let Some(vtab) = &info.vtab {
        return scan_named(pager, vtab, &info.name, filter);
    }
    let mut rows = Vec::new();
    let encoding = pager.header().text_encoding;

    if info.without_rowid {
        // A WITHOUT ROWID table is an index b-tree whose records hold the
        // primary key columns first, then the remaining columns.
        let mut cursor = IndexCursor::seek(pager, info.root, &[])?;
        while let Some(entry) = cursor.next_row() {
            let fields = record::parse_with(&entry?, encoding)?;
            let values = match info.def.as_ref() {
                Some(def) => decode_row(def, &fields, None)?,
                None => fields,
            };
            rows.push(SourceRow {
                values,
                rowids: vec![None],
            });
        }
        return Ok(Source {
            tables: vec![
                SourceTable::new(
                    info.name.clone(),
                    info.columns.clone(),
                    info.collations.clone(),
                    info.affinities.clone(),
                )
                .with_types(info.types.clone()),
            ],
            rows,
        });
    }

    if let Some(needed) = needed
        && let Some(rows) = covering_scan(pager, info, filter, order, needed)?
    {
        return Ok(Source {
            tables: vec![
                SourceTable::new(
                    info.name.clone(),
                    info.columns.clone(),
                    info.collations.clone(),
                    info.affinities.clone(),
                )
                .with_types(info.types.clone()),
            ],
            rows: rows
                .into_iter()
                .map(|(rowid, values)| SourceRow {
                    values,
                    rowids: vec![Some(rowid)],
                })
                .collect(),
        });
    }

    let range = filter.and_then(|filter| best_index_range(filter, info));
    let ordered = order_index(
        order,
        info,
        range.as_ref().map(|(index, plan)| (*index, plan)),
    );
    let scanned = if let Some((start, end)) = filter.and_then(|filter| rowid_bounds(filter, info)) {
        table::scan_range(pager, info.root, start, end)?
    } else if let Some((index, plan)) = range {
        // A range probe returns rows in index order; when ORDER BY wants the
        // same index in reverse, collect and flip them.
        let reverse = ordered
            .as_ref()
            .is_some_and(|(ordered, reverse)| *reverse && ordered.root == index.root);
        index_scan_rows(pager, index, Some(&plan), info.root, reverse)?
    } else if let Some((index, reverse)) = ordered {
        index_scan_rows(pager, index, None, info.root, reverse)?
    } else if let Some(IndexChoice::Index(_)) = &info.index_choice {
        // INDEXED BY forbids the table scan: walk the named index instead.
        index_scan_rows(pager, &info.indexes[0], None, info.root, false)?
    } else {
        table::scan(pager, info.root)?
    };

    for (rowid, fields) in scanned {
        let values = match info.def.as_ref() {
            Some(def) => decode_row(def, &fields, Some(rowid))?,
            None => fields,
        };
        rows.push(SourceRow {
            values,
            rowids: vec![Some(rowid)],
        });
    }

    Ok(Source {
        tables: vec![
            SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            )
            .with_types(info.types.clone())
            .with_rowid(true),
        ],
        rows,
    })
}

pub(in crate::exec) fn load_table(
    pager: &mut Pager,
    table_ref: &TableRef,
    filter: Option<&Expr>,
    order: &[(Expr, bool)],
    needed: Option<&NeededColumns>,
) -> Result<Source> {
    let info = table_info(pager, table_ref)?;
    scan_table(pager, &info, filter, order, needed)
}

/// A probe derived from comparison constraints on one index.
#[derive(Clone)]
pub(in crate::exec) struct RangePlan {
    /// Values fixed by equality on the index's leading columns.
    equality: Vec<Value>,
    /// Exclusive/inclusive lower bound on the first column after them.
    lower: Option<(Value, bool)>,
    /// Exclusive/inclusive upper bound on the first column after them.
    upper: Option<(Value, bool)>,
    /// An equality came from `IS NULL`, which SQLite costs like a range.
    null_equality: bool,
    /// A range constraint on a descending field: the whole prefix is scanned
    /// in index order and the WHERE clause filters it, so the row order still
    /// matches SQLite's descending index walk.
    descending_range: bool,
    /// An `IN` constraint: the prefix is scanned in index order and the WHERE
    /// clause keeps the listed values, matching SQLite's repeated seeks.
    in_list: bool,
}

impl RangePlan {
    fn seek_probe(&self) -> Vec<Value> {
        let mut probe = self.equality.clone();
        if let Some((lower, _)) = &self.lower {
            probe.push(lower.clone());
        }
        probe
    }

    fn has_range(&self) -> bool {
        self.lower.is_some() || self.upper.is_some()
    }

    /// Number of leading columns fixed by equality.
    pub(in crate::exec) fn equality_len(&self) -> usize {
        self.equality.len()
    }

    /// Lower bound and whether it is inclusive.
    pub(in crate::exec) fn lower(&self) -> Option<&(Value, bool)> {
        self.lower.as_ref()
    }

    /// Upper bound and whether it is inclusive.
    pub(in crate::exec) fn upper(&self) -> Option<&(Value, bool)> {
        self.upper.as_ref()
    }

    /// Whether an `IN` constraint drives this scan.
    pub(in crate::exec) fn in_list(&self) -> bool {
        self.in_list
    }
}

/// Columns a query reads, for deciding whether an index covers it.
#[derive(Clone, Default)]
pub(in crate::exec) struct NeededColumns {
    /// `*` or `table.*`: every column is read.
    wildcard: bool,
    /// Referenced column names.
    names: BTreeSet<String>,
    /// An expression the collector does not understand (subquery, window).
    unsupported: bool,
}

impl NeededColumns {
    /// Collects the columns read by a single-table SELECT.
    pub(in crate::exec) fn collect(select: &Select) -> Self {
        let mut needed = Self::default();
        for item in &select.items {
            match item {
                SelectItem::Wildcard(_) => needed.wildcard = true,
                SelectItem::Expr { expr, .. } => needed.add(expr),
            }
        }
        if let Some(filter) = &select.filter {
            needed.add(filter);
        }
        for expr in &select.group_by {
            needed.add(expr);
        }
        if let Some(having) = &select.having {
            needed.add(having);
        }
        for term in &select.order_by {
            needed.add(&term.expr);
        }
        if !select.window_defs.is_empty() {
            needed.unsupported = true;
        }
        needed
    }

    fn add(&mut self, expr: &Expr) {
        match expr {
            Expr::Column { name, .. } => {
                if name == "*" {
                    self.wildcard = true;
                } else {
                    self.names.insert(name.clone());
                }
            }
            Expr::Literal(_) | Expr::TriggerValue { .. } | Expr::Parameter(_) => {}
            Expr::Unary { expr, .. }
            | Expr::Parenthesized(expr)
            | Expr::Collate { expr, .. }
            | Expr::Cast { expr, .. } => self.add(expr),
            Expr::Binary { left, right, .. } => {
                self.add(left);
                self.add(right);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.add(expr);
                self.add(low);
                self.add(high);
            }
            Expr::InList { expr, list, .. } => {
                self.add(expr);
                for item in list {
                    self.add(item);
                }
            }
            Expr::Function { args, .. } => {
                for arg in args {
                    // `count(*)` reads no column.
                    if let Expr::Column { name, .. } = arg
                        && name == "*"
                    {
                        continue;
                    }
                    self.add(arg);
                }
            }
            Expr::Like {
                expr,
                pattern,
                escape,
            } => {
                self.add(expr);
                self.add(pattern);
                if let Some(escape) = escape {
                    self.add(escape);
                }
            }
            Expr::Case {
                base,
                whens,
                else_expr,
            } => {
                if let Some(base) = base {
                    self.add(base);
                }
                for (when, then) in whens {
                    self.add(when);
                    self.add(then);
                }
                if let Some(else_expr) = else_expr {
                    self.add(else_expr);
                }
            }
            Expr::Raise { message, .. } => {
                if let Some(message) = message {
                    self.add(message);
                }
            }
            Expr::Filter { function, filter } => {
                self.add(function);
                self.add(filter);
            }
            Expr::Subquery(_)
            | Expr::Exists { .. }
            | Expr::InSubquery { .. }
            | Expr::InTable { .. }
            | Expr::Row(_)
            | Expr::Window { .. } => self.unsupported = true,
        }
    }

    /// Whether `index` holds every value the query reads.
    pub(in crate::exec) fn covered_by(&self, info: &TableInfo, index: &IndexInfo) -> bool {
        if self.wildcard || self.unsupported || info.without_rowid {
            return false;
        }
        for name in &self.names {
            if let Some(column) = info
                .columns
                .iter()
                .position(|candidate| candidate.eq_ignore_ascii_case(name))
            {
                if info.alias_indices.contains(&column) {
                    // The rowid is the last field of every index record.
                    continue;
                }
                if !index.column_indices.contains(&column) {
                    return false;
                }
            } else if !eval::is_rowid_name(name) {
                return false;
            }
        }
        true
    }
}

/// Constraints gathered on one index column.
#[derive(Default)]
struct ColumnBounds {
    equality: Option<Value>,
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
    in_list: bool,
}

/// One comparison extracted from a WHERE conjunct.
enum Comparison {
    Eq(Value),
    IsNull,
    Gt(Value),
    GtEq(Value),
    Lt(Value),
    LtEq(Value),
}

/// Reads `column <op> constant` (or the mirrored form) from a conjunct,
/// returning the column name, the comparison and its collation.
fn comparison_term<'a>(
    expr: &'a Expr,
    columns: &[String],
    collations: &[Collation],
) -> Option<(&'a str, Comparison, Collation)> {
    let Expr::Binary { left, op, right } = expr else {
        return None;
    };
    if matches!(op, BinaryOp::And | BinaryOp::Or) {
        return None;
    }
    let collation = comparison_collation(left, right, columns, collations);
    let (column, op, value_expr) = if let Expr::Column { name, .. } = &**left {
        (name.as_str(), *op, &**right)
    } else if let Expr::Column { name, .. } = &**right {
        let flipped = match op {
            BinaryOp::Gt => BinaryOp::Lt,
            BinaryOp::GtEq => BinaryOp::LtEq,
            BinaryOp::Lt => BinaryOp::Gt,
            BinaryOp::LtEq => BinaryOp::GtEq,
            other => *other,
        };
        (name.as_str(), flipped, &**left)
    } else {
        return None;
    };
    let value = eval_constant(value_expr).ok()?;
    let comparison = match op {
        BinaryOp::Eq => Comparison::Eq(value),
        BinaryOp::Is if value.is_null() => Comparison::IsNull,
        BinaryOp::Gt => Comparison::Gt(value),
        BinaryOp::GtEq => Comparison::GtEq(value),
        BinaryOp::Lt => Comparison::Lt(value),
        BinaryOp::LtEq => Comparison::LtEq(value),
        _ => return None,
    };
    Some((column, comparison, collation))
}

/// Tightens a lower bound with another one, keeping the strongest.
fn tighten_lower(
    current: Option<(Value, bool)>,
    value: Value,
    inclusive: bool,
    collation: Collation,
) -> (Value, bool) {
    let Some((existing, existing_inclusive)) = current else {
        return (value, inclusive);
    };
    match value.sort_cmp_with(&existing, collation) {
        Ordering::Greater => (value, inclusive),
        Ordering::Equal => (existing, existing_inclusive && inclusive),
        Ordering::Less => (existing, existing_inclusive),
    }
}

/// Tightens an upper bound with another one, keeping the strongest.
fn tighten_upper(
    current: Option<(Value, bool)>,
    value: Value,
    inclusive: bool,
    collation: Collation,
) -> (Value, bool) {
    let Some((existing, existing_inclusive)) = current else {
        return (value, inclusive);
    };
    match value.sort_cmp_with(&existing, collation) {
        Ordering::Less => (value, inclusive),
        Ordering::Equal => (existing, existing_inclusive && inclusive),
        Ordering::Greater => (existing, existing_inclusive),
    }
}

/// Derives an index range probe from the WHERE clause.
///
/// Only leading columns are usable: equalities extend the probe prefix, then
/// at most one column may carry range bounds. A range on a descending key
/// field is left to the full scan, which returns exactly the same rows.
#[allow(clippy::too_many_lines, clippy::single_match_else)]
fn range_plan(filter: &Expr, info: &TableInfo, index: &IndexInfo) -> Option<RangePlan> {
    let mut bounds: Vec<Option<ColumnBounds>> =
        (0..index.column_indices.len()).map(|_| None).collect();
    let mut mark_descending = false;
    for conjunct in split_conjuncts(filter) {
        let in_operand = match conjunct {
            Expr::InList {
                expr, not: false, ..
            }
            | Expr::InSubquery {
                expr, not: false, ..
            } => Some(&**expr),
            _ => None,
        };
        if let Some(operand) = in_operand
            && let Expr::Column { name, .. } = operand
            && let Some(position) = index_position(info, index, name)
            && index.key_info.field(position).collation
                == column_declared_collation(operand, &info.columns, &info.collations)
                    .unwrap_or_default()
        {
            bounds[position]
                .get_or_insert_with(ColumnBounds::default)
                .in_list = true;
            continue;
        }
        match conjunct {
            Expr::Between {
                expr,
                low,
                high,
                not: false,
            } => {
                let Expr::Column { name, .. } = &**expr else {
                    continue;
                };
                let Some(position) = index_position(info, index, name) else {
                    continue;
                };
                if index.key_info.field(position).descending {
                    bounds[position].get_or_insert_with(ColumnBounds::default);
                    mark_descending = true;
                    continue;
                }
                let collation = comparison_collation(expr, low, &info.columns, &info.collations);
                if index.key_info.field(position).collation != collation {
                    continue;
                }
                let (Some(low), Some(high)) = (eval_constant(low).ok(), eval_constant(high).ok())
                else {
                    continue;
                };
                if low.is_null() || high.is_null() {
                    continue;
                }
                let affinity = info.affinities.get(index.column_indices[position]).copied();
                let low = eval::apply_optional_affinity(low, affinity);
                let high = eval::apply_optional_affinity(high, affinity);
                let entry = bounds[position].get_or_insert_with(ColumnBounds::default);
                entry.lower = Some(tighten_lower(entry.lower.take(), low, true, collation));
                entry.upper = Some(tighten_upper(entry.upper.take(), high, true, collation));
            }
            _ => {
                let Some((name, comparison, collation)) =
                    comparison_term(conjunct, &info.columns, &info.collations)
                else {
                    continue;
                };
                let Some(position) = index_position(info, index, name) else {
                    continue;
                };
                if index.key_info.field(position).collation != collation {
                    continue;
                }
                let affinity = info.affinities.get(index.column_indices[position]).copied();
                let entry = bounds[position].get_or_insert_with(ColumnBounds::default);
                match comparison {
                    Comparison::Eq(value) => {
                        entry.equality = Some(eval::apply_optional_affinity(value, affinity));
                    }
                    Comparison::IsNull => entry.equality = Some(Value::Null),
                    Comparison::Gt(value) => {
                        if index.key_info.field(position).descending {
                            mark_descending = true;
                            continue;
                        }
                        let value = eval::apply_optional_affinity(value, affinity);
                        if value.is_null() {
                            continue;
                        }
                        entry.lower =
                            Some(tighten_lower(entry.lower.take(), value, false, collation));
                    }
                    Comparison::GtEq(value) => {
                        if index.key_info.field(position).descending {
                            mark_descending = true;
                            continue;
                        }
                        let value = eval::apply_optional_affinity(value, affinity);
                        if value.is_null() {
                            continue;
                        }
                        entry.lower =
                            Some(tighten_lower(entry.lower.take(), value, true, collation));
                    }
                    Comparison::Lt(value) => {
                        if index.key_info.field(position).descending {
                            mark_descending = true;
                            continue;
                        }
                        let value = eval::apply_optional_affinity(value, affinity);
                        if value.is_null() {
                            continue;
                        }
                        entry.upper =
                            Some(tighten_upper(entry.upper.take(), value, false, collation));
                    }
                    Comparison::LtEq(value) => {
                        if index.key_info.field(position).descending {
                            mark_descending = true;
                            continue;
                        }
                        let value = eval::apply_optional_affinity(value, affinity);
                        if value.is_null() {
                            continue;
                        }
                        entry.upper =
                            Some(tighten_upper(entry.upper.take(), value, true, collation));
                    }
                }
            }
        }
    }

    let mut plan = RangePlan {
        equality: Vec::new(),
        lower: None,
        upper: None,
        null_equality: false,
        descending_range: false,
        in_list: false,
    };
    for entry in bounds.iter().flatten() {
        if let Some(value) = &entry.equality {
            plan.null_equality |= value.is_null();
            plan.equality.push(value.clone());
        } else {
            plan.lower.clone_from(&entry.lower);
            plan.upper.clone_from(&entry.upper);
            plan.in_list = entry.in_list;
            break;
        }
    }
    plan.descending_range = mark_descending;
    if plan.equality.is_empty() && !plan.has_range() && !plan.descending_range && !plan.in_list {
        return None;
    }
    Some(plan)
}

/// Position of `name` among an index's key columns.
fn index_position(info: &TableInfo, index: &IndexInfo, name: &str) -> Option<usize> {
    let column = info
        .columns
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name))?;
    index.column_indices.iter().position(|&key| key == column)
}

/// Index name of an index, from the schema entries `table_info` recorded.
pub(in crate::exec) fn index_name<'a>(info: &'a TableInfo, index: &IndexInfo) -> Option<&'a str> {
    info.index_names
        .iter()
        .find(|(root, _)| *root == index.root)
        .map(|(_, name)| name.as_str())
}

/// Estimated rows a range probe visits, from `sqlite_stat1` when available.
fn estimate_range(info: &TableInfo, index: &IndexInfo, plan: &RangePlan) -> i64 {
    let base = index_name(info, index)
        .and_then(|name| info.stats.index_prefix_rows(name, plan.equality.len()))
        .or_else(|| info.stats.table_rows(&info.name))
        .unwrap_or(1_000_000);
    if plan.has_range() && !plan.descending_range {
        (base / 4).max(1)
    } else {
        base
    }
}

/// Chooses the most selective usable index probe: most equality columns
/// first, then a range, then the smallest estimated row count.
#[allow(clippy::type_complexity)]
pub(in crate::exec) fn best_index_range<'a>(
    filter: &Expr,
    info: &'a TableInfo,
) -> Option<(&'a IndexInfo, RangePlan)> {
    let mut best: Option<(&IndexInfo, RangePlan, (usize, bool, i64, i64))> = None;
    for index in &info.indexes {
        let Some(plan) = range_plan(filter, info, index) else {
            continue;
        };
        // A pure range scan reads every entry of the index, so a narrower
        // index is cheaper. With equality terms SQLite prefers the index
        // created last, which the schema order gives us.
        let width = if (plan.equality.is_empty() || plan.null_equality) && !plan.in_list {
            -(index.column_indices.len() as i64)
        } else {
            0
        };
        let score = (
            plan.equality.len(),
            plan.has_range(),
            -estimate_range(info, index, &plan),
            width,
        );
        let better = match best.as_ref() {
            None => true,
            Some((_, _, current)) => {
                score > *current
                    || (score == *current
                        && (!plan.equality.is_empty() || plan.in_list)
                        && !plan.null_equality)
            }
        };
        if better {
            best = Some((index, plan, score));
        }
    }
    best.map(|(index, plan, _)| (index, plan))
}

/// Whether ORDER BY can read rows straight from an index, and whether that
/// means walking it backwards.
///
/// Equality constraints on leading index columns are a fixed prefix, so
/// ORDER BY may start matching after them: `WHERE a = 1 ORDER BY b DESC` can
/// walk an `(a, b)` index backwards.
pub(in crate::exec) fn order_index<'a>(
    order: &[(Expr, bool)],
    info: &'a TableInfo,
    range: Option<(&IndexInfo, &RangePlan)>,
) -> Option<(&'a IndexInfo, bool)> {
    if order.is_empty() {
        return None;
    }
    let mut best: Option<(&IndexInfo, bool, usize)> = None;
    for index in &info.indexes {
        let offset = match range {
            Some((range_index, plan)) if range_index.root == index.root => plan.equality.len(),
            _ => 0,
        };
        if order.len() + offset > index.column_indices.len() {
            continue;
        }
        let mut forward = true;
        let mut reverse = true;
        for (position, (expr, descending)) in order.iter().enumerate() {
            let position = offset + position;
            let Expr::Column { table, name } = expr else {
                forward = false;
                reverse = false;
                break;
            };
            if let Some(qualifier) = table
                && !qualifier.eq_ignore_ascii_case(&info.name)
            {
                forward = false;
                reverse = false;
                break;
            }
            let Some(column) = info
                .columns
                .iter()
                .position(|candidate| candidate.eq_ignore_ascii_case(name))
            else {
                forward = false;
                reverse = false;
                break;
            };
            if index.column_indices.get(position) != Some(&column) {
                forward = false;
                reverse = false;
                break;
            }
            let term_collation = explicit_collation(expr)
                .or_else(|| info.collations.get(column).copied())
                .unwrap_or_default();
            if index.key_info.field(position).collation != term_collation {
                forward = false;
                reverse = false;
                break;
            }
            if *descending == index.key_info.field(position).descending {
                reverse = false;
            } else {
                forward = false;
            }
        }
        let matched = if forward { true } else { reverse };
        if !matched {
            continue;
        }
        let reverse = !forward;
        if best.as_ref().is_none_or(|(_, best_reverse, best_len)| {
            order.len() > *best_len || (order.len() == *best_len && !reverse && *best_reverse)
        }) {
            best = Some((index, reverse, order.len()));
        }
    }
    best.map(|(index, reverse, _)| (index, reverse))
}

/// Rowids of an index range (or of the whole index), in index order.
fn index_rowids(
    pager: &mut Pager,
    index: &IndexInfo,
    plan: Option<&RangePlan>,
) -> Result<Vec<i64>> {
    Ok(index_entries(pager, index, plan)?
        .into_iter()
        .map(|(rowid, _)| rowid)
        .collect())
}

/// `(rowid, key values)` of an index range (or of the whole index), in index
/// order.
fn index_entries(
    pager: &mut Pager,
    index: &IndexInfo,
    plan: Option<&RangePlan>,
) -> Result<Vec<(i64, Vec<Value>)>> {
    let probe = plan.map(RangePlan::seek_probe).unwrap_or_default();
    let encoding = pager.header().text_encoding;
    let mut cursor = IndexCursor::seek_with_key_info(pager, index.root, &probe, &index.key_info)?;
    let mut entries = Vec::new();
    while let Some(entry) = cursor.next_row() {
        let values = record::parse_with(&entry?, encoding)?;
        if let Some(plan) = plan {
            if !plan.equality.is_empty()
                && index.key_info.compare_prefix(&plan.equality, &values) != Ordering::Equal
            {
                break;
            }
            if let Some((lower, inclusive)) = &plan.lower {
                let mut bound = plan.equality.clone();
                bound.push(lower.clone());
                let ordering = index.key_info.compare_prefix(&bound, &values);
                // `Greater` means the entry sorts before the bound (only
                // possible without a seek), `Equal` is the bound itself.
                if ordering == Ordering::Greater || (ordering == Ordering::Equal && !inclusive) {
                    continue;
                }
            }
            if let Some((upper, inclusive)) = &plan.upper {
                let mut bound = plan.equality.clone();
                bound.push(upper.clone());
                match index.key_info.compare_prefix(&bound, &values) {
                    Ordering::Less => break,
                    Ordering::Equal if !inclusive => break,
                    _ => {}
                }
            }
        }
        match values.last() {
            Some(Value::Integer(rowid)) => entries.push((*rowid, values)),
            _ => return Err(Error::InvalidDatabase("index entry without a rowid")),
        }
    }
    Ok(entries)
}

/// Reads a table through an index that covers every column the query needs,
/// without touching the table b-tree. `None` when the chosen index does not
/// cover the query.
#[allow(clippy::type_complexity)]
fn covering_scan(
    pager: &mut Pager,
    info: &TableInfo,
    filter: Option<&Expr>,
    order: &[(Expr, bool)],
    needed: &NeededColumns,
) -> Result<Option<Vec<(i64, Vec<Value>)>>> {
    if info.without_rowid {
        return Ok(None);
    }
    let range = filter.and_then(|filter| best_index_range(filter, info));
    let ordered = order_index(
        order,
        info,
        range.as_ref().map(|(index, plan)| (*index, plan)),
    );
    let chosen = if let Some((index, plan)) = &range {
        let reverse = ordered
            .as_ref()
            .is_some_and(|(ordered, reverse)| *reverse && ordered.root == index.root);
        Some((*index, Some(plan), reverse))
    } else if let Some((index, reverse)) = &ordered {
        Some((*index, None, *reverse))
    } else {
        info.indexes
            .iter()
            .find(|index| needed.covered_by(info, index))
            .map(|index| (index, None, false))
    };
    let Some((index, plan, reverse)) = chosen else {
        return Ok(None);
    };
    if !needed.covered_by(info, index) {
        return Ok(None);
    }
    let mut entries = index_entries(pager, index, plan)?;
    if reverse {
        entries.reverse();
    }
    let mut rows = Vec::with_capacity(entries.len());
    for (rowid, key) in entries {
        let mut values = vec![Value::Null; info.columns.len()];
        for (position, &column) in index.column_indices.iter().enumerate() {
            if let Some(value) = key.get(position) {
                // SQLite stores integral reals as integers and restores them
                // for REAL-affinity columns on read.
                values[column] = match value {
                    Value::Integer(integer) if info.affinities[column] == Affinity::Real => {
                        Value::Real(*integer as f64)
                    }
                    value => value.clone(),
                };
            }
        }
        for &alias in &info.alias_indices {
            values[alias] = Value::Integer(rowid);
        }
        rows.push((rowid, values));
    }
    Ok(Some(rows))
}

/// Fetches rows through an index range, optionally in reverse index order.
fn index_scan_rows(
    pager: &mut Pager,
    index: &IndexInfo,
    plan: Option<&RangePlan>,
    table_root: u32,
    reverse: bool,
) -> Result<Vec<(i64, Vec<Value>)>> {
    let mut rowids = index_rowids(pager, index, plan)?;
    if reverse {
        rowids.reverse();
    }
    let mut rows = Vec::with_capacity(rowids.len());
    for rowid in rowids {
        if let Some(values) = table::lookup(pager, table_root, rowid)? {
            rows.push((rowid, values));
        }
    }
    Ok(rows)
}

/// Expands CTEs and views in a query before it runs.
pub(in crate::exec) fn normalize_select(pager: &mut Pager, select: &mut Select) -> Result<()> {
    let mut resolver = CteResolver::default();
    resolver.resolve_select(select)?;
    resolve_views(pager, select)
}

pub(in crate::exec) fn normalize_compound(
    pager: &mut Pager,
    compound: &mut Compound,
) -> Result<()> {
    let mut resolver = CteResolver::default();
    let pushed = match compound.with.take() {
        Some(with) => {
            resolver.push(&with)?;
            true
        }
        None => false,
    };
    for part in &mut compound.parts {
        resolver.resolve_select(part)?;
    }
    for term in &mut compound.order_by {
        resolver.resolve_expr(&mut term.expr)?;
    }
    if let Some(limit) = &mut compound.limit {
        resolver.resolve_expr(limit)?;
    }
    if let Some(offset) = &mut compound.offset {
        resolver.resolve_expr(offset)?;
    }
    if pushed {
        resolver.pop();
    }
    for part in &mut compound.parts {
        resolve_views(pager, part)?;
    }
    Ok(())
}

/// Expands CTEs and views in a query body.
pub(in crate::exec) fn normalize_query(pager: &mut Pager, query: &mut Query) -> Result<()> {
    match query {
        Query::Select(select) => normalize_select(pager, select),
        Query::Compound(compound) => normalize_compound(pager, compound),
    }
}

fn resolve_views_query_in(
    pager: &mut Pager,
    query: &mut Query,
    default: Option<ViewDatabase>,
) -> Result<()> {
    match query {
        Query::Select(select) => resolve_views_in(pager, select, default),
        Query::Compound(compound) => {
            for part in &mut compound.parts {
                resolve_views_in(pager, part, default)?;
            }
            Ok(())
        }
    }
}

/// Replaces views in the FROM clause with their definitions.
pub(in crate::exec) fn resolve_views(pager: &mut Pager, select: &mut Select) -> Result<()> {
    resolve_views_in(pager, select, None)
}

/// Which database a relation reference resolves against.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewDatabase {
    Main,
    Temp,
    Attached(usize),
}

fn find_relation(entries: &[schema::SchemaEntry], name: &str) -> Option<schema::SchemaEntry> {
    entries
        .iter()
        .find(|entry| {
            matches!(entry.kind.as_str(), "table" | "view") && entry.name.eq_ignore_ascii_case(name)
        })
        .cloned()
}

/// Schema entries of an attached database, or none when it is gone.
fn attached_entries(pager: &mut Pager, index: usize) -> Result<Vec<schema::SchemaEntry>> {
    match pager.attached_mut(index) {
        Some(sub) => Ok(schema::load(sub)?.as_ref().clone()),
        None => Ok(Vec::new()),
    }
}

/// The attached database's name, used to qualify names inside its views.
fn attached_name(pager: &Pager, index: usize) -> Option<String> {
    pager
        .attached_databases()
        .get(index)
        .map(|database| database.name().to_owned())
}

/// Replaces views in the FROM clause with their definitions.
///
/// `default` is the attached database an unqualified name belongs to, set
/// while expanding a view defined there: SQLite resolves every unqualified
/// table name inside such a view against the view's own database.
#[allow(clippy::too_many_lines)]
fn resolve_views_in(
    pager: &mut Pager,
    select: &mut Select,
    default: Option<ViewDatabase>,
) -> Result<()> {
    // One schema read per invocation, shared by every FROM item. TEMP views
    // shadow main ones for unqualified names.
    let entries = schema::load(pager)?;
    let temp_entries = pager.temp_schema_entries()?;
    for table_ref in &mut select.from {
        match &mut table_ref.source {
            TableSource::Subquery(inner) => {
                // Resolve views inside a derived table while the enclosing
                // view is still on the stack, so cycles through subqueries are
                // caught instead of recursing forever at execution time.
                resolve_views_query_in(pager, inner, default)?;
                continue;
            }
            TableSource::RecursiveCte(cte) => {
                resolve_views_query_in(pager, &mut cte.initial, default)?;
                resolve_views_query_in(pager, &mut cte.term, default)?;
                continue;
            }
            TableSource::Function { .. } | TableSource::TableValuedFunction { .. } => continue,
            TableSource::Join(tables) => {
                for table in tables {
                    if let TableSource::Subquery(inner) = &mut table.source {
                        resolve_views_query_in(pager, inner, default)?;
                    }
                }
                continue;
            }
            TableSource::Table(_) | TableSource::CteRef(_) => {}
        }
        let TableSource::Table(name) = &table_ref.source else {
            continue;
        };
        let name = name.clone();
        let explicit = table_ref.schema.as_deref();
        let (entry, origin) = match explicit {
            Some(schema) if schema.eq_ignore_ascii_case("main") => {
                (find_relation(&entries, &name), Some(ViewDatabase::Main))
            }
            Some(schema) if schema.eq_ignore_ascii_case("temp") => (
                temp_entries
                    .as_deref()
                    .and_then(|entries| find_relation(entries, &name)),
                Some(ViewDatabase::Temp),
            ),
            Some(schema) => match pager.attached_index(schema) {
                Some(index) => (
                    find_relation(&attached_entries(pager, index)?, &name),
                    Some(ViewDatabase::Attached(index)),
                ),
                None => (None, None),
            },
            None => match default {
                Some(ViewDatabase::Main) => {
                    (find_relation(&entries, &name), Some(ViewDatabase::Main))
                }
                Some(ViewDatabase::Temp) => (
                    temp_entries
                        .as_deref()
                        .and_then(|entries| find_relation(entries, &name)),
                    Some(ViewDatabase::Temp),
                ),
                Some(ViewDatabase::Attached(index)) => (
                    find_relation(&attached_entries(pager, index)?, &name),
                    Some(ViewDatabase::Attached(index)),
                ),
                None => {
                    let mut found = temp_entries
                        .as_deref()
                        .and_then(|entries| find_relation(entries, &name))
                        .map(|entry| (entry, ViewDatabase::Temp));
                    if found.is_none() {
                        found =
                            find_relation(&entries, &name).map(|entry| (entry, ViewDatabase::Main));
                    }
                    let mut index = 0;
                    while found.is_none() && index < pager.attached_databases().len() {
                        found = find_relation(&attached_entries(pager, index)?, &name)
                            .map(|entry| (entry, ViewDatabase::Attached(index)));
                        index += 1;
                    }
                    match found {
                        Some((entry, origin)) => (Some(entry), Some(origin)),
                        None => (None, None),
                    }
                }
            },
        };
        // Only the winning relation expands when it is a view: a TEMP table
        // shadows a main view of the same name.
        let Some(entry) = entry.filter(|entry| entry.kind == "view") else {
            continue;
        };
        let view_key = match origin {
            Some(ViewDatabase::Main) => format!("main:{}", entry.name),
            Some(ViewDatabase::Temp) => format!("temp:{}", entry.name),
            Some(ViewDatabase::Attached(index)) => format!("attached{index}:{}", entry.name),
            None => entry.name.clone(),
        };
        if pager.view_active(&view_key) {
            return Err(Error::Message(format!(
                "view {} is circularly defined",
                entry.name
            )));
        }
        let Some(sql) = entry.sql.as_deref() else {
            continue;
        };
        let view = parser::parse_view_def(sql)?;

        // The database the view lives in, whose names its body resolves
        // against. TEMP views may reference any database; every other view is
        // bound to the database that holds it.
        let defining = match origin {
            Some(ViewDatabase::Main) if pager.logical_name().eq_ignore_ascii_case("temp") => {
                // When the TEMP database is the active pager its MAIN schema
                // holds TEMP views, which may reference the whole connection.
                None
            }
            Some(ViewDatabase::Main) => Some(ViewDatabase::Main),
            Some(ViewDatabase::Attached(index)) => Some(ViewDatabase::Attached(index)),
            _ => None,
        };
        let mut body = *view.select;
        if let Some(database) = defining {
            // CTE references must be expanded before names are qualified: a
            // CTE name is not a table of the defining database.
            let mut resolver = CteResolver::default();
            resolver.resolve_query(&mut body)?;
            let schema_name = match database {
                ViewDatabase::Main => Some("main".to_owned()),
                ViewDatabase::Attached(index) => attached_name(pager, index),
                ViewDatabase::Temp => None,
            };
            if let Some(schema_name) = schema_name {
                qualify_query(&mut body, &schema_name);
            }
        }
        pager.push_view(view_key);
        let result = if defining.is_some() {
            resolve_views_query_in(pager, &mut body, defining)
        } else {
            normalize_query(pager, &mut body)
        };
        pager.pop_view();
        result?;

        if table_ref.alias.is_none() {
            table_ref.alias = Some(view.name.clone());
        }
        table_ref.column_aliases = view.columns;
        // The body runs in the connection's context, not the temp pager's.
        table_ref.schema = None;
        table_ref.source = TableSource::Subquery(Box::new(body));
    }
    Ok(())
}

/// Rewrites every table reference in `query`, including those in nested
/// subqueries and expressions.
pub(in crate::exec) fn rewrite_query_tables(
    query: &mut Query,
    rewrite: &mut dyn FnMut(&mut TableRef),
) {
    match query {
        Query::Select(select) => rewrite_select_tables(select, rewrite),
        Query::Compound(compound) => {
            if let Some(with) = &mut compound.with {
                for cte in &mut with.ctes {
                    rewrite_query_tables(&mut cte.body, rewrite);
                }
            }
            for part in &mut compound.parts {
                rewrite_select_tables(part, rewrite);
            }
            for term in &mut compound.order_by {
                rewrite_expr_tables(&mut term.expr, rewrite);
            }
            if let Some(expr) = &mut compound.limit {
                rewrite_expr_tables(expr, rewrite);
            }
            if let Some(expr) = &mut compound.offset {
                rewrite_expr_tables(expr, rewrite);
            }
        }
    }
}

fn rewrite_select_tables(select: &mut Select, rewrite: &mut dyn FnMut(&mut TableRef)) {
    if let Some(with) = &mut select.with {
        for cte in &mut with.ctes {
            rewrite_query_tables(&mut cte.body, rewrite);
        }
    }
    for table in &mut select.from {
        rewrite_table_ref_tables(table, rewrite);
    }
    for item in &mut select.items {
        if let SelectItem::Expr { expr, .. } = item {
            rewrite_expr_tables(expr, rewrite);
        }
    }
    if let Some(filter) = &mut select.filter {
        rewrite_expr_tables(filter, rewrite);
    }
    for group in &mut select.group_by {
        rewrite_expr_tables(group, rewrite);
    }
    if let Some(having) = &mut select.having {
        rewrite_expr_tables(having, rewrite);
    }
    for def in &mut select.window_defs {
        rewrite_window_tables(&mut def.spec, rewrite);
    }
    for term in &mut select.order_by {
        rewrite_expr_tables(&mut term.expr, rewrite);
    }
    if let Some(limit) = &mut select.limit {
        rewrite_expr_tables(limit, rewrite);
    }
    if let Some(offset) = &mut select.offset {
        rewrite_expr_tables(offset, rewrite);
    }
    if let Some(rows) = &mut select.values {
        for row in rows {
            for expr in row {
                rewrite_expr_tables(expr, rewrite);
            }
        }
    }
}

/// Rewrites one FROM item and everything nested inside it.
pub(in crate::exec) fn rewrite_table_ref_tables(
    table: &mut TableRef,
    rewrite: &mut dyn FnMut(&mut TableRef),
) {
    rewrite(table);
    if let Some(on) = &mut table.on {
        rewrite_expr_tables(on, rewrite);
    }
    if let JoinConstraint::On(on) = &mut table.constraint {
        rewrite_expr_tables(on, rewrite);
    }
    match &mut table.source {
        TableSource::Table(_) | TableSource::CteRef(_) => {}
        TableSource::Subquery(query) => rewrite_query_tables(query, rewrite),
        TableSource::RecursiveCte(cte) => {
            rewrite_query_tables(&mut cte.initial, rewrite);
            rewrite_query_tables(&mut cte.term, rewrite);
            for term in &mut cte.order_by {
                rewrite_expr_tables(&mut term.expr, rewrite);
            }
            if let Some(expr) = &mut cte.limit {
                rewrite_expr_tables(expr, rewrite);
            }
            if let Some(expr) = &mut cte.offset {
                rewrite_expr_tables(expr, rewrite);
            }
        }
        TableSource::Function { args, .. } | TableSource::TableValuedFunction { args, .. } => {
            for arg in args {
                rewrite_expr_tables(arg, rewrite);
            }
        }
        TableSource::Join(tables) => {
            for table in tables {
                rewrite_table_ref_tables(table, rewrite);
            }
        }
    }
}

fn rewrite_window_tables(window: &mut WindowSpec, rewrite: &mut dyn FnMut(&mut TableRef)) {
    for expr in &mut window.partition_by {
        rewrite_expr_tables(expr, rewrite);
    }
    for term in &mut window.order_by {
        rewrite_expr_tables(&mut term.expr, rewrite);
    }
    if let Some(frame) = &mut window.frame {
        for bound in [&mut frame.start, &mut frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                    rewrite_expr_tables(expr, rewrite);
                }
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
}

/// Rewrites every table reference inside `expr`'s subqueries.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn rewrite_expr_tables(
    expr: &mut Expr,
    rewrite: &mut dyn FnMut(&mut TableRef),
) {
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::TriggerValue { .. } | Expr::Column { .. } => {
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => rewrite_expr_tables(expr, rewrite),
        Expr::Binary { left, right, .. } => {
            rewrite_expr_tables(left, rewrite);
            rewrite_expr_tables(right, rewrite);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            rewrite_expr_tables(expr, rewrite);
            rewrite_expr_tables(low, rewrite);
            rewrite_expr_tables(high, rewrite);
        }
        Expr::InList { expr, list, .. } => {
            rewrite_expr_tables(expr, rewrite);
            for item in list {
                rewrite_expr_tables(item, rewrite);
            }
        }
        Expr::Function { args, order_by, .. } => {
            for arg in args {
                rewrite_expr_tables(arg, rewrite);
            }
            for term in order_by {
                rewrite_expr_tables(&mut term.expr, rewrite);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            rewrite_expr_tables(expr, rewrite);
            rewrite_expr_tables(pattern, rewrite);
            if let Some(escape) = escape {
                rewrite_expr_tables(escape, rewrite);
            }
        }
        Expr::Subquery(query) => rewrite_query_tables(query, rewrite),
        Expr::Exists { subquery, .. } => rewrite_query_tables(subquery, rewrite),
        Expr::InSubquery { expr, subquery, .. } => {
            rewrite_expr_tables(expr, rewrite);
            rewrite_query_tables(subquery, rewrite);
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            rewrite_expr_tables(expr, rewrite);
            for arg in function_args.iter_mut().flatten() {
                rewrite_expr_tables(arg, rewrite);
            }
        }
        Expr::Row(items) => {
            for item in items {
                rewrite_expr_tables(item, rewrite);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                rewrite_expr_tables(base, rewrite);
            }
            for (when, then) in whens {
                rewrite_expr_tables(when, rewrite);
                rewrite_expr_tables(then, rewrite);
            }
            if let Some(else_expr) = else_expr {
                rewrite_expr_tables(else_expr, rewrite);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                rewrite_expr_tables(message, rewrite);
            }
        }
        Expr::Filter { function, filter } => {
            rewrite_expr_tables(function, rewrite);
            rewrite_expr_tables(filter, rewrite);
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            rewrite_expr_tables(function, rewrite);
            if let Some(filter) = filter {
                rewrite_expr_tables(filter, rewrite);
            }
            rewrite_window_tables(window, rewrite);
        }
    }
}

/// Qualifies every unqualified table name in `query` with `schema`, the way
/// SQLite fixes up a view defined in an attached database.
///
/// CTE references must already be expanded: only real table names are
/// qualified.
fn qualify_query(query: &mut Query, schema: &str) {
    let schema = schema.to_owned();
    rewrite_query_tables(query, &mut |table| {
        if matches!(table.source, TableSource::Table(_)) && table.schema.is_none() {
            table.schema = Some(schema.clone());
        }
    });
}

/// Turns a table-valued pragma result into a FROM source.
fn pragma_source(result: QueryResult, alias: &str) -> Source {
    let width = result.columns.len();
    Source {
        tables: vec![SourceTable::new(
            alias.to_owned(),
            result.columns,
            vec![Collation::Binary; width],
            vec![Affinity::Blob; width],
        )],
        rows: result
            .rows
            .into_iter()
            .map(|values| SourceRow {
                values,
                rowids: vec![None],
            })
            .collect(),
    }
}

/// Loads one FROM item, named table or derived subquery.
pub(in crate::exec) fn load_source(
    pager: &mut Pager,
    table_ref: &TableRef,
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
    order: &[(Expr, bool)],
    needed: Option<&NeededColumns>,
) -> Result<Source> {
    match &table_ref.source {
        TableSource::Table(_) => {
            let name = table_ref.table_name().unwrap_or_default();
            if table_ref.schema.is_none()
                && name
                    .get(.."pragma_".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("pragma_"))
            {
                if let Some(result) = crate::exec::pragma::table_valued(pager, name, &[])? {
                    return Ok(pragma_source(
                        result,
                        table_ref.alias.as_deref().unwrap_or(name),
                    ));
                }
                return Err(Error::TableNotFound(name.to_owned()));
            }
            if let Some(IndexChoice::Index(index)) = &table_ref.indexed_by {
                let entries = schema::load(pager)?;
                if !entries.iter().any(|entry| {
                    entry.kind == "index"
                        && entry.name.eq_ignore_ascii_case(index)
                        && entry.table_name.eq_ignore_ascii_case(name)
                }) {
                    return Err(Error::Message(format!("no such index: {index}")));
                }
            }
            let target = resolve_table_database(pager, table_ref.schema.as_deref(), name)?;
            with_database(pager, target, |sub| {
                load_table(sub, table_ref, filter, order, needed)
            })
        }
        // The outer query applies WHERE after the FROM clause; pushing it
        // into the subquery could change LIMIT semantics.
        TableSource::Subquery(query) => load_derived(
            pager,
            query,
            table_ref.alias.as_deref(),
            &table_ref.column_aliases,
            outer,
        ),
        TableSource::RecursiveCte(cte) => {
            materialize_recursive(pager, cte, table_ref.alias.as_deref(), outer, row_cap)
        }
        TableSource::Function { schema, name, args } => load_function_source(
            pager,
            name,
            args,
            schema.as_deref(),
            table_ref.alias.as_deref(),
            filter,
            outer,
        ),
        TableSource::TableValuedFunction { name, args } => load_function_source(
            pager,
            name,
            args,
            None,
            table_ref.alias.as_deref(),
            filter,
            outer,
        ),
        TableSource::CteRef(name) => load_cte_ref(name, table_ref.alias.as_deref()),
        TableSource::Join(tables) => {
            let mut source = Source {
                tables: Vec::new(),
                rows: vec![SourceRow {
                    values: Vec::new(),
                    rowids: Vec::new(),
                }],
            };
            for table in tables {
                let right = load_source(pager, table, None, outer, None, &[], None)?;
                source = join(source, right, table, outer, pager)?;
            }
            Ok(source)
        }
    }
}

/// Loads a table-valued function call: a built-in virtual table module or
/// one of SQLite's `pragma_<name>` table-valued PRAGMA functions.
#[allow(clippy::too_many_arguments)]
fn load_function_source(
    pager: &mut Pager,
    name: &str,
    args: &[Expr],
    schema: Option<&str>,
    alias: Option<&str>,
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    let mut values = Vec::with_capacity(args.len());
    for arg in args {
        values.push(match outer {
            Some(outer) => {
                let context = RowContext::nested(&[], Some(outer));
                eval::eval(arg, &context)?
            }
            None => eval_constant_query(pager, arg)?,
        });
    }
    if name.len() > "pragma_".len() && name[.."pragma_".len()].eq_ignore_ascii_case("pragma_") {
        // A schema qualifier on the function name is the pragma's schema when
        // no second argument names one.
        if let Some(schema) = schema
            && values.len() == 1
        {
            values.push(Value::Text(schema.to_owned()));
        }
        if let Some(result) = crate::exec::pragma::table_valued(pager, name, &values)? {
            return Ok(pragma_source(result, alias.unwrap_or(name)));
        }
        return Err(Error::TableNotFound(name.to_owned()));
    }
    materialize(
        pager,
        name,
        &[],
        &values,
        alias.unwrap_or(name),
        filter,
        outer,
    )
}

/// The current one-row binding of a recursive table as a FROM source.
pub(in crate::exec) fn load_cte_ref(name: &str, alias: Option<&str>) -> Result<Source> {
    RECURSIVE_BINDINGS.with(|bindings| {
        let bindings = bindings.borrow();
        let Some(binding) = bindings
            .iter()
            .rev()
            .find(|binding| binding.name.eq_ignore_ascii_case(name))
        else {
            return Err(Error::Message(format!("no such table: {name}")));
        };
        Ok(Source {
            tables: vec![SourceTable::new(
                alias.unwrap_or(&binding.name).to_owned(),
                binding.columns.clone(),
                binding.collations.clone(),
                binding.affinities.clone(),
            )],
            rows: vec![SourceRow {
                values: binding.values.clone(),
                rowids: vec![None],
            }],
        })
    })
}

/// Materializes a derived table: the subquery's result as one source table
/// without rowids.
pub(in crate::exec) fn load_derived(
    pager: &mut Pager,
    query: &Query,
    alias: Option<&str>,
    column_aliases: &[String],
    outer: Option<&RowContext<'_>>,
) -> Result<Source> {
    // Keep the column metadata: a view's column collations and affinities
    // come from its defining query.
    let (result, metas) = match query {
        Query::Select(select) => {
            let output = execute_select_output(pager, select, outer)?;
            (output.result, output.columns)
        }
        Query::Compound(compound) => execute_compound_output(pager, compound, outer)?,
    };
    let mut columns = result.columns;
    if !column_aliases.is_empty() {
        if column_aliases.len() != columns.len() {
            return Err(Error::Message(format!(
                "table {} has {} values for {} columns",
                alias.unwrap_or(""),
                columns.len(),
                column_aliases.len()
            )));
        }
        columns = column_aliases.to_vec();
    }
    let width = columns.len();
    let collations = (0..width)
        .map(|index| {
            metas
                .get(index)
                .and_then(|meta| meta.collation)
                .unwrap_or_default()
        })
        .collect();
    let affinities = (0..width)
        .map(|index| {
            metas
                .get(index)
                .and_then(|meta| meta.affinity)
                .unwrap_or_default()
        })
        .collect();
    let types = (0..width)
        .map(|index| metas.get(index).map(|meta| meta.type_name.clone()))
        .collect();
    let rows = result
        .rows
        .into_iter()
        .map(|values| SourceRow {
            values,
            rowids: vec![None],
        })
        .collect();
    Ok(Source {
        tables: vec![
            SourceTable::new(
                // An unaliased derived table cannot be qualified.
                alias.unwrap_or("").to_owned(),
                columns,
                collations,
                affinities,
            )
            .with_types(types),
        ],
        rows,
    })
}

/// Loads the FROM clause, joining tables left to right.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn load_from(
    pager: &mut Pager,
    from: &[TableRef],
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
) -> Result<Source> {
    load_from_hinted(pager, from, filter, outer, row_cap, &[], None)
}

/// [`load_from`] with ORDER BY and column-usage hints for the planner.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn load_from_hinted(
    pager: &mut Pager,
    from: &[TableRef],
    filter: Option<&Expr>,
    outer: Option<&RowContext<'_>>,
    row_cap: Option<usize>,
    order: &[(Expr, bool)],
    needed: Option<&NeededColumns>,
) -> Result<Source> {
    if from.is_empty() {
        return Ok(Source {
            tables: Vec::new(),
            rows: vec![SourceRow {
                values: Vec::new(),
                rowids: Vec::new(),
            }],
        });
    }
    if from.len() == 1 {
        return load_source(pager, &from[0], filter, outer, row_cap, order, needed);
    }

    // Push WHERE conjuncts that only touch the first table into its scan.
    // RIGHT and FULL joins can keep first-table rows that the WHERE clause
    // later rejects, so the pushdown would change which rows are NULL-extended.
    let has_right_or_full = from
        .iter()
        .skip(1)
        .any(|table| matches!(table.join, JoinKind::Right | JoinKind::Full));
    let first_filter = if !has_right_or_full && from[0].table_name().is_some() {
        let first_name = from[0].display_name();
        let pushed: Vec<&Expr> = filter
            .map(split_conjuncts)
            .unwrap_or_default()
            .into_iter()
            .filter(|conjunct| only_references(conjunct, first_name))
            .collect();
        combine_conjuncts(&pushed)
    } else {
        None
    };

    let mut source = Source {
        tables: Vec::new(),
        rows: vec![SourceRow {
            values: Vec::new(),
            rowids: Vec::new(),
        }],
    };
    for table_ref in from {
        if source.tables.is_empty() {
            source = load_source(
                pager,
                table_ref,
                first_filter.as_ref(),
                outer,
                None,
                &[],
                None,
            )?;
            continue;
        }
        if table_ref.table_name().is_some() {
            let name = table_ref.table_name().unwrap_or_default();
            let target = resolve_table_database(pager, table_ref.schema.as_deref(), name)?;
            let info = with_database(pager, target, |sub| table_info(sub, table_ref))?;
            let probe_safe = target.is_main()
                && matches!(
                    table_ref.join,
                    JoinKind::Plain | JoinKind::Inner | JoinKind::Left | JoinKind::Cross
                );
            let left_width = column_count(&source.tables);
            let right_meta = SourceTable::new(
                info.name.clone(),
                info.columns.clone(),
                info.collations.clone(),
                info.affinities.clone(),
            )
            .with_types(info.types.clone());
            let pairs = using_pairs(table_ref, &source.tables, &right_meta, left_width)?;
            let probe = if probe_safe {
                probe_for_join(table_ref, &info, &source.tables, &pairs, left_width, filter)
            } else {
                None
            };
            if let Some((left_exprs, lookup)) = probe {
                source = join_with_lookup(
                    pager,
                    source,
                    &info,
                    &lookup,
                    &left_exprs,
                    table_ref.join == JoinKind::Left,
                    outer,
                )?;
                apply_merges(&mut source.tables, &pairs, table_ref.join);
                continue;
            }
            let right =
                with_database(pager, target, |sub| scan_table(sub, &info, None, &[], None))?;
            source = join(source, right, table_ref, outer, pager)?;
        } else {
            let right = load_source(pager, table_ref, None, outer, None, &[], None)?;
            source = join(source, right, table_ref, outer, pager)?;
        }
    }
    Ok(source)
}

/// Key rules of one index term, using its `COLLATE` or the column's.
pub(in crate::exec) fn term_key_field(
    def: &TableDef,
    column: usize,
    collation: Option<&str>,
    descending: bool,
) -> Result<KeyField> {
    let name = collation.or_else(|| {
        def.columns
            .get(column)
            .and_then(|column| column.collation.as_deref())
    });
    Ok(KeyField::new(resolve_collation(name)?, descending))
}

/// Primary key fields appended to a WITHOUT ROWID index, inheriting the
/// primary key's collation and sort order.
pub(in crate::exec) fn pk_suffix_fields(
    def: &TableDef,
    key: &[(usize, Option<String>)],
) -> Result<Vec<(usize, KeyField)>> {
    if !def.without_rowid {
        return Ok(Vec::new());
    }
    let mut suffix = Vec::new();
    for pk in &def.primary_key {
        let collation = column_collation(def, pk);
        if key.iter().any(|(column, existing)| {
            *column == pk.column && same_collation(existing.as_deref(), collation.as_deref())
        }) {
            continue;
        }
        let field = KeyField::new(resolve_collation(collation.as_deref())?, pk.descending);
        suffix.push((pk.column, field));
    }
    Ok(suffix)
}

/// Key rules for an index record: its terms, then the rowid or the primary
/// key suffix. Also returns the suffix columns, in record order.
pub(in crate::exec) fn index_key_info(
    def: &TableDef,
    terms: &[(usize, Option<String>, bool)],
    encoding: TextEncoding,
) -> Result<(KeyInfo, Vec<usize>)> {
    let key: Vec<(usize, Option<String>)> = terms
        .iter()
        .map(|(column, collation, _)| {
            let effective = collation.clone().or_else(|| {
                def.columns
                    .get(*column)
                    .and_then(|column| column.collation.clone())
            });
            (*column, effective)
        })
        .collect();
    let mut fields = Vec::with_capacity(terms.len() + def.primary_key.len() + 1);
    for (column, collation, descending) in terms {
        fields.push(term_key_field(
            def,
            *column,
            collation.as_deref(),
            *descending,
        )?);
    }
    let suffix = pk_suffix_fields(def, &key)?;
    for (_, field) in &suffix {
        fields.push(*field);
    }
    if !def.without_rowid {
        fields.push(KeyField::ASC_BINARY);
    }
    Ok((
        KeyInfo::new(fields).with_encoding(encoding),
        suffix.iter().map(|(column, _)| *column).collect(),
    ))
}

/// Builds index metadata for indexes we can parse and safely use.
pub(in crate::exec) fn readable_indexes(
    entries: &[schema::SchemaEntry],
    table_name: &str,
    def: &TableDef,
    encoding: TextEncoding,
) -> Vec<IndexInfo> {
    let mut indexes = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == "index" && entry.table_name.eq_ignore_ascii_case(table_name))
    {
        let Some(sql) = entry.sql.as_deref() else {
            continue;
        };
        let Ok(create) = parser::parse_index_def(sql) else {
            continue;
        };
        if create.filter.is_some() {
            continue;
        }
        let mut column_indices = Vec::with_capacity(create.columns.len());
        let mut terms = Vec::with_capacity(create.columns.len());
        let mut resolved = true;
        for term in &create.columns {
            if let Some(index) = def
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(&term.name))
            {
                column_indices.push(index);
                terms.push((index, term.collation.clone(), term.descending));
            } else {
                resolved = false;
                break;
            }
        }
        if resolved && let Ok((key_info, pk_suffix)) = index_key_info(def, &terms, encoding) {
            indexes.push(IndexInfo {
                root: entry.root_page,
                column_indices,
                key_info,
                unique: create.unique,
                pk_suffix,
            });
        }
    }
    indexes
}

/// Explicit `COLLATE` on an expression, looking through parentheses.
pub(in crate::exec) fn explicit_collation(expr: &Expr) -> Option<Collation> {
    match expr {
        Expr::Collate { collation, .. } => Collation::from_name(collation),
        Expr::Parenthesized(inner) => explicit_collation(inner),
        _ => None,
    }
}

/// Declared collation of a column expression.
pub(in crate::exec) fn column_declared_collation(
    expr: &Expr,
    columns: &[String],
    collations: &[Collation],
) -> Option<Collation> {
    let Expr::Column { name, .. } = expr else {
        return None;
    };
    columns
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(name))
        .and_then(|index| collations.get(index).copied())
}

/// Collation of a binary comparison, matching the evaluator's precedence.
pub(in crate::exec) fn comparison_collation(
    left: &Expr,
    right: &Expr,
    columns: &[String],
    collations: &[Collation],
) -> Collation {
    explicit_collation(left)
        .or_else(|| explicit_collation(right))
        .or_else(|| column_declared_collation(left, columns, collations))
        .or_else(|| column_declared_collation(right, columns, collations))
        .unwrap_or_default()
}

/// Extracts rowid bounds from `rowid BETWEEN ..`, comparisons and their
/// AND combinations. Bounds are inclusive; anything unrecognized is None.
pub(in crate::exec) fn rowid_bounds(
    expr: &Expr,
    info: &TableInfo,
) -> Option<(Option<i64>, Option<i64>)> {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => match (rowid_bounds(left, info), rowid_bounds(right, info)) {
            (Some((left_start, left_end)), Some((right_start, right_end))) => Some((
                max_bound(left_start, right_start),
                min_bound(left_end, right_end),
            )),
            (Some(bounds), None) | (None, Some(bounds)) => Some(bounds),
            (None, None) => None,
        },
        Expr::Between {
            expr,
            low,
            high,
            not: false,
        } if is_rowid_column(expr, info) => {
            Some((Some(integer_constant(low)?), Some(integer_constant(high)?)))
        }
        Expr::Binary { left, op, right } => {
            if is_rowid_column(left, info) {
                let value = integer_constant(right)?;
                match op {
                    BinaryOp::Eq => Some((Some(value), Some(value))),
                    BinaryOp::Gt => Some((Some(value.saturating_add(1)), None)),
                    BinaryOp::GtEq => Some((Some(value), None)),
                    BinaryOp::Lt => Some((None, Some(value.saturating_sub(1)))),
                    BinaryOp::LtEq => Some((None, Some(value))),
                    _ => None,
                }
            } else if is_rowid_column(right, info) {
                let value = integer_constant(left)?;
                match op {
                    BinaryOp::Eq => Some((Some(value), Some(value))),
                    BinaryOp::Lt => Some((Some(value.saturating_add(1)), None)),
                    BinaryOp::LtEq => Some((Some(value), None)),
                    BinaryOp::Gt => Some((None, Some(value.saturating_sub(1)))),
                    BinaryOp::GtEq => Some((None, Some(value))),
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(in crate::exec) fn is_rowid_column(expr: &Expr, info: &TableInfo) -> bool {
    if info.without_rowid {
        return false;
    }
    let Expr::Column { name, .. } = expr else {
        return false;
    };
    if info
        .columns
        .iter()
        .any(|column| column.eq_ignore_ascii_case(name))
    {
        // A real column shadows the rowid, unless it is the rowid alias.
        return info.alias_indices.iter().any(|&index| {
            info.columns
                .get(index)
                .is_some_and(|column| column.eq_ignore_ascii_case(name))
        });
    }
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|alias| name.eq_ignore_ascii_case(alias))
}

pub(in crate::exec) fn integer_constant(expr: &Expr) -> Option<i64> {
    match eval_constant(expr).ok()? {
        Value::Integer(value) => Some(value),
        _ => None,
    }
}

pub(in crate::exec) fn max_bound(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (left, right) => left.or(right),
    }
}

pub(in crate::exec) fn min_bound(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    }
}

/// Fetches table rows through an index prefix probe.
pub(in crate::exec) fn index_lookup(
    pager: &mut Pager,
    index: &IndexInfo,
    prefix: &[Value],
    table_root: u32,
) -> Result<Vec<(i64, Vec<Value>)>> {
    let mut rowids = Vec::new();
    let encoding = pager.header().text_encoding;
    {
        let mut cursor =
            IndexCursor::seek_with_key_info(pager, index.root, prefix, &index.key_info)?;
        while let Some(entry) = cursor.next_row() {
            let values = record::parse_with(&entry?, encoding)?;
            if index.key_info.compare_prefix(prefix, &values) != Ordering::Equal {
                break;
            }
            match values.last() {
                Some(Value::Integer(rowid)) => rowids.push(*rowid),
                _ => return Err(Error::InvalidDatabase("index entry without a rowid")),
            }
        }
    }

    let mut rows = Vec::with_capacity(rowids.len());
    for rowid in rowids {
        if let Some(values) = table::lookup(pager, table_root, rowid)? {
            rows.push((rowid, values));
        }
    }
    Ok(rows)
}
