//! A query document's raw rows (`results`: `_raw`, `_raw_bound`, `_sort_rows`,
//! `_stored_row`, `_typed_metadata`): the `select` fields of the query's matching rows in its `order`
//! (newest first by default), then by row id, then a span's trace id; `limit` a page (100 by
//! default), from the cursor on.
//!
//! Every row is read with its exact position (`__k<j>` for each order term: a time in nanoseconds, a
//! number, or text as the hex of its bytes; its `id`; a span's trace id), so a cursor can name any
//! row and today's rows and typed Observation records merge on it. After a cursor each source reads
//! the rows that sort after that position: a seek, never an offset. Copies of one log share its id,
//! which is its content, so the cursor counts the copies a page returned (`Cursor.seen`); spans of
//! today's view that share a whole position are read again with their content (`_ROW_CONTENT`) and
//! ordered by it. Time first, the range is read in windows ([`crate::windows`]); any other order in
//! one statement.
//!
//! A merged span read ranks creator rows before merging contributions if they alone determine
//! the filter and order. The output includes capture metadata for `*`, `attributes` and explicit
//! metadata selections. `row_id` is the default (`DEFAULT_ROW_ID`), as the query tools pass none.

use std::cmp::Ordering;

use crate::compile::backend::CompileRequest;
use crate::compile::decode::{as_datetime, surface};
use crate::compile::observation::{
    check_capture_metadata_of, span_metadata, typed_event_metadata, Contribution,
    ObservationCatalog, States, TypedRead, CAPTURE_METADATA, CAPTURE_REFS,
};
use crate::compile::raw::{observation_side, source_where};
use crate::compile::runner::Runner;
use crate::compile::spans::Span;
use crate::compile::sql::{
    default_resolver, exact_float, matches_attribute_value, scalar, FieldResolver, Params,
};
use crate::contract::{Query, Signal};
use crate::deployment_range::AnchoredRange;
use crate::derived::DerivedResolver;
use crate::errors::{Fail, Refusal};
use crate::fields::{attr_map, log_time_bounds, view, FieldKind, ROW_HASH};
use crate::omap::OMap;
use crate::paging::{cursor_token, Cursor, Key};
use crate::results::{cursor_mismatch, obj, Paging};
use crate::sansio::ReadRequest;
use crate::value::{ParamValue, Row, RowValue, SettingValue};
use crate::windows::TimeWalk;

/// `results.MAX_FIELD_CHARS`: a `select: ["*"]` text value longer than this many characters comes
/// back cut, as `{content, truncated, original_length}`.
pub const MAX_FIELD_CHARS: usize = 100_000;

/// `results._TIE` and `results._CONTENT`: the columns a row's tie-break and content are read as.
const TIE: &str = "__tie";
const CONTENT: &str = "__c";

/// `results.DEFAULT_ROW_ID`: the id a raw row carries, a span's id or a log's row hash.
fn default_row_id(signal: Signal) -> &'static str {
    match signal {
        Signal::Traces => "SpanId",
        _ => ROW_HASH,
    }
}

/// `results._ROW_TIE`: a span's tie-break after its id (two traces can hold one span id).
fn row_tie(signal: Signal) -> Option<&'static str> {
    (signal == Signal::Traces).then_some("TraceId")
}

/// `results._ROW_CONTENT`: what tells apart rows of today's view that share a whole position.
fn row_content(signal: Signal) -> Option<&'static str> {
    (signal == Signal::Traces).then_some("lower(hex(cityHash64(*)))")
}

/// `results._TYPED_EXTRAS`: typed columns the server needs to build refs and field states, with
/// `TailStates` after `StatePack` when the read has a tail.
fn typed_extras(signal: Signal, tail: bool) -> Vec<&'static str> {
    match signal {
        Signal::Logs => {
            let mut extras = vec![
                "EncodingId",
                "StatePack",
                "BindingObservationId",
                "BindingOwner",
                "BindingRevision",
                "BatchSeed",
                "Position",
            ];
            if tail {
                extras.insert(2, "TailStates");
            }
            extras
        }
        _ => vec!["Contributed", "SpanCompletion"],
    }
}

/// `results._TYPED_ROW`: a typed record's stored row for `select: ["*"]`, today's view columns in
/// their order.
fn typed_row(signal: Signal) -> &'static [&'static str] {
    match signal {
        Signal::Logs => &[
            "Timestamp",
            "TimestampTime",
            "TraceId",
            "SpanId",
            "TraceFlags",
            "SeverityText",
            "SeverityNumber",
            "ServiceName",
            "Body",
            "ResourceSchemaUrl",
            "ResourceAttributes",
            "ScopeSchemaUrl",
            "ScopeName",
            "ScopeVersion",
            "ScopeAttributes",
            "LogAttributes",
            "IngestedAt",
            "EventName",
            "LogAttributes['log.record.uid'] AS CaptureEventId",
        ],
        _ => &[
            "Timestamp",
            "TraceId",
            "SpanId",
            "ParentSpanId",
            "TraceState",
            "SpanName",
            "SpanKind",
            "ServiceName",
            "ResourceAttributes",
            "ScopeName",
            "ScopeVersion",
            "SpanAttributes",
            "Duration",
            "DurationMs",
            "StatusCode",
            "StatusMessage",
            "CAST([], 'Array(DateTime64(9))') AS `Events.Timestamp`",
            "CAST([], 'Array(String)') AS `Events.Name`",
            "CAST([], 'Array(Map(String, String))') AS `Events.Attributes`",
            "`Links.TraceId`",
            "`Links.SpanId`",
            "`Links.TraceState`",
            "`Links.Attributes`",
            "CaptureCompletion",
        ],
    }
}

/// `results._metadata_name`.
fn metadata_name(name: &str) -> &str {
    name.strip_prefix("attributes.").unwrap_or(name)
}

/// `results._hidden`: a key results never show.
fn hidden_key(key: &str, scope: &crate::scope::ReadScope) -> bool {
    scope.hides(key)
}

/// How an order term's value is read and bound: a time in nanoseconds, a number, or text by its bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyKind {
    Time,
    Number,
    Text,
}

/// One resolved order term (`_order_keys`): its expression, direction and kind.
struct OrderKey {
    expr: String,
    direction: String,
    kind: KeyKind,
}

/// `results.Position`: each order term's value, the row's id, its tie-break.
#[derive(Clone, Debug)]
struct Position {
    keys: Vec<RowValue>,
    row: String,
    tie: String,
}

impl Position {
    /// Python's `==` between two positions: each value by Python's equality (an int equals the float
    /// that holds it, NaN equals nothing), then the id and the tie-break.
    fn same(&self, other: &Position) -> bool {
        self.row == other.row
            && self.tie == other.tie
            && self.keys.len() == other.keys.len()
            && self.keys.iter().zip(&other.keys).all(|(a, b)| py_eq(a, b))
    }
}

/// Which side of a position a seek keeps (`_raw_bound`'s `side`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    /// The rows that sort later.
    After,
    /// Those and the position's own rows.
    From,
    /// The position's rows and those that sort earlier.
    Upto,
}

/// Which source a statement reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Today,
    Typed,
}

