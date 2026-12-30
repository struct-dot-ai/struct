//! A query document's row results (`results`): one trace's spans (`_trace`)
//! and the traces that match a query, summarized (`_trace_summary`). They read raw rows only, each
//! recorded as a direct read (`Runner.direct_read`, the planner's `row_result_reason`).
//!
//! A trace reads today's spans and, when there are span encodings, the typed spans. Python reads
//! the two at once (`gather_cancelling`); this port reads them one after the other in that order,
//! the order a replay of Python asks for them, and the first source's failure wins as in Python.

use crate::compile::decode::surface;
use crate::compile::observation::{id_equalities, TypedRead};
use crate::compile::raw::{observation_side, source_where};
use crate::compile::runner::Runner;
use crate::compile::spans::Span;
use crate::compile::sql::{span_where, Params};
use crate::contract::{Query, QueryDoc, Signal};
use crate::errors::{Fail, Refusal};
use crate::paging::Key;
use crate::parse::{FilterNode, Value};
use crate::results::{cursor_mismatch, obj, Paging};
use crate::time::Timestamp;
use crate::value::{ParamValue, Row, RowValue};

/// `planner.row_result_reason`: why a row result reads raw rows.
pub fn row_result_reason(result: &str) -> String {
    format!("{result} results return rows, which only raw data has")
}

/// `results._TRACE_COLUMNS`.
const TRACE_COLUMNS: &str = "SpanId AS id, ParentSpanId AS parent, SpanName AS name, ServiceName AS service, toUnixTimestamp64Nano(Timestamp) AS ts, toFloat64(DurationMs) AS duration, StatusCode AS status";
/// `results.MAX_TRACE_SPANS`: the most distinct spans a trace result reads from each source.
pub const MAX_TRACE_SPANS: usize = 100_000;
/// `results._TRACE_COPY`: which stored copy of a span a trace reads when its copies aren't merged.
const TRACE_COPY: &str = "cityHash64(parent, name, service, ts, duration, status)";

/// A row's column, or an invalid-read refusal naming it.
pub(crate) fn column<'r>(row: &'r Row, name: &str) -> Result<&'r RowValue, Fail> {
    row.get(name).ok_or_else(|| {
        Refusal::invalid(format!(
            "a row without column {name} (Python raises KeyError)"
        ))
        .into()
    })
}

/// `int(value)` of a ClickHouse integer.
pub(crate) fn int(row: &Row, name: &str) -> Result<i128, Fail> {
    match column(row, name)? {
        RowValue::Int(i) => Ok(*i),
        RowValue::Bool(b) => Ok(i128::from(*b)),
        other => Err(Refusal::unsupported(format!(
            "column {name} read as {other:?}, not an integer"
        ))
        .into()),
    }
}

/// `str(value)` of a ClickHouse string.
fn text(value: &RowValue, name: &str) -> Result<String, Fail> {
    match value {
        RowValue::Str(s) => Ok(s.clone()),
        other => {
            Err(Refusal::unsupported(format!("column {name} read as {other:?}, not text")).into())
        }
    }
}

/// `_EPOCH + timedelta(microseconds=ns // 1_000)`, as `iso_us` writes it.
fn nanos_iso(ns: i128) -> Result<String, Fail> {
    i64::try_from(ns.div_euclid(1_000))
        .ok()
        .and_then(Timestamp::from_unix_micros)
        .map(Timestamp::iso_us)
        .ok_or_else(|| {
            Refusal::invalid(
                "a span time past the times Python can represent (Python raises OverflowError)",
            )
            .into()
        })
}

