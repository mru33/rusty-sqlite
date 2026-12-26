//! Scalar function registry.
//!
//! Every function `eval` can dispatch is listed in [`REGISTRY`] with its arity,
//! handler and flags. Handlers live next to their subject in the submodules:
//! [`string`], [`math`], [`misc`], [`date`] and [`json`].
//!
//! [`MISSING_ORACLE_CORE_FUNCTIONS`] is the single machine-readable list of
//! functions the pinned oracle exposes but this engine does not implement yet.
//! The parity script reads it; [`ORACLE_CORE_FUNCTIONS`] is the full oracle
//! list the unit tests use to keep the two in sync.

use crate::{
    error::{Error, Result},
    exec::eval::SubqueryHooks,
    exec::executor::QueryResult,
    storage::record::Value,
};

pub mod date;
pub mod decimal;
pub mod diskused;
pub mod fileio;
pub mod fts;
pub mod geopoly;
pub mod json;
pub mod jsonb;
pub mod math;
pub mod misc;
pub mod regexp;
pub mod rtree;
pub mod shell;
pub mod string;
pub mod zipfile;

/// A scalar function implementation.
///
/// The name is passed through so a handler shared by several names (for
/// example `lower`/`upper`) can tell them apart and still report the caller's
/// spelling in an error.
pub type Handler = fn(name: &str, args: &[Value]) -> Result<Value>;

/// Access to the connection for functions that evaluate SQL themselves.
pub trait SqlRunner {
    /// Runs one SQL statement against the connection.
    fn run_sql(&mut self, sql: &str) -> Result<QueryResult>;
    /// The database file backing the connection, if it has one.
    fn database_filename(&self) -> Option<String>;
}

impl<T: SubqueryHooks> SqlRunner for T {
    fn run_sql(&mut self, sql: &str) -> Result<QueryResult> {
        SubqueryHooks::run_sql(self, sql)
    }
    fn database_filename(&self) -> Option<String> {
        SubqueryHooks::database_filename(self)
    }
}

/// A scalar function that may run SQL on the connection.
pub type ContextHandler =
    fn(name: &str, args: &[Value], runner: &mut dyn SqlRunner) -> Result<Value>;

/// Stands in for the connection where no SQL execution is possible.
struct NoSqlRunner;

impl SqlRunner for NoSqlRunner {
    fn run_sql(&mut self, _sql: &str) -> Result<QueryResult> {
        Err(Error::Unsupported("SQL inside a function"))
    }
    fn database_filename(&self) -> Option<String> {
        None
    }
}

/// One registry entry.
#[derive(Debug, Clone, Copy)]
pub struct FunctionDef {
    /// Function name, lower case.
    pub name: &'static str,
    /// Minimum number of arguments.
    pub min_args: i32,
    /// Maximum number of arguments; `-1` means unlimited.
    pub max_args: i32,
    /// Scalar implementation, or `None` for functions the engine handles
    /// elsewhere (aggregates and window functions).
    pub handler: Option<Handler>,
    /// Whether the result depends only on the arguments.
    pub deterministic: bool,
    /// Whether the function is an aggregate.
    ///
    /// `min` and `max` are aggregates with zero or one argument and scalar
    /// functions with two or more; see `eval::is_aggregate`.
    pub aggregate: bool,
    /// Implementation for a scalar that needs the connection.
    pub context_handler: Option<ContextHandler>,
}

const fn scalar(name: &'static str, min_args: i32, max_args: i32, handler: Handler) -> FunctionDef {
    FunctionDef {
        name,
        min_args,
        max_args,
        handler: Some(handler),
        deterministic: true,
        aggregate: false,
        context_handler: None,
    }
}

const fn context_scalar(
    name: &'static str,
    min_args: i32,
    max_args: i32,
    handler: ContextHandler,
) -> FunctionDef {
    FunctionDef {
        name,
        min_args,
        max_args,
        handler: None,
        deterministic: true,
        aggregate: false,
        context_handler: Some(handler),
    }
}

const fn volatile_scalar(
    name: &'static str,
    min_args: i32,
    max_args: i32,
    handler: Handler,
) -> FunctionDef {
    FunctionDef {
        name,
        min_args,
        max_args,
        handler: Some(handler),
        deterministic: false,
        aggregate: false,
        context_handler: None,
    }
}

