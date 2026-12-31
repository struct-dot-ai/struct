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
//!
//! A preview of a condition that was admitted (a template's form that expanded) also answers the
//! alert card the monitor would post (`cardPreview`, `MonitorService._build_card_preview`), drawn by
//! the alert templates (`struct_alerts::preview`) for the group the history picks
//! (`_pick_preview_sample`), or with illustrative values when the history measured nothing or
//! failed, with what the installation's metric catalog says of the metrics it reads
//! (`resolve_metric_display`, [`card_labels`]). A template that can't expand answers
//! `cardPreview: null`.
//!
//! The alert cards read their charts here too: the live chart ([`chart_series`]), the same per
//! group ([`group_chart_series`]), and an anomaly's points and bands ([`band_evidence`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, Utc};
use futures_util::stream::{self, StreamExt};
use http::StatusCode;
use serde::Serialize;
use serde_json::{json, Value};
use struct_alerts::preview::{self as alerts_preview, CardPreview, PreviewInput, PreviewSample};
use struct_alerts::seams::{no_metric_display, MetricDisplay, MetricLabel};
use struct_monitors::monitor_evaluation_service::condition_query_error;
use struct_monitors::monitor_results::{finite_value, MAX_RESULT_GROUPS};
use struct_ql::compile::runner::LookedUpType;
use struct_ql::errors::Fail;
use struct_ql::estimate::MonitorStatementOptions;
use struct_ql::interfaces::GroupResult;
use struct_ql::json::Json;
use struct_ql::monitor_conditions::{condition_value_unit, decode_condition_source};
use struct_ql::pyfmt::{format_g, strip};
use struct_ql::rollups::{route_monitor_in, Routing};
use struct_ql::units::standard_unit;
use struct_ql::{ConditionResult, Monitor, RowValue, Timestamp};

use super::monitors_body as body;
use super::monitors_checks::{
    self as checks, not_built, shared_clock, stored_bands, timestamp, to_ql, CHECK_BUDGET_SECONDS,
};
use super::monitors_condition::{self as condition, AdmittedCondition};
use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::store::monitoring::{FiringRecord, Monitoring, STATE_PENDING};
use crate::store::telemetry::catalog::{self, CatalogError, CatalogMetric};
use crate::store::telemetry::check::{self, Budget, Inputs, NotBuilt, Ran};
use crate::store::telemetry::estimate::{estimate_monitor, plan_report, with_estimates, Deadline};
use crate::store::telemetry::replay::{self, ReplayConfig};
use crate::store::telemetry::{named_sets, room, Telemetry};
use crate::time::format_datetime;
use crate::validation::{self as v, Issues};
use crate::App;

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
/// How long the card's metric catalog may take at most (`resolve_metric_display`'s
/// `budget_seconds`).
const CARD_CATALOG_SECONDS: f64 = 2.0;
/// The most groups an answer lists; the quietest are left out.
const GROUP_CAP: usize = 100;
/// The firings a chart reads, newest first.
const CHART_FIRINGS: u64 = 200;

type Refused = Response;

fn refused(error: ApiError) -> Refused {
    error.into_response()
}

fn monitoring(app: &App) -> Result<Monitoring, Refused> {
    app.monitoring().cloned().ok_or_else(|| {
        tracing::error!("monitoring is not configured: the server was built without its stores");
        refused(ApiError::internal())
    })
}

fn telemetry(app: &App) -> Result<Telemetry, Refused> {
    app.telemetry().cloned().ok_or_else(|| {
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
    app: &App,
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
        app.clock().now(),
        &*check::parser(),
    )
    .map_err(|reason| not_built_history(NotBuilt(reason)))?;
    let catalog = telemetry.rollup_catalog().await;
    let now = checks::now(app)?;
    let clock = shared_clock(app);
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
    let id = ctx.param("monitor_id").to_owned();
    let answer = chart(&ctx.app, &id, window_seconds, bucket_seconds, span, now).await?;
    Ok(json_response(StatusCode::OK, &answer))
}

/// The live chart of the saved monitor `monitor_id` as `GET /monitors/{monitor_id}/timeseries`
/// answers it with `window_seconds` and `bucket_seconds` (each the route's default when `None`), and
/// no `start` or `end`: its JSON, or the HTTP status the route would refuse with. Struct's alert card
/// draws its chart from it, as the hosted card draws its chart from `get_timeseries`.
pub async fn chart_series(
    app: &App,
    monitor_id: &str,
    window_seconds: Option<i64>,
    bucket_seconds: Option<i64>,
) -> Result<Value, u16> {
    let window_ok = window_seconds.is_none_or(|w| (300..=30 * 86_400).contains(&w));
    let bucket_ok = bucket_seconds.is_none_or(|b| (10..=86_400).contains(&b));
    if !(window_ok && bucket_ok) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY.as_u16());
    }
    let now = app.clock().now();
    chart(app, monitor_id, window_seconds, bucket_seconds, None, now)
        .await
        .map_err(|refused| refused.status().as_u16())
}

/// The live chart of the saved monitor `monitor_id` per group, as `GET /monitors/{monitor_id}/timeseries`
/// answers it with `end` alone (none: neither `start` nor `end`): the default window, ending at the
/// check before `end` (a time after now read as now). Its JSON, or the HTTP status the route would
/// refuse with. A roll-up alert card reads its groups from it, as the hosted card reads them from
/// `get_timeseries` with `end`.
pub async fn group_chart_series(
    app: &App,
    monitor_id: &str,
    end: Option<DateTime<Utc>>,
) -> Result<Value, u16> {
    let now = app.clock().now();
    let span = time_window(None, end, None, now).map_err(|refused| refused.status().as_u16())?;
    chart(app, monitor_id, None, None, span, now)
        .await
        .map_err(|refused| refused.status().as_u16())
}

/// How far back an anomaly card's chart reads before the latest check, how long before the firing
/// opened it starts when that is earlier, and how far back it reads at most.
const BAND_CONTEXT_SECONDS: i64 = 3 * 3600;
const BAND_LEAD_SECONDS: i64 = 3600;
const BAND_MOST_SECONDS: i64 = 12 * 3600;

