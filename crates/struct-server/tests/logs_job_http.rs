//! A job's request under debug and trace filters for the HTTP client's own crates, written through
//! the server's real log format and its bridge from `log`: no line names where the request went.
//! Unrelated requests at the same time still log, from call sites the job reached first too. It is
//! the only test in this binary, so the subscriber it installs for the whole process sees every
//! line, whichever thread writes it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::Method;
use serde_json::Value;
use struct_notify::destination::BoxFuture;
use struct_notify::outbound::{JobError, JobHttp};
use struct_notify::Resolve;
use struct_server::config::LogFormat;
use struct_server::logging::Lines;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// A loopback port that answers every request with `200` and `ok`.
async fn answering() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    port
}

/// Every name is loopback.
struct Loopback;

impl Resolve for Loopback {
    fn lookup<'a>(
        &'a self,
        _host: &'a str,
        _port: u16,
    ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
        Box::pin(async { Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_jobs_request_leaves_no_destination_in_the_logs() {
    let captured = Captured::default();
    // As `logging::init` installs it, `log`'s bridge included, under an operator's filter that
    // asks the HTTP client's crates for everything.
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            "debug,reqwest::connect=debug,hyper_util::client::legacy::connect::http=trace,\
             reqwest=trace,hyper=trace,hyper_util=trace,rustls=trace,tokio_rustls=trace",
        ))
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(Lines {
                    format: LogFormat::Json,
                })
                .with_writer(captured.clone()),
        )
        .try_init()
        .unwrap();
    let (job_port, other_port) = (answering().await, answering().await);
    let http = JobHttp::new(vec!["127.0.0.0/8".parse().unwrap()], None).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer job-bearer-marker"),
    );
    // The unrelated requests start once the job's first request is answered. The job is thus the
    // first to reach the connector's call sites, and the unrelated lines from them must still come.
    let (answered, first_answered) = tokio::sync::oneshot::channel();
    let job = async {
        let url = format!("http://job-destination.test:{job_port}/job-path-marker");
        let answer = http
            .send(Method::GET, &url, headers.clone(), 5 * SECOND, &Loopback)
            .await
            .unwrap();
        assert_eq!(answer.text().await.unwrap(), "ok");
        answered.send(()).unwrap();
        // A TLS handshake starts with the host name, and fails on a server that answers in plain
        // HTTP.
        let url = format!("https://job-destination.test:{job_port}/job-path-marker");
        let error = http
            .send(Method::GET, &url, headers.clone(), 5 * SECOND, &Loopback)
            .await
            .unwrap_err();
        assert_eq!(error, JobError::Tls);
    };
    // Unrelated work at the same time, through the same subscriber and bridge.
    let other = async {
        first_answered.await.unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(5 * SECOND)
            .resolve(
                "unrelated-request.test",
                SocketAddr::from(([127, 0, 0, 1], other_port)),
            )
            .build()
            .unwrap();
        for scheme in ["http", "https"] {
            tracing::info!(target: "logs_job_http", "unrelated {scheme} request");
            let _ = client
                .get(format!("{scheme}://unrelated-request.test:{other_port}/"))
                .send()
                .await;
        }
    };
    tokio::join!(job, other);
    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // The other requests' lines came through: the test's own, reqwest's through the bridge from
    // `log`, and the connector's with the address it reached.
    let written = |field: &str, value: &str, holding: &str| {
        lines.iter().any(|line| {
            line[field] == value && line["message"].as_str().unwrap_or("").contains(holding)
        })
    };
    let other_address = format!("127.0.0.1:{other_port}");
    assert!(
        written("target", "logs_job_http", "unrelated https request"),
        "{text}"
    );
    assert!(
        written(
            "log.target",
            "reqwest::connect",
            "https://unrelated-request.test"
        ),
        "{text}"
    );
    assert!(
        written(
            "target",
            "hyper_util::client::legacy::connect::http",
            &other_address
        ),
        "{text}"
    );
    let job_port_address = format!("127.0.0.1:{job_port}");
    let leaked: Vec<&str> = text
        .lines()
        .filter(|line| {
            ["job-destination", "job-path-marker", "job-bearer-marker"]
                .iter()
                .any(|marker| line.contains(marker))
                || line.contains(&job_port_address)
        })
        .collect();
    assert!(leaked.is_empty(), "{}", leaked.join("\n"));
}

const SECOND: Duration = Duration::from_secs(1);
