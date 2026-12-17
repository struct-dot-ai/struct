//! A synthetic monitor's run as one OTLP metrics request: up to five gauges.
//!
//! - `synthetic.monitor.success`: 1 for a pass, 0 for a fail.
//! - `synthetic.monitor.duration`: seconds the stored attempt took.
//! - `synthetic.monitor.attempts`: 1, or 2 when the first attempt failed.
//! - `synthetic.monitor.consecutive_failures`: failed runs in a row up to and including this one,
//!   0 for a pass. The store keeps the count; the alert compares the latest one with a number, so
//!   a run that did not happen is never a failed one and a point delivered twice changes nothing.
//! - `synthetic.monitor.tls.days_remaining`: days until the certificate of the connection that
//!   answered expires, when it had one.
//!
//! The synthetic monitor is the resource: its name is `service.name`, and its id and the location
//! the run was made from say which series are its own. Success and duration also carry the
//! answer's status code, and on a fail why it failed (`error.type`).
//!
//! The count is written under a resource of its own, which carries only what an edit can't change:
//! the id and the location. A series is told apart by its whole resource, so a count written
//! under the name or the URL would become a new series when either is edited.

use chrono::{DateTime, Utc};
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, InstrumentationScope, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{
    metric, number_data_point, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;

use super::RunResult;

pub const SCOPE_NAME: &str = "struct.synthetic_monitor";
/// What marks a point as written for a synthetic monitor.
pub const BRIDGE: &str = "synthetic_monitor";
pub const SUCCESS: &str = "synthetic.monitor.success";
pub const DURATION: &str = "synthetic.monitor.duration";
pub const ATTEMPTS: &str = "synthetic.monitor.attempts";
pub const CONSECUTIVE_FAILURES: &str = "synthetic.monitor.consecutive_failures";
pub const TLS_DAYS_REMAINING: &str = "synthetic.monitor.tls.days_remaining";
pub const MONITOR_ID_ATTRIBUTE: &str = "struct.synthetic.monitor_id";
pub const LOCATION_ATTRIBUTE: &str = "struct.synthetic.location";
/// `service.name` of every synthetic monitor's count series: the runner's, never the monitor's.
pub const COUNT_SERVICE_NAME: &str = "struct-synthetic-monitors";

/// What makes a synthetic monitor's series one resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub monitor_id: String,
    pub name: String,
    pub url: String,
    pub location: String,
}

impl Identity {
    /// The resource of every gauge but the count, sorted by key.
    pub fn resource(&self) -> Vec<(String, String)> {
        let parsed = reqwest::Url::parse(&self.url).ok();
        let scheme = parsed
            .as_ref()
            .map(|url| url.scheme().to_owned())
            .unwrap_or_default();
        let host = parsed
            .as_ref()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
        let port = parsed
            .as_ref()
            .and_then(reqwest::Url::port_or_known_default)
            .unwrap_or(0);
        let mut pairs = vec![
            ("service.name".to_owned(), self.name.clone()),
            ("server.address".to_owned(), host),
            ("server.port".to_owned(), port.to_string()),
            ("url.scheme".to_owned(), scheme),
            ("struct.bridge".to_owned(), BRIDGE.to_owned()),
            (MONITOR_ID_ATTRIBUTE.to_owned(), self.monitor_id.clone()),
            (LOCATION_ATTRIBUTE.to_owned(), self.location.clone()),
        ];
        pairs.sort();
        pairs
    }

    /// The count's resource: the same for the synthetic monitor's whole life.
    pub fn count_resource(&self) -> Vec<(String, String)> {
        let mut pairs = vec![
            ("service.name".to_owned(), COUNT_SERVICE_NAME.to_owned()),
            ("struct.bridge".to_owned(), BRIDGE.to_owned()),
            (MONITOR_ID_ATTRIBUTE.to_owned(), self.monitor_id.clone()),
            (LOCATION_ATTRIBUTE.to_owned(), self.location.clone()),
        ];
        pairs.sort();
        pairs
    }
}

fn text(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }),
        ..Default::default()
    }
}

fn point(at_ns: u64, value: f64, status: Option<u16>, error_type: Option<&str>) -> NumberDataPoint {
    let mut attributes = Vec::new();
    if let Some(status) = status {
        attributes.push(KeyValue {
            key: "http.response.status_code".to_owned(),
            value: Some(AnyValue {
                value: Some(any_value::Value::IntValue(i64::from(status))),
            }),
            ..Default::default()
        });
    }
    if let Some(error_type) = error_type {
        attributes.push(text("error.type", error_type));
    }
    NumberDataPoint {
        attributes,
        time_unix_nano: at_ns,
        value: Some(number_data_point::Value::AsDouble(value)),
        ..Default::default()
    }
}

fn gauge(name: &str, unit: &str, description: &str, point: NumberDataPoint) -> Metric {
    Metric {
        name: name.to_owned(),
        unit: unit.to_owned(),
        description: description.to_owned(),
        data: Some(metric::Data::Gauge(Gauge {
            data_points: vec![point],
        })),
        ..Default::default()
    }
}

fn resource_metrics(resource: Vec<(String, String)>, metrics: Vec<Metric>) -> ResourceMetrics {
    ResourceMetrics {
        resource: Some(Resource {
            attributes: resource
                .iter()
                .map(|(key, value)| text(key, value))
                .collect(),
            ..Default::default()
        }),
        scope_metrics: vec![ScopeMetrics {
            scope: Some(InstrumentationScope {
                name: SCOPE_NAME.to_owned(),
                ..Default::default()
            }),
            metrics,
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// The request for one run made at `at`, the `consecutive_failures`-th failed run in a row (0 for
/// a pass).
pub fn run_request(
    identity: &Identity,
    result: &RunResult,
    at: DateTime<Utc>,
    consecutive_failures: i64,
) -> ExportMetricsServiceRequest {
    let at_ns = at.timestamp_nanos_opt().unwrap_or_default().max(0) as u64;
    let attempt = &result.attempt;
    let mut gauges = vec![
        gauge(
            SUCCESS,
            "1",
            "1 when the run passed, 0 when it failed.",
            point(
                at_ns,
                if attempt.passed { 1.0 } else { 0.0 },
                attempt.status_code,
                attempt.error_type,
            ),
        ),
        gauge(
            DURATION,
            "s",
            "How long the run's stored attempt took.",
            point(
                at_ns,
                attempt.duration_seconds,
                attempt.status_code,
                attempt.error_type,
            ),
        ),
        gauge(
            ATTEMPTS,
            "{attempt}",
            "Attempts the run took: 2 when the first one failed.",
            point(at_ns, f64::from(result.attempts), None, None),
        ),
    ];
    if let Some(days) = attempt.tls_days_remaining {
        gauges.push(gauge(
            TLS_DAYS_REMAINING,
            "d",
            "Days until the endpoint's certificate expires.",
            point(at_ns, days, None, None),
        ));
    }
    let count = gauge(
        CONSECUTIVE_FAILURES,
        "{run}",
        "Failed runs in a row up to and including this one; 0 for a pass.",
        point(at_ns, consecutive_failures as f64, None, None),
    );
    ExportMetricsServiceRequest {
        resource_metrics: vec![
            resource_metrics(identity.resource(), gauges),
            resource_metrics(identity.count_resource(), vec![count]),
        ],
    }
}

/// [`run_request`], serialized.
pub fn run_request_bytes(
    identity: &Identity,
    result: &RunResult,
    at: DateTime<Utc>,
    consecutive_failures: i64,
) -> Vec<u8> {
    run_request(identity, result, at, consecutive_failures).encode_to_vec()
}