/// What an anomaly monitor's alert card draws its chart from, as the hosted card reads it
/// (`CardSeries.band_evidence`): the firing's group's per-minute points over [`band_window`] and
/// the group's bands stored for the monitor's current condition, for the hours shown and one either
/// side. Its JSON: `kind` (`band`), `window` (start and end), `series` ([`encode_points`]), `bands`
/// (`[slot, center, spread]` by slot) and `model`. The saved monitor `monitor_id` is read as stored;
/// one whose condition isn't a single anomaly in aggregate mode answers an empty object. `group` is
/// the firing's group, `started_at` when it opened and `end` the latest check it is read for. The
/// reads stop at `budget_seconds`; the error says why nothing was read.
pub async fn band_evidence(
    app: &App,
    monitor_id: &str,
    group: &[(String, Value)],
    started_at: DateTime<Utc>,
    end: DateTime<Utc>,
    budget_seconds: f64,
) -> Result<Value, String> {
    let monitoring = app.monitoring().ok_or("monitoring is not configured")?;
    let telemetry = app.telemetry().ok_or("telemetry is not configured")?;
    let monitor = monitoring
        .store
        .monitor(monitor_id)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("the monitor is gone")?;
    if monitor.source_type != "condition" {
        return Ok(json!({}));
    }
    let Ok(source) = decode_condition_source(&to_ql(&monitor.source_config)) else {
        return Ok(json!({}));
    };
    let doc = source.document;
    if doc.mode != "aggregate" || !matches!(doc.detect, struct_ql::contract::Detect::Anomaly(_)) {
        return Ok(json!({}));
    }
    let key = firing_group_key(group)?;
    let (start, read_end, shown_end) = band_window(started_at, end);
    let hours = (shown_end - start).num_seconds() / 3600 + 2;
    let wanted: Vec<i64> = (-1..hours)
        .filter_map(|hour| timestamp(start + Duration::hours(hour)))
        .map(struct_ql::anomaly::hour_of_week)
        .collect();
    let stored = stored_bands(monitoring, &monitor.id, &monitor.source_config).await?;
    let mut bands: Vec<_> = stored
        .unwrap_or_default()
        .into_iter()
        .filter(|band| band.group_key == key && wanted.contains(&band.slot))
        .collect();
    let model = bands.first().map(|band| band.model.clone());
    bands.sort_by_key(|band| band.slot);
    let parser = check::parser();
    let now = app.clock().now();
    let routing = Routing {
        catalog: telemetry.rollup_catalog().await,
        now: timestamp(now).ok_or("the clock is outside the times a check reads")?,
    };
    let named_sets = named_sets::of_queries(telemetry.named_sets(), &doc.queries, now, &*parser)?;
    let (Some(from), Some(to)) = (timestamp(start), timestamp(read_end)) else {
        return Err("the chart's window is outside the times a check reads".to_owned());
    };
    let points = replay::group_points(
        telemetry,
        &doc,
        from,
        to,
        &key,
        !bands.is_empty(),
        routing,
        named_sets,
        parser,
        budget_seconds,
    )
    .await?;
    let points: Vec<(DateTime<Utc>, f64)> = points
        .into_iter()
        .filter_map(|(at, value)| Some((DateTime::from_timestamp_micros(at.unix_micros())?, value)))
        .collect();
    Ok(json!({
        "kind": "band",
        "window": [iso(start), iso(shown_end)],
        "series": encode_points(&points),
        "bands": bands.iter().map(|band| json!([band.slot, band.center, band.spread])).collect::<Vec<_>>(),
        "model": model,
    }))
}

/// The firing's group as checks key it (`k1=v1|k2=v2`, the keys sorted; empty when ungrouped).
fn firing_group_key(group: &[(String, Value)]) -> Result<String, String> {
    if group.is_empty() {
        return Ok(String::new());
    }
    let mut keys = Vec::with_capacity(group.len());
    let mut values = Vec::with_capacity(group.len());
    for (key, value) in group {
        keys.push(key.clone());
        values.push(match value {
            Value::Null => RowValue::Null,
            Value::Bool(flag) => RowValue::Bool(*flag),
            Value::Number(number) => match number.as_i64() {
                Some(whole) => RowValue::Int(i128::from(whole)),
                None => RowValue::Float(number.as_f64().unwrap_or(f64::NAN)),
            },
            Value::String(text) => RowValue::Str(text.clone()),
            Value::Array(_) | Value::Object(_) => {
                return Err(format!(
                    "the firing's group value for {key} isn't a single value"
                ))
            }
        });
    }
    let values: Vec<&RowValue> = values.iter().collect();
    struct_ql::compile::decode::group_key(&keys, &values)
        .map(|(key, _)| key)
        .map_err(|fail| format!("{fail:?}"))
}

/// The anomaly chart's `(start, read_end, shown_end)`: 3 hours of complete minutes up to `end`,
/// from an hour before the firing opened when that is earlier, at most 12 hours, and shown to the
/// next whole minute so the firing's mark is on the chart.
fn band_window(
    started_at: DateTime<Utc>,
    end: DateTime<Utc>,
) -> (DateTime<Utc>, DateTime<Utc>, DateTime<Utc>) {
    let read_end = floor_minute(end);
    let shown_end = if end == read_end {
        read_end
    } else {
        read_end + Duration::minutes(1)
    };
    let start = (shown_end - Duration::seconds(BAND_CONTEXT_SECONDS))
        .min(started_at - Duration::seconds(BAND_LEAD_SECONDS));
    let start = start.max(shown_end - Duration::seconds(BAND_MOST_SECONDS));
    (floor_minute(start), read_end, shown_end)
}

fn floor_minute(at: DateTime<Utc>) -> DateTime<Utc> {
    let micros = at.timestamp_micros();
    DateTime::from_timestamp_micros(micros - micros.rem_euclid(60_000_000)).unwrap_or(at)
}

/// A time as the card's evidence keeps it: ISO 8601 in UTC, with `Z`, and microseconds only when
/// it has some.
fn iso(at: DateTime<Utc>) -> String {
    if at.timestamp_subsec_micros() == 0 {
        at.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
    }
}

/// Points as the card's evidence keeps them: `{start, step, values}`, one value every `step`
/// seconds from the first point (`null` where there is none), the step the shortest gap between
/// points (60 for one point), each value rounded to 6 significant digits. `null` without a finite
/// point.
fn encode_points(points: &[(DateTime<Utc>, f64)]) -> Value {
    let mut points: Vec<(DateTime<Utc>, f64)> = points
        .iter()
        .copied()
        .filter(|(_, value)| value.is_finite())
        .collect();
    points.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return Value::Null;
    };
    let step = points
        .windows(2)
        .map(|pair| (pair[1].0 - pair[0].0).num_seconds())
        .filter(|gap| *gap > 0)
        .min()
        .unwrap_or(60);
    let start = first.0;
    let slots = usize::try_from((last.0 - start).num_seconds() / step).unwrap_or(0) + 1;
    let mut values = vec![Value::Null; slots];
    for (at, value) in &points {
        let index = usize::try_from((*at - start).num_seconds() / step).unwrap_or(0);
        if let Some(slot) = values.get_mut(index) {
            *slot = json!(format_g(*value).parse::<f64>().unwrap_or(*value));
        }
    }
    json!({"start": iso(start), "step": step, "values": values})
}

