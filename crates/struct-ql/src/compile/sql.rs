//! SQL pieces shared by every compile backend: parameters,
//! filters, aggregations and `having`.
//!
//! Filter values are bound as ClickHouse query parameters (`{p0:String}`). Parsed numeric literals
//! in `having` and the window length used by `rate()` are rendered into SQL, as in Python.
//! Parameter names are numbered in the order Python adds them, so every function here adds them in
//! Python's order.

use std::collections::HashMap;

use crate::compile::spans::{Span, DT64};
use crate::contract::Signal;
use crate::errors::{ConditionError, Fail};
use crate::fields::{enum_text, log_time_bounds, resolve, Field, FieldKind};
use crate::parse::{percentile_level, Agg, FilterNode, FormulaNode, FuncArg, HavingNode, Value};
use crate::parser::{call, Parser};
use crate::pyfmt::{float_repr, parse_float, str_repr};
use crate::value::ParamValue;

/// `sql.ZERO_WHEN_MISSING`: event aggregations whose missing value reads 0 (SEMANTICS §4.3).
pub const ZERO_WHEN_MISSING: [&str; 3] = ["count", "count_distinct", "rate"];
/// `sql.EMPTY_WINDOW_ZERO`: an ungrouped query over no rows reads 0 for these (Decision 6, D-0 A).
pub const EMPTY_WINDOW_ZERO: [&str; 4] = ["count", "count_distinct", "rate", "sum"];

/// `sql.FieldResolver`: (signal, field name) -> how to read it in SQL.
pub type FieldResolver<'r> = &'r dyn Fn(Signal, &str) -> Result<Field, ConditionError>;

/// `sql.NamedSetLookup`: a named set's members, for `field IN catalog('<name>')`.
pub type NamedSetLookup<'a> = &'a dyn Fn(&str) -> Result<Vec<String>, Fail>;

/// `sql.default_resolver`: the raw tables' resolver.
pub fn default_resolver(signal: Signal, name: &str) -> Result<Field, ConditionError> {
    resolve(signal, name)
}

/// `sql.Params`: collects ClickHouse query parameters; [`Params::add`] returns the `{pN:Type}` placeholder.
///
/// Shared, as Python's one `Params` object is: a statement's builder and the field resolvers it
/// calls (a query's derived fields bind their pattern or map when they first resolve) add to the
/// same list, so parameters are numbered in the order Python adds them.
#[derive(Clone, Debug, PartialEq)]
pub struct Params {
    prefix: String,
    values: std::cell::RefCell<Vec<(String, ParamValue)>>,
}

impl Default for Params {
    fn default() -> Params {
        Params::new()
    }
}

impl Params {
    pub fn new() -> Params {
        Params::with_prefix("p")
    }

    pub fn with_prefix(prefix: &str) -> Params {
        Params {
            prefix: prefix.to_string(),
            values: std::cell::RefCell::new(Vec::new()),
        }
    }

    pub fn add(&self, value: ParamValue, ch_type: &str) -> String {
        let mut values = self.values.borrow_mut();
        let name = format!("{}{}", self.prefix, values.len());
        let placeholder = format!("{{{name}:{ch_type}}}");
        values.push((name, value));
        placeholder
    }

    /// The parameters added so far, in order.
    pub fn values(&self) -> Vec<(String, ParamValue)> {
        self.values.borrow().clone()
    }

    /// The parameters, in order.
    pub fn into_values(self) -> Vec<(String, ParamValue)> {
        self.values.into_inner()
    }

