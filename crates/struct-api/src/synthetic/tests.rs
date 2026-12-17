//! The definition checks, one attempt, a run and a round, against local endpoints.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use chrono::Utc;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::metrics::v1::{metric, number_data_point};
use prost::Message;
use struct_credentials::Credentials;
use struct_notify::outbound::JobHttp;
use struct_notify::Network;

use super::rounds::{next_due, Outcome, RUN_BUDGET};
use super::store::{MemorySyntheticStore, SyntheticRecord, SyntheticStore};
use super::*;
use crate::store::telemetry::{MemoryMetricWriter, MetricWriter};

/// An endpoint on loopback: `/ok`, `/fail` (503), `/slow` (3 s), `/flaky` (503 then 200),
/// `/hop` (302 to `/echo` on the same origin), `/away` (302 to `to`, another origin) and `/echo`
/// (the `x-secret` header it was sent, as its body).
async fn endpoint(to: Option<String>) -> (String, Arc<AtomicUsize>) {
    let flaky = Arc::new(AtomicUsize::new(0));
    let calls = flaky.clone();
    let app = Router::new()
        .route("/ok", get(|| async { "all good" }))
        .route("/fail", get(|| async { StatusCode::SERVICE_UNAVAILABLE }))
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                "late"
            }),
        )
        .route(
            "/flaky",
            get(move || {
                let calls = calls.clone();
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        "back".into_response()
                    }
                }
            }),
        )
        .route(
            "/hop",
            get(|| async { (StatusCode::FOUND, [("location", "/echo")]) }),
        )
        .route(
            "/away",
            get(move || {
                let to = to.clone().unwrap_or_default();
                async move { (StatusCode::FOUND, [("location", to)]) }
            }),
        )
        .route(
            "/echo",
            get(|headers: HeaderMap| async move {
                headers
                    .get("x-secret")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| format!("secret={v}"))
                    .unwrap_or_else(|| "no secret".to_owned())
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), flaky)
}

fn loopback() -> JobHttp {
    JobHttp::new(vec!["127.0.0.1".parse::<Network>().unwrap()], None).unwrap()
}