/// The chart's answer: the route's work after its query is read.
async fn chart(
    app: &App,
    id: &str,
    window_seconds: Option<i64>,
    bucket_seconds: Option<i64>,
    span: Option<Window>,
    now: DateTime<Utc>,
) -> Result<Value, Refused> {
    let monitoring = monitoring(app)?;
    let id = id.to_owned();
    let Some(monitor) = monitoring.store.monitor(&id).await.map_err(internal)? else {
        return Err(refused(ApiError::text(
            StatusCode::NOT_FOUND,
            "Monitor not found",
        )));
    };
    let telemetry = telemetry(app)?;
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
            Ok(Err(error)) => return Ok(failed(error, bucket)),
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
        match condition_history(app, &telemetry, &source, end, bucket, points, bands).await? {
            Ok(history) => history,
            Err(error) => return Ok(failed(error, bucket)),
        };
    let keys = monitor.group_by_keys.clone();
    let series = match condition_series(&history, &keys) {
        Ok(series) => series,
        Err(error) => return Ok(failed(error, bucket)),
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
        return Ok(answer);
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
    Ok(answer)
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

// ── The card ──

/// `MonitorCardPreview` as the hosted route writes it: every field, in its order, with `note` and
/// `suggestedPresentation` `null` and `links` empty when the card has none, and the suggested
/// block's keys in the order the alert templates keep them, Python's. Written by its own type, so
/// it keeps that order in this server's build too, where a `Value` sorts keys.
#[derive(Debug, Serialize)]
struct CardPreviewBody {
    heading: String,
    headline: String,
    byline: String,
    note: Option<String>,
    links: Vec<CardLinkBody>,
    warnings: Vec<String>,
    #[serde(rename = "suggestedPresentation")]
    suggested_presentation: Option<Json>,
}

#[derive(Debug, Serialize)]
struct CardLinkBody {
    label: String,
    url: String,
}

impl From<CardPreview> for CardPreviewBody {
    fn from(card: CardPreview) -> Self {
        Self {
            heading: card.heading,
            headline: card.headline,
            byline: card.byline,
            note: card.note,
            links: card
                .links
                .into_iter()
                .map(|link| CardLinkBody {
                    label: link.label,
                    url: link.url,
                })
                .collect(),
            warnings: card.warnings,
            suggested_presentation: card.suggested_presentation,
        }
    }
}

/// What a preview's card is drawn from besides what its history measured, as the hosted
/// `_build_card_preview` has it: the admitted document (a template's form as its preset's
/// condition), the window its fields give, and the request's name and severity; and, read just
/// before the card is drawn, what the installation's metric catalog says of the document's metrics
/// ([`card_labels`]). No group nouns but the alert templates' own are given.
struct CardSource {
    /// `None` only when the admitted source does not decode again, which admission lets none do.
    doc: Option<Monitor>,
    window_seconds: i64,
    /// `req.name or ""`.
    name: String,
    /// `req.severity or "warning"`.
    severity: String,
}

impl CardSource {
    fn new(admitted: &AdmittedCondition, input: &body::PreviewMonitor) -> Self {
        let doc = decode_condition_source(&to_ql(&admitted.source_config))
            .ok()
            .map(|source| source.document);
        Self {
            doc,
            window_seconds: admitted.evaluation_window_seconds,
            name: input.name.clone().unwrap_or_default(),
            severity: input
                .severity
                .clone()
                .unwrap_or_else(|| "warning".to_owned()),
        }
    }

    /// `render_card_preview` for `sample`, with `labels` as what the metric catalog says of the
    /// document's metrics, or `None` where the hosted rendering raises: the hosted route then logs
    /// a warning and answers `cardPreview: null`, as the card is advisory and never fails a
    /// preview.
    fn card(&self, sample: &PreviewSample, labels: &MetricDisplay) -> Option<CardPreviewBody> {
        let Some(doc) = &self.doc else {
            tracing::warn!(
                "monitor preview card_preview failed: the admitted source did not decode"
            );
            return None;
        };
        let nouns = BTreeMap::new();
        let input = PreviewInput {
            name: &self.name,
            severity: &self.severity,
            sample,
            window_seconds: Some(self.window_seconds),
            metric_display: labels,
            extra_nouns: &nouns,
        };
        match alerts_preview::render_card_preview(doc, &input, &*check::parser()) {
            Some(card) => Some(CardPreviewBody::from(card)),
            None => {
                tracing::warn!("monitor preview card_preview failed: the card has no answer");
                None
            }
        }
    }

    /// [`CardSource::card`] for `sample`, with what the metric catalog says of the document's
    /// metrics, read now, within what is left of the request's time ([`card_labels`]), as the
    /// hosted route reads it after its history.
    async fn drawn(
        &self,
        telemetry: Option<&Telemetry>,
        request_deadline: tokio::time::Instant,
        sample: &PreviewSample,
    ) -> Option<CardPreviewBody> {
        let labels = match &self.doc {
            Some(doc) => card_labels(telemetry, doc, request_deadline).await,
            None => no_metric_display(),
        };
        self.card(sample, &labels)
    }
}

/// The time the card's metric catalog has: the hosted 2 seconds, but never the answer's own
/// 2 seconds at the end of this request's time; none once only those are left.
fn card_catalog_budget(request_deadline: tokio::time::Instant) -> std::time::Duration {
    let left = request_deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .as_secs_f64()
        - PREVIEW_ANSWER_SECONDS;
    std::time::Duration::from_secs_f64(CARD_CATALOG_SECONDS.min(left.max(0.0)))
}

/// What the installation's metric catalog says of the metrics `doc`'s queries read, for its card,
/// as the hosted `resolve_metric_display` reads it with its catalog's lookup (`catalog_loader`):
/// the metrics of the last 24 hours that the document names ([`catalog::listed_metrics`]), each
/// with the unit its instrument declared ([`catalog_labels`]). The hosted catalog's own definitions of
/// the platform metrics it bridges from a cloud provider (their display names and units) are not
/// here, and a metric the listing doesn't hold gets no label. A document without a metric query
/// reads nothing. The read is tried once at the login's query cap ([`room::advisory`]) and has at
/// most [`card_catalog_budget`]; one that fails or runs out, or a request with no time left for
/// it, gives no labels, so each metric keeps its own name and its value no unit, as the hosted card
/// is drawn when its lookup fails.
async fn card_labels(
    telemetry: Option<&Telemetry>,
    doc: &Monitor,
    request_deadline: tokio::time::Instant,
) -> MetricDisplay {
    let metrics = metrics_read(doc);
    let budget = card_catalog_budget(request_deadline);
    let Some(telemetry) = telemetry.filter(|_| !metrics.is_empty() && !budget.is_zero()) else {
        return no_metric_display();
    };
    let read = room::advisory(catalog::listed_metrics(telemetry, &metrics));
    match tokio::time::timeout(budget, read).await {
        Ok(Ok(listed)) => catalog_labels(listed),
        Ok(Err(error)) => {
            tracing::warn!(
                reason = %catalog_failure(&error),
                "monitor preview card: the metric catalog could not be read, so its metrics keep \
                 their own names"
            );
            no_metric_display()
        }
        Err(_) => {
            tracing::warn!(
                seconds = budget.as_secs_f64(),
                "monitor preview card: the metric catalog took too long, so its metrics keep \
                 their own names"
            );
            no_metric_display()
        }
    }
}

/// The metrics `doc`'s queries read, each once.
fn metrics_read(doc: &Monitor) -> Vec<String> {
    let mut metrics: Vec<String> = Vec::new();
    for metric in doc.queries.iter().filter_map(|query| query.metric.as_ref()) {
        if !metric.metric.is_empty() && !metrics.contains(&metric.metric) {
            metrics.push(metric.metric.clone());
        }
    }
    metrics
}

/// What the installation's metric catalog says of the metrics `doc`'s queries read, for the alert
/// card Struct sends: what the preview's card is worded with ([`card_labels`]), or why the catalog
/// couldn't be read. How long it may take is the caller's to say.
pub async fn metric_labels(app: &App, doc: &Monitor) -> Result<MetricDisplay, String> {
    let metrics = metrics_read(doc);
    let Some(telemetry) = app.telemetry().filter(|_| !metrics.is_empty()) else {
        return Ok(no_metric_display());
    };
    room::advisory(catalog::listed_metrics(telemetry, &metrics))
        .await
        .map(catalog_labels)
        .map_err(|error| catalog_failure(&error))
}

/// The labels the hosted lookup makes of the metrics its listing holds (`metric_display` and the
/// card's `_label`): each metric's instrument unit in the condition language's spelling
/// ([`standard_unit`], which reads an unspecified unit from a conventional suffix of the metric's
/// name, such as `_seconds`; a `1` only for a metric named as a fraction,
/// [`struct_ql::units::metric_unit`]), with its description, without its surrounding whitespace,
/// beside it.
/// A metric left without a unit gets no label: an instrument's description is a sentence, not
/// words for one.
fn catalog_labels(listed: Vec<CatalogMetric>) -> MetricDisplay {
    let mut display = no_metric_display();
    for metric in listed {
        let unit = standard_unit(Some(&metric.unit), Some(&metric.name));
        let unit = struct_ql::units::metric_unit(unit, &metric.name);
        let description = Some(strip(&metric.description)).filter(|text| !text.is_empty());
        if let Some(label) = MetricLabel::from_catalog(None, unit.as_deref(), description) {
            display.labels.insert(metric.name, label);
        }
    }
    display
}

/// What a log line says of a catalog read that failed: never ClickHouse's own message, which can
/// quote the statement and its values.
fn catalog_failure(error: &CatalogError) -> String {
    match error {
        CatalogError::Read(failure) => failure.logged.clone(),
        CatalogError::Condition(_) => "a condition the listing could not read".to_owned(),
        CatalogError::NotBuilt(what) => format!("not built: {what}"),
        CatalogError::Encodings(text) => text.clone(),
    }
}

/// `MonitorEvaluationService._pick_preview_sample`: from the history's latest point back, the first
/// group that breached and has a value or evidence; else the latest group with a value or evidence;
/// else none. At each point the groups looked at are those whose labels are `preferred` (a grouped
/// preview's top-ranked group), when any are, and else all of them, in the check's order.
fn pick_sample<'a>(
    history: &'a [(DateTime<Utc>, ConditionResult)],
    preferred: Option<&BTreeMap<&str, &str>>,
) -> Option<(DateTime<Utc>, &'a GroupResult)> {
    let mut fallback = None;
    for (at, result) in history.iter().rev() {
        let mut candidates: Vec<&GroupResult> = result.groups.iter().collect();
        if let Some(preferred) = preferred {
            let matched: Vec<&GroupResult> = candidates
                .iter()
                .copied()
                .filter(|group| labels_of(group) == *preferred)
                .collect();
            if !matched.is_empty() {
                candidates = matched;
            }
        }
        for group in candidates {
            let measured = group.value.is_some() || group.evidence.is_some();
            if group.breach && measured {
                return Some((*at, group));
            }
            if fallback.is_none() && measured {
                fallback = Some((*at, group));
            }
        }
    }
    fallback
}

/// `dict(group.labels)`: a later label of the same name wins.
fn labels_of(group: &GroupResult) -> BTreeMap<&str, &str> {
    group
        .labels
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect()
}

/// The series `_build_card_preview` reads a card's value from when the history picked no group: the
/// top-ranked group's, with its labels, or an ungrouped condition's, without.
struct Unpicked<'a> {
    group: Option<Vec<(String, String)>>,
    points: &'a [SeriesPoint],
}

