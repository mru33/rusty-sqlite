#[allow(clippy::wildcard_imports)]
use super::*;
use crate::sql::ast::NullsOrder;

pub(in crate::exec) fn is_window_only_function(name: &str) -> bool {
    WINDOW_ONLY_FUNCTIONS
        .iter()
        .any(|known| name.eq_ignore_ascii_case(known))
}

/// Names of scalar functions in `eval`, used to tell "may not be used as a
/// window function" from "no such function".
pub(in crate::exec) fn is_scalar_function(name: &str) -> bool {
    eval::functions::lookup(name).is_some_and(|def| def.handler.is_some())
}

/// Classifies a window function call, checking its arity and options.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn window_kind(
    name: &str,
    arg_count: usize,
    distinct: bool,
    has_filter: bool,
) -> Result<WindowKind> {
    if distinct {
        return Err(Error::Message(
            "DISTINCT is not supported for window functions".to_owned(),
        ));
    }
    let lower = name.to_ascii_lowercase();
    let wrong = || {
        Err(Error::Message(format!(
            "wrong number of arguments to function {lower}()"
        )))
    };
    let kind = match lower.as_str() {
        "row_number" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::RowNumber
        }
        "rank" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::Rank
        }
        "dense_rank" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::DenseRank
        }
        "percent_rank" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::PercentRank
        }
        "cume_dist" => {
            if arg_count != 0 {
                return wrong();
            }
            WindowKind::CumeDist
        }
        "ntile" => {
            if arg_count != 1 {
                return wrong();
            }
            WindowKind::Ntile
        }
        "lag" => {
            if !(1..=3).contains(&arg_count) {
                return wrong();
            }
            WindowKind::Lag
        }
        "lead" => {
            if !(1..=3).contains(&arg_count) {
                return wrong();
            }
            WindowKind::Lead
        }
        "first_value" => {
            if arg_count != 1 {
                return wrong();
            }
            WindowKind::FirstValue
        }
        "last_value" => {
            if arg_count != 1 {
                return wrong();
            }
            WindowKind::LastValue
        }
        "nth_value" => {
            if arg_count != 2 {
                return wrong();
            }
            WindowKind::NthValue
        }
        _ => {
            if eval::is_aggregate(name, arg_count) {
                let valid = match lower.as_str() {
                    "count" => arg_count <= 1,
                    "group_concat" => (1..=2).contains(&arg_count),
                    _ => arg_count == 1,
                };
                if !valid {
                    return wrong();
                }
                WindowKind::Aggregate
            } else if is_scalar_function(name) {
                return Err(Error::Message(format!(
                    "{lower}() may not be used as a window function"
                )));
            } else {
                return Err(Error::Function(name.to_owned()));
            }
        }
    };
    if has_filter && kind != WindowKind::Aggregate {
        return Err(Error::Message(
            "FILTER clause may only be used with aggregate window functions".to_owned(),
        ));
    }
    Ok(kind)
}

/// Resolves a window specification against a `WINDOW` clause.
///
/// When `over` is set (`OVER name` or `OVER (name ...)`), a missing base name
/// is an error; inside a definition it is silently ignored, matching SQLite
/// where only earlier definitions are visible.
pub(in crate::exec) fn resolve_window_spec(
    spec: &WindowSpec,
    defs: &[WindowDef],
    over: bool,
) -> Result<WindowSpec> {
    let mut resolved = spec.clone();
    let Some(base) = spec.base.clone() else {
        return Ok(resolved);
    };
    resolved.base = None;
    let Some(index) = defs
        .iter()
        .rposition(|def| def.name.eq_ignore_ascii_case(&base))
    else {
        if over {
            return Err(Error::Message(format!("no such window: {base}")));
        }
        return Ok(resolved);
    };
    let base_spec = resolve_window_def(index, defs)?;
    // `OVER name` inherits the named window's frame when it does not give one
    // of its own; a frame on both sides is an override and an error.
    merge_windows(&base_spec, &mut resolved, &base, true)?;
    Ok(resolved)
}

