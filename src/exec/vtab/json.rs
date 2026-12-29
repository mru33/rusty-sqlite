//! `json_each()` and `json_tree()` virtual tables.
//!
//! The row ids reproduce SQLite's JSONB byte offsets: a node's id is the
//! offset of its label (the key for an object member, the value otherwise)
//! in the internal JSONB encoding.

use std::fmt::Write as _;

use crate::ext::{
    Column, Constraint, ConstraintOp, Cursor, IndexInfo, Module, OrderBy, Table, TableSchema,
};
use crate::storage::record::Value;

use super::{Error, Result};

/// The `json_each`/`json_tree` module.
pub struct JsonEach {
    /// Whether this is `json_tree` (recursive).
    pub recursive: bool,
}

/// One parsed JSON value with the source length of its payload.
#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// Payload length of a JSON node, as stored in JSONB.
fn payload_len(value: &Json) -> usize {
    match value {
        Json::Null | Json::Bool(_) => 0,
        Json::Number(text) | Json::String(text) => text.len(),
        Json::Array(items) => items.iter().map(node_size).sum(),
        Json::Object(members) => members
            .iter()
            .map(|(key, value)| header_len(key.len()) + key.len() + node_size(value))
            .sum(),
    }
}

/// Number of bytes in a JSONB header for `payload` bytes of payload.
fn header_len(payload: usize) -> usize {
    if payload <= 11 {
        1
    } else if payload <= 0xff {
        2
    } else if payload <= 0xffff {
        3
    } else {
        5
    }
}

/// Total JSONB size of a node.
fn node_size(value: &Json) -> usize {
    let payload = payload_len(value);
    header_len(payload) + payload
}

/// The key of a node: an object member name or an array index.
#[derive(Debug, Clone)]
enum JsonKey {
    Text(String),
    Integer(usize),
}

/// A parsed node with its traversal metadata.
struct Node<'a> {
    value: &'a Json,
    key: Option<JsonKey>,
    fullkey: String,
    path: String,
    id: usize,
    parent: Option<usize>,
}

/// Assigns JSONB offsets and yields nodes in `json_tree` order.
fn walk<'a>(value: &'a Json, root_path: &str) -> Vec<Node<'a>> {
    let mut nodes = Vec::new();
    let root = Node {
        value,
        key: root_key(root_path),
        fullkey: root_path.to_owned(),
        path: root_parent_path(root_path),
        id: 0,
        parent: None,
    };
    nodes.push(root);
    // Children of the root: object members are labelled by their key offset,
    // array elements by their value offset.
    let root_header = header_len(payload_len(value));
    match value {
        Json::Array(items) => {
            let mut offset = root_header;
            for (index, item) in items.iter().enumerate() {
                walk_into(
                    item,
                    offset,
                    offset,
                    Some(JsonKey::Integer(index)),
                    Some(0),
                    &format!("{root_path}[{index}]"),
                    root_path,
                    &mut nodes,
                );
                offset += node_size(item);
            }
        }
        Json::Object(members) => {
            let mut offset = root_header;
            for (key, item) in members {
                let key_size = header_len(key.len()) + key.len();
                let fullkey = child_key(root_path, key);
                walk_into(
                    item,
                    offset,
                    offset + key_size,
                    Some(JsonKey::Text(key.clone())),
                    Some(0),
                    &fullkey,
                    root_path,
                    &mut nodes,
                );
                offset += key_size + node_size(item);
            }
        }
        _ => {}
    }
    nodes
}

