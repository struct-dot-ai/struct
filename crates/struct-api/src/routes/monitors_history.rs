//! A monitor's recent past as its checks would have seen it, as the hosted API answers it:
//!
//! - `POST /monitors/preview`: the backtest of a candidate monitor (`MonitorService.preview`,
//!   `MonitorEvaluationService.backtest`): the save's admission and policy limits first, then 12 to
//!   60 live checks at its cadence, the `for` duration walked across them, how each query ran at
//!   the latest point (its plan, with ClickHouse's row estimate), the evaluator's notes, and for
//!   an anomaly condition its 30-day walk-forward replay (`replay`).
//! - `GET /monitors/{monitor_id}/timeseries`: the live chart of a saved monitor
//!   (`MonitorEvaluationService.get_timeseries`): its value at each point of the window, with the
//!   firings that overlap it. A window asked for with `start` or `end` ends at the check before
//!   its end (`MonitorService.get_timeseries`).
//!
//! Each point is one live check of the condition at a past time (`_condition_history`): at most four
//! at a time, all under one 60-second budget, and the first point that fails, in time order, fails
//! the whole history, which the answer reports in its error field with HTTP 200.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, Utc};
use futures_util::stream::{self, StreamExt};
use http::StatusCode;
use serde_json::{json, Value};
use struct_monitors::monitor_evaluation_service::condition_query_error;
use struct_monitors::monitor_results::{finite_value, MAX_RESULT_GROUPS};
use struct_ql::compile::runner::LookedUpType;
use struct_ql::errors::Fail;
use struct_ql::estimate::MonitorStatementOptions;
use struct_ql::monitor_conditions::{condition_value_unit, decode_condition_source};
use struct_ql::rollups::{route_monitor_in, Routing};
use struct_ql::{ConditionResult, Monitor, Timestamp};

use super::monitors_body as body;
use super::monitors_checks::{
    self as checks, not_built, shared_clock, stored_bands, timestamp, to_ql, CHECK_BUDGET_SECONDS,
};
use super::monitors_condition::{self as condition, AdmittedCondition};
use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::store::monitoring::{FiringRecord, Monitoring, STATE_PENDING};
use crate::store::telemetry::check::{self, Budget, Inputs, NotBuilt, Ran};
use crate::store::telemetry::estimate::{estimate_monitor, plan_report, with_estimates, Deadline};
use crate::store::telemetry::replay::{self, ReplayConfig};
use crate::store::telemetry::{named_sets, Telemetry};
use crate::time::format_datetime;
use crate::validation::{self as v, Issues};

/// About this many queries per preview or chart: the point count shrinks as queries grow.
const HISTORY_QUERY_BUDGET: i64 = 120;
const HISTORY_MIN_POINTS: i64 = 12;
const HISTORY_MAX_POINTS: i64 = 60;
/// How many points are checked at once.
const HISTORY_CONCURRENCY: usize = 4;
/// Seconds of a preview's budget kept for its answer after the plans' row estimates.
const PREVIEW_ANSWER_SECONDS: f64 = 2.0;
/// How long the plans' row estimates may take at most.
const ESTIMATE_BUDGET_SECONDS: f64 = 10.0;
/// The most groups an answer lists; the quietest are left out.
const GROUP_CAP: usize = 100;
/// The firings a chart reads, newest first.
const CHART_FIRINGS: u64 = 200;

type Refused = Response;

fn refused(error: ApiError) -> Refused {
    error.into_response()
}

fn monitoring(ctx: &Ctx) -> Result<Monitoring, Refused> {
    ctx.app.monitoring().cloned().ok_or_else(|| {
        tracing::error!("monitoring is not configured: the server was built without its stores");
        refused(ApiError::internal())
    })
}

fn telemetry(ctx: &Ctx) -> Result<Telemetry, Refused> {
    ctx.app.telemetry().cloned().ok_or_else(|| {
        tracing::error!("telemetry is not configured: the server was built without a reader");
        refused(ApiError::internal())
    })
}

fn internal(error: impl std::fmt::Display) -> Refused {
    tracing::error!(%error, "a monitor history could not be read");
    refused(ApiError::internal())
}

fn not_built_history(why: NotBuilt) -> Refused {
    tracing::warn!(reason = %why.0, "a monitor history this server does not read");
    not_built(format_args!(
        "reading this monitor's history as the hosted API reads it ({}).",
        why.0
    ))
}