/// The sample `_build_card_preview` draws a card for after a history that ran: what the picked
/// group measured (`preview_inputs_from_group_result`), at its point's time. With none picked, the
/// value of `first`'s points and its group, without a time, as the hosted route reads them from the
/// answer's buckets then: the latest point that breached with a value, else the latest with one.
fn card_sample(
    picked: Option<(DateTime<Utc>, &GroupResult)>,
    first: Option<Unpicked<'_>>,
) -> PreviewSample {
    if let Some((at, group)) = picked {
        // Every point of a history has a time a check reads (`Point::check` refuses one without).
        if let Some(at) = timestamp(at) {
            return alerts_preview::preview_inputs_from_group_result(at, group);
        }
    }
    let Some(Unpicked { group, points }) = first else {
        return PreviewSample::default();
    };
    let latest = |breaching: bool| {
        points
            .iter()
            .rev()
            .find(|(_, value, breached, _)| value.is_some() && (*breached || !breaching))
            .and_then(|(_, value, _, _)| *value)
    };
    PreviewSample {
        value: latest(true).or_else(|| latest(false)),
        group,
        ..PreviewSample::default()
    }
}

/// A preview's answer as `MonitorPreviewResult` writes it: what the history gave, then the card,
/// last (`null` when there is none).
#[derive(Serialize)]
struct Previewed<'a> {
    #[serde(flatten)]
    answer: &'a Value,
    #[serde(rename = "cardPreview")]
    card_preview: Option<&'a CardPreviewBody>,
}

fn previewed(answer: &Value, card_preview: Option<&CardPreviewBody>) -> Response {
    json_response(
        StatusCode::OK,
        &Previewed {
            answer,
            card_preview,
        },
    )
}