/// `results._trace_source`: one source's earliest [`MAX_TRACE_SPANS`] distinct spans and how many
/// distinct span ids it holds (counted only when the read is full).
async fn trace_source(
    runner: &mut Runner,
    sql: &str,
    params: Vec<(String, ParamValue)>,
) -> Result<(Vec<Row>, i128), Fail> {
    let distinct = format!("SELECT * FROM ({sql}) ORDER BY id ASC, {TRACE_COPY} ASC LIMIT 1 BY id");
    let rows = runner
        .execute(
            format!("SELECT * FROM ({distinct}) ORDER BY ts ASC, id ASC LIMIT {MAX_TRACE_SPANS}"),
            params.clone(),
            &[],
        )
        .await?;
    if rows.len() < MAX_TRACE_SPANS {
        let n = i128::try_from(rows.len()).unwrap_or(i128::MAX);
        return Ok((rows, n));
    }
    let counted = runner
        .execute(
            format!("SELECT uniqExact(id) AS n FROM ({sql})"),
            params,
            &[],
        )
        .await?;
    let [count] = counted.as_slice() else {
        return Err(Refusal::invalid(
            "a count read returned other than one row (Python raises ValueError)",
        )
        .into());
    };
    Ok((rows, int(count, "n")?))
}

/// `results._trace`: today's spans and, when there are span encodings, the typed spans, in tree
/// order; `truncated` and `totalSpans` when either source held more than it read.
pub(crate) async fn trace(
    runner: &mut Runner,
    doc: &QueryDoc,
    span: Span,
) -> Result<RowValue, Fail> {
    let trace_id = doc.trace_id.clone().unwrap_or_default();
    let params = Params::new();
    let mut where_ = span_where(&params, &span, "Timestamp", None);
    where_.push(format!(
        "TraceId = {}",
        params.add(ParamValue::Str(trace_id.clone()), "String")
    ));
    let today = format!(
        "SELECT {TRACE_COLUMNS} FROM traces WHERE {}",
        where_.join(" AND ")
    );
    let mut sources = vec![(today, params.into_values())];
    if let Some(catalog) = runner.observations.clone() {
        if !catalog.of(Signal::Traces).is_empty() {
            let typed_params = Params::new();
            // `id_equalities("traces", f"trace_id = {json.dumps(trace_id)}")`: a trace id is letters,
            // digits, `_` and `-`, so the text parses to this comparison.
            let ids = if trace_id.is_empty() {
                Vec::new()
            } else {
                id_equalities(Some(&FilterNode::Cmp {
                    key: "trace_id".to_string(),
                    op: "=".to_string(),
                    value: Value::Str(trace_id.clone()),
                    negated: false,
                }))
                .0
            };
            let typed = TypedRead::new(
                Signal::Traces,
                &catalog,
                Some(span),
                None,
                ids,
                Vec::new(),
                &[],
                Vec::new(),
                None,
            )?
            .for_trace_result();
            let sql = format!(
                "SELECT {TRACE_COLUMNS} FROM {} WHERE TraceId = {}",
                TypedRead::RELATION,
                typed_params.add(ParamValue::Str(trace_id.clone()), "String")
            );
            let bound = typed.bind(&sql, &typed_params)?;
            sources.push((bound, typed_params.into_values()));
        }
    }
    // `gather_cancelling`: a replay, whose reads answer at once, reads every source in order even
    // after one fails, and the first source's failure is the one raised.
    let mut parts = Vec::with_capacity(sources.len());
    for (sql, values) in sources {
        let part = trace_source(runner, &sql, values).await;
        if let Err(Fail::Refused(r)) = part {
            return Err(Fail::Refused(r));
        }
        parts.push(part);
    }
    let mut spans: Vec<Row> = Vec::new();
    let (mut truncated, mut total) = (false, 0i128);
    for part in parts {
        let (rows, n) = part?;
        truncated |= n > i128::try_from(rows.len()).unwrap_or(i128::MAX);
        total = total
            .checked_add(n)
            .ok_or_else(|| Refusal::invalid("a trace's span counts overflow 128 bits"))?;
        spans.extend(rows);
    }
    let mut items = vec![("spans", RowValue::Array(order_trace(&spans)?))];
    if truncated {
        items.push(("truncated", RowValue::Bool(true)));
        items.push(("totalSpans", RowValue::Int(total)));
    }
    Ok(obj(items))
}