#[allow(clippy::too_many_arguments)]
fn walk_into<'a>(
    value: &'a Json,
    id_offset: usize,
    blob_offset: usize,
    key: Option<JsonKey>,
    parent: Option<usize>,
    fullkey: &str,
    path: &str,
    nodes: &mut Vec<Node<'a>>,
) {
    nodes.push(Node {
        value,
        key,
        fullkey: fullkey.to_owned(),
        path: path.to_owned(),
        id: id_offset,
        parent,
    });
    let header = header_len(payload_len(value));
    match value {
        Json::Array(items) => {
            let mut child_offset = blob_offset + header;
            for (index, item) in items.iter().enumerate() {
                walk_into(
                    item,
                    child_offset,
                    child_offset,
                    Some(JsonKey::Integer(index)),
                    Some(id_offset),
                    &format!("{fullkey}[{index}]"),
                    fullkey,
                    nodes,
                );
                child_offset += node_size(item);
            }
        }
        Json::Object(members) => {
            let mut child_offset = blob_offset + header;
            for (name, item) in members {
                let key_size = header_len(name.len()) + name.len();
                let child_fullkey = child_key(fullkey, name);
                walk_into(
                    item,
                    child_offset,
                    child_offset + key_size,
                    Some(JsonKey::Text(name.clone())),
                    Some(id_offset),
                    &child_fullkey,
                    fullkey,
                    nodes,
                );
                child_offset += key_size + node_size(item);
            }
        }
        _ => {}
    }
}

/// The key of the root row when a root path selects a member.
fn root_key(root_path: &str) -> Option<JsonKey> {
    match parse_path(root_path).ok()?.last()? {
        Step::Key(key) => Some(JsonKey::Text(key.clone())),
        Step::Index(index) => Some(JsonKey::Integer(*index)),
    }
}

/// The `path` column of the root row: the root path without its last step
/// when that step resolves.
fn root_parent_path(root_path: &str) -> String {
    if root_path == "$" {
        return "$".to_owned();
    }
    let steps = parse_path(root_path).unwrap_or_default();
    if steps.len() <= 1 {
        return "$".to_owned();
    }
    render_path(&steps[..steps.len() - 1])
}

fn render_path(steps: &[Step]) -> String {
    let mut out = String::from("$");
    for step in steps {
        match step {
            Step::Key(key) => out.push_str(&child_key("", key)),
            Step::Index(index) => {
                out.push('[');
                out.push_str(&index.to_string());
                out.push(']');
            }
        }
    }
    out
}

/// Appends `.key` (or `."quoted key"`) to a path.
fn child_key(base: &str, key: &str) -> String {
    let plain = !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain {
        format!("{base}.{key}")
    } else {
        let mut escaped = String::new();
        for c in key.chars() {
            match c {
                '"' | '\\' => {
                    escaped.push('\\');
                    escaped.push(c);
                }
                '\n' => escaped.push_str("\\n"),
                '\r' => escaped.push_str("\\r"),
                '\t' => escaped.push_str("\\t"),
                c => escaped.push(c),
            }
        }
        format!("{base}.\"{escaped}\"")
    }
}

/// One step of a JSON path.
#[derive(Debug, Clone)]
enum Step {
    Key(String),
    Index(usize),
}

/// Parses a JSON path (`$`, `$.a`, `$[0].b`, ...).
fn parse_path(path: &str) -> Result<Vec<Step>> {
    let mut chars = path.chars().peekable();
    if chars.next() != Some('$') {
        return Err(Error::Message(format!("bad JSON path: '{path}'")));
    }
    let mut steps = Vec::new();
    loop {
        match chars.peek().copied() {
            None => break,
            Some('.') => {
                chars.next();
                let mut key = String::new();
                if chars.peek() == Some(&'"') {
                    chars.next();
                    while let Some(c) = chars.next() {
                        match c {
                            '"' => break,
                            '\\' => {
                                if let Some(next) = chars.next() {
                                    key.push(match next {
                                        'n' => '\n',
                                        't' => '\t',
                                        'r' => '\r',
                                        other => other,
                                    });
                                }
                            }
                            c => key.push(c),
                        }
                    }
                } else {
                    while let Some(&c) = chars.peek() {
                        if c == '.' || c == '[' {
                            break;
                        }
                        key.push(c);
                        chars.next();
                    }
                }
                steps.push(Step::Key(key));
            }
            Some('[') => {
                chars.next();
                let mut number = String::new();
                while let Some(&c) = chars.peek() {
                    if c == ']' {
                        break;
                    }
                    number.push(c);
                    chars.next();
                }
                if chars.next() != Some(']') {
                    return Err(Error::Message(format!("bad JSON path: '{path}'")));
                }
                let index: usize = number
                    .trim()
                    .parse()
                    .map_err(|_| Error::Message(format!("bad JSON path: '{path}'")))?;
                steps.push(Step::Index(index));
            }
            Some(_) => return Err(Error::Message(format!("bad JSON path: '{path}'"))),
        }
    }
    Ok(steps)
}

