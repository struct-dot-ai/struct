//! A scrape end to end on this machine: fetching through the outbound guard, and the minute's
//! scrape of every endpoint with its claims, deadlines, sealed sign-ins and records.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flate2::write::GzEncoder;
use flate2::Compression;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::metrics::v1::{metric::Data, number_data_point};
use prost::Message;
use struct_credentials::Credentials;
use struct_notify::outbound::JobHttp;
use struct_notify::SystemResolver;
use struct_scrape::fetch::Fetcher;
use struct_scrape::presets::{Auth, EndpointRequest, Invalid};
use struct_scrape::scrape::{Refused, MAX_ENDPOINTS, NOT_STORED, OUT_OF_TIME};
use struct_scrape::seal::{Sealer, NO_KEY};
use struct_scrape::store::{MemoryScrapeStore, ScrapeStore};
use struct_scrape::writer::{MemorySink, MetricSink};
use struct_scrape::Scrapes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What the endpoint answers: status line and headers, body, and how long it waits first.
#[derive(Clone)]
struct Answer {
    head: String,
    body: Vec<u8>,
    delay: Duration,
}

fn ok(body: &str) -> Answer {
    Answer {
        head: "HTTP/1.1 200 OK\r\ncontent-type: text/plain; version=0.0.4\r\n".into(),
        body: body.as_bytes().to_vec(),
        delay: Duration::ZERO,
    }
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

/// A local endpoint answering every request with `answer`, keeping each request's head.
async fn endpoint(answer: Answer) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let answer = answer.clone();
            let kept = kept.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                kept.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).into_owned());
                tokio::time::sleep(answer.delay).await;
                let mut out = answer.head.clone().into_bytes();
                out.extend_from_slice(
                    format!(
                        "content-length: {}\r\nconnection: close\r\n\r\n",
                        answer.body.len()
                    )
                    .as_bytes(),
                );
                out.extend_from_slice(&answer.body);
                let _ = socket.write_all(&out).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{address}/metrics"), seen)
}

fn fetcher() -> Fetcher {
    let http = JobHttp::new(vec!["127.0.0.0/8".parse().unwrap()], None).unwrap();
    Fetcher::new(http, Arc::new(SystemResolver))
}

fn key() -> Credentials {
    Credentials::from_key_text("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=").unwrap()
}

fn scrapes(store: Arc<MemoryScrapeStore>, sealer: Credentials) -> Scrapes {
    Scrapes::new(store, Arc::new(sealer), fetcher())
}

fn generic(name: &str, url: &str) -> EndpointRequest {
    EndpointRequest {
        preset: "generic".into(),
        name: Some(name.into()),
        url: Some(url.into()),
        enabled: true,
        ..EndpointRequest::default()
    }
}

fn gauges(bodies: &[Vec<u8>], name: &str) -> Vec<(String, f64)> {
    let mut found = Vec::new();
    for body in bodies {
        let request = ExportMetricsServiceRequest::decode(body.as_slice()).unwrap();
        for entry in request.resource_metrics {
            let service = entry
                .resource
                .as_ref()
                .and_then(|resource| {
                    resource
                        .attributes
                        .iter()
                        .find(|pair| pair.key == "service.name")
                })
                .and_then(|pair| pair.value.as_ref())
                .map(|value| format!("{value:?}"))
                .unwrap_or_default();
            for scope in entry.scope_metrics {
                for metric in scope
                    .metrics
                    .into_iter()
                    .filter(|metric| metric.name == name)
                {
                    if let Some(Data::Gauge(gauge)) = metric.data {
                        for point in gauge.data_points {
                            if let Some(number_data_point::Value::AsDouble(value)) = point.value {
                                found.push((service.clone(), value));
                            }
                        }
                    }
                }
            }
        }
    }
    found
}