fn key() -> Credentials {
    Credentials::from_key_text("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap()
}

fn synthetics(store: Arc<dyn SyntheticStore>) -> Synthetics {
    Synthetics {
        retry_pause: Duration::ZERO,
        ..Synthetics::new(store, loopback(), key())
    }
}

fn request(url: &str) -> Request {
    Request {
        url: url.to_owned(),
        method: http::Method::GET,
        headers: Vec::new(),
        timeout: Duration::from_secs(2),
        assertions: Assertions::default(),
    }
}

fn record(id: &str, url: &str) -> SyntheticRecord {
    let now = Utc::now();
    SyntheticRecord {
        id: id.to_owned(),
        name: format!("check {id}"),
        url: url.to_owned(),
        method: "GET".to_owned(),
        headers: None,
        interval_seconds: 60,
        timeout_seconds: 2,
        assertions: Assertions::default().stored(),
        locations: vec![LOCATION.to_owned()],
        enabled: true,
        alert_monitor_id: None,
        created_by: None,
        next_run_at: None,
        consecutive_failures: 0,
        last_run_at: None,
        last_success_at: None,
        last_status_code: None,
        last_duration_ms: None,
        last_error: None,
        created_at: now,
        updated_at: now,
    }
}

#[test]
fn a_url_must_be_an_http_endpoint_without_credentials_or_fragment() {
    assert!(check_url("https://api.example.com/health?full=1").is_ok());
    for url in [
        "ftp://api.example.com/",
        "https://user:pass@api.example.com/",
        "https://api.example.com/#top",
        " https://api.example.com/",
        "",
    ] {
        assert_eq!(check_url(url), Err(Refusal::UnsafeUrl), "{url}");
    }
    let long = format!("https://api.example.com/{}", "a".repeat(MAX_URL_LENGTH));
    assert_eq!(check_url(&long), Err(Refusal::UnsafeUrl));
}

#[test]
fn a_refused_header_is_named_by_its_place_never_its_value() {
    let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    assert!(check_headers(&[pair("X-Api-Key", "s3cr3t")]).is_ok());
    let refused = check_headers(&[pair("X-Ok", "1"), pair("Host", "evil.example")]).unwrap_err();
    assert!(refused.message().starts_with("Header 2 "), "{refused:?}");
    assert!(!refused.message().contains("evil"));
    let refused = check_headers(&[pair("X-Token", "bad\nvalue-s3cr3t")]).unwrap_err();
    assert!(!refused.message().contains("s3cr3t"));
    assert!(check_headers(&[pair("user-agent", "x")]).is_err());
    assert!(check_headers(&[pair("X-A", "1"), pair("x-a", "2")]).is_err());
    let many: Vec<_> = (0..=MAX_HEADERS)
        .map(|i| pair(&format!("X-{i}"), "v"))
        .collect();
    assert!(check_headers(&many).is_err());
}

#[test]
fn statuses_are_codes_or_classes() {
    assert_eq!(
        check_statuses(&["2XX".into(), "301".into(), "2xx".into()]).unwrap(),
        vec!["2xx", "301"]
    );
    assert!(check_statuses(&[]).is_err());
    assert!(check_statuses(&["600".into()]).is_err());
    assert!(check_statuses(&["2x0".into()]).is_err());
    assert!(status_matches(204, &["2xx".into()]));
    assert!(!status_matches(301, &["2xx".into()]));
    assert!(status_matches(301, &["301".into()]));
}

#[test]
fn a_head_request_can_not_look_in_a_body() {
    let assertions = Assertions {
        body_contains: Some("ok".into()),
        ..Assertions::default()
    };
    assert!(check_definition("https://example.com/", "HEAD", &[], &assertions).is_err());
    assert!(check_definition("https://example.com/", "GET", &[], &assertions).is_ok());
}

#[test]
fn headers_are_sealed_for_their_monitor_and_need_a_key() {
    let synthetics = synthetics(Arc::new(MemorySyntheticStore::new()));
    let headers = vec![("X-Api-Key".to_owned(), "s3cr3t".to_owned())];
    let sealed = synthetics.seal("mon-1", &headers).unwrap().unwrap();
    assert!(!sealed.contains("s3cr3t"));
    assert_eq!(synthetics.open("mon-1", Some(&sealed)).unwrap(), headers);
    assert!(synthetics.open("mon-2", Some(&sealed)).is_err());
    assert_eq!(synthetics.seal("mon-1", &[]).unwrap(), None);
    let keyless = Synthetics::in_memory();
    assert!(matches!(
        keyless.seal("mon-1", &headers),
        Err(Refusal::Invalid(_))
    ));
}

#[tokio::test]
async fn an_attempt_passes_fails_and_times_out_as_its_assertions_say() {
    let (base, _) = endpoint(None).await;
    let http = loopback();
    let resolver = struct_notify::SystemResolver;
    let ok = attempt::send(&http, &resolver, &request(&format!("{base}/ok"))).await;
    assert!(ok.passed, "{ok:?}");
    assert_eq!(ok.status_code, Some(200));
    assert_eq!(ok.tls_days_remaining, None);

    let failed = attempt::send(&http, &resolver, &request(&format!("{base}/fail"))).await;
    assert!(!failed.passed);
    assert_eq!(failed.error_type, Some("status"));
    assert_eq!(failed.status_code, Some(503));

    let mut wants_text = request(&format!("{base}/ok"));
    wants_text.assertions.body_contains = Some("missing".into());
    let failed = attempt::send(&http, &resolver, &wants_text).await;
    assert_eq!(failed.error_type, Some("assertion"));

    let mut quick = request(&format!("{base}/slow"));
    quick.timeout = Duration::from_millis(500);
    let failed = attempt::send(&http, &resolver, &quick).await;
    assert_eq!(failed.error_type, Some("timeout"));

    let refused = attempt::send(
        &JobHttp::default(),
        &resolver,
        &request(&format!("{base}/ok")),
    )
    .await;
    assert_eq!(refused.error_type, Some("unsafe_url"), "{refused:?}");
}

#[tokio::test]
async fn headers_follow_a_redirect_only_on_their_own_origin() {
    let (other, _) = endpoint(None).await;
    let (base, _) = endpoint(Some(format!("{other}/echo"))).await;
    let http = loopback();
    let resolver = struct_notify::SystemResolver;
    let mut same = request(&format!("{base}/hop"));
    same.headers = vec![("X-Secret".into(), "s3cr3t".into())];
    same.assertions.body_contains = Some("secret=s3cr3t".into());
    let followed = attempt::send(&http, &resolver, &same).await;
    assert!(followed.passed, "{followed:?}");

    let mut away = request(&format!("{base}/away"));
    away.headers = vec![("X-Secret".into(), "s3cr3t".into())];
    away.assertions.body_contains = Some("no secret".into());
    let followed = attempt::send(&http, &resolver, &away).await;
    assert!(followed.passed, "{followed:?}");
}

#[tokio::test]
async fn a_failed_attempt_is_made_once_more() {
    let (base, calls) = endpoint(None).await;
    let synthetics = synthetics(Arc::new(MemorySyntheticStore::new()));
    let result = synthetics.run(&request(&format!("{base}/flaky"))).await;
    assert!(result.attempt.passed);
    assert_eq!(result.attempts, 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let result = synthetics.run(&request(&format!("{base}/ok"))).await;
    assert_eq!(result.attempts, 1);
}

fn gauges(bytes: &[u8]) -> Vec<(String, f64)> {
    let request = ExportMetricsServiceRequest::decode(bytes).unwrap();
    let mut found = Vec::new();
    for resource in request.resource_metrics {
        for scope in resource.scope_metrics {
            for metric in scope.metrics {
                if let Some(metric::Data::Gauge(gauge)) = metric.data {
                    for point in gauge.data_points {
                        let value = match point.value {
                            Some(number_data_point::Value::AsDouble(v)) => v,
                            Some(number_data_point::Value::AsInt(v)) => v as f64,
                            None => f64::NAN,
                        };
                        found.push((metric.name.clone(), value));
                    }
                }
            }
        }
    }
    found
}

fn value(points: &[(String, f64)], name: &str) -> f64 {
    points
        .iter()
        .find(|(n, _)| n == name)
        .unwrap_or_else(|| panic!("no {name} in {points:?}"))
        .1
}

#[tokio::test]
async fn a_round_runs_each_due_monitor_once_and_counts_failures_in_a_row() {
    let (base, _) = endpoint(None).await;
    let store = Arc::new(MemorySyntheticStore::new());
    store
        .add(record("up", &format!("{base}/ok")), 50)
        .await
        .unwrap();
    store
        .add(record("down", &format!("{base}/fail")), 50)
        .await
        .unwrap();
    let writer = MemoryMetricWriter::new();
    let runner = Runner {
        synthetics: synthetics(store.clone()),
        writer: Arc::new(writer.clone()),
    };
    let tick = Utc::now();
    // Two copies of the schedule at once: each run is made by one of them.
    let (a, b) = tokio::join!(runner.round(tick), runner.round(tick));
    let mut outcomes: Vec<_> = a.unwrap().into_iter().chain(b.unwrap()).collect();
    outcomes.sort_by(|x, y| x.0.cmp(&y.0));
    let made: Vec<_> = outcomes
        .iter()
        .filter(|(_, outcome)| *outcome != Outcome::NotDue)
        .cloned()
        .collect();
    assert_eq!(
        made,
        vec![
            ("down".to_owned(), Outcome::Failed),
            ("up".to_owned(), Outcome::Passed)
        ]
    );
    assert_eq!(writer.written().len(), 2);
    let down = store.get("down").await.unwrap().unwrap();
    assert_eq!(down.consecutive_failures, 1);
    assert_eq!(down.last_status_code, Some(503));
    assert_eq!(down.next_run_at, Some(next_due(tick, 60)));
    assert!(down.last_error.as_deref().unwrap().starts_with("status:"));

    // Not due again until its interval is up; then a second failure in a row.
    assert!(runner.round(tick).await.unwrap().is_empty());
    let later = tick + chrono::Duration::seconds(60);
    runner.round(later).await.unwrap();
    assert_eq!(
        store
            .get("down")
            .await
            .unwrap()
            .unwrap()
            .consecutive_failures,
        2
    );
    assert_eq!(
        store.get("up").await.unwrap().unwrap().consecutive_failures,
        0
    );
    let last = writer.written();
    let points: Vec<_> = last.iter().map(|bytes| gauges(bytes)).collect();
    let failures: Vec<f64> = points
        .iter()
        .map(|p| value(p, otlp::CONSECUTIVE_FAILURES))
        .collect();
    assert!(failures.contains(&2.0), "{failures:?}");
    assert!(points.iter().all(|p| value(p, otlp::ATTEMPTS) >= 1.0));
    assert!(points
        .iter()
        .any(|p| value(p, otlp::SUCCESS) == 1.0 && value(p, otlp::DURATION) >= 0.0));
}

#[tokio::test]
async fn a_run_whose_points_are_refused_is_recorded_and_said_unstored() {
    let (base, _) = endpoint(None).await;
    let store = Arc::new(MemorySyntheticStore::new());
    store
        .add(record("up", &format!("{base}/ok")), 50)
        .await
        .unwrap();
    let writer = MemoryMetricWriter::new();
    writer.refuse(Some("the collector answered 503"));
    let runner = Runner {
        synthetics: synthetics(store.clone()),
        writer: Arc::new(writer.clone()),
    };
    let outcomes = runner.round(Utc::now()).await.unwrap();
    assert_eq!(outcomes, vec![("up".to_owned(), Outcome::Unstored)]);
    assert!(store
        .get("up")
        .await
        .unwrap()
        .unwrap()
        .last_run_at
        .is_some());
}

#[tokio::test]
async fn a_run_without_the_time_it_needs_is_left_due() {
    let store = Arc::new(MemorySyntheticStore::new());
    store
        .add(record("up", "http://127.0.0.1:9/"), 50)
        .await
        .unwrap();
    let runner = Runner {
        synthetics: synthetics(store.clone()),
        writer: Arc::new(MemoryMetricWriter::new()),
    };
    let outcome = runner
        .run_monitor("up", Utc::now(), Duration::from_secs(1))
        .await;
    assert_eq!(outcome, Outcome::Late);
    assert_eq!(store.get("up").await.unwrap().unwrap().next_run_at, None);
    assert!(RUN_BUDGET >= rounds::run_time_needed(MAX_TIMEOUT_SECONDS, RETRY_PAUSE));
}

#[test]
fn the_alert_fires_after_two_failed_runs_in_a_row() {
    let condition = alert::condition("mon-1", "checkout", 300);
    let text = condition.to_string();
    assert!(text.contains(otlp::CONSECUTIVE_FAILURES), "{text}");
    assert_eq!(alert::FAILED_RUNS, 2);
    assert_eq!(alert::window_seconds(300), 600);
}

/// Refuses its first write, as the collector does on a connection it closed while idle.
#[derive(Default)]
struct FailsFirst {
    calls: AtomicUsize,
    inner: MemoryMetricWriter,
}

impl MetricWriter for FailsFirst {
    fn write_metrics(&self, request: Vec<u8>) -> crate::store::telemetry::WriteFuture<'_> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err("error sending request".to_owned());
            }
            self.inner.write_metrics(request).await
        })
    }
}

#[tokio::test]
async fn a_failed_write_of_a_runs_points_is_made_once_more() {
    let (base, _) = endpoint(None).await;
    let store = Arc::new(MemorySyntheticStore::new());
    store
        .add(record("up", &format!("{base}/ok")), 50)
        .await
        .unwrap();
    let writer = Arc::new(FailsFirst::default());
    let runner = Runner {
        synthetics: synthetics(store.clone()),
        writer: writer.clone(),
    };
    let outcomes = runner.round(Utc::now()).await.unwrap();
    assert_eq!(outcomes, vec![("up".to_owned(), Outcome::Passed)]);
    assert_eq!(writer.calls.load(Ordering::SeqCst), 2);
    assert_eq!(writer.inner.written().len(), 1);
}