/// One row read, with what Python adds to its dict: whether it is a typed record (`__typed`), its
/// content (`__c`: absent for today's spans until they are read with it, `""` for a log and a typed
/// record), and its position.
struct ReadRow {
    row: Row,
    typed: bool,
    content: Option<String>,
    place: Position,
}

/// A number as Python compares it.
#[derive(Clone, Copy)]
enum Num {
    Int(i128),
    Float(f64),
}

fn number(v: &RowValue) -> Option<Num> {
    match v {
        RowValue::Int(i) => Some(Num::Int(*i)),
        RowValue::Bool(b) => Some(Num::Int(i128::from(*b))),
        RowValue::Float(f) => Some(Num::Float(*f)),
        _ => None,
    }
}

/// Python's exact comparison of an int with a float (None for NaN).
fn cmp_int_float(i: i128, f: f64) -> Option<Ordering> {
    const TWO_POW_127: f64 = 170_141_183_460_469_231_731_687_303_715_884_105_728.0;
    if f.is_nan() {
        return None;
    }
    if f >= TWO_POW_127 {
        return Some(Ordering::Less);
    }
    if f < -TWO_POW_127 {
        return Some(Ordering::Greater);
    }
    let whole = f.trunc();
    Some(match i.cmp(&(whole as i128)) {
        Ordering::Equal if f > whole => Ordering::Less,
        Ordering::Equal if f < whole => Ordering::Greater,
        other => other,
    })
}

fn cmp_numbers(a: Num, b: Num) -> Option<Ordering> {
    match (a, b) {
        (Num::Int(x), Num::Int(y)) => Some(x.cmp(&y)),
        (Num::Float(x), Num::Float(y)) => x.partial_cmp(&y),
        (Num::Int(x), Num::Float(y)) => cmp_int_float(x, y),
        (Num::Float(x), Num::Int(y)) => cmp_int_float(y, x).map(Ordering::reverse),
    }
}

/// Python's `<` between two position values: numbers exactly, text by code point; None where Python
/// raises `TypeError` (or a value a position never holds).
fn compare_values(a: &RowValue, b: &RowValue) -> Option<Ordering> {
    match (a, b) {
        (RowValue::Str(x), RowValue::Str(y)) => Some(x.cmp(y)),
        _ => cmp_numbers(number(a)?, number(b)?),
    }
}

/// Python's `==` between two position values (a position holds no value, ints, floats or text).
fn py_eq(a: &RowValue, b: &RowValue) -> bool {
    match (a, b) {
        (RowValue::Null, RowValue::Null) => true,
        (RowValue::Str(x), RowValue::Str(y)) => x == y,
        _ => match (number(a), number(b)) {
            (Some(x), Some(y)) => cmp_numbers(x, y) == Some(Ordering::Equal),
            _ => false,
        },
    }
}

/// A cursor key as the value a row holds.
fn key_value(key: &Key) -> RowValue {
    match key {
        Key::None => RowValue::Null,
        Key::Int(i) => RowValue::Int(i128::from(*i)),
        Key::Float(f) => RowValue::Float(*f),
        Key::Str(s) => RowValue::Str(s.clone()),
    }
}

/// A position value as a cursor key (`json.dumps` of it).
fn key_of(value: &RowValue) -> Result<Key, Fail> {
    match value {
        RowValue::Null => Ok(Key::None),
        RowValue::Int(i) => i64::try_from(*i).map(Key::Int).map_err(|_| {
            Refusal::unsupported("a raw row's position past 64 bits in a cursor").into()
        }),
        RowValue::Float(f) => Ok(Key::Float(*f)),
        RowValue::Str(s) => Ok(Key::Str(s.clone())),
        RowValue::Bool(_) => {
            Err(Refusal::unsupported("a raw row's position read as a bool").into())
        }
        other => Err(Refusal::invalid(format!(
            "a raw row's position read as {other:?} (Python's json.dumps raises TypeError)"
        ))
        .into()),
    }
}

/// A row's column, or an invalid-read refusal naming it (Python raises `KeyError`).
fn column<'r>(row: &'r Row, name: &str) -> Result<&'r RowValue, Fail> {
    row.get(name).ok_or_else(|| {
        Refusal::invalid(format!(
            "a raw row without column {name} (Python raises KeyError)"
        ))
        .into()
    })
}

/// `str(value)` of a column.
fn text_of(value: &RowValue, name: &str) -> Result<String, Fail> {
    value
        .py_str()
        .map_err(|e| Refusal::invalid(format!("column {name}: {}", e.0)).into())
}

/// `results._field_sql`: a field's expression (a number's Float64 one) and its kind.
fn field_sql(
    signal: Signal,
    name: &str,
    resolver: FieldResolver,
) -> Result<(String, FieldKind), Fail> {
    let f = scalar(resolver(signal, name)?, name, "select or order")?;
    let expr = if f.kind == FieldKind::Number {
        f.num_sql
    } else {
        f.sql
    };
    Ok((expr, f.kind))
}

