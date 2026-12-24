//! The `rtree`, `rtree_i32` and `geopoly` virtual tables.
//!
//! Entries are kept in memory and mirrored into SQLite-compatible shadow
//! tables (`%_node`, `%_rowid`, `%_parent`).  The node blobs use SQLite's
//! on-disk R-tree cell layout, so the reference implementation can read and
//! integrity-check databases written here.

use std::collections::BTreeMap;

use crate::{
    ext::{
        Column, Constraint, ConstraintOp, Cursor, Hidden, IndexInfo, Module, OrderBy, Table,
        TableSchema,
    },
    storage::{
        btree::TableCursor,
        btree_write::BtreeWriter,
        pager::Pager,
        record::{self, Affinity, Value},
        schema,
    },
};

use super::{Error, Result};

/// The maximum number of cells in one node, as in SQLite.
const MAX_CELLS: usize = 51;
/// The maximum number of auxiliary columns.
const MAX_AUX: usize = 100;

/// The `rtree` module.
pub struct Rtree {
    /// Whether coordinates are stored as 32-bit integers.
    pub integer: bool,
}

/// The `geopoly` module.
pub struct Geopoly;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Rtree,
    Geopoly,
}

#[derive(Debug, Clone)]
struct Entry {
    rowid: i64,
    coords: Vec<f32>,
    aux: Vec<Value>,
}

/// One column of an rtree coordinate pair.
struct CoordName {
    min: String,
    max: String,
}

/// An `rtree` or `geopoly` table instance.
pub struct RtreeTable {
    name: String,
    kind: Kind,
    integer: bool,
    dims: usize,
    schema: TableSchema,
    coord_names: Vec<CoordName>,
    aux_start: usize,
    aux_count: usize,
    entries: Vec<Entry>,
    /// Shadow rows last written, so updates only touch what changed.
    synced_nodes: BTreeMap<i64, Vec<u8>>,
    synced_rowids: BTreeMap<i64, Vec<Value>>,
    synced_parents: BTreeMap<i64, Vec<Value>>,
    defer_sync: bool,
    dirty: bool,
}

impl RtreeTable {
    #[allow(clippy::too_many_lines)]
    fn new(name: &str, kind: Kind, integer: bool, args: &[Value]) -> Result<Self> {
        let mut columns = Vec::new();
        let mut coord_names = Vec::new();
        let (dims, aux_start, aux_count);
        match kind {
            Kind::Rtree => {
                if args.len() < 3 {
                    return Err(Error::Message(
                        "Too few columns for an rtree table".to_owned(),
                    ));
                }
                if args.len() > MAX_AUX {
                    return Err(Error::Message(
                        "Too many columns for an rtree table".to_owned(),
                    ));
                }
                let mut names: Vec<String> = Vec::new();
                let mut aux: Vec<String> = Vec::new();
                for arg in args {
                    let text = value_text(arg);
                    let trimmed = text.trim();
                    if let Some(rest) = trimmed.strip_prefix('+') {
                        let (column, _) = parse_column(rest)?;
                        aux.push(column);
                    } else {
                        if !aux.is_empty() {
                            return Err(Error::Message(
                                "Auxiliary rtree columns must be last".to_owned(),
                            ));
                        }
                        let (column, _) = parse_column(trimmed)?;
                        names.push(column);
                    }
                }
                if names.is_empty() {
                    return Err(Error::Message(
                        "Too few columns for an rtree table".to_owned(),
                    ));
                }
                let coord_count = names.len() - 1;
                if coord_count == 0 {
                    return Err(Error::Message(
                        "Too few columns for an rtree table".to_owned(),
                    ));
                }
                if coord_count > 10 {
                    return Err(Error::Message(
                        "Too many columns for an rtree table".to_owned(),
                    ));
                }
                if !coord_count.is_multiple_of(2) {
                    return Err(Error::Message(
                        "Wrong number of columns for an rtree table".to_owned(),
                    ));
                }
                let count = coord_count / 2;
                columns.push(Column::new(names[0].clone(), "INT"));
                let coord_type = if integer { "INT" } else { "REAL" };
                for pair in 0..count {
                    let min = names[1 + pair * 2].clone();
                    let max = names[2 + pair * 2].clone();
                    columns.push(Column::new(min.clone(), coord_type));
                    columns.push(Column::new(max.clone(), coord_type));
                    coord_names.push(CoordName { min, max });
                }
                dims = count;
                aux_start = columns.len();
                aux_count = aux.len();
                for column in aux {
                    columns.push(Column::new(column, ""));
                }
            }
            Kind::Geopoly => {
                if args.len() > MAX_AUX {
                    return Err(Error::Message(
                        "Too many columns for a geopoly table".to_owned(),
                    ));
                }
                let mut aux = Vec::new();
                for arg in args {
                    let text = value_text(arg);
                    let (column, decl) = parse_column(text.trim())?;
                    aux.push((column, decl));
                }
                dims = 2;
                columns.push(Column::new("_shape", ""));
                aux_start = 0;
                aux_count = 1 + aux.len();
                for (column, decl) in aux {
                    columns.push(Column::new(column, decl));
                }
            }
        }
        // Hidden distance column used by nearest-neighbour ordering.
        columns.push(Column {
            name: "distance".to_owned(),
            decl_type: "REAL".to_owned(),
            hidden: Hidden::NotUsed,
            not_null: false,
            primary_key: false,
        });
        Ok(Self {
            name: name.to_owned(),
            kind,
            integer,
            dims,
            schema: TableSchema::new(columns),
            coord_names,
            aux_start,
            aux_count,
            entries: Vec::new(),
            synced_nodes: BTreeMap::new(),
            synced_rowids: BTreeMap::new(),
            synced_parents: BTreeMap::new(),
            defer_sync: false,
            dirty: false,
        })
    }

    fn width(&self) -> usize {
        self.schema.columns.len()
    }

    fn is_geopoly(&self) -> bool {
        self.kind == Kind::Geopoly
    }

