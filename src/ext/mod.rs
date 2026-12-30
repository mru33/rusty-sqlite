//! Virtual-table extension framework.
//!
//! The traits mirror SQLite's `sqlite3_module` and `sqlite3_vtab` interfaces.
//! Modules are registered in a per-thread registry; the executor connects
//! them when a `CREATE VIRTUAL TABLE` row is found in `sqlite_schema` or when
//! a table-valued function appears in a `FROM` clause.

use std::{cell::RefCell, rc::Rc};

use crate::{
    error::{Error, Result},
    storage::record::Value,
};

/// Whether a declared column is hidden from `SELECT *`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hidden {
    /// An ordinary column.
    No,
    /// Hidden from `*` but usable in a WHERE constraint.
    Hidden,
    /// Hidden and never usable in a constraint.
    NotUsed,
}

/// One column declared by a virtual table.
#[derive(Debug, Clone)]
pub struct Column {
    /// Column name.
    pub name: String,
    /// Declared type, as written in the module's schema.
    pub decl_type: String,
    /// Visibility of the column.
    pub hidden: Hidden,
    /// Whether the column is declared `NOT NULL`.
    pub not_null: bool,
    /// Whether the column is part of the primary key.
    pub primary_key: bool,
}

impl Column {
    /// An ordinary column.
    #[must_use]
    pub fn new(name: impl Into<String>, decl_type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            decl_type: decl_type.into(),
            hidden: Hidden::No,
            not_null: false,
            primary_key: false,
        }
    }

    /// A hidden column.
    #[must_use]
    pub fn hidden(name: impl Into<String>, decl_type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            decl_type: decl_type.into(),
            hidden: Hidden::Hidden,
            not_null: false,
            primary_key: false,
        }
    }

    /// Marks the column as part of the primary key.
    #[must_use]
    pub fn primary_key(mut self) -> Self {
        self.primary_key = true;
        self
    }

    /// Marks the column as `NOT NULL`.
    #[must_use]
    pub fn not_null(mut self) -> Self {
        self.not_null = true;
        self
    }
}

/// The columns a virtual table exposes.
#[derive(Debug, Clone, Default)]
pub struct TableSchema {
    /// Declared columns, in order.
    pub columns: Vec<Column>,
}

impl TableSchema {
    /// Builds a schema from columns.
    #[must_use]
    pub fn new(columns: Vec<Column>) -> Self {
        Self { columns }
    }

    /// Creates a schema by parsing a `CREATE TABLE x(...)` declaration.
    ///
    /// This is the text a SQLite module passes to `sqlite3_declare_vtab`.
    pub fn parse(declaration: &str) -> Result<Self> {
        let def = crate::sql::parser::parse_table_def(declaration)?;
        let columns = def
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                let mut decl_type = column.type_name.clone().unwrap_or_default();
                let hidden = if decl_type.eq_ignore_ascii_case("HIDDEN") {
                    decl_type.clear();
                    Hidden::Hidden
                } else if decl_type.len() > 6 && decl_type.to_ascii_uppercase().ends_with("HIDDEN") {
                    let before = decl_type.as_bytes()[decl_type.len() - 7];
                    let is_boundary = if before.is_ascii_alphabetic() {
                        // Parser may concatenate tokens (e.g. INTEGER+HIDDEN ->
                        // "INTEGERHIDDEN"). Only strip when the prefix is a known
                        // type name; a single identifier like "MYHIDDEN" must keep
                        // its type and remain visible.
                        matches!(
                            decl_type[..decl_type.len() - 6].to_ascii_uppercase().as_str(),
                            "INT"
                                | "INTEGER"
                                | "TEXT"
                                | "BLOB"
                                | "REAL"
                                | "NUMERIC"
                                | "ANY"
                                | "BIGINT"
                                | "SMALLINT"
                                | "TINYINT"
                                | "DOUBLE"
                                | "FLOAT"
                                | "BOOLEAN"
                                | "DATE"
                                | "DATETIME"
                        )
                    } else {
                        true
                    };
                    if is_boundary {
                        decl_type.truncate(decl_type.len() - 6);
                        let trimmed = decl_type.trim_end().len();
                        decl_type.truncate(trimmed);
                        Hidden::Hidden
                    } else {
                        Hidden::No
                    }
                } else if decl_type.len() > 6 && decl_type.to_ascii_uppercase().starts_with("HIDDEN") {
                    let after = decl_type.as_bytes()[6];
                    let is_boundary = if after.is_ascii_alphabetic() {
                        matches!(
                            decl_type[6..].to_ascii_uppercase().as_str(),
                            "INT"
                                | "INTEGER"
                                | "TEXT"
                                | "BLOB"
                                | "REAL"
                                | "NUMERIC"
                                | "ANY"
                                | "BIGINT"
                                | "SMALLINT"
                                | "TINYINT"
                                | "DOUBLE"
                                | "FLOAT"
                                | "BOOLEAN"
                                | "DATE"
                                | "DATETIME"
                        )
                    } else {
                        true
                    };
                    if is_boundary {
                        decl_type.drain(..6);
                        let leading = decl_type.len() - decl_type.trim_start().len();
                        decl_type.drain(..leading);
                        Hidden::Hidden
                    } else {
                        Hidden::No
                    }
                } else {
                    Hidden::No
                };
                Column {
                    name: column.name.clone(),
                    decl_type,
                    hidden,
                    not_null: def.not_null.contains(&index)
                        || (def.without_rowid && def.primary_key.iter().any(|key| key.column == index)),
                    primary_key: column.rowid_alias
                        || def.primary_key.iter().any(|key| key.column == index),
                }
            })
            .collect();
        Ok(Self { columns })
    }
}

