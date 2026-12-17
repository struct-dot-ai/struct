//! Reading an SLO's numbers from span telemetry.
//!
//! Every read is a query document run with Struct QL's engine over the rollup catalog, so the
//! planner reads the hourly and per-minute span rollups for whole buckets and raw spans only for
//! the edges, as a dashboard or a monitor does. Two counts per step: what the SLO counts (`total`)
//! and the bad ones (`bad`); a step without a counted request reads 0. Each document has
//! [`READ_SECONDS`], and the rollup catalog [`CATALOG_SECONDS`] (none after that). A read of a
//! document that ClickHouse refuses at its login's query cap is sent again for as long as an
//! interactive read waits for room (20 seconds), within the
//! document's own time: the call sets no deadline of its own that would cut that wait.
//!
//! Raw spans are kept [`RAW_RETENTION_DAYS`] days; only the hourly span rollup keeps older ones.
//! A read that would take any of its time from raw spans older than that (the rollup catalog could
//! not be read, or the rollups don't reach back that far) fails with [`OLDER_UNREAD`] instead of
//! answering a window that is missing its oldest days.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use struct_ql::compile::backend::RAW;
use struct_ql::compile::decode::parse_group_key;
use struct_ql::contract::QueryDoc;
use struct_ql::limits::time_budget_error;
use struct_ql::results::QueryEnd;
use struct_ql::{Json, RowValue, Timestamp};

use super::slos_budget::{
    floor_to, Step, CATALOG_SECONDS, OLDER_UNREAD, RAW_RETENTION_DAYS, READ_SECONDS,
};
use super::slos_burn::Definition;
use crate::store::monitoring::python_isoformat;
use crate::store::telemetry::{run_document, Telemetry};

const UNREAD: &str = "The requests could not be read.";
const TOO_LONG: &str = "Reading the requests took too long.";

/// The telemetry could not be read: why, in words safe to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadFailed(pub String);

/// Runs an SLO's query documents.
pub(crate) struct Reader<'a> {
    pub telemetry: &'a Telemetry,
    /// What a result's cursor is bound to.
    pub installation: &'a str,
}

fn object(items: Vec<(&str, Json)>) -> Json {
    Json::Object(
        items
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

fn text(value: impl Into<String>) -> Json {
    Json::Str(value.into())
}

fn range(start: DateTime<Utc>, end: DateTime<Utc>) -> Json {
    object(vec![
        ("start", text(python_isoformat(start))),
        ("end", text(python_isoformat(end))),
    ])
}

fn count(name: &str, filter: String) -> Vec<(&'static str, Json)> {
    vec![
        ("name", text(name)),
        ("signal", text("traces")),
        ("filter", text(filter)),
        ("aggregation", text("count()")),
    ]
}

/// A count's value as Python's `int(value or 0)` reads it.
fn whole(value: Option<&RowValue>) -> i64 {
    match value {
        Some(RowValue::Int(n)) => i64::try_from(*n).unwrap_or(0),
        Some(RowValue::Float(x)) if x.is_finite() => x.trunc() as i64,
        Some(RowValue::Bool(flag)) => i64::from(*flag),
        _ => 0,
    }
}

fn entry<'v>(value: &'v RowValue, key: &str) -> Option<&'v RowValue> {
    match value {
        RowValue::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn items<'v>(value: &'v RowValue, key: &str) -> &'v [RowValue] {
    match entry(value, key) {
        Some(RowValue::Array(items)) => items,
        _ => &[],
    }
}

fn when(text: &str) -> Option<DateTime<Utc>> {
    let at = Timestamp::parse_iso(text)?;
    DateTime::from_timestamp_micros(at.unix_micros())
}

/// A time series' points as dense steps of `width` seconds from `start` to `end`, oldest first.
pub(crate) fn steps_of(
    result: &RowValue,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    width: i64,
) -> Vec<Step> {
    let mut counted: std::collections::HashMap<DateTime<Utc>, (i64, i64)> = Default::default();
    for point in items(result, "points") {
        let Some(RowValue::Str(bucket)) = entry(point, "bucket") else {
            continue;
        };
        let Some(at) = when(bucket) else {
            continue;
        };
        let values = entry(point, "values");
        let total = whole(values.and_then(|v| entry(v, "total")));
        let bad = whole(values.and_then(|v| entry(v, "bad")));
        let held = counted.entry(at).or_insert((0, 0));
        *held = (held.0 + total, held.1 + bad);
    }
    let mut out = Vec::new();
    let mut at = floor_to(start, width);
    while at < end {
        let (total, bad) = counted.get(&at).copied().unwrap_or((0, 0));
        out.push((at, total, bad));
        at += TimeDelta::seconds(width);
    }
    out
}