/// 400 for a condition that cannot be saved: one `path: problem; fix` line per problem.
fn invalid_condition(errors: Vec<String>) -> Refused {
    let message = format!(
        "The condition can't be saved:\n{}",
        errors
            .iter()
            .map(|e| format!("- {e}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({"detail": {"code": "invalid_condition", "message": message, "errors": errors}}),
    )
}

/// `_condition_history_points`: between 12 and 60 points, about 120 queries in all.
fn history_points(doc: &Monitor) -> i64 {
    let queries = (doc.queries.len() as i64).max(1);
    (HISTORY_QUERY_BUDGET / queries).clamp(HISTORY_MIN_POINTS, HISTORY_MAX_POINTS)
}

/// `_floor_to`: a time rounded down to a multiple of `seconds` since the epoch, in whole seconds.
fn floor_to(at: DateTime<Utc>, seconds: i64) -> DateTime<Utc> {
    let stamp = at.timestamp();
    DateTime::from_timestamp(stamp - stamp.rem_euclid(seconds.max(1)), 0).unwrap_or(at)
}

/// The source a history checks, decoded with its text checks (`decode_condition_source`): its
/// definition error, or what this server does not run.
fn history_source(source_config: &Value) -> Result<Result<Monitor, String>, NotBuilt> {
    let doc = match decode_condition_source(&to_ql(source_config)) {
        Ok(source) => source.document,
        Err(error) => return Ok(Err(error.text())),
    };
    let parser = check::parser();
    match struct_monitors::monitor_conditions::text_checks(&doc, &*parser) {
        struct_monitors::monitor_conditions::TextChecks::Pass => Ok(Ok(doc)),
        struct_monitors::monitor_conditions::TextChecks::DoesNotCompile(text) => Ok(Err(text)),
        struct_monitors::monitor_conditions::TextChecks::Unsupported(refusal) => {
            let feature = struct_monitors::monitor_conditions::not_ported(&refusal);
            Err(NotBuilt(feature))
        }
    }
}

/// One point of a history: a live check of the condition at a past time.
struct Point<'a> {
    telemetry: &'a Telemetry,
    doc: Monitor,
    at: Option<Timestamp>,
    routing: Routing,
    bands: Option<Vec<struct_ql::anomaly::AnomalyBand>>,
    /// The metric types the history's points have looked up so far.
    known: Arc<Mutex<Vec<(String, LookedUpType)>>>,
    /// The members of the named sets the condition reads, as the history read them.
    named_sets: HashMap<String, Vec<String>>,
    clock: Arc<dyn crate::time::Clock>,
    shared: &'a Deadline,
}

type PointFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<Result<ConditionResult, String>, NotBuilt>>
            + Send
            + 'a,
    >,
>;

impl<'a> Point<'a> {
    /// The point's result, or its error as the history reports it (`_condition_history`'s `check`).
    async fn check(self) -> Result<Result<ConditionResult, String>, NotBuilt> {
        let Some(at) = self.at else {
            return Err(NotBuilt("a point outside the times a check reads".into()));
        };
        let own = Deadline::new(self.clock, CHECK_BUDGET_SECONDS);
        let inputs = Inputs {
            bands: self.bands,
            cursor: None,
            metric_types: self.known.lock().map(|k| k.clone()).unwrap_or_default(),
            named_sets: self.named_sets,
        };
        let ran = check::run(
            self.telemetry,
            self.doc,
            at,
            self.routing,
            inputs,
            Budget {
                own: &own,
                outer: Some(self.shared),
            },
        )
        .await?;
        Ok(match ran {
            Ran::Raised { text, .. } => Err(format!("The condition check failed: {text}")),
            Ran::Done {
                result, looked_up, ..
            } => {
                if let Ok(mut kept) = self.known.lock() {
                    for (name, kind) in looked_up {
                        if !kept.iter().any(|(k, _)| *k == name) {
                            kept.push((name, kind));
                        }
                    }
                }
                match &result.error {
                    Some(error) => Err(condition_query_error(error)),
                    None => Ok(result),
                }
            }
        })
    }
}

/// `_condition_history`: the condition checked at `points` times, `bucket_seconds` apart, ending at
/// `end`. `Ok(Err(text))`: the first point that failed, in time order.
async fn condition_history(
    ctx: &Ctx,
    telemetry: &Telemetry,
    doc: &Monitor,
    end: DateTime<Utc>,
    bucket_seconds: i64,
    points: i64,
    bands: Option<Vec<struct_ql::anomaly::AnomalyBand>>,
) -> Result<Result<Vec<(DateTime<Utc>, ConditionResult)>, String>, Refused> {
    let times: Vec<DateTime<Utc>> = (0..points)
        .map(|i| end - Duration::seconds(bucket_seconds * (points - 1 - i)))
        .collect();
    // The named sets' members on the server clock's date, for every point (`date.today()` when each
    // point's query is compiled), not on each point's own date.
    let named_sets = named_sets::of_queries(
        telemetry.named_sets(),
        &doc.queries,
        ctx.app.clock().now(),
        &*check::parser(),
    )
    .map_err(|reason| not_built_history(NotBuilt(reason)))?;
    let catalog = telemetry.rollup_catalog().await;
    let now = checks::now(&ctx.app)?;
    let clock = shared_clock(&ctx.app);
    // Every point's reads share one budget, so a history can't run past it however many points.
    let shared = Deadline::new(clock.clone(), CHECK_BUDGET_SECONDS);
    let known: Arc<Mutex<Vec<(String, LookedUpType)>>> = Arc::new(Mutex::new(Vec::new()));
    // Each point's check is made when the stream takes it, so only the four running (and their
    // copies of the bands) are held at once, not one per point of the chart.
    let point = |at: &DateTime<Utc>| -> PointFuture<'_> {
        Box::pin(
            Point {
                telemetry,
                doc: doc.clone(),
                at: timestamp(*at),
                routing: Routing {
                    catalog: catalog.clone(),
                    now,
                },
                bands: bands.clone(),
                known: known.clone(),
                named_sets: named_sets.clone(),
                clock: clock.clone(),
                shared: &shared,
            }
            .check(),
        )
    };
    let checked: Vec<Result<Result<ConditionResult, String>, NotBuilt>> = stream::iter(&times)
        .map(point)
        .buffered(HISTORY_CONCURRENCY)
        .collect()
        .await;
    let mut history = Vec::with_capacity(times.len());
    for (outcome, at) in checked.into_iter().zip(times) {
        match outcome.map_err(not_built_history)? {
            Ok(result) => history.push((at, result)),
            Err(error) => {
                let at = timestamp(at).map(Timestamp::isoformat).unwrap_or_default();
                return Ok(Err(format!("The check at {at} failed: {error}")));
            }
        }
    }
    Ok(Ok(history))
}

/// One group's point: its value, whether it breached, and whether it had no value.
type SeriesPoint = (DateTime<Utc>, Option<f64>, bool, bool);

