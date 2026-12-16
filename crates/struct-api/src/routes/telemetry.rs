//! The telemetry routes: the condition language's guide, the services that send telemetry, and
//! session filter options.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use chrono::{DateTime, Duration, Utc};
use http::header::{HeaderValue, RETRY_AFTER};
use http::StatusCode;
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::monitors_receivers::{py_repr, py_strip};
use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::store::telemetry::filter_options::{
    session_filter_options, FilterOptionKind, FilterOptionsRequest, DEFAULT_LIMIT,
    DEFAULT_WINDOW_HOURS, FILTER_OPTION_KINDS, MAX_LIMIT, MAX_WINDOW_HOURS,
};
use crate::store::telemetry::{Arrival, ReadError, Telemetry};
use crate::time::serialize_datetime;
use crate::validation::{query_int, query_literal, query_values, string, Issues, Path};

// ── The guide ──

const GUIDE_DATA: &str = include_str!("condition_guide.json");

#[derive(Deserialize)]
struct GuideData {
    guide: String,
    examples: Vec<Example>,
}

#[derive(Deserialize)]
struct Example {
    name: String,
    /// The example's first line: what it shows.
    summary: String,
    /// The whole example: summary, document and notes.
    text: String,
}

struct Guide {
    version: String,
    guide: String,
    examples: Vec<Example>,
}

/// The guide, read once. Its version is derived from its text, so
/// it changes whenever the guide does.
fn guide() -> &'static Guide {
    static GUIDE: OnceLock<Guide> = OnceLock::new();
    GUIDE.get_or_init(|| {
        let data: GuideData =
            serde_json::from_str(GUIDE_DATA).expect("the condition guide must be valid JSON");
        let digest = ring::digest::digest(&ring::digest::SHA256, data.guide.as_bytes());
        let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        Guide {
            version: format!("condition-guide-{}", &hex[..10]),
            guide: data.guide,
            examples: data.examples,
        }
    })
}

/// Every example's name and summary, in the guide's order.
struct Summaries(&'static [Example]);

impl Serialize for Summaries {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for example in self.0 {
            map.serialize_entry(&example.name, &example.summary)?;
        }
        map.end()
    }
}

/// `TelemetryGuideResponse` without its absent keys: the guide and its examples, one worked
/// example, or an unknown topic's error and the examples.
#[derive(Serialize, Default)]
struct GuideAnswer {
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    guide: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    examples: Option<Summaries>,
    #[serde(skip_serializing_if = "Option::is_none")]
    example: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// `GET /api/telemetry/guide`: the guide, or the worked example `topic` names. It reads no
/// telemetry.
pub(crate) fn get_guide(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let values = query_values(ctx.query.as_deref());
        let mut issues = Issues::new();
        let topic = values.get("topic").and_then(|raw| {
            string(
                &mut issues,
                &Path::query("topic"),
                &Value::String(raw.clone()),
                None,
                Some(128),
            )
        });
        issues.finish()?;
        let guide = guide();
        let answer = match topic.as_deref() {
            None | Some("") => GuideAnswer {
                version: Some(&guide.version),
                guide: Some(&guide.guide),
                examples: Some(Summaries(&guide.examples)),
                ..GuideAnswer::default()
            },
            Some(topic) => match guide.examples.iter().find(|e| e.name == py_strip(topic)) {
                Some(example) => GuideAnswer {
                    example: Some(&example.name),
                    text: Some(&example.text),
                    ..GuideAnswer::default()
                },
                None => GuideAnswer {
                    examples: Some(Summaries(&guide.examples)),
                    error: Some(format!("no example named {}", py_repr(topic))),
                    ..GuideAnswer::default()
                },
            },
        };
        Ok(json_response(StatusCode::OK, &answer))
    })
}

// ── The services ──

/// How many services the listing holds; past it, the answer says `truncated`.
pub const SERVICE_ARRIVAL_LIMIT: usize = 1000;
/// How far past now the traces and logs reads reach, for records stamped by a clock that runs
/// ahead. The metrics read has no upper bound.
const SERVICE_ARRIVAL_CLOCK_SKEW: Duration = Duration::days(1);
const DEFAULT_SERVICES_LOOKBACK_SECONDS: i64 = 24 * 3600;
/// The telemetry tables keep 30 days.
const MAX_SERVICES_LOOKBACK_SECONDS: i64 = 30 * 24 * 3600;