const fn aggregate(name: &'static str, min_args: i32, max_args: i32) -> FunctionDef {
    FunctionDef {
        name,
        min_args,
        max_args,
        handler: None,
        deterministic: true,
        aggregate: true,
        context_handler: None,
    }
}

const fn window(name: &'static str, min_args: i32, max_args: i32) -> FunctionDef {
    FunctionDef {
        name,
        min_args,
        max_args,
        handler: None,
        deterministic: true,
        aggregate: false,
        context_handler: None,
    }
}

/// Every function the engine knows about.
///
/// Scalar entries have a handler; aggregate and window entries have `None`
/// because the executor drives those. Names are unique and looked up
/// case-insensitively.
pub const REGISTRY: &[FunctionDef] = &[
    // string
    scalar("length", 1, 1, string::length),
    scalar("lower", 1, 1, string::case),
    scalar("upper", 1, 1, string::case),
    scalar("substr", 2, 3, string::substr),
    scalar("substring", 2, 3, string::substr),
    scalar("trim", 1, 2, string::trim),
    scalar("ltrim", 1, 2, string::trim),
    scalar("rtrim", 1, 2, string::trim),
    scalar("replace", 3, 3, string::replace),
    scalar("instr", 2, 2, string::instr),
    scalar("concat", 1, -1, string::concat),
    scalar("concat_ws", 2, -1, string::concat_ws),
    scalar("char", 0, -1, string::char_fn),
    scalar("unicode", 1, 1, string::unicode),
    scalar("octet_length", 1, 1, string::octet_length),
    scalar("unistr", 1, 1, string::unistr),
    scalar("unistr_quote", 1, 1, string::unistr_quote),
    scalar("unhex", 1, 2, string::unhex),
    scalar("glob", 2, 2, string::glob),
    scalar("like", 2, 3, string::like_fn),
    scalar("printf", 0, -1, string::printf),
    scalar("format", 0, -1, string::printf),
    // math
    scalar("abs", 1, 1, math::abs),
    scalar("round", 1, 2, math::round),
    scalar("ceil", 1, 1, math::ceil),
    scalar("ceiling", 1, 1, math::ceil),
    scalar("floor", 1, 1, math::floor),
    scalar("trunc", 1, 1, math::trunc),
    scalar("sqrt", 1, 1, math::sqrt),
    scalar("exp", 1, 1, math::exp),
    scalar("ln", 1, 1, math::ln),
    scalar("log", 1, 2, math::log),
    scalar("log10", 1, 1, math::log10),
    scalar("log2", 1, 1, math::log2),
    scalar("pow", 2, 2, math::pow),
    scalar("power", 2, 2, math::pow),
    scalar("mod", 2, 2, math::modulo),
    scalar("degrees", 1, 1, math::degrees),
    scalar("radians", 1, 1, math::radians),
    scalar("pi", 0, 0, math::pi),
    scalar("sin", 1, 1, math::sin),
    scalar("cos", 1, 1, math::cos),
    scalar("tan", 1, 1, math::tan),
    scalar("asin", 1, 1, math::asin),
    scalar("acos", 1, 1, math::acos),
    scalar("atan", 1, 1, math::atan),
    scalar("atan2", 2, 2, math::atan2),
    scalar("sinh", 1, 1, math::sinh),
    scalar("cosh", 1, 1, math::cosh),
    scalar("tanh", 1, 1, math::tanh),
    scalar("asinh", 1, 1, math::asinh),
    scalar("acosh", 1, 1, math::acosh),
    scalar("atanh", 1, 1, math::atanh),
    // misc
    scalar("coalesce", 2, -1, misc::coalesce),
    scalar("ifnull", 2, 2, misc::coalesce),
    scalar("nullif", 2, 2, misc::nullif),
    scalar("typeof", 1, 1, misc::type_of),
    FunctionDef {
        name: "min",
        min_args: 2,
        max_args: -1,
        handler: Some(misc::minmax),
        deterministic: true,
        aggregate: true,
        context_handler: None,
    },
    FunctionDef {
        name: "max",
        min_args: 2,
        max_args: -1,
        handler: Some(misc::minmax),
        deterministic: true,
        aggregate: true,
        context_handler: None,
    },
    scalar("quote", 1, 1, misc::quote),
    scalar("hex", 1, 1, misc::hex),
    scalar("iif", 2, -1, misc::iif),
    scalar("if", 2, -1, misc::iif),
    scalar("sign", 1, 1, misc::sign),
    scalar("zeroblob", 1, 1, shell::zeroblob),
    volatile_scalar("random", 0, 0, shell::random),
    volatile_scalar("randomblob", 1, 1, shell::randomblob),
    scalar("likelihood", 2, 2, misc::likelihood),
    scalar("likely", 1, 1, misc::likely),
    scalar("unlikely", 1, 1, misc::unlikely),
    scalar("sqlite_version", 0, 0, misc::sqlite_version),
    scalar("sqlite_source_id", 0, 0, misc::sqlite_source_id),
    scalar(
        "sqlite_compileoption_used",
        1,
        1,
        misc::sqlite_compileoption_used,
    ),
    scalar(
        "sqlite_compileoption_get",
        1,
        1,
        misc::sqlite_compileoption_get,
    ),
    scalar("sqlite_log", 2, 2, misc::sqlite_log),
    scalar("sqlite_offset", 1, 1, misc::sqlite_offset),
    scalar("unknown", 1, 1, misc::unknown),
    scalar("subtype", 1, 1, misc::subtype),
    scalar("load_extension", 1, 2, misc::load_extension),
    volatile_scalar("changes", 0, 0, misc::changes),
    volatile_scalar("total_changes", 0, 0, misc::total_changes),
    volatile_scalar("last_insert_rowid", 0, 0, misc::last_insert_rowid),
    // json
    scalar("json", 1, 1, json::json),
    scalar("json_valid", 1, 2, json::json_valid),
    scalar("json_type", 1, 2, json::json_type),
    scalar("json_extract", 1, -1, json::json_extract),
    scalar("json_quote", 1, 1, json::json_quote),
    scalar("json_array", 0, -1, json::json_array),
    scalar("json_object", 0, -1, json::json_object),
    scalar("json_array_length", 1, 2, json::json_array_length),
    scalar("json_patch", 2, 2, json::json_patch),
    scalar("json_pretty", 1, 2, json::json_pretty),
    scalar("json_error_position", 1, 1, json::json_error_position),
    scalar("json_remove", 1, -1, json::json_remove),
    scalar("json_array_insert", 3, 3, json::json_array_insert),
    scalar("json_set", 1, -1, json::json_edit),
    scalar("json_insert", 1, -1, json::json_edit),
    scalar("json_replace", 1, -1, json::json_edit),
    scalar("jsonb", 1, 1, jsonb::jsonb),
    scalar("jsonb_array", 0, -1, jsonb::jsonb_array),
    scalar("jsonb_object", 0, -1, jsonb::jsonb_object),
    scalar("jsonb_extract", 1, -1, jsonb::jsonb_extract),
    scalar("jsonb_set", 1, -1, jsonb::jsonb_edit),
    scalar("jsonb_insert", 1, -1, jsonb::jsonb_edit),
    scalar("jsonb_replace", 1, -1, jsonb::jsonb_edit),
    scalar("jsonb_remove", 1, -1, jsonb::jsonb_remove),
    scalar("jsonb_patch", 2, 2, jsonb::jsonb_patch),
    scalar("jsonb_array_insert", 3, 3, jsonb::jsonb_array_insert),
    // geopoly
    scalar("geopoly_area", 1, 1, geopoly::area),
    scalar("geopoly_blob", 1, 1, geopoly::blob),
    scalar("geopoly_json", 1, 1, geopoly::json),
    scalar("geopoly_svg", 1, -1, geopoly::svg),
    scalar("geopoly_within", 2, 2, geopoly::within),
    scalar("geopoly_contains_point", 3, 3, geopoly::contains_point),
    scalar("geopoly_overlap", 2, 2, geopoly::overlap),
    scalar("geopoly_bbox", 1, 1, geopoly::bbox),
    scalar("geopoly_xform", 7, 7, geopoly::xform),
    scalar("geopoly_regular", 4, 4, geopoly::regular),
    scalar("geopoly_ccw", 1, 1, geopoly::ccw),
    scalar("geopoly_debug", 1, 1, geopoly::debug),
    scalar("match", 2, 2, geopoly::match_fn),
    scalar("rtreecheck", 1, 2, geopoly::rtreecheck_unavailable),
    scalar("rtreedepth", 1, 1, rtree::rtreedepth),
    scalar("rtreenode", 2, 2, rtree::rtreenode),
    // date/time
    scalar("date", 0, -1, date::call),
    scalar("time", 0, -1, date::call),
    scalar("datetime", 0, -1, date::call),
    scalar("julianday", 0, -1, date::call),
    scalar("unixepoch", 0, -1, date::call),
    scalar("strftime", 0, -1, date::call),
    scalar("timediff", 2, 2, date::call),
    volatile_scalar("current_date", 0, -1, date::call),
    volatile_scalar("current_time", 0, -1, date::call),
    volatile_scalar("current_timestamp", 0, -1, date::call),
    // shell-extension functions
    scalar("->", 2, 2, shell::json_arrow),
    scalar("->>", 2, 2, shell::json_arrow),
    scalar("base64", 1, 1, shell::base64),
    scalar("base85", 1, 1, shell::base85),
    scalar("is_base85", 1, 1, shell::is_base85),
    scalar("sha1", 1, 1, shell::sha1),
    scalar("sha1b", 1, 1, shell::sha1b),
    scalar("sha3", 1, 2, shell::sha3),
    scalar("ieee754", 1, 2, shell::ieee754),
    scalar("ieee754_mantissa", 1, 1, shell::ieee754),
    scalar("ieee754_exponent", 1, 1, shell::ieee754),
    scalar("ieee754_to_blob", 1, 1, shell::ieee754_to_blob),
    scalar("ieee754_from_blob", 1, 1, shell::ieee754_from_blob),
    scalar("ieee754_to_int", 1, 1, shell::ieee754_to_int),
    scalar("ieee754_from_int", 1, 1, shell::ieee754_from_int),
    scalar("ieee754_inc", 2, 2, shell::ieee754_inc),
    scalar("decimal", 1, 2, decimal::decimal_fn),
    scalar("decimal_exp", 1, 2, decimal::decimal_fn),
    scalar("decimal_cmp", 2, 2, decimal::decimal_cmp),
    scalar("decimal_add", 2, 2, decimal::decimal_add_sub),
    scalar("decimal_sub", 2, 2, decimal::decimal_add_sub),
    scalar("decimal_mul", 2, 2, decimal::decimal_mul),
    scalar("decimal_pow2", 1, 1, decimal::decimal_pow2),
    scalar("dtostr", 1, 2, shell::dtostr),
    scalar("strtod", 1, 1, shell::strtod),
    scalar("strdup", 1, 1, shell::strdup),
    scalar("lsmode", 1, 1, shell::lsmode),
    scalar("dualrep", 1, 1, shell::dualrep),
    scalar("optimize", 1, 1, shell::optimize_fn),
    scalar("expire", 1, 2, shell::expire),
    scalar("usleep", 1, 1, shell::usleep),
    scalar("capable", 1, 1, shell::capable),
    context_scalar("shell_add_schema", 3, 3, shell::shell_add_schema),
    context_scalar("shell_module_schema", 1, 1, shell::shell_module_schema),
    scalar("shell_putsnl", 1, 1, shell::shell_putsnl),
    scalar("shell_format_schema", 2, 2, shell::shell_format_schema),
    scalar("shell_complete_sql", 1, 2, shell::shell_complete_sql),
    scalar("shell_temp_filename", 1, 1, shell::shell_temp_filename),
    scalar("stmtrand", 0, 1, shell::stmtrand),
    scalar("edit", 1, 2, shell::edit),
    scalar("regexp", 2, 2, regexp::regexp),
    scalar("regexpi", 2, 2, regexp::regexp),
    context_scalar("sha3_query", 1, 2, shell::sha3_query),
    context_scalar("sha1_query", 1, 1, shell::sha1_query),
    context_scalar("shell_prompt_test", 1, -1, shell::shell_prompt_test),
    context_scalar("tryeval", 0, -1, shell::tryeval),
    context_scalar("diskused", 1, 1, diskused::diskused),
    scalar("zipfile_cds", 0, -1, zipfile::zipfile_cds),
    scalar("sqlar_compress", 1, 1, zipfile::sqlar_compress),
    scalar("sqlar_uncompress", 2, 2, zipfile::sqlar_uncompress),
    scalar("readfile", 1, 1, fileio::readfile),
    scalar("writefile", 0, -1, fileio::writefile),
    scalar("realpath", 1, 1, fileio::realpath),
    // FTS auxiliary / helper functions (names must be present for pragma_function_list)
    scalar("bm25", 0, -1, fts::fts_aux_context_error),
    scalar("fts3_tokenizer", 1, 2, fts::fts3_tokenizer),
    scalar("fts5", 1, 1, fts::fts_aux_context_error),
    scalar("fts5_get_locale", 0, -1, fts::fts_aux_context_error),
    scalar("fts5_insttoken", 1, 1, fts::fts_aux_context_error),
    scalar("fts5_locale", 2, 2, fts::fts_aux_context_error),
    scalar("fts5_source_id", 0, 0, fts::fts_aux_context_error),
    scalar("highlight", 0, -1, fts::fts_aux_context_error),
    scalar("matchinfo", 1, 2, fts::fts_aux_context_error),
    scalar("offsets", 1, 1, fts::fts_aux_context_error),
    scalar("snippet", 0, -1, fts::fts_aux_context_error),
    // aggregates handled by the executor
    aggregate("avg", 1, 1),
    aggregate("count", 0, 1),
    aggregate("group_concat", 1, 2),
    aggregate("string_agg", 2, 2),
    aggregate("decimal_sum", 1, 1),
    aggregate("sha3_agg", 1, 2),
    aggregate("zipfile", 0, -1),
    aggregate("sum", 1, 1),
    aggregate("total", 1, 1),
    aggregate("median", 1, 1),
    aggregate("percentile", 2, 2),
    aggregate("percentile_cont", 2, 2),
    aggregate("percentile_disc", 2, 2),
    aggregate("json_group_array", 1, 1),
    aggregate("json_group_object", 2, 2),
    aggregate("jsonb_group_array", 1, 1),
    aggregate("jsonb_group_object", 2, 2),
    aggregate("geopoly_group_bbox", 1, 1),
    // window functions handled by the executor
    window("cume_dist", 0, 0),
    window("dense_rank", 0, 0),
    window("first_value", 1, 1),
    window("lag", 1, 3),
    window("last_value", 1, 1),
    window("lead", 1, 3),
    window("nth_value", 2, 2),
    window("ntile", 1, 1),
    window("percent_rank", 0, 0),
    window("rank", 0, 0),
    window("row_number", 0, 0),
];