/// `results.order_trace`: parent before child, siblings by start time then id; a span whose parent
/// isn't in the trace is a root. Each span's start is its `ts` (nanoseconds) as `iso_us` writes it.
fn order_trace(spans: &[Row]) -> Result<Vec<RowValue>, Fail> {
    struct Entry<'r> {
        id: String,
        parent: String,
        ts: i128,
        row: &'r Row,
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(spans.len());
    for row in spans {
        entries.push(Entry {
            id: text(column(row, "id")?, "id")?,
            parent: text(column(row, "parent")?, "parent")?,
            ts: int(row, "ts")?,
            row,
        });
    }
    let ids: std::collections::HashSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    let mut by_parent: std::collections::HashMap<&str, Vec<&Entry>> =
        std::collections::HashMap::new();
    for e in &entries {
        let key = if ids.contains(e.parent.as_str()) {
            e.parent.as_str()
        } else {
            ""
        };
        by_parent.entry(key).or_default().push(e);
    }
    for children in by_parent.values_mut() {
        children.sort_by(|a, b| (a.ts, &a.id).cmp(&(b.ts, &b.id)));
    }
    let mut out = Vec::with_capacity(entries.len());
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    // An explicit stack, not recursion: a trace can be a chain thousands of spans deep.
    let mut stack: Vec<&Entry> = by_parent
        .get("")
        .map(|c| c.iter().rev().copied().collect())
        .unwrap_or_default();
    while let Some(e) = stack.pop() {
        if !seen.insert(e.id.as_str()) {
            continue; // a malformed trace (a span its own ancestor) can't loop forever
        }
        let row = e.row;
        let duration = column(row, "duration")?.py_float().map_err(|err| {
            Refusal::invalid(format!("a span's duration: {} (Python raises)", err.0))
        })?;
        out.push(obj(vec![
            ("id", column(row, "id")?.clone()),
            ("parent", column(row, "parent")?.clone()),
            ("name", column(row, "name")?.clone()),
            ("service", column(row, "service")?.clone()),
            ("start", RowValue::Str(nanos_iso(e.ts)?)),
            ("duration", RowValue::Float(duration)),
            (
                "status",
                RowValue::Str(surface("status", column(row, "status")?)?),
            ),
        ]));
        if let Some(children) = by_parent.get(e.id.as_str()) {
            stack.extend(children.iter().rev().copied());
        }
    }
    Ok(out)
}

/// `results._SUMMARY_COLUMNS`: one trace's spans in the range; `ts` and `finish` in nanoseconds.
const SUMMARY_COLUMNS: &str = "TraceId AS trace, toUnixTimestamp64Nano(Timestamp) AS ts, ts + toInt64(round(toFloat64(DurationMs) * 1000000)) AS finish, ParentSpanId = '' AS root, SpanName AS name, ServiceName AS service, StatusCode = 'Error' AS failed";
/// `results._SUMMARY_AGGREGATES`.
const SUMMARY_AGGREGATES: &str = "trace, min(ts) AS start, max(finish) AS stop, count() AS spans, countIf(failed) AS errors, arraySort(groupUniqArray(service)) AS services, countIf(root) > 0 AS has_root, if(has_root, argMinIf(name, (ts, name), root), argMin(name, (ts, name))) AS root_name, if(has_root, argMinIf(service, (ts, name), root), argMin(service, (ts, name))) AS root_service";

