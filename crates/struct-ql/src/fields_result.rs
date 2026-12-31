//! A query document's `fields` result (`results`: `_fields` and
//! `_selected_fields`): every field key on the rows a query matches, with its top `limit` values
//! (default 10; count first, then text, a number field's by value), or the fields `select` names,
//! each with its values' counts and shares of the rows matched. One statement counts the pairs in
//! ClickHouse, over today's view and, where there are encodings of the signal, the typed
//! Observation relation together, so a value ranked low in each source can rank first overall. Both
//! a selection and the full listing expand each source once (one `ARRAY JOIN` of every field's
//! pair). A full listing also reads the typed records' resource IDs to keep the join small.
//! Both statements let their grouping and sort spill to disk (`_FIELDS_SPILL`).
//!
//! The helpers that read a row result's rows (`_base_where`, `_row_view`, `_row_settings`, `_field_sql`,
//! `_text`, `num_text`) are here too; the distribution result reads them.

use std::collections::BTreeSet;

use crate::compile::backend::CompileRequest;
use crate::compile::observation::{
    check_capture_metadata_of, metadata_key, TypedRead, CAPTURE_METADATA,
};
use crate::compile::raw::{
    metric_point_view, metric_read_settings, observation_side, source_where,
};
use crate::compile::runner::Runner;
use crate::compile::spans::Span;
use crate::compile::sql::{
    default_resolver, filter_sql, scalar, span_where, FieldResolver, FilterEnv, Params,
};
use crate::contract::{Query, Signal, DEFAULT_FIELDS_VALUES};
use crate::derived::DerivedResolver;
use crate::errors::{Fail, Refusal};
use crate::fields::{
    attribute_map_sql, resource_map_sql, standard, standard_names, view, FieldKind, KIND_VALUES,
    STATUS_VALUES,
};
use crate::interfaces::HistogramSource;
use crate::omap::OMap;
use crate::pyfmt::{float_int_text, float_repr, parse_float, py_round, str_repr};
use crate::results::obj;
use crate::row_results::{column, int};
use crate::value::{ParamValue, Row, RowValue, SettingValue};

/// A row's time as `fields` lists it (`2026-10-28T10:05:00.123456Z`), in SQL.
const TIMESTAMP: &str = "concat(formatDateTime(toDateTime(Timestamp), '%Y-%m-%dT%H:%i:%S', 'UTC'), '.', leftPad(toString(toUnixTimestamp64Micro(Timestamp) % 1000000), 6, '0'), 'Z')";

/// `repr()` of a Python list of text.
fn py_list<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let items: Vec<String> = items.map(str_repr).collect();
    format!("[{}]", items.join(", "))
}

/// `transform(expr, stored, shown, expr)` over an enum's surface names (`_KIND_SURFACE`,
/// `_STATUS_SURFACE`), each list written as Python's `repr` of it.
fn surface_transform(expr: &str, table: &[(&str, &str)]) -> String {
    let stored = py_list(table.iter().map(|(_, stored)| *stored));
    let shown = py_list(table.iter().map(|(surface, _)| *surface));
    format!("transform({expr}, {stored}, {shown}, {expr})")
}

/// `results._text`: the value text `fields` reports, in SQL: whole numbers without a fraction, enums
/// by their surface names.
pub(crate) fn text_sql(kind: FieldKind, expr: &str) -> String {
    match kind {
        FieldKind::Number => format!(
            "if(isFinite({expr}) AND {expr} = trunc({expr}) AND abs({expr}) < 1e15, toString(toInt64({expr})), toString({expr}))"
        ),
        FieldKind::Kind => surface_transform(expr, &KIND_VALUES),
        FieldKind::Status => surface_transform(expr, &STATUS_VALUES),
        _ => expr.to_string(),
    }
}

/// `results.num_text`: a number in `fields` results: an integer without a fraction, otherwise the
/// shortest text that reads back (`repr`).
pub(crate) fn num_text(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 {
        float_int_text(v)
    } else {
        float_repr(v)
    }
}

/// `results._metadata_name`.
fn metadata_name(name: &str) -> &str {
    name.strip_prefix("attributes.").unwrap_or(name)
}