    fn load(&mut self, pager: &mut Pager) -> Result<()> {
        self.entries.clear();
        self.dirty = false;
        self.synced_nodes.clear();
        self.synced_rowids.clear();
        self.synced_parents.clear();
        let node_name = format!("{}_node", self.name);
        let rowid_name = format!("{}_rowid", self.name);
        let parent_name = format!("{}_parent", self.name);
        let Some(node_root) = shadow_root(pager, &node_name)? else {
            return Ok(());
        };
        let Some(rowid_root) = shadow_root(pager, &rowid_name)? else {
            return Ok(());
        };
        let nodes = read_nodes(pager, node_root)?;
        let mut leaves = Vec::new();
        if let Some(root) = nodes.get(&1)
            && root.len() >= 2
        {
            let depth = u16::from_be_bytes([root[0], root[1]]);
            walk_node(&nodes, 1, depth, self.dims, self.integer, &mut leaves)?;
        }
        let mut aux = BTreeMap::new();
        let mut rowid_values = BTreeMap::new();
        let mut cursor = TableCursor::new(pager, rowid_root)?;
        while let Some(row) = cursor.next_row() {
            let (rowid, payload) = row?;
            let values = record::parse(&payload)?;
            aux.insert(rowid, values.get(2..).unwrap_or_default().to_vec());
            rowid_values.insert(rowid, values);
        }
        drop(cursor);
        let mut parent_values = BTreeMap::new();
        if let Some(parent_root) = shadow_root(pager, &parent_name)? {
            let mut cursor = TableCursor::new(pager, parent_root)?;
            while let Some(row) = cursor.next_row() {
                let (rowid, payload) = row?;
                let values = record::parse(&payload)?;
                parent_values.insert(rowid, values);
            }
        }
        for (rowid, coords) in leaves {
            let values = aux.remove(&rowid).unwrap_or_default();
            self.entries.push(Entry {
                rowid,
                coords,
                aux: values,
            });
        }
        self.entries.sort_by_key(|entry| entry.rowid);
        self.synced_nodes = nodes;
        self.synced_rowids = rowid_values;
        self.synced_parents = parent_values;
        Ok(())
    }

    fn sync(&mut self, pager: &mut Pager) -> Result<()> {
        let node_name = format!("{}_node", self.name);
        let rowid_name = format!("{}_rowid", self.name);
        let parent_name = format!("{}_parent", self.name);
        let Some(node_root) = shadow_root(pager, &node_name)? else {
            return Ok(());
        };
        let Some(rowid_root) = shadow_root(pager, &rowid_name)? else {
            return Ok(());
        };
        let Some(parent_root) = shadow_root(pager, &parent_name)? else {
            return Ok(());
        };
        let cell_size = 8 + 4 * self.dims * 2;
        let node_size = node_size(pager.header().page_size, self.dims);
        let capacity = (node_size.saturating_sub(4) / cell_size).max(1);
        let built = build_tree(&self.entries, capacity);

        let mut new_nodes = BTreeMap::new();
        for node in &built.nodes {
            let blob = node_blob(node, self.dims, self.integer, node_size, built.depth);
            new_nodes.insert(node.id, blob);
        }
        let mut leaf_of = BTreeMap::new();
        for (rowid, leaf) in &built.leaf_of {
            leaf_of.insert(*rowid, *leaf);
        }
        let mut new_rowids = BTreeMap::new();
        for entry in &self.entries {
            let leaf = leaf_of.get(&entry.rowid).copied().unwrap_or(1);
            let mut values = vec![Value::Null, Value::Integer(leaf)];
            values.extend(entry.aux.iter().cloned());
            new_rowids.insert(entry.rowid, values);
        }
        let mut new_parents = BTreeMap::new();
        for (child, parent) in &built.parent_of {
            new_parents.insert(*child, vec![Value::Null, Value::Integer(*parent)]);
        }
        sync_nodes(pager, node_root, &new_nodes, &mut self.synced_nodes)?;
        sync_values(pager, rowid_root, &new_rowids, &mut self.synced_rowids)?;
        sync_values(pager, parent_root, &new_parents, &mut self.synced_parents)?;
        Ok(())
    }

    /// Records a change and writes it unless a batch is open.
    fn persist(&mut self, pager: &mut Pager) -> Result<()> {
        self.dirty = true;
        if self.defer_sync {
            Ok(())
        } else {
            self.sync(pager)
        }
    }

    fn rowid_of(value: &Value, fallback: Option<i64>) -> i64 {
        match value {
            Value::Null => fallback.unwrap_or(0),
            other => to_i64(other),
        }
    }

    fn next_rowid(&self) -> i64 {
        self.entries
            .iter()
            .map(|entry| entry.rowid)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
    }

    fn position(&self, rowid: i64) -> Option<usize> {
        self.entries
            .binary_search_by_key(&rowid, |entry| entry.rowid)
            .ok()
    }

    fn coord(&self, values: &[Value], index: usize) -> f32 {
        let value = values.get(index + 1).unwrap_or(&Value::Null);
        let number = to_f64(value);
        if self.integer {
            let value = to_i64(value);
            return value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as f32;
        }
        if index.is_multiple_of(2) {
            value_down(number)
        } else {
            value_up(number)
        }
    }

    fn rtree_values(&self, values: &[Value]) -> (Vec<f32>, Vec<Value>) {
        let mut coords = Vec::with_capacity(self.dims * 2);
        for index in 0..self.dims * 2 {
            coords.push(self.coord(values, index));
        }
        let aux = values
            .get(1 + self.dims * 2..1 + self.dims * 2 + self.aux_count)
            .unwrap_or_default()
            .to_vec();
        (coords, aux)
    }

    fn check_box(&self, coords: &[f32]) -> Result<()> {
        for pair in 0..self.dims {
            let min = coords[pair * 2];
            let max = coords[pair * 2 + 1];
            if min > max {
                let names = &self.coord_names[pair];
                return Err(Error::Constraint(format!(
                    "rtree constraint failed: {}.({}<={})",
                    self.name, names.min, names.max
                )));
            }
        }
        Ok(())
    }