/// Resolves one named definition, which only sees earlier definitions.
pub(in crate::exec) fn resolve_window_def(index: usize, defs: &[WindowDef]) -> Result<WindowSpec> {
    let Some(def) = defs.get(index) else {
        return Err(Error::Message(format!(
            "no such window definition: {index}"
        )));
    };
    let mut spec = def.spec.clone();
    let Some(base) = spec.base.clone() else {
        return Ok(spec);
    };
    spec.base = None;
    let Some(base_index) = defs[..index]
        .iter()
        .rposition(|other| other.name.eq_ignore_ascii_case(&base))
    else {
        // Only the first definition may silently reference a later window.
        if index == 0 {
            return Ok(spec);
        }
        return Err(Error::Message(format!("no such window: {base}")));
    };
    let base_spec = resolve_window_def(base_index, defs)?;
    // Inside a WINDOW definition a base frame may not be inherited or
    // overridden at all.
    merge_windows(&base_spec, &mut spec, &base, false)?;
    Ok(spec)
}

/// Applies a base window's partition, ordering and (when `inherit_frame` is
/// set) frame to a derived window.
pub(in crate::exec) fn merge_windows(
    base: &WindowSpec,
    derived: &mut WindowSpec,
    name: &str,
    inherit_frame: bool,
) -> Result<()> {
    if !derived.partition_by.is_empty() {
        return Err(Error::Message(format!(
            "cannot override PARTITION clause of window: {name}"
        )));
    }
    if !base.order_by.is_empty() && !derived.order_by.is_empty() {
        return Err(Error::Message(format!(
            "cannot override ORDER BY clause of window: {name}"
        )));
    }
    match (&base.frame, inherit_frame && derived.frame.is_none()) {
        (Some(frame), true) => derived.frame = Some(frame.clone()),
        (Some(_), false) => {
            return Err(Error::Message(format!(
                "cannot override frame specification of window: {name}"
            )));
        }
        (None, _) => {}
    }
    derived.partition_by.clone_from(&base.partition_by);
    if derived.order_by.is_empty() {
        derived.order_by.clone_from(&base.order_by);
    }
    Ok(())
}

pub(in crate::exec) fn compile_frame(
    frame: &FrameSpec,
    order_count: usize,
) -> Result<CompiledFrame> {
    check_frame(frame, order_count)?;
    Ok(CompiledFrame {
        units: frame.units,
        start: compile_bound(&frame.start, "frame starting offset", frame.units)?,
        end: compile_bound(&frame.end, "frame ending offset", frame.units)?,
        exclude: frame.exclude,
    })
}

/// The checks SQLite does when it prepares a frame, before any row is read.
pub(in crate::exec) fn check_frame(frame: &FrameSpec, order_count: usize) -> Result<()> {
    let uses_range_offset = frame.units == FrameUnits::Range
        && (matches!(
            frame.start,
            FrameBound::Preceding(_) | FrameBound::Following(_)
        ) || matches!(
            frame.end,
            FrameBound::Preceding(_) | FrameBound::Following(_)
        ));
    if uses_range_offset && order_count != 1 {
        return Err(Error::Message(
            "RANGE with offset PRECEDING/FOLLOWING requires one ORDER BY expression".to_owned(),
        ));
    }
    Ok(())
}

/// Whether a frame offset is the kind of constant expression SQLite can fold:
/// literals, arithmetic, unary signs, parentheses and casts, but no function
/// calls or column references.
pub(in crate::exec) fn constant_frame_offset(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) => true,
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => constant_frame_offset(expr),
        Expr::Binary { left, right, .. } => {
            constant_frame_offset(left) && constant_frame_offset(right)
        }
        _ => false,
    }
}

