//! The installation-wide list's delivery evidence (`list_telemetry.read_attributed_delivery`): for
//! a page of Observations, what each captured in the 24 hours before the listing's time, and the
//! SDKs' active health conditions of their scopes, in one statement.
//!
//! The statement is the hosted one, built from Struct QL's compiler pieces as the hosted service
//! builds it from its own (`event_sources`, `observation_side`): today's log records and spans and,
//! when the installation has encodings of the signal, the typed Observation records beside them.
//! Every record names its Observations through its capture references; a span counts once it is
//! complete. It reads no metric. Any failure leaves the page without evidence, never failing it.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use struct_ql::compile::backend::CompileRequest;
use struct_ql::compile::observation::{ObservationCatalog, TypedRead};
use struct_ql::compile::raw::{both_sources, observation_side, source_where};
use struct_ql::compile::spans::Span;
use struct_ql::compile::sql::{default_resolver, FieldResolver, Params};
use struct_ql::contract::{Query, Signal};
use struct_ql::derived::DerivedResolver;
use struct_ql::errors::Fail;
use struct_ql::evaluate::monitor_query_settings;
use struct_ql::fields::{view, OBSERVATION_ID};
use struct_ql::limits::deadline_settings;
use struct_ql::parse::{print_filter, FilterNode, Value as Literal};
use struct_ql::{ParamValue, Parser, ReadRequest, Row, RowValue, TextParser, Timestamp};
use tokio::time::Instant;

use super::store::reads_due_by;
use super::telemetry::Encodings;
use super::verify::{fold_active_health_issues, not_health, row_time, HEALTH_EVENT_NAMES};
use crate::store::telemetry::{bind_text, bound, Telemetry};

/// An Observation as the evidence names it: service, environment, Observation ID.
pub type Target = (String, String, String);

/// How long the evidence of one listing may take, every page of it (`OBSERVATION_DELIVERY_SECONDS`).
pub const DELIVERY_BUDGET: Duration = Duration::from_secs(10);
const ENVIRONMENT: &str = "resource.deployment.environment.name";
const STREAM: &str = "trimBoth(attributes['struct.observations.stream_id'])";
const CONDITION: &str = "trimBoth(attributes['struct.observations.condition_key'])";
const REASON: &str = "trimBoth(attributes['struct.observations.reason'])";
const SEQUENCE: &str =
    "toInt64OrNull(trimBoth(attributes['struct.observations.process_sequence']))";

/// What one Observation delivered in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributedDelivery {
    /// Log records and complete spans that name it.
    pub events: i64,
    pub spans: i64,
    pub last_seen_at: Option<DateTime<Utc>>,
    /// The first active health condition of the Observation, else of its scope's processes.
    pub health_reason: Option<String>,
}

impl AttributedDelivery {
    pub fn captured(&self) -> bool {
        self.events > 0 || self.spans > 0
    }
}

/// `observation_delivery_status`: what the list can say of an Observation's delivery; none when
/// it knows nothing (it never says `no_data_yet`).
pub fn delivery_status(
    enabled: bool,
    artifact_ready: bool,
    delivery: Option<&AttributedDelivery>,
) -> Option<&'static str> {
    if !enabled {
        return Some("stopped");
    }
    if !artifact_ready {
        return Some("artifact_pending");
    }
    match delivery {
        Some(found) if found.health_reason.is_some() => Some("unhealthy"),
        Some(found) if found.captured() => Some("delivering"),
        _ => None,
    }
}

/// Rows as the hosted client binds an array of tuples: `[('a', 'b', 1), ...]`.
pub fn bind_tuples(rows: &[Vec<ParamValue>]) -> String {
    let tuples: Vec<String> = rows
        .iter()
        .map(|items| {
            let list = bind_text(&ParamValue::Array(items.clone()));
            format!("({})", &list[1..list.len() - 1])
        })
        .collect();
    format!("[{}]", tuples.join(", "))
}

fn texts(values: &BTreeSet<&str>) -> Vec<Literal> {
    values
        .iter()
        .map(|v| Literal::Str((*v).to_owned()))
        .collect()
}

fn among(key: &str, values: Vec<Literal>) -> FilterNode {
    FilterNode::In {
        key: key.into(),
        values,
        negated: false,
    }
}