/// `_HEX.fullmatch`: text that is the hex of whole bytes.
fn hex_bytes(text: &str) -> bool {
    text.len().is_multiple_of(2) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `results._raw_bound`: one source's rows on one side of `position` in the result's order, as
/// `WHERE` predicates. A row sorts later when its first position column that differs does. With
/// `bound_time`, when time orders the result first, the position's time also bounds `Timestamp`
/// (and `TimestampTime` for logs) on its own. A number is bound by its bits, text by its bytes.
#[allow(clippy::too_many_arguments)]
fn raw_bound(
    signal: Signal,
    keys: &[OrderKey],
    id_sql: &str,
    tie_sql: Option<&str>,
    position: &Position,
    params: &Params,
    side: Side,
    bound_time: bool,
) -> Result<Vec<String>, Fail> {
    if position.keys.len() != keys.len() {
        return Err(cursor_mismatch().into());
    }
    let later = side != Side::Upto;
    // (expression, how a row on this side compares, the position's value)
    let mut columns: Vec<(String, &str, String)> = Vec::with_capacity(keys.len() + 2);
    for (key, value) in keys.iter().zip(&position.keys) {
        let bound = match key.kind {
            KeyKind::Time => match value {
                RowValue::Int(i) => format!(
                    "fromUnixTimestamp64Nano({}, 'UTC')",
                    params.add(ParamValue::Int(*i), "Int64")
                ),
                RowValue::Bool(_) => {
                    return Err(Refusal::unsupported("a time position read as a bool").into())
                }
                _ => return Err(cursor_mismatch().into()),
            },
            KeyKind::Number => match number(value) {
                // `exact_float`: the IEEE 754 bits of `float(value)`.
                Some(Num::Int(i)) => exact_float(i as f64, params),
                Some(Num::Float(f)) => exact_float(f, params),
                None if matches!(value, RowValue::Null | RowValue::Str(_)) => {
                    return Err(cursor_mismatch().into())
                }
                None => {
                    return Err(Refusal::unsupported(format!(
                        "a number position read as {value:?}"
                    ))
                    .into())
                }
            },
            KeyKind::Text => match value {
                RowValue::Str(s) if hex_bytes(s) => {
                    format!(
                        "unhex({})",
                        params.add(ParamValue::Str(s.clone()), "String")
                    )
                }
                _ => return Err(cursor_mismatch().into()),
            },
        };
        let op = if (key.direction == "asc") == later {
            ">"
        } else {
            "<"
        };
        columns.push((key.expr.clone(), op, bound));
    }
    let op = if later { ">" } else { "<" };
    columns.push((
        id_sql.to_string(),
        op,
        params.add(ParamValue::Str(position.row.clone()), "String"),
    ));
    if let Some(tie) = tie_sql {
        columns.push((
            tie.to_string(),
            op,
            params.add(ParamValue::Str(position.tie.clone()), "String"),
        ));
    }
    let mut same: Vec<String> = Vec::with_capacity(columns.len());
    let mut sides: Vec<String> = Vec::with_capacity(columns.len());
    let n = columns.len();
    for (i, (expr, op, bound)) in columns.iter().enumerate() {
        let inclusive = if i + 1 == n && side != Side::After {
            "="
        } else {
            ""
        };
        let mut branch = same.clone();
        branch.push(format!("{expr} {op}{inclusive} {bound}"));
        sides.push(format!("({})", branch.join(" AND ")));
        same.push(format!("{expr} = {bound}"));
    }
    let mut where_ = vec![format!("({})", sides.join(" OR "))];
    if let (Some(first), Some((_, _, bound))) = (keys.first(), columns.first()) {
        if bound_time && first.kind == KeyKind::Time {
            // This side holds the later times.
            let onward = (first.direction == "asc") == later;
            where_.push(format!(
                "{} {} {bound}",
                first.expr,
                if onward { ">=" } else { "<=" }
            ));
            if signal == Signal::Logs {
                where_.extend(if onward {
                    log_time_bounds(Some(bound), None)
                } else {
                    log_time_bounds(None, Some(bound))
                });
            }
        }
    }
    Ok(where_)
}

/// `results._sort_rows`: rows of both sources in today's order: each key in its direction, values
/// first, then NaN, then NULL, as ClickHouse orders them; then the id, ascending; then a span's trace
/// id; then, among rows that share all of that, their content. Stable sorts, last key first.
fn sort_rows(rows: Vec<ReadRow>, directions: &[String]) -> Result<Vec<ReadRow>, Fail> {
    let mut out = rows;
    out.sort_by(|a, b| {
        let content = |r: &ReadRow| r.content.clone().unwrap_or_default();
        (&a.place.row, &a.place.tie, content(a)).cmp(&(&b.place.row, &b.place.tie, content(b)))
    });
    for (j, direction) in directions.iter().enumerate().rev() {
        let (mut values, mut nans, mut nulls) = (Vec::new(), Vec::new(), Vec::new());
        for r in out {
            match r.place.keys.get(j) {
                Some(RowValue::Null) => nulls.push(r),
                Some(RowValue::Float(f)) if f.is_nan() => nans.push(r),
                Some(_) => values.push(r),
                None => {
                    return Err(Refusal::invalid(
                        "a raw row without its position's key (Python raises KeyError)",
                    )
                    .into())
                }
            }
        }
        let mut failed = false;
        values.sort_by(|a, b| {
            let ord = match (a.place.keys.get(j), b.place.keys.get(j)) {
                (Some(x), Some(y)) => compare_values(x, y),
                _ => None,
            };
            let ord = ord.unwrap_or_else(|| {
                failed = true;
                Ordering::Equal
            });
            if direction == "desc" {
                ord.reverse()
            } else {
                ord
            }
        });
        if failed {
            return Err(Refusal::invalid(
                "raw positions of types Python can't order (Python raises TypeError)",
            )
            .into());
        }
        values.append(&mut nans);
        values.append(&mut nulls);
        out = values;
    }
    Ok(out)
}

/// `_stored_row`'s `plain`: times as ISO-8601 UTC text, maps without the keys authors never see.
fn plain(value: &RowValue, scope: &crate::scope::ReadScope) -> RowValue {
    match value {
        RowValue::DateTime(t) => RowValue::Str(t.iso_us()),
        RowValue::Map(items) => RowValue::Map(
            items
                .iter()
                .filter(|(k, _)| !hidden_key(k, scope))
                .map(|(k, v)| (k.clone(), plain(v, scope)))
                .collect::<OMap<String, RowValue>>()
                .into_vec(),
        ),
        RowValue::Array(items) => RowValue::Array(items.iter().map(|v| plain(v, scope)).collect()),
        other => other.clone(),
    }
}

/// `truncate_log_entry`'s `truncate_value`: each text longer than [`MAX_FIELD_CHARS`] characters,
/// at any depth, as `{content, truncated, original_length}`.
fn truncated(value: RowValue) -> RowValue {
    match value {
        RowValue::Str(s) => {
            let length = s.chars().count();
            if length <= MAX_FIELD_CHARS {
                return RowValue::Str(s);
            }
            obj(vec![
                (
                    "content",
                    RowValue::Str(s.chars().take(MAX_FIELD_CHARS).collect()),
                ),
                ("truncated", RowValue::Bool(true)),
                (
                    "original_length",
                    RowValue::Int(i128::try_from(length).unwrap_or(i128::MAX)),
                ),
            ])
        }
        RowValue::Map(items) => {
            RowValue::Map(items.into_iter().map(|(k, v)| (k, truncated(v))).collect())
        }
        RowValue::Array(items) => RowValue::Array(items.into_iter().map(truncated).collect()),
        other => other,
    }
}

fn contribution(value: &RowValue) -> Result<Contribution, Fail> {
    let malformed = || {
        Refusal::invalid("a typed span contribution must have seven fields, or eight with a tail")
    };
    let RowValue::Array(fields) = value else {
        return Err(malformed().into());
    };
    let (position, number, pack, id, owner, revision, done, tail) = match fields.as_slice() {
        [p, n, s, i, o, r, d] => (p, n, s, i, o, r, d, None),
        [p, n, s, i, o, r, d, t] => (p, n, s, i, o, r, d, Some(t)),
        _ => return Err(malformed().into()),
    };
    let int = |v: &RowValue| {
        v.py_int()
            .map_err(|e| Refusal::invalid(format!("column __x_Contributed: {}", e.0)))
    };
    Ok(Contribution {
        creator: int(position)? == 0,
        encoding_id: int(number)?,
        state_pack: int(pack)?,
        tail_states: match tail {
            Some(tail) => tail_states(tail, "__x_Contributed")?,
            None => Vec::new(),
        },
        observation_id: text_of(id, "BindingObservationId")?,
        owner: if owner.truthy() {
            text_of(owner, "BindingOwner")?
        } else {
            String::new()
        },
        revision: int(revision)?,
        completion: if done.truthy() {
            text_of(done, "ContributionCompletion")?
        } else {
            "complete".into()
        },
    })
}

/// The `TailStates` of one typed record: empty when the row has none.
pub(crate) fn tail_states(value: &RowValue, column: &str) -> Result<Vec<i128>, Fail> {
    match value {
        RowValue::Array(items) => items
            .iter()
            .map(|v| {
                v.py_int()
                    .map_err(|e| Refusal::invalid(format!("column {column}: {}", e.0)).into())
            })
            .collect(),
        v if !v.truthy() => Ok(Vec::new()),
        _ => Err(Refusal::invalid(format!("column {column} isn't an array")).into()),
    }
}

/// `results._typed_metadata`: `struct.capture.refs` and `field_states` of one typed record, in
/// today's exact text, from its `__x_` columns.
fn typed_metadata(
    signal: Signal,
    catalog: &ObservationCatalog,
    row: &Row,
) -> Result<Vec<(String, String)>, Fail> {
    // `typed_event_metadata(catalog, {k.removeprefix("__x_"): v ...})`: `int(row.get(k) or 0)` and
    // `str(row.get(k) or "")`.
    let get = |name: &str| row.get(&format!("__x_{name}"));
    let int_or_zero = |name: &str| -> Result<i128, Fail> {
        match get(name) {
            Some(v) if v.truthy() => v
                .py_int()
                .map_err(|e| Refusal::invalid(format!("column __x_{name}: {}", e.0)).into()),
            _ => Ok(0),
        }
    };
    let text_or_empty = |name: &str| -> Result<String, Fail> {
        match get(name) {
            Some(v) if v.truthy() => text_of(v, name),
            _ => Ok(String::new()),
        }
    };
    if signal == Signal::Traces {
        let parts = match get("Contributed") {
            Some(RowValue::Array(values)) => values
                .iter()
                .map(contribution)
                .collect::<Result<Vec<_>, _>>()?,
            Some(other) if other.truthy() => {
                return Err(
                    Refusal::invalid("a typed span's Contributed column isn't an array").into(),
                )
            }
            _ => Vec::new(),
        };
        return Ok(span_metadata(
            catalog,
            &parts,
            &text_or_empty("SpanCompletion")?,
        ));
    }
    let tail = match get("TailStates") {
        Some(v) => tail_states(v, "__x_TailStates")?,
        None => Vec::new(),
    };
    Ok(typed_event_metadata(
        catalog,
        int_or_zero("EncodingId")?,
        &text_or_empty("BindingObservationId")?,
        &text_or_empty("BindingOwner")?,
        int_or_zero("BindingRevision")?,
        States {
            pack: int_or_zero("StatePack")?,
            tail: &tail,
        },
    ))
}

/// What a raw read of one query is: its terms and what its rows carry.
struct RawRead<'q> {
    q: &'q Query,
    selects: Vec<String>,
    every: bool,
    limit: i64,
    terms: Vec<(String, String)>,
    tie: Option<&'static str>,
    content_sql: Option<&'static str>,
    /// What the run reads in: its hidden keys never show.
    scope: crate::scope::ReadScope,
}