/// What a refused read's caller is told to wait, in seconds.
const BUSY_RETRY_AFTER_SECONDS: u32 = 5;
const BUSY_MESSAGE: &str = "Struct's telemetry reads are busy right now. Try again in 5 seconds.";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignalArrival {
    #[serde(serialize_with = "serialize_datetime")]
    last_seen_at: DateTime<Utc>,
    count: u64,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct ServiceArrival {
    service_name: String,
    traces: Option<SignalArrival>,
    logs: Option<SignalArrival>,
    metrics: Option<SignalArrival>,
}

#[derive(Serialize)]
struct ServicesResponse {
    #[serde(serialize_with = "serialize_datetime")]
    since: DateTime<Utc>,
    services: Vec<ServiceArrival>,
    truncated: bool,
}

fn telemetry(ctx: &Ctx) -> Result<Telemetry, ApiError> {
    ctx.app.telemetry().cloned().ok_or_else(|| {
        tracing::error!("telemetry is not configured: the server was built without a reader");
        ApiError::internal()
    })
}

/// The answer to a read that failed: `503 telemetry_query_busy` when ClickHouse refused it for
/// capacity, else a 500 that says nothing of the failure, which is logged.
pub(crate) fn read_failed(route: &str, error: ReadError) -> ApiError {
    match error {
        ReadError::Busy(message) => {
            tracing::warn!(route, %message, "telemetry read refused for capacity, answered busy");
            ApiError::typed(
                StatusCode::SERVICE_UNAVAILABLE,
                "telemetry_query_busy",
                BUSY_MESSAGE,
            )
            .with_header(RETRY_AFTER, HeaderValue::from(BUSY_RETRY_AFTER_SECONDS))
        }
        ReadError::Failed(message) => {
            tracing::error!(route, %message, "telemetry read failed");
            ApiError::internal()
        }
    }
}

/// `list_service_arrivals`'s cut: the first [`SERVICE_ARRIVAL_LIMIT`] names of all the reads
/// together, which are complete since each read returns its first limit + 1 names, and whether
/// there were more.
fn listing(arrivals: Vec<Arrival>) -> (Vec<ServiceArrival>, bool) {
    let names: BTreeSet<String> = arrivals.iter().map(|a| a.service_name.clone()).collect();
    let truncated = names.len() > SERVICE_ARRIVAL_LIMIT;
    let kept: BTreeSet<String> = names.into_iter().take(SERVICE_ARRIVAL_LIMIT).collect();
    let mut by_service: BTreeMap<String, ServiceArrival> = BTreeMap::new();
    for arrival in arrivals {
        if !kept.contains(&arrival.service_name) {
            continue;
        }
        let service = by_service
            .entry(arrival.service_name.clone())
            .or_insert_with(|| ServiceArrival {
                service_name: arrival.service_name.clone(),
                ..ServiceArrival::default()
            });
        let signal = SignalArrival {
            last_seen_at: arrival.last_seen_at,
            count: arrival.count,
        };
        match arrival.signal {
            "traces" => service.traces = Some(signal),
            "logs" => service.logs = Some(signal),
            _ => service.metrics = Some(signal),
        }
    }
    (by_service.into_values().collect(), truncated)
}

/// `GET /api/telemetry/services`: each service with telemetry records in the window, with its
/// newest record's own timestamp and the count of its traces, logs and metrics.
pub(crate) fn list_services(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let values = query_values(ctx.query.as_deref());
        let mut issues = Issues::new();
        let since_seconds = query_int(
            &mut issues,
            "since_seconds",
            &values,
            DEFAULT_SERVICES_LOOKBACK_SECONDS,
            Some(60),
            Some(MAX_SERVICES_LOOKBACK_SECONDS),
        );
        issues.finish()?;
        let telemetry = telemetry(&ctx)?;
        let now = ctx.app.clock().now();
        let since = now - Duration::seconds(since_seconds);
        let arrivals = telemetry
            .service_arrivals(
                since,
                now + SERVICE_ARRIVAL_CLOCK_SKEW,
                SERVICE_ARRIVAL_LIMIT,
            )
            .await
            .map_err(|error| read_failed("list_telemetry_services", error))?;
        let (services, truncated) = listing(arrivals);
        Ok(json_response(
            StatusCode::OK,
            &ServicesResponse {
                since,
                services,
                truncated,
            },
        ))
    })
}