/// `event_sources`: the query's rows projecting `columns`: today's alone when the Observation side
/// is skipped, else today's and the typed rows under one `UNION ALL` (Struct QL's `both_sources`).
/// Every span counted is complete.
fn event_sources(
    request: &CompileRequest,
    params: &Params,
    typed: Option<&TypedRead>,
    columns: &dyn Fn(FieldResolver) -> Result<Vec<String>, Fail>,
) -> Result<String, Fail> {
    if let Some(typed) = typed {
        return both_sources(request, params, typed, columns, true);
    }
    let query = request.query;
    let where_ = source_where(request, params, None, true)?;
    let derived = DerivedResolver::new(&query.derived, &default_resolver, params);
    let resolver = |signal: Signal, name: &str| derived.resolve(signal, name);
    Ok(format!(
        "SELECT {} FROM {} WHERE {}",
        columns(&resolver)?.join(", "),
        view(query.signal),
        where_.join(" AND ")
    ))
}

fn timestamp(at: DateTime<Utc>) -> Result<Timestamp, Fail> {
    Timestamp::from_unix_micros(at.timestamp_micros()).ok_or_else(|| {
        Fail::Refused(struct_ql::Refusal::invalid(
            "a time past what the reads hold",
        ))
    })
}

/// `_compile`: the statement for `targets` at `as_of`, and its parameters bound as text.
pub fn delivery_read(
    catalog: Option<&ObservationCatalog>,
    targets: &[Target],
    as_of: DateTime<Utc>,
    parser: &dyn Parser,
) -> Result<(String, Vec<(String, String)>), Fail> {
    let services: BTreeSet<&str> = targets.iter().map(|t| t.0.as_str()).collect();
    let environments: BTreeSet<&str> = targets.iter().map(|t| t.1.as_str()).collect();
    let ids: BTreeSet<&str> = targets.iter().map(|t| t.2.as_str()).collect();
    let scopes: BTreeSet<(&str, &str)> = targets
        .iter()
        .map(|t| (t.0.as_str(), t.1.as_str()))
        .collect();
    let scope_filter = FilterNode::And(vec![
        among("service.name", texts(&services)),
        among(ENVIRONMENT, texts(&environments)),
    ]);
    let observation_filter = among(OBSERVATION_ID, texts(&ids));
    let params = Params::new();
    let span = Span::absolute(
        timestamp(as_of - chrono::Duration::days(1))?,
        timestamp(as_of)?,
    );
    // Their values are arrays of tuples, which a parameter value can't hold: bound below.
    let target_set = params.add(
        ParamValue::Array(Vec::new()),
        "Array(Tuple(String,String,String))",
    );
    let scope_set = params.add(ParamValue::Array(Vec::new()), "Array(Tuple(String,String))");
    let named_sets = |_: &str| -> Result<Vec<String>, Fail> { Ok(Vec::new()) };
    let semijoins = HashMap::new();
    let sources = |signal: Signal, health: bool| -> Result<String, Fail> {
        let predicate = if health {
            FilterNode::And(vec![
                scope_filter.clone(),
                FilterNode::Cmp {
                    key: "log.event_name".into(),
                    op: "=".into(),
                    value: Literal::Str(HEALTH_EVENT_NAMES[0].into()),
                    negated: false,
                },
            ])
        } else if signal == Signal::Logs {
            FilterNode::And(vec![
                scope_filter.clone(),
                observation_filter.clone(),
                not_health(),
            ])
        } else {
            FilterNode::And(vec![scope_filter.clone(), observation_filter.clone()])
        };
        let query = Query {
            name: "attribution".into(),
            signal,
            filter: Some(print_filter(&predicate)),
            aggregation: None,
            metric: None,
            per_entity: None,
            group_by: Vec::new(),
            having: None,
            window: None,
            shift: None,
            select: None,
            order: None,
            limit: None,
            cursor: None,
            top: None,
            derived: Arc::new(Vec::new()),
        };
        let request = CompileRequest {
            query: &query,
            span,
            named_sets: &named_sets,
            step: None,
            per_series: false,
            metric_type: None,
            histogram_source: struct_ql::interfaces::HistogramSource::Explicit,
            empty_count: struct_ql::interfaces::EmptyCount::Zero,
            semijoins: &semijoins,
            parser,
            observations: catalog,
            segments: &[],
            top: None,
        };
        let columns = |resolve: FieldResolver| -> Result<Vec<String>, Fail> {
            let mut out = vec![
                "ServiceName AS service_name".to_owned(),
                format!("{} AS environment", resolve(signal, ENVIRONMENT)?.sql),
                "Timestamp AS timestamp".to_owned(),
            ];
            if health {
                out.push("LogAttributes AS attributes".to_owned());
            } else {
                out.push(format!(
                    "{} AS observation_ids",
                    resolve(signal, OBSERVATION_ID)?.sql
                ));
                out.push(format!(
                    "toUInt8({}) AS is_span",
                    u8::from(signal == Signal::Traces)
                ));
            }
            Ok(out)
        };
        let typed = observation_side(&request, &params, None)?;
        event_sources(&request, &params, typed.as_ref(), &columns)
    };
    let captures = format!(
        "{} UNION ALL {}",
        sources(Signal::Logs, false)?,
        sources(Signal::Traces, false)?
    );
    let health = sources(Signal::Logs, true)?;
    let sql = format!(
        "
SELECT 'capture' AS kind, service_name, environment, observation_id,
    countIf(is_span = 0) AS events, countIf(is_span = 1) AS spans,
    max(timestamp) AS timestamp, CAST(map(), 'Map(String, String)') AS attributes
FROM (SELECT *, arrayJoin(arrayDistinct(observation_ids)) AS observation_id FROM ({captures}))
WHERE (service_name, environment, observation_id) IN (SELECT arrayJoin({target_set}))
GROUP BY service_name, environment, observation_id
UNION ALL
SELECT 'health' AS kind, service_name, environment, '' AS observation_id,
    0 AS events, 0 AS spans, latest.1 AS timestamp, latest.2 AS attributes
FROM (
    SELECT service_name, environment, argMax((timestamp, attributes), ({SEQUENCE}, timestamp)) AS latest
    FROM ({health})
    WHERE (service_name, environment) IN (SELECT arrayJoin({scope_set}))
      AND {STREAM} != '' AND {CONDITION} != '' AND {REASON} != '' AND {SEQUENCE} >= 0
    GROUP BY service_name, environment, {STREAM}, {CONDITION}
)
"
    );
    let text = |value: &str| ParamValue::Str(value.to_owned());
    let mut parameters: Vec<(String, String)> = Vec::new();
    for (index, (name, value)) in params.into_values().into_iter().enumerate() {
        let bound = match index {
            0 => bind_tuples(
                &targets
                    .iter()
                    .map(|(s, e, o)| vec![text(s), text(e), text(o)])
                    .collect::<Vec<_>>(),
            ),
            1 => bind_tuples(
                &scopes
                    .iter()
                    .map(|(s, e)| vec![text(s), text(e)])
                    .collect::<Vec<_>>(),
            ),
            _ => bind_text(&value),
        };
        parameters.push((name, bound));
    }
    Ok((sql, parameters))
}