/// Finds a registry entry by name, ignoring ASCII case.
#[must_use]
pub fn lookup(name: &str) -> Option<&'static FunctionDef> {
    REGISTRY
        .iter()
        .find(|def| def.name.eq_ignore_ascii_case(name))
}

/// Dispatches a scalar function call.
///
/// Unknown names, names without a scalar handler and wrong arities all report
/// [`Error::Function`] with the caller's spelling, matching SQLite.
pub fn call_scalar(name: &str, args: &[Value]) -> Result<Value> {
    let mut runner = NoSqlRunner;
    call_scalar_with_runner(name, args, &mut runner)
}

/// Dispatches a scalar function call with access to the connection.
pub fn call_scalar_with_runner(
    name: &str,
    args: &[Value],
    runner: &mut dyn SqlRunner,
) -> Result<Value> {
    let Some(def) = lookup(name) else {
        return Err(Error::Function(name.to_owned()));
    };
    let arg_count = i32::try_from(args.len()).unwrap_or(i32::MAX);
    if arg_count < def.min_args || (def.max_args >= 0 && arg_count > def.max_args) {
        return Err(Error::FunctionArity(name.to_owned()));
    }
    if let Some(handler) = def.context_handler {
        let value = handler(name, args, runner)?;
        crate::exec::executor::check_value_length(&value)?;
        return Ok(value);
    }
    let Some(handler) = def.handler else {
        return Err(Error::Function(name.to_owned()));
    };
    let value = handler(name, args)?;
    crate::exec::executor::check_value_length(&value)?;
    Ok(value)
}