// ── Session filter options ──

#[derive(Serialize)]
struct FilterOptionsResponse {
    values: Vec<String>,
}

/// `GET /api/telemetry/sessions/filter-options`: distinct values for session filter dropdowns.
pub(crate) fn get_session_filter_options(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let values = query_values(ctx.query.as_deref());
        let mut issues = Issues::new();
        let kind = query_literal(&mut issues, "kind", &values, &FILTER_OPTION_KINDS, None);
        let search = values.get("search").cloned();
        let key = values.get("key").cloned();
        let window_hours = query_int(
            &mut issues,
            "window_hours",
            &values,
            DEFAULT_WINDOW_HOURS,
            Some(1),
            Some(MAX_WINDOW_HOURS),
        );
        let limit = query_int(
            &mut issues,
            "limit",
            &values,
            DEFAULT_LIMIT,
            Some(1),
            Some(MAX_LIMIT),
        );
        issues.finish()?;
        let Some(kind) = kind.as_deref().and_then(FilterOptionKind::parse) else {
            return Err(ApiError::internal());
        };
        if kind.requires_key() && key.as_deref().is_none_or(str::is_empty) {
            return Err(ApiError::text(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("key query param is required when kind={}", kind.as_str()),
            ));
        }
        let telemetry = telemetry(&ctx)?;
        let request = FilterOptionsRequest {
            kind,
            search,
            key,
            window_hours: window_hours as u32,
            limit: limit as u32,
        };
        let options = session_filter_options(&telemetry, &request)
            .await
            .map_err(|error| read_failed("get_session_filter_options", error))?;
        Ok(json_response(
            StatusCode::OK,
            &FilterOptionsResponse { values: options },
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guide_version_is_derived_from_the_text_it_serves() {
        let data: Value = serde_json::from_str(GUIDE_DATA).unwrap();
        assert_eq!(guide().version, data["version"].as_str().unwrap());
        assert!(guide().examples.len() > 20);
    }

    #[test]
    fn the_guide_sends_readers_only_to_what_this_release_has() {
        let elsewhere = [
            "query_struct_telemetry",
            "describe_telemetry",
            "probe_condition",
            "condition_guide",
            "list_deployments",
            "synthetic",
            "saved quer",
            "dashboard",
        ];
        let guide = guide();
        let texts = std::iter::once(("the guide", guide.guide.as_str())).chain(
            guide
                .examples
                .iter()
                .map(|example| (example.name.as_str(), example.text.as_str())),
        );
        for (name, text) in texts {
            // The describe route answers 422 without the signal it describes.
            for (at, _) in text.match_indices("/api/telemetry/describe") {
                let rest = &text[at + "/api/telemetry/describe".len()..];
                assert!(
                    rest.starts_with("?signal="),
                    "{name} names describe without a signal"
                );
            }
            let text = text.to_lowercase();
            for word in elsewhere {
                assert!(!text.contains(word), "{name} names {word}");
            }
        }
    }

    fn arrival(service: &str, signal: &'static str) -> Arrival {
        Arrival {
            service_name: service.into(),
            signal,
            last_seen_at: DateTime::parse_from_rfc3339("2026-12-02T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            count: 1,
        }
    }

    #[test]
    fn the_listing_keeps_the_first_names_of_all_reads_together() {
        // Each read returns its first limit + 1 names; together they are complete up to the
        // limit's name, whichever read named them.
        let mut arrivals: Vec<Arrival> = (0..=SERVICE_ARRIVAL_LIMIT)
            .map(|i| arrival(&format!("s{i:04}"), "traces"))
            .collect();
        arrivals.push(arrival("a-metrics-only", "metrics"));
        let (services, truncated) = listing(arrivals);
        assert!(truncated);
        assert_eq!(services.len(), SERVICE_ARRIVAL_LIMIT);
        assert_eq!(services[0].service_name, "a-metrics-only");
        assert!(services[0].traces.is_none() && services[0].metrics.is_some());
        assert_eq!(
            services.last().unwrap().service_name,
            format!("s{:04}", SERVICE_ARRIVAL_LIMIT - 2)
        );
    }
}