/// `_condition_series`: per group, in the order groups first appear, its point at every time; a
/// group absent at a time is missing there.
#[allow(clippy::type_complexity)]
fn condition_series(
    history: &[(DateTime<Utc>, ConditionResult)],
    keys: &[String],
) -> Result<Vec<(Vec<String>, Vec<SeriesPoint>)>, String> {
    let mut order: Vec<Vec<String>> = Vec::new();
    let mut series: BTreeMap<Vec<String>, BTreeMap<DateTime<Utc>, (Option<f64>, bool, bool)>> =
        BTreeMap::new();
    let wanted: std::collections::BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    for (at, result) in history {
        if keys.is_empty() && result.groups.iter().any(|g| !g.key.is_empty()) {
            return Err(
                "The condition returned grouped results, but the monitor has no group keys.".into(),
            );
        }
        for group in &result.groups {
            let labels: std::collections::BTreeSet<&str> =
                group.labels.iter().map(|(k, _)| k.as_str()).collect();
            if labels != wanted {
                return Err("The condition's groups don't match the monitor's group keys.".into());
            }
            let value = finite_value(group.value)?;
            let identity: Vec<String> = keys
                .iter()
                .map(|key| {
                    group
                        .labels
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default()
                })
                .collect();
            if !series.contains_key(&identity) {
                order.push(identity.clone());
            }
            series
                .entry(identity)
                .or_default()
                .insert(*at, (value, group.breach && !group.missing, group.missing));
        }
    }
    if series.len() > MAX_RESULT_GROUPS {
        return Err(format!(
            "The condition returned more than {MAX_RESULT_GROUPS} groups; narrow its filter or groupBy."
        ));
    }
    Ok(order
        .into_iter()
        .map(|identity| {
            let by_time = series.remove(&identity).unwrap_or_default();
            let points = history
                .iter()
                .map(|(at, _)| {
                    let (value, breached, missing) =
                        by_time.get(at).copied().unwrap_or((None, false, true));
                    (*at, value, breached, missing)
                })
                .collect();
            (identity, points)
        })
        .collect())
}

/// The one series of an ungrouped condition, or every point missing when it had none.
fn ungrouped_series(
    series: &[(Vec<String>, Vec<SeriesPoint>)],
    history: &[(DateTime<Utc>, ConditionResult)],
) -> Vec<SeriesPoint> {
    series
        .iter()
        .find(|(identity, _)| identity.is_empty())
        .map(|(_, points)| points.clone())
        .unwrap_or_else(|| {
            history
                .iter()
                .map(|(at, _)| (*at, None, false, true))
                .collect()
        })
}

fn dimensions(keys: &[String], identity: &[String]) -> Value {
    Value::Object(
        keys.iter()
            .zip(identity)
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect(),
    )
}

fn number(value: Option<f64>) -> Value {
    value.map_or(Value::Null, |v| json!(v))
}

// ── The chart ──

/// `_timeseries_firings_for_window`: the firings whose lifetime overlaps the window, open ones
/// whenever they started, without the diagnostic ones (no data, evaluation errors).
fn chart_firings(firings: &[FiringRecord], cutoff: DateTime<Utc>) -> Vec<Value> {
    firings
        .iter()
        .filter(|f| f.ended_at.is_none_or(|ended| ended >= cutoff))
        .filter(|f| ["firing", STATE_PENDING, "resolved", "expired"].contains(&f.state.as_str()))
        .map(|f| {
            json!({
                "id": f.id,
                "state": f.state,
                "startedAt": format_datetime(&f.started_at),
                "endedAt": f.ended_at.as_ref().map(format_datetime),
                "groupDimensions": match &f.group_dimensions {
                    Value::Object(_) => f.group_dimensions.clone(),
                    _ => json!({}),
                },
            })
        })
        .collect()
}

/// The shortest and longest window a chart takes, from `start` as from `window_seconds`.
const MIN_WINDOW_SECONDS: i64 = 300;
const MAX_WINDOW_SECONDS: i64 = 30 * 86_400;

/// A chart's window: its length in seconds (none for the default), and its end.
type Window = (Option<i64>, DateTime<Utc>);