    fn update_rtree(
        &mut self,
        pager: &mut Pager,
        args: &[Value],
        replace: bool,
    ) -> Result<Option<i64>> {
        let old = rowid_arg(args.first());
        let new = rowid_arg(args.get(1));
        let values = args.get(2..).unwrap_or_default();
        let (coords, aux) = self.rtree_values(values);
        self.check_box(&coords)?;
        match (old, new) {
            (None, explicit) => {
                let rowid = if matches!(values.first(), Some(Value::Null) | None) {
                    explicit.unwrap_or_else(|| self.next_rowid())
                } else {
                    Self::rowid_of(values.first().unwrap_or(&Value::Null), None)
                };
                if let Some(index) = self.position(rowid) {
                    if !replace {
                        return Err(Error::Constraint(format!(
                            "UNIQUE constraint failed: {}.id",
                            self.name
                        )));
                    }
                    self.entries[index] = Entry { rowid, coords, aux };
                } else {
                    self.entries.push(Entry { rowid, coords, aux });
                }
                self.entries.sort_by_key(|entry| entry.rowid);
                self.persist(pager)?;
                Ok(Some(rowid))
            }
            (Some(old), None) => {
                if let Some(index) = self.position(old) {
                    self.entries.remove(index);
                    self.persist(pager)?;
                }
                Ok(None)
            }
            (Some(old), Some(explicit)) => {
                let id = Self::rowid_of(values.first().unwrap_or(&Value::Null), Some(old));
                let rowid = if id == old { explicit } else { id };
                if rowid != old
                    && let Some(index) = self.position(rowid)
                {
                    if !replace {
                        return Err(Error::Constraint(format!(
                            "UNIQUE constraint failed: {}.id",
                            self.name
                        )));
                    }
                    self.entries.remove(index);
                }
                if let Some(index) = self.position(old) {
                    self.entries[index] = Entry { rowid, coords, aux };
                } else if let Some(index) = self.position(rowid) {
                    if !replace {
                        return Err(Error::Constraint(format!(
                            "UNIQUE constraint failed: {}.id",
                            self.name
                        )));
                    }
                    self.entries[index] = Entry { rowid, coords, aux };
                } else {
                    self.entries.push(Entry { rowid, coords, aux });
                }
                self.entries.sort_by_key(|entry| entry.rowid);
                self.persist(pager)?;
                Ok(Some(rowid))
            }
        }
    }

    fn update_geopoly(
        &mut self,
        pager: &mut Pager,
        args: &[Value],
        replace: bool,
    ) -> Result<Option<i64>> {
        let old = rowid_arg(args.first());
        let new = rowid_arg(args.get(1));
        let values = args.get(2..).unwrap_or_default();
        let shape = values.first().cloned().unwrap_or(Value::Null);
        let aux = values.get(1..).unwrap_or_default().to_vec();
        let deleting = old.is_some() && new.is_none();
        if deleting {
            if let Some(index) = self.position(old.unwrap()) {
                self.entries.remove(index);
                self.persist(pager)?;
            }
            return Ok(None);
        }
        let Some(poly) = crate::exec::eval::functions::geopoly::polygon(&shape) else {
            return Err(Error::Message(
                "_shape does not contain a valid polygon".to_owned(),
            ));
        };
        let coords = poly.bbox_coords().to_vec();
        let stored = match &shape {
            Value::Text(_) => Value::Blob(poly.to_blob()),
            other => other.clone(),
        };
        let mut full = vec![stored];
        full.extend(aux);
        let rowid = match new {
            Some(rowid) => rowid,
            None => old.unwrap_or_else(|| self.next_rowid()),
        };
        if let Some(old) = old {
            if old != rowid
                && let Some(index) = self.position(rowid)
            {
                if !replace {
                    return Err(Error::Constraint(format!(
                        "UNIQUE constraint failed: {}.rowid",
                        self.name
                    )));
                }
                self.entries.remove(index);
            }
            if let Some(index) = self.position(old) {
                self.entries[index] = Entry {
                    rowid,
                    coords,
                    aux: full,
                };
            } else if let Some(index) = self.position(rowid) {
                if !replace {
                    return Err(Error::Constraint(format!(
                        "UNIQUE constraint failed: {}.rowid",
                        self.name
                    )));
                }
                self.entries[index] = Entry {
                    rowid,
                    coords,
                    aux: full,
                };
            } else {
                self.entries.push(Entry {
                    rowid,
                    coords,
                    aux: full,
                });
            }
        } else if let Some(index) = self.position(rowid) {
            if !replace {
                return Err(Error::Constraint(format!(
                    "UNIQUE constraint failed: {}.rowid",
                    self.name
                )));
            }
            self.entries[index] = Entry {
                rowid,
                coords,
                aux: full,
            };
        } else {
            self.entries.push(Entry {
                rowid,
                coords,
                aux: full,
            });
        }
        self.entries.sort_by_key(|entry| entry.rowid);
        self.persist(pager)?;
        Ok(Some(rowid))
    }
}

impl Module for Rtree {
    fn name(&self) -> &'static str {
        if self.integer { "rtree_i32" } else { "rtree" }
    }

    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(RtreeTable::new(
            "",
            Kind::Rtree,
            self.integer,
            args,
        )?))
    }

    fn connect_named(
        &self,
        pager: &mut Pager,
        name: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        let mut table = RtreeTable::new(name, Kind::Rtree, self.integer, args)?;
        table.load(pager)?;
        Ok(Box::new(table))
    }

    fn shadow_tables(&self, args: &[Value]) -> Vec<crate::ext::ShadowTable> {
        let aux = args
            .iter()
            .filter(|arg| value_text(arg).trim().starts_with('+'))
            .count();
        shadow_tables(aux)
    }

    fn initialize_shadow_tables(
        &self,
        pager: &mut Pager,
        name: &str,
        args: &[Value],
    ) -> Result<()> {
        let table = RtreeTable::new(name, Kind::Rtree, self.integer, args)?;
        initialize_shadow_node(pager, name, table.dims)
    }

    fn integrity_check(
        &self,
        pager: &mut Pager,
        name: &str,
        args: &[Value],
    ) -> Result<Option<String>> {
        let table = RtreeTable::new(name, Kind::Rtree, self.integer, args)?;
        check_rtree(pager, name, table.dims, self.integer)
    }
}

