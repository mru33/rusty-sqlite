use crate::{
    error::{Error, Result},
    ext::{Column, Constraint, ConstraintOp, Cursor, Hidden, IndexInfo, Module, OrderBy, Table, TableSchema},
    storage::record::Value,
};

use super::fts::tokenizer::Tokenizer;

/// `fts3tokenize` virtual table module.
pub struct Fts3Tokenize;

impl Module for Fts3Tokenize {
    fn name(&self) -> &'static str {
        "fts3tokenize"
    }

    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(Fts3TokenizeTable {
            tokenizer: parse_tokenizer_args(args)?,
        }))
    }
}

struct Fts3TokenizeTable {
    tokenizer: Tokenizer,
}

impl Table for Fts3TokenizeTable {
    fn schema(&self) -> &TableSchema {
        static SCHEMA: std::sync::OnceLock<TableSchema> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| {
            TableSchema::new(vec![
                Column {
                    name: "input".to_owned(),
                    decl_type: String::new(),
                    hidden: Hidden::Hidden,
                    not_null: false,
                    primary_key: false,
                },
                Column::new("token", ""),
                Column::new("start", ""),
                Column::new("end", ""),
                Column::new("position", ""),
            ])
        })
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: 1_000_000.0,
            estimated_rows: 1_000_000,
            ..IndexInfo::default()
        };
        let mut used_input = false;
        for (i, c) in constraints.iter().enumerate() {
            if c.column == 0 && matches!(c.op, ConstraintOp::Eq) && c.usable {
                info.used.push(i);
                info.omit.push(i);
                info.idx_num = 1;
                info.estimated_cost = 1.0;
                info.estimated_rows = 10;
                used_input = true;
                break;
            }
        }
        if !used_input {
            // No input constraint; scan will error like oracle.
            info.idx_num = 0;
            info.estimated_cost = 1_000_000_000.0;
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(Fts3TokenizeCursor {
            tokenizer: self.tokenizer.clone(),
            input: String::new(),
            rows: Vec::new(),
            pos: 0,
        }))
    }
}

struct Fts3TokenizeCursor {
    tokenizer: Tokenizer,
    input: String,
    rows: Vec<(String, i64, i64, i64)>, // token, start, end, position
    pos: usize,
}

impl Cursor for Fts3TokenizeCursor {
    fn filter(&mut self, idx_num: i64, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.rows.clear();
        self.pos = 0;
        if idx_num != 1 {
            return Err(Error::Message("SQL logic error".to_owned()));
        }
        self.input = match args.first() {
            Some(Value::Text(s)) => s.clone(),
            _ => String::new(),
        };
        let tokens = self.tokenizer.tokenize(&self.input);
        self.rows = tokens
            .into_iter()
            .enumerate()
            .map(|(i, t)| (t.text, t.start as i64, t.end as i64, i as i64))
            .collect();
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.pos += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.pos >= self.rows.len()
    }

    fn column(&mut self, column: usize) -> Result<Value> {
        let Some(row) = self.rows.get(self.pos) else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => Value::Text(self.input.clone()),
            1 => Value::Text(row.0.clone()),
            2 => Value::Integer(row.1),
            3 => Value::Integer(row.2),
            4 => Value::Integer(row.3),
            _ => Value::Null,
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.pos as i64)
    }
}

fn parse_tokenizer_args(args: &[Value]) -> Result<Tokenizer> {
    let mut names: Vec<String> = args
        .iter()
        .filter_map(|v| match v {
            Value::Text(s) => Some(strip_quotes(s)),
            _ => None,
        })
        .collect();
    // Drop leading module name if present
    if names
        .first()
        .is_some_and(|n| n.eq_ignore_ascii_case("fts3tokenize"))
    {
        names.remove(0);
    }
    // Heuristic: sometimes table name appears before tokenizer arg.
    let tokenizer_name = names.first().map(String::as_str).unwrap_or("simple");
    let tokenizer_name = if is_tokenizer_name(tokenizer_name) || names.len() <= 1 {
        tokenizer_name
    } else {
        names.get(1).map(String::as_str).unwrap_or(tokenizer_name)
    };
    match tokenizer_name.to_ascii_lowercase().as_str() {
        "simple" => Ok(Tokenizer::Simple),
        "porter" => Ok(Tokenizer::Porter),
        "unicode61" => Ok(Tokenizer::Unicode61 {
            remove_diacritics: 1,
        }),
        other => Err(Error::Message(format!("unknown tokenizer: {other}"))),
    }
}

fn is_tokenizer_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "simple" | "porter" | "unicode61"
    )
}

fn strip_quotes(raw: &str) -> String {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
            || (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"'))
    {
        return trimmed[1..trimmed.len() - 1].to_owned();
    }
    trimmed.to_owned()
}