pub(in crate::exec) fn compile_bound(
    bound: &FrameBound,
    what: &str,
    units: FrameUnits,
) -> Result<CompiledBound> {
    match bound {
        FrameBound::UnboundedPreceding => Ok(CompiledBound::UnboundedPreceding),
        FrameBound::CurrentRow => Ok(CompiledBound::CurrentRow),
        FrameBound::UnboundedFollowing => Ok(CompiledBound::UnboundedFollowing),
        FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
            let following = matches!(bound, FrameBound::Following(_));
            if !constant_frame_offset(expr) {
                return Err(offset_error(what, units));
            }
            let value = eval_constant(expr).map_err(|_| offset_error(what, units))?;
            let value = value.apply_affinity(Affinity::Numeric);
            let valid = match (&value, units) {
                (Value::Integer(value), _) => *value >= 0,
                (Value::Real(value), FrameUnits::Range) => *value >= 0.0,
                _ => false,
            };
            if !valid {
                return Err(offset_error(what, units));
            }
            Ok(if following {
                CompiledBound::Following(value)
            } else {
                CompiledBound::Preceding(value)
            })
        }
    }
}

pub(in crate::exec) fn offset_error(what: &str, units: FrameUnits) -> Error {
    Error::Message(match units {
        FrameUnits::Range => format!("{what} must be a non-negative number"),
        FrameUnits::Rows | FrameUnits::Groups => {
            format!("{what} must be a non-negative integer")
        }
    })
}

pub(in crate::exec) fn rows_bound(bound: &CompiledBound, position: usize) -> i64 {
    match bound {
        CompiledBound::UnboundedPreceding => 0,
        CompiledBound::Preceding(offset) => {
            (position as i64).saturating_sub_unsigned(frame_offset(offset) as u64)
        }
        CompiledBound::CurrentRow => position as i64,
        CompiledBound::Following(offset) => {
            (position as i64).saturating_add_unsigned(frame_offset(offset) as u64)
        }
        CompiledBound::UnboundedFollowing => i64::MAX,
    }
}

pub(in crate::exec) fn groups_bound(bound: &CompiledBound, group: usize) -> i64 {
    match bound {
        CompiledBound::UnboundedPreceding => 0,
        CompiledBound::Preceding(offset) => {
            (group as i64).saturating_sub_unsigned(frame_offset(offset) as u64)
        }
        CompiledBound::CurrentRow => group as i64,
        CompiledBound::Following(offset) => {
            (group as i64).saturating_add_unsigned(frame_offset(offset) as u64)
        }
        CompiledBound::UnboundedFollowing => i64::MAX,
    }
}

pub(in crate::exec) fn frame_offset(value: &Value) -> usize {
    match value {
        Value::Integer(value) => usize::try_from(*value).unwrap_or(usize::MAX),
        _ => 0,
    }
}

/// The ORDER BY value a RANGE bound compares against.
pub(in crate::exec) fn range_boundary(
    current: &Value,
    offset: &Value,
    following: bool,
    descending: bool,
) -> Value {
    let add = following != descending;
    if let (Value::Integer(current), Value::Integer(offset)) = (current, offset) {
        let result = if add {
            current.checked_add(*offset)
        } else {
            current.checked_sub(*offset)
        };
        if let Some(result) = result {
            return Value::Integer(result);
        }
    }
    let current = eval::numeric(current).map_or(0.0, |number| number.to_f64());
    let offset = eval::numeric(offset).map_or(0.0, |number| number.to_f64());
    Value::Real(if add {
        current + offset
    } else {
        current - offset
    })
}

/// Peer groups of a sorted partition: half-open position ranges and the
/// group index of each position.
pub(in crate::exec) fn peer_groups(
    sorted: &[usize],
    order_keys: &[Vec<Value>],
    collations: &[Collation],
    no_order: bool,
    encoding: TextEncoding,
) -> (Vec<(usize, usize)>, Vec<usize>) {
    let n = sorted.len();
    if no_order {
        return (vec![(0, n)], vec![0; n]);
    }
    let mut groups = Vec::new();
    let mut group_of = vec![0; n];
    let mut start = 0;
    for position in 1..=n {
        let boundary = position == n
            || !keys_equal_with(
                &order_keys[sorted[position - 1]],
                &order_keys[sorted[position]],
                collations,
                encoding,
            );
        if boundary {
            groups.push((start, position));
            let group = groups.len() - 1;
            for slot in &mut group_of[start..position] {
                *slot = group;
            }
            start = position;
        }
    }
    (groups, group_of)
}