/// A chart's window as the hosted route takes it from `start` and `end` (`_time_window`), before it
/// looks for the monitor: none without either; else its length (from `start`, or `window_seconds`,
/// or none for the default) and its end, a time after now read as now.
fn time_window(
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
    window_seconds: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Option<Window>, Refused> {
    if start.is_none() && end.is_none() {
        return Ok(None);
    }
    let last = end.map_or(now, |end| end.min(now));
    let Some(start) = start else {
        return Ok(Some((window_seconds, last)));
    };
    if window_seconds.is_some() {
        return Err(refused(ApiError::text(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Give start (and end) or window_seconds, not both",
        )));
    }
    match (last - start).num_microseconds() {
        Some(span)
            if (MIN_WINDOW_SECONDS * 1_000_000..=MAX_WINDOW_SECONDS * 1_000_000)
                .contains(&span) =>
        {
            Ok(Some((Some(span / 1_000_000), last)))
        }
        _ => Err(refused(ApiError::text(
            StatusCode::UNPROCESSABLE_ENTITY,
            "start to end must span 5 minutes to 30 days, and start must be before now",
        ))),
    }
}

/// Python's `int(at.timestamp())`: whole seconds since the epoch, cut toward zero.
fn whole_seconds(at: DateTime<Utc>) -> i64 {
    let seconds = at.timestamp();
    if seconds < 0 && at.timestamp_subsec_nanos() > 0 {
        seconds + 1
    } else {
        seconds
    }
}

/// A window that ends at `end` (`MonitorService.get_timeseries`): it ends at the check before
/// `end` instead, a multiple of the cadence in Unix seconds, and keeps its start, losing what lies
/// after that check but never shorter than a minute. When no check falls inside the window, it is
/// kept as asked, ending at `end`. Without a length (the default), it ends at that check.
fn window_at_check(end: DateTime<Utc>, window_seconds: Option<i64>, cadence: i64) -> Window {
    let stamp = whole_seconds(end);
    let past_check = stamp.rem_euclid(cadence.max(1));
    let check = DateTime::from_timestamp(stamp - past_check, 0).unwrap_or(end);
    match window_seconds {
        None => (None, check),
        Some(window) if past_check >= window => (Some(window), end),
        Some(window) => (Some((window - past_check).max(60)), check),
    }
}

/// `MonitorThreshold.model_validate(monitor.threshold)` when the monitor has one.
fn chart_threshold(threshold: &Value) -> Result<Value, Refused> {
    let Some(object) = threshold.as_object().filter(|o| !o.is_empty()) else {
        return Ok(Value::Null);
    };
    let comparator = object.get("comparator").and_then(Value::as_str);
    let value = object.get("value").and_then(Value::as_f64);
    match (comparator, value) {
        (Some(comparator), Some(value))
            if ["gt", "lt", "gte", "lte", "eq", "neq"].contains(&comparator) =>
        {
            Ok(json!({"comparator": comparator, "value": value}))
        }
        _ => Err(internal("a monitor's stored threshold is not a threshold")),
    }
}

async fn timeseries(ctx: Ctx) -> Result<Response, Refused> {
    let values = v::query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    let window_seconds = values.contains_key("window_seconds").then(|| {
        v::query_int(
            &mut issues,
            "window_seconds",
            &values,
            0,
            Some(300),
            Some(30 * 86_400),
        )
    });
    let bucket_seconds = values.contains_key("bucket_seconds").then(|| {
        v::query_int(
            &mut issues,
            "bucket_seconds",
            &values,
            0,
            Some(10),
            Some(86_400),
        )
    });
    let start = body::aware_datetime_query(&mut issues, "start", &values);
    let end = body::aware_datetime_query(&mut issues, "end", &values);
    issues.finish().map_err(refused)?;
    let now = ctx.app.clock().now();
    let span = time_window(start, end, window_seconds, now)?;
    let monitoring = monitoring(&ctx)?;
    let id = ctx.param("monitor_id").to_owned();
    let Some(monitor) = monitoring.store.monitor(&id).await.map_err(internal)? else {
        return Err(refused(ApiError::text(
            StatusCode::NOT_FOUND,
            "Monitor not found",
        )));
    };
    let telemetry = telemetry(&ctx)?;
    let cadence = if monitor.cadence_seconds == 0 {
        60
    } else {
        monitor.cadence_seconds
    };
    // With a start or an end, the window ends at the check before its end.
    let (window_seconds, end) = match span {
        Some((window_seconds, end)) => {
            let (window_seconds, end) = window_at_check(end, window_seconds, cadence);
            (window_seconds, Some(end))
        }
        None => (window_seconds, None),
    };
    let window = window_seconds.unwrap_or_else(|| {
        let evaluation = if monitor.evaluation_window_seconds == 0 {
            300
        } else {
            monitor.evaluation_window_seconds
        };
        (evaluation * 2).max(3600)
    });
    let mut bucket = bucket_seconds.unwrap_or(cadence);
    let threshold = chart_threshold(&monitor.threshold)?;
    // A window with an end reads the firings that overlap it; one without, the newest firings,
    // and keeps those that ended in the last `window` seconds or are open.
    let (stored, cutoff) = match end {
        Some(end) => {
            let cutoff = end - Duration::seconds(window);
            let stored = monitoring
                .store
                .overlapping_firings(&id, cutoff, end, CHART_FIRINGS)
                .await
                .map_err(internal)?;
            (stored, cutoff)
        }
        None => {
            let stored = monitoring
                .store
                .monitor_firings(&id, CHART_FIRINGS, 0)
                .await
                .map_err(internal)?;
            (stored, now - Duration::seconds(window))
        }
    };
    let firings = chart_firings(&stored, cutoff);
    let failed = |message: String, bucket: i64| {
        json!({
            "buckets": [], "firings": firings, "threshold": threshold,
            "bucketSeconds": bucket, "windowSeconds": window, "cadenceSeconds": cadence,
            "queryError": message, "unitLabel": null, "groups": [], "groupsTruncated": 0,
        })
    };
    let source = {
        let checked = checks::QueryEntity::of(&monitor);
        match chart_source(&checked) {
            Ok(Ok(doc)) => doc,
            Ok(Err(error)) => return Ok(json_response(StatusCode::OK, &failed(error, bucket))),
            Err(Chart::NotBuilt(why)) => return Err(not_built_history(why)),
            Err(Chart::Raised(error)) => return Err(internal(error)),
        }
    };
    let budget = history_points(&source);
    if window > bucket * budget {
        bucket = cadence * ((window as f64 / (budget * cadence) as f64).ceil() as i64).max(1);
    }
    let points = (window / bucket).max(1);
    let end = end.unwrap_or_else(|| floor_to(now, cadence));
    let bands = stored_bands(&monitoring, &monitor.id, &monitor.source_config)
        .await
        .map_err(internal)?;
    let history =
        match condition_history(&ctx, &telemetry, &source, end, bucket, points, bands).await? {
            Ok(history) => history,
            Err(error) => return Ok(json_response(StatusCode::OK, &failed(error, bucket))),
        };
    let keys = monitor.group_by_keys.clone();
    let series = match condition_series(&history, &keys) {
        Ok(series) => series,
        Err(error) => return Ok(json_response(StatusCode::OK, &failed(error, bucket))),
    };
    let unit = unit_label(&source)?;
    let point = |(at, value, _, _): &SeriesPoint| json!({"at": format_datetime(at), "value": number(*value)});
    let mut answer = json!({
        "buckets": [], "firings": firings, "threshold": threshold, "bucketSeconds": bucket,
        "windowSeconds": window, "cadenceSeconds": cadence, "queryError": null,
        "unitLabel": unit, "groups": [], "groupsTruncated": 0,
    });
    if keys.is_empty() {
        let only = ungrouped_series(&series, &history);
        answer["buckets"] = Value::Array(only.iter().map(point).collect());
        return Ok(json_response(StatusCode::OK, &answer));
    }
    let mut ranked = series;
    ranked.sort_by(|(a_id, a), (b_id, b)| {
        let breaches = |points: &[SeriesPoint]| points.iter().filter(|p| p.2).count();
        let latest = |points: &[SeriesPoint]| {
            points
                .iter()
                .filter(|p| p.2)
                .map(|p| p.0.timestamp_micros())
                .max()
                .unwrap_or(0)
        };
        breaches(b)
            .cmp(&breaches(a))
            .then(latest(b).cmp(&latest(a)))
            .then(a_id.cmp(b_id))
    });
    let total = ranked.len();
    answer["groups"] = Value::Array(
        ranked
            .iter()
            .take(GROUP_CAP)
            .map(|(identity, points)| {
                json!({
                    "groupDimensions": dimensions(&keys, identity),
                    "buckets": points.iter().map(point).collect::<Vec<_>>(),
                })
            })
            .collect(),
    );
    answer["groupsTruncated"] = json!(total.saturating_sub(GROUP_CAP));
    Ok(json_response(StatusCode::OK, &answer))
}

/// Why a chart's source can't be checked.
enum Chart {
    NotBuilt(NotBuilt),
    Raised(String),
}

/// `monitor_condition_source(monitor)` for a chart, with its text checks: the condition, or its
/// definition error (`Monitor definition does not compile: ...`).
fn chart_source(query: &checks::QueryEntity) -> Result<Result<Monitor, String>, Chart> {
    let config = to_ql(&query.source_config);
    let threshold = to_ql(&query.threshold);
    let row = struct_ql::monitor_presets::MonitorRow {
        source_type: &query.source_type,
        source_config: &config,
        threshold: &threshold,
        evaluation_window_seconds: Some(query.evaluation_window_seconds),
        cadence_seconds: Some(query.cadence_seconds),
        group_by_keys: &query.group_by_keys,
    };
    let doc = match struct_ql::monitor_presets::monitor_condition_source(row) {
        Ok(source) => source.document,
        Err(error) if error.raised.is_some() => {
            let class = error.raised.clone().unwrap_or_default();
            return Err(Chart::Raised(format!("{class}: {}", error.text())));
        }
        Err(error) => {
            return Ok(Err(format!(
                "Monitor definition does not compile: {}",
                error.text()
            )))
        }
    };
    let parser = check::parser();
    match struct_monitors::monitor_conditions::text_checks(&doc, &*parser) {
        struct_monitors::monitor_conditions::TextChecks::Pass => Ok(Ok(doc)),
        struct_monitors::monitor_conditions::TextChecks::DoesNotCompile(text) => {
            Ok(Err(format!("Monitor definition does not compile: {text}")))
        }
        struct_monitors::monitor_conditions::TextChecks::Unsupported(refusal) => {
            let feature = struct_monitors::monitor_conditions::not_ported(&refusal);
            Err(Chart::NotBuilt(NotBuilt(feature)))
        }
    }
}

/// `condition_value_unit`: the unit of what a single-leaf detect compares.
fn unit_label(doc: &Monitor) -> Result<Value, Refused> {
    match condition_value_unit(doc, &*check::parser()) {
        Ok(unit) => Ok(unit.map_or(Value::Null, Value::String)),
        Err(Fail::Refused(refusal)) => Err(not_built_history(NotBuilt(refusal.to_string()))),
        Err(other) => Err(internal(format_args!("a value's unit: {other:?}"))),
    }
}

// ── The preview ──

/// `_condition_for_duration`: would-have-fired at each point, as the state machine moves. A missing
/// point neither clears a pending start nor recovers a firing; a breach must hold `for_seconds`.
fn for_duration(points: &[SeriesPoint], for_seconds: i64) -> Vec<bool> {
    let mut pending: Option<DateTime<Utc>> = None;
    let mut firing = false;
    points
        .iter()
        .map(|(at, _, breached, missing)| {
            if !missing {
                if *breached {
                    let since = *pending.get_or_insert(*at);
                    firing = firing
                        || (*at - since).num_microseconds().unwrap_or(i64::MAX)
                            >= for_seconds.saturating_mul(1_000_000);
                } else {
                    pending = None;
                    firing = false;
                }
            }
            firing
        })
        .collect()
}

/// A preview's buckets and their summary (`_condition_preview_buckets`, `_build_summary`).
struct Walked {
    buckets: Vec<Value>,
    runs: i64,
    longest_seconds: i64,
    most_recent: Option<DateTime<Utc>>,
}

fn walk(points: &[SeriesPoint], for_seconds: i64, bucket_seconds: i64) -> Walked {
    let fired = for_duration(points, for_seconds);
    let (mut runs, mut longest, mut current, mut in_run) = (0i64, 0i64, 0i64, false);
    let mut most_recent = None;
    let mut buckets = Vec::with_capacity(points.len());
    for ((at, value, breached, _), would_fire) in points.iter().zip(fired) {
        buckets.push(json!({
            "at": format_datetime(at), "value": number(*value),
            "breached": breached, "wouldHaveFired": would_fire,
        }));
        if would_fire {
            if !in_run {
                in_run = true;
                runs += 1;
            }
            current += 1;
            most_recent = Some(*at);
            longest = longest.max(current);
        } else {
            in_run = false;
            current = 0;
        }
    }
    Walked {
        buckets,
        runs,
        longest_seconds: longest * bucket_seconds,
        most_recent,
    }
}

fn summary(
    runs: i64,
    longest_seconds: i64,
    most_recent: Option<DateTime<Utc>>,
    groups: (i64, i64, i64),
) -> Value {
    json!({
        "wouldHaveFiredCount": runs,
        "longestFiringSeconds": longest_seconds,
        "mostRecentFiringAt": most_recent.as_ref().map(format_datetime),
        "groupsThatFired": groups.0,
        "totalGroups": groups.1,
        "groupsTruncated": groups.2,
    })
}

/// A preview that answers with its error, as the hosted backtest answers one that couldn't run.
fn preview_failed(message: String, bucket_seconds: i64, window_seconds: i64) -> Response {
    json_response(
        StatusCode::OK,
        &json!({
            "buckets": [], "summary": summary(0, 0, None, (0, 0, 0)),
            "query": {"sql": "", "error": message}, "unitLabel": null, "groups": [], "plans": [],
            "notes": [], "planReport": null, "replay": null,
            "bucketSeconds": bucket_seconds, "windowSeconds": window_seconds,
        }),
    )
}

/// The anomaly replay's budget: the hosted preview's 60 seconds, but never past this request's own
/// deadline less the seconds kept for the answer, in whole seconds. The hosted preview gives its
/// replay a fresh 60 seconds after its history, as it has no request limit; here a replay that
/// would outlast the request is cut short and answered in `replay.error` with the seconds it had,
/// rather than the whole preview being answered `503` by the router.
fn replay_budget(request_deadline: tokio::time::Instant) -> f64 {
    let left = request_deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .as_secs_f64()
        - PREVIEW_ANSWER_SECONDS;
    replay::ANOMALY_REPLAY_BUDGET_SECONDS.min(left.max(0.0).floor())
}

/// What a preview checks of the condition it admitted before it runs it, as a save does: what
/// Struct can't check in it (`checks::unrunnable`), then the policy limits.
async fn limits(
    ctx: &Ctx,
    monitoring: &Monitoring,
    admitted: &AdmittedCondition,
) -> Result<(), Refused> {
    if let Some(problem) = checks::unrunnable(&ctx.app, admitted)? {
        return Err(invalid_condition(vec![problem]));
    }
    let problems = checks::limit_problems(&ctx.app, monitoring, &admitted.source_config).await?;
    if problems.is_empty() {
        Ok(())
    } else {
        Err(invalid_condition(problems))
    }
}

async fn preview(ctx: Ctx) -> Result<Response, Refused> {
    // When the router stops this request (`Limits::request_timeout`, 60 seconds unless set).
    let request_deadline = tokio::time::Instant::now() + ctx.request_timeout;
    let input = body::preview_body(ctx.body.as_ref()).map_err(refused)?;
    let monitoring = monitoring(&ctx)?;
    // What the preview checks, as a save admits it, then what the backtest runs.
    let (source_config, cadence, keys) = if input.source_type == "template" {
        let threshold = input.threshold.clone().unwrap_or(Value::Null);
        let window = input.evaluation_window_seconds.unwrap_or_default();
        // A template the catalog doesn't list is refused before its form is expanded, as the
        // language refuses a template it has no condition form for.
        if let Some(why) =
            condition::unoffered_template(ctx.app.monitor_catalog(), &input.source_config)
        {
            return Ok(preview_failed(why, 0, 0));
        }
        if let Some(raised) = template_raises(&input, &threshold, window) {
            return Err(internal(raised));
        }
        match condition::template_condition(
            &input.source_config,
            &threshold,
            window,
            input.cadence_seconds,
            &input.group_by_keys,
        ) {
            Ok(expanded) => {
                limits(&ctx, &monitoring, &expanded).await?;
                (
                    expanded.source_config.clone(),
                    expanded.cadence_seconds,
                    expanded.group_by_keys.clone(),
                )
            }
            // The backtest answers the refusal in `query.error`.
            Err(why) => return Ok(preview_failed(why, 0, 0)),
        }
    } else {
        let admitted = condition::admit_condition(&input.source_config).map_err(|lines| {
            let named_sets = ctx
                .app
                .telemetry()
                .map(|telemetry| telemetry.named_sets())
                .unwrap_or_default();
            invalid_condition(condition::presented(
                ctx.app.monitor_catalog(),
                named_sets,
                lines,
            ))
        })?;
        condition::check_condition_fields(
            &admitted,
            input.evaluation_window_seconds,
            input.cadence_seconds,
            &input.group_by_keys,
            None,
            None,
        )
        .map_err(invalid_condition)?;
        limits(&ctx, &monitoring, &admitted).await?;
        (
            input.source_config.clone(),
            admitted.cadence_seconds,
            admitted.group_by_keys.clone(),
        )
    };
    let doc = match history_source(&source_config).map_err(not_built_history)? {
        Ok(doc) => doc,
        Err(error) => return Ok(preview_failed(error, 0, 0)),
    };
    let telemetry = telemetry(&ctx)?;
    let bucket = cadence;
    let points = history_points(&doc);
    let window = bucket * points;
    let end = floor_to(ctx.app.clock().now(), bucket);
    // The whole answer fits the history's budget: the plans' estimates get what it left.
    let answer = Deadline::new(shared_clock(&ctx.app), CHECK_BUDGET_SECONDS);
    let history = match condition_history(&ctx, &telemetry, &doc, end, bucket, points, None).await?
    {
        Ok(history) => history,
        Err(error) => return Ok(preview_failed(error, bucket, window)),
    };
    let series = match condition_series(&history, &keys) {
        Ok(series) => series,
        Err(error) => return Ok(preview_failed(error, bucket, window)),
    };
    let Some((_, latest)) = history.last() else {
        return Err(internal("a history without points"));
    };
    let parser = check::parser();
    let catalog = telemetry.rollup_catalog().await;
    let end_at =
        timestamp(end).ok_or_else(|| internal("the end is outside the times a check reads"))?;
    let routes = match route_monitor_in(
        &doc,
        end_at,
        Some(&catalog),
        None,
        &*parser,
        &telemetry.scope().words,
    ) {
        Ok(routes) => routes,
        Err(Fail::Refused(refusal)) => {
            return Err(not_built_history(NotBuilt(refusal.to_string())))
        }
        Err(other) => {
            return Err(internal(format_args!(
                "routing a monitor failed: {other:?}"
            )))
        }
    };
    let named_sets = named_sets::of_queries(
        telemetry.named_sets(),
        &doc.queries,
        ctx.app.clock().now(),
        &*parser,
    )
    .map_err(|reason| not_built_history(NotBuilt(reason)))?;
    let estimates = estimate_monitor(
        shared_clock(&ctx.app),
        &telemetry,
        &doc,
        end_at,
        MonitorStatementOptions {
            scope: telemetry.scope().clone(),
            rollups: Some(Routing {
                catalog: catalog.clone(),
                now: end_at,
            }),
            named_sets: named_sets.clone(),
        },
        parser.clone(),
        ESTIMATE_BUDGET_SECONDS.min(answer.remaining() - PREVIEW_ANSWER_SECONDS),
    )
    .await
    .map_err(|refusal| not_built_history(NotBuilt(refusal.to_string())))?;
    let rows: Vec<(String, Option<i64>)> = estimates
        .into_iter()
        .filter_map(|(name, estimate)| estimate.map(|e| (name, Some(e.rows))))
        .collect();
    let plans = with_estimates(&latest.plans, &rows);
    let segments: Vec<(String, Vec<struct_ql::compile::backend::Segment>)> = routes
        .iter()
        .map(|route| (route.query.clone(), route.segments.clone()))
        .collect();
    let notes: Vec<Value> = latest
        .notes
        .iter()
        .map(|note| serde_json::to_value(note).unwrap_or(Value::Null))
        .collect();
    let replay = replay::anomaly_replay(
        &telemetry,
        shared_clock(&ctx.app),
        &doc,
        end,
        catalog,
        named_sets,
        parser,
        ReplayConfig {
            budget_seconds: replay_budget(request_deadline),
            ..ReplayConfig::default()
        },
    )
    .await;
    let mut answer = json!({
        "buckets": [], "summary": summary(0, 0, None, (0, 0, 0)),
        "query": {"sql": "", "error": null},
        "unitLabel": unit_label(&doc)?,
        "groups": [],
        "plans": plans.iter().map(|plan| json!({
            "query": plan.query, "source": plan.source,
            "estimatedRows": plan.estimated_rows, "reason": plan.reason,
        })).collect::<Vec<_>>(),
        "notes": notes,
        "planReport": plan_report(&plans, &segments),
        "replay": replay,
        "bucketSeconds": bucket,
        "windowSeconds": window,
    });
    if keys.is_empty() {
        let walked = walk(
            &ungrouped_series(&series, &history),
            input.for_seconds,
            bucket,
        );
        answer["summary"] = summary(
            walked.runs,
            walked.longest_seconds,
            walked.most_recent,
            (0, 0, 0),
        );
        answer["buckets"] = Value::Array(walked.buckets);
        return Ok(json_response(StatusCode::OK, &answer));
    }
    let mut groups: Vec<(Vec<String>, Walked)> = series
        .iter()
        .map(|(identity, points)| (identity.clone(), walk(points, input.for_seconds, bucket)))
        .collect();
    groups.sort_by(|(a_id, a), (b_id, b)| {
        b.runs
            .cmp(&a.runs)
            .then(b.longest_seconds.cmp(&a.longest_seconds))
            .then(a_id.cmp(b_id))
    });
    let total = groups.len() as i64;
    answer["summary"] = summary(
        groups.iter().map(|(_, g)| g.runs).sum(),
        groups
            .iter()
            .map(|(_, g)| g.longest_seconds)
            .max()
            .unwrap_or(0),
        groups.iter().filter_map(|(_, g)| g.most_recent).max(),
        (
            groups.iter().filter(|(_, g)| g.runs > 0).count() as i64,
            total,
            (total - GROUP_CAP as i64).max(0),
        ),
    );
    answer["groups"] = Value::Array(
        groups
            .into_iter()
            .take(GROUP_CAP)
            .map(|(identity, walked)| {
                json!({
                    "groupDimensions": dimensions(&keys, &identity),
                    "buckets": walked.buckets,
                    "summary": summary(walked.runs, walked.longest_seconds, walked.most_recent, (0, 0, 0)),
                })
            })
            .collect(),
    );
    Ok(json_response(StatusCode::OK, &answer))
}

/// What `template_condition` raises instead of refusing a template's form (its class and text),
/// which the hosted route answers with a 500.
fn template_raises(input: &body::PreviewMonitor, threshold: &Value, window: i64) -> Option<String> {
    let config = to_ql(&input.source_config);
    let limit = to_ql(threshold);
    let form = struct_ql::monitor_presets::TemplateForm {
        source_config: &config,
        threshold: &limit,
        evaluation_window_seconds: Some(window),
        cadence_seconds: input.cadence_seconds,
        group_by_keys: &input.group_by_keys,
    };
    match struct_ql::monitor_presets::template_condition(form) {
        Err(error) if error.raised.is_some() => Some(format!(
            "{}: {}",
            error.raised.clone().unwrap_or_default(),
            error.text()
        )),
        _ => None,
    }
}

// ── Entry points ──

fn run(
    future: impl std::future::Future<Output = Result<Response, Refused>> + Send + 'static,
) -> HandlerFuture {
    Box::pin(async move { Ok(future.await.unwrap_or_else(|answer| answer)) })
}

pub(crate) fn preview_monitor(ctx: Ctx) -> HandlerFuture {
    run(preview(ctx))
}

pub(crate) fn monitor_timeseries(ctx: Ctx) -> HandlerFuture {
    run(timeseries(ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + minute * 60, 0).unwrap()
    }

    #[test]
    fn a_breach_fires_once_it_has_held_for_its_duration() {
        let points: Vec<SeriesPoint> = vec![
            (at(0), Some(1.0), true, false),
            (at(1), None, false, true),
            (at(2), Some(1.0), true, false),
            (at(3), Some(0.0), false, false),
            (at(4), Some(1.0), true, false),
        ];
        assert_eq!(
            for_duration(&points, 120),
            vec![false, false, true, false, false]
        );
        assert_eq!(
            for_duration(&points, 0),
            vec![true, true, true, false, true]
        );
        let walked = walk(&points, 0, 60);
        assert_eq!(
            (walked.runs, walked.longest_seconds, walked.most_recent),
            (2, 180, Some(at(4)))
        );
    }

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn a_window_ends_at_the_check_before_its_end_and_keeps_its_start() {
        // Check both ends of the window against a fixed clock.
        let now = utc("2026-12-08T12:00:00Z");
        assert_eq!(
            window_at_check(now + Duration::seconds(299), Some(3600), 300),
            (Some(3600 - 299), now)
        );
        let six_hours = 6 * 3600;
        assert_eq!(
            window_at_check(utc("2026-12-01T16:00:00Z"), Some(six_hours), six_hours),
            (Some(2 * 3600), utc("2026-12-01T12:00:00Z"))
        );
        // No check inside the window: kept as asked, ending at `end` itself.
        let end = utc("2026-12-01T11:00:00.123456Z");
        assert_eq!(
            window_at_check(end, Some(3600), six_hours),
            (Some(3600), end)
        );
        // Cut below a minute: a minute is kept. Without a length, only the end moves.
        assert_eq!(
            window_at_check(utc("2026-12-01T12:04:30Z"), Some(300), 3600),
            (Some(60), utc("2026-12-01T12:00:00Z"))
        );
        assert_eq!(
            window_at_check(utc("2026-12-01T12:07:30Z"), None, 300),
            (None, utc("2026-12-01T12:05:00Z"))
        );
    }

    #[test]
    fn whole_seconds_are_cut_toward_zero_as_python_s_int_cuts_them() {
        assert_eq!(whole_seconds(utc("1970-01-01T00:00:01.5Z")), 1);
        assert_eq!(whole_seconds(utc("1969-12-31T23:59:59.5Z")), 0);
        assert_eq!(whole_seconds(utc("1969-12-31T23:59:59Z")), -1);
    }

    #[test]
    fn a_window_from_start_spans_five_minutes_to_thirty_days() {
        let now = utc("2026-12-03T14:02:30Z");
        let at = |text: &str| Some(utc(text));
        assert_eq!(time_window(None, None, Some(3600), now).ok(), Some(None));
        // `end` after now reads as now; `start` alone runs to now.
        assert_eq!(
            time_window(None, at("2026-12-03T18:00:00Z"), None, now).ok(),
            Some(Some((None, now)))
        );
        assert_eq!(
            time_window(at("2026-12-03T12:00:00Z"), None, None, now).ok(),
            Some(Some((Some(7350), now)))
        );
        // Whole seconds of the span, cut down.
        let end = utc("2026-12-03T11:00:00.999999Z");
        assert_eq!(
            time_window(at("2026-12-03T10:00:00Z"), Some(end), None, now).ok(),
            Some(Some((Some(3600), end)))
        );
        let refused = |start: &str, end: Option<&str>, window: Option<i64>| {
            time_window(Some(utc(start)), end.map(utc), window, now)
                .err()
                .map(|answer| answer.status().as_u16())
        };
        assert_eq!(refused("2026-12-03T11:00:00Z", None, Some(3600)), Some(422));
        assert_eq!(
            refused(
                "2026-12-03T11:00:00Z",
                Some("2026-12-03T11:04:59.999999Z"),
                None
            ),
            Some(422)
        );
        assert_eq!(
            refused("2026-12-03T11:00:00Z", Some("2026-12-03T11:05:00Z"), None),
            None
        );
        assert_eq!(
            refused("2026-11-03T12:00:00Z", Some("2026-12-03T12:00:00Z"), None),
            None
        );
        assert_eq!(
            refused(
                "2026-11-03T11:59:59.999999Z",
                Some("2026-12-03T12:00:00Z"),
                None
            ),
            Some(422)
        );
        assert_eq!(refused("2026-12-03T15:00:00Z", None, None), Some(422));
    }

    #[test]
    fn points_end_on_a_cadence_and_shrink_with_queries() {
        assert_eq!(floor_to(at(0) + Duration::seconds(299), 300), at(0));
        assert_eq!(floor_to(at(7) + Duration::milliseconds(500), 300), at(5));
        let mut doc = struct_ql::Monitor::from_json(
            &struct_ql::Json::parse(
                r#"{"version": "struct-condition/1", "kind": "monitor", "window": "5m",
                "cadence": "1m", "queries": [{"name": "A", "signal": "traces",
                "aggregation": "count()"}], "detect": {"kind": "threshold", "on": "A",
                "op": ">", "value": 1}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(history_points(&doc), 60);
        let query = doc.queries[0].clone();
        doc.queries = (0..6).map(|_| query.clone()).collect();
        assert_eq!(history_points(&doc), 20);
    }
}
