//! The raw backend: a query against the telemetry views
//! (`traces`, `logs`, `metrics_*`) and, where there are Observation encodings, the typed
//! Observation rows beside them.
//!
//! Ported: `RawBackend.compile` (with its Observation side: `observation_side`, `Projection`,
//! `both_sources` and `both_event_sql`), `event_sql` with time buckets and without top groups,
//! `metric_sql` (its gauge, counter, explicit and exponential histogram and extremes reads, per
//! bucket and per series), `metric_types_sql`, `metric_type_fits`, `metric_point_view`,
//! `metric_read_settings`, `new_rows_sql` and `typed_new_rows_sql` (each new row),
//! `compile_partial` and `partial_sql` (rollup segments), `histogram_distribution_sql` (a
//! histogram metric's `distribution` result), and `typed_branch` with the language catalog's
//! `_typed_source` (`catalog_typed_branch`).
//!
//! The SQL text is Python's character for character, newlines and indentation included.

use crate::compile::backend::{CompileRequest, CompiledQuery, RowShape, RAW};
use crate::compile::observation::{
    check_capture_metadata, id_equalities, pruning, skip_reason, TypedRead,
};
use crate::compile::spans::DT64;
use crate::compile::sql::{
    agg_sql, default_resolver, filter_sql, group_exprs, having_sql, matches_attribute_value,
    scalar, span_where, FieldResolver, FilterEnv, Params, EMPTY_WINDOW_ZERO,
};
use crate::contract::{MetricAggregation, MetricTime, Signal};
use crate::derived::DerivedResolver;
use crate::errors::{ConditionError, Fail, Refusal};
use crate::fields::{resolve, standard, view, Field, FieldKind};
use crate::interfaces::{EmptyCount, HistogramSource, MetricType};
use crate::parse::{percentile_level, FilterNode, Value};
use crate::parser::call;
use crate::pyfmt::{float_repr, str_repr};
use crate::time::Timestamp;
use crate::value::{ParamValue, SettingValue};

/// ClickHouse client default for a compiled aggregate that reads OTel attribute maps.
/// Through the views, subscripts and key tests can materialize the whole map. At the default
/// block size that can allocate 64 MiB per parallel reader, before the aggregate's own
/// state. Use one granule (8,192 rows) by default. Exact percentiles retain the input
/// values, and a block of wide span maps can still allocate 32 MiB per reader at that
/// size. Halve it for those trace reads. Every row still contributes under the same limits.
///
/// Raw and mixed aggregates bind time with pN. Rollup segments bind it with sNpN.
/// Leave DISTINCT semijoin keys, bounded tables, estimates and explicit sizes alone.
/// Keep in sync with the Python ClickHouse client.
pub fn attribute_aggregate_block_size(
    sql: &str,
    settings: &[(String, String)],
) -> Option<&'static str> {
    let source = attribute_aggregate_source(sql, settings)?;
    let exact_trace = source == "traces" && sql.contains("quantileExactOrNull(");
    Some(if exact_trace { "4096" } else { "8192" })
}

/// The raw view eligible for [`attribute_aggregate_block_size`]. The evaluator uses the same
/// decision for its read outcome, so the label is a fixed name and never text from the query.
pub fn attribute_aggregate_source<T>(sql: &str, settings: &[(String, T)]) -> Option<&'static str> {
    if !sql.starts_with("SELECT ")
        || sql.starts_with("SELECT DISTINCT ")
        || !sql.contains(" AS value FROM ")
        || sql.contains(" LIMIT ")
        || !sql.contains(":DateTime64(9, 'UTC')}")
        || settings.iter().any(|(name, _)| name == "max_block_size")
    {
        return None;
    }
    // Today's view tests its time first, or, in a statement over typed records too, the event
    // or span name the filter requires and then its time.
    let direct = |source: &str, name: &str| {
        sql.split_once(source).is_some_and(|(_, rest)| {
            let rest = rest
                .strip_prefix(name)
                .and_then(|r| r.strip_prefix(" = {p"))
                .and_then(|r| {
                    r.trim_start_matches(|c: char| c.is_ascii_digit())
                        .strip_prefix(":String} AND ")
                })
                .unwrap_or(rest);
            rest.starts_with("Timestamp > {p") || rest.starts_with("Timestamp >= {p")
        })
    };
    if direct(" FROM traces WHERE ", "SpanName")
        && (sql.contains("SpanAttributes['") || sql.contains("mapContains(SpanAttributes, '"))
    {
        Some("traces")
    } else if direct(" FROM logs WHERE ", "EventName")
        && (sql.contains("LogAttributes['") || sql.contains("mapContains(LogAttributes, '"))
    {
        Some("logs")
    } else {
        None
    }
}

/// `raw.RawBackend.compile`: every query shape against the raw views, including typed records.
pub fn compile(request: &CompileRequest) -> Result<CompiledQuery, Fail> {
    let q = request.query;
    if q.signal == Signal::Metrics {
        return compile_metric(request, false).map(|(read, _)| read);
    }
    let params = Params::new();
    let mut typed = observation_side(request, &params, None)?;
    let guard = if let Some(typed) = &mut typed {
        if q.signal == Signal::Traces {
            typed.pin_filter_order();
        }
        required_log_key(request, typed)?
    } else {
        None
    };
    let use_key_index = guard.is_some();
    let sql = match &typed {
        None => match scalar_log_sql(request, &params)? {
            Some(sql) => sql,
            None => event_sql(request, &params)?,
        },
        Some(typed) => mixed_aggregate(request, &params, typed, guard)?,
    };
    // Keep map bloom indexes usable. A required key or value can rule out a
    // granule before ClickHouse reads wide maps for filtering or grouping.
    let settings = if use_key_index {
        vec![(ATTRIBUTE_FILTER_SETTING.to_string(), SettingValue::Int(0))]
    } else if (typed.is_some() || !q.group_by.is_empty())
        && q.signal == Signal::Traces
        && q.aggregation.is_some()
        && q.derived.is_empty()
    {
        attribute_filter_settings(request, Signal::Traces)?
    } else if body_token_count(request)? {
        vec![("max_block_size".into(), SettingValue::Int(8192))]
    } else {
        Vec::new()
    };
    let mut settings = settings;
    if typed.as_ref().is_some_and(TypedRead::pinned) {
        settings.push((PINNED_ORDER.to_string(), SettingValue::Int(0)));
    }
    Ok(CompiledQuery {
        sql,
        parameters: params.into_values(),
        shape: RowShape::Value,
        source: RAW.into(),
        query: q.name.clone(),
        set_reads: Vec::new(),
        settings,
    })
}

/// A token can be rare but present in every granule. Bound the log bodies a reader
/// materializes at once for this scalar count, leaving token matching and indexing intact.
fn body_token_count(request: &CompileRequest) -> Result<bool, Fail> {
    use crate::parse::{FilterNode, FuncArg, Value};

    let q = request.query;
    if q.signal != Signal::Logs
        || q.aggregation.as_deref() != Some("count()")
        || !q.group_by.is_empty()
        || q.per_entity.is_some()
        || q.having.is_some()
        || !q.derived.is_empty()
        || q.top.is_some()
        || q.limit.is_some()
        || request.step.is_some()
        || request.top.is_some()
    {
        return Ok(false);
    }
    let Some(text) = q.filter_text() else {
        return Ok(false);
    };
    Ok(matches!(call::filter(request.parser, text)?,
        FilterNode::Func { name, key, args } if name == "hasToken" && key == "body"
            && matches!(args.as_slice(), [FuncArg::Value(Value::Str(token))] if !token.is_empty())
    ))
}

/// `raw.COMPLETED_SPAN_PREDICATE`: built-in span aggregates count completed spans only (D-r16).
pub const COMPLETED_SPAN_PREDICATE: &str = "CaptureCompletion != 'incomplete'";

fn filter_env<'a>(request: &'a CompileRequest, resolver: FieldResolver<'a>) -> FilterEnv<'a> {
    FilterEnv {
        named_sets: request.named_sets,
        resolver,
        semijoins: Some(request.semijoins),
        parser: request.parser,
    }
}

/// `raw._source_where`: one source's rows of the query: the span (inside the typed relation, on
/// `Timestamp` only), the filter read through that source's resolver, and on traces the
/// completed-span rule.
pub fn source_where(
    request: &CompileRequest,
    params: &Params,
    typed: Option<&TypedRead>,
    completed: bool,
) -> Result<Vec<String>, Fail> {
    let q = request.query;
    let mut where_ = match typed {
        Some(_) => Vec::new(),
        None => span_where(params, &request.span, "Timestamp", Some(q.signal)),
    };
    let typed_resolver = |s: Signal, n: &str| match typed {
        Some(t) => t.resolve(s, n),
        None => default_resolver(s, n),
    };
    let derived = DerivedResolver::new(&q.derived, &typed_resolver, params);
    let resolver = |s: Signal, n: &str| derived.resolve(s, n);
    where_.push(filter_sql(
        q.filter.as_deref(),
        q.signal,
        params,
        &filter_env(request, &resolver),
    )?);
    if q.signal == Signal::Traces && completed {
        where_.push(COMPLETED_SPAN_PREDICATE.to_string());
    }
    if let Some(typed) = typed {
        where_.extend(typed.outer_bounds(params));
    }
    Ok(where_)
}

/// The setting that makes ClickHouse test a statement's conditions in the order it writes them.
/// Every trace read over typed spans and today's traces sets it, so that the encoding and the span
/// name come first whatever ClickHouse's column statistics estimate. The views refuse an explicit
/// PREWHERE. Log reads keep ClickHouse's order: a log attribute lookup reads only that key's
/// values, and with checkout events spread through ordinary logs, a rare attribute value tested
/// first skips more of the logs than the event name does.
const PINNED_ORDER: &str = "allow_reorder_prewhere_conditions";

/// Today's side of a pinned statement: the event-name or span-name equality its filter requires,
/// tested first, then the span and the filter ([`source_where`]); [`source_where`] unchanged
/// when the filter requires no such name or the statement isn't pinned.
fn today_where(
    request: &CompileRequest,
    params: &Params,
    typed: &TypedRead,
    completed: bool,
) -> Result<Vec<String>, Fail> {
    let mut where_ = source_where(request, params, None, completed)?;
    if typed.pinned() {
        if let Some(name) = required_name(request, params)? {
            where_.insert(0, name);
        }
    }
    Ok(where_)
}

/// The filter's top-level `log.event_name` or `span.name` equality to a nonempty text, as today's
/// view tests it.
fn required_name(request: &CompileRequest, params: &Params) -> Result<Option<String>, Fail> {
    let q = request.query;
    let key = match q.signal {
        Signal::Logs => "log.event_name",
        Signal::Traces => "span.name",
        Signal::Metrics => return Ok(None),
    };
    if q.derived.iter().any(|d| d.name == key) {
        return Ok(None);
    }
    let Some(text) = q.filter_text() else {
        return Ok(None);
    };
    let filter = call::filter(request.parser, text)?;
    let terms = match &filter {
        FilterNode::And(terms) => terms.as_slice(),
        term => std::slice::from_ref(term),
    };
    let name = terms.iter().find_map(|term| match term {
        FilterNode::Cmp {
            key: k,
            op,
            value: Value::Str(name),
            negated: false,
        } if k == key && op == "=" && !name.is_empty() => Some(name),
        _ => None,
    });
    let Some(name) = name else {
        return Ok(None);
    };
    let column = resolve(q.signal, key)?.sql;
    let value = params.add(ParamValue::Str(name.clone()), "String");
    Ok(Some(format!("{column} = {value}")))
}