impl Module for Geopoly {
    fn name(&self) -> &'static str {
        "geopoly"
    }

    fn connect(&self, args: &[Value]) -> Result<Box<dyn Table>> {
        Ok(Box::new(RtreeTable::new("", Kind::Geopoly, false, args)?))
    }

    fn connect_named(
        &self,
        pager: &mut Pager,
        name: &str,
        args: &[Value],
    ) -> Result<Box<dyn Table>> {
        let mut table = RtreeTable::new(name, Kind::Geopoly, false, args)?;
        table.load(pager)?;
        Ok(Box::new(table))
    }

    fn shadow_tables(&self, args: &[Value]) -> Vec<crate::ext::ShadowTable> {
        shadow_tables(1 + args.len())
    }

    fn initialize_shadow_tables(
        &self,
        pager: &mut Pager,
        name: &str,
        _args: &[Value],
    ) -> Result<()> {
        initialize_shadow_node(pager, name, 2)
    }

    fn integrity_check(
        &self,
        pager: &mut Pager,
        name: &str,
        _args: &[Value],
    ) -> Result<Option<String>> {
        check_rtree(pager, name, 2, false)
    }
}

fn shadow_tables(aux: usize) -> Vec<crate::ext::ShadowTable> {
    use std::fmt::Write as _;
    let mut rowid = String::from("rowid INTEGER PRIMARY KEY,nodeno");
    for index in 0..aux {
        let _ = write!(rowid, ",a{index}");
    }
    vec![
        crate::ext::ShadowTable {
            suffix: "rowid".to_owned(),
            declaration: rowid,
        },
        crate::ext::ShadowTable {
            suffix: "node".to_owned(),
            declaration: "nodeno INTEGER PRIMARY KEY,data".to_owned(),
        },
        crate::ext::ShadowTable {
            suffix: "parent".to_owned(),
            declaration: "nodeno INTEGER PRIMARY KEY,parentnode".to_owned(),
        },
    ]
}

/// The node blob size SQLite picks for a table: a page minus 64 bytes,
/// capped at 51 maximum-size cells plus the 4-byte header.
fn node_size(page_size: u32, dims: usize) -> usize {
    let cell_size = 8 + 4 * dims * 2;
    let mut size = (page_size as usize).saturating_sub(64);
    let capped = 4 + cell_size * MAX_CELLS;
    if capped < size {
        size = capped;
    }
    size
}

/// Writes the initial empty root node SQLite creates with the shadow tables.
fn initialize_shadow_node(pager: &mut Pager, name: &str, dims: usize) -> Result<()> {
    let node_name = format!("{name}_node");
    let Some(root) = shadow_root(pager, &node_name)? else {
        return Ok(());
    };
    let size = node_size(pager.header().page_size, dims);
    let encoding = pager.header().text_encoding;
    let payload = record::encode_with(&[Value::Null, Value::Blob(vec![0u8; size])], encoding);
    let mut writer = BtreeWriter::table(pager, root);
    writer.insert_row(1, &payload)?;
    Ok(())
}

impl Table for RtreeTable {
    fn schema(&self) -> &TableSchema {
        &self.schema
    }

    fn best_index(
        &mut self,
        constraints: &[Constraint],
        _order_by: &[OrderBy],
    ) -> Result<IndexInfo> {
        let mut info = IndexInfo {
            estimated_cost: self.entries.len() as f64 + 1.0,
            estimated_rows: self.entries.len() as i64,
            ..IndexInfo::default()
        };
        let mut codes = Vec::new();
        for (position, constraint) in constraints.iter().enumerate() {
            if !constraint.usable {
                continue;
            }
            let supported = matches!(
                constraint.op,
                ConstraintOp::Eq
                    | ConstraintOp::Gt
                    | ConstraintOp::Ge
                    | ConstraintOp::Lt
                    | ConstraintOp::Le
                    | ConstraintOp::Ne
                    | ConstraintOp::Match
            );
            if !supported || constraint.column >= self.width() {
                continue;
            }
            info.used.push(position);
            codes.push(format!("{}:{:?}", constraint.column, constraint.op));
        }
        if !codes.is_empty() {
            info.idx_str = Some(codes.join(";"));
            info.estimated_cost = 1.0;
        }
        Ok(info)
    }

    fn open(&mut self) -> Result<Box<dyn Cursor>> {
        Ok(Box::new(RtreeCursor {
            kind: self.kind,
            integer: self.integer,
            dims: self.dims,
            aux_start: self.aux_start,
            aux_count: self.aux_count,
            rows: self.entries.clone(),
            position: 0,
            origin: None,
            distances: Vec::new(),
        }))
    }

    fn update_with_pager(&mut self, pager: &mut Pager, args: &[Value]) -> Result<Option<i64>> {
        self.update_with_conflict(pager, args, false)
    }

    fn update_with_conflict(
        &mut self,
        pager: &mut Pager,
        args: &[Value],
        replace: bool,
    ) -> Result<Option<i64>> {
        if self.is_geopoly() {
            self.update_geopoly(pager, args, replace)
        } else {
            self.update_rtree(pager, args, replace)
        }
    }

    fn reset(&mut self, pager: &mut Pager) -> Result<()> {
        self.entries.clear();
        self.defer_sync = false;
        self.load(pager)
    }

    fn rename(&mut self, new_name: &str) -> Result<()> {
        new_name.clone_into(&mut self.name);
        Ok(())
    }

    fn begin_batch(&mut self) -> Result<()> {
        self.defer_sync = true;
        Ok(())
    }

    fn end_batch(&mut self, pager: &mut Pager) -> Result<()> {
        self.defer_sync = false;
        if self.dirty {
            self.sync(pager)?;
        }
        Ok(())
    }
}