/// A preview that answers with its error, as the hosted backtest answers one that couldn't run, with
/// the card the hosted route still draws then: with illustrative values, for a condition admitted
/// before its history failed.
fn preview_failed(
    message: String,
    bucket_seconds: i64,
    window_seconds: i64,
    card_preview: Option<CardPreviewBody>,
) -> Response {
    previewed(
        &json!({
            "buckets": [], "summary": summary(0, 0, None, (0, 0, 0)),
            "query": {"sql": "", "error": message}, "unitLabel": null, "groups": [], "plans": [],
            "notes": [], "planReport": null, "replay": null,
            "bucketSeconds": bucket_seconds, "windowSeconds": window_seconds,
        }),
        card_preview.as_ref(),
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
    let monitoring = monitoring(&ctx.app)?;
    // What the preview checks, as a save admits it, then what the backtest runs and what its card
    // is drawn from.
    let (source_config, cadence, keys, card) = if input.source_type == "template" {
        let threshold = input.threshold.clone().unwrap_or(Value::Null);
        let window = input.evaluation_window_seconds.unwrap_or_default();
        // A template the catalog doesn't list is refused before its form is expanded, as the
        // language refuses a template it has no condition form for.
        if let Some(why) =
            condition::unoffered_template(ctx.app.monitor_catalog(), &input.source_config)
        {
            return Ok(preview_failed(why, 0, 0, None));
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
                    CardSource::new(&expanded, &input),
                )
            }
            // The backtest answers the refusal in `query.error`, and no condition was admitted to
            // draw a card from.
            Err(why) => return Ok(preview_failed(why, 0, 0, None)),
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
            CardSource::new(&admitted, &input),
        )
    };
    // A history that fails still answers the card, with illustrative values.
    let illustrative = PreviewSample::default();
    let doc = match history_source(&source_config).map_err(not_built_history)? {
        Ok(doc) => doc,
        Err(error) => {
            let drawn = card
                .drawn(ctx.app.telemetry(), request_deadline, &illustrative)
                .await;
            return Ok(preview_failed(error, 0, 0, drawn));
        }
    };
    let telemetry = telemetry(&ctx.app)?;
    let bucket = cadence;
    let points = history_points(&doc);
    let window = bucket * points;
    let end = floor_to(ctx.app.clock().now(), bucket);
    // The whole answer fits the history's budget: the plans' estimates get what it left.
    let answer = Deadline::new(shared_clock(&ctx.app), CHECK_BUDGET_SECONDS);
    let history =
        match condition_history(&ctx.app, &telemetry, &doc, end, bucket, points, None).await? {
            Ok(history) => history,
            Err(error) => {
                let drawn = card
                    .drawn(Some(&telemetry), request_deadline, &illustrative)
                    .await;
                return Ok(preview_failed(error, bucket, window, drawn));
            }
        };
    let series = match condition_series(&history, &keys) {
        Ok(series) => series,
        Err(error) => {
            let drawn = card
                .drawn(Some(&telemetry), request_deadline, &illustrative)
                .await;
            return Ok(preview_failed(error, bucket, window, drawn));
        }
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
        let only = ungrouped_series(&series, &history);
        let walked = walk(&only, input.for_seconds, bucket);
        answer["summary"] = summary(
            walked.runs,
            walked.longest_seconds,
            walked.most_recent,
            (0, 0, 0),
        );
        answer["buckets"] = Value::Array(walked.buckets);
        let only_series = Unpicked {
            group: None,
            points: &only,
        };
        let sample = card_sample(pick_sample(&history, None), Some(only_series));
        let drawn = card
            .drawn(Some(&telemetry), request_deadline, &sample)
            .await;
        return Ok(previewed(&answer, drawn.as_ref()));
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
    // The card is drawn for the top-ranked group when the history measured it, as the hosted
    // backtest prefers it (`preferred_dims`).
    let top = groups.first().map(|(identity, _)| identity.clone());
    let preferred: Option<BTreeMap<&str, &str>> = top.as_ref().map(|identity| {
        keys.iter()
            .map(String::as_str)
            .zip(identity.iter().map(String::as_str))
            .collect()
    });
    let first = top.as_ref().and_then(|identity| {
        let points = series.iter().find(|(each, _)| each == identity)?;
        let group = keys.iter().cloned().zip(identity.iter().cloned()).collect();
        Some(Unpicked {
            group: Some(group),
            points: points.1.as_slice(),
        })
    });
    let sample = card_sample(pick_sample(&history, preferred.as_ref()), first);
    let card_preview = card
        .drawn(Some(&telemetry), request_deadline, &sample)
        .await;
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
    Ok(previewed(&answer, card_preview.as_ref()))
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
    fn an_anomaly_cards_chart_reads_three_hours_or_from_an_hour_before_it_opened() {
        // The hosted card's windows for the same firings and checks.
        let cases = [
            (
                "2026-03-09T15:02:00Z",
                "2026-03-09T15:04:05Z",
                [
                    "2026-03-09T12:05:00Z",
                    "2026-03-09T15:04:00Z",
                    "2026-03-09T15:05:00Z",
                ],
            ),
            (
                "2026-03-09T11:30:00Z",
                "2026-03-09T15:04:00Z",
                [
                    "2026-03-09T10:30:00Z",
                    "2026-03-09T15:04:00Z",
                    "2026-03-09T15:04:00Z",
                ],
            ),
            (
                "2026-03-08T20:00:00Z",
                "2026-03-09T15:04:30.5Z",
                [
                    "2026-03-09T03:05:00Z",
                    "2026-03-09T15:04:00Z",
                    "2026-03-09T15:05:00Z",
                ],
            ),
        ];
        for (started, end, expected) in cases {
            let (start, read_end, shown_end) = band_window(utc(started), utc(end));
            assert_eq!(
                [iso(start), iso(read_end), iso(shown_end)],
                expected.map(String::from)
            );
        }
    }

    #[test]
    fn an_anomaly_cards_points_are_kept_one_per_step_from_the_first() {
        // As the hosted card keeps them: the shortest gap is the step, a missing or unreadable
        // point is null, and each value has 6 significant digits.
        let points = [
            (utc("2026-03-09T14:52:00Z"), 43.5),
            (utc("2026-03-09T14:50:00Z"), 41.0),
            (utc("2026-03-09T14:56:00Z"), 1.0 / 3.0),
            (utc("2026-03-09T14:58:00Z"), f64::NAN),
            (utc("2026-03-09T15:00:00Z"), 1_234_567.0),
        ];
        assert_eq!(
            encode_points(&points),
            json!({"start": "2026-03-09T14:50:00Z", "step": 120,
                   "values": [41.0, 43.5, null, 0.333333, null, 1234570.0]})
        );
        assert_eq!(
            encode_points(&[(utc("2026-03-09T14:50:00Z"), 2.0)]),
            json!({"start": "2026-03-09T14:50:00Z", "step": 60, "values": [2.0]})
        );
        assert_eq!(
            encode_points(&[(utc("2026-03-09T14:50:00Z"), f64::INFINITY)]),
            Value::Null
        );
    }

    #[test]
    fn a_firings_group_is_keyed_as_checks_key_it() {
        let group = [
            ("service.name".to_owned(), json!("checkout")),
            ("http.route".to_owned(), json!("/a|b")),
            ("shard".to_owned(), json!(5)),
        ];
        assert_eq!(
            firing_group_key(&group).unwrap(),
            "http.route=/a\\|b|service.name=checkout|shard=5"
        );
        assert_eq!(firing_group_key(&[]).unwrap(), "");
        assert!(firing_group_key(&[("k".to_owned(), json!(["a"]))]).is_err());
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

    // ── The card ──

    fn group(labels: &[(&str, &str)], value: Option<f64>, breach: bool) -> GroupResult {
        GroupResult {
            key: labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("|"),
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            value,
            breach,
            missing: value.is_none(),
            leaves: None,
            evidence: None,
        }
    }

    fn checked(minute: i64, groups: Vec<GroupResult>) -> (DateTime<Utc>, ConditionResult) {
        (
            at(minute),
            ConditionResult {
                eval_time: timestamp(at(minute)).unwrap(),
                groups,
                notes: Vec::new(),
                plans: Vec::new(),
                error: None,
                ungrouped: Vec::new(),
                new_rows: None,
            },
        )
    }

    /// When the pick was (minutes after the first point), its value and its labels.
    type Picked = (i64, Option<f64>, Vec<(String, String)>);

    fn picked(
        history: &[(DateTime<Utc>, ConditionResult)],
        preferred: Option<&[(&str, &str)]>,
    ) -> Option<Picked> {
        let preferred: Option<BTreeMap<&str, &str>> =
            preferred.map(|pairs| pairs.iter().copied().collect());
        pick_sample(history, preferred.as_ref()).map(|(when, group)| {
            (
                (when - at(0)).num_minutes(),
                group.value,
                group.labels.clone(),
            )
        })
    }

    fn route(value: &str) -> Vec<(String, String)> {
        vec![("http.route".to_string(), value.to_string())]
    }

    /// `_pick_preview_sample`, branch by branch: the latest breaching point with a value or
    /// evidence; else the latest point with either; the preferred group when a point has it.
    #[test]
    fn the_card_is_drawn_for_the_latest_breach_else_the_latest_value() {
        // The latest breach wins over a later value that did not breach.
        let history = vec![
            checked(0, vec![group(&[], Some(1.0), false)]),
            checked(1, vec![group(&[], Some(5.0), true)]),
            checked(2, vec![group(&[], Some(2.0), false)]),
        ];
        assert_eq!(picked(&history, None), Some((1, Some(5.0), vec![])));
        // No breach: the latest point with a value; a later point without one is passed over.
        let history = vec![
            checked(0, vec![group(&[], Some(1.0), false)]),
            checked(1, vec![group(&[], Some(3.0), false)]),
            checked(2, vec![group(&[], None, false)]),
        ];
        assert_eq!(picked(&history, None), Some((1, Some(3.0), vec![])));
        // A breach with neither a value nor evidence is not drawn; one with evidence is.
        let mut evidenced = group(&[], None, true);
        evidenced.evidence = Some(struct_ql::interfaces::GroupEvidence {
            leaves: Vec::new(),
            operands: vec![("A".to_string(), Some(7.0))],
            breaching: None,
            considered: None,
            min_share: None,
            worst: Vec::new(),
        });
        let history = vec![
            checked(0, vec![group(&[], Some(1.0), false)]),
            checked(1, vec![evidenced]),
            checked(2, vec![group(&[], None, true)]),
        ];
        assert_eq!(picked(&history, None), Some((1, None, vec![])));
        // Nothing measured: no sample.
        let history = vec![checked(0, vec![group(&[], None, true)]), checked(1, vec![])];
        assert_eq!(picked(&history, None), None);
    }

    #[test]
    fn a_grouped_card_prefers_the_top_ranked_group_where_a_point_has_it() {
        let history = vec![
            checked(
                0,
                vec![
                    group(&[("http.route", "/cart")], Some(9.0), true),
                    group(&[("http.route", "/pay")], Some(8.0), true),
                ],
            ),
            checked(
                1,
                vec![
                    group(&[("http.route", "/cart")], Some(9.5), true),
                    group(&[("http.route", "/pay")], Some(1.0), false),
                ],
            ),
            checked(2, vec![group(&[("http.route", "/cart")], Some(9.9), true)]),
        ];
        // `/pay` is preferred: at minute 2 it is absent, so every group counts there and `/cart`'s
        // breach is drawn.
        assert_eq!(
            picked(&history, Some(&[("http.route", "/pay")])),
            Some((2, Some(9.9), route("/cart")))
        );
        let history: Vec<_> = history.into_iter().take(2).collect();
        // At minute 1 only `/pay` is looked at, and it did not breach: its value is the fallback,
        // and minute 0's breach of `/pay` is drawn.
        assert_eq!(
            picked(&history, Some(&[("http.route", "/pay")])),
            Some((0, Some(8.0), route("/pay")))
        );
        // Without a preference, the first group of the latest breaching point, in the check's
        // order.
        assert_eq!(picked(&history, None), Some((1, Some(9.5), route("/cart"))));
    }

    /// `_build_card_preview` without a picked group: the series' latest breaching value, else its
    /// latest value, and the group, with no time (the card then says the fixed time).
    #[test]
    fn without_a_pick_the_card_reads_the_series_latest_value() {
        let points: Vec<SeriesPoint> = vec![
            (at(0), Some(4.0), true, false),
            (at(1), Some(2.0), false, false),
            (at(2), None, false, true),
        ];
        let sample = card_sample(
            None,
            Some(Unpicked {
                group: Some(route("/cart")),
                points: &points,
            }),
        );
        assert_eq!(sample.value, Some(4.0));
        assert_eq!(sample.group, Some(route("/cart")));
        assert_eq!(sample.now, None);
        let quiet: Vec<SeriesPoint> = vec![
            (at(0), Some(4.0), false, false),
            (at(1), Some(2.0), false, false),
        ];
        let unpicked = Unpicked {
            group: None,
            points: &quiet,
        };
        assert_eq!(card_sample(None, Some(unpicked)).value, Some(2.0));
        assert_eq!(card_sample(None, None), PreviewSample::default());
    }

    fn card_source(doc: Value, name: Option<&str>, severity: Option<&str>) -> CardSource {
        let admitted = condition::admit_condition(&json!({ "condition": doc })).unwrap();
        CardSource::new(
            &admitted,
            &body::PreviewMonitor {
                source_type: "condition".into(),
                source_config: admitted.source_config.clone(),
                name: name.map(str::to_owned),
                severity: severity.map(str::to_owned),
                threshold: None,
                cadence_seconds: None,
                evaluation_window_seconds: None,
                for_seconds: 0,
                group_by_keys: Vec::new(),
            },
        )
    }

    fn burst() -> Value {
        json!({
            "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
            "queries": [{"name": "errors", "signal": "logs", "aggregation": "count()",
                "filter": "service.name = 'checkout' AND severity_text = 'ERROR'"}],
            "detect": {"kind": "threshold", "on": "errors", "op": ">=", "value": 2},
        })
    }

    /// The card is written in `MonitorCardPreview`'s order with every field, and after the rest of
    /// the answer, in both builds' JSON (a `Value` sorts keys in this server's build). The card's
    /// words are Python's for the same document, name and severity, without a sample: the alert
    /// templates' recorded case `render_card_preview/count/severity-critical`.
    #[test]
    fn the_card_is_written_in_the_hosted_order_last_in_the_answer() {
        let mut doc = burst();
        doc["window"] = json!("15m");
        doc["detect"] = json!({"kind": "threshold", "on": "errors", "op": ">", "value": 2.0});
        let card = card_source(doc, Some("checkout-api 5xx rate"), Some("critical"))
            .card(&PreviewSample::default(), &no_metric_display())
            .unwrap();
        let answer = json!({"buckets": [], "windowSeconds": 60});
        let written = serde_json::to_string(&Previewed {
            answer: &answer,
            card_preview: Some(&card),
        })
        .unwrap();
        assert_eq!(
            written,
            "{\"buckets\":[],\"windowSeconds\":60,\"cardPreview\":{\
             \"heading\":\"Critical \u{b7} checkout-api 5xx rate\",\
             \"headline\":\"checkout logged 2.5 log lines matching `severity_text = 'ERROR'` in \
             the last 15 min\",\
             \"byline\":\"since\u{a0}3:15 PM UTC \u{b7} limit 2\",\
             \"note\":null,\"links\":[],\
             \"warnings\":[\"Condition has no presentation.headline; a presentation block is \
             required when saving a new monitor (see suggestedPresentation).\"],\
             \"suggestedPresentation\":{\"headline\":\"checkout logged {value} log lines\",\
             \"subject\":\"checkout\"}}}"
        );
        let none = serde_json::to_string(&Previewed {
            answer: &answer,
            card_preview: None,
        })
        .unwrap();
        assert_eq!(
            none,
            r#"{"buckets":[],"windowSeconds":60,"cardPreview":null}"#
        );
    }

    /// Where the hosted rendering raises (a new-rows count Python's `int()` refuses), the preview
    /// has no card: `cardPreview` is `null`, and the preview itself still answers.
    #[test]
    fn a_card_python_cannot_draw_is_no_card() {
        let mut doc = burst();
        doc["mode"] = json!("each_new_row");
        doc["window"] = json!("10m");
        doc["detect"] = json!({"kind": "threshold", "on": "errors", "op": ">", "value": 0});
        let source = card_source(doc, None, None);
        let nan = PreviewSample {
            value: Some(f64::NAN),
            ..PreviewSample::default()
        };
        assert!(source.card(&nan, &no_metric_display()).is_none());
        assert!(source
            .card(&PreviewSample::default(), &no_metric_display())
            .is_some());
    }

    fn listed(name: &str, unit: &str, description: &str) -> CatalogMetric {
        CatalogMetric {
            name: name.into(),
            kind: "gauge".into(),
            unit: unit.into(),
            temporality: None,
            description: description.into(),
            services: Vec::new(),
            labels: Vec::new(),
            points: 1,
            exponential: false,
            last_seen: None,
        }
    }

    fn gauge(metric: &str, limit: f64) -> Value {
        json!({
            "version": "struct-condition/1", "kind": "monitor", "window": "5m", "cadence": "1m",
            "queries": [{"name": "A", "signal": "metrics",
                "metric": {"metric": metric, "time": "latest", "space": "max"}}],
            "detect": {"kind": "threshold", "on": "A", "op": ">", "value": limit},
        })
    }

    /// The hosted lookup's labels (`metric_display`, `_label`): each listed metric's instrument
    /// unit in the condition language's spelling, an unspecified one read from a conventional
    /// suffix of its name, a unit outside the list kept as written, and the description without
    /// its surrounding whitespace; no display name, and no label for a metric left without a unit.
    #[test]
    fn a_listed_metric_is_labelled_with_its_instrument_s_unit() {
        let display = catalog_labels(vec![
            listed("memory.usage", "By", " Resident memory of the process\n"),
            listed("disk.used", " Bytes ", ""),
            listed("queue_age_seconds", "", "Oldest job age"),
            listed("http.server.requests", "{request}", "Requests served"),
            listed("bulk.gauge", "", "Points of a bulk load"),
            listed("cpu.utilization", "unspecified", ""),
        ]);
        let unit = |name: &str| display.label(name).and_then(|label| label.unit.as_deref());
        assert_eq!(unit("memory.usage"), Some("By"));
        assert_eq!(unit("disk.used"), Some("By"));
        assert_eq!(unit("queue_age_seconds"), Some("s"));
        assert_eq!(unit("http.server.requests"), Some("{request}"));
        assert!(display.label("bulk.gauge").is_none());
        assert!(display.label("cpu.utilization").is_none());
        assert_eq!(display.labels.len(), 4);
        assert!(display
            .labels
            .values()
            .all(|label| label.display_name.is_none()));
        let described = |name: &str| {
            display
                .label(name)
                .and_then(|label| label.extra.get("description"))
                .map(String::as_str)
        };
        assert_eq!(
            described("memory.usage"),
            Some("Resident memory of the process")
        );
        assert_eq!(described("disk.used"), None);
    }

    /// The difference this closes, worded as the hosted card words it for the same document,
    /// sample and labels: a gauge whose instrument declared bytes shows its value and limit in
    /// bytes with the catalog's label, and as plain numbers without one; a unit outside the list
    /// is written as it is; a unit read from the name's suffix scales; and the lint warns of a unit
    /// the headline writes beside `{value}` once the catalog gives it one.
    #[test]
    fn a_metric_s_card_is_worded_in_the_unit_the_catalog_gives_it() {
        let bytes = card_source(gauge("memory.usage", 6_459_228_160.0), None, None);
        let sample = PreviewSample {
            value: Some(8_074_035_200.0),
            ..PreviewSample::default()
        };
        let plain = bytes.card(&sample, &no_metric_display()).unwrap();
        assert_eq!(plain.headline, "memory.usage is at 8,074,035,200");
        assert_eq!(
            plain.byline,
            "since\u{a0}3:15 PM UTC \u{b7} limit 6,459,228,160 \u{b7} last 5 min"
        );
        let labels = catalog_labels(vec![listed("memory.usage", "By", "")]);
        for sample in [&sample, &PreviewSample::default()] {
            let card = bytes.card(sample, &labels).unwrap();
            assert_eq!(card.headline, "memory.usage is at 7.52 GB");
            assert_eq!(
                card.byline,
                "since\u{a0}3:15 PM UTC \u{b7} limit 6.02 GB \u{b7} last 5 min"
            );
        }
        let requests = card_source(gauge("http.server.requests", 100.0), None, None)
            .card(
                &PreviewSample::default(),
                &catalog_labels(vec![listed("http.server.requests", "{request}", "")]),
            )
            .unwrap();
        assert_eq!(requests.headline, "http.server.requests is at 125 request");
        let age = card_source(gauge("queue_age_seconds", 60.0), None, None)
            .card(
                &PreviewSample::default(),
                &catalog_labels(vec![listed("queue_age_seconds", "", "")]),
            )
            .unwrap();
        assert_eq!(age.headline, "queue_age_seconds is at 1.25 min");
        let mut fill = gauge("disk.fill", 80.0);
        fill["presentation"] = json!({"headline": "Disk fill reached {value}%"});
        let fill = card_source(fill, None, None);
        let unlabelled = fill
            .card(&PreviewSample::default(), &no_metric_display())
            .unwrap();
        assert!(unlabelled.warnings.is_empty(), "{:?}", unlabelled.warnings);
        let labelled = fill
            .card(
                &PreviewSample::default(),
                &catalog_labels(vec![listed("disk.fill", "%", "")]),
            )
            .unwrap();
        assert_eq!(labelled.headline, "Disk fill reached 100%");
        assert_eq!(
            labelled.warnings,
            [
                "presentation.headline writes '%' beside '{value}', which already formats with \
              its unit \u{2014} remove the extra '%' (rendered cards deduplicate it \
              automatically)."
            ]
        );
    }

    /// A value sent with the unit `1` is a percentage only for a metric named as a fraction: a count
    /// sent with it, a limit and a reading of it keep their plain numbers.
    #[test]
    fn a_count_sent_with_the_unit_1_keeps_its_plain_number_and_a_fraction_is_a_percentage() {
        let cases = [
            ("queue.depth", "1", 100.0, 340.0, "340", "100"),
            ("jobs_total", "1", 100.0, 340.0, "340", "100"),
            ("ratio.failures", "1", 100.0, 340.0, "340", "100"),
            ("queue.depth", "Count", 100.0, 340.0, "340", "100"),
            ("system.cpu.utilization", "1", 0.9, 0.93, "93%", "90%"),
            (
                "k8s.pod.cpu_limit_utilization",
                "1",
                0.9,
                1.5,
                "150%",
                "90%",
            ),
            ("Cache.Hit.Ratio", " 1 ", 0.9, 0.93, "93%", "90%"),
            ("cache_hit_ratio", "", 0.9, 0.93, "93%", "90%"),
            ("system.cpu.utilization", "", 0.9, 0.93, "0.93", "0.9"),
            ("system.cpu.utilization", "%", 90.0, 93.0, "93%", "90%"),
        ];
        for (metric, unit, limit, value, shown, shown_limit) in cases {
            let sample = PreviewSample {
                value: Some(value),
                ..PreviewSample::default()
            };
            let card = card_source(gauge(metric, limit), None, None)
                .card(&sample, &catalog_labels(vec![listed(metric, unit, "")]))
                .unwrap();
            assert_eq!(card.headline, format!("{metric} is at {shown}"), "{unit:?}");
            let limit = format!(" \u{b7} limit {shown_limit} \u{b7} ");
            assert!(card.byline.contains(&limit), "{metric}: {}", card.byline);
        }
    }

    /// A reader whose every read takes `delay` and then fails, and counts its reads, in the scope
    /// of an in-memory reader.
    struct Slow {
        delay: std::time::Duration,
        reads: std::sync::atomic::AtomicUsize,
        memory: crate::store::telemetry::MemoryTelemetry,
    }

    impl Slow {
        fn new(delay: std::time::Duration) -> Arc<Slow> {
            Arc::new(Slow {
                delay,
                reads: std::sync::atomic::AtomicUsize::new(0),
                memory: crate::store::telemetry::MemoryTelemetry::default(),
            })
        }

        fn reads(&self) -> usize {
            self.reads.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::store::telemetry::TelemetryReader for Slow {
        async fn service_arrivals(
            &self,
            _since: DateTime<Utc>,
            _until: DateTime<Utc>,
            _limit: usize,
        ) -> Result<Vec<crate::store::telemetry::Arrival>, crate::store::telemetry::ReadError>
        {
            Ok(Vec::new())
        }

        async fn query_bound(
            &self,
            _read: &crate::store::telemetry::Read,
        ) -> Result<Vec<struct_ql::Row>, crate::store::telemetry::QueryReadError> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            Err(crate::store::telemetry::QueryReadError::other(
                "OperationalError",
                "timed out",
            ))
        }

        fn scope(&self) -> &struct_ql::scope::ReadScope {
            crate::store::telemetry::TelemetryReader::scope(&self.memory)
        }
    }

    fn decoded(doc: Value) -> Monitor {
        card_source(doc, None, None).doc.unwrap()
    }

    /// A document without a metric query, or a preview without telemetry, reads no catalog; a
    /// metric query reads the listing, and a listing that can't be read gives no labels.
    #[tokio::test]
    async fn only_a_metric_query_reads_the_catalog_and_a_failed_read_gives_no_labels() {
        let memory = Arc::new(crate::store::telemetry::MemoryTelemetry::default());
        let telemetry = Telemetry::new(memory.clone());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let logs = decoded(burst());
        assert_eq!(
            card_labels(Some(&telemetry), &logs, deadline).await,
            no_metric_display()
        );
        assert!(memory.asked().is_empty());
        let bytes = decoded(gauge("memory.usage", 1.0));
        assert_eq!(
            card_labels(None, &bytes, deadline).await,
            no_metric_display()
        );
        assert_eq!(
            card_labels(Some(&telemetry), &bytes, deadline).await,
            no_metric_display()
        );
        assert!(!memory.asked().is_empty());
    }

    /// The card Struct sends asks the same: nothing for a document without a metric query or an
    /// installation without telemetry, and a listing that can't be read says why.
    #[tokio::test]
    async fn the_sent_card_s_labels_are_read_for_a_metric_query_and_a_failed_read_says_why() {
        let app = || {
            App::new(crate::AppParts {
                store: Arc::new(crate::store::MemoryStore::new()),
                clock: Arc::new(crate::time::FixedClock::new(at(0))),
                signing_secret: crate::auth::signing::SigningSecret {
                    key_id: "k1".into(),
                    secret: [7; 32],
                },
                verify_only: Vec::new(),
                config: crate::ApiConfig::default(),
            })
        };
        let slow = Slow::new(std::time::Duration::ZERO);
        let reading = app().with_telemetry(Telemetry::new(slow.clone()));
        let bytes = decoded(gauge("memory.usage", 1.0));
        assert_eq!(metric_labels(&app(), &bytes).await, Ok(no_metric_display()));
        assert_eq!(
            metric_labels(&reading, &decoded(burst())).await,
            Ok(no_metric_display())
        );
        assert_eq!(slow.reads(), 0);
        let why = metric_labels(&reading, &bytes).await.unwrap_err();
        assert!(!why.is_empty());
        assert!(slow.reads() > 0);
    }

    /// The catalog has the hosted 2 seconds at most, and never the answer's own 2 seconds at the
    /// end of the request: a listing still reading then is given up on, and none is read once only
    /// the answer's seconds are left.
    #[tokio::test(start_paused = true)]
    async fn a_slow_catalog_is_given_up_on_and_the_answer_keeps_its_time() {
        let slow = Slow::new(std::time::Duration::from_secs(30));
        let telemetry = Telemetry::new(slow.clone());
        let bytes = decoded(gauge("memory.usage", 1.0));
        let seconds = std::time::Duration::from_secs;
        let start = tokio::time::Instant::now();
        let labels = card_labels(Some(&telemetry), &bytes, start + seconds(60)).await;
        assert_eq!(labels, no_metric_display());
        assert_eq!(start.elapsed(), seconds(2));
        assert_eq!(slow.reads(), 1);
        let start = tokio::time::Instant::now();
        card_labels(Some(&telemetry), &bytes, start + seconds(3)).await;
        assert_eq!(start.elapsed(), seconds(1));
        assert_eq!(slow.reads(), 2);
        let start = tokio::time::Instant::now();
        card_labels(Some(&telemetry), &bytes, start + seconds(2)).await;
        assert_eq!(start.elapsed(), std::time::Duration::ZERO);
        assert_eq!(slow.reads(), 2);
    }
}