/// `results._base_where`: one source's matching rows. Today's views bound the span here, the typed
/// relation bounds it itself; a metrics query's rows are its metric's points, by their `TimeUnix`.
pub(crate) fn base_where(
    request: &CompileRequest,
    params: &Params,
    typed: Option<&TypedRead>,
) -> Result<Vec<String>, Fail> {
    let q = request.query;
    let Some(m) = q.metric.as_ref().filter(|_| q.signal == Signal::Metrics) else {
        return source_where(request, params, typed, false);
    };
    let mut where_ = span_where(params, &request.span, "TimeUnix", None);
    where_.push(format!(
        "MetricName = {}",
        params.add(ParamValue::Str(m.metric.clone()), "String")
    ));
    let base = |s: Signal, n: &str| match typed {
        Some(t) => t.resolve(s, n),
        None => default_resolver(s, n),
    };
    let derived = DerivedResolver::new(&q.derived, &base, params);
    let resolver = |s: Signal, n: &str| derived.resolve(s, n);
    where_.push(filter_sql(
        q.filter.as_deref(),
        q.signal,
        params,
        &FilterEnv {
            named_sets: request.named_sets,
            resolver: &resolver,
            semijoins: Some(request.semijoins),
            parser: request.parser,
        },
    )?);
    Ok(where_)
}

/// `results._row_view`: the view a row result reads: the signal's, or for metrics the view that
/// holds the query's metric (as `metric_sql` reads it).
pub(crate) fn row_view(runner: &Runner, q: &Query) -> Result<&'static str, Fail> {
    match (q.signal, &q.metric) {
        (Signal::Metrics, Some(m)) => {
            let source = if runner.exponential_histograms.contains(&m.metric) {
                HistogramSource::Exponential
            } else {
                HistogramSource::Explicit
            };
            Ok(metric_point_view(runner.metric_type(&m.metric)?, source))
        }
        (Signal::Metrics, None) => Err(Refusal::invalid(
            "a metrics query without a metric has no view (Python raises KeyError)",
        )
        .into()),
        (signal, _) => Ok(view(signal)),
    }
}

/// `results._row_settings`: a metrics row read's settings, as `metric_sql`'s; none otherwise.
pub(crate) fn row_settings(
    runner: &Runner,
    q: &Query,
    span: Span,
) -> Result<Vec<(String, SettingValue)>, Fail> {
    if q.signal != Signal::Metrics {
        return Ok(Vec::new());
    }
    runner.with_request(q, span, metric_read_settings)
}

/// `results._FIELDS_SPILL`: a fields statement groups every distinct value of every field it reads,
/// then sorts the groups to keep each field's top values; past these sizes the grouping and the sort
/// spill to disk, so a range with many distinct values reads slower instead of failing at the
/// statement's memory limit.
const FIELDS_SPILL: [(&str, i64); 4] = [
    ("max_bytes_before_external_group_by", 200_000_000),
    ("max_bytes_before_external_sort", 100_000_000),
    ("max_bytes_ratio_before_external_sort", 0),
    ("collect_hash_table_stats_during_aggregation", 0),
];