/// A shadow table a module asks the engine to create.
#[derive(Debug, Clone)]
pub struct ShadowTable {
    /// Suffix appended to the virtual table's name.
    pub suffix: String,
    /// Column declarations, without `CREATE TABLE name(...)`.
    pub declaration: String,
}

/// One constraint passed to [`Table::best_index`].
#[derive(Debug, Clone, Copy)]
pub struct Constraint {
    /// Column the constraint applies to.
    pub column: usize,
    /// Comparison operator.
    pub op: ConstraintOp,
    /// Whether the module may consume the constraint.
    pub usable: bool,
}

/// A constraint operator, mirroring `SQLITE_INDEX_CONSTRAINT_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstraintOp {
    /// `=`
    Eq,
    /// `>`
    Gt,
    /// `<=`
    Le,
    /// `<`
    Lt,
    /// `>=`
    Ge,
    /// `MATCH`
    Match,
    /// `LIKE`
    Like,
    /// `GLOB`
    Glob,
    /// `REGEXP`
    Regexp,
    /// `!=`
    Ne,
    /// `IS NULL`
    IsNull,
    /// `IS NOT NULL`
    IsNotNull,
    /// `IS`
    Is,
    /// `IS NOT`
    IsNot,
    /// `LIMIT`
    Limit,
    /// `OFFSET`
    Offset,
}

/// One `ORDER BY` term passed to [`Table::best_index`].
#[derive(Debug, Clone, Copy)]
pub struct OrderBy {
    /// Column index, or `None` for an expression or the rowid.
    pub column: Option<usize>,
    /// Whether the term is descending.
    pub descending: bool,
}

/// The plan a module chooses in [`Table::best_index`].
#[derive(Debug, Clone, Default)]
pub struct IndexInfo {
    /// Opaque plan number passed back to [`Cursor::filter`].
    pub idx_num: i64,
    /// Opaque plan string passed back to [`Cursor::filter`].
    pub idx_str: Option<String>,
    /// Whether the plan returns rows in the requested order.
    pub order_by_consumed: bool,
    /// Estimated cost per row.
    pub estimated_cost: f64,
    /// Estimated number of rows.
    pub estimated_rows: i64,
    /// Constraint positions the plan consumes, in argument order.
    pub used: Vec<usize>,
    /// Constraint positions whose WHERE term can be omitted.
    pub omit: Vec<usize>,
}

/// Row-local state for auxiliary functions provided by a virtual table.
///
/// A cursor returns one of these when its table supports auxiliary functions
/// such as FTS3's `matchinfo()`, `offsets()` and `snippet()`. The evaluator
/// calls [`Auxiliary::call`] with the current row's rowid and column values
/// when one of those functions names the table as its first argument.
pub trait Auxiliary {
    /// Evaluates auxiliary function `name` for one row.
    fn call(&self, name: &str, rowid: i64, values: &[Value], args: &[Value]) -> Result<Value>;

    /// Evaluates a `MATCH` predicate against one row.
    ///
    /// `column` is the index of the column named on the left of `MATCH`, or
    /// `None` for a table-wide match.
    fn matches(
        &self,
        _rowid: i64,
        _values: &[Value],
        _column: Option<usize>,
        _query: &str,
    ) -> Result<bool> {
        Ok(true)
    }
}

/// One open virtual-table connection.
pub trait Table {
    /// The columns this table exposes.
    fn schema(&self) -> &TableSchema;

    /// Chooses a query plan for the given constraints.
    fn best_index(&mut self, constraints: &[Constraint], order_by: &[OrderBy])
    -> Result<IndexInfo>;

