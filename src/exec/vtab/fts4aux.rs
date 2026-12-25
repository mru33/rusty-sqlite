use crate::{
    error::{Error, Result},
    ext::{Column, Constraint, Cursor, IndexInfo, Module, OrderBy, Table, TableSchema},
    storage::pager::Pager,
    storage::record::Value,
};

/// `fts4aux` virtual table module.
///
/// Minimal implementation: exposes the expected schema and module name.
/// Full term-statistics scanning is not implemented yet.
pub struct Fts4Aux;

impl Module for Fts4Aux {
    fn name(&self) -> &'static str {
        "fts4aux"
    }

    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        let source = source_name(args)?;
        Ok(Box::new(Fts4AuxTable { _source: source }))
    }

    fn connect_named(&self, _pager: &mut Pager, _table: &str, args: &[Value]) -> Result<Box<dyn Table>> {
        let source = source_name(args)?;
        Ok(Box::new(Fts4AuxTable { _source: source }))
    }

    fn create_named(&self, _pager: &mut Pager, _table: &str, args: &[Value]) -> Result<Box<dyn Table>> {
        let source = source_name(args)?;
        Ok(Box::new(Fts4AuxTable { _source: source }))
    }
}

struct Fts4AuxTable {
    _source: String,
}

impl Table for Fts4AuxTable {
    fn schema(&self) -> &TableSchema {
        static SCHEMA: std::sync::OnceLock<TableSchema> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            TableSchema::new(vec![
                Column {
                    name: "term".to_owned(),
                    decl_type: String::new(),
                    hidden: crate::ext::Hidden::No,
                    not_null: true,
                    primary_key: true,
                },
                Column {
                    name: "col".to_owned(),
                    decl_type: String::new(),
                    hidden: crate::ext::Hidden::No,
                    not_null: true,
                    primary_key: true,
                },
                Column::new("documents", ""),
                Column::new("occurrences", ""),
            ])
        })
    }

    fn best_index(
        &mut self,
        _constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        Ok(IndexInfo {
            estimated_cost: 1000.0,
            estimated_rows: 100,
            ..IndexInfo::default()
        })
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(Fts4AuxCursor { done: true }))
    }
}

struct Fts4AuxCursor {
    done: bool,
}

impl Cursor for Fts4AuxCursor {
    fn filter(&mut self, _idx_num: i64, _idx_str: Option<&str>, _args: &[Value]) -> Result<()> {
        // Minimal stub: no rows. Full implementation would scan the source FTS index.
        self.done = true;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.done = true;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.done
    }

    fn column(&mut self, _column: usize) -> Result<Value> {
        Ok(Value::Null)
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(0)
    }
}

fn source_name(args: &[Value]) -> Result<String> {
    let texts: Vec<String> = args
        .iter()
        .filter_map(|v| match v {
            Value::Text(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    if texts.is_empty() {
        return Err(Error::Message(
            "invalid arguments to fts4aux constructor".to_owned(),
        ));
    }
    let name = if texts.first().is_some_and(|n| n.eq_ignore_ascii_case("fts4aux")) {
        texts.get(2).or_else(|| texts.get(1)).cloned()
    } else {
        texts.last().cloned()
    };
    name.ok_or_else(|| Error::Message("invalid arguments to fts4aux constructor".to_owned()))
}
