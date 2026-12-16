//! Service listings for traces and logs use one statement per signal through the
//! condition compiler's sources, grouped by service in SQL and cut to the first `limit` + 1 names.
//! Every record counts, an incomplete span too, and records without a service name are grouped
//! under `""`. The statements are built with `struct-ql`'s own compiler pieces (the span's
//! predicates, the `service.name` expression, the signal's view), so they are the compiler's.
//!
//! Metrics (`ConditionCatalog.metric_service_arrivals`): one statement under `UNION ALL` over every
//! metric table. Whole hours come from the hourly metric rollup (`metric_series_1h`) for the hours
//! that have had their final refresh: up to [`RAW_RECENT_HOURS`] before its refresh's
//! `covered_until`. The rest (the hours a later refresh still recomputes, the current hour, the part
//! hour at `since`, and the exponential histogram and summary tables the rollup does not hold) is
//! read raw; without a `covered_until` every point is read raw. So a gauge, sum or explicit
//! histogram point counts if it arrived before its hour's final refresh; points read raw count
//! however late they arrive.
//!
//! With the installation's Observation encodings, the traces and logs statements read the signal's
//! typed Observation records beside today's rows ([`typed_event_arrivals_read`]: `event_sources`
//! with the typed side under `UNION ALL`), so a service whose records are all Observation records
//! is listed like any other; without encodings of the signal the statement is today's alone (rule
//! 2). [`super::Telemetry::service_arrivals`] reads them as a query document does
//! (`with_current_encodings`).
//!
//! The statements carry no share of the tables themselves: the reader sends its scope's share
//! setting with every read and stamps typed records with its scope's stamp
//! ([`super::ClickHouseTelemetry::scoped`]), and one installation's scope has neither.

use std::time::Duration;

use std::collections::HashMap;

use chrono::{DateTime, Duration as Span, DurationRound, Utc};
use struct_ql::compile::backend::CompileRequest;
use struct_ql::compile::observation::ObservationCatalog;
use struct_ql::compile::raw::{both_sources, observation_side};
use struct_ql::compile::spans::Span as Window;
use struct_ql::compile::sql::{default_resolver, group_exprs, span_where, FieldResolver, Params};
use struct_ql::contract::{Query, Signal};
use struct_ql::errors::Fail;
use struct_ql::fields::view;
use struct_ql::interfaces::{EmptyCount, HistogramSource};
use struct_ql::pyfmt::float_repr;
use struct_ql::{Json, ParamValue, TextParser, Timestamp};

/// The signals read through the compiler's sources; metrics are read through the catalog.
pub const ARRIVAL_SIGNALS: [Signal; 2] = [Signal::Traces, Signal::Logs];

/// How long the traces and logs reads may take together, each statement's `max_execution_time`
/// capped at what is left (`ConditionDeadline(CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS)`).
pub const EVENT_READ_BUDGET: Duration = Duration::from_secs(30);

/// The closed hours before the metric rollup's `covered_until` that a later refresh still
/// recomputes, so they are read raw.
pub const RAW_RECENT_HOURS: i64 = 2;

/// The metric rollup's view and its refresh.
const METRIC_ROLLUP_VIEW: &str = "metric_series_1h";
const METRIC_ROLLUP_REFRESH: &str = "metric_series_1h_refresh";

/// The metric tables the rollup holds, then the ones it does not.
const ROLLED_UP_METRIC_TABLES: [&str; 3] = ["metrics_gauge", "metrics_sum", "metrics_histogram"];
const RAW_ONLY_METRIC_TABLES: [&str; 2] = ["metrics_exponential_histogram", "metrics_summary"];

/// One statement as it is sent: its SQL, its parameters as ClickHouse binds them (`{name:Type}` in
/// the SQL, the value as text), and its settings, each in the hosted API's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub sql: String,
    pub parameters: Vec<(String, String)>,
    pub settings: Vec<(String, String)>,
}

/// `MONITOR_HISTORY_SETTINGS`, with `max_execution_time` as given: bounded, complete reads that
/// fail rather than come back cut off, and read-only.
fn history_settings(max_execution_time: String) -> Vec<(String, String)> {
    [
        ("max_execution_time", max_execution_time.as_str()),
        ("max_result_rows", "100000"),
        ("result_overflow_mode", "throw"),
        ("max_memory_usage", "500000000"),
        ("max_bytes_to_read", "10000000000"),
        ("readonly", "1"),
    ]
    .iter()
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .collect()
}

/// `ConditionDeadline.query_settings`'s `max_execution_time` for a statement started with `left`
/// of the budget: the time left in whole milliseconds, at most 30 seconds, written as Python
/// writes it (`30`, `29.999`). `None` when less than a second is left: the read is past its budget.
pub fn max_execution_time(left: Duration) -> Option<String> {
    let left = (left.as_secs_f64() * 1000.0).floor() / 1000.0;
    if left < 1.0 {
        return None;
    }
    let cap = left.min(EVENT_READ_BUDGET.as_secs_f64());
    Some(if cap.fract() == 0.0 {
        format!("{}", cap as i64)
    } else {
        float_repr(cap)
    })
}