/// Why the evidence could not be read; the listing goes on without it.
fn unavailable(why: impl std::fmt::Display) -> Option<HashMap<Target, AttributedDelivery>> {
    tracing::warn!(reason = %why, "Observation list telemetry unavailable");
    None
}

/// `read_attributed_delivery`: each target's evidence, or `None` when it can't be read before
/// `deadline` (the listing's, shared by its pages). Read with the installation's encodings, read
/// again after the statement: a new version reads it again. The encodings' store reads are due at
/// `deadline` too, so one the listing gives up on ends in the store as well.
pub async fn read_attributed_delivery(
    telemetry: Option<&Telemetry>,
    encodings: &Encodings,
    targets: &[Target],
    as_of: DateTime<Utc>,
    deadline: Instant,
) -> Option<HashMap<Target, AttributedDelivery>> {
    if targets.is_empty() {
        return Some(HashMap::new());
    }
    let Some(telemetry) = telemetry else {
        return unavailable("this server reads no telemetry");
    };
    let left = || deadline.saturating_duration_since(Instant::now());
    if left().is_zero() {
        return None;
    }
    let parser = TextParser::shared();
    // Typed records carry what the reader's scope stamps them with: nothing, for one installation.
    let stamp = telemetry.scope().stamp();
    let stamped = |catalog: Arc<ObservationCatalog>| {
        if catalog.stamp == stamp {
            catalog
        } else {
            Arc::new(catalog.with_stamp(stamp.clone()))
        }
    };
    let mut catalog =
        match tokio::time::timeout(left(), reads_due_by(deadline, encodings.catalog())).await {
            Ok(Ok(catalog)) => stamped(catalog),
            Ok(Err(error)) => return unavailable(error),
            Err(_) => return unavailable("the encodings' read ran past the budget"),
        };
    let rows = loop {
        let (sql, parameters) = match delivery_read(Some(&*catalog), targets, as_of, &*parser) {
            Ok(read) => read,
            Err(fail) => return unavailable(format!("{fail:?}")),
        };
        // `MONITOR_QUERY_SETTINGS`, as Struct QL's own reads send them.
        let settings = match deadline_settings(
            &monitor_query_settings(),
            left().as_secs_f64(),
            DELIVERY_BUDGET.as_secs_f64(),
        ) {
            Ok(settings) => settings,
            Err(budget) => return unavailable(budget),
        };
        let mut read = bound(&ReadRequest {
            sql,
            parameters: Vec::new(),
            settings,
        });
        read.parameters = parameters;
        let rows = match tokio::time::timeout(left(), telemetry.reader.query_bound(&read)).await {
            Ok(Ok(rows)) => rows,
            Ok(Err(failure)) => return unavailable(failure.logged),
            Err(_) => return unavailable("the read ran past the budget"),
        };
        let version =
            match tokio::time::timeout(left(), reads_due_by(deadline, encodings.version())).await {
                Ok(Ok(version)) => version,
                Ok(Err(error)) => return unavailable(error),
                Err(_) => return unavailable("the encodings' read ran past the budget"),
            };
        if version == catalog.version {
            break rows;
        }
        if left().is_zero() {
            return unavailable("an Observation was published during every attempt of this read");
        }
        catalog =
            match tokio::time::timeout(left(), reads_due_by(deadline, encodings.catalog())).await {
                Ok(Ok(catalog)) => stamped(catalog),
                Ok(Err(error)) => return unavailable(error),
                Err(_) => return unavailable("the encodings' read ran past the budget"),
            };
    };
    Some(attributed(targets, &rows))
}

