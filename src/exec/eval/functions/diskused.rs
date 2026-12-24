//! The `diskused(SCHEMA)` shell extension function.
//!
//! Mirrors SQLite's `ext/misc/diskused.c`: it collects the same facts from
//! `dbstat`, `pragma_database_list` and `sqlite_schema`, then formats the
//! storage-utilization report.

use std::fmt::Write as _;

use crate::{
    error::{Error, Result},
    storage::record::Value,
};

use super::SqlRunner;

fn text(value: &Value) -> String {
    match value {
        Value::Text(text) => text.clone(),
        Value::Integer(number) => number.to_string(),
        Value::Real(number) => number.to_string(),
        Value::Null => String::new(),
        Value::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn integer(value: &Value) -> i64 {
    match value {
        Value::Integer(number) => *number,
        Value::Real(number) => *number as i64,
        Value::Text(text) => text.trim().parse().unwrap_or(0),
        Value::Null | Value::Blob(_) => 0,
    }
}

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn scalar_int(runner: &mut dyn SqlRunner, sql: &str) -> std::result::Result<i64, String> {
    let result = runner.run_sql(sql).map_err(|error| error.to_string())?;
    Ok(result
        .rows
        .first()
        .and_then(|row| row.first())
        .map_or(0, integer))
}

/// One `dbstat` row, reduced to the columns the analysis reads.
struct Stat {
    name: String,
    path: String,
    pagetype: String,
    ncell: i64,
    payload: i64,
    unused: i64,
    mx_payload: i64,
}

/// One entry of the analysis table (`temp.space_used` in the reference
/// implementation).
#[derive(Clone)]
struct SpaceUsed {
    name: String,
    tblname: String,
    is_index: bool,
    is_without_rowid: bool,
    nentry: i64,
    leaf_entries: i64,
    depth: i64,
    payload: i64,
    ovfl_payload: i64,
    ovfl_cnt: i64,
    mx_payload: i64,
    int_pages: i64,
    leaf_pages: i64,
    ovfl_pages: i64,
    int_unused: i64,
    leaf_unused: i64,
    ovfl_unused: i64,
    int_entries: i64,
}

impl SpaceUsed {
    fn new(name: String, tblname: String, is_index: bool, is_without_rowid: bool) -> Self {
        Self {
            name,
            tblname,
            is_index,
            is_without_rowid,
            nentry: 0,
            leaf_entries: 0,
            depth: 0,
            payload: 0,
            ovfl_payload: 0,
            ovfl_cnt: 0,
            mx_payload: 0,
            int_pages: 0,
            leaf_pages: 0,
            ovfl_pages: 0,
            int_unused: 0,
            leaf_unused: 0,
            ovfl_unused: 0,
            int_entries: 0,
        }
    }

    fn total_pages(&self) -> i64 {
        self.int_pages + self.leaf_pages + self.ovfl_pages
    }
}

/// Everything read from a database before the report is written.
struct Facts {
    page_size: i64,
    page_count: i64,
    freelist: i64,
    auto_vacuum: i64,
    tables: i64,
    without_rowid_tables: i64,
    indexes: i64,
    implied: i64,
    space: Vec<SpaceUsed>,
}

impl Facts {
    #[allow(clippy::too_many_lines)]
    fn collect(runner: &mut dyn SqlRunner, schema: &str) -> std::result::Result<Self, String> {
        let page_size = scalar_int(runner, &format!("PRAGMA {}.page_size", ident(schema)))?;
        let page_count = scalar_int(runner, &format!("PRAGMA {}.page_count", ident(schema)))?;
        let freelist = scalar_int(runner, &format!("PRAGMA {}.freelist_count", ident(schema)))?;
        let auto_vacuum = scalar_int(runner, &format!("PRAGMA {}.auto_vacuum", ident(schema)))?;

        let table_list = runner
            .run_sql("PRAGMA table_list")
            .map_err(|error| error.to_string())?;
        let without_rowid: Vec<String> = table_list
            .rows
            .iter()
            .filter(|row| {
                row.first()
                    .is_some_and(|value| text(value).eq_ignore_ascii_case(schema))
                    && row.get(4).is_some_and(|value| integer(value) != 0)
            })
            .filter_map(|row| row.get(1).map(text))
            .collect();
        let without_rowid_tables = without_rowid.len() as i64;

        let schema_sql = format!(
            "SELECT type, name, tbl_name FROM {}.sqlite_schema",
            ident(schema)
        );
        let entries = runner
            .run_sql(&schema_sql)
            .map_err(|error| error.to_string())?;
        let entries: Vec<(String, String, String)> = entries
            .rows
            .iter()
            .filter_map(|row| Some((text(row.first()?), text(row.get(1)?), text(row.get(2)?))))
            .collect();
        let tables = entries
            .iter()
            .filter(|(kind, _, _)| kind == "table")
            .count() as i64
            + 1;
        let indexes = entries
            .iter()
            .filter(|(kind, _, _)| kind == "index")
            .count() as i64;
        let implied = entries
            .iter()
            .filter(|(kind, name, _)| kind == "index" && is_autoindex(name))
            .count() as i64;

        let dbstat_sql = if schema.eq_ignore_ascii_case("main") {
            "SELECT name, path, pagetype, ncell, payload, unused, mx_payload FROM dbstat".to_owned()
        } else {
            format!(
                "SELECT name, path, pagetype, ncell, payload, unused, mx_payload FROM dbstat('{}')",
                schema.replace('\'', "''")
            )
        };
        let stat_result = runner
            .run_sql(&dbstat_sql)
            .map_err(|error| error.to_string())?;
        let stat: Vec<Stat> = stat_result
            .rows
            .iter()
            .filter_map(|row| {
                Some(Stat {
                    name: text(row.first()?),
                    path: text(row.get(1)?),
                    pagetype: text(row.get(2)?),
                    ncell: integer(row.get(3)?),
                    payload: integer(row.get(4)?),
                    unused: integer(row.get(5)?),
                    mx_payload: integer(row.get(6)?),
                })
            })
            .collect();

        let mut objects = vec![(
            "sqlite_schema".to_owned(),
            "sqlite_schema".to_owned(),
            false,
            false,
        )];
        for (kind, name, tblname) in &entries {
            let is_index = kind == "index";
            let is_without_rowid = !is_index
                && without_rowid
                    .iter()
                    .any(|table| table.eq_ignore_ascii_case(name));
            objects.push((name.clone(), tblname.clone(), is_index, is_without_rowid));
        }
        let mut space = Vec::new();
        for (name, tblname, is_index, is_without_rowid) in objects {
            let mut row = SpaceUsed::new(name.clone(), tblname, is_index, is_without_rowid);
            let mut found = false;
            for stat in stat.iter().filter(|stat| stat.name == name) {
                found = true;
                accumulate(&mut row, stat);
            }
            if found {
                space.push(row);
            }
        }
        space.sort_by(|a, b| a.name.cmp(&b.name));

        Ok(Self {
            page_size,
            page_count,
            freelist,
            auto_vacuum,
            tables,
            without_rowid_tables,
            indexes,
            implied,
            space,
        })
    }
}

/// Adds one `dbstat` row to an analysis row.
fn accumulate(row: &mut SpaceUsed, stat: &Stat) {
    row.nentry += stat.ncell;
    if stat.pagetype == "leaf" {
        row.leaf_entries += stat.ncell;
    }
    if !stat.path.contains('+') {
        row.depth = row.depth.max((stat.path.len() as i64 + 3) / 4);
    }
    row.payload += stat.payload;
    if stat.pagetype == "overflow" {
        row.ovfl_payload += stat.payload;
    }
    if stat.path.ends_with("+000000") {
        row.ovfl_cnt += 1;
    }
    row.mx_payload = row.mx_payload.max(stat.mx_payload);
    match stat.pagetype.as_str() {
        "internal" => {
            row.int_pages += 1;
            row.int_unused += stat.unused;
            row.int_entries += stat.ncell;
        }
        "leaf" => {
            row.leaf_pages += 1;
            row.leaf_unused += stat.unused;
        }
        "overflow" => {
            row.ovfl_pages += 1;
            row.ovfl_unused += stat.unused;
        }
        _ => {}
    }
}

fn is_autoindex(name: &str) -> bool {
    name.len() >= 16 && name[..16].eq_ignore_ascii_case("sqlite_autoindex_")
}

/// Groups page totals by table (with indexes) or by object, ordered by
/// descending page count and then by name.
fn page_counts(space: &[SpaceUsed], by_table: bool) -> Vec<(String, i64)> {
    let mut counts: Vec<(String, i64)> = Vec::new();
    for row in space {
        let name = if by_table { &row.tblname } else { &row.name };
        let upper = name.to_ascii_uppercase();
        match counts.iter_mut().find(|(key, _)| *key == upper) {
            Some((_, pages)) => *pages += row.total_pages(),
            None => counts.push((upper, row.total_pages())),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts
}

/// Groups the analysis rows by table name, ordered by upper-cased name,
/// returning `(upper name, name, number of indexes)`.
fn table_groups(space: &[SpaceUsed]) -> Vec<(String, String, i64)> {
    let mut groups: Vec<(String, String, i64)> = Vec::new();
    for row in space {
        let upper = row.tblname.to_ascii_uppercase();
        match groups.iter_mut().find(|(key, _, _)| *key == upper) {
            Some((_, _, indexes)) => *indexes += i64::from(row.is_index),
            None => groups.push((upper, row.tblname.clone(), i64::from(row.is_index))),
        }
    }
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    groups
}

/// Selects the rows a subreport covers.
#[derive(Clone, Copy)]
enum Filter<'a> {
    All,
    NotIndex,
    Index,
    WithoutRowid,
    RowidTables,
    Name(&'a str),
    TblName(&'a str),
    TblIndex(&'a str),
}

impl Filter<'_> {
    fn matches(self, row: &SpaceUsed) -> bool {
        match self {
            Self::All => true,
            Self::NotIndex => !row.is_index,
            Self::Index => row.is_index,
            Self::WithoutRowid => row.is_without_rowid,
            Self::RowidTables => !row.is_without_rowid && !row.is_index,
            Self::Name(name) => row.name == name,
            Self::TblName(table) => row.tblname == table,
            Self::TblIndex(table) => row.tblname == table && row.is_index,
        }
    }
}

/// The aggregates a subreport prints.
#[derive(Default)]
struct Totals {
    nentry: i64,
    payload: i64,
    ovfl_payload: i64,
    mx_payload: i64,
    ovfl_cnt: i64,
    leaf_pages: i64,
    int_pages: i64,
    ovfl_pages: i64,
    leaf_unused: i64,
    int_unused: i64,
    ovfl_unused: i64,
    depth: i64,
    count: i64,
    int_cell: i64,
}

impl Totals {
    fn collect(rows: &[SpaceUsed], filter: Filter) -> Self {
        let mut totals = Self::default();
        for row in rows.iter().filter(|row| filter.matches(row)) {
            totals.count += 1;
            totals.nentry += if row.is_without_rowid || row.is_index {
                row.nentry
            } else {
                row.leaf_entries
            };
            totals.payload += row.payload;
            totals.ovfl_payload += row.ovfl_payload;
            totals.mx_payload = totals.mx_payload.max(row.mx_payload);
            totals.ovfl_cnt += row.ovfl_cnt;
            totals.leaf_pages += row.leaf_pages;
            totals.int_pages += row.int_pages;
            totals.ovfl_pages += row.ovfl_pages;
            totals.leaf_unused += row.leaf_unused;
            totals.int_unused += row.int_unused;
            totals.ovfl_unused += row.ovfl_unused;
            totals.depth = totals.depth.max(row.depth);
            totals.int_cell += row.int_entries;
        }
        totals
    }
}

/// The report writer, mirroring the reference formatting helpers.
struct Report<'a> {
    out: String,
    rows: &'a [SpaceUsed],
    page_size: i64,
    page_count: i64,
}

impl<'a> Report<'a> {
    fn new(rows: &'a [SpaceUsed], page_size: i64, page_count: i64) -> Self {
        Self {
            out: String::new(),
            rows,
            page_size,
            page_count,
        }
    }

    /// A C-style comment banner.
    fn title(&mut self, text: &str) {
        if self.out.is_empty() {
            self.out.push('/');
        } else {
            self.out.push_str("\n*");
        }
        self.out.push_str("** ");
        self.out.push_str(text);
        if text.len() >= 75 {
            self.out.push_str("\n\n");
        } else {
            self.out.push(' ');
            self.out.extend(std::iter::repeat_n('*', 74 - text.len()));
            self.out.push_str("\n\n");
        }
    }

    /// A description padded with dots to 50 columns, then a value.
    fn line(&mut self, description: &str, value: &str) {
        let len = description.len();
        if len >= 50 {
            self.out.push_str(description);
            self.out.push(' ');
        } else {
            self.out.push_str(description);
            self.out.extend(std::iter::repeat_n('.', 50 - len));
            self.out.push(' ');
        }
        self.out.push_str(value);
    }

    /// A percentage with two or three significant digits.
    fn percent(&mut self, numerator: i64, denominator: i64) {
        let value = if numerator == 0 {
            0.0
        } else if denominator == 0 {
            self.out.push('\n');
            return;
        } else {
            numerator as f64 * 100.0 / denominator as f64
        };
        let number = if value > 0.0 && value < 0.0001 {
            "<0.0001".to_owned()
        } else if value >= 10.0 {
            format_g(value, 3)
        } else {
            format_g(value, 2)
        };
        let (leading, has_point) = match number.find('.') {
            Some(point) => (point, true),
            None => (number.len(), false),
        };
        if leading < 3 {
            self.out.extend(std::iter::repeat_n(' ', 3 - leading));
        }
        self.out.push_str(&number);
        if !has_point {
            self.out.push_str(".0");
        }
        self.out.push_str("%\n");
    }

    /// The summary lines at the top of the report.
    fn header(&mut self, facts: &Facts) {
        self.title("Database storage utilization report");
        self.line("Page size in bytes", &format!("{}\n", facts.page_size));
        self.line("Pages in the database", &format!("{}\n", facts.page_count));
        let page_in_use: i64 = self.rows.iter().map(SpaceUsed::total_pages).sum();
        self.line("Pages that store data", &left_int(page_in_use));
        self.percent(page_in_use, facts.page_count);
        self.line("Pages on the freelist", &left_int(facts.freelist));
        self.percent(facts.freelist, facts.page_count);
        let auto_vacuum_pages = if facts.auto_vacuum == 0 {
            0
        } else {
            let pointers_per_page = facts.page_size as f64 / 5.0;
            let overhead = (facts.page_count as f64 - 1.0) / (pointers_per_page + 1.0);
            overhead.ceil() as i64
        };
        self.line(
            "Pages of auto-vacuum overhead",
            &left_int(auto_vacuum_pages),
        );
        self.percent(auto_vacuum_pages, facts.page_count);
        self.line("Number of tables", &format!("{}\n", facts.tables));
        if facts.without_rowid_tables > 0 {
            self.line(
                "Number of WITHOUT ROWID tables",
                &format!("{}\n", facts.without_rowid_tables),
            );
            self.line(
                "Number of rowid tables",
                &format!("{}\n", facts.tables - facts.without_rowid_tables),
            );
        }
        self.line("Number of indexes", &format!("{}\n", facts.indexes));
        self.line(
            "Number of defined indexes",
            &format!("{}\n", facts.indexes - facts.implied),
        );
        self.line("Number of implied indexes", &format!("{}\n", facts.implied));
        self.line(
            "Size of the database in bytes",
            &format!("{}\n", facts.page_size * facts.page_count),
        );
        let payload: i64 = self
            .rows
            .iter()
            .filter(|row| !row.is_index && !row.name.eq_ignore_ascii_case("sqlite_schema"))
            .map(|row| row.payload)
            .sum();
        self.line("Bytes of payload", &left_int(payload));
        self.percent(payload, facts.page_size * facts.page_count);
    }

    /// The two page-count summaries.
    fn page_count_sections(&mut self, facts: &Facts) {
        self.title("Page counts for all tables with their indexes");
        for (name, pages) in page_counts(self.rows, true) {
            self.line(&name, &left_int(pages));
            self.percent(pages, facts.page_count);
        }
        self.title("Page counts for all tables and indexes separately");
        for (name, pages) in page_counts(self.rows, false) {
            self.line(&name, &left_int(pages));
            self.percent(pages, facts.page_count);
        }
    }

    /// The whole-database subreports.
    fn object_sections(&mut self, facts: &Facts) {
        let page_size = facts.page_size;
        let page_count = facts.page_count;
        self.subreport("All tables and indexes", Filter::All, page_size, page_count);
        self.subreport("All tables", Filter::NotIndex, page_size, page_count);
        if facts.without_rowid_tables > 0 {
            self.subreport(
                "All WITHOUT ROWID tables",
                Filter::WithoutRowid,
                page_size,
                page_count,
            );
            self.subreport(
                "All rowid tables",
                Filter::RowidTables,
                page_size,
                page_count,
            );
        }
        self.subreport("All indexes", Filter::Index, page_size, page_count);
    }

    /// The per-table and per-index subreports.
    fn table_sections(&mut self) {
        for (upper, table, sub_indexes) in table_groups(self.rows) {
            if sub_indexes == 0 {
                let (page_size, page_count) = (self.page_size, self.page_count);
                self.subreport(
                    &format!("Table {upper}"),
                    Filter::Name(&table),
                    page_size,
                    page_count,
                );
                continue;
            }
            self.table_and_index_sections(&upper, &table, sub_indexes);
        }
    }

    fn table_and_index_sections(&mut self, upper: &str, table: &str, sub_indexes: i64) {
        let (page_size, page_count) = (self.page_size, self.page_count);
        self.subreport(
            &format!("Table {upper} and all its indexes"),
            Filter::TblName(table),
            page_size,
            page_count,
        );
        self.subreport(
            &format!("Table {upper} w/o any indexes"),
            Filter::Name(table),
            page_size,
            page_count,
        );
        if sub_indexes > 1 {
            self.subreport(
                &format!("All indexes of table {upper}"),
                Filter::TblIndex(table),
                page_size,
                page_count,
            );
        }
        for row in self
            .rows
            .iter()
            .filter(|row| row.is_index && row.tblname == table)
        {
            self.subreport(
                &format!("Index {}", row.name.to_ascii_uppercase()),
                Filter::Name(&row.name),
                page_size,
                page_count,
            );
        }
    }

    /// One section of per-object statistics.
    fn subreport(&mut self, title: &str, filter: Filter, page_size: i64, page_count: i64) {
        let totals = Totals::collect(self.rows, filter);
        self.title(title);
        self.subreport_lines(&totals, page_size, page_count);
    }

    fn subreport_lines(&mut self, totals: &Totals, page_size: i64, page_count: i64) {
        let total_pages = totals.leaf_pages + totals.int_pages + totals.ovfl_pages;
        let storage = total_pages * page_size;
        let total_unused = totals.leaf_unused + totals.int_unused + totals.ovfl_unused;
        let metadata = storage - totals.payload - total_unused;
        let percentage = if page_count == 0 {
            0.0
        } else {
            total_pages as f64 * 100.0 / page_count as f64
        };
        self.line(
            "Percentage of total database",
            &format!("{}%\n", format_g(percentage, 3)),
        );
        self.line("Number of entries", &format!("{}\n", totals.nentry));
        self.line("Bytes of storage consumed", &format!("{storage}\n"));
        self.line("Bytes of payload", &left_int(totals.payload));
        self.percent(totals.payload, storage);
        if totals.ovfl_cnt > 0 {
            self.line(
                "Bytes of payload in overflow",
                &left_int(totals.ovfl_payload),
            );
            self.percent(totals.ovfl_payload, totals.payload);
        }
        self.line("Bytes of metadata", &left_int(metadata));
        self.percent(metadata, storage);
        if totals.count == 1 {
            self.line("B-tree depth", &format!("{}\n", totals.depth));
            if totals.int_cell > 1 {
                let fanout = (totals.int_cell + totals.int_pages) as f64 / totals.int_pages as f64;
                self.line("Average fanout", &format!("{}\n", format_f1(fanout)));
            }
        }
        if totals.nentry > 0 {
            let entries = totals.nentry as f64;
            self.line(
                "Average payload per entry",
                &format!("{}\n", format_f1(totals.payload as f64 / entries)),
            );
            self.line(
                "Average unused bytes per entry",
                &format!("{}\n", format_f1(total_unused as f64 / entries)),
            );
            self.line(
                "Average metadata per entry",
                &format!("{}\n", format_f1(metadata as f64 / entries)),
            );
        }
        self.line(
            "Maximum single-entry payload",
            &format!("{}\n", totals.mx_payload),
        );
        if totals.nentry > 0 {
            self.line("Entries that use overflow", &left_int(totals.ovfl_cnt));
            self.percent(totals.ovfl_cnt, totals.nentry);
        }
        if totals.int_pages > 0 {
            self.line("Index pages used", &format!("{}\n", totals.int_pages));
        }
        self.line("Primary pages used", &format!("{}\n", totals.leaf_pages));
        if totals.ovfl_cnt != 0 {
            self.line("Overflow pages used", &format!("{}\n", totals.ovfl_pages));
        }
        self.line("Total pages used", &format!("{total_pages}\n"));
        if totals.int_pages > 0 {
            self.line(
                "Unused bytes on index pages",
                &format!("{}\n", totals.int_unused),
            );
        }
        self.line(
            "Unused bytes on primary pages",
            &format!("{}\n", totals.leaf_unused),
        );
        if totals.ovfl_cnt != 0 {
            self.line(
                "Unused bytes on overflow pages",
                &format!("{}\n", totals.ovfl_unused),
            );
        }
        self.line("Unused bytes on all pages", &left_int(total_unused));
        self.percent(total_unused, storage);
    }

    /// The trailing section that recreates the analysis table as SQL.
    fn raw_data(&mut self) {
        self.title("Raw data used to generate this report");
        self.out.push_str(
            "The following SQL will create a table named \"space_used\" which\n\
             contains most of the information used to generate the report above.\n",
        );
        self.out = self.out.replace("*/", "+/");
        self.out.push_str(RAW_PREAMBLE);
        for (index, row) in self.rows.iter().enumerate() {
            if index > 0 {
                self.out.push_str(",\n");
            }
            let _ = write!(
                self.out,
                " ({},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{})",
                quote(&row.name),
                quote(&row.tblname),
                i64::from(row.is_index),
                i64::from(row.is_without_rowid),
                row.nentry,
                row.leaf_entries,
                row.depth,
                row.payload,
                row.ovfl_payload,
                row.ovfl_cnt,
                row.mx_payload,
                row.int_pages,
                row.leaf_pages,
                row.ovfl_pages,
                row.int_unused,
                row.leaf_unused,
                row.ovfl_unused,
                row.int_entries,
            );
        }
        self.out.push_str(";\nCOMMIT;");
    }
}

/// The SQL that recreates the analysis table, up to its `VALUES` rows.
const RAW_PREAMBLE: &str = "*/\n\
     BEGIN;\n\
     CREATE TABLE space_used(\n\
     \x20  name text,                -- A table or index\n\
     \x20  tblname text,             -- Table that owns name\n\
     \x20  is_index boolean,         -- TRUE if it is an index\n\
     \x20  is_without_rowid boolean, -- TRUE if WITHOUT ROWID table\n\
     \x20  nentry int,               -- Number of entries in the BTree\n\
     \x20  leaf_entries int,         -- Number of leaf entries\n\
     \x20  depth int,                -- Depth of the b-tree\n\
     \x20  payload int,              -- Total data in this table/index\n\
     \x20  ovfl_payload int,         -- Total data on overflow pages\n\
     \x20  ovfl_cnt int,             -- Entries that use overflow\n\
     \x20  mx_payload int,           -- Maximum payload size\n\
     \x20  int_pages int,            -- Interior pages used\n\
     \x20  leaf_pages int,           -- Leaf pages used\n\
     \x20  ovfl_pages int,           -- Overflow pages used\n\
     \x20  int_unused int,           -- Unused bytes on interior pages\n\
     \x20  leaf_unused int,          -- Unused bytes on primary pages\n\
     \x20  ovfl_unused int,          -- Unused bytes on overflow pages\n\
     \x20  int_entries int           -- B-tree entries on internal pages\n\
     );\n\
     INSERT INTO space_used VALUES\n";

/// A left-justified integer in an 11-column field, followed by a space, as
/// the reference's `%-11lld ` format produces.
fn left_int(value: i64) -> String {
    format!("{value:<11} ")
}

/// C's `%g`: `precision` significant digits, switching to exponent form
/// outside the range C uses, with trailing zeros removed.
fn format_g(value: f64, precision: usize) -> String {
    let precision = precision.max(1);
    if value == 0.0 {
        return "0".to_owned();
    }
    let scientific = format!("{:.*e}", precision - 1, value);
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("scientific notation has an exponent");
    let exponent: i32 = exponent.parse().expect("a numeric exponent");
    if exponent >= -4 && exponent < precision as i32 {
        let decimals = (precision as i32 - 1 - exponent).max(0) as usize;
        trim_zeros(format!("{value:.decimals$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!(
            "{}e{sign}{:02}",
            trim_zeros(mantissa.to_owned()),
            exponent.unsigned_abs()
        )
    }
}

/// Removes trailing fractional zeros (and a bare decimal point).
fn trim_zeros(mut number: String) -> String {
    if number.contains('.') {
        while number.ends_with('0') {
            number.pop();
        }
        if number.ends_with('.') {
            number.pop();
        }
    }
    number
}

/// One decimal place with C's `printf` rounding: ties round away from zero,
/// where Rust's own formatting rounds them to even.
fn format_f1(value: f64) -> String {
    let scaled = value * 10.0;
    let floor = scaled.floor();
    let rounded = if scaled - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    };
    let rounded = rounded as i64;
    format!("{}.{}", rounded / 10, (rounded % 10).abs())
}

/// SQLite's `quote()` for a text value.
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `diskused(SCHEMA)`.
pub(super) fn diskused(name: &str, args: &[Value], runner: &mut dyn SqlRunner) -> Result<Value> {
    if args.len() != 1 {
        return Err(Error::Function(name.to_owned()));
    }
    let schema = if args[0].is_null() {
        "main".to_owned()
    } else {
        let text = args[0].to_cli_string();
        text.split('\0').next().unwrap_or("").to_owned()
    };
    if schema.eq_ignore_ascii_case("temp") {
        return Ok(Value::Text("cannot analyze \"temp\"".to_owned()));
    }
    let databases = runner.run_sql("PRAGMA database_list")?;
    let exists = databases.rows.iter().any(|row| {
        row.get(1)
            .is_some_and(|value| text(value).eq_ignore_ascii_case(&schema))
    });
    if !exists {
        return Ok(Value::Text("no such database".to_owned()));
    }
    let facts = Facts::collect(runner, &schema).map_err(Error::Message)?;
    if facts.page_count <= 1 {
        return Ok(Value::Text("empty database".to_owned()));
    }
    let mut report = Report::new(&facts.space, facts.page_size, facts.page_count);
    report.header(&facts);
    report.page_count_sections(&facts);
    report.object_sections(&facts);
    report.table_sections();
    report.raw_data();
    Ok(Value::Text(report.out))
}