/// Every function in the pinned oracle's core build.
///
/// Taken from SQLite 3.55.0 with
/// `SELECT DISTINCT name FROM pragma_function_list WHERE builtin=1 ORDER BY name;`.
pub const ORACLE_CORE_FUNCTIONS: &[&str] = &[
    "->",
    "->>",
    "abs",
    "acos",
    "acosh",
    "asin",
    "asinh",
    "atan",
    "atan2",
    "atanh",
    "avg",
    "ceil",
    "ceiling",
    "changes",
    "char",
    "coalesce",
    "concat",
    "concat_ws",
    "cos",
    "cosh",
    "count",
    "cume_dist",
    "current_date",
    "current_time",
    "current_timestamp",
    "date",
    "datetime",
    "degrees",
    "dense_rank",
    "exp",
    "first_value",
    "floor",
    "format",
    "glob",
    "group_concat",
    "hex",
    "if",
    "ifnull",
    "iif",
    "instr",
    "json",
    "json_array",
    "json_array_insert",
    "json_array_length",
    "json_error_position",
    "json_extract",
    "json_group_array",
    "json_group_object",
    "json_insert",
    "json_object",
    "json_patch",
    "json_pretty",
    "json_quote",
    "json_remove",
    "json_replace",
    "json_set",
    "json_type",
    "json_valid",
    "jsonb",
    "jsonb_array",
    "jsonb_array_insert",
    "jsonb_extract",
    "jsonb_group_array",
    "jsonb_group_object",
    "jsonb_insert",
    "jsonb_object",
    "jsonb_patch",
    "jsonb_remove",
    "jsonb_replace",
    "jsonb_set",
    "julianday",
    "lag",
    "last_insert_rowid",
    "last_value",
    "lead",
    "length",
    "like",
    "likelihood",
    "likely",
    "ln",
    "load_extension",
    "log",
    "log10",
    "log2",
    "lower",
    "ltrim",
    "max",
    "median",
    "min",
    "mod",
    "nth_value",
    "ntile",
    "nullif",
    "octet_length",
    "percent_rank",
    "percentile",
    "percentile_cont",
    "percentile_disc",
    "pi",
    "pow",
    "power",
    "printf",
    "quote",
    "radians",
    "random",
    "randomblob",
    "rank",
    "replace",
    "round",
    "row_number",
    "rtrim",
    "sign",
    "sin",
    "sinh",
    "sqlite_compileoption_get",
    "sqlite_compileoption_used",
    "sqlite_log",
    "sqlite_offset",
    "sqlite_source_id",
    "sqlite_version",
    "sqrt",
    "strftime",
    "string_agg",
    "substr",
    "substring",
    "subtype",
    "sum",
    "tan",
    "tanh",
    "time",
    "timediff",
    "total",
    "total_changes",
    "trim",
    "trunc",
    "typeof",
    "unhex",
    "unicode",
    "unistr",
    "unistr_quote",
    "unixepoch",
    "unknown",
    "unlikely",
    "upper",
    "zeroblob",
];