    /// How many parameters have been added.
    pub fn len(&self) -> usize {
        self.values.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops the parameters added after the first `len`, for a statement built again.
    pub(crate) fn truncate(&self, len: usize) {
        self.values.borrow_mut().truncate(len);
    }
}

/// `sql.exact_float`: `value` as a Float64 that compares equal to the number it was read from (its IEEE 754 bits).
pub fn exact_float(value: f64, params: &Params) -> String {
    format!(
        "reinterpretAsFloat64({})",
        params.add(ParamValue::Int(i128::from(value.to_bits())), "UInt64")
    )
}

/// `sql._exact_floats`.
fn exact_floats(values: &[f64], params: &Params) -> String {
    let bits = ParamValue::Array(
        values
            .iter()
            .map(|v| ParamValue::Int(i128::from(v.to_bits())))
            .collect(),
    );
    format!(
        "arrayMap(bits -> reinterpretAsFloat64(bits), {})",
        params.add(bits, "Array(UInt64)")
    )
}

/// `sql.span_where`: `column` inside `span`, honouring each end's inclusivity; a logs read also bounds
/// `TimestampTime`.
pub fn span_where(
    params: &Params,
    span: &Span,
    column: &str,
    signal: Option<Signal>,
) -> Vec<String> {
    let lower = if span.lo_inc { ">=" } else { ">" };
    let upper = if span.hi_inc { "<=" } else { "<" };
    let start = params.add(ParamValue::Str(span.start.ts()), DT64);
    let end = params.add(ParamValue::Str(span.end.ts()), DT64);
    let mut where_ = vec![
        format!("{column} {lower} {start}"),
        format!("{column} {upper} {end}"),
    ];
    if signal == Some(Signal::Logs) && column == "Timestamp" {
        where_.extend(log_time_bounds(Some(&start), Some(&end)));
    }
    where_
}

/// `sql.group_exprs`: the String expression of each `groupBy` key.
pub fn group_exprs(
    signal: Signal,
    keys: &[String],
    resolver: FieldResolver<'_>,
) -> Result<Vec<String>, ConditionError> {
    keys.iter()
        .map(|k| Ok(scalar(resolver(signal, k)?, k, "groupBy")?.sql))
        .collect()
}

/// `sql.scalar`: `field`, refused when it holds a set (`struct.observation.id`).
pub fn scalar(field: Field, name: &str, use_: &str) -> Result<Field, ConditionError> {
    if field.kind == FieldKind::Set {
        return Err(ConditionError::new(
            format!("{name} holds a set of Observation IDs, so it can't be used in {use_}"),
            format!("filter on it instead, e.g. {name} = '<observation id>' (=, !=, IN, NOT IN, LIKE, NOT LIKE, EXISTS)"),
        ));
    }
    Ok(field)
}

/// `str(value)` of a `Func` argument (a bracketed list is a Python tuple).
fn arg_str(arg: &FuncArg) -> String {
    match arg {
        FuncArg::Value(v) => v.py_str(),
        FuncArg::List(items) => {
            let parts: Vec<String> = items.iter().map(Value::py_repr).collect();
            if parts.len() == 1 {
                format!("({},)", parts.join(", "))
            } else {
                format!("({})", parts.join(", "))
            }
        }
    }
}

/// `sql._set_sql`: `struct.observation.id`'s operators.
fn set_sql(node: &FilterNode, f: &Field, params: &Params) -> Result<String, ConditionError> {
    let neg = if node.negated() { "NOT " } else { "" };
    match node {
        FilterNode::Cmp { op, value, .. } if op == "=" || op == "!=" => {
            let test = format!(
                "has({}, {})",
                f.sql,
                params.add(ParamValue::Str(value.py_str()), "String")
            );
            Ok(if op == "!=" {
                format!("NOT {test}")
            } else {
                test
            })
        }
        FilterNode::Cmp { op, value, .. } if op == "LIKE" => Ok(format!(
            "{neg}arrayExists(x -> x LIKE {}, {})",
            params.add(ParamValue::Str(value.py_str()), "String"),
            f.sql
        )),
        FilterNode::In { values, .. } => {
            let members: Vec<String> = values.iter().map(Value::py_str).collect();
            Ok(format!(
                "{neg}hasAny({}, {})",
                f.sql,
                params.add(ParamValue::strs(&members), "Array(String)")
            ))
        }
        FilterNode::Exists { .. } => Ok(format!("{neg}notEmpty({})", f.sql)),
        other => {
            let key = other.key().unwrap_or("");
            Err(ConditionError::new(
                format!("{key} supports =, !=, IN, NOT IN, LIKE, NOT LIKE and EXISTS"),
                format!("write it like {key} = '<observation id>'"),
            ))
        }
    }
}

/// Everything a filter compile reads besides the tree (`filter_sql`'s keyword arguments).
pub struct FilterEnv<'a> {
    pub named_sets: NamedSetLookup<'a>,
    pub resolver: FieldResolver<'a>,
    /// `IN query('Q')`: query name -> its group values; None when the read computed none.
    pub semijoins: Option<&'a HashMap<String, Vec<String>>>,
    pub parser: &'a dyn Parser,
}