#[tokio::test]
async fn a_fetch_signs_in_and_returns_the_body_and_its_type() {
    let (url, seen) = endpoint(ok("x 1\n")).await;
    let auth = Auth::Basic {
        username: "u".into(),
        password: "p".into(),
    };
    let fetched = fetcher().fetch(&url, &auth).await.unwrap();
    assert_eq!(
        (fetched.text.as_str(), fetched.content_type.as_str()),
        ("x 1\n", "text/plain; version=0.0.4")
    );
    let head = seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(head.contains("authorization: basic dtpw"), "{head}");
    assert!(
        head.contains("accept-encoding: gzip")
            && head.contains("user-agent: struct-metric-scrape/1")
    );
    let (url, seen) = endpoint(ok("x 1\n")).await;
    fetcher()
        .fetch(
            &url,
            &Auth::Bearer {
                token: "tok".into(),
            },
        )
        .await
        .unwrap();
    assert!(seen.lock().unwrap()[0].contains("authorization: Bearer tok"));
}

#[tokio::test]
async fn a_fetch_that_fails_says_why_without_the_url_or_the_secret() {
    let (url, _) = endpoint(Answer {
        head: "HTTP/1.1 503 Service Unavailable\r\n".into(),
        ..ok("secret-body")
    })
    .await;
    let error = fetcher()
        .fetch(
            &url,
            &Auth::Bearer {
                token: "tok-secret".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.0, "the endpoint answered HTTP 503");
    let (url, _) = endpoint(Answer {
        head: "HTTP/1.1 302 Found\r\nlocation: http://169.254.169.254/\r\n".into(),
        ..ok("")
    })
    .await;
    assert_eq!(
        fetcher().fetch(&url, &Auth::None).await.unwrap_err().0,
        "the endpoint answered HTTP 302"
    );
    let (url, _) = endpoint(ok("x{kind=\"bad\u{0}\"} 1\n")).await;
    let mut invalid = ok("").clone();
    invalid.body = b"x{kind=\"bad\xff\"} 1\n".to_vec();
    let (bad, _) = endpoint(invalid).await;
    assert_eq!(
        fetcher().fetch(&bad, &Auth::None).await.unwrap_err().0,
        "the endpoint's answer is not valid UTF-8"
    );
    assert!(fetcher().fetch(&url, &Auth::None).await.is_ok());
    // Not public, and no allowed network holds it.
    let public_only = Fetcher::new(
        JobHttp::new(Vec::new(), None).unwrap(),
        Arc::new(SystemResolver),
    );
    let error = public_only.fetch(&url, &Auth::None).await.unwrap_err();
    assert!(
        error.0.starts_with("the endpoint was not fetched:") && !error.0.contains("127.0.0.1"),
        "{}",
        error.0
    );
    let (slow, _) = endpoint(Answer {
        delay: Duration::from_millis(1500),
        ..ok("x 1\n")
    })
    .await;
    let error = fetcher()
        .with_limits(Duration::from_millis(300), 1 << 20)
        .fetch(&slow, &Auth::None)
        .await
        .unwrap_err();
    assert!(error.0.contains("did not answer"), "{}", error.0);
}

#[tokio::test]
async fn a_compressed_answer_is_read_within_the_limit_and_only_when_complete() {
    let gzipped = |body: Vec<u8>| Answer {
        head: "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\n".into(),
        body,
        delay: Duration::ZERO,
    };
    let (url, _) = endpoint(gzipped(gzip(b"x 1\n"))).await;
    assert_eq!(
        fetcher().fetch(&url, &Auth::None).await.unwrap().text,
        "x 1\n"
    );
    let mut two = gzip(b"x 1\n");
    two.extend(gzip(b"y 2\n"));
    let (url, _) = endpoint(gzipped(two)).await;
    assert_eq!(
        fetcher().fetch(&url, &Auth::None).await.unwrap().text,
        "x 1\ny 2\n"
    );
    // A few kilobytes that expand past the limit are refused while they expand.
    let bomb = gzip(&vec![b'a'; 4 << 20]);
    assert!(bomb.len() < 64 << 10);
    let (url, _) = endpoint(gzipped(bomb)).await;
    let error = fetcher()
        .with_limits(Duration::from_secs(5), 1 << 20)
        .fetch(&url, &Auth::None)
        .await
        .unwrap_err();
    assert_eq!(error.0, "the answer is larger than 1 MiB");
    let cut = gzip(b"x 1\ny 2\n");
    let (url, _) = endpoint(gzipped(cut[..cut.len() - 4].to_vec())).await;
    let error = fetcher().fetch(&url, &Auth::None).await.unwrap_err();
    assert!(
        error.0.contains("ended before it was complete"),
        "{}",
        error.0
    );
    let (url, _) = endpoint(gzipped(Vec::new())).await;
    assert!(fetcher().fetch(&url, &Auth::None).await.is_err());
    let (url, _) = endpoint(Answer {
        head: "HTTP/1.1 200 OK\r\ncontent-encoding: br\r\n".into(),
        ..ok("x")
    })
    .await;
    assert!(fetcher()
        .fetch(&url, &Auth::None)
        .await
        .unwrap_err()
        .0
        .contains("does not read"));
    let (url, _) = endpoint(ok(&"x 1\n".repeat(1000))).await;
    let error = fetcher()
        .with_limits(Duration::from_secs(5), 1 << 10)
        .fetch(&url, &Auth::None)
        .await
        .unwrap_err();
    assert!(error.0.starts_with("the answer is larger than"));
}

#[tokio::test]
async fn every_enabled_endpoint_is_scraped_once_a_minute_and_each_result_recorded() {
    let store = Arc::new(MemoryScrapeStore::new());
    let scrapes = scrapes(store.clone(), key());
    let (good, seen) = endpoint(ok("# TYPE queue_depth gauge\nqueue_depth 7\nup 0\n")).await;
    let (bad, _) = endpoint(Answer {
        head: "HTTP/1.1 500 Internal Server Error\r\n".into(),
        ..ok("")
    })
    .await;
    let (off, off_seen) = endpoint(ok("x 1\n")).await;
    let mut signed = generic("billing-db", &good);
    signed.auth_type = Some("bearer".into());
    signed.token = Some("tok-1".into());
    let first = scrapes.add(&signed, Some("admin")).await.unwrap();
    assert!(first
        .credentials
        .as_deref()
        .is_some_and(|sealed| sealed.starts_with("sv1.") && !sealed.contains("tok-1")));
    scrapes.add(&generic("broken", &bad), None).await.unwrap();
    let mut disabled = generic("off", &off);
    disabled.enabled = false;
    scrapes.add(&disabled, None).await.unwrap();

    let sink = Arc::new(MemorySink::default());
    let cycle = scrapes.scrape_all(sink.clone()).await.unwrap();
    assert_eq!(
        (cycle.active, cycle.endpoints, cycle.failed, cycle.skipped),
        (true, 2, 1, 0)
    );
    assert!(seen.lock().unwrap()[0].contains("authorization: Bearer tok-1"));
    assert!(off_seen.lock().unwrap().is_empty());
    let written = sink.written();
    let mut ups = gauges(&written, "up");
    ups.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(ups.len(), 2);
    assert!(ups[0].0.contains("billing-db") && ups[0].1 == 1.0);
    assert!(ups[1].0.contains("broken") && ups[1].1 == 0.0);
    assert_eq!(gauges(&written, "queue_depth").len(), 1);
    assert_eq!(gauges(&written, "exported_up").len(), 1);
    let listed = scrapes.list().await.unwrap();
    assert!(listed.scraping);
    let by_name = |name: &str| {
        listed
            .endpoints
            .iter()
            .find(|endpoint| endpoint.name == name)
            .unwrap()
            .clone()
    };
    let good_row = by_name("billing-db");
    assert_eq!(
        (good_row.last_error.as_deref(), good_row.last_samples),
        (None, Some(2))
    );
    assert_eq!(good_row.last_success_at, good_row.last_scrape_at);
    let bad_row = by_name("broken");
    assert_eq!(
        bad_row.last_error.as_deref(),
        Some("the endpoint answered HTTP 500")
    );
    assert!(bad_row.last_success_at.is_none() && bad_row.last_samples.is_none());
    assert!(by_name("off").last_scrape_at.is_none());

    // Another process's cycle in the same minute finds every endpoint taken.
    let again = scrapes.scrape_all(sink.clone()).await.unwrap();
    assert_eq!((again.endpoints, again.skipped), (0, 2));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_scrape_whose_points_are_not_stored_says_so_and_nothing_runs_without_a_writer() {
    let store = Arc::new(MemoryScrapeStore::new());
    let scrapes = scrapes(store.clone(), key());
    let (url, seen) = endpoint(ok("x 1\n")).await;
    scrapes.add(&generic("api", &url), None).await.unwrap();
    struct Unconfigured;
    impl MetricSink for Unconfigured {
        fn write_metrics(&self, _: Vec<u8>) -> struct_scrape::writer::WriteFuture<'_> {
            Box::pin(async { Err("never".into()) })
        }
        fn unconfigured(&self) -> Option<&'static str> {
            Some("no collector")
        }
    }
    let cycle = scrapes.scrape_all(Arc::new(Unconfigured)).await.unwrap();
    assert_eq!(
        (cycle.active, cycle.endpoints, cycle.unwritable),
        (true, 0, Some("no collector"))
    );
    assert!(seen.lock().unwrap().is_empty());
    let sink = Arc::new(MemorySink::default());
    sink.refuse(Some("collector at http://internal:4318 refused"));
    let cycle = scrapes.scrape_all(sink).await.unwrap();
    assert_eq!((cycle.failed, cycle.points), (1, 0));
    let row = store.endpoints(false).await.unwrap().remove(0);
    assert_eq!(row.last_error.as_deref(), Some(NOT_STORED));
    assert!(row.last_success_at.is_none());
    // Nothing enabled: the cycle is not active.
    scrapes.set_enabled(&row.id, false).await.unwrap();
    assert!(
        !scrapes
            .scrape_all(Arc::new(MemorySink::default()))
            .await
            .unwrap()
            .active
    );
}