/// `raw.observation_side`: the query's Observation side, or None when rule 2 skips it (no
/// encodings of the signal, or a name the filter requires that no encoding has). Refuses capture
/// metadata uses that typed records can't serve, where there are encodings of the signal.
pub fn observation_side<'c>(
    request: &CompileRequest<'c>,
    params: &Params,
    signal: Option<Signal>,
) -> Result<Option<TypedRead<'c>>, Fail> {
    let _ = params; // the typed read adds its parameters when it is bound
    let q = request.query;
    let Some(catalog) = request.observations else {
        return Ok(None);
    };
    let signal = signal.unwrap_or(q.signal);
    if signal == Signal::Metrics {
        return Ok(None);
    }
    check_capture_metadata(q, Some(catalog), request.parser)?;
    let filter = match q.filter_text() {
        Some(text) => Some(call::filter(request.parser, text)?),
        None => None,
    };
    if skip_reason(signal, filter.as_ref(), Some(catalog), &q.derived).is_some() {
        return Ok(None);
    }
    let (prune, _) = pruning(signal, filter.as_ref(), catalog, &q.derived);
    let (traces, spans) = id_equalities(filter.as_ref());
    let mut typed = TypedRead::new(
        signal,
        catalog,
        Some(request.span),
        prune,
        traces,
        spans,
        &[],
        Vec::new(),
        None,
    )?;
    if q.aggregation.is_some() {
        typed.narrow_events(filter.as_ref(), &q.derived, q.per_entity.is_some());
        typed.narrow_spans(filter.as_ref(), &q.derived);
    }
    Ok(Some(typed))
}

/// `catalog._typed_source` with `raw.typed_branch`: the typed Observation rows of `request`'s query
/// alone, filtered by rule 1's expressions and bounded by `raw_where` instead of the request's span
/// (the language catalog bounds its reads from a lookback's start, with no end), projecting
/// `columns` read through the typed relation. None when rule 2 skips the Observation side: no
/// encodings of the signal, or a name the filter requires that no encoding has. The catalog writes
/// today's side itself and joins the two under `UNION ALL`.
pub fn catalog_typed_branch(
    request: &CompileRequest,
    params: &Params,
    raw_where: Vec<String>,
    columns: &dyn Fn(FieldResolver) -> Result<Vec<String>, Fail>,
    completed: bool,
) -> Result<Option<String>, Fail> {
    let q = request.query;
    let Some(catalog) = request.observations else {
        return Ok(None);
    };
    if q.signal == Signal::Metrics {
        return Ok(None);
    }
    check_capture_metadata(q, Some(catalog), request.parser)?;
    let filter = match q.filter_text() {
        Some(text) => Some(call::filter(request.parser, text)?),
        None => None,
    };
    if skip_reason(q.signal, filter.as_ref(), Some(catalog), &q.derived).is_some() {
        return Ok(None);
    }
    let (prune, _) = pruning(q.signal, filter.as_ref(), catalog, &q.derived);
    let (traces, spans) = id_equalities(filter.as_ref());
    let typed = TypedRead::new(
        q.signal,
        catalog,
        None,
        prune,
        traces,
        spans,
        &[],
        raw_where,
        None,
    )?;
    let typed_where = source_where(request, params, Some(&typed), completed)?;
    let typed_source = |s: Signal, n: &str| typed.resolve(s, n);
    let typed_derived = DerivedResolver::new(&q.derived, &typed_source, params);
    let typed_resolver = |s: Signal, n: &str| typed_derived.resolve(s, n);
    let branch = format!(
        "SELECT {} FROM {} WHERE {}",
        columns(&typed_resolver)?.join(", "),
        TypedRead::RELATION,
        typed_where.join(" AND ")
    );
    Ok(Some(typed.bind(&branch, params)?))
}

/// `raw._PARTIAL_MEASURES`: each measure's partial column on raw rows.
const PARTIAL_MEASURES: [(&str, &str); 4] = [
    ("count", "count() AS m_count"),
    (
        "duration_sum",
        "sum(toFloat64(DurationMs)) AS m_duration_sum",
    ),
    (
        "duration_min",
        "min(toFloat64(DurationMs)) AS m_duration_min",
    ),
    (
        "duration_max",
        "max(toFloat64(DurationMs)) AS m_duration_max",
    ),
];

/// `raw.RawBackend.compile_partial`: partial aggregates of a traces or logs query over one segment:
/// today's rows and, unless rule 2 skips it, the typed Observation rows, each a partial of its own.
pub fn compile_partial(
    request: &CompileRequest,
    measures: &std::collections::BTreeSet<&'static str>,
    params: &Params,
) -> Result<String, Fail> {
    let typed = observation_side(request, params, None)?;
    let today = partial_sql(request, measures, params, None)?;
    let Some(typed) = typed else {
        return Ok(today);
    };
    let branch = partial_sql(request, measures, params, Some(&typed))?;
    Ok(format!(
        "{today} UNION ALL {}",
        typed.bind(&branch, params)?
    ))
}

/// `raw.partial_sql`: the measures of a traces or logs query per group (and bucket) over the
/// request's span, only where rows exist; with `typed`, over the typed relation (bind it after).
fn partial_sql(
    request: &CompileRequest,
    measures: &std::collections::BTreeSet<&'static str>,
    params: &Params,
    typed: Option<&TypedRead>,
) -> Result<String, Fail> {
    let q = request.query;
    if q.signal == Signal::Metrics {
        return Err(ConditionError::new(
            "metric queries can't be split across segments",
            "plan them on raw rows",
        )
        .into());
    }
    let unknown: Vec<&str> = measures
        .iter()
        .copied()
        .filter(|m| !PARTIAL_MEASURES.iter().any(|(n, _)| n == m))
        .collect();
    if !unknown.is_empty() || (q.signal != Signal::Traces && measures.iter().any(|m| *m != "count"))
    {
        let what = if unknown.is_empty() {
            "duration".to_string()
        } else {
            unknown.join(", ")
        };
        return Err(ConditionError::new(
            format!(
                "the raw backend has no {what} measure for {}",
                q.signal.as_str()
            ),
            "plan the query on raw rows",
        )
        .into());
    }
    let source = |s: Signal, n: &str| match typed {
        Some(t) => t.resolve(s, n),
        None => default_resolver(s, n),
    };
    let derived = DerivedResolver::new(&q.derived, &source, params);
    let resolver = |s: Signal, n: &str| derived.resolve(s, n);
    let gexprs = group_exprs(q.signal, &q.group_by, &resolver)?;
    let where_ = source_where(request, params, typed, true)?;
    let mut selects: Vec<String> = gexprs
        .iter()
        .enumerate()
        .map(|(i, g)| format!("{g} AS g{i}"))
        .collect();
    let mut groups: Vec<String> = (0..gexprs.len()).map(|i| format!("g{i}")).collect();
    if let Some(step) = request.step {
        selects.insert(
            0,
            format!("toStartOfInterval(Timestamp, INTERVAL {step} SECOND) AS b"),
        );
        groups.insert(0, "b".to_string());
    }
    selects.extend(
        PARTIAL_MEASURES
            .iter()
            .filter(|(name, _)| measures.contains(name))
            .map(|(_, sql)| sql.to_string()),
    );
    let table = if typed.is_some() {
        TypedRead::RELATION
    } else {
        view(q.signal)
    };
    let mut sql = format!(
        "SELECT {} FROM {table} WHERE {}",
        selects.join(", "),
        where_.join(" AND ")
    );
    if !groups.is_empty() {
        sql.push_str(&format!(" GROUP BY {}", groups.join(", ")));
    }
    Ok(sql + " HAVING count() > 0")
}

/// `raw.Projection`: the fields an aggregate over both sources reads, as columns each source's
/// branch projects: `s<i>` (text) and `n<i>` (number), under the field's own kind and unit.
struct Projection {
    names: std::cell::RefCell<Vec<String>>,
}

impl Projection {
    fn resolve(&self, signal: Signal, name: &str) -> Result<Field, ConditionError> {
        let f = scalar(
            resolve(signal, name)?,
            name,
            "an aggregate over both sources",
        )?;
        let i = {
            let mut names = self.names.borrow_mut();
            match names.iter().position(|n| n == name) {
                Some(i) => i,
                None => {
                    names.push(name.to_string());
                    names.len() - 1
                }
            }
        };
        Ok(Field {
            sql: format!("s{i}"),
            kind: f.kind,
            num_sql: format!("n{i}"),
            unit: f.unit,
            present_sql: None,
        })
    }

    fn columns(&self, signal: Signal, resolver: FieldResolver) -> Result<Vec<String>, Fail> {
        let mut out = vec!["Timestamp".to_string()];
        let names = self.names.borrow().clone();
        for (i, name) in names.iter().enumerate() {
            let f = resolver(signal, name)?;
            out.push(format!("{} AS s{i}", f.sql));
            out.push(format!("CAST({} AS Nullable(Float64)) AS n{i}", f.num_sql));
        }
        Ok(out)
    }
}

/// `raw.both_sources`: today's rows and the typed rows of the query, each filtered by its own
/// source's rule-1 expressions and projecting `columns`, under one `UNION ALL`.
pub fn both_sources(
    request: &CompileRequest,
    params: &Params,
    typed: &TypedRead,
    columns: &dyn Fn(FieldResolver) -> Result<Vec<String>, Fail>,
    completed: bool,
) -> Result<String, Fail> {
    source_union(request, params, typed, columns, completed, None)
}

fn source_union(
    request: &CompileRequest,
    params: &Params,
    typed: &TypedRead,
    columns: &dyn Fn(FieldResolver) -> Result<Vec<String>, Fail>,
    completed: bool,
    log_key: Option<String>,
) -> Result<String, Fail> {
    let q = request.query;
    let mut today_where = today_where(request, params, typed, completed)?;
    let guarded = log_key.is_some();
    today_where.extend(log_key);
    let today_derived = DerivedResolver::new(&q.derived, &default_resolver, params);
    let today_resolver = |s: Signal, n: &str| today_derived.resolve(s, n);
    let today = format!(
        "SELECT {} FROM {} WHERE {}",
        columns(&today_resolver)?.join(", "),
        view(q.signal),
        today_where.join(" AND ")
    );
    if guarded && q.group_by.is_empty() && q.having.is_none() {
        if let (Some(filter), Some(agg)) = (q.filter_text(), q.aggregation.as_deref()) {
            let filter = call::filter(request.parser, filter)?;
            let agg = call::aggregation(request.parser, agg)?;
            if let Some((predicate, measure)) = typed.event_range(&filter, &agg, params)? {
                let select = columns(&|_, _| Ok(measure.clone()))?.join(", ");
                return Ok(format!(
                    "{today} UNION ALL SELECT {select} FROM obs_events WHERE {predicate}"
                ));
            }
        }
    }
    let typed_where = source_where(request, params, Some(typed), completed)?;
    let typed_source = |s: Signal, n: &str| typed.resolve(s, n);
    let typed_derived = DerivedResolver::new(&q.derived, &typed_source, params);
    let typed_resolver = |s: Signal, n: &str| typed_derived.resolve(s, n);
    let branch = format!(
        "SELECT {} FROM {} WHERE {}",
        columns(&typed_resolver)?.join(", "),
        TypedRead::RELATION,
        typed_where.join(" AND ")
    );
    Ok(format!(
        "{today} UNION ALL {}",
        typed.bind(&branch, params)?
    ))
}

/// The raw branch may have no such key at all. A missing map entry
/// reads as '' and toFloat64OrNull('') is NULL, so a required numeric range cannot
/// match. Keep the comparison and give the existing map-key index a presence test.
fn required_log_key(
    request: &CompileRequest,
    typed: &mut TypedRead,
) -> Result<Option<String>, Fail> {
    let q = request.query;
    if q.signal != Signal::Logs
        || q.aggregation.is_none()
        || !q.derived.is_empty()
        || q.per_entity.is_some()
        || request.step.is_some()
    {
        return Ok(None);
    }
    let Some(text) = q.filter_text() else {
        return Ok(None);
    };
    let FilterNode::And(terms) = call::filter(request.parser, text)? else {
        return Ok(None);
    };
    if !q.group_by.is_empty() {
        // Keep grouped reads on the old path unless both branches can benefit.
        if q.aggregation.as_deref() != Some("count()")
            || q.having.is_some()
            || terms.len() < 2
            || q.group_by
                .iter()
                .any(|key| standard(Signal::Logs, key).is_none())
        {
            return Ok(None);
        }
        let mut fields = Vec::new();
        let mut range = None;
        for term in &terms {
            match term {
                FilterNode::Between {
                    key,
                    low,
                    high,
                    negated: false,
                } if range.is_none() && low.numeric().is_some() && high.numeric().is_some() => {
                    range = Some(key);
                    fields.push((key.as_str(), "Int"));
                }
                FilterNode::Cmp {
                    key,
                    op,
                    value: Value::Str(value),
                    negated: false,
                } if op == "=" && !value.is_empty() => fields.push((key.as_str(), "Str")),
                _ => return Ok(None),
            }
        }
        let Some(guard) = range
            .and_then(|key| resolve(Signal::Logs, key).ok())
            .and_then(log_key_guard)
        else {
            return Ok(None);
        };
        return Ok(typed.share_event_slots(&fields).then_some(guard));
    }
    let mut named = false;
    let mut guard = None;
    for term in terms {
        let FilterNode::Cmp {
            key,
            op,
            value,
            negated: false,
        } = term
        else {
            return Ok(None);
        };
        if op == "=" {
            named |=
                key == "log.event_name" && matches!(value, Value::Str(name) if !name.is_empty());
        } else if matches!(op.as_str(), "<" | "<=" | ">" | ">=") && value.numeric().is_some() {
            // Leave field diagnostics, including their order, to the normal compiler.
            let Ok(f) = resolve(Signal::Logs, &key) else {
                return Ok(None);
            };
            if guard.is_none() {
                guard = log_key_guard(f);
            }
        } else {
            return Ok(None);
        }
    }
    Ok(guard.filter(|_| named))
}