impl<'q> RawRead<'q> {
    fn new(q: &'q Query, scope: crate::scope::ReadScope) -> RawRead<'q> {
        let selects = match &q.select {
            Some(s) if !s.is_empty() => s.clone(),
            _ => vec!["timestamp".to_string()],
        };
        let every = selects == ["*"];
        let terms = match &q.order {
            Some(order) if !order.is_empty() => order
                .iter()
                .map(|o| (o.by.clone(), o.direction.clone()))
                .collect(),
            _ => vec![("timestamp".to_string(), "desc".to_string())],
        };
        RawRead {
            q,
            selects,
            every,
            limit: q.limit.filter(|l| *l != 0).unwrap_or(100),
            terms,
            tie: row_tie(q.signal),
            content_sql: row_content(q.signal),
            scope,
        }
    }

    /// `_order_keys`: the terms as (expression, direction, kind) for one source.
    fn order_keys(&self, resolver: FieldResolver) -> Result<Vec<OrderKey>, Fail> {
        let mut out = Vec::with_capacity(self.terms.len());
        for (by, direction) in &self.terms {
            if by == "timestamp" {
                out.push(OrderKey {
                    expr: "Timestamp".to_string(),
                    direction: direction.clone(),
                    kind: KeyKind::Time,
                });
                continue;
            }
            let (expr, kind) = field_sql(self.q.signal, by, resolver)?;
            out.push(OrderKey {
                expr,
                direction: direction.clone(),
                kind: if kind == FieldKind::Number {
                    KeyKind::Number
                } else {
                    KeyKind::Text
                },
            });
        }
        Ok(out)
    }

    /// `place`: a row's position.
    fn place(&self, row: &Row) -> Result<Position, Fail> {
        let mut keys = Vec::with_capacity(self.terms.len());
        for j in 0..self.terms.len() {
            keys.push(column(row, &format!("__k{j}"))?.clone());
        }
        let tie = match self.tie {
            Some(_) => text_of(column(row, TIE)?, TIE)?,
            None => String::new(),
        };
        Ok(Position {
            keys,
            row: text_of(column(row, "id")?, "id")?,
            tie,
        })
    }

    /// `statement(...)`: one source's statement over `within` and its parameters: today's view, or
    /// the typed relation (`_typed(runner, q, within, params)`, then the statement over it).
    #[allow(clippy::too_many_arguments)]
    fn statement(
        &self,
        runner: &Runner,
        source: Source,
        merged: bool,
        within: Span,
        bounds: &[(Side, &Position)],
        content_from: Option<(&Position, &str)>,
        with_content: bool,
        rows: i64,
    ) -> Result<(String, Vec<(String, ParamValue)>), Fail> {
        let params = Params::new();
        let sql = runner.with_request(self.q, within, |request| match source {
            Source::Today => self.build(
                request,
                &params,
                None,
                merged,
                bounds,
                content_from,
                with_content,
                rows,
            ),
            Source::Typed => {
                // Rule 2 skips by the filter and the encodings, never by the time.
                let typed = observation_side(request, &params, None)?.ok_or_else(|| {
                    Refusal::invalid("the typed side was skipped inside its range (Python asserts)")
                })?;
                self.build(
                    request,
                    &params,
                    Some(&typed),
                    true,
                    bounds,
                    content_from,
                    with_content,
                    rows,
                )
            }
        })?;
        Ok((sql, params.into_values()))
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        &self,
        request: &CompileRequest,
        params: &Params,
        typed: Option<&TypedRead>,
        merged: bool,
        bounds: &[(Side, &Position)],
        content_from: Option<(&Position, &str)>,
        with_content: bool,
        rows: i64,
    ) -> Result<String, Fail> {
        let q = self.q;
        let signal = q.signal;
        let base = |s: Signal, n: &str| match typed {
            Some(t) => t.resolve(s, n),
            None => default_resolver(s, n),
        };
        let derived = DerivedResolver::new(&q.derived, &base, params);
        let resolver = |s: Signal, n: &str| derived.resolve(s, n);
        let ident = match typed {
            Some(_) if signal == Signal::Logs => "RowId",
            Some(_) => "SpanId",
            None => default_row_id(signal),
        };
        let mut cols = vec![format!("{ident} AS id")];
        if self.every {
            cols.push(match typed {
                None => "*".to_string(),
                Some(_) => typed_row(signal).join(", "),
            });
        } else {
            for (i, sel) in self.selects.iter().enumerate() {
                let expr = match sel.as_str() {
                    "attributes" => attr_map(signal).to_string(),
                    "timestamp" => "Timestamp".to_string(),
                    _ => field_sql(signal, sel, &resolver)?.0,
                };
                cols.push(format!("{expr} AS f{i}"));
            }
        }
        // The row's position, in today's types: nanoseconds for the time, a number, or the bytes of the
        // text where today sorts text (as hex: the driver can't return bytes that aren't UTF-8).
        let keys = self.order_keys(&resolver)?;
        for (j, key) in keys.iter().enumerate() {
            let read_as = match key.kind {
                KeyKind::Time => format!("toUnixTimestamp64Nano({})", key.expr),
                KeyKind::Text => format!("hex({})", key.expr),
                KeyKind::Number => key.expr.clone(),
            };
            cols.push(format!("{read_as} AS __k{j}"));
        }
        if let Some(tie) = self.tie {
            cols.push(format!("{tie} AS {TIE}"));
        }
        if let (true, Some(content_sql)) = (with_content, self.content_sql) {
            cols.push(format!("{content_sql} AS {CONTENT}"));
        }
        if let Some(typed) = typed {
            let refs = self.every
                || self
                    .selects
                    .iter()
                    .any(|s| s == "attributes" || metadata_name(s) == CAPTURE_REFS);
            let metadata = refs
                || self
                    .selects
                    .iter()
                    .any(|s| CAPTURE_METADATA.contains(&metadata_name(s)));
            if metadata {
                cols.extend(
                    typed_extras(signal, typed.tail())
                        .iter()
                        .map(|c| format!("{c} AS __x_{c}")),
                );
                if signal == Signal::Logs && !refs {
                    typed.require_observation_ids();
                } else {
                    cols.push(format!("{} AS __x_attributes", attr_map(signal)));
                }
            }
            if signal == Signal::Logs {
                cols.extend([
                    "toUnixTimestamp64Nano(Timestamp) AS __x_ts".to_string(),
                    "lower(hex(BatchSeed)) AS __x_seed".to_string(),
                    "Position AS __x_position".to_string(),
                ]);
            }
        }
        // `_base_where`: today's views bound the span here; the typed relation bounds it itself.
        let mut where_ = source_where(request, params, typed, false)?;
        for (side, position) in bounds {
            // Today's views are partitioned and keyed by time, so a position's time bounds them too.
            where_.extend(raw_bound(
                signal,
                &keys,
                ident,
                self.tie,
                position,
                params,
                *side,
                typed.is_none(),
            )?);
        }
        if let (Some((position, content)), Some(content_sql)) = (content_from, self.content_sql) {
            // The rows after a position, and its own rows from a content on.
            let after = raw_bound(
                signal,
                &keys,
                ident,
                self.tie,
                position,
                params,
                Side::After,
                false,
            )?;
            let [after] = after.as_slice() else {
                return Err(Refusal::invalid("a seek of more than one predicate").into());
            };
            where_.push(format!(
                "({after} OR {content_sql} >= {})",
                params.add(ParamValue::Str(content.to_string()), "String")
            ));
        }
        let mut order: Vec<String> = if merged {
            // Both sources sort on the hidden keys they share.
            self.terms
                .iter()
                .enumerate()
                .map(|(j, (_, d))| format!("__k{j} {}", d.to_uppercase()))
                .collect()
        } else {
            keys.iter()
                .map(|k| format!("{} {}", k.expr, k.direction.to_uppercase()))
                .collect()
        };
        order.push("id ASC".to_string());
        if self.tie.is_some() {
            order.push(format!("{TIE} ASC"));
        }
        if with_content && self.content_sql.is_some() {
            order.push(format!("{CONTENT} ASC"));
        }
        let table = if typed.is_some() {
            TypedRead::RELATION
        } else {
            view(signal)
        };
        // One past the limit, to tell the caller there's more.
        let sql = format!(
            "SELECT {} FROM {table} WHERE {} ORDER BY {} LIMIT {rows}",
            cols.join(", "),
            where_.join(" AND "),
            order.join(", ")
        );
        match typed {
            None => Ok(sql),
            Some(t) => t.bind_with_picker(
                &sql,
                params,
                Some(&|| self.top_creators(request, t, params, bounds, rows)),
            ),
        }
    }

    /// `results._span_top_creators`: probe without consuming statement parameters. Only
    /// rank creator rows when no update can affect the filter or order.
    fn top_creators(
        &self,
        request: &CompileRequest,
        typed: &TypedRead,
        params: &Params,
        bounds: &[(Side, &Position)],
        rows: i64,
    ) -> Result<Option<String>, Fail> {
        let query = |read: &TypedRead, params: &Params| {
            let base = |s: Signal, n: &str| read.resolve(s, n);
            let derived = DerivedResolver::new(&self.q.derived, &base, params);
            let resolver = |s: Signal, n: &str| derived.resolve(s, n);
            let keys = self.order_keys(&resolver)?;
            let mut predicates = source_where(request, params, Some(read), false)?;
            for (side, position) in bounds {
                predicates.extend(raw_bound(
                    Signal::Traces,
                    &keys,
                    "SpanId",
                    self.tie,
                    position,
                    params,
                    *side,
                    true,
                )?);
            }
            Ok::<_, Fail>((predicates, keys))
        };
        let probe = typed.creator_read()?;
        let (conditions, keys) = query(&probe, &Params::new())?;
        let probe_sql = conditions
            .into_iter()
            .chain(keys.into_iter().map(|k| k.expr))
            .collect::<Vec<_>>()
            .join(" ");
        // Only wide wildcard results justify a second merge. Keep narrow reads single-pass.
        let merge_keys = probe.merges(&probe_sql);
        if merge_keys && !self.every {
            return Ok(None);
        }
        let picker = typed.creator_read()?;
        let (conditions, keys) = query(&picker, params)?;
        let mut order: Vec<_> = keys
            .into_iter()
            .map(|k| format!("{} {}", k.expr, k.direction.to_uppercase()))
            .collect();
        order.extend(["RawSpanId ASC".into(), "RawTraceId ASC".into()]);
        let sql = format!(
            "SELECT Timestamp AS k_ts, RawTraceId AS k_trace, RawSpanId AS k_span FROM {} WHERE {} ORDER BY {} LIMIT {rows}",
            TypedRead::RELATION, conditions.join(" AND "), order.join(", ")
        );
        Ok(Some(picker.pick_creators(
            &sql,
            params,
            &typed.catalogs_joined(),
            merge_keys,
        )?))
    }

    /// One returned row: `{id, fields, locator?}`.
    fn row_value(
        &self,
        r: &ReadRow,
        catalog: Option<&ObservationCatalog>,
    ) -> Result<RowValue, Fail> {
        let signal = self.q.signal;
        let mut metadata: Vec<(String, String)> = Vec::new();
        if let (true, Some(catalog)) = (r.typed, catalog) {
            // `dict(r.get("__x_attributes") or {})`
            let stored = r.row.get("__x_attributes");
            if let Some(v) = stored {
                if v.truthy() && !matches!(v, RowValue::Map(_)) {
                    return Err(Refusal::invalid(
                        "a typed row's attributes aren't a map (Python raises TypeError)",
                    )
                    .into());
                }
            }
            if stored.is_some() || r.row.get("__x_StatePack").is_some() {
                metadata = typed_metadata(signal, catalog, &r.row)?;
            }
        }
        let mut fields: OMap<String, RowValue> = OMap::new();
        if self.every {
            for (k, v) in &r.row.columns {
                if k == "id" || k.starts_with("__") {
                    continue;
                }
                fields.insert(k.clone(), truncated(plain(v, &self.scope)));
            }
            let attr = attr_map(signal).to_string();
            if !metadata.is_empty() {
                if let Some(value) = fields.get_mut(&attr) {
                    let RowValue::Map(items) = value else {
                        return Err(Refusal::invalid(format!(
                            "{attr} isn't a map (Python raises AttributeError)"
                        ))
                        .into());
                    };
                    let mut kept: OMap<String, RowValue> = items
                        .iter()
                        .filter(|(k, _)| !CAPTURE_METADATA.contains(&k.as_str()))
                        .cloned()
                        .collect();
                    for (k, text) in metadata.iter().filter(|(k, _)| !hidden_key(k, &self.scope)) {
                        kept.insert(k.clone(), RowValue::Str(text.clone()));
                    }
                    *value = RowValue::Map(kept.into_vec());
                }
            }
        } else {
            for (i, sel) in self.selects.iter().enumerate() {
                let name = format!("f{i}");
                let v = column(&r.row, &name)?;
                let value = if sel == "attributes" {
                    let RowValue::Map(items) = v else {
                        return Err(Refusal::invalid(
                            "attributes aren't a map (Python raises TypeError)",
                        )
                        .into());
                    };
                    // Without the hidden keys; a typed record's capture metadata as the server builds it.
                    let mut kept: OMap<String, RowValue> = items
                        .iter()
                        .filter(|(k, _)| {
                            !hidden_key(k, &self.scope)
                                && !(r.typed && CAPTURE_METADATA.contains(&k.as_str()))
                        })
                        .cloned()
                        .collect();
                    if r.typed {
                        for (k, text) in
                            metadata.iter().filter(|(k, _)| !hidden_key(k, &self.scope))
                        {
                            kept.insert(k.clone(), RowValue::Str(text.clone()));
                        }
                    }
                    RowValue::Map(kept.into_vec())
                } else if sel == "timestamp" {
                    let t = as_datetime(v).ok_or_else(|| {
                        Refusal::invalid(format!(
                            "a timestamp read as {v:?} (Python's strptime raises ValueError)"
                        ))
                    })?;
                    RowValue::Str(t.iso_us())
                } else if sel == "kind" || sel == "status" {
                    RowValue::Str(surface(sel, v)?)
                } else if r.typed && CAPTURE_METADATA.contains(&metadata_name(sel)) {
                    let key = metadata_name(sel);
                    RowValue::Str(
                        metadata
                            .iter()
                            .find(|(k, _)| k == key)
                            .map(|(_, text)| text.clone())
                            .unwrap_or_default(),
                    )
                } else {
                    v.clone()
                };
                fields.insert(sel.clone(), value);
            }
        }
        let mut items = vec![
            ("id", RowValue::Str(r.place.row.clone())),
            ("fields", RowValue::Map(fields.into_vec())),
        ];
        if r.typed && signal == Signal::Logs {
            let int = |name: &str| -> Result<i128, Fail> {
                column(&r.row, name)?
                    .py_int()
                    .map_err(|e| Refusal::invalid(format!("column {name}: {}", e.0)).into())
            };
            items.push((
                "locator",
                obj(vec![
                    ("timestampNs", RowValue::Int(int("__x_ts")?)),
                    (
                        "batchSeed",
                        RowValue::Str(text_of(column(&r.row, "__x_seed")?, "__x_seed")?),
                    ),
                    ("position", RowValue::Int(int("__x_position")?)),
                ]),
            ));
        }
        Ok(obj(items))
    }
}

/// The rows a raw read holds so far, by source, and what each source may still read.
struct Reading<'p> {
    today_settings: Vec<(String, SettingValue)>,
    merged: bool,
    /// Today's seek from the cursor: its copies counted for logs, after it for spans.
    today: Vec<(Side, &'p Position)>,
    /// The typed seek: rows told apart by count alone, from the cursor's position on.
    counted: Vec<(Side, &'p Position)>,
    today_most: i64,
    typed_most: i64,
    today_rows: Vec<ReadRow>,
    typed_rows: Vec<ReadRow>,
}

fn count(rows: &[ReadRow]) -> i64 {
    i64::try_from(rows.len()).unwrap_or(i64::MAX)
}

/// One source's statement over a stretch of the range: its SQL, its parameters, and whether it
/// reads the typed records.
type Statement = (String, Vec<(String, ParamValue)>, bool);

impl Reading<'_> {
    /// `statements_within`: each source's statement over `within` for the rows it still lacks,
    /// today's then the typed one.
    fn statements_within(
        &self,
        raw: &RawRead<'_>,
        runner: &Runner,
        within: Span,
    ) -> Result<Vec<Statement>, Fail> {
        let mut statements = Vec::with_capacity(2);
        if count(&self.today_rows) < self.today_most {
            let rows = self.today_most - count(&self.today_rows);
            let (sql, params) = raw.statement(
                runner,
                Source::Today,
                self.merged,
                within,
                &self.today,
                None,
                false,
                rows,
            )?;
            statements.push((sql, params, false));
        }
        if self.merged && count(&self.typed_rows) < self.typed_most {
            let rows = self.typed_most - count(&self.typed_rows);
            let (sql, params) = raw.statement(
                runner,
                Source::Typed,
                true,
                within,
                &self.counted,
                None,
                false,
                rows,
            )?;
            statements.push((sql, params, true));
        }
        Ok(statements)
    }

    /// `read_within`: each source's next rows inside `within`, up to what it still lacks (its
    /// [`Reading::statements_within`], built before either runs); returns the statements run.
    async fn read_within(
        &mut self,
        raw: &RawRead<'_>,
        runner: &mut Runner,
        within: Span,
    ) -> Result<usize, Fail> {
        let statements = self.statements_within(raw, runner, within)?;
        let run = statements.len();
        for (sql, params, from_typed) in statements {
            let settings = if from_typed {
                &[]
            } else {
                self.today_settings.as_slice()
            };
            for row in runner.execute(sql, params, settings).await? {
                let place = raw.place(&row)?;
                if from_typed {
                    self.typed_rows.push(ReadRow {
                        row,
                        typed: true,
                        content: Some(String::new()),
                        place,
                    });
                } else {
                    // A log's id is its content; today's spans are read with theirs only when they tie.
                    let content = raw.content_sql.is_none().then(String::new);
                    self.today_rows.push(ReadRow {
                        row,
                        typed: false,
                        content,
                        place,
                    });
                }
            }
        }
        Ok(run)
    }

    /// `page_rows`: how many rows read so far the page can return: every row after the cursor's own
    /// position, and those at it that the skip keeps (after `inside` in content, or past the `seen`
    /// copies of it).
    fn page_rows(&self, at: Option<&Position>, inside: Option<&str>, seen: i64) -> i128 {
        let all = self.today_rows.iter().chain(&self.typed_rows);
        let Some(at) = at else {
            return i128::from(count(&self.today_rows)) + i128::from(count(&self.typed_rows));
        };
        let (mut after, mut copies) = (0i128, 0i128);
        for r in all {
            if !r.place.same(at) {
                after += 1;
                continue;
            }
            let content = r.content.as_deref().unwrap_or("");
            match inside {
                Some(inside) if content >= inside => {
                    if content == inside {
                        copies += 1;
                    } else {
                        after += 1;
                    }
                }
                _ => {}
            }
        }
        after + (copies - i128::from(seen)).max(0)
    }

    /// Every source has read as many rows as one statement would.
    fn full(&self) -> bool {
        count(&self.today_rows) >= self.today_most
            && (!self.merged || count(&self.typed_rows) >= self.typed_most)
    }
}

/// `_Paging.token(*where, content=content, seen=seen)`: the cursor after a row at `position`.
fn token(
    paging: &Paging<'_>,
    position: &Position,
    content: Option<String>,
    seen: i64,
) -> Result<Option<String>, Fail> {
    let keys = position
        .keys
        .iter()
        .map(key_of)
        .collect::<Result<Vec<Key>, Fail>>()?;
    Ok(cursor_token(
        paging.doc,
        paging.owner,
        &Cursor {
            eval_time: paging.eval_time,
            keys,
            row: position.row.clone(),
            tie: position.tie.clone(),
            seen,
            content,
            anchor: paging.anchored.as_ref().map(AnchoredRange::anchor),
        },
    ))
}

/// `cursor_after(n)`: the cursor that continues after the page's first `n` rows of `read`, or None
/// (a row without a value can't start a seek; rows that share a position are read with their content).
fn cursor_after(
    read: &[ReadRow],
    n: usize,
    at: Option<&Position>,
    inside: Option<&str>,
    skipped: i64,
    paging: &Paging<'_>,
) -> Result<Option<String>, Fail> {
    let Some(last) = n.checked_sub(1).and_then(|i| read.get(i)) else {
        return Ok(None);
    };
    let place = &last.place;
    if place.keys.iter().any(|k| matches!(k, RowValue::Null)) {
        return Ok(None);
    }
    if !read.get(n).is_some_and(|next| next.place.same(place)) {
        // Nothing else shares its position: the next page reads after it.
        return token(paging, place, None, 0);
    }
    let Some(content) = last.content.as_deref() else {
        return Ok(None);
    };
    // The rows returned with exactly this position and content, on this page and before it.
    let mut copies: usize = 1;
    while copies < n {
        match read.get(n - 1 - copies) {
            Some(r) if r.place.same(place) && r.content.as_deref() == Some(content) => copies += 1,
            _ => break,
        }
    }
    let mut seen = i64::try_from(copies).unwrap_or(i64::MAX);
    if copies == n && at.is_some_and(|a| place.same(a)) && inside == Some(content) {
        seen += skipped;
    }
    token(paging, place, Some(content.to_string()), seen)
}

/// `results._raw`: the query's rows over `span` in its order, from the cursor on.
pub(crate) async fn raw(
    runner: &mut Runner,
    q: &Query,
    span: Span,
    paging: &Paging<'_>,
) -> Result<RowValue, Fail> {
    let raw = RawRead::new(q, runner.scope.clone());
    let limit = raw.limit;
    let directions: Vec<String> = raw.terms.iter().map(|(_, d)| d.clone()).collect();
    let cursor = paging.cursor.as_ref();
    let at: Option<Position> = cursor.map(|c| Position {
        keys: c.keys.iter().map(key_value).collect(),
        row: c.row.clone(),
        tie: c.tie.clone(),
    });
    // The cursor's page ended between rows that share its position: its content and count say where.
    let inside: Option<String> = cursor.and_then(|c| c.content.clone());
    let seen = match (cursor, &inside) {
        (Some(c), Some(_)) => c.seen,
        _ => 0,
    };
    // Rows told apart by count alone (a log's copies, a typed record) are read from the cursor's
    // position on, with the copies to skip; rows that have a content are read after it.
    let counted: Vec<(Side, &Position)> = match (&at, &inside) {
        (Some(a), Some(_)) => vec![(Side::From, a)],
        (Some(a), None) => vec![(Side::After, a)],
        _ => Vec::new(),
    };
    // A derived field the rows select reads its source too: refused where typed rows can't serve it.
    let selected: &[String] = if raw.every { &[] } else { &raw.selects };
    check_capture_metadata_of(
        q,
        runner.observations.as_deref(),
        &*runner.parser,
        None,
        selected,
    )?;
    let today: Vec<(Side, &Position)> = match (raw.content_sql, &at) {
        (None, _) => counted.clone(),
        (Some(_), Some(a)) => vec![(Side::After, a)],
        (Some(_), None) => Vec::new(),
    };
    // Each source reads its first rows from the cursor on, in today's order: the limit, one more, and
    // the copies the cursor skips. Both are merged on the hidden sort keys.
    let today_most = limit + 1 + if raw.content_sql.is_none() { seen } else { 0 };
    let typed_most = limit + 1 + seen;
    // `_typed(runner, q, span, Params())`: refuses what typed records can't serve, before any read.
    let merged = runner.with_request(q, span, |request| {
        Ok(observation_side(request, &Params::new(), None)?.is_some())
    })?;
    // A page limit bounds the rows returned. Finding them can still scan wide maps.
    // Bound rows per block on the trace view without changing index selection or estimates.
    let today_settings = if q.signal == Signal::Traces
        && q.derived.is_empty()
        && matches_attribute_value(
            q.filter.as_deref(),
            q.signal,
            &default_resolver,
            &*runner.parser,
        )? {
        vec![("max_block_size".into(), SettingValue::Int(4096))]
    } else {
        Vec::new()
    };
    let mut reading = Reading {
        today_settings,
        merged,
        today,
        counted,
        today_most,
        typed_most,
        today_rows: Vec::new(),
        typed_rows: Vec::new(),
    };
    if raw.terms.first().is_some_and(|(by, _)| by == "timestamp") {
        // Time first: the range in windows, from where the order starts.
        let cursor_ns = match at.as_ref().and_then(|a| a.keys.first()) {
            Some(RowValue::Int(ns)) => i64::try_from(*ns).ok(),
            _ => None,
        };
        let newest_first = directions.first().is_some_and(|d| d == "desc");
        let mut walk = TimeWalk::start(span, newest_first, cursor_ns);
        let mut found: i128 = 0;
        while let Some(within) = walk.next(found, i128::from(limit) + 1, runner.time_left())? {
            // `capture_read_summary` around the window's reads.
            let from = runner.answered();
            let statements = reading.read_within(&raw, runner, within).await?;
            let summaries = runner.summaries_since(from);
            // Sized from what ClickHouse said each statement read; unknown unless every one of them
            // said.
            let reported = statements > 0
                && summaries.len() == statements
                && summaries.iter().all(Option::is_some);
            let (mut rows, mut bytes, mut ns) = (0i128, 0i128, 0i128);
            for summary in summaries.iter().flatten() {
                rows += i128::from(summary.read_rows);
                bytes += i128::from(summary.read_bytes);
                ns += i128::from(summary.elapsed_ns);
            }
            walk.record(
                reported.then_some(rows),
                reported.then_some(bytes),
                // `reads.elapsed_ns / 1e9`: the int as a float, then the division.
                (reported && ns > 0).then(|| ns as f64 / 1e9),
            );
            found = reading.page_rows(at.as_ref(), inside.as_deref(), seen);
            if found > i128::from(limit) || reading.full() {
                break;
            }
            if walk.windows() == 1 && reported && runner.window_estimates {
                if let Some(rest) = walk.rest()? {
                    // What the rest of the range would read, by ClickHouse's index analysis (no data
                    // is read), for every source still short of rows, as the first window's read
                    // summary counted them: windows over it pay off only when it is large against
                    // what the first window read.
                    let limits = runner.limits();
                    let statements = reading
                        .statements_within(&raw, runner, rest)?
                        .into_iter()
                        .map(|(sql, parameters, _)| ReadRequest {
                            sql,
                            parameters,
                            settings: limits.clone(),
                        })
                        .collect();
                    let (rows, seconds) = runner.estimate(statements).await?;
                    walk.estimated(rows, seconds)?;
                }
            }
        }
    } else {
        reading.read_within(&raw, runner, span).await?;
    }
    let Reading {
        today_rows,
        typed_rows,
        ..
    } = reading;
    let mut read = if merged {
        let mut both = today_rows;
        both.extend(typed_rows);
        sort_rows(both, &directions)?
    } else {
        today_rows
    };
    let page = usize::try_from(limit).unwrap_or(usize::MAX);
    if raw.content_sql.is_some() {
        let first = read
            .get(..read.len().min(page.saturating_add(1)))
            .unwrap_or(&[]);
        let tied = first.windows(2).any(|pair| match pair {
            [a, b] => a.place.same(&b.place) && (a.content.is_none() || b.content.is_none()),
            _ => false,
        });
        let in_tie = match (&at, &inside) {
            (Some(a), Some(i)) => Some((a, i.as_str())),
            _ => None,
        };
        if tied || in_tie.is_some() {
            // This page holds rows of today's view that share a position (or the cursor ended between
            // such rows): read that stretch again with each row's content, and order the ties by it.
            let lo = match (in_tie, first.first()) {
                (Some((a, _)), _) => a.clone(),
                (None, Some(r)) => r.place.clone(),
                (None, None) => return Err(Refusal::invalid("a tie on an empty page").into()),
            };
            let hi = first.last().map_or_else(|| lo.clone(), |r| r.place.clone());
            let (sql, params) = raw.statement(
                runner,
                Source::Today,
                merged,
                span,
                &[(Side::From, &lo), (Side::Upto, &hi)],
                in_tie,
                true,
                limit + 1 + seen,
            )?;
            let mut refined = Vec::new();
            for row in runner.execute(sql, params, &reading.today_settings).await? {
                let content = match row.get(CONTENT) {
                    None | Some(RowValue::Null) => None,
                    Some(RowValue::Str(s)) => Some(s.clone()),
                    Some(other) => {
                        return Err(
                            Refusal::invalid(format!("a row's content read as {other:?}")).into(),
                        )
                    }
                };
                let place = raw.place(&row)?;
                refined.push(ReadRow {
                    row,
                    typed: false,
                    content,
                    place,
                });
            }
            let mut beyond: Vec<ReadRow> = Vec::new();
            for (i, r) in read.into_iter().enumerate() {
                if r.content.is_some() || (i > page && !r.place.same(&hi)) {
                    beyond.push(r);
                }
            }
            beyond.extend(refined);
            read = sort_rows(beyond, &directions)?;
        }
    }
    // Leave out what earlier pages returned at the cursor's own position.
    let mut skipped: i64 = 0;
    if let Some(at) = &at {
        let mut kept = Vec::with_capacity(read.len());
        for r in read {
            if r.place.same(at) {
                let content = r.content.as_deref().unwrap_or("");
                match inside.as_deref() {
                    None => continue,
                    Some(inside) if content < inside => continue,
                    Some(inside) if content == inside && skipped < seen => {
                        skipped += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            kept.push(r);
        }
        read = kept;
    }
    let catalog = runner.observations.clone();
    let mut rows = Vec::with_capacity(read.len().min(page));
    for r in read.iter().take(page) {
        rows.push(raw.row_value(r, catalog.as_deref())?);
    }
    let n = rows.len();
    let mut items = vec![
        ("rows", RowValue::Array(rows)),
        ("ordered", RowValue::Bool(true)),
    ];
    if read.len() > page {
        items.push(("truncated", RowValue::Bool(true)));
        if let Some(next) = cursor_after(&read, n, at.as_ref(), inside.as_deref(), skipped, paging)?
        {
            items.push(("nextCursor", RowValue::Str(next)));
        }
    }
    Ok(obj(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(keys: Vec<RowValue>, row: &str) -> Position {
        Position {
            keys,
            row: row.to_string(),
            tie: String::new(),
        }
    }

    #[test]
    fn positions_compare_as_python_tuples() {
        let a = at(vec![RowValue::Int(3)], "x");
        assert!(a.same(&at(vec![RowValue::Float(3.0)], "x")));
        assert!(!a.same(&at(vec![RowValue::Float(3.5)], "x")));
        assert!(!a.same(&at(vec![RowValue::Int(3)], "y")));
        let nan = at(vec![RowValue::Float(f64::NAN)], "x");
        assert!(!nan.same(&nan.clone()));
        assert!(at(vec![RowValue::Null], "x").same(&at(vec![RowValue::Null], "x")));
        // 2^53 + 1 isn't the float 2^53
        let big = at(vec![RowValue::Int((1 << 53) + 1)], "x");
        assert!(!big.same(&at(vec![RowValue::Float(9_007_199_254_740_992.0)], "x")));
    }

    #[test]
    fn a_seek_bounds_every_position_column() {
        let keys = vec![OrderKey {
            expr: "Timestamp".into(),
            direction: "desc".into(),
            kind: KeyKind::Time,
        }];
        let params = Params::new();
        let position = Position {
            keys: vec![RowValue::Int(5)],
            row: "r".into(),
            tie: "t".into(),
        };
        let where_ = raw_bound(
            Signal::Traces,
            &keys,
            "SpanId",
            Some("TraceId"),
            &position,
            &params,
            Side::From,
            true,
        )
        .unwrap();
        assert_eq!(
            where_,
            vec![
                "((Timestamp < fromUnixTimestamp64Nano({p0:Int64}, 'UTC')) OR (Timestamp = fromUnixTimestamp64Nano({p0:Int64}, 'UTC') AND SpanId > {p1:String}) OR (Timestamp = fromUnixTimestamp64Nano({p0:Int64}, 'UTC') AND SpanId = {p1:String} AND TraceId >= {p2:String}))".to_string(),
                "Timestamp <= fromUnixTimestamp64Nano({p0:Int64}, 'UTC')".to_string(),
            ]
        );
    }

    #[test]
    fn long_text_is_cut_at_any_depth() {
        let long = "é".repeat(MAX_FIELD_CHARS + 1);
        let cut = truncated(RowValue::Array(vec![RowValue::Str(long)]));
        let RowValue::Array(items) = cut else {
            panic!("not an array")
        };
        let Some(RowValue::Map(fields)) = items.first() else {
            panic!("not cut")
        };
        assert_eq!(
            fields.get(2),
            Some(&(
                "original_length".to_string(),
                RowValue::Int(i128::try_from(MAX_FIELD_CHARS + 1).unwrap())
            ))
        );
    }
}