/// A cursor over rtree entries.
pub struct RtreeCursor {
    kind: Kind,
    integer: bool,
    dims: usize,
    aux_start: usize,
    aux_count: usize,
    rows: Vec<Entry>,
    position: usize,
    origin: Option<Vec<f64>>,
    distances: Vec<f64>,
}

impl RtreeCursor {
    fn distance(&self, entry: &Entry) -> f64 {
        let Some(origin) = &self.origin else {
            return 0.0;
        };
        let mut total = 0.0;
        for dim in 0..self.dims {
            let min = f64::from(entry.coords[dim * 2]);
            let max = f64::from(entry.coords[dim * 2 + 1]);
            let point = origin.get(dim).copied().unwrap_or(0.0);
            let gap = if point < min {
                min - point
            } else if point > max {
                point - max
            } else {
                0.0
            };
            total += gap * gap;
        }
        total.sqrt()
    }

    fn point_match(&mut self, column: usize, text: &str) {
        let numbers = parse_numbers(text);
        if column == 0 && self.kind == Kind::Rtree {
            if let Some(first) = numbers.first() {
                let rowid = *first as i64;
                self.rows.retain(|entry| entry.rowid == rowid);
            }
            return;
        }
        if numbers.is_empty() {
            self.rows.clear();
            return;
        }
        let point: Vec<f64> = (0..self.dims)
            .map(|dim| numbers.get(dim).copied().unwrap_or(0.0))
            .collect();
        if numbers.len() >= self.dims * 2 {
            // A complete bounding box: keep entries that overlap it.
            self.rows.retain(|entry| {
                (0..self.dims).all(|dim| {
                    let min = numbers[dim * 2];
                    let max = numbers[dim * 2 + 1];
                    f64::from(entry.coords[dim * 2]) <= max
                        && f64::from(entry.coords[dim * 2 + 1]) >= min
                })
            });
            self.origin = Some(
                (0..self.dims)
                    .map(|dim| f64::midpoint(numbers[dim * 2], numbers[dim * 2 + 1]))
                    .collect(),
            );
        } else {
            // A point: order by distance from it.
            self.origin = Some(point);
        }
    }
}

impl Cursor for RtreeCursor {
    #[allow(clippy::float_cmp)]
    fn filter(&mut self, _idx_num: i64, idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        let Some(codes) = idx_str else {
            self.position = 0;
            return Ok(());
        };
        for (code, arg) in codes.split(';').zip(args) {
            let Some((column, op)) = code.split_once(':') else {
                continue;
            };
            let column: usize = column.parse().unwrap_or(usize::MAX);
            if op == "Match" {
                match arg {
                    Value::Text(text) => self.point_match(column, text),
                    Value::Blob(bytes) => {
                        let text = String::from_utf8_lossy(bytes);
                        self.point_match(column, &text);
                    }
                    other => {
                        let text = other.to_cli_string();
                        self.point_match(column, &text);
                    }
                }
                continue;
            }
            if column == 0 && self.kind == Kind::Rtree {
                if matches!(arg, Value::Null) {
                    self.rows.clear();
                    continue;
                }
                let Some(wanted) = comparable_number(arg, Affinity::Integer) else {
                    continue;
                };
                self.rows.retain(|entry| {
                    let value = entry.rowid as f64;
                    match op {
                        "Eq" => value == wanted,
                        "Ne" => value != wanted,
                        "Gt" => value > wanted,
                        "Ge" => value >= wanted,
                        "Lt" => value < wanted,
                        "Le" => value <= wanted,
                        _ => true,
                    }
                });
                continue;
            }
            if column >= self.aux_start {
                continue;
            }
            if matches!(arg, Value::Null) {
                self.rows.clear();
                continue;
            }
            let Some(wanted) = comparable_number(arg, Affinity::Real) else {
                continue;
            };
            let index = column - 1;
            self.rows.retain(|entry| {
                let value = f64::from(entry.coords[index]);
                match op {
                    "Eq" => value == wanted,
                    "Ne" => value != wanted,
                    "Gt" => value > wanted,
                    "Ge" => value >= wanted,
                    "Lt" => value < wanted,
                    "Le" => value <= wanted,
                    _ => true,
                }
            });
        }
        if self.origin.is_some() {
            self.distances = self.rows.iter().map(|entry| self.distance(entry)).collect();
            let mut order: Vec<usize> = (0..self.rows.len()).collect();
            order.sort_by(|a, b| {
                self.distances[*a]
                    .total_cmp(&self.distances[*b])
                    .then(self.rows[*a].rowid.cmp(&self.rows[*b].rowid))
            });
            let rows: Vec<Entry> = order
                .iter()
                .map(|index| self.rows[*index].clone())
                .collect();
            self.distances = order.iter().map(|index| self.distances[*index]).collect();
            self.rows = rows;
        }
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
        let Some(entry) = self.rows.get(self.position) else {
            return Ok(Value::Null);
        };
        if column >= self.aux_start + self.aux_count {
            return Ok(Value::Real(
                self.distances.get(self.position).copied().unwrap_or(0.0),
            ));
        }
        if column < self.aux_start {
            if column == 0 && self.kind == Kind::Rtree {
                return Ok(Value::Integer(entry.rowid));
            }
            let coord = column - 1;
            return Ok(if self.integer {
                Value::Integer(i64::from(entry.coords[coord] as i32))
            } else {
                Value::Real(f64::from(entry.coords[coord]))
            });
        }
        let index = column - self.aux_start;
        Ok(entry.aux.get(index).cloned().unwrap_or(Value::Null))
    }

    fn rowid(&mut self) -> Result<i64> {
        Ok(self.rows.get(self.position).map_or(0, |entry| entry.rowid))
    }
}

fn parse_column(text: &str) -> Result<(String, String)> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::Message("empty column name".to_owned()));
    }
    let def = crate::sql::parser::parse_table_def(&format!("CREATE TABLE x({text})"))?;
    let column = def
        .columns
        .first()
        .ok_or_else(|| Error::Message("empty column name".to_owned()))?;
    Ok((
        column.name.clone(),
        column.type_name.clone().unwrap_or_default(),
    ))
}