fn log_key_literal(f: &Field) -> Option<&str> {
    if f.kind != FieldKind::Attribute
        || f.present_sql.is_some()
        || f.num_sql != format!("toFloat64OrNull({})", f.sql)
    {
        return None;
    }
    f.sql.strip_prefix("LogAttributes[")?.strip_suffix(']')
}

fn log_key_guard(f: Field) -> Option<String> {
    let literal = log_key_literal(&f)?;
    Some(format!("mapContains(LogAttributes, {literal})"))
}

/// Keep the event test ahead of the wide lookups in PREWHERE. Keeping the map
/// intact through the view exposes the key and value indexes. Neither index
/// replaces the exact comparison: text can belong to a different key and a
/// present numeric attribute can be malformed.
fn scalar_log_sql(request: &CompileRequest, params: &Params) -> Result<Option<String>, Fail> {
    let q = request.query;
    if q.signal != Signal::Logs
        || !q.group_by.is_empty()
        || !q.derived.is_empty()
        || q.per_entity.is_some()
        || q.having.is_some()
        || q.top.is_some()
        || q.limit.is_some()
        || request.step.is_some()
        || request.top.is_some()
    {
        return Ok(None);
    }
    let (Some(filter), Some(aggregate)) = (q.filter_text(), q.aggregation.as_deref()) else {
        return Ok(None);
    };
    let FilterNode::And(terms) = call::filter(request.parser, filter)? else {
        return Ok(None);
    };
    let [event, label, bound] = terms.as_slice() else {
        return Ok(None);
    };
    fn comparison(term: &FilterNode) -> Option<(&str, &str, &Value)> {
        match term {
            FilterNode::Cmp {
                key,
                op,
                value,
                negated: false,
            } => Some((key, op, value)),
            _ => None,
        }
    }
    let (
        Some(("log.event_name", "=", Value::Str(name))),
        Some((label, "=", Value::Str(text))),
        Some((attr, op @ ("<" | "<=" | ">" | ">="), value)),
    ) = (comparison(event), comparison(label), comparison(bound))
    else {
        return Ok(None);
    };
    if name.is_empty() || text.is_empty() {
        return Ok(None);
    }
    let Some(value) = value.numeric() else {
        return Ok(None);
    };
    let label = resolve(Signal::Logs, label)?;
    let field = resolve(Signal::Logs, attr)?;
    let (Some(text_key), Some(key)) = (log_key_literal(&label), log_key_literal(&field)) else {
        return Ok(None);
    };
    let agg = call::aggregation(request.parser, aggregate)?;
    match (agg.func.as_str(), agg.arg.as_deref()) {
        ("count", None) => (),
        ("sum", Some(arg)) if resolve(Signal::Logs, arg)? == field => (),
        _ => return Ok(None),
    }

    let sql = format!("materialize(LogAttributes)[{key}]");
    let numeric = Field {
        num_sql: format!("toFloat64OrNull({sql})"),
        sql,
        ..field.clone()
    };
    let projected = |signal, name: &str| {
        let source = resolve(signal, name)?;
        Ok(if source == field {
            numeric.clone()
        } else {
            source
        })
    };
    let mut where_ = span_where(params, &request.span, "Timestamp", Some(q.signal));
    let named = format!(
        "EventName = {}",
        params.add(ParamValue::Str(name.clone()), "String")
    );
    let text = params.add(ParamValue::Str(text.clone()), "String");
    let value = params.add(ParamValue::Float(value), "Float64");
    where_.extend([
        named.clone(),
        format!("mapContains(LogAttributes, {key})"),
        format!("has(mapValues(LogAttributes), {text})"),
        format!(
            "if({named}, materialize(LogAttributes)[{text_key}] = {text} AND {} {op} {value}, 0)",
            numeric.num_sql
        ),
    ]);
    event_sql_over(request, params, None, &projected, Some(where_)).map(Some)
}

/// A percentile on two events with a common Float measure can project
/// directly from obs_events. No other field may need the typed relation.
fn event_pair_union(
    request: &CompileRequest,
    params: &Params,
    typed: &TypedRead,
    projection: &Projection,
) -> Result<Option<String>, Fail> {
    let q = request.query;
    let (Some(text), Some(aggregation)) = (q.filter_text(), q.aggregation.as_deref()) else {
        return Ok(None);
    };
    if q.signal != Signal::Logs
        || !aggregation.starts_with('p')
        || q.per_entity.is_some()
        || !q.derived.is_empty()
        || q.having.is_some()
        || q.group_by.iter().any(|key| key != "service.name")
    {
        return Ok(None);
    }
    let tree = call::aggregation(request.parser, aggregation)?;
    let Some(arg) = tree.arg.filter(|_| percentile_level(&tree.func).is_some()) else {
        return Ok(None);
    };
    let Some((events, field)) =
        typed.event_pair(&call::filter(request.parser, text)?, &arg, params)
    else {
        return Ok(None);
    };
    let today = today_where(request, params, typed, true)?.join(" AND ");
    let select = projection.columns(q.signal, &default_resolver)?.join(", ");
    let native = projection
        .columns(q.signal, &|signal, key| {
            if key == arg {
                Ok(field.clone())
            } else {
                default_resolver(signal, key)
            }
        })?
        .join(", ");
    Ok(Some(format!(
        "(SELECT {select} FROM logs WHERE {today} UNION ALL SELECT {native} FROM obs_events WHERE {events})"
    )))
}

/// `raw.both_event_sql`: [`event_sql`] over both sources: each branch filters its own rows and
/// projects what the aggregate reads, and today's aggregate, `having`, `perEntity` and empty-window
/// rules run once over the union.
pub fn both_event_sql(
    request: &CompileRequest,
    params: &Params,
    typed: &TypedRead,
) -> Result<String, Fail> {
    mixed_aggregate(request, params, typed, None)
}

fn mixed_aggregate(
    request: &CompileRequest,
    params: &Params,
    typed: &TypedRead,
    mut guard: Option<String>,
) -> Result<String, Fail> {
    let q = request.query;
    let projection = Projection {
        names: std::cell::RefCell::new(Vec::new()),
    };
    let projected = |s: Signal, n: &str| projection.resolve(s, n);
    let outer = event_sql_over(
        request,
        params,
        Some("__both_sources__"),
        &projected,
        Some(vec!["1".to_string()]),
    )?;
    let columns = |resolver: FieldResolver| projection.columns(q.signal, resolver);
    // Event counts that only need Timestamp and ServiceName can read the
    // underlying typed view directly. Keep the ordinary filter on today's
    // logs and the same outer aggregate over the union of both sources.
    if q.signal == Signal::Logs
        && q.aggregation.as_deref() == Some("count()")
        && q.per_entity.is_none()
        && q.derived.is_empty()
        && q.having.is_none()
        && q.group_by.iter().all(|key| key == "service.name")
    {
        if let Some(text) = q.filter_text() {
            if let Some(number) = typed.event_number(&call::filter(request.parser, text)?) {
                let today = today_where(request, params, typed, true)?.join(" AND ");
                let select = columns(&default_resolver)?.join(", ");
                let events = typed.event_where(number, params);
                let union = format!(
                    "(SELECT {select} FROM logs WHERE {today} UNION ALL SELECT {select} FROM obs_events WHERE {events})"
                );
                return Ok(outer.replacen("__both_sources__", &union, 1));
            }
        }
    }
    if let Some(union) = event_pair_union(request, params, typed, &projection)? {
        return Ok(outer.replacen("__both_sources__", &union, 1));
    }
    // The equality already requires a nonempty EventName. Its explicit length
    // lets PREWHERE test the narrow event column before the entity map lookup.
    // Keep the original equality and the outer entity check.
    if q.signal == Signal::Logs
        && !q.group_by.is_empty()
        && q.derived.is_empty()
        && q.having.is_none()
        && q.top.is_none()
        && q.limit.is_none()
        && request.step.is_none()
        && request.top.is_none()
    {
        if let (Some([key]), Some(text)) = (
            q.per_entity.as_ref().map(|pe| pe.by.as_slice()),
            q.filter_text(),
        ) {
            let entity = resolve(Signal::Logs, key)?.sql;
            if entity.starts_with("LogAttributes[")
                && typed
                    .event_number(&call::filter(request.parser, text)?)
                    .is_some()
            {
                guard = Some("length(EventName) > 0".to_string());
            }
        }
    }
    let union = source_union(request, params, typed, &columns, true, guard)?;
    Ok(outer.replacen("__both_sources__", &format!("({union})"), 1))
}

/// `raw.event_sql`: one aggregate per group over traces or logs (SEMANTICS §2), without buckets.
///
/// Rows are filtered to the span, then by the query's filter. A group whose `groupBy` value is
/// empty comes back as its own row, and the evaluator drops it. With `perEntity`, the entity
/// aggregation runs per (group, non-empty entity) and the query's aggregation reduces across entities.
pub fn event_sql(request: &CompileRequest, params: &Params) -> Result<String, Fail> {
    let derived = DerivedResolver::new(&request.query.derived, &default_resolver, params);
    event_sql_over(request, params, None, &|s, n| derived.resolve(s, n), None)
}

/// [`event_sql`] over `table` (today's view by default), reading fields through `resolver`, with
/// `where_` in place of today's span and filter.
fn event_sql_over(
    request: &CompileRequest,
    params: &Params,
    table: Option<&str>,
    resolver: FieldResolver,
    where_: Option<Vec<String>>,
) -> Result<String, Fail> {
    let q = request.query;
    let window = request.span.seconds();
    let gexprs = group_exprs(q.signal, &q.group_by, resolver)?;
    let mut where_ = match where_ {
        Some(w) => w,
        None => source_where(request, params, None, true)?,
    };
    let mut selects: Vec<String> = gexprs
        .iter()
        .enumerate()
        .map(|(i, g)| format!("{g} AS g{i}"))
        .collect();
    let mut groups: Vec<String> = (0..gexprs.len()).map(|i| format!("g{i}")).collect();
    let mut window = window;
    if let Some(step) = request.step {
        selects.insert(
            0,
            format!("toStartOfInterval(Timestamp, INTERVAL {step} SECOND) AS b"),
        );
        groups.insert(0, "b".to_string());
        window = step as f64;
    }
    let table = table.unwrap_or(view(q.signal));
    if let Some(per_entity) = &q.per_entity {
        let eexprs = group_exprs(q.signal, &per_entity.by, resolver)?;
        where_.extend(eexprs.iter().map(|e| format!("{e} != ''")));
        let inner_tree = call::aggregation(request.parser, &per_entity.aggregation)?;
        let (inner_agg, _) = agg_sql(
            Some(&per_entity.aggregation),
            &inner_tree,
            q.signal,
            window,
            None,
            resolver,
        )?;
        let mut inner_selects = selects.clone();
        inner_selects.extend(
            eexprs
                .iter()
                .enumerate()
                .map(|(i, e)| format!("{e} AS e{i}")),
        );
        inner_selects.push(format!("{inner_agg} AS ev"));
        let mut inner_groups = groups.clone();
        inner_groups.extend((0..eexprs.len()).map(|i| format!("e{i}")));
        let inner = format!(
            "SELECT {} FROM {table} WHERE {} GROUP BY {}",
            inner_selects.join(", "),
            where_.join(" AND "),
            inner_groups.join(", ")
        );
        let outer_text = q.aggregation_or("max()");
        let outer_tree = call::aggregation(request.parser, outer_text)?;
        let (outer_agg, outer_func) = agg_sql(
            Some(outer_text),
            &outer_tree,
            q.signal,
            window,
            Some("ev"),
            &default_resolver,
        )?;
        let outer_agg = empty_window(outer_agg, &outer_func, request, !groups.is_empty());
        let mut outer_selects = groups.clone();
        outer_selects.push(format!("{outer_agg} AS value"));
        let mut sql = format!("SELECT {} FROM ({inner})", outer_selects.join(", "));
        if !groups.is_empty() {
            sql.push_str(&format!(" GROUP BY {}", groups.join(", ")));
        }
        let having = match q.having_text() {
            Some(text) => vec![having_sql(
                text,
                q.signal,
                window,
                true,
                resolver,
                request.parser,
                None,
            )?],
            None => Vec::new(),
        };
        sql.push_str(&no_value_when_empty(
            having,
            &outer_func,
            request,
            !groups.is_empty(),
        ));
        return Ok(sql);
    }
    let text = q.aggregation_or("count()");
    let tree = call::aggregation(request.parser, text)?;
    let (agg, func) = agg_sql(Some(text), &tree, q.signal, window, None, resolver)?;
    let agg = empty_window(agg, &func, request, !groups.is_empty());
    let mut all_selects = selects;
    all_selects.push(format!("{agg} AS value"));
    let mut sql = format!(
        "SELECT {} FROM {table} WHERE {}",
        all_selects.join(", "),
        where_.join(" AND ")
    );
    if !groups.is_empty() {
        sql.push_str(&format!(" GROUP BY {}", groups.join(", ")));
    }
    let having = match q.having_text() {
        Some(text) => vec![having_sql(
            text,
            q.signal,
            window,
            false,
            resolver,
            request.parser,
            None,
        )?],
        None => Vec::new(),
    };
    let (seek, bound) = top_groups(request, params)?;
    let mut having = having;
    having.extend(seek);
    sql.push_str(&no_value_when_empty(
        having,
        &func,
        request,
        !groups.is_empty(),
    ));
    sql.push_str(&bound);
    Ok(sql)
}