#[tokio::test]
async fn a_write_that_fails_once_is_tried_again_and_the_scrape_is_stored() {
    let store = Arc::new(MemoryScrapeStore::new());
    let scrapes = scrapes(store.clone(), key());
    let (url, _) = endpoint(ok("x 1\n")).await;
    scrapes.add(&generic("api", &url), None).await.unwrap();
    /// Fails its first write, as a connection the collector closed while idle does.
    #[derive(Default)]
    struct FailsOnce {
        tried: Mutex<usize>,
        stored: Mutex<usize>,
    }
    impl MetricSink for FailsOnce {
        fn write_metrics(&self, _: Vec<u8>) -> struct_scrape::writer::WriteFuture<'_> {
            Box::pin(async move {
                let mut tried = self.tried.lock().unwrap();
                *tried += 1;
                if *tried == 1 {
                    return Err("connection closed before message completed".into());
                }
                *self.stored.lock().unwrap() += 1;
                Ok(())
            })
        }
    }
    let sink = Arc::new(FailsOnce::default());
    let cycle = scrapes.scrape_all(sink.clone()).await.unwrap();
    assert_eq!((cycle.failed, cycle.points), (0, 4));
    assert_eq!(*sink.stored.lock().unwrap(), 1, "one request, stored once");
    let row = store.endpoints(false).await.unwrap().remove(0);
    assert_eq!((row.last_error, row.last_samples), (None, Some(1)));
}