/// Resolves a path against a value.
fn lookup<'a>(value: &'a Json, steps: &[Step]) -> Option<&'a Json> {
    let mut current = value;
    for step in steps {
        current = match (step, current) {
            (Step::Key(key), Json::Object(members)) => {
                &members.iter().find(|(name, _)| name == key)?.1
            }
            (Step::Index(index), Json::Array(items)) => items.get(*index)?,
            _ => return None,
        };
    }
    Some(current)
}

/// Parses JSON text.
fn parse_json(text: &str) -> Result<Json> {
    let mut parser = JsonParser {
        chars: text.chars().collect(),
        index: 0,
    };
    parser.skip_whitespace();
    let value = parser.value()?;
    parser.skip_whitespace();
    if parser.index != parser.chars.len() {
        return Err(Error::Message("malformed JSON".to_owned()));
    }
    Ok(value)
}

struct JsonParser {
    chars: Vec<char>,
    index: usize,
}

impl JsonParser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.index).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.index += 1;
        Some(c)
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.index += 1;
        }
    }

    fn malformed() -> Error {
        Error::Message("malformed JSON".to_owned())
    }

    fn value(&mut self) -> Result<Json> {
        match self.peek() {
            Some('{') => self.object(),
            Some('[') => self.array(),
            Some('"') => Ok(Json::String(self.string()?)),
            Some('t') => self.word("true", Json::Bool(true)),
            Some('f') => self.word("false", Json::Bool(false)),
            Some('n') => self.word("null", Json::Null),
            Some(c) if c == '-' || c.is_ascii_digit() => Ok(self.number()),
            _ => Err(Self::malformed()),
        }
    }

    fn word(&mut self, word: &str, value: Json) -> Result<Json> {
        for expected in word.chars() {
            if self.bump() != Some(expected) {
                return Err(Self::malformed());
            }
        }
        Ok(value)
    }

    fn object(&mut self) -> Result<Json> {
        self.bump();
        self.skip_whitespace();
        let mut members = Vec::new();
        if self.peek() == Some('}') {
            self.bump();
            return Ok(Json::Object(members));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some('"') {
                return Err(Self::malformed());
            }
            let key = self.string()?;
            self.skip_whitespace();
            if self.bump() != Some(':') {
                return Err(Self::malformed());
            }
            self.skip_whitespace();
            let value = self.value()?;
            members.push((key, value));
            self.skip_whitespace();
            match self.bump() {
                Some(',') => {}
                Some('}') => break,
                _ => return Err(Self::malformed()),
            }
        }
        Ok(Json::Object(members))
    }

    fn array(&mut self) -> Result<Json> {
        self.bump();
        self.skip_whitespace();
        let mut items = Vec::new();
        if self.peek() == Some(']') {
            self.bump();
            return Ok(Json::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value()?);
            self.skip_whitespace();
            match self.bump() {
                Some(',') => {}
                Some(']') => break,
                _ => return Err(Self::malformed()),
            }
        }
        Ok(Json::Array(items))
    }

    fn string(&mut self) -> Result<String> {
        if self.bump() != Some('"') {
            return Err(Self::malformed());
        }
        let mut out = String::new();
        loop {
            match self.bump() {
                Some('"') => break,
                Some('\\') => {
                    let escape = self.bump().ok_or_else(Self::malformed)?;
                    match escape {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let mut code = 0u32;
                            for _ in 0..4 {
                                let digit = self.bump().ok_or_else(Self::malformed)?;
                                code =
                                    code * 16 + digit.to_digit(16).ok_or_else(Self::malformed)?;
                            }
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        }
                        _ => return Err(Self::malformed()),
                    }
                }
                Some(c) => out.push(c),
                None => return Err(Self::malformed()),
            }
        }
        Ok(out)
    }

    fn number(&mut self) -> Json {
        let start = self.index;
        if self.peek() == Some('-') {
            self.bump();
        }
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.bump();
        }
        if self.peek() == Some('.') {
            self.bump();
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.bump();
            }
        }
        if self.peek().is_some_and(|c| c == 'e' || c == 'E') {
            self.bump();
            if self.peek().is_some_and(|c| c == '+' || c == '-') {
                self.bump();
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.bump();
            }
        }
        Json::Number(self.chars[start..self.index].iter().collect())
    }
}