/// `raw._top_groups`: a table's first groups (`request.top`, SEMANTICS §7): the `HAVING` predicate
/// that starts them after a cursor (none without one), and their `ORDER BY ... LIMIT`; else nothing.
/// Only a grouped read without buckets or entities. A group with an empty value sorts after every
/// other one (it is left out after the read), then the order terms, nulls last, then the group key
/// as text, the tie order `results.sort_table` uses. One past the limit is read.
fn top_groups(request: &CompileRequest, params: &Params) -> Result<(Vec<String>, String), Fail> {
    let q = request.query;
    let Some(top) = request.top else {
        return Ok((Vec::new(), String::new()));
    };
    if q.group_by.is_empty() || request.step.is_some() || q.per_entity.is_some() {
        return Ok((Vec::new(), String::new()));
    }
    let empty: Vec<String> = (0..q.group_by.len())
        .map(|i| format!("g{i} = ''"))
        .collect();
    let mut terms: Vec<(String, String, bool)> = Vec::new();
    for (col, direction) in &top.order {
        if col == "value" {
            // As `decode.number` reads it: NaN and infinities are no value, so they sort with nulls.
            terms.push((
                "if(isFinite(toFloat64(value)), toFloat64(value), NULL)".into(),
                direction.clone(),
                true,
            ));
        } else {
            let i: usize = col
                .strip_prefix('g')
                .and_then(|n| n.parse().ok())
                .ok_or_else(|| {
                    Refusal::invalid(format!("a top-groups term {col:?} isn't a group column"))
                })?;
            let name = q.group_by.get(i).ok_or_else(|| {
                Refusal::invalid(format!("a top-groups term {col:?} past the groups"))
            })?;
            terms.push((surfaced(i, name, params), direction.clone(), false));
        }
    }
    let key = group_key_sql(&q.group_by, params)?;
    let mut order = vec![format!("({}) ASC", empty.join(" OR "))];
    order.extend(
        terms
            .iter()
            .map(|(expr, direction, _)| format!("{expr} {} NULLS LAST", direction.to_uppercase())),
    );
    order.push(format!("{key} ASC"));
    let seek = match &top.after {
        None => Vec::new(),
        Some(after) => vec![after_group(&terms, &key, after, params)?],
    };
    Ok((
        seek,
        // Python's integers don't overflow: one past the limit, whatever the limit.
        format!(
            " ORDER BY {} LIMIT {}",
            order.join(", "),
            i128::from(top.limit) + 1
        ),
    ))
}

/// `raw._after_group`: the groups that follow a cursor's group in [`top_groups`]' order, as one
/// predicate tied to an aggregate (`if(count() > 0, ..., 0)`), so ClickHouse keeps it after the
/// aggregation. When the value orders the table, the cursor's own group is left out by key too.
fn after_group(
    terms: &[(String, String, bool)],
    key: &str,
    after: &(Vec<crate::paging::Key>, String),
    params: &Params,
) -> Result<String, Fail> {
    use crate::paging::Key;
    let (values, group) = after;
    let mismatch = || {
        Fail::Condition(ConditionError::new(
            "the cursor doesn't fit this query's order",
            "remove `cursor` to read from the first row",
        ))
    };
    if values.len() != terms.len() {
        return Err(mismatch());
    }
    let last = params.add(ParamValue::Str(group.clone()), "String");
    let mut same: Vec<String> = Vec::new();
    let mut later: Vec<String> = Vec::new();
    for ((expr, direction, is_value), value) in terms.iter().zip(values) {
        let op = if direction == "asc" { ">" } else { "<" };
        if *is_value {
            let number = match value {
                Key::Str(_) => return Err(mismatch()),
                Key::None => {
                    // Nothing sorts after no value but another group without one.
                    same.push(format!("isNull({expr})"));
                    continue;
                }
                // `struct.pack("<d", value)`: an integer reads as the nearest double.
                Key::Int(i) => *i as f64,
                Key::Float(f) => *f,
            };
            let bound = crate::compile::sql::exact_float(number, params);
            let mut branch = same.clone();
            branch.push(format!("ifNull({expr} {op} {bound}, 1)"));
            later.push(branch.join(" AND "));
            same.push(format!("ifNull({expr} = {bound}, 0)"));
        } else {
            let Key::Str(text) = value else {
                return Err(mismatch());
            };
            let bound = params.add(ParamValue::Str(text.clone()), "String");
            let mut branch = same.clone();
            branch.push(format!("{expr} {op} {bound}"));
            later.push(branch.join(" AND "));
            same.push(format!("{expr} = {bound}"));
        }
    }
    let mut branch = same.clone();
    branch.push(format!("{key} > {last}"));
    later.push(branch.join(" AND "));
    let follows: Vec<String> = later.iter().map(|b| format!("({b})")).collect();
    let follows = follows.join(" OR ");
    let seek = if terms.iter().any(|(_, _, is_value)| *is_value) {
        format!("{key} != {last} AND ({follows})")
    } else {
        format!("({follows})")
    };
    Ok(format!("if(count() > 0, {seek}, 0)"))
}

/// `raw._surfaced`: group value `g<i>` as `decode.surface` writes it: `kind` and `status` by their
/// authored names (`Server` -> `server`), any value without one as stored; other fields as stored.
pub fn surfaced(i: usize, name: &str, params: &Params) -> String {
    let back: &[(&str, &str)] = match name {
        "kind" => &crate::fields::KIND_VALUES,
        "status" => &crate::fields::STATUS_VALUES,
        _ => return format!("g{i}"),
    };
    let stored = params.add(
        ParamValue::Array(
            back.iter()
                .map(|(_, s)| ParamValue::Str((*s).to_string()))
                .collect(),
        ),
        "Array(String)",
    );
    let authored = params.add(
        ParamValue::Array(
            back.iter()
                .map(|(a, _)| ParamValue::Str((*a).to_string()))
                .collect(),
        ),
        "Array(String)",
    );
    format!("transform(g{i}, {stored}, {authored}, g{i})")
}

/// `raw.group_key_sql`: `decode.group_key`'s key in SQL: `name=value` pairs sorted by name, joined by
/// `|`, each value surfaced and escaped.
pub fn group_key_sql(keys: &[String], params: &Params) -> Result<String, Fail> {
    let mut indexed: Vec<(usize, &String)> = keys.iter().enumerate().collect();
    indexed.sort_by(|a, b| a.1.cmp(b.1));
    let mut parts: Vec<String> = Vec::new();
    for (i, name) in indexed {
        let escaped = format!(
            r"replaceRegexpAll({}, '[\\\\|=]', '\\\\\\0')",
            surfaced(i, name, params)
        );
        let label = name
            .replace('\\', "\\\\")
            .replace('|', "\\|")
            .replace('=', "\\=");
        parts.push(format!(
            "{}, {escaped}",
            params.add(ParamValue::Str(format!("{label}=")), "String")
        ));
    }
    match parts.as_slice() {
        [] => Err(Refusal::invalid("a group key of no groups").into()),
        [one] => Ok(format!("concat({one})")),
        _ => Ok(format!("concat({})", parts.join(", '|', "))),
    }
}

/// `raw._empty_window`: `sum` over no rows reads 0 when `empty_count` is `"zero"`.
fn empty_window(agg: String, func: &str, request: &CompileRequest, grouped: bool) -> String {
    if grouped || request.empty_count != EmptyCount::Zero || func != "sum" {
        return agg;
    }
    format!("if(count() = 0, 0., {agg})")
}

/// `raw._no_value_when_empty`: the `HAVING` clause; with `empty_count="null"` an ungrouped count or
/// sum over no rows returns no row.
fn no_value_when_empty(
    mut having: Vec<String>,
    func: &str,
    request: &CompileRequest,
    grouped: bool,
) -> String {
    if request.empty_count == EmptyCount::Null && !grouped && EMPTY_WINDOW_ZERO.contains(&func) {
        having.push("count() > 0".to_string());
    }
    if having.is_empty() {
        String::new()
    } else {
        format!(" HAVING {}", having.join(" AND "))
    }
}

/// `raw.SERIES`: a series' identity, from its stored copy.
pub const SERIES: &str = "SeriesHash";

/// `raw.ATTRIBUTE_FILTER_SETTINGS`.
const ATTRIBUTE_FILTER_SETTING: &str = "optimize_functions_to_subcolumns";

/// `raw.metric_read_settings`: `optimize_functions_to_subcolumns = 0` when the filter requires an
/// attribute to equal a non-empty text value, else none.
pub fn metric_read_settings(request: &CompileRequest) -> Result<Vec<(String, SettingValue)>, Fail> {
    attribute_filter_settings(request, Signal::Metrics)
}

fn attribute_filter_settings(
    request: &CompileRequest,
    signal: Signal,
) -> Result<Vec<(String, SettingValue)>, Fail> {
    if matches_attribute_value(
        request.query.filter.as_deref(),
        signal,
        &default_resolver,
        request.parser,
    )? {
        return Ok(vec![(
            ATTRIBUTE_FILTER_SETTING.to_string(),
            SettingValue::Int(0),
        )]);
    }
    Ok(Vec::new())
}

/// `raw._TIME_AGG`.
fn time_agg(time: Option<MetricTime>) -> Option<&'static str> {
    Some(match time {
        None | Some(MetricTime::Latest) => "argMax(Value, TimeUnix)",
        Some(MetricTime::Avg) => "avg(Value)",
        Some(MetricTime::Min) => "min(Value)",
        Some(MetricTime::Max) => "max(Value)",
        Some(MetricTime::Sum) => "sum(Value)",
        Some(MetricTime::Count) => "toFloat64(count())",
        Some(MetricTime::Increase) | Some(MetricTime::Rate) => return None,
    })
}

/// `raw.BASELINE_LOOKBACK`: how far before the span a counter or histogram read looks for each
/// series' baseline first (one hour).
const BASELINE_LOOKBACK_SECONDS: i64 = 3600;

