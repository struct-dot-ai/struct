//! The limits that protect the process, over real sockets: the requests in flight, the time limit,
//! a client that leaves in the middle of a body, and a handler that panics. After each, the server
//! answers the next request.

mod support;

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::time::SystemClock;
use struct_api::{router, serve, ApiConfig, App, AppParts, InstallationKeys, Limits};
use support::ControlledStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct Running {
    address: SocketAddr,
    store: Arc<ControlledStore>,
    admin_key: String,
    _stop: tokio::sync::oneshot::Sender<()>,
}

async fn start(limits: Limits) -> Running {
    let store = Arc::new(ControlledStore::default());
    let admin_key = struct_api::auth::keys::new_admin_key();
    ensure_admin_key(
        store.as_ref(),
        &SystemClock,
        AdminKeySource::Given(admin_key.clone()),
    )
    .await
    .unwrap();
    let app = App::new(AppParts {
        store: store.clone(),
        clock: Arc::new(SystemClock),
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(serve(
        listener,
        router(InstallationKeys::new(app), limits),
        async {
            let _ = stopped.await;
        },
    ));
    Running {
        address,
        store,
        admin_key,
        _stop: stop,
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// One request on a new connection, read to the end.
async fn exchange(address: SocketAddr, request: String) -> Reply {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    Reply {
        status,
        headers,
        body: body.to_owned(),
    }
}

fn get_me(key: &str) -> String {
    format!("GET /api/me HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n")
}

fn get_schema(key: &str) -> String {
    get_me(key).replace("/api/me", "/api/dashboard-schema")
}

#[tokio::test]
async fn a_request_over_the_in_flight_limit_is_refused_at_once_without_a_store_call() {
    let server = start(Limits {
        max_in_flight: 1,
        request_timeout: Duration::from_secs(10),
        ..Limits::default()
    })
    .await;
    server.store.hold_lookups.store(true, Ordering::SeqCst);
    let held = server.store.lookup_held.notified();
    let first = tokio::spawn(exchange(server.address, get_me(&server.admin_key)));
    held.await;
    let lookups = server.store.lookups();

    let refused = exchange(server.address, get_me(&server.admin_key)).await;
    assert_eq!(refused.status, 503);
    assert_eq!(refused.header("retry-after"), Some("1"));
    assert_eq!(
        refused.body,
        r#"{"detail":{"code":"server_busy","message":"Struct is busy. Retry later."}}"#
    );
    // A route whose every answer is private keeps that header when the server is busy.
    let evaluations = exchange(
        server.address,
        format!(
            "POST /api/monitors/evaluations/latest/query HTTP/1.1\r\nHost: localhost\r\n\
             Authorization: Bearer {}\r\nContent-Type: application/json\r\n\
             Content-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            server.admin_key
        ),
    )
    .await;
    assert_eq!(evaluations.status, 503);
    assert_eq!(
        evaluations.header("cache-control"),
        Some("private, no-store")
    );
    let schema = exchange(server.address, get_schema(&server.admin_key)).await;
    assert_eq!(schema.status, 503);
    assert_eq!(schema.header("cache-control"), Some("private, no-store"));
    assert_eq!(
        server.store.lookups(),
        lookups,
        "nothing ran for the refused request"
    );

    server.store.release_all();
    assert_eq!(first.await.unwrap().status, 200);
    assert_eq!(
        exchange(server.address, get_me(&server.admin_key))
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn a_request_over_the_time_limit_is_stopped_and_gives_its_place_back() {
    let server = start(Limits {
        max_in_flight: 1,
        request_timeout: Duration::from_millis(300),
        ..Limits::default()
    })
    .await;
    server.store.hold_lookups.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let stopped = exchange(server.address, get_me(&server.admin_key)).await;
    let took = started.elapsed();
    assert_eq!(stopped.status, 503);
    assert_eq!(stopped.body, r#"{"detail":"Request timed out"}"#);
    assert!(took >= Duration::from_millis(250), "stopped after {took:?}");
    let schema = exchange(server.address, get_schema(&server.admin_key)).await;
    assert_eq!(schema.body, r#"{"detail":"Request timed out"}"#);
    assert_eq!(schema.header("cache-control"), Some("private, no-store"));

    server.store.release_all();
    // This server was built without the dashboards.
    let schema = exchange(server.address, get_schema(&server.admin_key)).await;
    assert_eq!(schema.status, 500);
    assert_eq!(schema.header("cache-control"), Some("private, no-store"));
    assert_eq!(
        exchange(server.address, get_me(&server.admin_key))
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn a_client_that_leaves_in_the_middle_of_a_body_stores_nothing_and_frees_its_place() {
    let server = start(Limits {
        max_in_flight: 1,
        request_timeout: Duration::from_secs(10),
        ..Limits::default()
    })
    .await;
    let writes = server.store.writes();
    for _ in 0..2 {
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        let head = format!(
            "POST /api/ingest-keys/ HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\n\
             Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{{\"nam\r\n",
            server.admin_key
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        drop(stream);
        // With one place, a request that kept it would make every later one busy.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let reply = exchange(server.address, get_me(&server.admin_key)).await;
            if reply.status == 200 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the place was not freed: {}",
                reply.status
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    assert_eq!(server.store.writes(), writes, "no key was stored");
    assert_eq!(
        server.store.inner.keys().len(),
        1,
        "only the administrator key"
    );
}

#[tokio::test]
async fn a_handler_that_panics_answers_500_and_the_next_request_runs() {
    let server = start(Limits {
        max_in_flight: 1,
        ..Limits::default()
    })
    .await;
    server.store.panic_lookups.store(true, Ordering::SeqCst);
    let failed = exchange(server.address, get_me(&server.admin_key)).await;
    assert_eq!(failed.status, 500);
    assert_eq!(failed.body, r#"{"detail":"Internal Server Error"}"#);

    server.store.panic_lookups.store(false, Ordering::SeqCst);
    assert_eq!(
        exchange(server.address, get_me(&server.admin_key))
            .await
            .status,
        200
    );
}