pub(in crate::exec) fn keys_equal_with(
    left: &[Value],
    right: &[Value],
    collations: &[Collation],
    encoding: TextEncoding,
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .enumerate()
            .all(|(index, (left, right))| {
                left.sort_cmp_with_encoding(
                    right,
                    collations.get(index).copied().unwrap_or_default(),
                    encoding,
                ) == Ordering::Equal
            })
}

pub(in crate::exec) fn compare_window_keys(
    left: &[Value],
    right: &[Value],
    collations: &[Collation],
    terms: &[OrderTerm],
    encoding: TextEncoding,
) -> Ordering {
    for (index, term) in terms.iter().enumerate() {
        let collation = collations.get(index).copied().unwrap_or_default();
        if let Some(nulls) = term.nulls {
            let left_null = left[index].is_null();
            let right_null = right[index].is_null();
            if left_null != right_null {
                let ordering = if left_null {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                return if nulls == NullsOrder::First {
                    ordering
                } else {
                    ordering.reverse()
                };
            }
        }
        let ordering = left[index].sort_cmp_with_encoding(&right[index], collation, encoding);
        let ordering = if term.descending {
            ordering.reverse()
        } else {
            ordering
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// Computes the values of every window in `expr`, one vector per occurrence.
pub(in crate::exec) fn compute_expr_windows(
    expr: &Expr,
    select: &Select,
    eval_rows: &[EvalRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Vec<Vec<Value>>> {
    let mut windows = Vec::new();
    collect_windows(expr, &mut windows);
    windows
        .into_iter()
        .map(|window| compute_window(window, select, eval_rows, source, outer, pager))
        .collect()
}

/// Per-row partition keys, order keys, and their respective collations.
type WindowRowKeys = (
    Vec<Vec<Value>>,
    Vec<Vec<Value>>,
    Vec<Collation>,
    Vec<Collation>,
);

/// Evaluates partition and ORDER BY key expressions for every row.
fn window_row_keys(
    spec: &WindowSpec,
    eval_rows: &[EvalRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<WindowRowKeys> {
    let partition_collations: Vec<Collation> = spec
        .partition_by
        .iter()
        .map(|expr| scope_collation(expr, &source.tables, outer))
        .collect();
    let order_collations: Vec<Collation> = spec
        .order_by
        .iter()
        .map(|term| scope_collation(&term.expr, &source.tables, outer))
        .collect();

    let mut partition_keys: Vec<Vec<Value>> = Vec::with_capacity(eval_rows.len());
    let mut order_keys: Vec<Vec<Value>> = Vec::with_capacity(eval_rows.len());
    for eval_row in eval_rows {
        partition_keys.push(
            spec.partition_by
                .iter()
                .map(|expr| eval_eval_row(expr, eval_row, source, outer, &mut *pager))
                .collect::<Result<_>>()?,
        );
        order_keys.push(
            spec.order_by
                .iter()
                .map(|term| eval_eval_row(&term.expr, eval_row, source, outer, &mut *pager))
                .collect::<Result<_>>()?,
        );
    }

    Ok((partition_keys, order_keys, partition_collations, order_collations))
}

pub(in crate::exec) fn compute_window(
    expr: &Expr,
    select: &Select,
    eval_rows: &[EvalRow],
    source: &Source,
    outer: Option<&RowContext<'_>>,
    pager: &mut Pager,
) -> Result<Vec<Value>> {
    let Expr::Window {
        function,
        filter,
        window,
    } = expr
    else {
        return Err(Error::Message("expected a window function".to_owned()));
    };
    let spec = resolve_window_spec(window, &select.window_defs, true)?;
    let Expr::Function {
        name,
        args,
        distinct,
        order_by,
        ..
    } = &**function
    else {
        return Err(Error::Message(
            "expected a function call in a window".to_owned(),
        ));
    };
    if !order_by.is_empty() {
        return Err(Error::Message(format!(
            "ORDER BY may not be used with non-aggregate {}()",
            name.to_ascii_lowercase()
        )));
    }
    let kind = window_kind(name, args.len(), *distinct, filter.is_some())?;
    check_no_nested_windows(function, filter.as_deref(), &spec)?;
    // Frame shape is a prepare-time check; offset values are only evaluated
    // once there is a row to evaluate them for (SQLite skips them otherwise).
    if let Some(frame) = &spec.frame {
        check_frame(frame, spec.order_by.len())?;
    }

    let mut values = vec![Value::Null; eval_rows.len()];
    if eval_rows.is_empty() {
        return Ok(values);
    }
    let frame = spec
        .frame
        .as_ref()
        .map(|frame| compile_frame(frame, spec.order_by.len()))
        .transpose()?;

    let (partition_keys, order_keys, partition_collations, order_collations) =
        window_row_keys(&spec, eval_rows, source, outer, pager)?;

    let mut partitions: Vec<Vec<usize>> = Vec::new();
    let mut partition_reprs: Vec<Vec<Value>> = Vec::new();
    for (index, key) in partition_keys.iter().enumerate() {
        if let Some(position) = partition_reprs.iter().position(|repr| {
            keys_equal_with(
                repr,
                key,
                &partition_collations,
                pager.header().text_encoding,
            )
        }) {
            partitions[position].push(index);
        } else {
            partition_reprs.push(key.clone());
            partitions.push(vec![index]);
        }
    }

    let mut run = WindowRun {
        kind,
        name,
        args,
        filter: filter.as_deref(),
        spec: &spec,
        frame,
        order_keys: &order_keys,
        order_collations: &order_collations,
        eval_rows,
        source,
        outer,
        pager,
    };
    for partition in &partitions {
        run.compute_partition(partition, &mut values)?;
    }
    Ok(values)
}

pub(in crate::exec) fn check_no_nested_windows(
    function: &Expr,
    filter: Option<&Expr>,
    spec: &WindowSpec,
) -> Result<()> {
    let mut candidates: Vec<&Expr> = vec![function];
    if let Some(filter) = filter {
        candidates.push(filter);
    }
    candidates.extend(spec.partition_by.iter());
    candidates.extend(spec.order_by.iter().map(|term| &term.expr));
    if let Some(frame) = &spec.frame {
        for bound in [&frame.start, &frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => candidates.push(expr),
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
    for candidate in candidates {
        if let Some(inner) = find_window(candidate) {
            return Err(misuse_window(inner));
        }
    }
    Ok(())
}

pub(in crate::exec) fn misuse_window(window: &Expr) -> Error {
    let name = match window {
        Expr::Window { function, .. } => match &**function {
            Expr::Function { name, .. } => name.as_str(),
            _ => "window",
        },
        _ => "window",
    };
    Error::Message(format!("misuse of window function {name}()"))
}

/// Finds the first window in an expression, not looking into subqueries.
pub(in crate::exec) fn find_window(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Window { .. } => Some(expr),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::InSubquery { expr, .. }
        | Expr::Cast { expr, .. } => find_window(expr),
        Expr::Binary { left, right, .. } => find_window(left).or_else(|| find_window(right)),
        Expr::Between {
            expr, low, high, ..
        } => find_window(expr)
            .or_else(|| find_window(low))
            .or_else(|| find_window(high)),
        Expr::InList { expr, list, .. } => {
            find_window(expr).or_else(|| list.iter().find_map(find_window))
        }
        Expr::Row(items) => items.iter().find_map(find_window),
        Expr::Function { args, .. } => args.iter().find_map(find_window),
        Expr::Like {
            expr,
            pattern,
            escape,
        } => find_window(expr)
            .or_else(|| find_window(pattern))
            .or_else(|| escape.as_deref().and_then(find_window)),
        Expr::Case {
            base,
            whens,
            else_expr,
        } => base
            .as_deref()
            .and_then(find_window)
            .or_else(|| {
                whens
                    .iter()
                    .find_map(|(when, then)| find_window(when).or_else(|| find_window(then)))
            })
            .or_else(|| else_expr.as_deref().and_then(find_window)),
        Expr::Raise { message, .. } => message.as_deref().and_then(find_window),
        Expr::Filter { function, filter } => find_window(function).or_else(|| find_window(filter)),
        Expr::InTable {
            expr,
            function_args,
            ..
        } => find_window(expr).or_else(|| function_args.iter().flatten().find_map(find_window)),
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => None,
    }
}

/// Rejects windows where SQLite does not allow them, and window-only
/// functions used without `OVER`.
pub(in crate::exec) fn validate_select_windows(select: &Select) -> Result<()> {
    if let Some(filter) = &select.filter {
        reject_windows(filter)?;
    }
    for group in &select.group_by {
        reject_windows(group)?;
    }
    if let Some(having) = &select.having {
        reject_windows(having)?;
    }
    if let Some(limit) = &select.limit {
        reject_windows(limit)?;
    }
    if let Some(offset) = &select.offset {
        reject_windows(offset)?;
    }
    for table in &select.from {
        if let Some(on) = &table.on {
            reject_windows(on)?;
        }
    }
    for item in &select.items {
        if let SelectItem::Expr { expr, .. } = item {
            check_bare_window_functions(expr)?;
        }
    }
    for term in &select.order_by {
        check_bare_window_functions(&term.expr)?;
    }
    // Definitions are resolved eagerly so errors in unused named windows are
    // still reported.
    for index in 0..select.window_defs.len() {
        resolve_window_def(index, &select.window_defs)?;
    }
    Ok(())
}

pub(in crate::exec) fn reject_windows(expr: &Expr) -> Result<()> {
    if let Some(window) = find_window(expr) {
        return Err(misuse_window(window));
    }
    check_bare_window_functions(expr)
}

/// Rejects window-only functions that are not attached to an `OVER`, and
/// windows nested inside aggregate arguments.
pub(in crate::exec) fn check_bare_window_functions(expr: &Expr) -> Result<()> {
    check_window_placement(expr, false)
}

#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn check_window_placement(expr: &Expr, inside_aggregate: bool) -> Result<()> {
    match expr {
        Expr::Function { name, args, .. } => {
            if is_window_only_function(name) {
                return Err(Error::Message(format!(
                    "misuse of window function {name}()"
                )));
            }
            let nested = inside_aggregate || eval::is_aggregate(name, args.len());
            for arg in args {
                check_window_placement(arg, nested)?;
            }
            Ok(())
        }
        Expr::Window {
            function,
            filter,
            window,
        } => {
            if inside_aggregate {
                return Err(misuse_window(expr));
            }
            match &**function {
                Expr::Function { name, args, order_by, .. } => {
                    if !order_by.is_empty() {
                        return Err(Error::Message(format!(
                            "ORDER BY may not be used with non-aggregate {}()",
                            name.to_ascii_lowercase()
                        )));
                    }
                    for arg in args {
                        check_window_placement(arg, false)?;
                    }
                }
                other => check_window_placement(other, false)?,
            }
            if let Some(filter) = filter {
                check_window_placement(filter, false)?;
            }
            for expr in &window.partition_by {
                check_window_placement(expr, false)?;
            }
            for term in &window.order_by {
                check_window_placement(&term.expr, false)?;
            }
            if let Some(frame) = &window.frame {
                for bound in [&frame.start, &frame.end] {
                    match bound {
                        FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                            check_window_placement(expr, false)?;
                        }
                        FrameBound::UnboundedPreceding
                        | FrameBound::CurrentRow
                        | FrameBound::UnboundedFollowing => {}
                    }
                }
            }
            Ok(())
        }
        Expr::Filter { function, filter } => {
            check_window_placement(function, inside_aggregate)?;
            check_window_placement(filter, inside_aggregate)
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            check_window_placement(expr, inside_aggregate)?;
            for arg in function_args.iter().flatten() {
                check_window_placement(arg, inside_aggregate)?;
            }
            Ok(())
        }
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::InSubquery { expr, .. }
        | Expr::Cast { expr, .. } => check_window_placement(expr, inside_aggregate),
        Expr::Binary { left, right, .. } => {
            check_window_placement(left, inside_aggregate)?;
            check_window_placement(right, inside_aggregate)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            check_window_placement(expr, inside_aggregate)?;
            check_window_placement(low, inside_aggregate)?;
            check_window_placement(high, inside_aggregate)
        }
        Expr::InList { expr, list, .. } => {
            check_window_placement(expr, inside_aggregate)?;
            for item in list {
                check_window_placement(item, inside_aggregate)?;
            }
            Ok(())
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            check_window_placement(expr, inside_aggregate)?;
            check_window_placement(pattern, inside_aggregate)?;
            if let Some(escape) = escape {
                check_window_placement(escape, inside_aggregate)?;
            }
            Ok(())
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                check_window_placement(base, inside_aggregate)?;
            }
            for (when, then) in whens {
                check_window_placement(when, inside_aggregate)?;
                check_window_placement(then, inside_aggregate)?;
            }
            if let Some(else_expr) = else_expr {
                check_window_placement(else_expr, inside_aggregate)?;
            }
            Ok(())
        }
        Expr::Raise { message, .. } => match message {
            Some(message) => check_window_placement(message, inside_aggregate),
            None => Ok(()),
        },
        Expr::Row(items) => {
            for item in items {
                check_window_placement(item, inside_aggregate)?;
            }
            Ok(())
        }
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => Ok(()),
    }
}

/// Collects windows in evaluation order (outermost first).
pub(in crate::exec) fn collect_windows<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Window { .. } => out.push(expr),
        Expr::Unary { expr, .. }
        | Expr::Parenthesized(expr)
        | Expr::Collate { expr, .. }
        | Expr::InSubquery { expr, .. }
        | Expr::Cast { expr, .. } => collect_windows(expr, out),
        Expr::Binary { left, right, .. } => {
            collect_windows(left, out);
            collect_windows(right, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_windows(expr, out);
            collect_windows(low, out);
            collect_windows(high, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_windows(expr, out);
            for item in list {
                collect_windows(item, out);
            }
        }
        Expr::Row(items) => {
            for item in items {
                collect_windows(item, out);
            }
        }
        Expr::Function { args, .. } => {
            for arg in args {
                collect_windows(arg, out);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
        } => {
            collect_windows(expr, out);
            collect_windows(pattern, out);
            if let Some(escape) = escape {
                collect_windows(escape, out);
            }
        }
        Expr::Case {
            base,
            whens,
            else_expr,
        } => {
            if let Some(base) = base {
                collect_windows(base, out);
            }
            for (when, then) in whens {
                collect_windows(when, out);
                collect_windows(then, out);
            }
            if let Some(else_expr) = else_expr {
                collect_windows(else_expr, out);
            }
        }
        Expr::Raise { message, .. } => {
            if let Some(message) = message {
                collect_windows(message, out);
            }
        }
        Expr::Filter { function, filter } => {
            collect_windows(function, out);
            collect_windows(filter, out);
        }
        Expr::InTable {
            expr,
            function_args,
            ..
        } => {
            collect_windows(expr, out);
            for arg in function_args.iter().flatten() {
                collect_windows(arg, out);
            }
        }
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => {}
    }
}

/// Replaces each window in `expr` with its precomputed value for `row`.
#[allow(clippy::too_many_lines)]
pub(in crate::exec) fn substitute_window_values(
    expr: &Expr,
    values: &[Vec<Value>],
    counter: &mut usize,
    row: usize,
) -> Expr {
    let substitute =
        |expr: &Expr, counter: &mut usize| substitute_window_values(expr, values, counter, row);
    match expr {
        Expr::Window { .. } => {
            let value = values
                .get(*counter)
                .and_then(|window| window.get(row))
                .cloned()
                .unwrap_or(Value::Null);
            *counter += 1;
            Expr::Literal(value_to_literal(value))
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(substitute(expr, counter)),
        },
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(substitute(left, counter)),
            op: *op,
            right: Box::new(substitute(right, counter)),
        },
        Expr::Between {
            expr,
            low,
            high,
            not,
        } => Expr::Between {
            expr: Box::new(substitute(expr, counter)),
            low: Box::new(substitute(low, counter)),
            high: Box::new(substitute(high, counter)),
            not: *not,
        },
        Expr::InList { expr, list, not } => Expr::InList {
            expr: Box::new(substitute(expr, counter)),
            list: list.iter().map(|item| substitute(item, counter)).collect(),
            not: *not,
        },
        Expr::Function {
            name,
            args,
            distinct,
            order_by,
        } => Expr::Function {
            name: name.clone(),
            args: args.iter().map(|arg| substitute(arg, counter)).collect(),
            distinct: *distinct,
            order_by: order_by.clone(),
        },
        Expr::Like {
            expr,
            pattern,
            escape,
        } => Expr::Like {
            expr: Box::new(substitute(expr, counter)),
            pattern: Box::new(substitute(pattern, counter)),
            escape: escape
                .as_ref()
                .map(|escape| Box::new(substitute(escape, counter))),
        },
        Expr::Parenthesized(expr) => Expr::Parenthesized(Box::new(substitute(expr, counter))),
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(substitute(expr, counter)),
            collation: collation.clone(),
        },
        Expr::Cast { expr, type_name } => Expr::Cast {
            expr: Box::new(substitute(expr, counter)),
            type_name: type_name.clone(),
        },
        Expr::Case {
            base,
            whens,
            else_expr,
        } => Expr::Case {
            base: base
                .as_ref()
                .map(|base| Box::new(substitute(base, counter))),
            whens: whens
                .iter()
                .map(|(when, then)| (substitute(when, counter), substitute(then, counter)))
                .collect(),
            else_expr: else_expr
                .as_ref()
                .map(|expr| Box::new(substitute(expr, counter))),
        },
        Expr::InSubquery {
            expr,
            subquery,
            not,
        } => Expr::InSubquery {
            expr: Box::new(substitute(expr, counter)),
            subquery: subquery.clone(),
            not: *not,
        },
        Expr::Raise { action, message } => Expr::Raise {
            action: *action,
            message: message
                .as_ref()
                .map(|message| Box::new(substitute(message, counter))),
        },
        Expr::Row(items) => Expr::Row(items.iter().map(|item| substitute(item, counter)).collect()),
        Expr::Filter { function, filter } => Expr::Filter {
            function: Box::new(substitute(function, counter)),
            filter: Box::new(substitute(filter, counter)),
        },
        Expr::InTable {
            expr,
            table,
            function_args,
            not,
        } => Expr::InTable {
            expr: Box::new(substitute(expr, counter)),
            table: table.clone(),
            function_args: function_args
                .as_ref()
                .map(|args| args.iter().map(|arg| substitute(arg, counter)).collect()),
            not: *not,
        },
        Expr::Literal(_)
        | Expr::TriggerValue { .. }
        | Expr::Parameter(_)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => expr.clone(),
    }
}

/// Runs uncorrelated subqueries inside a window specification.
pub(in crate::exec) fn resolve_window_subqueries(
    window: &WindowSpec,
    pager: &mut Pager,
) -> Result<WindowSpec> {
    let mut window = window.clone();
    for expr in &mut window.partition_by {
        *expr = resolve_subqueries(expr, pager)?;
    }
    for term in &mut window.order_by {
        term.expr = resolve_subqueries(&term.expr, pager)?;
    }
    if let Some(frame) = &mut window.frame {
        for bound in [&mut frame.start, &mut frame.end] {
            match bound {
                FrameBound::Preceding(expr) | FrameBound::Following(expr) => {
                    **expr = resolve_subqueries(expr, pager)?;
                }
                FrameBound::UnboundedPreceding
                | FrameBound::CurrentRow
                | FrameBound::UnboundedFollowing => {}
            }
        }
    }
    Ok(window)
}