/// Renders a value as compact JSON.
fn render(value: &Json) -> String {
    let mut out = String::new();
    render_into(value, &mut out);
    out
}

fn render_into(value: &Json, out: &mut String) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(true) => out.push_str("true"),
        Json::Bool(false) => out.push_str("false"),
        Json::Number(text) => out.push_str(text),
        Json::String(text) => {
            out.push('"');
            for c in text.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => {
                        let _ = write!(out, "\\u{:04x}", c as u32);
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                render_into(item, out);
            }
            out.push(']');
        }
        Json::Object(members) => {
            out.push('{');
            for (index, (key, item)) in members.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                render_into(&Json::String(key.clone()), out);
                out.push(':');
                render_into(item, out);
            }
            out.push('}');
        }
    }
}

/// The SQL value of a node's `value` column.
fn sql_value(value: &Json) -> Value {
    match value {
        Json::Null => Value::Null,
        Json::Bool(flag) => Value::Integer(i64::from(*flag)),
        Json::Number(text) => match text.parse::<i64>() {
            Ok(number) => Value::Integer(number),
            Err(_) => match text.parse::<f64>() {
                Ok(number) => Value::Real(number),
                Err(_) => Value::Text(text.clone()),
            },
        },
        Json::String(text) => Value::Text(text.clone()),
        Json::Array(_) | Json::Object(_) => Value::Text(render(value)),
    }
}

/// The `type` column.
fn type_name(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(true) => "true",
        Json::Bool(false) => "false",
        Json::Number(text) => {
            if text.parse::<i64>().is_ok() {
                "integer"
            } else {
                "real"
            }
        }
        Json::String(_) => "text",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

/// The `atom` column: scalars only.
fn atom(value: &Json) -> Value {
    match value {
        Json::Array(_) | Json::Object(_) => Value::Null,
        other => sql_value(other),
    }
}

/// One open json table.
pub struct JsonEachTable {
    schema: TableSchema,
    recursive: bool,
}

/// Cursor over a JSON document.
pub struct JsonEachCursor {
    recursive: bool,
    root_path: String,
    nodes: Vec<OwnedNode>,
    position: usize,
    active: bool,
    input: Value,
}

/// A node detached from the document, so the cursor owns its strings.
struct OwnedNode {
    value: Json,
    key: Option<JsonKey>,
    fullkey: String,
    path: String,
    id: usize,
    parent: Option<usize>,
}

impl Module for JsonEach {
    fn name(&self) -> &'static str {
        if self.recursive {
            "json_tree"
        } else {
            "json_each"
        }
    }

    fn eponymous(&self) -> bool {
        true
    }

    fn eponymous_only(&self) -> bool {
        true
    }

    fn internal(&self) -> bool {
        true
    }

    fn connect(&self, _args: &[Value]) -> Result<Box<dyn Table>> {
        let schema = TableSchema::new(vec![
            Column::new("key", ""),
            Column::new("value", ""),
            Column::new("type", ""),
            Column::new("atom", ""),
            Column::new("id", ""),
            Column::new("parent", ""),
            Column::new("fullkey", ""),
            Column::new("path", ""),
            Column::hidden("json", ""),
            Column::hidden("root", ""),
        ]);
        Ok(Box::new(JsonEachTable {
            schema,
            recursive: self.recursive,
        }))
    }
}

impl Table for JsonEachTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: 1.0e99,
            ..IndexInfo::default()
        };
        let mut json = None;
        let mut root = None;
        for (position, constraint) in constraints.iter().enumerate() {
            if constraint.column == 8 && constraint.op == ConstraintOp::Eq {
                json = Some(position);
            } else if constraint.column == 9 && constraint.op == ConstraintOp::Eq {
                root = Some(position);
            }
        }
        if order_by
            .first()
            .is_some_and(|term| term.column.is_none() && !term.descending)
        {
            info.order_by_consumed = true;
        }
        if let Some(json) = json {
            info.estimated_cost = 1.0;
            info.used.push(json);
            info.omit.push(json);
            if let Some(root) = root {
                info.used.push(root);
                info.omit.push(root);
                info.idx_num = 3;
            } else {
                info.idx_num = 1;
            }
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(JsonEachCursor {
            recursive: self.recursive,
            root_path: "$".to_owned(),
            nodes: Vec::new(),
            position: 0,
            active: false,
            input: Value::Null,
        }))
    }
}