/// `sql.filter_sql`: compile a `filter` to a SQL boolean; `"1"` when there's none.
pub fn filter_sql(
    text: Option<&str>,
    signal: Signal,
    params: &Params,
    env: &FilterEnv,
) -> Result<String, Fail> {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return Ok("1".to_string());
    };
    let node = call::filter(env.parser, text)?;
    node_sql(&node, signal, params, env)
}

/// `sql.matches_attribute_value`: whether a filter requires an attribute or resource attribute to
/// equal a non-empty text value, in every branch of an `OR` and not under `NOT`.
pub fn matches_attribute_value(
    text: Option<&str>,
    signal: Signal,
    resolver: FieldResolver<'_>,
    parser: &dyn Parser,
) -> Result<bool, Fail> {
    let Some(text) = text.filter(|t| !t.is_empty()) else {
        return Ok(false);
    };
    let node = call::filter(parser, text)?;
    Ok(matches_value(&node, signal, resolver)?)
}

fn matches_value(
    node: &FilterNode,
    signal: Signal,
    resolver: FieldResolver<'_>,
) -> Result<bool, ConditionError> {
    match node {
        FilterNode::And(items) => {
            for item in items {
                if matches_value(item, signal, resolver)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        FilterNode::Or(items) => {
            for item in items {
                if !matches_value(item, signal, resolver)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        FilterNode::Cmp {
            key,
            op,
            value,
            negated,
        } => {
            if op != "=" || *negated || value.numeric().is_some() {
                return Ok(false);
            }
            if matches!(value, Value::Str(s) if s.is_empty()) {
                return Ok(false);
            }
            let field = resolver(signal, key)?;
            Ok(field.kind == FieldKind::Attribute && field.present_sql.is_none())
        }
        _ => Ok(false),
    }
}

/// `sql._unsupported_node`.
fn unsupported_node(node: &FilterNode) -> ConditionError {
    ConditionError::new(
        format!(
            "the filter element {} isn't supported yet",
            node.class_name()
        ),
        "rewrite the filter with the operators in the guide",
    )
}

/// `sql._node_sql`.
/// `sql._node_sql`. Only the boolean nodes recurse, through this small frame; a leaf compiles in
/// [`leaf_sql`], so a tree of `MAX_AST_DEPTH` levels needs little stack, even unoptimised.
fn node_sql(
    node: &FilterNode,
    signal: Signal,
    params: &Params,
    env: &FilterEnv,
) -> Result<String, Fail> {
    let (items, sep) = match node {
        FilterNode::Or(items) => (items, " OR "),
        FilterNode::And(items) => (items, " AND "),
        FilterNode::Not(item) => {
            let inner = node_sql(item, signal, params, env)?;
            return Ok(format!("NOT ({inner})"));
        }
        leaf => return leaf_sql(leaf, signal, params, env),
    };
    let mut parts = Vec::with_capacity(items.len());
    for item in items {
        parts.push(node_sql(item, signal, params, env)?);
    }
    Ok(format!("({})", parts.join(sep)))
}

#[inline(never)]
fn leaf_sql(
    node: &FilterNode,
    signal: Signal,
    params: &Params,
    env: &FilterEnv,
) -> Result<String, Fail> {
    let (key, negated) = match node {
        FilterNode::Or(_) | FilterNode::And(_) | FilterNode::Not(_) => {
            return node_sql(node, signal, params, env)
        }
        FilterNode::InQuery {
            key,
            query,
            negated,
        } => return semijoin_sql(key, query, *negated, signal, params, env),
        FilterNode::FullText { text } => {
            if signal != Signal::Logs {
                return Err(ConditionError::new(
                    format!(
                        "bare text {} is a full-text search, which only works on logs",
                        str_repr(text)
                    ),
                    format!(
                        "compare a field instead, e.g. status.message CONTAINS {}",
                        str_repr(text)
                    ),
                )
                .into());
            }
            return Ok(format!(
                "positionCaseInsensitive(Body, {}) > 0",
                params.add(ParamValue::Str(text.clone()), "String")
            ));
        }
        FilterNode::Cmp { key, negated, .. }
        | FilterNode::Between { key, negated, .. }
        | FilterNode::In { key, negated, .. }
        | FilterNode::InCatalog { key, negated, .. }
        | FilterNode::Exists { key, negated } => (key, *negated),
        FilterNode::Func { key, .. } => (key, false),
    };
    let f = (env.resolver)(signal, key)?;
    if f.kind == FieldKind::Set {
        return Ok(set_sql(node, &f, params)?);
    }
    let trace_duration = signal == Signal::Traces && key == "duration";
    let neg = if negated { "NOT " } else { "" };
    match node {
        FilterNode::Cmp { op, value, .. } => {
            if ["=", "!=", "<", "<=", ">", ">="].contains(&op.as_str()) {
                let mut num = value.numeric();
                if matches!(f.kind, FieldKind::Number | FieldKind::Time)
                    || (f.kind == FieldKind::Attribute && num.is_some())
                {
                    let n = match num.take() {
                        Some(n) => n,
                        None => match parse_float(&value.py_str()) {
                            Some(n) => n,
                            None => {
                                return Err(ConditionError::new(
                                    format!(
                                        "{key} is numeric, but it's compared with {}",
                                        value.py_repr()
                                    ),
                                    "compare it with a number",
                                )
                                .into())
                            }
                        },
                    };
                    let bound = if trace_duration {
                        exact_float(n, params)
                    } else {
                        params.add(ParamValue::Float(n), "Float64")
                    };
                    return Ok(format!("{} {op} {bound}", f.num_sql));
                }
                let text = match value {
                    Value::Bool(true) => "true".to_string(),
                    Value::Bool(false) => "false".to_string(),
                    Value::Str(s) => enum_text(&f, s),
                    other => other.py_str(),
                };
                return Ok(format!(
                    "{} {op} {}",
                    f.sql,
                    params.add(ParamValue::Str(text), "String")
                ));
            }
            let p = params.add(ParamValue::Str(value.py_str()), "String");
            match op.as_str() {
                "LIKE" => Ok(format!("{neg}({} LIKE {p})", f.sql)),
                "ILIKE" => Ok(format!("{neg}({} ILIKE {p})", f.sql)),
                "REGEXP" => Ok(format!("{neg}match({}, {p})", f.sql)),
                "CONTAINS" => Ok(format!(
                    "{neg}(positionCaseInsensitive({}, {p}) > 0)",
                    f.sql
                )),
                _ => Err(unsupported_node(node).into()),
            }
        }
        FilterNode::Between { low, high, .. } => {
            let (Some(lo), Some(hi)) = (low.numeric(), high.numeric()) else {
                return Err(ConditionError::new(
                    "BETWEEN needs two numbers",
                    format!("write {key} BETWEEN 100 AND 200"),
                )
                .into());
            };
            if trace_duration {
                let a = exact_float(lo, params);
                let b = exact_float(hi, params);
                return Ok(format!("{neg}({} BETWEEN {a} AND {b})", f.num_sql));
            }
            let a = params.add(ParamValue::Float(lo), "Float64");
            let b = params.add(ParamValue::Float(hi), "Float64");
            Ok(format!("{neg}({} BETWEEN {a} AND {b})", f.num_sql))
        }
        FilterNode::In { values, .. } => {
            let nums: Vec<f64> = values.iter().filter_map(Value::numeric).collect();
            let all_numeric = nums.len() == values.len();
            if f.kind == FieldKind::Number
                || (matches!(f.kind, FieldKind::Attribute | FieldKind::Time) && all_numeric)
            {
                if !all_numeric {
                    return Err(ConditionError::new(
                        format!("{key} is numeric, so IN needs numbers"),
                        format!("write {key} IN (500, 503)"),
                    )
                    .into());
                }
                let bound = if trace_duration {
                    exact_floats(&nums, params)
                } else {
                    params.add(ParamValue::floats(&nums), "Array(Float64)")
                };
                return Ok(format!("{neg}has({bound}, {})", f.num_sql));
            }
            let texts: Vec<String> = values
                .iter()
                .map(|v| match v {
                    Value::Bool(true) => "true".to_string(),
                    Value::Bool(false) => "false".to_string(),
                    Value::Str(s) => enum_text(&f, s),
                    other => other.py_str(),
                })
                .collect();
            Ok(format!(
                "{neg}has({}, {})",
                params.add(ParamValue::strs(&texts), "Array(String)"),
                f.sql
            ))
        }
        FilterNode::InCatalog { name, .. } => {
            let members = (env.named_sets)(name)?;
            Ok(format!(
                "{neg}has({}, {})",
                params.add(ParamValue::strs(&members), "Array(String)"),
                f.sql
            ))
        }
        FilterNode::Exists { .. } => {
            if f.kind == FieldKind::Attribute {
                if let Some(present) = &f.present_sql {
                    return Ok(format!("{neg}{present}"));
                }
                // mapname, _, key = f.sql.partition("["); mapContains(mapname, key[:-1])
                let (mapname, rest) = f.sql.split_once('[').unwrap_or((f.sql.as_str(), ""));
                let mut chars = rest.chars();
                chars.next_back();
                return Ok(format!("{neg}mapContains({mapname}, {})", chars.as_str()));
            }
            Ok(format!("{neg}({} != '')", f.sql))
        }
        FilterNode::Func { name, args, .. } => {
            let Some(first) = args.first() else {
                return Err(ConditionError::new(
                    format!("{name}() needs a value after the field"),
                    format!("write {name}({key}, 'value')"),
                )
                .into());
            };
            if name == "hasToken" {
                return Ok(format!(
                    "hasToken({}, {})",
                    f.sql,
                    params.add(ParamValue::Str(arg_str(first)), "String")
                ));
            }
            let arr = format!("JSONExtract({}, 'Array(String)')", f.sql);
            if name == "has" {
                return Ok(format!(
                    "has({arr}, {})",
                    params.add(ParamValue::Str(arg_str(first)), "String")
                ));
            }
            let items: Vec<String> = match first {
                FuncArg::List(values) => values.iter().map(Value::py_str).collect(),
                FuncArg::Value(_) => args.iter().map(arg_str).collect(),
            };
            let func = if name == "hasAny" { "hasAny" } else { "hasAll" };
            Ok(format!(
                "{func}({arr}, {})",
                params.add(ParamValue::strs(&items), "Array(String)")
            ))
        }
        _ => Err(unsupported_node(node).into()),
    }
}

/// `sql._semijoin_sql`: `field [NOT] IN query('Q')`, the field is (or isn't) one of `Q`'s group values.
fn semijoin_sql(
    key: &str,
    query: &str,
    negated: bool,
    signal: Signal,
    params: &Params,
    env: &FilterEnv,
) -> Result<String, Fail> {
    let Some(values) = env.semijoins.and_then(|s| s.get(query)) else {
        return Err(ConditionError::new(
            format!(
                "`IN query({})` needs {query}'s values, and this read didn't compute them",
                str_repr(query)
            ),
            format!(
                "read {query} first; a planned rollup can't serve a semijoin, so it reads raw rows"
            ),
        )
        .into());
    };
    let f = scalar((env.resolver)(signal, key)?, key, "IN query(...)")?;
    let neg = if negated { "NOT " } else { "" };
    if matches!(f.kind, FieldKind::Number | FieldKind::Time) {
        let nums: Vec<f64> = values.iter().filter_map(|v| parse_float(v)).collect();
        let bound = if signal == Signal::Traces && key == "duration" {
            exact_floats(&nums, params)
        } else {
            params.add(ParamValue::floats(&nums), "Array(Float64)")
        };
        return Ok(format!("{neg}has({bound}, {})", f.num_sql));
    }
    let texts: Vec<String> = values.iter().map(|v| enum_text(&f, v)).collect();
    Ok(format!(
        "{neg}has({}, {})",
        params.add(ParamValue::strs(&texts), "Array(String)"),
        f.sql
    ))
}

/// `repr()` of what `agg_sql` was given: the aggregation's text, or its `Agg` node.
fn agg_repr(text: Option<&str>, a: &Agg) -> String {
    match text {
        Some(t) => str_repr(t),
        None => {
            let opt =
                |s: &Option<String>| s.as_deref().map_or_else(|| "None".to_string(), str_repr);
            format!(
                "Agg(func={}, arg={}, order_by={})",
                str_repr(&a.func),
                opt(&a.arg),
                opt(&a.order_by)
            )
        }
    }
}

/// `sql.agg_sql`: an aggregation as SQL, and its function name. `text` is the aggregation's text when
/// Python was given text (for the one message that names it), None when given a parsed `Agg`.
///
/// With `value_expr` the aggregation reduces that expression instead of a field (`perEntity`).
/// `rate()` is `count()` divided by `window_seconds`.
pub fn agg_sql(
    text: Option<&str>,
    a: &Agg,
    signal: Signal,
    window_seconds: f64,
    value_expr: Option<&str>,
    resolver: FieldResolver<'_>,
) -> Result<(String, String), ConditionError> {
    let func = a.func.clone();
    let x: Option<String> = if let Some(expr) = value_expr {
        if a.arg.is_some() {
            return Err(ConditionError::new(
                "with perEntity, the query's aggregation takes no field",
                "write it like max()",
            ));
        }
        Some(expr.to_string())
    } else if let Some(arg) = &a.arg {
        let f = scalar(resolver(signal, arg)?, arg, &format!("{func}()"))?;
        if func == "count_distinct" {
            if matches!(
                f.kind,
                FieldKind::Attribute | FieldKind::String | FieldKind::Kind | FieldKind::Status
            ) {
                return Ok((format!("uniqExactIf({0}, {0} != '')", f.sql), func));
            }
            return Ok((format!("uniqExact({})", f.num_sql), func));
        }
        if arg == "timestamp" && (func == "max" || func == "min") {
            return Ok((
                format!("if(count() = 0, NULL, toUnixTimestamp64Micro({func}(Timestamp)) / 1e6)"),
                func,
            ));
        }
        Some(f.num_sql)
    } else {
        None
    };
    if func == "count" {
        return Ok((
            if value_expr.is_none() {
                "count()"
            } else {
                "toFloat64(count())"
            }
            .to_string(),
            func,
        ));
    }
    if func == "rate" {
        if value_expr.is_some() {
            return Err(ConditionError::new(
                "rate() can't reduce across entities",
                "use max(), min(), avg(), sum(), count() or a percentile such as p95()",
            ));
        }
        return Ok((format!("count() / {}", float_repr(window_seconds)), func));
    }
    let Some(x) = x else {
        return Err(ConditionError::new(
            format!("{func}() needs a field here"),
            format!("write {func}(duration) or another numeric field"),
        ));
    };
    if func == "max_by" {
        let Some(order_by) = &a.order_by else {
            return Err(ConditionError::new(
                "max_by needs an ordering field",
                "write max_by(value_field, ordering_field)",
            ));
        };
        let ordering = scalar(resolver(signal, order_by)?, order_by, "max_by()")?;
        let (order, valid_order) = if order_by == "timestamp" {
            ("Timestamp".to_string(), "isNotNull(Timestamp)".to_string())
        } else {
            let precise = format!(
                "ifNull(toDecimal256OrNull({}, 18), toDecimal256(0, 18))",
                ordering.sql
            );
            (
                format!("tuple({}, {precise})", ordering.num_sql),
                format!("isNotNull({0}) AND isFinite({0})", ordering.num_sql),
            )
        };
        let valid = format!("{valid_order} AND isNotNull({x}) AND isFinite({x})");
        return Ok((
            format!("argMaxOrNullIf({x}, tuple({order}, {x}), {valid})"),
            func,
        ));
    }
    if func == "count_distinct" {
        return Ok((format!("uniqExact({x})"), func));
    }
    if ["sum", "avg", "min", "max"].contains(&func.as_str()) {
        return Ok((format!("{func}OrNull({x})"), func));
    }
    if let Some(level) = percentile_level(&func) {
        return Ok((
            format!("quantileExactOrNull({})({x})", float_repr(level)),
            func,
        ));
    }
    Err(ConditionError::new(
        format!("unsupported aggregation {}", agg_repr(text, a)),
        "use an aggregation from the guide, such as count() or p95(duration)",
    ))
}

/// `sql.having_sql`: `having` as a boolean over the group's aggregates. With `per_entity`, an
/// aggregate written without a field (`max()`) reads the per-entity values (column `ev`).
/// `having_sql`'s `aggregate(func, field, window_seconds)`: how an aggregate is read when not as
/// on raw rows (merged partial aggregates).
pub type Aggregate<'r> = &'r dyn Fn(&str, Option<&str>, f64) -> String;

pub fn having_sql(
    text: &str,
    signal: Signal,
    window_seconds: f64,
    per_entity: bool,
    resolver: FieldResolver<'_>,
    parser: &dyn Parser,
    aggregate: Option<Aggregate<'_>>,
) -> Result<String, Fail> {
    let node = call::having(parser, text)?;
    let env = HavingEnv {
        signal,
        window: window_seconds,
        per_entity,
        resolver,
        aggregate,
    };
    Ok(having_node(&node, &env)?)
}

struct HavingEnv<'r> {
    signal: Signal,
    window: f64,
    per_entity: bool,
    resolver: FieldResolver<'r>,
    aggregate: Option<Aggregate<'r>>,
}

fn having_node(n: &HavingNode, env: &HavingEnv) -> Result<String, ConditionError> {
    let join = |items: &[HavingNode], sep: &str| -> Result<String, ConditionError> {
        let parts = items
            .iter()
            .map(|i| having_node(i, env))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(format!("({})", parts.join(sep)))
    };
    match n {
        HavingNode::Or(items) => join(items, " OR "),
        HavingNode::And(items) => join(items, " AND "),
        HavingNode::Not(item) => Ok(format!("NOT ({})", having_node(item, env)?)),
        HavingNode::HCmp { left, op, right } => {
            let l = having_operand(left, env)?;
            let r = having_operand(right, env)?;
            Ok(format!("({l} {op} {r})"))
        }
        HavingNode::HIn {
            left,
            values,
            negated,
        } => {
            let l = having_operand(left, env)?;
            let listed: Vec<String> = values.iter().map(|v| float_repr(*v)).collect();
            Ok(format!(
                "({}{l} IN ({}))",
                if *negated { "NOT " } else { "" },
                listed.join(", ")
            ))
        }
    }
}

fn having_operand(n: &FormulaNode, env: &HavingEnv) -> Result<String, ConditionError> {
    match n {
        FormulaNode::Num(v) => Ok(float_repr(*v)),
        FormulaNode::Neg(item) => Ok(format!("(-{})", having_operand(item, env)?)),
        FormulaNode::BinOp { op, left, right } => {
            let l = having_operand(left, env)?;
            let r = having_operand(right, env)?;
            Ok(format!("({l} {op} {r})"))
        }
        FormulaNode::HAggRef(agg) => {
            if let Some(aggregate) = env.aggregate {
                return Ok(aggregate(&agg.func, agg.arg.as_deref(), env.window));
            }
            if env.per_entity {
                if let Some(arg) = &agg.arg {
                    return Err(ConditionError::new(
                        format!("with perEntity, having reads the per-entity values, so {}({arg}) can't be used there", agg.func),
                        "write it without a field, e.g. max() > 100, or move a row condition into the filter",
                    ));
                }
            }
            let value_expr = if env.per_entity { Some("ev") } else { None };
            Ok(agg_sql(None, agg, env.signal, env.window, value_expr, env.resolver)?.0)
        }
        FormulaNode::Ref(name) => {
            if name == "value" || name == "__result" {
                return Ok("value".to_string());
            }
            Err(ConditionError::new(
                format!("having refers to {}", str_repr(name)),
                "use the aggregation itself, e.g. count() >= 100",
            ))
        }
        FormulaNode::Call { name, .. } => Err(ConditionError::new(
            format!("unsupported having operand {name}(...)"),
            "compare aggregates and numbers",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Timestamp;

    #[test]
    fn params_number_in_order_and_spans_bound_both_ends() {
        let params = Params::new();
        let t = Timestamp::parse_iso("2026-10-28T10:00:00Z").unwrap();
        let span = Span::window(t, 900).unwrap();
        assert_eq!(
            span_where(&params, &span, "Timestamp", Some(Signal::Logs)),
            vec![
                "Timestamp > {p0:DateTime64(9, 'UTC')}",
                "Timestamp <= {p1:DateTime64(9, 'UTC')}",
                "TimestampTime >= toDateTime({p0:DateTime64(9, 'UTC')})",
                "TimestampTime <= toDateTime({p1:DateTime64(9, 'UTC')})",
            ]
        );
        assert_eq!(
            params.values()[0].1,
            ParamValue::Str("2026-10-28 09:45:00.000000".into())
        );
        assert_eq!(
            exact_float(1.7091, &params),
            "reinterpretAsFloat64({p2:UInt64})"
        );
        assert_eq!(
            params.values()[2].1,
            ParamValue::Int(i128::from(1.7091f64.to_bits()))
        );
    }
}