fn text_of(row: &Row, name: &str) -> String {
    match row.get(name) {
        Some(RowValue::Str(text)) => text.clone(),
        Some(RowValue::Int(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn count_of(row: &Row, name: &str) -> i64 {
    match row.get(name) {
        Some(RowValue::Int(number)) => i64::try_from(*number).unwrap_or(i64::MAX),
        _ => 0,
    }
}

/// Each target's evidence from the statement's rows: its counts, and the first active health
/// condition that names it, else its scope's processes' first.
pub fn attributed(targets: &[Target], rows: &[Row]) -> HashMap<Target, AttributedDelivery> {
    let mut counts: HashMap<Target, (i64, i64, Option<DateTime<Utc>>)> = HashMap::new();
    let mut health: HashMap<(String, String), Vec<RowValue>> = HashMap::new();
    for row in rows {
        let scope = (text_of(row, "service_name"), text_of(row, "environment"));
        if text_of(row, "kind") == "capture" {
            counts.insert(
                (scope.0, scope.1, text_of(row, "observation_id")),
                (
                    count_of(row, "events"),
                    count_of(row, "spans"),
                    row_time(row.get("timestamp")),
                ),
            );
        } else {
            health
                .entry(scope)
                .or_default()
                .push(RowValue::Map(row.columns.clone()));
        }
    }
    let issues: HashMap<(String, String), _> = health
        .into_iter()
        .map(|(scope, rows)| (scope, fold_active_health_issues(&rows)))
        .collect();
    targets
        .iter()
        .map(|target| {
            let scope = (target.0.clone(), target.1.clone());
            let reason = issues.get(&scope).and_then(|(process, by_observation)| {
                by_observation
                    .get(&target.2)
                    .filter(|issues| !issues.is_empty())
                    .unwrap_or(process)
                    .first()
                    .map(|issue| issue.reason.clone())
            });
            let (events, spans, last_seen_at) = counts.get(target).cloned().unwrap_or((0, 0, None));
            (
                target.clone(),
                AttributedDelivery {
                    events,
                    spans,
                    last_seen_at,
                    health_reason: reason,
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuples_are_bound_as_the_hosted_client_binds_them() {
        let text = |value: &str| ParamValue::Str(value.to_owned());
        assert_eq!(
            bind_tuples(&[
                vec![text("checkout"), text("production"), text("job'done")],
                vec![text("a\\b"), text("c"), text("d")],
            ]),
            "[('checkout', 'production', 'job\\'done'), ('a\\\\b', 'c', 'd')]"
        );
        assert_eq!(
            bind_tuples(&[vec![
                text("p1"),
                text("svc"),
                ParamValue::Int(1_733_234_567_123),
                ParamValue::Int(9)
            ]]),
            "[('p1', 'svc', 1733234567123, 9)]"
        );
        assert_eq!(bind_tuples(&[]), "[]");
    }

    #[test]
    fn the_list_says_nothing_of_delivery_it_has_no_evidence_for() {
        let quiet = AttributedDelivery {
            events: 0,
            spans: 0,
            last_seen_at: None,
            health_reason: None,
        };
        assert_eq!(delivery_status(false, true, None), Some("stopped"));
        assert_eq!(delivery_status(true, false, None), Some("artifact_pending"));
        assert_eq!(delivery_status(true, true, None), None);
        assert_eq!(delivery_status(true, true, Some(&quiet)), None);
        let spans = AttributedDelivery {
            spans: 2,
            ..quiet.clone()
        };
        assert_eq!(
            delivery_status(true, true, Some(&spans)),
            Some("delivering")
        );
        let unhealthy = AttributedDelivery {
            health_reason: Some("queue_full".into()),
            ..spans
        };
        assert_eq!(
            delivery_status(true, true, Some(&unhealthy)),
            Some("unhealthy")
        );
    }
}