/// The IDs of matching traces and the two sources of spans in the range. The filter
/// chooses IDs across both sources, never which spans to include in a summary.
fn trace_sources<'a>(
    runner: &'a Runner,
    q: &Query,
    span: Span,
    params: &Params,
) -> Result<(String, String, Option<TypedRead<'a>>), Fail> {
    let mut parts = Vec::new();
    runner.with_request(q, span, |request| {
        let today = source_where(request, params, None, false)?;
        parts.push(format!(
            "SELECT TraceId FROM traces WHERE {}",
            today.join(" AND ")
        ));
        if let Some(typed) = observation_side(request, params, None)? {
            let where_ = source_where(request, params, Some(&typed), false)?;
            parts.push(typed.bind(
                &format!(
                    "SELECT TraceId FROM {} WHERE {}",
                    TypedRead::RELATION,
                    where_.join(" AND ")
                ),
                params,
            )?);
        }
        Ok(())
    })?;
    let ids = parts.join(" UNION ALL ");
    let raw = format!(
        "SELECT {SUMMARY_COLUMNS} FROM traces WHERE {}",
        span_where(params, &span, "Timestamp", None).join(" AND ")
    );
    Ok((ids, raw, all_typed_spans(runner, span)?))
}

/// `results._all_typed_spans`: every encoding's typed spans in `span`; None without span encodings.
fn all_typed_spans(runner: &Runner, span: Span) -> Result<Option<TypedRead<'_>>, Fail> {
    match runner.observations.as_deref() {
        Some(catalog) if !catalog.of(Signal::Traces).is_empty() => Ok(Some(TypedRead::new(
            Signal::Traces,
            catalog,
            Some(span),
            None,
            Vec::new(),
            Vec::new(),
            &[],
            Vec::new(),
            None,
        )?)),
        _ => Ok(None),
    }
}

/// `results._matched_trace_spans`: every span in `span` of each trace with a span that matches `q`
/// there, from both sources (today's view and, with span encodings, the typed relation).
pub(crate) fn matched_trace_spans(
    runner: &Runner,
    q: &Query,
    span: Span,
    params: &Params,
) -> Result<String, Fail> {
    let (ids, raw, typed) = trace_sources(runner, q, span, params)?;
    let mut spans = vec![format!("{raw} AND TraceId IN ({ids})")];
    if let Some(typed) = typed {
        spans.push(format!(
            "{} WHERE TraceId IN ({ids})",
            every_typed_span(&typed, "", params)?
        ));
    }
    Ok(spans.join(" UNION ALL "))
}

/// The summary columns, then `more`, of every span of `typed`. It is bound on its own: a filter in
/// the same text would join the catalogs the filter reads, which leaves out a span whose row there
/// is missing. The columns include the span's name, so where an update can rename a span, one whose
/// updates aren't all stored is left out even so.
fn every_typed_span(typed: &TypedRead, more: &str, params: &Params) -> Result<String, Fail> {
    typed.bind(
        &format!(
            "SELECT {SUMMARY_COLUMNS}{more} FROM {}",
            TypedRead::RELATION
        ),
        params,
    )
}

/// `results._MATCHED`: the traces of [`every_trace_span`] with a span that matches the filter.
pub(crate) const MATCHED: &str = " HAVING max(hit) = 1 AND min(ts) < 9223372036854775807";