#[tokio::test]
async fn an_endpoint_the_cycle_did_not_finish_is_marked_and_nothing_it_started_runs_on() {
    let store = Arc::new(MemoryScrapeStore::new());
    let scrapes = scrapes(store.clone(), key()).with_cycle(Duration::from_millis(5600));
    let (slow, _) = endpoint(Answer {
        delay: Duration::from_secs(8),
        ..ok("x 1\n")
    })
    .await;
    let (fast, _) = endpoint(ok("y 1\n")).await;
    scrapes.add(&generic("slow", &slow), None).await.unwrap();
    scrapes.add(&generic("fast", &fast), None).await.unwrap();
    let started = std::time::Instant::now();
    let sink = Arc::new(MemorySink::default());
    let cycle = scrapes.scrape_all(sink.clone()).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(5600),
        "{:?}",
        started.elapsed()
    );
    assert_eq!((cycle.endpoints, cycle.failed), (2, 1));
    let rows = store.endpoints(false).await.unwrap();
    let slow_row = rows.iter().find(|row| row.name == "slow").unwrap();
    assert_eq!(slow_row.last_error.as_deref(), Some(OUT_OF_TIME));
    let written = sink.written().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sink.written().len(), written);
    assert_eq!(gauges(&sink.written(), "up").len(), 1);
}