    /// Opens a cursor over the table.
    fn open(&mut self) -> Result<Box<dyn Cursor>>;

    /// Called when the table is disconnected.
    fn disconnect(&mut self) -> Result<()> {
        Ok(())
    }

    /// Opens a cursor with access to the database.
    ///
    /// Modules that keep their data in shadow tables override this; the
    /// default ignores `pager` and calls [`Table::open`].
    fn open_with_pager(
        &mut self,
        _pager: &mut crate::storage::pager::Pager,
    ) -> Result<Box<dyn Cursor>> {
        self.open()
    }

    /// Reloads any state the table keeps in the database before a scan.
    ///
    /// The default has nothing to reload.
    fn refresh(&mut self, _pager: &mut crate::storage::pager::Pager) -> Result<()> {
        Ok(())
    }

    /// Sets the alias the table is referenced by in the current query.
    fn set_alias(&mut self, _alias: &str) {}

    /// Applies one row change with access to the database, for modules that
    /// keep their state in shadow tables.
    ///
    /// The default has no database work to do and delegates to [`Table::update`].
    fn update_with_pager(
        &mut self,
        _pager: &mut crate::storage::pager::Pager,
        args: &[Value],
    ) -> Result<Option<i64>> {
        self.update(args)
    }

    /// Applies one row change, mirroring `xUpdate`.
    ///
    /// The argument vector is `[old rowid, new rowid, columns...]`; a NULL
    /// old rowid inserts, a NULL new rowid deletes, and both set updates.
    /// Returns the rowid of an inserted or updated row.
    fn update(&mut self, _args: &[Value]) -> Result<Option<i64>> {
        Err(Error::Unsupported("writes to virtual tables"))
    }

    /// Applies one row change with the statement's conflict action.
    ///
    /// For `OR REPLACE` an insert that names an existing rowid deletes that
    /// row first. Modules with their own replace handling override this.
    fn update_with_conflict(
        &mut self,
        pager: &mut crate::storage::pager::Pager,
        args: &[Value],
        replace: bool,
    ) -> Result<Option<i64>> {
        if replace
            && args.first().is_some_and(Value::is_null)
            && args.get(1).is_some_and(|rowid| !rowid.is_null())
        {
            let mut delete = vec![Value::Null; args.len()];
            if let Some(slot) = delete.first_mut() {
                *slot = args[1].clone();
            }
            let _ = self.update_with_pager(pager, &delete)?;
        }
        self.update_with_pager(pager, args)
    }

    /// Reloads cached state after the database was rolled back.
    fn reset(&mut self, _pager: &mut crate::storage::pager::Pager) -> Result<()> {
        Ok(())
    }

    /// Starts a batch of row changes that are persisted together.
    fn begin_batch(&mut self) -> Result<()> {
        Ok(())
    }

    /// Ends a batch of row changes and persists them.
    fn end_batch(&mut self, _pager: &mut crate::storage::pager::Pager) -> Result<()> {
        Ok(())
    }

    /// Starts a transaction on the table.
    fn begin(&mut self) -> Result<()> {
        Ok(())
    }

    /// Commits a transaction on the table.
    fn commit(&mut self) -> Result<()> {
        Ok(())
    }

    /// Rolls a transaction back.
    fn rollback(&mut self) -> Result<()> {
        Ok(())
    }

    /// Starts a nested transaction.
    fn savepoint(&mut self, _number: i32) -> Result<()> {
        Ok(())
    }

    /// Releases a nested transaction.
    fn release(&mut self, _number: i32) -> Result<()> {
        Ok(())
    }

    /// Rolls back to a nested transaction.
    fn rollback_to(&mut self, _number: i32) -> Result<()> {
        Ok(())
    }

    /// Renames the table.
    fn rename(&mut self, _new_name: &str) -> Result<()> {
        Ok(())
    }
}

/// An open cursor over a virtual table.
pub trait Cursor {
    /// Starts a scan using the plan chosen by `best_index`.
    fn filter(&mut self, idx_num: i64, idx_str: Option<&str>, args: &[Value]) -> Result<()>;

    /// Starts a scan with access to the database.
    ///
    /// The default ignores `pager` and calls [`Cursor::filter`].
    fn filter_with_pager(
        &mut self,
        _pager: &mut crate::storage::pager::Pager,
        idx_num: i64,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        self.filter(idx_num, idx_str, args)
    }

    /// The auxiliary-function context for the current scan, if any.
    fn auxiliary(&self) -> Option<Rc<dyn Auxiliary>> {
        None
    }

    /// Advances to the next row.
    fn next(&mut self) -> Result<()>;

    /// Whether the cursor is past the last row.
    fn eof(&self) -> bool;