fn value_text(value: &Value) -> String {
    match value {
        Value::Text(text) => text.clone(),
        other => other.to_cli_string(),
    }
}

/// Rounds a double down to a float, so a lower bound never shrinks.
fn value_down(number: f64) -> f32 {
    let rounded = number as f32;
    if f64::from(rounded) > number {
        let bits = rounded.to_bits();
        let adjusted = if bits & 0x8000_0000 != 0 {
            bits + 1
        } else {
            bits - 1
        };
        return f32::from_bits(adjusted);
    }
    rounded
}

/// Rounds a double up to a float, so an upper bound never shrinks.
fn value_up(number: f64) -> f32 {
    let rounded = number as f32;
    if f64::from(rounded) < number {
        let bits = rounded.to_bits();
        let adjusted = if bits & 0x8000_0000 != 0 {
            bits - 1
        } else {
            bits + 1
        };
        return f32::from_bits(adjusted);
    }
    rounded
}

fn to_f64(value: &Value) -> f64 {
    crate::exec::eval::numeric(value).map_or(0.0, |number| number.to_f64())
}

fn to_i64(value: &Value) -> i64 {
    crate::exec::eval::numeric(value).map_or(0, |number| number.to_i64())
}

fn rowid_arg(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Null) | None => None,
        Some(other) => Some(to_i64(other)),
    }
}

/// The numeric value a comparison sees after column affinity, or `None` when
/// the comparison is between a number and a non-numeric value.
fn comparable_number(value: &Value, affinity: Affinity) -> Option<f64> {
    match value {
        Value::Integer(number) => Some(*number as f64),
        Value::Real(number) => Some(*number),
        Value::Text(_) | Value::Blob(_) => match value.apply_affinity(affinity) {
            Value::Integer(number) => Some(number as f64),
            Value::Real(number) => Some(number),
            _ => None,
        },
        Value::Null => None,
    }
}

fn parse_numbers(text: &str) -> Vec<f64> {
    let trimmed = text.trim().trim_start_matches('[').trim_end_matches(']');
    trimmed
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<f64>().ok())
        .collect()
}

struct Node {
    id: i64,
    cells: Vec<(i64, Vec<f32>)>,
}

struct Built {
    nodes: Vec<Node>,
    leaf_of: Vec<(i64, i64)>,
    parent_of: Vec<(i64, i64)>,
    depth: u16,
}

fn union(left: &[f32], right: &[f32]) -> Vec<f32> {
    left.iter()
        .zip(right)
        .enumerate()
        .map(|(index, (a, b))| if index % 2 == 0 { a.min(*b) } else { a.max(*b) })
        .collect()
}

fn build_tree(entries: &[Entry], capacity: usize) -> Built {
    let mut nodes = Vec::new();
    let mut leaf_of = Vec::new();
    let mut parent_of = Vec::new();
    if entries.len() <= capacity {
        nodes.push(Node {
            id: 1,
            cells: entries
                .iter()
                .map(|entry| (entry.rowid, entry.coords.clone()))
                .collect(),
        });
        for entry in entries {
            leaf_of.push((entry.rowid, 1));
        }
        return Built {
            nodes,
            leaf_of,
            parent_of,
            depth: 0,
        };
    }
    let mut level: Vec<(i64, Vec<f32>)> = entries
        .iter()
        .map(|entry| (entry.rowid, entry.coords.clone()))
        .collect();
    let mut next = 2;
    let mut depth = 0;
    loop {
        depth += 1;
        let mut parents = Vec::new();
        for chunk in level.chunks(capacity) {
            let id = next;
            next += 1;
            let mut bbox = chunk[0].1.clone();
            for cell in &chunk[1..] {
                bbox = union(&bbox, &cell.1);
            }
            nodes.push(Node {
                id,
                cells: chunk.to_vec(),
            });
            if depth == 1 {
                for (rowid, _) in chunk {
                    leaf_of.push((*rowid, id));
                }
            } else {
                for (child, _) in chunk {
                    parent_of.push((*child, id));
                }
            }
            parents.push((id, bbox));
        }
        if parents.len() <= capacity {
            nodes.push(Node {
                id: 1,
                cells: parents.clone(),
            });
            for (child, _) in parents {
                parent_of.push((child, 1));
            }
            break;
        }
        level = parents;
    }
    Built {
        nodes,
        leaf_of,
        parent_of,
        depth,
    }
}

fn node_blob(node: &Node, dims: usize, integer: bool, size: usize, root_depth: u16) -> Vec<u8> {
    let mut data = vec![0u8; size];
    let depth = if node.id == 1 { root_depth } else { 0 };
    data[0..2].copy_from_slice(&depth.to_be_bytes());
    let count = node.cells.len() as u16;
    data[2..4].copy_from_slice(&count.to_be_bytes());
    let cell_size = 8 + 4 * dims * 2;
    for (index, (rowid, coords)) in node.cells.iter().enumerate() {
        let offset = 4 + index * cell_size;
        data[offset..offset + 8].copy_from_slice(&rowid.to_be_bytes());
        for (coord, value) in coords.iter().enumerate() {
            let at = offset + 8 + coord * 4;
            let bytes = if integer {
                (*value as i32).to_be_bytes()
            } else {
                value.to_bits().to_be_bytes()
            };
            data[at..at + 4].copy_from_slice(&bytes);
        }
    }
    data
}

fn shadow_root(pager: &mut Pager, name: &str) -> Result<Option<u32>> {
    let entries = schema::load(pager)?;
    Ok(entries
        .iter()
        .find(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(name))
        .map(|entry| entry.root_page))
}