/// `raw._baseline_reads` (with `BASELINE_LOOKBACK` set): the `pts` CTE of a counter or histogram read.
#[allow(clippy::too_many_arguments)]
fn baseline_reads(
    table: &str,
    columns: &str,
    gsel: &str,
    galias: &str,
    where_sql: &str,
    p_look: &str,
    p_start: &str,
    p_end: &str,
    in_lo: &str,
    before: &str,
    in_hi: &str,
    set_reads: Option<&mut Vec<String>>,
    single_set: bool,
) -> String {
    let recent = format!(
        "SELECT {gsel}{SERIES} AS sid, {columns}, AggregationTemporality AS temp, ServiceName AS svc\n            FROM {table} WHERE {where_sql} AND TimeUnix > {p_look} AND TimeUnix {in_hi} {p_end}"
    );
    if let Some(set_reads) = set_reads {
        set_reads.push(recent.clone());
        if !single_set {
            set_reads.push(recent.clone());
        }
    }
    format!(
        "recent AS (\n            {recent}\n        ), need AS (\n            SELECT sid, any(svc) AS svc FROM recent GROUP BY sid\n            HAVING countIf(TimeUnix {in_lo} {p_start} AND temp != 1) > 0 AND countIf(TimeUnix {before} {p_start}) = 0\n        ), pts AS (\n            SELECT {galias}sid, {columns}, temp FROM recent\n            UNION ALL SELECT {gsel}{SERIES} AS sid, {columns}, AggregationTemporality AS temp\n            FROM {table} WHERE {where_sql} AND TimeUnix <= {p_look}\n                AND (ServiceName, {SERIES}) IN (SELECT svc, sid FROM need)\n        )"
    )
}

/// `raw.EXPONENTIAL_HISTOGRAM_VIEW`.
pub const EXPONENTIAL_HISTOGRAM_VIEW: &str = "metrics_exponential_histogram";

/// `raw.metric_point_view`: the view that holds a metric's points.
pub fn metric_point_view(mtype: MetricType, histogram_source: HistogramSource) -> &'static str {
    match mtype {
        MetricType::Histogram if histogram_source == HistogramSource::Exponential => {
            EXPONENTIAL_HISTOGRAM_VIEW
        }
        MetricType::Histogram => "metrics_histogram",
        MetricType::Counter | MetricType::UpdownCounter => "metrics_sum",
        MetricType::Gauge => "metrics_gauge",
    }
}

/// `raw.HISTOGRAM_EXTREMES`.
const HISTOGRAM_EXTREMES: [&str; 2] = ["max", "min"];
/// `raw.HISTOGRAM_SPACES`.
const HISTOGRAM_SPACES: &str = "p50, p99.9 or another percentile, avg, max or min";
/// `raw._EXTREMES_RECORDED`.
const EXTREMES_RECORDED: &str =
    "isFinite(Min) AND isFinite(Max) AND Min >= 0 AND Sum >= 0 AND Min <= Max AND Sum / Count <= Max * (1 + 1e-9) AND Sum / Count >= Min * (1 - 1e-9)";
/// `raw._EXPLICIT_MODE`.
const EXPLICIT_MODE: &str =
    "multiIf(temp = 1, 1, n = 1, 0, Count < prev_count OR ExplicitBounds != prev_bounds, 1, 2)";
/// `raw._EXPLICIT_BUCKET_INCREASE`.
const EXPLICIT_BUCKET_INCREASE: &str = "multiIf(mode = 1, arrayMap(x -> toFloat64(x), BucketCounts), mode = 0, arrayMap(x -> 0., BucketCounts), \
length(BucketCounts) != length(prev_buckets), arrayMap(x -> 0., BucketCounts), \
arrayMap((x, y) -> toFloat64(x) - toFloat64(y), BucketCounts, prev_buckets))";
/// `raw._EXPONENTIAL_COLUMNS`.
const EXPONENTIAL_COLUMNS: [&str; 8] = [
    "Count",
    "Sum",
    "ZeroCount",
    "Scale",
    "PositiveOffset",
    "PositiveBucketCounts",
    "NegativeOffset",
    "NegativeBucketCounts",
];
/// `raw._EMPTY_BUCKETS`.
const EMPTY_BUCKETS: &str = "CAST(([], []), 'Tuple(Array(Int64), Array(Float64))')";

/// `raw.metric_sql`: one value per group over the span for a metrics query (SEMANTICS §3), or per
/// bucket with a step, or each series' value per bucket (`per_series`). A histogram returns rows for
/// the evaluator to pool; with a step, one statement too, per bucket the rows a read of that bucket
/// alone returns, added up per group and layout (`explicit_histogram_series_sql`; per group and
/// scale for an exponential one). Adds the baseline's standalone read to `set_reads` for a counter's
/// increase or rate and a histogram's pooled read.
pub fn metric_sql(
    request: &CompileRequest,
    params: &Params,
    set_reads: &mut Vec<String>,
) -> Result<(String, RowShape), Fail> {
    metric_sql_inner(request, params, set_reads, false).map(|(sql, shape, _)| (sql, shape))
}

/// A metric's usual read and, for eligible query documents, a checked sum to try first.
pub(crate) fn compile_metric(
    request: &CompileRequest,
    try_delta: bool,
) -> Result<(CompiledQuery, Option<CompiledQuery>), Fail> {
    let params = Params::new();
    let mut set_reads = Vec::new();
    let (sql, shape, delta) = metric_sql_inner(request, &params, &mut set_reads, try_delta)?;
    Ok((
        CompiledQuery {
            sql,
            parameters: params.into_values(),
            shape,
            source: RAW.into(),
            query: request.query.name.clone(),
            set_reads,
            settings: metric_read_settings(request)?,
        },
        delta,
    ))
}

fn metric_sql_inner(
    request: &CompileRequest,
    params: &Params,
    set_reads: &mut Vec<String>,
    try_delta: bool,
) -> Result<(String, RowShape, Option<CompiledQuery>), Fail> {
    let q = request.query;
    let (Some(m), Some(mtype)) = (&q.metric, request.metric_type) else {
        return Err(ConditionError::new(
            format!("query {} has no metric type", str_repr(&q.name)),
            "the evaluator resolves it before compiling",
        )
        .into());
    };
    let step = request.step;
    if request.per_series && (step.is_none() || mtype == MetricType::Histogram) {
        return Err(ConditionError::new(
            format!(
                "query {}: per-series values need a step and a gauge or counter",
                str_repr(&q.name)
            ),
            "read it per bucket",
        )
        .into());
    }
    let span = request.span;
    let gexprs = group_exprs(Signal::Metrics, &q.group_by, &default_resolver)?;
    let metric_param = params.add(ParamValue::Str(m.metric.clone()), "String");
    let mut where_ = vec![format!("MetricName = {metric_param}")];
    where_.push(filter_sql(
        q.filter.as_deref(),
        Signal::Metrics,
        params,
        &filter_env(request, &default_resolver),
    )?);
    where_.extend(gexprs.iter().map(|g| format!("{g} != ''")));
    let where_sql = where_.join(" AND ");
    let p_start = params.add(ParamValue::Str(span.start.ts()), DT64);
    let p_end = params.add(ParamValue::Str(span.end.ts()), DT64);
    let in_lo = if span.lo_inc { ">=" } else { ">" };
    let before = if span.lo_inc { "<" } else { "<=" };
    let in_hi = if span.hi_inc { "<=" } else { "<" };
    let gsel: String = gexprs
        .iter()
        .enumerate()
        .map(|(i, g)| format!("{g} AS g{i}, "))
        .collect();
    let galias: String = (0..gexprs.len()).map(|i| format!("g{i}, ")).collect();
    let gany: String = (0..gexprs.len())
        .map(|i| format!("any(g{i}) AS g{i}, "))
        .collect();
    let bucket = step.map_or_else(String::new, |s| {
        format!("toStartOfInterval(TimeUnix, INTERVAL {s} SECOND)")
    });
    let bsel = if step.is_some() {
        format!("{bucket} AS b, ")
    } else {
        String::new()
    };
    let bkey = if step.is_some() { "b, " } else { "" };
    let by = format!("{bkey}{galias}");
    let out_by = if step.is_some() || !gexprs.is_empty() {
        format!(
            " GROUP BY {}",
            by.get(..by.len().saturating_sub(2)).unwrap_or("")
        )
    } else {
        String::new()
    };
    let space = |expr: &str| -> String {
        match percentile_level(&m.space) {
            Some(level) => format!("quantileExactOrNull({})({expr})", float_repr(level)),
            None => format!("{}OrNull({expr})", m.space),
        }
    };
    let look = || -> Result<String, Fail> {
        let t = span
            .start
            .minus_seconds(BASELINE_LOOKBACK_SECONDS)
            .ok_or_else(|| {
                Refusal::invalid(
                    "the metric baseline's hour starts before year 1 (Python raises OverflowError)",
                )
            })?;
        Ok(t.ts())
    };

    if mtype == MetricType::Histogram {
        if !matches!(m.time, None | Some(MetricTime::Increase)) {
            let time = m.time.map_or("None".to_string(), |t| str_repr(t.as_str()));
            return Err(ConditionError::new(
                format!("{} is a histogram, so time {time} doesn't apply", m.metric),
                format!("leave `time` out and use space {HISTOGRAM_SPACES}"),
            )
            .into());
        }
        let exponential = request.histogram_source == HistogramSource::Exponential;
        let table = metric_point_view(mtype, request.histogram_source);
        if HISTOGRAM_EXTREMES.contains(&m.space.as_str()) {
            let in_span = format!("TimeUnix {in_lo} {p_start} AND TimeUnix {in_hi} {p_end}");
            return Ok((
                histogram_extremes_sql(&gsel, &galias, &where_sql, &in_span, table, &bucket),
                RowShape::Histogram,
                None,
            ));
        }
        if percentile_level(&m.space).is_none() && m.space != "avg" {
            return Err(ConditionError::new(
                format!(
                    "{} is a histogram, which takes a pooled quantile, mean, max or min, not {}",
                    m.metric,
                    str_repr(&m.space)
                ),
                format!("use space {HISTOGRAM_SPACES}"),
            )
            .into());
        }
        let p_look = params.add(ParamValue::Str(look()?), DT64);
        if exponential {
            let columns = format!("TimeUnix, {}", EXPONENTIAL_COLUMNS.join(", "));
            let pts = baseline_reads(
                table,
                &columns,
                &gsel,
                &galias,
                &where_sql,
                &p_look,
                &p_start,
                &p_end,
                in_lo,
                before,
                in_hi,
                Some(set_reads),
                false,
            );
            return Ok((
                exponential_histogram_sql(&pts, &gany, &galias, &p_start, in_lo, before, &bucket),
                RowShape::ExponentialHistogram,
                None,
            ));
        }
        let pts = baseline_reads(
            table,
            "TimeUnix, Count, Sum, BucketCounts, ExplicitBounds",
            &gsel,
            &galias,
            &where_sql,
            &p_look,
            &p_start,
            &p_end,
            in_lo,
            before,
            in_hi,
            Some(set_reads),
            false,
        );
        if step.is_some() {
            return Ok((
                explicit_histogram_series_sql(
                    &pts, &gany, &galias, &p_start, in_lo, before, &bucket,
                ),
                RowShape::Histogram,
                None,
            ));
        }
        let samples =
            explicit_histogram_samples(&pts, &gany, &galias, &p_start, in_lo, before, true, "");
        let sql = format!(
            "{samples}, inc AS (\n            SELECT {galias}sid, ExplicitBounds AS bounds, ExplicitBounds AS layout, inwin, {EXPLICIT_MODE} AS mode,\n                multiIf(mode = 1, toFloat64(Count), mode = 0, 0., toFloat64(Count) - toFloat64(prev_count)) AS dc,\n                multiIf(mode = 1, Sum, mode = 0, 0., Sum - prev_sum) AS ds,\n                {EXPLICIT_BUCKET_INCREASE} AS db\n            FROM ordered\n        )\n        SELECT {galias}sid, sumIf(dc, inwin = 1) AS total, sumIf(ds, inwin = 1) AS total_sum,\n            sumForEachIf(db, inwin = 1) AS counts, argMaxIf(bounds, inwin, inwin = 1) AS bounds, max(inwin) AS present,\n            uniqExactIf(layout, inwin = 1) AS layouts\n        FROM inc GROUP BY {galias}sid HAVING present = 1"
        );
        return Ok((sql, RowShape::Histogram, None));
    }
    let increase_or_rate = matches!(m.time, Some(MetricTime::Increase) | Some(MetricTime::Rate));
    if matches!(mtype, MetricType::Counter | MetricType::UpdownCounter) && increase_or_rate {
        let mut per_series = if m.time == Some(MetricTime::Increase) {
            "sumIf(d, inwin = 1)".to_string()
        } else {
            format!("sumIf(d, inwin = 1) / {}", float_repr(span.seconds()))
        };
        if let Some(step) = step {
            // a bucket's rate divides by the bucket's length, clipped to the span
            let length = format!("((toUnixTimestamp64Micro(least(toDateTime64(b, 9, 'UTC') + toIntervalSecond({step}), {p_end})) - toUnixTimestamp64Micro(greatest(toDateTime64(b, 9, 'UTC'), {p_start}))) / 1e6)");
            per_series = if m.time == Some(MetricTime::Increase) {
                "sumIf(d, inwin = 1)".to_string()
            } else {
                format!("sumIf(d, inwin = 1) / {length}")
            };
        }
        let inc_bucket = if step.is_some() {
            format!("{bucket} AS b, ")
        } else {
            String::new()
        };
        if request.per_series {
            per_series = "sumIf(d, inwin = 1)".to_string();
        }
        // A sum of delta increases can skip the series and baseline only when the
        // same scan proves every addition exact, including intermediate sums in
        // either order: at most 2^22 integers of magnitude <= 2^31 per group.
        let delta = if try_delta
            && step.is_none()
            && m.time == Some(MetricTime::Increase)
            && m.space == "sum"
            // Ungrouped counters keep their single statement, including dashboard and observation checks.
            && !q.group_by.is_empty()
            // Distinct stored values of these keys can decode to the same label.
            && !q.group_by.iter().any(|key| matches!(key.as_str(), "kind" | "status"))
        {
            Some(CompiledQuery {
                sql: format!("SELECT {gsel}sumOrNull(Value) AS value, countIf(AggregationTemporality = 1 AND abs(Value) <= 2147483648 AND Value = trunc(Value)) = count() AND count() <= 4194304 AS exact_delta FROM metrics_sum WHERE {where_sql} AND TimeUnix {in_lo} {p_start} AND TimeUnix {in_hi} {p_end}{out_by}"),
                parameters: params.values(),
                shape: RowShape::Value,
                source: RAW.into(),
                query: q.name.clone(),
                set_reads: Vec::new(),
                settings: metric_read_settings(request)?,
            })
        } else {
            None
        };
        // On fallback, only base needs older samples. Reading the span from
        // recent directly saves a second build of need and its scan.
        let in_window = if delta.is_some() { "recent" } else { "pts" };
        let p_look = params.add(ParamValue::Str(look()?), DT64);
        let pts = baseline_reads(
            "metrics_sum",
            "TimeUnix, Value",
            &gsel,
            &galias,
            &where_sql,
            &p_look,
            &p_start,
            &p_end,
            in_lo,
            before,
            in_hi,
            Some(set_reads),
            delta.is_some(),
        );
        let sql = format!(
            "WITH {pts}, base AS (\n            SELECT {gany}sid, max(TimeUnix) AS b_t, argMax(Value, TimeUnix) AS b_v, argMax(temp, TimeUnix) AS b_temp\n            FROM pts WHERE TimeUnix {before} {p_start} GROUP BY sid\n        ), seq AS (\n            SELECT {galias}sid, TimeUnix, Value, temp, 1 AS inwin FROM {in_window} WHERE TimeUnix {in_lo} {p_start}\n            UNION ALL SELECT {galias}sid, b_t AS TimeUnix, b_v AS Value, b_temp AS temp, 0 AS inwin FROM base\n        ), ordered AS (\n            SELECT *, row_number() OVER w AS n, lagInFrame(Value) OVER w AS prev\n            FROM seq WINDOW w AS (PARTITION BY sid ORDER BY TimeUnix ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)\n        ), inc AS (\n            SELECT {galias}sid, inwin, {inc_bucket}multiIf(temp = 1, Value, n = 1, 0., Value < prev, Value, Value - prev) AS d\n            FROM ordered\n        ), per_series AS (\n            SELECT {galias}{bkey}sid, {per_series} AS v,\n                toFloat64(countIf(inwin = 1)) AS n FROM inc GROUP BY {galias}{bkey}sid HAVING max(inwin) = 1\n        )\n        "
        );
        if request.per_series {
            return Ok((
                format!("{sql}SELECT {bkey}{galias}sid, v, n FROM per_series"),
                RowShape::Series,
                None,
            ));
        }
        return Ok((
            format!(
                "{sql}SELECT {bkey}{galias}{} AS value FROM per_series{out_by}",
                space("v")
            ),
            RowShape::Value,
            delta,
        ));
    }
    if increase_or_rate {
        return Err(ConditionError::new(
            format!(
                "{} is a {}; increase and rate are for counters",
                m.metric,
                mtype.as_str()
            ),
            "use latest, avg, min or max",
        )
        .into());
    }
    let table = metric_point_view(mtype, request.histogram_source);
    let per_bucket = if request.per_series && m.time == Some(MetricTime::Avg) {
        "sum(Value)"
    } else {
        time_agg(m.time).unwrap_or("argMax(Value, TimeUnix)")
    };
    let sql = format!(
        "WITH pts AS (\n            SELECT {gsel}{bsel}{SERIES} AS sid, TimeUnix, Value FROM {table}\n            WHERE {where_sql} AND TimeUnix {in_lo} {p_start} AND TimeUnix {in_hi} {p_end}\n        ), per_series AS (SELECT {galias}{bkey}sid, {per_bucket} AS v, toFloat64(count()) AS n FROM pts GROUP BY {galias}{bkey}sid)\n        "
    );
    if request.per_series {
        return Ok((
            format!("{sql}SELECT {bkey}{galias}sid, v, n FROM per_series"),
            RowShape::Series,
            None,
        ));
    }
    Ok((
        format!(
            "{sql}SELECT {bkey}{galias}{} AS value FROM per_series{out_by}",
            space("v")
        ),
        RowShape::Value,
        None,
    ))
}