/// `results._every_trace_span`: the spans of both sources in `span`; for a query with a filter,
/// each with `hit`: 1 where `q` matches the span, else 0. A typed filter that reads a catalog or a
/// span's updates only sees the spans that have theirs, and where an update can rename a span the
/// spans leave out one that lacks its updates, which can still match. Then the filter is read apart
/// from the spans: a row of `hit` 1 for each match, with times that change no trace's.
pub(crate) fn every_trace_span(
    runner: &Runner,
    q: &Query,
    span: Span,
    params: &Params,
) -> Result<String, Fail> {
    let typed = all_typed_spans(runner, span)?;
    runner.with_request(q, span, |request| {
        let matches = |side: Option<&TypedRead>, params: &Params| -> Result<String, Fail> {
            Ok(source_where(request, params, side, false)?.join(" AND "))
        };
        let hit = |side: Option<&TypedRead>| -> Result<String, Fail> {
            match q.filter {
                Some(_) => Ok(format!(", if({}, 1, 0) AS hit", matches(side, params)?)),
                None => Ok(String::new()),
            }
        };
        let mut spans = format!(
            "SELECT {SUMMARY_COLUMNS}{} FROM traces WHERE {}",
            hit(None)?,
            span_where(params, &span, "Timestamp", None).join(" AND ")
        );
        let Some(typed) = &typed else {
            return Ok(spans);
        };
        // where the filter requires a name that no encoding has, none of the typed spans match
        let (mut of_typed, mut apart) = (", 0 AS hit".to_string(), String::new());
        if let Some(matching) = observation_side(request, params, None)? {
            let unsent = Params::new();
            let asked = matches(Some(&matching), &unsent)?;
            matching.bind(&asked, &unsent)?;
            let leaves_out = matching.merges(&asked)
                || typed.merges(SUMMARY_COLUMNS)
                || !matching.catalogs_joined().is_empty();
            if q.filter.is_some() && leaves_out {
                let sql = format!(
                    " UNION ALL SELECT TraceId AS trace, toInt64({}) AS ts, toInt64({}) AS finish, \
                     0 AS root, '' AS name, '' AS service, 0 AS failed, 1 AS hit FROM {} WHERE {}",
                    i64::MAX,
                    i64::MIN,
                    TypedRead::RELATION,
                    matches(Some(&matching), params)?
                );
                apart = matching.bind(&sql, params)?;
            } else {
                of_typed = hit(Some(typed))?;
            }
        }
        spans.push_str(&format!(
            " UNION ALL {}{apart}",
            every_typed_span(typed, &of_typed, params)?
        ));
        Ok(spans)
    })
}

/// Python's `n / d` of two integers: the `f64` nearest the exact quotient (half to even), for a
/// positive `d` and `|n| < 2^64` (any difference of two `Int64` values); None past that.
fn int_true_div(n: i128, d: u64) -> Option<f64> {
    let magnitude = n.unsigned_abs();
    if magnitude >= 1 << 64 || d == 0 {
        return None;
    }
    let value = if magnitude < 1 << 53 {
        // Both are exact as floats, so IEEE division rounds the exact quotient once.
        magnitude as f64 / d as f64
    } else {
        // The quotient with 64 fraction bits, its remainder folded into the lowest bit (far below
        // the 53 kept), so converting it rounds the exact quotient once; scaling back is exact.
        let scaled = magnitude << 64;
        let (q, r) = (scaled / u128::from(d), scaled % u128::from(d));
        (q | u128::from(r != 0)) as f64 * (-64f64).exp2()
    };
    Some(if n < 0 { -value } else { value })
}