/// Applies the difference between the last written node blobs and `new`.
fn sync_nodes(
    pager: &mut Pager,
    root: u32,
    new: &BTreeMap<i64, Vec<u8>>,
    synced: &mut BTreeMap<i64, Vec<u8>>,
) -> Result<()> {
    let removed: Vec<i64> = synced
        .keys()
        .filter(|key| !new.contains_key(key))
        .copied()
        .collect();
    let changed: Vec<(i64, Vec<u8>)> = new
        .iter()
        .filter(|(key, data)| synced.get(key) != Some(*data))
        .map(|(key, data)| (*key, data.clone()))
        .collect();
    if removed.is_empty() && changed.is_empty() {
        return Ok(());
    }
    let encoding = pager.header().text_encoding;
    {
        let mut writer = BtreeWriter::table(pager, root);
        for key in removed {
            writer.delete_row(key)?;
        }
        for (key, data) in changed {
            if synced.contains_key(&key) {
                writer.delete_row(key)?;
            }
            let payload = record::encode_with(&[Value::Null, Value::Blob(data)], encoding);
            writer.insert_row(key, &payload)?;
        }
    }
    *synced = new.clone();
    Ok(())
}

/// Applies the difference between the last written value rows and `new`.
fn sync_values(
    pager: &mut Pager,
    root: u32,
    new: &BTreeMap<i64, Vec<Value>>,
    synced: &mut BTreeMap<i64, Vec<Value>>,
) -> Result<()> {
    let removed: Vec<i64> = synced
        .keys()
        .filter(|key| !new.contains_key(key))
        .copied()
        .collect();
    let changed: Vec<(i64, Vec<Value>)> = new
        .iter()
        .filter(|(key, values)| synced.get(key) != Some(*values))
        .map(|(key, values)| (*key, values.clone()))
        .collect();
    if removed.is_empty() && changed.is_empty() {
        return Ok(());
    }
    let encoding = pager.header().text_encoding;
    {
        let mut writer = BtreeWriter::table(pager, root);
        for key in removed {
            writer.delete_row(key)?;
        }
        for (key, values) in changed {
            if synced.contains_key(&key) {
                writer.delete_row(key)?;
            }
            let payload = record::encode_with(&values, encoding);
            writer.insert_row(key, &payload)?;
        }
    }
    *synced = new.clone();
    Ok(())
}

fn read_nodes(pager: &mut Pager, root: u32) -> Result<BTreeMap<i64, Vec<u8>>> {
    let mut map = BTreeMap::new();
    let mut cursor = TableCursor::new(pager, root)?;
    while let Some(row) = cursor.next_row() {
        let (nodeno, payload) = row?;
        let values = record::parse(&payload)?;
        let data = match values.get(1) {
            Some(Value::Blob(data)) => data.clone(),
            _ => continue,
        };
        map.insert(nodeno, data);
    }
    Ok(map)
}

fn walk_node(
    nodes: &BTreeMap<i64, Vec<u8>>,
    id: i64,
    depth: u16,
    dims: usize,
    integer: bool,
    out: &mut Vec<(i64, Vec<f32>)>,
) -> Result<()> {
    let Some(data) = nodes.get(&id) else {
        return Ok(());
    };
    if data.len() < 4 {
        return Ok(());
    }
    let count = usize::from(u16::from_be_bytes([data[2], data[3]]));
    let cell_size = 8 + 4 * dims * 2;
    for index in 0..count {
        let offset = 4 + index * cell_size;
        if offset + cell_size > data.len() {
            break;
        }
        let mut rowid_bytes = [0u8; 8];
        rowid_bytes.copy_from_slice(&data[offset..offset + 8]);
        let rowid = i64::from_be_bytes(rowid_bytes);
        let mut coords = Vec::with_capacity(dims * 2);
        for coord in 0..dims * 2 {
            let at = offset + 8 + coord * 4;
            let bytes = [data[at], data[at + 1], data[at + 2], data[at + 3]];
            coords.push(if integer {
                i32::from_be_bytes(bytes) as f32
            } else {
                f32::from_bits(u32::from_be_bytes(bytes))
            });
        }
        if depth == 0 {
            out.push((rowid, coords));
        } else {
            walk_node(nodes, rowid, depth - 1, dims, integer, out)?;
        }
    }
    Ok(())
}

/// Runs SQLite's `rtreecheck()` integrity check on a virtual table.
pub(in crate::exec) fn rtreecheck(pager: &mut Pager, args: &[Value]) -> Result<Value> {
    if args.len() != 1 && args.len() != 2 {
        return Err(Error::Message(
            "wrong number of arguments to function rtreecheck()".to_owned(),
        ));
    }
    let (db, table) = if args.len() == 1 {
        ("main".to_owned(), args[0].to_cli_string())
    } else {
        (args[0].to_cli_string(), args[1].to_cli_string())
    };
    if !db.eq_ignore_ascii_case("main") && !db.eq_ignore_ascii_case("temp") {
        return Err(Error::Message(format!("unknown database: {db}")));
    }
    let Some(vtab) = super::virtual_target(pager, None, &table)? else {
        let entries = schema::load(pager)?;
        if entries
            .iter()
            .any(|entry| entry.kind == "table" && entry.name.eq_ignore_ascii_case(&table))
        {
            return Ok(Value::Text("Schema corrupt or not an rtree".to_owned()));
        }
        return Err(Error::TableNotFound(table));
    };
    let kind = if vtab.module.eq_ignore_ascii_case("geopoly") {
        Kind::Geopoly
    } else if vtab.module.eq_ignore_ascii_case("rtree")
        || vtab.module.eq_ignore_ascii_case("rtree_i32")
    {
        Kind::Rtree
    } else {
        return Ok(Value::Text("Schema corrupt or not an rtree".to_owned()));
    };
    let integer = vtab.module.eq_ignore_ascii_case("rtree_i32");
    let definition = RtreeTable::new(&vtab.table, kind, integer, &vtab.args)?;
    let report = check_rtree(pager, &vtab.table, definition.dims, integer)?;
    Ok(Value::Text(report.unwrap_or_else(|| "ok".to_owned())))
}