/// `raw._histogram_extremes_sql`: per series over the span, the largest recorded Max and smallest Min.
/// With `bucket` (a time series), the same per bucket `b` and group instead of per series: a group's
/// largest Max is the largest of its series', and its counts are their sums.
fn histogram_extremes_sql(
    gsel: &str,
    galias: &str,
    where_sql: &str,
    in_span: &str,
    table: &str,
    bucket: &str,
) -> String {
    if !bucket.is_empty() {
        // ("b, " + galias)[:-2]
        let by = format!("b, {galias}");
        let by = by.get(..by.len().saturating_sub(2)).unwrap_or("");
        return format!(
            "WITH pts AS (\n            SELECT {gsel}{bucket} AS b, Count, Sum, Min, Max, AggregationTemporality AS temp\n            FROM {table} WHERE {where_sql} AND {in_span}\n        )\n        SELECT b, {galias}maxIf(Max, Count > 0) AS extreme_max, minIf(Min, Count > 0) AS extreme_min,\n            countIf(Count > 0) AS observed, countIf(temp != 1) AS cumulative,\n            countIf(Count > 0 AND NOT ({EXTREMES_RECORDED})) AS unrecorded\n        FROM pts GROUP BY {by}"
        );
    }
    format!(
        "WITH pts AS (\n            SELECT {gsel}{SERIES} AS sid, Count, Sum, Min, Max, AggregationTemporality AS temp\n            FROM {table} WHERE {where_sql} AND {in_span}\n        )\n        SELECT {galias}sid, maxIf(Max, Count > 0) AS extreme_max, minIf(Min, Count > 0) AS extreme_min,\n            countIf(Count > 0) AS observed, countIf(temp != 1) AS cumulative,\n            countIf(Count > 0 AND NOT ({EXTREMES_RECORDED})) AS unrecorded\n        FROM pts GROUP BY {galias}sid"
    )
}

/// `raw._explicit_histogram_samples`.
#[allow(clippy::too_many_arguments)]
fn explicit_histogram_samples(
    pts: &str,
    gany: &str,
    galias: &str,
    p_start: &str,
    in_lo: &str,
    before: &str,
    with_sum: bool,
    also: &str,
) -> String {
    let (s_any, s_col, s_base, s_prev) = if with_sum {
        (
            " argMax(Sum, TimeUnix) AS b_s,",
            " Sum,",
            " b_s AS Sum,",
            " lagInFrame(Sum) OVER w AS prev_sum,",
        )
    } else {
        ("", "", "", "")
    };
    let also = if also.is_empty() {
        String::new()
    } else {
        format!(", {also}")
    };
    format!(
        "WITH {pts}, base AS (\n            SELECT {gany}sid, max(TimeUnix) AS b_t, argMax(Count, TimeUnix) AS b_c,{s_any}\n                argMax(BucketCounts, TimeUnix) AS b_b, argMax(ExplicitBounds, TimeUnix) AS b_e,\n                argMax(temp, TimeUnix) AS b_temp\n            FROM pts WHERE TimeUnix {before} {p_start} GROUP BY sid\n        ), seq AS (\n            SELECT {galias}sid, TimeUnix, Count,{s_col} BucketCounts, ExplicitBounds, temp, 1 AS inwin FROM pts WHERE TimeUnix {in_lo} {p_start}\n            UNION ALL SELECT {galias}sid, b_t AS TimeUnix, b_c AS Count,{s_base} b_b AS BucketCounts, b_e AS ExplicitBounds, b_temp AS temp, 0 AS inwin FROM base\n        ), ordered AS (\n            SELECT *, row_number() OVER w AS n, lagInFrame(Count) OVER w AS prev_count,{s_prev}\n                lagInFrame(BucketCounts) OVER w AS prev_buckets, lagInFrame(ExplicitBounds) OVER w AS prev_bounds{also}\n            FROM seq WINDOW w AS (PARTITION BY sid ORDER BY TimeUnix ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)\n        )"
    )
}

/// `raw._EXPLICIT_BUCKET_COUNT`: `_EXPLICIT_BUCKET_INCREASE` in whole numbers, since a distribution
/// reports counts and `UInt64` counts past 2^53 lose their last units as `Float64`.
const EXPLICIT_BUCKET_COUNT: &str = "multiIf(mode = 1, arrayMap(x -> toInt128(x), BucketCounts), mode = 0, arrayMap(x -> toInt128(0), BucketCounts), \
length(BucketCounts) != length(prev_buckets), arrayMap(x -> toInt128(0), BucketCounts), \
arrayMap((x, y) -> toInt128(x) - toInt128(y), BucketCounts, prev_buckets))";

/// `raw.histogram_distribution_sql`: an explicit-bucket histogram metric's bucket counts over the
/// request's span (a `distribution` result). Each series adds what it counted, as `metric_sql`'s
/// histogram read differences it, each sample's counts going to the epoch-aligned step of `step_ns`
/// nanoseconds holding it (`k`; 0 without a step); a series is filed under the bounds of its latest
/// sample in the span, and one whose bounds change in the span is counted in `changed`.
/// `layout_only`: one row per bound set, without `k` or counts. `keep` (a `layout`, the bound set's
/// `cityHash64`): counts only for that bound set, whose rows carry `kept` 1 and empty `bounds`.
pub fn histogram_distribution_sql(
    request: &CompileRequest,
    params: &Params,
    step_ns: Option<i128>,
    layout_only: bool,
    keep: Option<i128>,
) -> Result<String, Fail> {
    let (q, span) = (request.query, request.span);
    let Some(m) = &q.metric else {
        return Err(ConditionError::new(
            format!("query {} reads no metric", str_repr(&q.name)),
            "a distribution of a metric reads a histogram metric",
        )
        .into());
    };
    let metric_param = params.add(ParamValue::Str(m.metric.clone()), "String");
    let filter = filter_sql(
        q.filter.as_deref(),
        Signal::Metrics,
        params,
        &filter_env(request, &default_resolver),
    )?;
    let where_sql = format!("MetricName = {metric_param} AND {filter}");
    let p_start = params.add(ParamValue::Str(span.start.ts()), DT64);
    let p_end = params.add(ParamValue::Str(span.end.ts()), DT64);
    let in_lo = if span.lo_inc { ">=" } else { ">" };
    let before = if span.lo_inc { "<" } else { "<=" };
    let in_hi = if span.hi_inc { "<=" } else { "<" };
    let look = span
        .start
        .minus_seconds(BASELINE_LOOKBACK_SECONDS)
        .ok_or_else(|| {
            Refusal::invalid(
                "the metric baseline's hour starts before year 1 (Python raises OverflowError)",
            )
        })?;
    let p_look = params.add(ParamValue::Str(look.ts()), DT64);
    let pts = baseline_reads(
        "metrics_histogram",
        "TimeUnix, Count, BucketCounts, ExplicitBounds",
        "",
        "",
        &where_sql,
        &p_look,
        &p_start,
        &p_end,
        in_lo,
        before,
        in_hi,
        None,
        false,
    );
    let step = match step_ns {
        Some(ns) if ns != 0 => format!("intDiv(toUnixTimestamp64Nano(TimeUnix), {ns})"),
        _ => "0".to_string(),
    };
    let layout = "argMaxIf(ExplicitBounds, TimeUnix, inwin = 1) OVER (PARTITION BY sid) AS series_bounds, uniqExactIf(ExplicitBounds, inwin = 1) OVER (PARTITION BY sid) AS layouts";
    let samples = explicit_histogram_samples(&pts, "", "", &p_start, in_lo, before, false, layout);
    let select = distribution_select(params, layout_only, keep);
    Ok(format!(
        "{samples}, inc AS (\n            SELECT sid, series_bounds, layouts, {step} AS k, {EXPLICIT_MODE} AS mode, {EXPLICIT_BUCKET_COUNT} AS db\n            FROM ordered WHERE inwin = 1\n        ), filed AS (\n            SELECT *, uniqExactIf(sid, layouts = 1) OVER (PARTITION BY series_bounds) AS series,\n                uniqExactIf(sid, layouts > 1) OVER () AS changed\n            FROM inc\n        )\n        {select}"
    ))
}