/// The full listing's own settings, which keep it within its memory limit when its grouping
/// spills. The grouping spills when the statement's memory passes `_FIELDS_SPILL`'s size, then
/// reads every spilled file back at once; so the rest of the statement stays small, and so do the
/// files' buffers:
/// - Typed records with tail columns expand into many fields per slot array. Read those in
///   smaller blocks, leaving other reads free to size their blocks by bytes.
/// - ClickHouse's default share of the memory limit (`max_bytes_ratio_before_external_group_by`)
///   would spill at a size the blocks alone pass, a file for every block: off.
/// - The typed relation's joins keep their written order, the records on the left: left to choose,
///   ClickHouse can build its join table from the records, every matching wide record in memory.
///   They join by one hash table: with no sizes measured yet, as on a table's first reads,
///   ClickHouse picks a parallel join, which splits the records into as many more streams, each
///   grouping its own pairs.
/// - The query condition cache reads more of a wide record, and needs more memory, for a statement
///   that reads every matching row once anyway: off.
/// - Each spilled file's buffer is 64 KiB, not 1 MiB: an hour of wide rows can spill a few hundred.
fn listing_settings() -> [(&'static str, SettingValue); 5] {
    [
        ("join_algorithm", SettingValue::Str("hash".into())),
        (
            "max_bytes_ratio_before_external_group_by",
            SettingValue::Int(0),
        ),
        (
            "query_plan_join_swap_table",
            SettingValue::Str("false".into()),
        ),
        ("temporary_files_buffer_size", SettingValue::Int(65_536)),
        ("use_query_condition_cache", SettingValue::Int(0)),
    ]
}

/// `results._trace_count_settings`: a selection's own settings when it counts traces, whose grouping
/// spills a trace ID for each value a trace carries:
/// - It runs on two threads: each holds groups of its own while it groups and while it reads the
///   spilled ones back, and more would take a small server's CPUs from its other reads.
/// - It spills at 250 MB, later than `_FIELDS_SPILL`'s size, so there are fewer files to read back at
///   once, and in blocks of 64 KiB, not 1 MiB. ClickHouse's share of the memory limit is off.
fn trace_count_settings() -> [(&'static str, SettingValue); 4] {
    [
        (
            "max_bytes_before_external_group_by",
            SettingValue::Int(250_000_000),
        ),
        (
            "max_bytes_ratio_before_external_group_by",
            SettingValue::Int(0),
        ),
        ("temporary_files_buffer_size", SettingValue::Int(65_536)),
        ("max_threads", SettingValue::Int(2)),
    ]
}

/// `results._TRACE_SHARE`: which of 128 shares a trace (`t`) is counted in, by its ID's hash. The
/// largest share holds twice as many traces as the smallest: shares of one size would all outgrow
/// their tables at once, taking the memory far past the size where the grouping spills.
const TRACE_SHARE: &str = "toUInt8(128 * log2(1 + cityHash64(t) / 18446744073709551616))";

/// `results._trace_counts_sql`: each (key, value) pair of `pairs` and how many distinct traces
/// (`t`) carry it, `c`.
///
/// ClickHouse counts distinct IDs by holding every one, and can only spill or merge a group whole.
/// A value most spans carry has nearly every trace of the range in its group, so its traces are
/// counted in shares, picked by the ID, and added up. No trace is in two shares, so the sum is exact.
///
/// ClickHouse 26.8 has a new way of grouping (`enable_adaptive_aggregator`) that can pass the size
/// where the grouping spills by 200 MB. Older versions refuse that setting's name, but it doesn't
/// group by a nullable key, so both groupings have one.
fn trace_counts_sql(pairs: &str) -> String {
    format!(
        "SELECT key AS k, v, sum(n) AS c FROM (SELECT toNullable(k) AS key, v, uniqExact(t) AS n FROM ({pairs}) WHERE v != '' GROUP BY key, v, {TRACE_SHARE}) GROUP BY key, v"
    )
}

/// `results._fields_settings`: `{**_row_settings(...), **_FIELDS_SPILL}`.
fn fields_settings(
    runner: &Runner,
    q: &Query,
    span: Span,
) -> Result<Vec<(String, SettingValue)>, Fail> {
    let mut settings: OMap<String, SettingValue> =
        row_settings(runner, q, span)?.into_iter().collect();
    for (name, value) in FIELDS_SPILL {
        settings.insert(name.to_string(), SettingValue::Int(value));
    }
    Ok(settings.into_vec())
}

/// `results._field_sql`: a field's SQL (a number's numeric expression) and kind; a set is refused.
pub(crate) fn field_sql(
    signal: Signal,
    name: &str,
    resolver: FieldResolver,
) -> Result<(String, FieldKind), Fail> {
    let f = scalar(resolver(signal, name)?, name, "select or order")?;
    Ok(if f.kind == FieldKind::Number {
        (f.num_sql, f.kind)
    } else {
        (f.sql, f.kind)
    })
}

/// `" OR ".join(f"startsWith(key, '{h}')" for h in HIDDEN_KEYS)`: the keys the scope holds back,
/// as a SQL test of `key`; None when it holds back none.
fn hidden_sql(scope: &crate::scope::ReadScope) -> Option<String> {
    let tests: Vec<String> = scope
        .hidden
        .iter()
        .map(|h| format!("startsWith(key, {})", crate::scope::sql_string(h)))
        .collect();
    (!tests.is_empty()).then(|| tests.join(" OR "))
}

/// A map without the keys the scope holds back.
fn listed_map(map: &str, hidden: Option<&str>) -> String {
    match hidden {
        Some(h) => format!("mapFilter((key, value) -> NOT ({h}), {map})"),
        None => map.to_string(),
    }
}

/// The values `map[key]` reads for each of `mapKeys(map)`, in their order: the map's values,
/// unless a key repeats, when each repeat reads its key's first value. Looking a key up copies the
/// whole map, once for each key of the row. So a row with a repeated key sorts its pairs instead,
/// the repeats of a key together in their order; each repeat takes the value before it, and the
/// values go back to their places. Only such a row is read that way.
fn key_values(map: &str) -> String {
    let (keys, values) = (format!("mapKeys({map})"), format!("mapValues({map})"));
    format!(
        "if(arrayUniq({keys}) = length({keys}), {values}, arrayMap(pairs -> \
         arraySort((value, place) -> place, arrayFill(pair -> pair.2 = 1, pairs).4, pairs.3), \
         [arraySort(arrayZip({keys}, arrayEnumerateUniq({keys}), arrayEnumerate({keys}), {values}))])[1])"
    )
}

/// `str(value)` of a ClickHouse String column.
fn py_text(row: &Row, name: &str) -> Result<String, Fail> {
    column(row, name)?
        .py_str()
        .map_err(|e| Refusal::invalid(format!("column {name}: {}", e.0)).into())
}

/// `float(text)` of a number field's value text.
fn py_float(text: &str) -> Result<f64, Fail> {
    parse_float(text).ok_or_else(|| {
        Refusal::invalid(format!(
            "could not convert string to float: {} (Python raises ValueError)",
            str_repr(text)
        ))
        .into()
    })
}

/// `q.limit or DEFAULT_FIELDS_VALUES`: the values listed per field.
fn per_field(q: &Query) -> i64 {
    q.limit.filter(|l| *l != 0).unwrap_or(DEFAULT_FIELDS_VALUES)
}

/// One listed value: its count, its number (a number field's) and its text.
type Counted = (i128, f64, String);

/// `values.sort(key=lambda cv: (-cv[0], cv[1]))`: count descending, then the number ascending,
/// stably. NaN compares as neither less nor more, which Python's sort answers by its merge order,
/// so a number field with a NaN among other values is refused.
fn sort_numbers(values: &mut [Counted]) -> Result<(), Fail> {
    if values.len() > 1 && values.iter().any(|(_, n, _)| n.is_nan()) {
        return Err(Refusal::unsupported(
            "a NaN among a number field's listed values (Python's sort order with NaN)",
        )
        .into());
    }
    values.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    Ok(())
}

/// The most a count can be for `c / matched` to read as Python's exact division of two integers:
/// both are then exact doubles, and one IEEE division is correctly rounded.
const EXACT_COUNT: i128 = 1 << 53;

/// `round(c / matched, 4) if matched else 0.0`.
fn share(c: i128, matched: i128) -> Result<f64, Fail> {
    if matched == 0 {
        return Ok(0.0);
    }
    // A range, not `abs()`: a reply's count can be any `i128`, `i128::MIN` too.
    let exact = -EXACT_COUNT..=EXACT_COUNT;
    if !exact.contains(&c) || !exact.contains(&matched) {
        return Err(Refusal::unsupported(
            "a count past 2^53 in a share (Python divides the integers exactly)",
        )
        .into());
    }
    py_round(c as f64 / matched as f64, 4)
        .ok_or_else(|| Refusal::invalid("round() to 4 places").into())
}

/// `results._fields`: every field key on the rows `q` matches in `span` and its top values, or with
/// `select` only those fields ([`selected_fields`]). On metrics the rows are the points of the query's
/// metric; a metric with no recorded type has no values. `traces`: `count: "traces"`, a value's
/// count is the distinct trace ids of the rows that carry it.
pub(crate) async fn fields(
    runner: &mut Runner,
    q: &Query,
    span: Span,
    traces: bool,
) -> Result<RowValue, Fail> {
    if let Some(m) = q.metric.as_ref().filter(|_| q.signal == Signal::Metrics) {
        if !runner.metric_types.contains_key(&m.metric) {
            let Some(select) = &q.select else {
                return Ok(obj(vec![("fields", RowValue::Map(Vec::new()))]));
            };
            let empty: OMap<String, RowValue> = select
                .iter()
                .map(|name| (name.clone(), RowValue::Array(Vec::new())))
                .collect();
            return Ok(obj(vec![
                ("fields", RowValue::Map(empty.clone().into_vec())),
                ("matched", RowValue::Int(0)),
                ("top", RowValue::Map(empty.into_vec())),
            ]));
        }
    }
    if let Some(names) = &q.select {
        return selected_fields(runner, q, span, names, traces).await;
    }
    let per_field = per_field(q);
    let params = Params::new();
    let numbers: BTreeSet<&str> = standard_names(q.signal)
        .iter()
        .copied()
        .filter(|k| standard(q.signal, k).is_some_and(|f| f.kind == FieldKind::Number))
        .collect();
    let (sql, reads_tail) = listing_sql(runner, q, span, &params, traces, &numbers, per_field)?;
    let mut settings: OMap<String, SettingValue> =
        fields_settings(runner, q, span)?.into_iter().collect();
    for (name, value) in listing_settings() {
        settings.insert(name.to_string(), value);
    }
    if reads_tail {
        settings.insert("max_block_size".into(), SettingValue::Int(1024));
    }
    let settings = settings.into_vec();
    let rows = runner.execute(sql, params.into_values(), &settings).await?;
    let mut counted: OMap<String, Vec<Counted>> = OMap::new();
    let mut cut: BTreeSet<String> = BTreeSet::new();
    for r in &rows {
        let (k, v) = (py_text(r, "k")?, py_text(r, "v")?);
        counted.setdefault(k.clone(), Vec::new());
        if r.get("m").is_some_and(RowValue::truthy) {
            continue;
        }
        let Some(values) = counted.get_mut(&k) else {
            continue;
        };
        if i128::try_from(values.len()).unwrap_or(i128::MAX) == i128::from(per_field) {
            // ClickHouse reads one value past the limit, to say the field had more.
            cut.insert(k);
            continue;
        }
        let c = int(r, "c")?;
        if numbers.contains(k.as_str()) {
            let n = py_float(&v)?;
            values.push((c, n, num_text(n)));
        } else {
            values.push((c, 0.0, v));
        }
    }
    let mut listed: Vec<(String, Vec<Counted>)> = counted.into_vec();
    for (k, values) in listed.iter_mut() {
        if numbers.contains(k.as_str()) {
            sort_numbers(values)?;
        }
    }
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    let fields: Vec<(String, RowValue)> = listed
        .into_iter()
        .map(|(k, values)| {
            let texts = values
                .into_iter()
                .map(|(_, _, v)| RowValue::Str(v))
                .collect();
            (k, RowValue::Array(texts))
        })
        .collect();
    let mut items = vec![("fields", RowValue::Map(fields))];
    if !cut.is_empty() {
        items.push(("truncated", RowValue::Bool(true)));
        items.push((
            "truncatedFields",
            RowValue::Array(cut.into_iter().map(RowValue::Str).collect()),
        ));
    }
    Ok(obj(items))
}

/// The full listing's statement: each (key, value) pair of every matching row counted, `per_field`
/// values per key, one more to say a key had more.
fn listing_sql(
    runner: &Runner,
    q: &Query,
    span: Span,
    params: &Params,
    traces: bool,
    numbers: &BTreeSet<&str>,
    per_field: i64,
) -> Result<(String, bool), Fail> {
    let count = if traces { "uniqExact(t)" } else { "count()" };
    // A number's ties order by value: its returned text doesn't sort as ClickHouse's does.
    let by_value = if numbers.is_empty() {
        String::new()
    } else {
        let keys: Vec<String> = numbers.iter().map(|k| format!("'{k}'")).collect();
        format!(
            "if(k IN ({}), toFloat64OrZero(v), 0) ASC, ",
            keys.join(", ")
        )
    };
    let limit = i128::from(per_field) + 1;
    runner.with_request(q, span, |request| {
        let typed = observation_side(request, params, None)?;
        let today = listing_pairs(runner, request, params, None, traces)?;
        let Some(typed) = typed else {
            return Ok((format!(
                "SELECT k, v, {count} AS c FROM ({today}) WHERE v != '' GROUP BY k, v ORDER BY k ASC, c DESC, {by_value}v ASC LIMIT {limit} BY k"
            ), false));
        };
        let typed = typed.for_field_listing();
        let typed_pairs = listing_pairs(runner, request, params, Some(&typed), traces)?;
        let t = if traces { ", t" } else { "" };
        // A key listed without values (m = 1) sorts after its values, so it never takes one of them.
        Ok((format!(
            "SELECT k, v, m, {count} AS c FROM (SELECT k, v, toUInt8(0) AS m{t} FROM ({today}) UNION ALL {typed_pairs}) WHERE v != '' OR m = 1 GROUP BY k, v, m ORDER BY k ASC, m ASC, c DESC, {by_value}v ASC LIMIT {limit} BY k"
        ), typed.tail()))
    })
}

/// `_fields`' `pairs`: one source's (key, value) pairs, every pair of a row from one `ARRAY JOIN` of
/// its standard fields, its attribute and resource maps (hidden keys left out) and its time (not a
/// metric point's); a standard field without a value reads `''`, which isn't counted. On the typed
/// relation, refs and field states are listed by key only (`m` 1).
fn listing_pairs(
    runner: &Runner,
    request: &CompileRequest,
    params: &Params,
    typed: Option<&TypedRead>,
    traces: bool,
) -> Result<String, Fail> {
    let q = request.query;
    let where_ = base_where(request, params, typed)?.join(" AND ");
    let table = match typed {
        Some(_) => TypedRead::RELATION,
        None => row_view(runner, q)?,
    };
    let trace = if traces { ", TraceId AS t" } else { "" };
    let mut standard_fields: Vec<(&str, String, String)> = Vec::new();
    for k in standard_names(q.signal) {
        let Some(f) = standard(q.signal, k) else {
            continue;
        };
        // A row's own id has no top values; a set is never listed by value.
        if matches!(f.kind, FieldKind::Time | FieldKind::Set) || *k == "id" {
            continue;
        }
        let expr = if f.kind == FieldKind::Number {
            f.num_sql
        } else {
            f.sql
        };
        let text = text_sql(f.kind, &expr);
        standard_fields.push((k, expr, text));
    }
    let hidden = hidden_sql(&runner.scope);
    let attrs = listed_map(&attribute_map_sql(q.signal), hidden.as_deref());
    let resource = listed_map(&resource_map_sql(), hidden.as_deref());
    // The typed relation's third element, `m`: refs and field states are listed by key only.
    let (attr_value, attr_m, m, m_col) = match typed {
        Some(_) => {
            let metadata: Vec<String> = CAPTURE_METADATA.iter().map(|m| format!("'{m}'")).collect();
            let metadata = metadata.join(", ");
            (
                format!("if(key IN ({metadata}), '', value)"),
                format!(", toUInt8(key IN ({metadata}))"),
                ", toUInt8(0)",
                ", pair.3 AS m",
            )
        }
        None => ("value".to_string(), String::new(), "", ""),
    };
    let mut listed: Vec<String> = standard_fields
        .iter()
        .map(|(k, expr, text)| format!("tuple('{k}', if(isNotNull({expr}), {text}, ''){m})"))
        .collect();
    if q.signal != Signal::Metrics {
        // a point's time isn't a metrics field
        listed.push(format!("tuple('timestamp', {TIMESTAMP}{m})"));
    }
    let pairs = format!(
        "arrayConcat([{}], arrayMap((key, value) -> tuple(concat('attributes.', key), {attr_value}{attr_m}), mapKeys({attrs}), {}), arrayMap((key, value) -> tuple(concat('resource.', key), value{m}), mapKeys({resource}), {}))",
        listed.join(", "),
        key_values(&attrs),
        key_values(&resource)
    );
    let sql = format!(
        "SELECT pair.1 AS k, pair.2 AS v{m_col}{trace} FROM {table} ARRAY JOIN {pairs} AS pair WHERE {where_}"
    );
    match typed {
        Some(typed) => typed.bind(&sql, params),
        None => Ok(sql),
    }
}

/// `results._selected_fields`: `select`'s fields, in its order, each with its top values, their
/// counts and their shares of `matched` (the rows the query matches); a field with no values has
/// none. Each field reads what a filter on its name reads. Keys in the statement are the names'
/// positions and `''` the matched-row count, so no name is quoted into the SQL; each source is
/// scanned once for every field and the count. Refs and field states on typed records have no
/// values (`existsOnlyFields`).
async fn selected_fields(
    runner: &mut Runner,
    q: &Query,
    span: Span,
    names: &[String],
    traces: bool,
) -> Result<RowValue, Fail> {
    let parser = runner.parser.clone();
    check_capture_metadata_of(q, runner.observations.as_deref(), &*parser, None, names)?;
    let per_field = per_field(q);
    let params = Params::new();
    let mut numbers: BTreeSet<usize> = BTreeSet::new();
    let source = {
        let reader: &Runner = runner;
        reader.with_request(q, span, |request| {
            let typed = observation_side(request, &params, None)?;
            let today =
                selected_pairs(reader, request, &params, None, names, traces, &mut numbers)?;
            let Some(typed) = typed else {
                return Ok(today);
            };
            let typed_pairs = selected_pairs(
                reader,
                request,
                &params,
                Some(&typed),
                names,
                traces,
                &mut numbers,
            )?;
            Ok(format!("{today} UNION ALL {typed_pairs}"))
        })?
    };
    // A number's ties order by value, which ClickHouse can cut on exactly; its returned text
    // (1.5e-05 where ClickHouse writes 0.000015) doesn't sort as ClickHouse's text does.
    let by_value = if numbers.is_empty() {
        String::new()
    } else {
        let keys: Vec<String> = numbers.iter().map(|i| format!("'{i}'")).collect();
        format!(
            "if(k IN ({}), toFloat64OrZero(v), 0) ASC, ",
            keys.join(", ")
        )
    };
    let counted = if traces {
        trace_counts_sql(&source)
    } else {
        format!("SELECT k, v, count() AS c FROM ({source}) WHERE v != '' GROUP BY k, v")
    };
    let sql = format!(
        "{counted} ORDER BY k ASC, c DESC, {by_value}v ASC LIMIT {} BY k",
        i128::from(per_field) + 1
    );
    let mut settings: OMap<String, SettingValue> =
        fields_settings(runner, q, span)?.into_iter().collect();
    if traces {
        for (name, value) in trace_count_settings() {
            settings.insert(name.to_string(), value);
        }
    }
    let rows = runner
        .execute(sql, params.into_values(), &settings.into_vec())
        .await?;
    let mut matched: i128 = 0;
    let mut cut: BTreeSet<usize> = BTreeSet::new();
    let mut counted: Vec<Vec<Counted>> = vec![Vec::new(); names.len()];
    for r in &rows {
        let (k, v, c) = (py_text(r, "k")?, py_text(r, "v")?, int(r, "c")?);
        if k.is_empty() {
            matched = c;
            continue;
        }
        let i = RowValue::Str(k.clone())
            .py_int()
            .ok()
            .and_then(|i| usize::try_from(i).ok())
            .filter(|i| *i < names.len())
            .ok_or_else(|| {
                Refusal::invalid(format!(
                    "a listed key {} names no selected field (Python raises)",
                    str_repr(&k)
                ))
            })?;
        let Some(values) = counted.get_mut(i) else {
            continue;
        };
        if i128::try_from(values.len()).unwrap_or(i128::MAX) == i128::from(per_field) {
            // one value past the limit says the field had more
            cut.insert(i);
            continue;
        }
        if numbers.contains(&i) {
            let n = py_float(&v)?;
            values.push((c, n, num_text(n)));
        } else {
            values.push((c, 0.0, v));
        }
    }
    for i in &numbers {
        if let Some(values) = counted.get_mut(*i) {
            sort_numbers(values)?;
        }
    }
    let mut top: OMap<String, Vec<RowValue>> = OMap::new();
    let mut fields: OMap<String, Vec<RowValue>> = OMap::new();
    for (name, values) in names.iter().zip(&counted) {
        let mut listed = Vec::with_capacity(values.len());
        let mut texts = Vec::with_capacity(values.len());
        for (c, _, v) in values {
            listed.push(obj(vec![
                ("value", RowValue::Str(v.clone())),
                ("count", RowValue::Int(*c)),
                ("share", RowValue::Float(share(*c, matched)?)),
            ]));
            texts.push(RowValue::Str(v.clone()));
        }
        top.insert(name.clone(), listed);
        fields.insert(name.clone(), texts);
    }
    let map = |m: OMap<String, Vec<RowValue>>| {
        RowValue::Map(
            m.into_vec()
                .into_iter()
                .map(|(k, v)| (k, RowValue::Array(v)))
                .collect(),
        )
    };
    let mut items = vec![
        ("fields", map(fields)),
        ("matched", RowValue::Int(matched)),
        ("top", map(top)),
    ];
    if !cut.is_empty() {
        items.push(("truncated", RowValue::Bool(true)));
        items.push((
            "truncatedFields",
            RowValue::Array(
                cut.iter()
                    .filter_map(|i| names.get(*i))
                    .map(|n| RowValue::Str(n.clone()))
                    .collect(),
            ),
        ));
    }
    let typed_signal = runner
        .observations
        .as_ref()
        .is_some_and(|c| !c.of(q.signal).is_empty());
    if typed_signal {
        let exists_only: Vec<RowValue> = names
            .iter()
            .filter(|n| metadata_key(q.signal, n).is_some())
            .map(|n| RowValue::Str(n.clone()))
            .collect();
        if !exists_only.is_empty() {
            items.push(("existsOnlyFields", RowValue::Array(exists_only)));
        }
    }
    Ok(obj(items))
}

/// `_selected_fields`' `pairs`: one scan of a source: each matching row's (position, value) pairs
/// and `('', '1')` for the row itself, from one `ARRAY JOIN`; a field without a value reads `''`,
/// which isn't counted. The fields are read after the rows' bounds, each through a resolver of its
/// own source (a derived field binds its parameters there).
fn selected_pairs(
    runner: &Runner,
    request: &CompileRequest,
    params: &Params,
    typed: Option<&TypedRead>,
    names: &[String],
    traces: bool,
    numbers: &mut BTreeSet<usize>,
) -> Result<String, Fail> {
    let q = request.query;
    let where_ = base_where(request, params, typed)?.join(" AND ");
    let table = match typed {
        Some(_) => TypedRead::RELATION,
        None => row_view(runner, q)?,
    };
    let mut listed: Vec<String> = selected_exprs(q, params, typed, names, numbers)?
        .iter()
        .enumerate()
        .map(|(i, (expr, text))| {
            if expr == "NULL" {
                format!("tuple('{i}', '')")
            } else {
                format!("tuple('{i}', if(isNotNull({expr}), {text}, ''))")
            }
        })
        .collect();
    listed.push("tuple('', '1')".to_string());
    let trace = if traces { ", TraceId AS t" } else { "" };
    let sql = format!(
        "SELECT pair.1 AS k, pair.2 AS v{trace} FROM {table} ARRAY JOIN [{}] AS pair WHERE {where_}",
        listed.join(", ")
    );
    match typed {
        None => Ok(sql),
        Some(typed) => typed.bind(&sql, params),
    }
}

/// `_selected_fields`' `read`: each selected field's (SQL, value text) on one source; a row's time
/// as `fields` lists it (not a metric point's), and refs and field states on the typed relation
/// as no value. Notes which positions hold numbers.
fn selected_exprs(
    q: &Query,
    params: &Params,
    typed: Option<&TypedRead>,
    names: &[String],
    numbers: &mut BTreeSet<usize>,
) -> Result<Vec<(String, String)>, Fail> {
    let base = |s: Signal, n: &str| match typed {
        Some(t) => t.resolve(s, n),
        None => default_resolver(s, n),
    };
    let derived = DerivedResolver::new(&q.derived, &base, params);
    let resolver = |s: Signal, n: &str| derived.resolve(s, n);
    let mut out = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        if name == "timestamp" && q.signal != Signal::Metrics {
            out.push(("Timestamp".to_string(), TIMESTAMP.to_string()));
            continue;
        }
        if typed.is_some() && CAPTURE_METADATA.contains(&metadata_name(name)) {
            out.push(("NULL".to_string(), "''".to_string()));
            continue;
        }
        let (expr, kind) = field_sql(q.signal, name, &resolver)?;
        if kind == FieldKind::Number {
            numbers.insert(i);
        }
        let text = text_sql(kind, &expr);
        out.push((expr, text));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_texts_read_as_python_s() {
        assert_eq!(
            text_sql(FieldKind::Status, "StatusCode"),
            "transform(StatusCode, ['Error', 'Ok', 'Unset'], ['error', 'ok', 'unset'], StatusCode)"
        );
        assert_eq!(
            text_sql(FieldKind::Kind, "SpanKind"),
            "transform(SpanKind, ['Server', 'Client', 'Internal', 'Producer', 'Consumer', 'Unspecified'], ['server', 'client', 'internal', 'producer', 'consumer', 'unspecified'], SpanKind)"
        );
        assert_eq!(text_sql(FieldKind::Attribute, "a0"), "a0");
        // num_text: str(int(v)) for a whole number, else repr(v).
        assert_eq!(num_text(75.0), "75");
        assert_eq!(num_text(-0.0), "0");
        assert_eq!(num_text(75.616), "75.616");
        assert_eq!(num_text(1.5e-05), "1.5e-05");
        assert_eq!(num_text(1e16), "10000000000000000");
        assert_eq!(num_text(f64::INFINITY), "inf");
        assert_eq!(num_text(f64::NAN), "nan");
    }

    #[test]
    fn shares_round_as_python_does() {
        // round(c / matched, 4), from Python.
        for (c, matched, want) in [
            (13, 39, 0.3333),
            (33, 39, 0.8462),
            (6, 39, 0.1538),
            (1, 39, 0.0256),
            (1, 32, 0.0312), // 0.03125, a tie: half to even
            (3, 32, 0.0938), // 0.09375, a tie: half to even
            (2, 3, 0.6667),
            (5, 5, 1.0),
            (7, 0, 0.0),
        ] {
            assert_eq!(
                share(c, matched).unwrap().to_bits(),
                f64::to_bits(want),
                "{c}/{matched}"
            );
        }
        assert!(share(1 << 60, 3).is_err());
        // Either end of i128, in either place: refused, never a panic.
        for (c, matched) in [
            (i128::MIN, 3),
            (3, i128::MIN),
            (i128::MAX, 3),
            (3, i128::MAX),
        ] {
            assert!(share(c, matched).is_err(), "{c}, {matched}");
        }
        assert_eq!(share(-5, 10).unwrap().to_bits(), (-0.5f64).to_bits());
    }

    #[test]
    fn numbers_sort_by_count_then_value_stably() {
        let mut values: Vec<Counted> = vec![
            (1, 194.939, "194.939".into()),
            (3, 2.0, "2".into()),
            (1, 0.0, "0".into()),
            (3, -1.0, "-1".into()),
        ];
        sort_numbers(&mut values).unwrap();
        let texts: Vec<&str> = values.iter().map(|(_, _, t)| t.as_str()).collect();
        assert_eq!(texts, ["-1", "2", "0", "194.939"]);
        let mut with_nan: Vec<Counted> = vec![(1, f64::NAN, "nan".into()), (1, 0.0, "0".into())];
        assert!(sort_numbers(&mut with_nan).is_err());
        let mut one_nan: Vec<Counted> = vec![(1, f64::NAN, "nan".into())];
        assert!(sort_numbers(&mut one_nan).is_ok());
    }
}