struct RtreeCheck {
    nodes: BTreeMap<i64, Vec<u8>>,
    rowid_map: BTreeMap<i64, i64>,
    parent_map: BTreeMap<i64, i64>,
    dims: usize,
    integer: bool,
    messages: Vec<String>,
    leaf_cells: i64,
    non_leaf_cells: i64,
}

impl RtreeCheck {
    fn check_mapping(&mut self, leaf: bool, key: i64, expected: i64) {
        let (map, label) = if leaf {
            (&self.rowid_map, "%_rowid")
        } else {
            (&self.parent_map, "%_parent")
        };
        match map.get(&key) {
            None => self.messages.push(format!(
                "Mapping ({key} -> {expected}) missing from {label} table"
            )),
            Some(actual) if *actual != expected => self.messages.push(format!(
                "Found ({key} -> {actual}) in {label} table, expected ({key} -> {expected})"
            )),
            Some(_) => {}
        }
    }

    fn cell_coords(&self, data: &[u8], offset: usize) -> Vec<(f64, f64)> {
        let mut coords = Vec::with_capacity(self.dims);
        for dim in 0..self.dims {
            let at = offset + 8 + dim * 8;
            let first = [data[at], data[at + 1], data[at + 2], data[at + 3]];
            let second = [data[at + 4], data[at + 5], data[at + 6], data[at + 7]];
            let decode = |bytes: [u8; 4]| {
                if self.integer {
                    f64::from(i32::from_be_bytes(bytes))
                } else {
                    f64::from(f32::from_bits(u32::from_be_bytes(bytes)))
                }
            };
            coords.push((decode(first), decode(second)));
        }
        coords
    }

    fn check_node(&mut self, id: i64, depth: u16, parent: Option<&[(f64, f64)]>) {
        let Some(data) = self.nodes.get(&id).cloned() else {
            self.messages
                .push(format!("Node {id} missing from database"));
            return;
        };
        if data.len() < 4 {
            self.messages
                .push(format!("Node {id} is too small ({} bytes)", data.len()));
            return;
        }
        let depth = if parent.is_none() {
            u16::from_be_bytes([data[0], data[1]])
        } else {
            depth
        };
        if parent.is_none() && depth > 40 {
            self.messages
                .push(format!("Rtree depth out of range ({depth})"));
            return;
        }
        let count = usize::from(u16::from_be_bytes([data[2], data[3]]));
        let cell_size = 8 + 4 * self.dims * 2;
        if 4 + count * cell_size > data.len() {
            self.messages.push(format!(
                "Node {id} is too small for cell count of {count} ({} bytes)",
                data.len()
            ));
            return;
        }
        for index in 0..count {
            let offset = 4 + index * cell_size;
            let cell = i64::from_be_bytes(
                data[offset..offset + 8]
                    .try_into()
                    .expect("rowid is 8 bytes"),
            );
            let coords = self.cell_coords(&data, offset);
            for (dim, (low, high)) in coords.iter().enumerate() {
                if low > high {
                    self.messages.push(format!(
                        "Dimension {dim} of cell {index} on node {id} is corrupt"
                    ));
                }
                if let Some(parent) = parent {
                    let (parent_low, parent_high) = parent[dim];
                    if *low < parent_low || *high > parent_high {
                        self.messages.push(format!(
                            "Dimension {dim} of cell {index} on node {id} is corrupt relative to parent"
                        ));
                    }
                }
            }
            if depth > 0 {
                self.check_mapping(false, cell, id);
                self.check_node(cell, depth - 1, Some(&coords));
                self.non_leaf_cells += 1;
            } else {
                self.check_mapping(true, cell, id);
                self.leaf_cells += 1;
            }
        }
    }
}

/// Checks the shadow tables of `table`, returning a report or `None` when
/// everything is consistent.
fn check_rtree(
    pager: &mut Pager,
    table: &str,
    dims: usize,
    integer: bool,
) -> Result<Option<String>> {
    let node_root = shadow_root(pager, &format!("{table}_node"))?;
    let rowid_root = shadow_root(pager, &format!("{table}_rowid"))?;
    let parent_root = shadow_root(pager, &format!("{table}_parent"))?;
    let (Some(node_root), Some(rowid_root), Some(parent_root)) =
        (node_root, rowid_root, parent_root)
    else {
        return Ok(Some("Schema corrupt or not an rtree".to_owned()));
    };
    let nodes = read_nodes(pager, node_root)?;
    let mut rowid_map = BTreeMap::new();
    let mut cursor = TableCursor::new(pager, rowid_root)?;
    while let Some(row) = cursor.next_row() {
        let (rowid, payload) = row?;
        let values = record::parse(&payload)?;
        let node = values.get(1).map_or(0, to_i64);
        rowid_map.insert(rowid, node);
    }
    drop(cursor);
    let mut parent_map = BTreeMap::new();
    let mut cursor = TableCursor::new(pager, parent_root)?;
    while let Some(row) = cursor.next_row() {
        let (rowid, payload) = row?;
        let values = record::parse(&payload)?;
        let parent = values.get(1).map_or(0, to_i64);
        parent_map.insert(rowid, parent);
    }
    drop(cursor);
    let mut check = RtreeCheck {
        nodes,
        rowid_map,
        parent_map,
        dims,
        integer,
        messages: Vec::new(),
        leaf_cells: 0,
        non_leaf_cells: 0,
    };
    check.check_node(1, 0, None);
    if i64::try_from(check.rowid_map.len()).unwrap_or(i64::MAX) != check.leaf_cells {
        check.messages.push(format!(
            "Wrong number of entries in %_rowid table - expected {}, actual {}",
            check.leaf_cells,
            check.rowid_map.len()
        ));
    }
    if i64::try_from(check.parent_map.len()).unwrap_or(i64::MAX) != check.non_leaf_cells {
        check.messages.push(format!(
            "Wrong number of entries in %_parent table - expected {}, actual {}",
            check.non_leaf_cells,
            check.parent_map.len()
        ));
    }
    if check.messages.is_empty() {
        Ok(None)
    } else {
        Ok(Some(check.messages.join("\n")))
    }
}