/// `raw._distribution_select`: the final statement of [`histogram_distribution_sql`]: per bound set
/// and step, per bound set, or the kept bound set's counts.
fn distribution_select(params: &Params, layout_only: bool, keep: Option<i128>) -> String {
    if layout_only {
        return "SELECT series_bounds AS bounds, cityHash64(series_bounds) AS layout, any(series) AS series, any(changed) AS changed FROM filed GROUP BY bounds".to_string();
    }
    let Some(keep) = keep else {
        return "SELECT series_bounds AS bounds, k, sumForEachIf(db, layouts = 1) AS counts, any(series) AS series, any(changed) AS changed FROM filed GROUP BY bounds, k".to_string();
    };
    let p_keep = params.add(ParamValue::Int(keep), "UInt64");
    format!("SELECT cityHash64(series_bounds) AS layout, layout = {p_keep} AS kept, if(kept, CAST([] AS Array(Float64)), series_bounds) AS bounds, if(kept, k, -1) AS step_k, sumForEachIf(db, layouts = 1 AND kept) AS counts, any(series) AS series, any(changed) AS changed FROM filed GROUP BY series_bounds, kept, step_k")
}

/// `raw._explicit_histogram_series_sql`: an explicit histogram's time series in one statement. Per
/// bucket `b`, the `"histogram"` rows a read of that bucket alone returns, added up per group and
/// layout: each sample in the span is differenced from the sample before it (for a bucket's first,
/// the latest sample before the bucket), each series' sums, layout and layout count per bucket
/// (`per_series`) added up per bucket, group and bounds (`series` counts them), and the series whose
/// bounds changed inside a bucket counted in one row per bucket and group (`layouts` > 1).
fn explicit_histogram_series_sql(
    pts: &str,
    gany: &str,
    galias: &str,
    p_start: &str,
    in_lo: &str,
    before: &str,
    bucket: &str,
) -> String {
    let samples = explicit_histogram_samples(
        pts,
        gany,
        galias,
        p_start,
        in_lo,
        before,
        true,
        &format!("{bucket} AS b"),
    );
    format!(
        "{samples}, inc AS (\n            SELECT b, {galias}sid, ExplicitBounds AS bounds, {EXPLICIT_MODE} AS mode,\n                multiIf(mode = 1, toFloat64(Count), mode = 0, 0., toFloat64(Count) - toFloat64(prev_count)) AS dc,\n                multiIf(mode = 1, Sum, mode = 0, 0., Sum - prev_sum) AS ds,\n                {EXPLICIT_BUCKET_INCREASE} AS db\n            FROM ordered WHERE inwin = 1\n        ), per_series AS (\n            SELECT b, {galias}sid, sum(dc) AS s_total, sum(ds) AS s_sum, sumForEach(db) AS s_counts, any(bounds) AS s_bounds,\n                uniqExact(bounds) AS s_layouts\n            FROM inc GROUP BY b, {galias}sid\n        )\n        SELECT b, {galias}s_layouts > 1 AS changed, if(changed, CAST([] AS Array(Float64)), s_bounds) AS bounds,\n            count() AS series, max(s_layouts) AS layouts, sumForEach(s_counts) AS counts, sum(s_total) AS total,\n            sum(s_sum) AS total_sum\n        FROM per_series GROUP BY b, {galias}changed, bounds"
    )
}

/// `raw._downscaled`: one sample's buckets on one side at its series' lowest scale, `m` the column
/// that holds `2^(Scale - s_min)`.
fn downscaled(offset: &str, counts: &str, m: &str) -> String {
    let index = format!("toInt64({offset}) + k - 1");
    format!("arrayReduce('sumMap', [arrayMap(k -> toInt64(floor(({index}) / {m})), arrayEnumerate({counts}))], [arrayMap(x -> toFloat64(x), {counts})])")
}

/// `raw._EXPONENTIAL_INCREASE`: how an exponential sample counts, from the sample before it and both
/// their buckets at the lowest scale.
fn exponential_increase() -> String {
    format!(
        "multiIf(temp = 1, 1, n = 1, 0, Count < prev_count OR Scale > prev_scale, 1, 2) AS mode,\n                multiIf(mode = 1, toFloat64(Count), mode = 0, 0., toFloat64(Count) - toFloat64(prev_count)) AS dc,\n                multiIf(mode = 1, Sum, mode = 0, 0., Sum - prev_sum) AS ds,\n                multiIf(mode = 1, toFloat64(ZeroCount), mode = 0, 0., toFloat64(ZeroCount) - toFloat64(prev_zero)) AS dz,\n                multiIf(mode = 1, pos, mode = 0, {EMPTY_BUCKETS}, mapSubtract(pos, prev_pos)) AS dp,\n                multiIf(mode = 1, neg, mode = 0, {EMPTY_BUCKETS}, mapSubtract(neg, prev_neg)) AS dn"
    )
}

/// `raw._exponential_histogram_sql`. With `bucket` (a time series), the same per bucket `b`, in one
/// statement: each sample is differenced from the sample before it (for a bucket's first, the latest
/// one before the bucket), both brought to the lowest scale of the series' samples in that bucket,
/// and the rows added up per bucket, group and that scale.
fn exponential_histogram_sql(
    pts: &str,
    gany: &str,
    galias: &str,
    p_start: &str,
    in_lo: &str,
    before: &str,
    bucket: &str,
) -> String {
    let columns = EXPONENTIAL_COLUMNS.join(", ");
    let samples = format!(
        "WITH {pts}, base AS (\n            SELECT {gany}sid, max(TimeUnix) AS b_t, argMax(Count, TimeUnix) AS b_c, argMax(Sum, TimeUnix) AS b_s,\n                argMax(ZeroCount, TimeUnix) AS b_z, argMax(Scale, TimeUnix) AS b_sc,\n                argMax(PositiveOffset, TimeUnix) AS b_po, argMax(PositiveBucketCounts, TimeUnix) AS b_pb,\n                argMax(NegativeOffset, TimeUnix) AS b_no, argMax(NegativeBucketCounts, TimeUnix) AS b_nb,\n                argMax(temp, TimeUnix) AS b_temp\n            FROM pts WHERE TimeUnix {before} {p_start} GROUP BY sid\n        ), seq AS (\n            SELECT {galias}sid, TimeUnix, {columns}, temp, 1 AS inwin FROM pts WHERE TimeUnix {in_lo} {p_start}\n            UNION ALL SELECT {galias}sid, b_t AS TimeUnix, b_c AS Count, b_s AS Sum, b_z AS ZeroCount, b_sc AS Scale,\n                b_po AS PositiveOffset, b_pb AS PositiveBucketCounts, b_no AS NegativeOffset, b_nb AS NegativeBucketCounts,\n                b_temp AS temp, 0 AS inwin FROM base\n        )"
    );
    let window = "WINDOW w AS (PARTITION BY sid ORDER BY TimeUnix ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)";
    let increase = exponential_increase();
    if !bucket.is_empty() {
        // The sample before each one is lagged as stored and brought to the lowest scale of the
        // current sample's bucket.
        let at_lowest = [
            (
                "pos",
                downscaled("PositiveOffset", "PositiveBucketCounts", "m"),
            ),
            (
                "neg",
                downscaled("NegativeOffset", "NegativeBucketCounts", "m"),
            ),
            ("prev_pos", downscaled("prev_po", "prev_pb", "prev_m")),
            ("prev_neg", downscaled("prev_no", "prev_nb", "prev_m")),
        ]
        .iter()
        .map(|(name, sql)| format!("{sql} AS {name}"))
        .collect::<Vec<_>>()
        .join(", ");
        return format!(
            "{samples}, ordered AS (\n            SELECT *, {bucket} AS b, row_number() OVER w AS n, lagInFrame(Count) OVER w AS prev_count,\n                lagInFrame(Sum) OVER w AS prev_sum, lagInFrame(ZeroCount) OVER w AS prev_zero, lagInFrame(Scale) OVER w AS prev_scale,\n                lagInFrame(PositiveOffset) OVER w AS prev_po, lagInFrame(PositiveBucketCounts) OVER w AS prev_pb,\n                lagInFrame(NegativeOffset) OVER w AS prev_no, lagInFrame(NegativeBucketCounts) OVER w AS prev_nb\n            FROM seq {window}\n        ), lowest AS (\n            SELECT *, min(Scale) OVER (PARTITION BY sid, b) AS s_min FROM ordered WHERE inwin = 1\n        ), scaled AS (\n            SELECT *, toInt64(exp2(greatest(Scale - s_min, 0))) AS m, toInt64(exp2(greatest(prev_scale - s_min, 0))) AS prev_m,\n                {at_lowest}\n            FROM lowest\n        ), inc AS (\n            SELECT b, {galias}s_min, {increase} FROM scaled\n        )\n        SELECT b, {galias}s_min AS scale, sum(dc) AS total, sum(ds) AS total_sum, sum(dz) AS zero_count,\n            sumMap(tupleElement(dp, 1), tupleElement(dp, 2)) AS positive, sumMap(tupleElement(dn, 1), tupleElement(dn, 2)) AS negative\n        FROM inc GROUP BY b, {galias}s_min"
        );
    }
    let positive = downscaled("PositiveOffset", "PositiveBucketCounts", "m");
    let negative = downscaled("NegativeOffset", "NegativeBucketCounts", "m");
    format!(
        "{samples}, lowest AS (\n            SELECT *, minIf(Scale, inwin = 1) OVER (PARTITION BY sid) AS s_min FROM seq\n        ), scaled AS (\n            SELECT {galias}sid, TimeUnix, Count, Sum, ZeroCount, Scale, temp, inwin, s_min,\n                toInt64(exp2(greatest(Scale - s_min, 0))) AS m, {positive} AS pos, {negative} AS neg\n            FROM lowest\n        ), ordered AS (\n            SELECT *, row_number() OVER w AS n, lagInFrame(Count) OVER w AS prev_count, lagInFrame(Sum) OVER w AS prev_sum,\n                lagInFrame(ZeroCount) OVER w AS prev_zero, lagInFrame(Scale) OVER w AS prev_scale,\n                lagInFrame(pos) OVER w AS prev_pos, lagInFrame(neg) OVER w AS prev_neg\n            FROM scaled {window}\n        ), inc AS (\n            SELECT {galias}sid, s_min, inwin,\n                {increase}\n            FROM ordered\n        )\n        SELECT {galias}sid, min(s_min) AS scale, sumIf(dc, inwin = 1) AS total, sumIf(ds, inwin = 1) AS total_sum,\n            sumIf(dz, inwin = 1) AS zero_count, sumMapIf(tupleElement(dp, 1), tupleElement(dp, 2), inwin = 1) AS positive,\n            sumMapIf(tupleElement(dn, 1), tupleElement(dn, 2), inwin = 1) AS negative, max(inwin) AS present\n        FROM inc GROUP BY {galias}sid HAVING present = 1"
    )
}