impl Cursor for JsonEachCursor {
    fn filter(&mut self, idx_num: i64, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        self.nodes.clear();
        self.position = 0;
        self.active = false;
        if idx_num == 0 {
            return Ok(());
        }
        let Some(input) = args.first() else {
            return Ok(());
        };
        let document = match input {
            Value::Text(text) => parse_json(text)?,
            Value::Blob(bytes) => {
                let text = crate::exec::eval::functions::jsonb::decode_to_json_text(bytes)
                    .ok_or_else(|| Error::Message("malformed JSON".to_owned()))?;
                parse_json(&text)?
            }
            _ => return Ok(()),
        };
        self.input = input.clone();
        let mut root_path = "$".to_owned();
        if idx_num == 3
            && let Some(Value::Text(root)) = args.get(1)
        {
            if !root.starts_with('$') {
                return Err(Error::Message(format!("bad JSON path: '{root}'")));
            }
            root_path.clone_from(root);
        }
        let steps = parse_path(&root_path)?;
        if lookup(&document, &steps).is_none() {
            return Ok(());
        }
        let all = walk(&document, "$");
        let target_info = all
            .iter()
            .find(|node| node.fullkey == root_path)
            .map(|node| (node.id, matches!(node.value, Json::Array(_) | Json::Object(_))));
        let Some((start_id, target_is_container)) = target_info else {
            return Ok(());
        };
        let scalar_node = if !self.recursive && !target_is_container {
            all.iter()
                .find(|node| node.fullkey == root_path)
                .map(|node| OwnedNode {
                    value: node.value.clone(),
                    key: None,
                    fullkey: root_path.clone(),
                    path: root_path.clone(),
                    id: start_id,
                    parent: None,
                })
        } else {
            None
        };

        let nodes: Vec<OwnedNode> = if let Some(node) = scalar_node {
            vec![node]
        } else if self.recursive {
            all.into_iter()
                .filter(|node| {
                    node.fullkey == root_path
                        || node.fullkey.starts_with(&format!("{root_path}."))
                        || node.fullkey.starts_with(&format!("{root_path}["))
                })
                .map(|node| OwnedNode {
                    value: node.value.clone(),
                    key: node.key,
                    fullkey: node.fullkey,
                    path: node.path,
                    id: node.id,
                    parent: node.parent,
                })
                .collect()
        } else {
            all.into_iter()
                .filter(|node| node.parent == Some(start_id))
                .map(|node| OwnedNode {
                    value: node.value.clone(),
                    key: node.key,
                    fullkey: node.fullkey,
                    path: node.path,
                    id: node.id,
                    parent: node.parent,
                })
                .collect()
        };
        self.root_path = root_path;
        self.nodes = nodes;
        self.active = true;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        !self.active || self.position >= self.nodes.len()
    }

    fn column(&mut self, column: usize) -> Result<Value> {
        let Some(node) = self.nodes.get(self.position) else {
            return Ok(Value::Null);
        };
        Ok(match column {
            0 => match &node.key {
                Some(JsonKey::Text(key)) => Value::Text(key.clone()),
                Some(JsonKey::Integer(index)) => Value::Integer(*index as i64),
                None => Value::Null,
            },
            1 => sql_value(&node.value),
            2 => Value::Text(type_name(&node.value).to_owned()),
            3 => atom(&node.value),
            4 => Value::Integer(node.id as i64),
            5 if self.recursive => {
                if node.fullkey == self.root_path {
                    Value::Null
                } else {
                    node.parent
                        .map_or(Value::Null, |parent| Value::Integer(parent as i64))
                }
            }
            5 => Value::Null,
            6 => Value::Text(node.fullkey.clone()),
            7 => Value::Text(node.path.clone()),
            8 => self.input.clone(),
            _ => Value::Text(self.root_path.clone()),
        })
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.position as i64)
    }
}