    /// Reads column `column` of the current row.
    fn column(&mut self, column: usize) -> Result<Value>;

    /// Reads the current rowid.
    fn rowid(&mut self) -> Result<i64>;
}

/// A virtual-table module, mirroring `sqlite3_module`.
pub trait Module {
    /// The module name used in SQL.
    fn name(&self) -> &'static str;

    /// Connects to an existing virtual table.
    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>>;

    /// Connects to an existing virtual table with its database name and pager.
    ///
    /// The default ignores the name and calls [`Module::connect_with_pager`].
    fn connect_named(
        &self,
        pager: &mut crate::storage::pager::Pager,
        _table: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        self.connect_with_pager(pager, args)
    }

    /// Creates a new virtual table with its database name and pager.
    ///
    /// The default ignores the name and calls [`Module::connect_with_pager`].
    fn create_named(
        &self,
        pager: &mut crate::storage::pager::Pager,
        _table: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        self.connect_with_pager(pager, args)
    }

    /// The schema of the named virtual table, without opening a cursor.
    fn schema_named(&self, _table: &str, args: &[Value]) -> Result<TableSchema> {
        Ok(self.connect(args)?.schema().clone())
    }

    /// Connects with access to the database, for modules that inspect pages.
    fn connect_with_pager(
        &self,
        _pager: &mut crate::storage::pager::Pager,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        self.connect(args)
    }

    /// Creates a new virtual table.
    ///
    /// The default is the same as [`Module::connect`].
    fn create(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        self.connect(args)
    }

    /// Initializes shadow tables right after they are created.
    fn initialize_shadow_tables(
        &self,
        _pager: &mut crate::storage::pager::Pager,
        _name: &str,
        _args: &[Value],
    ) -> Result<()> {
        Ok(())
    }

    /// Checks module-owned storage for `PRAGMA integrity_check`.
    ///
    /// Returns a report when problems are found.
    fn integrity_check(
        &self,
        _pager: &mut crate::storage::pager::Pager,
        _name: &str,
        _args: &[Value],
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// Whether the module can be used without `CREATE VIRTUAL TABLE`.
    fn eponymous(&self) -> bool {
        false
    }

    /// Whether the module can *only* be used without `CREATE VIRTUAL TABLE`.
    fn eponymous_only(&self) -> bool {
        false
    }

    /// Whether the module is omitted from `PRAGMA module_list`.
    fn internal(&self) -> bool {
        false
    }

    /// Names of shadow tables created for `CREATE VIRTUAL TABLE`.
    fn shadow_names(&self, _args: &[Value]) -> Vec<String> {
        Vec::new()
    }

    /// Shadow tables created for `CREATE VIRTUAL TABLE`.
    fn shadow_tables(&self, _args: &[Value]) -> Vec<ShadowTable> {
        Vec::new()
    }

    /// Names a shadow table belonging to `table`.
    fn shadow_name(&self, table: &str, suffix: &str) -> String {
        format!("{table}_{suffix}")
    }

    /// Called when a virtual table is dropped.
    fn destroy(&self, _args: &[Value]) -> Result<()> {
        Ok(())
    }

    /// Looks up a function the module provides to SQL, by name.
    fn find_function(&self, _name: &str) -> Option<&'static str> {
        None
    }
}

thread_local! {
    static REGISTRY: RefCell<Vec<&'static dyn Module>> = const { RefCell::new(Vec::new()) };
}

/// Registers a module for the current thread.
pub fn register_module(module: &'static dyn Module) {
    REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        if let Some(slot) = registry
            .iter_mut()
            .find(|registered| registered.name().eq_ignore_ascii_case(module.name()))
        {
            *slot = module;
        } else {
            registry.push(module);
        }
    });
}

/// Looks up a registered module by name.
#[must_use]
pub fn find_module(name: &str) -> Option<&'static dyn Module> {
    REGISTRY.with(|registry| {
        registry
            .borrow()
            .iter()
            .rev()
            .find(|module| module.name().eq_ignore_ascii_case(name))
            .copied()
    })
}

/// Every registered module name, in registry order, like `PRAGMA module_list`.
#[must_use]
pub fn module_names() -> Vec<&'static str> {
    REGISTRY.with(|registry| {
        let mut seen = std::collections::HashSet::new();
        let mut names = Vec::new();
        for module in registry.borrow().iter() {
            if module.internal() {
                continue;
            }
            let key = module.name().to_ascii_lowercase();
            if seen.insert(key) {
                names.push(module.name());
            }
        }
        names
    })
}

/// A convenience error for a missing module.
pub fn no_such_module(name: &str) -> Error {
    Error::Message(format!("no such module: {name}"))
}