/// A grouped table's routes with a bad request and the scalar of those without a route, as the
/// routes that used the most budget: most first, then by route, at most `limit`.
pub(crate) fn routes_of(
    routed: &RowValue,
    unrouted: &RowValue,
    limit: usize,
) -> Vec<(String, i64)> {
    let mut out: Vec<(String, i64)> = Vec::new();
    for row in items(routed, "rows") {
        let bad = whole(entry(row, "values").and_then(|v| entry(v, "bad")));
        if bad > 0 {
            let group = match entry(row, "group") {
                Some(RowValue::Str(group)) => group.as_str(),
                _ => "",
            };
            let route = parse_group_key(group)
                .into_iter()
                .find(|(key, _)| key == "http.route")
                .map(|(_, value)| value)
                .unwrap_or_default();
            out.push((route, bad));
        }
    }
    let without: i64 = items(unrouted, "rows")
        .iter()
        .map(|row| whole(entry(row, "values").and_then(|v| entry(v, "bad"))))
        .sum();
    if without > 0 {
        out.push((String::new(), without));
    }
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.truncate(limit);
    out
}

impl Reader<'_> {
    /// Run `document` over `[start, end)`, at `end`. Fails also when any of its time before raw
    /// retention would come from raw spans: without the rollup catalog, before reading.
    async fn document(
        &self,
        document: Json,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<RowValue, ReadFailed> {
        let kept_from = end - TimeDelta::days(RAW_RETENTION_DAYS);
        let doc = QueryDoc::from_json(&document)
            .map_err(|error| ReadFailed(format!("The requests could not be read: {error}")))?;
        let catalog = tokio::time::timeout(
            Duration::from_secs_f64(CATALOG_SECONDS),
            self.telemetry.rollup_catalog(),
        )
        .await
        .unwrap_or_default();
        if catalog.is_empty() && start < kept_from {
            return Err(ReadFailed(OLDER_UNREAD.into()));
        }
        let ran = run_document(
            self.telemetry,
            self.installation,
            doc,
            end,
            catalog,
            READ_SECONDS,
        )
        .await
        .map_err(|refused| {
            tracing::warn!(status = %refused.status, "Struct QL refused an SLO read");
            ReadFailed(UNREAD.into())
        })?;
        let value = match ran.end {
            QueryEnd::Result { value, .. } => value,
            QueryEnd::Raised(error) if error.message == time_budget_error(READ_SECONDS) => {
                return Err(ReadFailed(TOO_LONG.into()))
            }
            QueryEnd::Raised(error) => {
                return Err(ReadFailed(format!(
                    "The requests could not be read: {}",
                    error.message
                )))
            }
            QueryEnd::Failed(_) => {
                tracing::warn!("an SLO read failed");
                return Err(ReadFailed(UNREAD.into()));
            }
        };
        let kept_micros = kept_from.timestamp_micros();
        let raw_before = ran.planned.iter().any(|read| {
            let starts_raw =
                |source: &str, start: Timestamp| source == RAW && start.unix_micros() < kept_micros;
            if read.segments.is_empty() {
                starts_raw(&read.plan.source, read.span.start)
            } else {
                read.segments
                    .iter()
                    .any(|segment| starts_raw(&segment.source, segment.span.start))
            }
        });
        if raw_before {
            tracing::info!(start = %python_isoformat(start), "an SLO read reached raw spans older than they are kept");
            return Err(ReadFailed(OLDER_UNREAD.into()));
        }
        Ok(value)
    }

    /// `total` and `bad` in every step of `width` seconds (`step` as a document writes it) from
    /// `start` to `end`, oldest first (dense).
    pub(crate) async fn steps(
        &self,
        definition: &Definition,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        (step, width): (&str, i64),
    ) -> Result<Vec<Step>, ReadFailed> {
        let document = object(vec![
            ("version", text("struct-condition/1")),
            ("kind", text("query")),
            (
                "queries",
                Json::Array(vec![
                    object(count("total", definition.counted())),
                    object(count("bad", definition.bad())),
                ]),
            ),
            ("range", range(start, end)),
            ("result", text("time_series")),
            ("output", Json::Array(vec![text("total"), text("bad")])),
            ("step", text(step)),
        ]);
        let result = self.document(document, start, end).await?;
        Ok(steps_of(&result, start, end, width))
    }

    /// The `limit` routes with the most bad requests, most first; the bad requests without an
    /// `http.route` are one more with the route `""`. A grouped read leaves out the group without
    /// a value, so those are counted by a read of their own (`http.route = ''` holds for a missing
    /// or empty route).
    pub(crate) async fn bad_by_route(
        &self,
        definition: &Definition,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<(String, i64)>, ReadFailed> {
        let mut grouped = count("bad", definition.bad());
        grouped.extend([
            ("groupBy", Json::Array(vec![text("http.route")])),
            (
                "order",
                Json::Array(vec![object(vec![
                    ("by", text("bad")),
                    ("direction", text("desc")),
                ])]),
            ),
            ("limit", Json::Int(limit as i128)),
        ]);
        let routed = object(vec![
            ("version", text("struct-condition/1")),
            ("kind", text("query")),
            ("queries", Json::Array(vec![object(grouped)])),
            ("range", range(start, end)),
            ("result", text("table")),
            ("output", text("bad")),
        ]);
        let unrouted = object(vec![
            ("version", text("struct-condition/1")),
            ("kind", text("query")),
            (
                "queries",
                Json::Array(vec![object(count(
                    "bad",
                    format!("{} AND http.route = ''", definition.bad()),
                ))]),
            ),
            ("range", range(start, end)),
            ("result", text("scalar")),
            ("output", text("bad")),
        ]);
        let (routed, unrouted) = tokio::join!(
            self.document(routed, start, end),
            self.document(unrouted, start, end)
        );
        Ok(routes_of(&routed?, &unrouted?, limit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("a time")
            .with_timezone(&Utc)
    }

    fn map(items: Vec<(&str, RowValue)>) -> RowValue {
        RowValue::Map(
            items
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        )
    }

    fn point(bucket: &str, total: RowValue, bad: RowValue) -> RowValue {
        map(vec![
            ("bucket", RowValue::Str(bucket.into())),
            ("group", RowValue::Str(String::new())),
            ("values", map(vec![("total", total), ("bad", bad)])),
        ])
    }

    #[test]
    fn a_time_series_reads_as_dense_steps_from_the_window_s_first_bucket() {
        let result = map(vec![(
            "points",
            RowValue::Array(vec![
                point("2026-12-13T06:10:00Z", RowValue::Int(10), RowValue::Int(1)),
                point("2026-12-13T06:10:00Z", RowValue::Float(2.0), RowValue::Null),
                point("2026-12-13T06:20:00Z", RowValue::Int(4), RowValue::Int(0)),
            ]),
        )]);
        let steps = steps_of(
            &result,
            at("2026-12-13T06:07:00Z"),
            at("2026-12-13T06:25:00Z"),
            300,
        );
        assert_eq!(
            steps,
            vec![
                (at("2026-12-13T06:05:00Z"), 0, 0),
                (at("2026-12-13T06:10:00Z"), 12, 1),
                (at("2026-12-13T06:15:00Z"), 0, 0),
                (at("2026-12-13T06:20:00Z"), 4, 0),
            ]
        );
    }

    #[test]
    fn the_routes_that_used_the_most_budget_count_those_without_a_route_too() {
        let row = |group: &str, bad: i128| {
            map(vec![
                ("group", RowValue::Str(group.into())),
                ("values", map(vec![("bad", RowValue::Int(bad))])),
            ])
        };
        let routed = map(vec![(
            "rows",
            RowValue::Array(vec![
                row("http.route=/v1/pay", 7),
                row("http.route=/v1/login", 3),
                row("http.route=/v1/none", 0),
            ]),
        )]);
        let unrouted = map(vec![("rows", RowValue::Array(vec![row("", 3)]))]);
        assert_eq!(
            routes_of(&routed, &unrouted, 5),
            vec![
                ("/v1/pay".to_owned(), 7),
                (String::new(), 3),
                ("/v1/login".to_owned(), 3),
            ]
        );
        assert_eq!(
            routes_of(&routed, &unrouted, 1),
            vec![("/v1/pay".to_owned(), 7)]
        );
    }
}