#[tokio::test]
async fn adding_an_endpoint_checks_it_and_never_stores_a_sign_in_in_the_clear() {
    let store = Arc::new(MemoryScrapeStore::new());
    let without_key = scrapes(store.clone(), Credentials::default());
    let mut signed = generic("db", "https://metrics.example.com/metrics");
    signed.auth_type = Some("basic".into());
    signed.username = Some("u".into());
    signed.password = Some("p".into());
    assert_eq!(
        without_key.add(&signed, None).await.unwrap_err(),
        Refused::Invalid(Invalid::Endpoint(NO_KEY.into()))
    );
    assert!(without_key
        .add(
            &generic("open", "https://metrics.example.com/metrics"),
            None
        )
        .await
        .is_ok());
    assert_eq!(
        without_key
            .add(&generic("open", "https://other.example.com/metrics"), None)
            .await
            .unwrap_err(),
        Refused::NameTaken("open".into())
    );
    let with_key = scrapes(store.clone(), key());
    let stored = with_key.add(&signed, None).await.unwrap();
    let sealed = stored.credentials.clone().unwrap();
    assert!(!sealed.contains("\"p\""));
    assert_eq!(
        Sealer::open(&key(), &stored.id, &sealed).unwrap(),
        r#"{"password":"p","username":"u"}"#
    );
    assert!(Sealer::open(&key(), "another-endpoint", &sealed).is_err());
    for n in 2..MAX_ENDPOINTS {
        with_key
            .add(
                &generic(&format!("e{n}"), "https://metrics.example.com/m"),
                None,
            )
            .await
            .unwrap();
    }
    let error = with_key
        .add(&generic("one-more", "https://metrics.example.com/m"), None)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        Refused::Invalid(Invalid::Endpoint(format!(
            "An installation can have {MAX_ENDPOINTS} scrape endpoints."
        )))
    );
    assert_eq!(
        with_key.remove("missing").await.unwrap_err(),
        Refused::NotFound
    );
    assert_eq!(
        with_key.set_enabled("missing", true).await.unwrap_err(),
        Refused::NotFound
    );
    with_key.remove(&stored.id).await.unwrap();
    assert_eq!(
        store.endpoints(false).await.unwrap().len(),
        MAX_ENDPOINTS - 1
    );
}

#[tokio::test]
async fn a_test_scrape_says_what_came_back_and_stores_nothing() {
    let store = Arc::new(MemoryScrapeStore::new());
    let scrapes = scrapes(store.clone(), Credentials::default());
    let (url, _) = endpoint(ok(
        "# TYPE s summary\ns_count 1\ns_sum 2\n# TYPE g gauge\ng 1\nup 3\n",
    ))
    .await;
    let result = scrapes.test(&generic("svc", &url)).await.unwrap();
    assert!(result.ok && result.error.is_none());
    assert_eq!((result.samples, result.metric_count), (4, 3));
    let names: Vec<(&str, &str, usize)> = result
        .metrics
        .iter()
        .map(|m| (m.name.as_str(), m.kind.as_str(), m.samples))
        .collect();
    assert_eq!(
        names,
        [
            ("exported_up", "untyped", 1),
            ("g", "gauge", 1),
            ("s", "summary", 2)
        ]
    );
    assert_eq!(result.not_alertable, ["s"]);
    let (bad, _) = endpoint(ok("x one\n")).await;
    let result = scrapes.test(&generic("svc", &bad)).await.unwrap();
    assert_eq!(
        (result.ok, result.error.as_deref()),
        (false, Some("line 1: value is not a number"))
    );
    assert!(store.endpoints(false).await.unwrap().is_empty());
}