/// `results._trace_summary`: one row per trace with a span that matches `q` in `span`, summarizing
/// that trace's spans there, newest first start then trace id; `limit` (default 100) per page, from
/// the cursor on.
pub(crate) async fn trace_summary(
    runner: &mut Runner,
    q: &Query,
    span: Span,
    paging: &Paging<'_>,
) -> Result<RowValue, Fail> {
    if q.signal == Signal::Metrics {
        return Err(Refusal::unsupported("a trace summary of a metrics query").into());
    }
    let params = Params::new();
    let limit = q.limit.filter(|l| *l != 0).unwrap_or(100);
    let (ids, mut spans, typed) = trace_sources(runner, q, span, &params)?;
    if typed.is_some() {
        spans.push_str(&format!(
            " UNION ALL SELECT {SUMMARY_COLUMNS} FROM {}",
            TypedRead::RELATION
        ));
    }
    let mut after = String::new();
    if let Some(cursor) = &paging.cursor {
        let [Key::Int(at)] = cursor.keys.as_slice() else {
            return Err(cursor_mismatch().into());
        };
        let at = params.add(ParamValue::Int(i128::from(*at)), "Int64");
        let row = params.add(ParamValue::Str(cursor.row.clone()), "String");
        after = format!(" HAVING start < {at} OR (start = {at} AND trace > {row})");
    }
    // Rank by the first in-range span of each matching trace, including nonmatching
    // spans. Keep only the start per trace until the page (plus one) is known. The second
    // pass needs the service set and root candidates only for those trace IDs.
    let order = format!("ORDER BY start DESC, trace ASC LIMIT {}", limit + 1);
    let sql = format!(
        "WITH in_range AS ({spans}) SELECT {SUMMARY_AGGREGATES} FROM in_range \
         WHERE trace IN (SELECT trace FROM (SELECT trace, min(ts) AS start FROM in_range \
         WHERE trace IN ({ids}) GROUP BY trace{after} {order})) GROUP BY trace {order}"
    );
    let sql = match typed {
        Some(typed) => typed.bind(&sql, &params)?,
        None => sql,
    };
    let rows = runner.execute(sql, params.into_values(), &[]).await?;
    let kept = usize::try_from(limit).unwrap_or(usize::MAX).min(rows.len());
    let page = rows.get(..kept).unwrap_or(&[]);
    let mut traces = Vec::with_capacity(page.len());
    for r in page {
        let (start, stop) = (int(r, "start")?, int(r, "stop")?);
        // `(int(stop) - int(start)) / 1_000_000`; ClickHouse's Int64 columns keep both within range.
        let duration = stop
            .checked_sub(start)
            .and_then(|nanos| int_true_div(nanos, 1_000_000))
            .ok_or_else(|| {
                Refusal::invalid("a trace summary's start and stop aren't Int64 values")
            })?;
        let services = match column(r, "services")? {
            RowValue::Array(items) => items
                .iter()
                .map(|s| text(s, "services").map(RowValue::Str))
                .collect::<Result<Vec<_>, _>>()?,
            other => return Err(Refusal::unsupported(format!("services read as {other:?}")).into()),
        };
        traces.push(obj(vec![
            (
                "traceId",
                RowValue::Str(text(column(r, "trace")?, "trace")?),
            ),
            ("start", RowValue::Str(nanos_iso(start)?)),
            ("duration", RowValue::Float(duration)),
            (
                "rootName",
                RowValue::Str(text(column(r, "root_name")?, "root_name")?),
            ),
            (
                "rootService",
                RowValue::Str(text(column(r, "root_service")?, "root_service")?),
            ),
            ("hasRoot", RowValue::Bool(int(r, "has_root")? != 0)),
            ("spans", RowValue::Int(int(r, "spans")?)),
            ("errors", RowValue::Int(int(r, "errors")?)),
            ("services", RowValue::Array(services)),
        ]));
    }
    let mut items = vec![("traces", RowValue::Array(traces))];
    if rows.len() > kept {
        items.push(("truncated", RowValue::Bool(true)));
        if let Some(last) = page.last() {
            let start = i64::try_from(int(last, "start")?)
                .map_err(|_| Refusal::invalid("a trace start past 64 bits"))?;
            if let Some(token) = paging.token(
                vec![Key::Int(start)],
                &text(column(last, "trace")?, "trace")?,
            ) {
                items.push(("nextCursor", RowValue::Str(token)));
            }
        }
    }
    Ok(obj(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_division_rounds_as_python_does() {
        // Python: `n / 1_000_000` for these `n`.
        let cases: [(i128, f64); 6] = [
            (1_500_000, 1.5),
            (-3, -3e-06),
            ((1 << 60) + 123_456_789, 1_152_921_504_730.303_7),
            ((1 << 53) + 1, 9_007_199_254.740_993),
            (i128::from(i64::MAX), 9_223_372_036_854.775),
            (-(i128::from(i64::MAX)) - 1, -9_223_372_036_854.775),
        ];
        for (n, want) in cases {
            assert_eq!(int_true_div(n, 1_000_000), Some(want), "{n}");
        }
        assert_eq!(int_true_div(1 << 64, 1_000_000), None);
        assert_eq!(int_true_div(i128::MIN, 1_000_000), None);
    }
}