/// clickhouse-connect's text for a parameter bound at the top level: a string escaped, not quoted;
/// a number as Python writes it.
pub(super) fn bind_value(value: &ParamValue) -> String {
    match value {
        ParamValue::Str(text) => {
            let mut out = String::with_capacity(text.len());
            for c in text.chars() {
                if matches!(c, '\\' | '\'' | '`' | '\t' | '\n') {
                    out.push('\\');
                }
                out.push(c);
            }
            out
        }
        ParamValue::Int(number) => number.to_string(),
        ParamValue::Float(number) => float_repr(*number),
        ParamValue::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|item| match item {
                    ParamValue::Str(_) => format!("'{}'", bind_value(item)),
                    other => bind_value(other),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn timestamp(at: DateTime<Utc>) -> Timestamp {
    Timestamp::from_unix_micros(at.timestamp_micros())
        .expect("a time this server reads is one Python's datetime holds")
}

/// `arrivals._signal_arrivals`'s statement for traces or logs: each service with records whose own
/// timestamps fall in `[since, until)`, its newest record's time in microseconds since the epoch
/// (`last_us`) and its record count (`n`), the first `limit` + 1 services by name.
/// `max_execution_time` is [`max_execution_time`]'s for when the statement is sent.
pub fn event_arrivals_read(
    signal: Signal,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    limit: usize,
    max_execution_time: String,
) -> Read {
    let params = Params::new();
    let window = Window::absolute(timestamp(since), timestamp(until));
    // `_source_where` with no Observation side: the span on `Timestamp`, then the filter, which
    // compiles to `1` when there is none. Every span counts, so no completed-span predicate.
    let mut where_ = span_where(&params, &window, "Timestamp", Some(signal));
    where_.push("1".to_string());
    let service = group_exprs(signal, &["service.name".to_string()], &default_resolver)
        .expect("service.name is a field of traces and logs")
        .remove(0);
    let sources = format!(
        "SELECT {service} AS service, Timestamp AS t FROM {} WHERE {}",
        view(signal),
        where_.join(" AND ")
    );
    Read {
        sql: format!(
            "SELECT service, toUnixTimestamp64Micro(max(t)) AS last_us, count() AS n FROM ({sources}) \
             GROUP BY service ORDER BY service LIMIT {}",
            limit + 1
        ),
        parameters: params
            .into_values()
            .into_iter()
            .map(|(name, value)| (name, bind_value(&value)))
            .collect(),
        settings: history_settings(max_execution_time),
    }
}

/// `arrivals._signal_arrivals`'s statement with the installation's Observation encodings
/// (`observations`): [`event_arrivals_read`]'s, its rows today's and the signal's typed records
/// under `UNION ALL` (`event_sources` with `both_sources`, every span counted), each branch naming
/// its service through its own source. Today's statement alone when rule 2 skips the typed side:
/// no encodings of the signal. Err: the language refused to build it.
pub fn typed_event_arrivals_read(
    signal: Signal,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    limit: usize,
    max_execution_time: String,
    observations: &ObservationCatalog,
) -> Result<Read, String> {
    let refused = |fail: Fail| format!("the services read of {} ({fail:?})", signal.as_str());
    let document = serde_json::json!({"name": "arrivals", "signal": signal.as_str()});
    let query = Json::parse(&document.to_string())
        .map_err(|problem| format!("the services read's query ({problem})"))
        .and_then(|json| {
            Query::from_json(&json).map_err(|error| format!("the services read's query ({error})"))
        })?;
    let parser = TextParser::shared();
    let no_sets = |_: &str| Ok(Vec::new());
    let semijoins = HashMap::new();
    let request = CompileRequest {
        query: &query,
        span: Window::absolute(timestamp(since), timestamp(until)),
        named_sets: &no_sets,
        step: None,
        per_series: false,
        metric_type: None,
        histogram_source: HistogramSource::Explicit,
        empty_count: EmptyCount::Zero,
        semijoins: &semijoins,
        parser: parser.as_ref(),
        observations: Some(observations),
        segments: &[],
        top: None,
    };
    let params = Params::new();
    let Some(typed) = observation_side(&request, &params, None).map_err(refused)? else {
        return Ok(event_arrivals_read(
            signal,
            since,
            until,
            limit,
            max_execution_time,
        ));
    };
    let columns = |resolver: FieldResolver| -> Result<Vec<String>, Fail> {
        let service = group_exprs(signal, &["service.name".to_string()], resolver)?.remove(0);
        Ok(vec![
            format!("{service} AS service"),
            "Timestamp AS t".to_string(),
        ])
    };
    let sources = both_sources(&request, &params, &typed, &columns, false).map_err(refused)?;
    Ok(Read {
        sql: format!(
            "SELECT service, toUnixTimestamp64Micro(max(t)) AS last_us, count() AS n FROM ({sources}) \
             GROUP BY service ORDER BY service LIMIT {}",
            limit + 1
        ),
        parameters: params
            .into_values()
            .into_iter()
            .map(|(name, value)| (name, bind_value(&value)))
            .collect(),
        settings: history_settings(max_execution_time),
    })
}

/// The metric rollup's coverage: its refresh's `covered_until`, the start of the hour in which it
/// last succeeded, or no row when it has never run.
pub fn coverage_read() -> Read {
    Read {
        sql: "SELECT covered_until FROM rollup_refreshes WHERE view = {refresh:String}".into(),
        parameters: vec![("refresh".into(), METRIC_ROLLUP_REFRESH.into())],
        settings: history_settings("30".into()),
    }
}

fn hour_floor(at: DateTime<Utc>) -> DateTime<Utc> {
    at.duration_trunc(Span::hours(1))
        .expect("an hour divides every time this server reads")
}

/// `ConditionCatalog.metric_service_arrivals`'s statement: per service, the newest metric point's
/// own time (`newest`) and the number of points (`points`) from `since` on, over every metric
/// table, the first `limit` + 1 services by name. `covered` is the rollup's coverage
/// ([`coverage_read`]).
pub fn metric_arrivals_read(
    since: DateTime<Utc>,
    covered: Option<DateTime<Utc>>,
    limit: usize,
) -> Read {
    let mut first_hour = hour_floor(since);
    if first_hour < since {
        first_hour += Span::hours(1);
    }
    let until = covered.map(|covered| hour_floor(covered) - Span::hours(RAW_RECENT_HOURS));
    let rolled_up = until.filter(|until| first_hour < *until);
    let point = |table: &str, where_: &str| {
        format!(
            "SELECT ServiceName AS service, toDateTime64(max(TimeUnix), 9, 'UTC') AS newest, \
             count() AS points FROM {table} WHERE {where_} GROUP BY service"
        )
    };
    let since_sql = "TimeUnix >= toDateTime64({since:String}, 9, 'UTC')";
    let mut parts = Vec::new();
    let raw_where = if rolled_up.is_some() {
        parts.push(format!(
            "SELECT ServiceName AS service, toDateTime64(max(LastTime), 9, 'UTC') AS newest, \
             sum(Samples) AS points FROM {METRIC_ROLLUP_VIEW} \
             WHERE Hour >= toDateTime({{first_hour:String}}, 'UTC') \
             AND Hour < toDateTime({{until:String}}, 'UTC') GROUP BY service"
        ));
        format!(
            "{since_sql} AND (TimeUnix < toDateTime64({{first_hour:String}}, 9, 'UTC') \
             OR TimeUnix >= toDateTime64({{until:String}}, 9, 'UTC'))"
        )
    } else {
        since_sql.to_string()
    };
    parts.extend(
        ROLLED_UP_METRIC_TABLES
            .iter()
            .map(|table| point(table, &raw_where)),
    );
    parts.extend(
        RAW_ONLY_METRIC_TABLES
            .iter()
            .map(|table| point(table, since_sql)),
    );
    let mut parameters = vec![
        (
            "since".to_string(),
            since.format("%Y-%m-%d %H:%M:%S%.6f").to_string(),
        ),
        ("limit".to_string(), (limit + 1).to_string()),
    ];
    if let Some(until) = rolled_up {
        parameters.push((
            "first_hour".into(),
            first_hour.format("%Y-%m-%d %H:%M:%S").to_string(),
        ));
        parameters.push((
            "until".into(),
            until.format("%Y-%m-%d %H:%M:%S").to_string(),
        ));
    }
    Read {
        sql: format!(
            "SELECT service, max(newest) AS newest, sum(points) AS points FROM ({}) \
             GROUP BY service ORDER BY service LIMIT {{limit:UInt32}}",
            parts.join(" UNION ALL ")
        ),
        parameters,
        settings: history_settings("30".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_gets_the_time_left_of_its_budget() {
        assert_eq!(max_execution_time(Duration::from_secs(30)).unwrap(), "30");
        assert_eq!(max_execution_time(Duration::from_secs(45)).unwrap(), "30");
        assert_eq!(
            max_execution_time(Duration::from_micros(29_999_900)).unwrap(),
            "29.999"
        );
        assert_eq!(
            max_execution_time(Duration::from_millis(1_500)).unwrap(),
            "1.5"
        );
        assert_eq!(
            max_execution_time(Duration::from_millis(1_000)).unwrap(),
            "1"
        );
        assert_eq!(max_execution_time(Duration::from_micros(999_999)), None);
    }

    #[test]
    fn a_parameter_is_bound_as_clickhouse_connect_binds_it() {
        assert_eq!(bind_value(&ParamValue::Str("a'b\\c".into())), "a\\'b\\\\c");
        assert_eq!(bind_value(&ParamValue::Int(1001)), "1001");
        assert_eq!(
            bind_value(&ParamValue::Array(vec![
                ParamValue::Str("x".into()),
                ParamValue::Int(2)
            ])),
            "['x', 2]"
        );
    }
}