/// Oracle core functions that are not implemented yet.
///
/// Machine-readable: the parity script reads this list. Every name is checked
/// against [`ORACLE_CORE_FUNCTIONS`] and [`REGISTRY`] by the unit tests, so add
/// or remove entries here only.
pub const MISSING_ORACLE_CORE_FUNCTIONS: &[&str] = &[];

/// Functions provided by loadable extensions or modules rather than the core.
///
/// They are registered here but are not part of the oracle's core function
/// list, so the parity test excludes them.
pub const EXTENSION_FUNCTIONS: &[&str] = &[
    "base64",
    "base85",
    "bm25",
    "capable",
    "decimal",
    "decimal_add",
    "decimal_cmp",
    "decimal_exp",
    "decimal_mul",
    "decimal_pow2",
    "decimal_sub",
    "decimal_sum",
    "diskused",
    "dtostr",
    "dualrep",
    "edit",
    "expire",
    "fts3_tokenizer",
    "fts5",
    "fts5_get_locale",
    "fts5_insttoken",
    "fts5_locale",
    "fts5_source_id",
    "geopoly_area",
    "geopoly_bbox",
    "geopoly_blob",
    "geopoly_ccw",
    "geopoly_contains_point",
    "geopoly_debug",
    "geopoly_group_bbox",
    "geopoly_json",
    "geopoly_overlap",
    "geopoly_regular",
    "geopoly_svg",
    "geopoly_within",
    "geopoly_xform",
    "highlight",
    "ieee754",
    "ieee754_exponent",
    "ieee754_from_blob",
    "ieee754_from_int",
    "ieee754_inc",
    "ieee754_mantissa",
    "ieee754_to_blob",
    "ieee754_to_int",
    "is_base85",
    "lsmode",
    "match",
    "matchinfo",
    "offsets",
    "optimize",
    "readfile",
    "realpath",
    "regexp",
    "regexpi",
    "rtreecheck",
    "rtreedepth",
    "rtreenode",
    "sha1",
    "sha1_query",
    "sha1b",
    "sha3",
    "sha3_agg",
    "sha3_query",
    "shell_add_schema",
    "shell_complete_sql",
    "shell_format_schema",
    "shell_module_schema",
    "shell_prompt_test",
    "shell_putsnl",
    "shell_temp_filename",
    "snippet",
    "sqlar_compress",
    "sqlar_uncompress",
    "stmtrand",
    "strdup",
    "strtod",
    "tryeval",
    "usleep",
    "writefile",
    "zipfile",
    "zipfile_cds",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(names: impl IntoIterator<Item = &'static str>) -> Vec<&'static str> {
        let mut names: Vec<&str> = names.into_iter().collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn registry_and_missing_cover_oracle_core() {
        let covered = sorted(
            REGISTRY
                .iter()
                .map(|def| def.name)
                .filter(|name| !EXTENSION_FUNCTIONS.contains(name))
                .chain(MISSING_ORACLE_CORE_FUNCTIONS.iter().copied()),
        );
        // Duplicates would mean a name is both implemented and missing.
        assert_eq!(covered, sorted(ORACLE_CORE_FUNCTIONS.iter().copied()));
    }

    #[test]
    fn registry_names_are_unique() {
        let names = sorted(REGISTRY.iter().map(|def| def.name));
        let mut unique = names.clone();
        unique.dedup();
        assert_eq!(names, unique);
    }

    #[test]
    fn registry_arities_are_valid() {
        for def in REGISTRY {
            assert!(def.min_args >= 0, "{} has a negative minimum", def.name);
            assert!(
                def.max_args == -1 || def.max_args >= def.min_args,
                "{} has an impossible range",
                def.name
            );
        }
    }

    #[test]
    fn missing_list_is_sorted_and_unique() {
        let missing = MISSING_ORACLE_CORE_FUNCTIONS;
        assert!(missing.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn lookup_ignores_ascii_case() {
        assert!(lookup("ABS").is_some());
        assert!(lookup("Current_Date").is_some());
        assert!(lookup("not_a_function").is_none());
    }

    #[test]
    fn unknown_function_reports_its_name() {
        let Err(Error::Function(name)) = call_scalar("nope", &[]) else {
            panic!("expected an unknown function error");
        };
        assert_eq!(name, "nope");
    }

    /// `if`, `glob` and `like` are registered but the parser currently treats
    /// those words as operators/keywords, so exercise the handlers directly.
    /// Expected values were taken from the pinned oracle.
    #[test]
    fn keyword_named_functions_dispatch() {
        let text = |value: &str| Value::Text(value.to_owned());
        assert_eq!(
            call_scalar("if", &[Value::Integer(1), text("yes"), text("no")]).unwrap(),
            text("yes")
        );
        assert_eq!(
            call_scalar("glob", &[text("a*"), text("abc")]).unwrap(),
            Value::Integer(1)
        );
        assert_eq!(
            call_scalar("glob", &[text("A*"), text("abc")]).unwrap(),
            Value::Integer(0)
        );
        assert_eq!(
            call_scalar("like", &[text("A%"), text("abc")]).unwrap(),
            Value::Integer(1)
        );
    }
}