/// `raw.METRIC_TYPE_RECENT_WINDOW`.
const METRIC_TYPE_RECENT_WINDOW: &str = "INTERVAL 1 DAY";

/// `raw.metric_types_sql`: which view holds each metric (one row per view that has it): `name`,
/// `kind`, `mono`. `recent` reads only the last day's samples.
pub fn metric_types_sql(names: &[String], params: &Params, recent: bool) -> String {
    let mut branches = Vec::new();
    for name in names {
        let p = params.add(ParamValue::Str(name.clone()), "String");
        let where_ = if recent {
            format!("MetricName = {p} AND TimeUnix >= now() - {METRIC_TYPE_RECENT_WINDOW}")
        } else {
            format!("MetricName = {p}")
        };
        branches.push(format!("SELECT name, kind, mono FROM (SELECT MetricName AS name, 'gauge' AS kind, true AS mono FROM metrics_gauge WHERE {where_} LIMIT 1)"));
        branches.push(format!("SELECT name, kind, mono FROM (SELECT MetricName AS name, 'sum' AS kind, IsMonotonic AS mono FROM metrics_sum WHERE {where_} LIMIT 1)"));
        branches.push(format!(
            "SELECT name, kind, mono FROM (SELECT MetricName AS name, 'histogram' AS kind, true AS mono FROM metrics_histogram WHERE {where_} LIMIT 1)"
        ));
        branches.push(format!(
            "SELECT name, kind, mono FROM (SELECT MetricName AS name, 'exponential_histogram' AS kind, true AS mono FROM {EXPONENTIAL_HISTOGRAM_VIEW} WHERE {where_} LIMIT 1)"
        ));
    }
    branches.join(" UNION ALL ")
}

/// `raw.metric_type_fits`: whether `metric_sql` reads `metric` as `mtype` instead of refusing it for
/// that type alone.
pub fn metric_type_fits(metric: &MetricAggregation, mtype: MetricType) -> bool {
    if mtype == MetricType::Histogram {
        return matches!(metric.time, None | Some(MetricTime::Increase))
            && (percentile_level(&metric.space).is_some()
                || metric.space == "avg"
                || HISTOGRAM_EXTREMES.contains(&metric.space.as_str()));
    }
    !matches!(
        metric.time,
        Some(MetricTime::Increase) | Some(MetricTime::Rate)
    ) || matches!(mtype, MetricType::Counter | MetricType::UpdownCounter)
}

/// `raw.ROW_HASH_V1`: a log row's identity before `EventName` joined it, frozen so a partial V1
/// cursor finishes its ingestion microsecond in its own order.
pub const ROW_HASH_V1: &str = "lower(hex(cityHash64(Timestamp, TraceId, SpanId, TraceFlags, SeverityText, SeverityNumber, ServiceName, Body, \
ResourceSchemaUrl, toString(mapSort(ResourceAttributes)), ScopeSchemaUrl, ScopeName, ScopeVersion, \
toString(mapSort(ScopeAttributes)), toString(mapSort(LogAttributes)))))";

/// `raw.READ_THROUGH`: a cursor hash that sorts after every row hash.
pub const READ_THROUGH: &str = "~";

/// `raw.new_rows_sql`: matching log rows after the cursor `(after, after_hash)` and ingested by
/// `upto`, unseen, one per row hash, ordered by ingestion microsecond then hash, at most `limit`
/// (Decision 8). Rows whose own `Timestamp` is at or before `oldest` aren't read.
#[allow(clippy::too_many_arguments)]
pub fn new_rows_sql(
    request: &CompileRequest,
    after: Timestamp,
    after_hash: Option<&str>,
    upto: Timestamp,
    oldest: Timestamp,
    limit: usize,
    params: &Params,
    legacy_hash: bool,
) -> Result<String, Fail> {
    let q = request.query;
    let row_hash = if legacy_hash {
        ROW_HASH_V1
    } else {
        crate::fields::ROW_HASH
    };
    let tick = |t: Timestamp| {
        t.plus_micros(1).ok_or_else(|| {
            Fail::Refused(Refusal::invalid(
                "a cursor at the end of time (Python raises OverflowError)",
            ))
        })
    };
    let p_after = params.add(ParamValue::Str(after.ts()), DT64);
    let p_next = params.add(ParamValue::Str(tick(after)?.ts()), DT64);
    let p_before = params.add(ParamValue::Str(tick(upto)?.ts()), DT64);
    let p_oldest = params.add(ParamValue::Str(oldest.ts()), DT64);
    let p_hash = params.add(
        ParamValue::Str(after_hash.unwrap_or(READ_THROUGH).to_string()),
        "String",
    );
    let fresh = filter_sql(
        q.filter.as_deref(),
        Signal::Logs,
        params,
        &filter_env(request, &default_resolver),
    )?;
    let seen = filter_sql(
        q.filter.as_deref(),
        Signal::Logs,
        params,
        &filter_env(request, &default_resolver),
    )?;
    Ok(format!(
        "WITH new_rows AS (\n            SELECT Timestamp, toDateTime64(IngestedAt, 6, 'UTC') AS ingested, ServiceName, SeverityText, Body, TraceId, SpanId,\n                LogAttributes, {row_hash} AS h\n            FROM logs WHERE IngestedAt >= {p_after} AND IngestedAt < {p_before} AND Timestamp > {p_oldest}\n                AND TimestampTime >= toDateTime({p_oldest}) AND {fresh}\n        )\n        SELECT * FROM (\n            SELECT * FROM new_rows\n            WHERE (ingested > {p_after} OR h > {p_hash}) AND h NOT IN (\n                SELECT {row_hash} FROM logs\n                WHERE IngestedAt < {p_next} AND (IngestedAt < {p_after} OR {row_hash} <= {p_hash})\n                    AND Timestamp IN (SELECT Timestamp FROM new_rows) AND TimestampTime >= toDateTime({p_oldest}) AND {seen}\n            )\n            ORDER BY h, ingested LIMIT 1 BY h\n        )\n        ORDER BY ingested, h LIMIT {limit}"
    ))
}

/// `raw.NEW_ROW_TYPED_EXTRAS`: what a typed event needs for its new-row result, with `TailStates`
/// after `StatePack` when the read has a tail.
pub const NEW_ROW_TYPED_EXTRAS: [&str; 5] = [
    "EncodingId",
    "StatePack",
    "BindingObservationId",
    "BindingOwner",
    "BindingRevision",
];

/// `raw.WAITING_FIRST`: the column holding when the first event the read can't return yet was
/// stored, or NULL; a result with no typed rows is one row with an empty `h`.
pub const WAITING_FIRST: &str = "waiting_first";

/// `raw.typed_new_rows_sql`: [`new_rows_sql`] over the typed events, or None when rule 2 skips
/// them. With `wait_since`, the same statement also returns, in [`WAITING_FIRST`], the microsecond of
/// the first event stored from `wait_since` whose catalog rows this replica hasn't seen.
#[allow(clippy::too_many_arguments)]
pub fn typed_new_rows_sql(
    request: &CompileRequest,
    after: Timestamp,
    after_hash: Option<&str>,
    upto: Timestamp,
    oldest: Timestamp,
    limit: usize,
    params: &Params,
    wait_since: Option<Timestamp>,
) -> Result<Option<String>, Fail> {
    let q = request.query;
    let Some(catalog) = request.observations else {
        return Ok(None);
    };
    check_capture_metadata(q, Some(catalog), request.parser)?;
    let filter = match q.filter_text() {
        Some(text) => Some(call::filter(request.parser, text)?),
        None => None,
    };
    if skip_reason(Signal::Logs, filter.as_ref(), Some(catalog), &q.derived).is_some() {
        return Ok(None);
    }
    let (prune, _) = pruning(Signal::Logs, filter.as_ref(), catalog, &q.derived);
    let tick = |t: Timestamp| {
        t.plus_micros(1).ok_or_else(|| {
            Fail::Refused(Refusal::invalid(
                "a cursor at the end of time (Python raises OverflowError)",
            ))
        })
    };
    let p_after = params.add(ParamValue::Str(after.ts()), DT64);
    let p_next = params.add(ParamValue::Str(tick(after)?.ts()), DT64);
    let p_before = params.add(ParamValue::Str(tick(upto)?.ts()), DT64);
    let p_oldest = params.add(ParamValue::Str(oldest.ts()), DT64);
    let p_hash = params.add(
        ParamValue::Str(after_hash.unwrap_or(READ_THROUGH).to_string()),
        "String",
    );
    let fresh_read = TypedRead::new(
        Signal::Logs,
        catalog,
        None,
        prune.clone(),
        Vec::new(),
        Vec::new(),
        &["RowId", "LogAttributes"],
        vec![
            format!("IngestedAt >= {p_after}"),
            format!("IngestedAt < {p_before}"),
            format!("Timestamp > {p_oldest}"),
        ],
        Some("__observation_new_rows__"),
    )?;
    let seen_read = TypedRead::new(
        Signal::Logs,
        catalog,
        None,
        prune,
        Vec::new(),
        Vec::new(),
        &["RowId"],
        vec![
            format!("IngestedAt < {p_next}"),
            format!("Timestamp > {p_oldest}"),
        ],
        Some("__observation_seen_rows__"),
    )?;
    let fresh_resolver = |s: Signal, n: &str| fresh_read.resolve(s, n);
    let seen_resolver = |s: Signal, n: &str| seen_read.resolve(s, n);
    let fresh = filter_sql(
        q.filter.as_deref(),
        Signal::Logs,
        params,
        &filter_env(request, &fresh_resolver),
    )?;
    let seen = filter_sql(
        q.filter.as_deref(),
        Signal::Logs,
        params,
        &filter_env(request, &seen_resolver),
    )?;
    let mut extras = NEW_ROW_TYPED_EXTRAS.to_vec();
    if fresh_read.tail() {
        extras.insert(2, "TailStates");
    }
    let extras = extras.join(", ");
    let fresh_token = &fresh_read.token;
    let seen_token = &seen_read.token;
    let sql = format!(
        "WITH new_rows AS (\n            SELECT Timestamp, toDateTime64(IngestedAt, 6, 'UTC') AS ingested, ServiceName, SeverityText, Body, TraceId, SpanId,\n                LogAttributes, RowId AS h, {extras}\n            FROM {fresh_token} WHERE {fresh}\n        )\n        SELECT * FROM (\n            SELECT * FROM new_rows\n            WHERE (ingested > {p_after} OR h > {p_hash}) AND h NOT IN (\n                SELECT RowId FROM {seen_token}\n                WHERE (IngestedAt < {p_after} OR RowId <= {p_hash}) AND Timestamp IN (SELECT Timestamp FROM new_rows) AND {seen}\n            )\n            ORDER BY h, ingested LIMIT 1 BY h\n        )\n        ORDER BY ingested, h LIMIT {limit}"
    );
    let inner = fresh_read.bind(&sql, params)?;
    let bound = seen_read.bind(&inner, params)?;
    let Some(wait_since) = wait_since else {
        return Ok(Some(bound));
    };
    let joined = fresh_read.catalogs_joined();
    let missing: Vec<String> = [
        ("obs_bindings", "BindingId"),
        ("obs_resources", "ResourceId"),
    ]
    .iter()
    .filter(|(view, _)| joined.contains(view))
    .map(|(view, column)| format!("{column} NOT IN (SELECT {column} FROM {view})"))
    .collect();
    if missing.is_empty() {
        return Ok(Some(bound));
    }
    let p_since = params.add(ParamValue::Str(wait_since.ts()), DT64);
    let cutoff = crate::compile::observation::READ_CUTOFF_DAYS;
    let waiting = format!(
        "SELECT toUInt8(1) AS k, toStartOfMicrosecond(minOrNull(IngestedAt)) AS {WAITING_FIRST} FROM obs_events WHERE IngestedAt >= {p_since} AND IngestedAt < {p_before} AND Timestamp > {p_oldest} AND Timestamp >= now64(9) - INTERVAL {cutoff} DAY AND ({})",
        missing.join(" OR ")
    );
    Ok(Some(format!(
        "SELECT * EXCEPT (k) FROM (SELECT *, toUInt8(1) AS k FROM ({bound})) AS typed_rows RIGHT JOIN ({waiting}) AS waiting USING k"
    )))
}
