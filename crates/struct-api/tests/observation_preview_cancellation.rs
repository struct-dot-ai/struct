//! An abandoned preview status stops its reads in ClickHouse: when the caller of
//! `GET /api/observations/previews/{id}` stops waiting, the counts and health reads end there too,
//! and leave no connection behind. ClickHouse stops a read whose connection closes only when the
//! read is read-only, which the reads say with `readonly`. Synthetic counter points of the preview
//! keep the counts read busy for several seconds, and the reads go through a proxy that counts the
//! connections left open. Not run by default: the test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_API_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_API_TEST_CLICKHOUSE_USER=default \
//! STRUCT_API_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-api --test observation_preview_cancellation -- --ignored --nocapture
//! ```
//!
//! Use a server of your own that nothing else needs. The test migrates a database of its own and
//! drops it when it passes (`STRUCT_API_TEST_KEEP=1` keeps it).

mod clickhouse_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use chrono::{DateTime, Duration as Span, TimeZone, Utc};
use http::Request;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::conformance::ADMIN_KEY;
use struct_api::observations::model::{DefinitionRow, DraftRow, OverlayRow, PublicationRow};
use struct_api::observations::{
    MemoryObservations, ObservationStore, Observations, ObservationsConfig,
};
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry, TelemetryReader};
use struct_api::store::MemoryStore;
use struct_api::time::FixedClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_telemetry::{ClickHouse, Connection};
use tower::ServiceExt;

const DRAFT: &str = "d0c5a1e0-0000-4000-8000-000000000007";
const PREVIEW: &str = "preview-d0c5a1e0-0000-4000-8000-000000000007-1";
/// The counts read of a status that waits must take this long: the status is abandoned after 2 s.
const SLOW: Duration = Duration::from_secs(6);
/// Counter points of one process, attached in copies until a status that waits takes [`SLOW`].
const POINTS: u64 = 3_000_000;
const MAX_COPIES: u32 = 100;

fn published() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 6, 1, 12, 0, 0).unwrap()
}

fn at(seconds: i64) -> DateTime<Utc> {
    published() + Span::seconds(seconds)
}

/// A 5-minute preview of one Observation for `checkout` in `production`, published at
/// [`published`], read at `now`, over `reads`.
async fn status(now: DateTime<Utc>, reads: Arc<dyn TelemetryReader>) -> (u16, Value) {
    let clock = Arc::new(FixedClock::new(published()));
    let memory = Arc::new(MemoryObservations::new(clock.clone()));
    let prefix = format!("observation_preview.{DRAFT}.1.");
    let counting = "c0c5a1e0-0000-4000-8000-000000000007";
    let actor = json!({"kind": "api_key", "channel": "api", "credentialId": "admin"});
    let validation = json!({"compiler": {"languageVersion": "0.1.0",
        "normalizationVersion": "sil-normalized/1", "artifactFormat": "sil-definition/1"},
        "validatedAgainstRevision": 0, "findings": []});
    let mut tx = memory.begin().await.unwrap();
    tx.get_or_create_scope("checkout", "production", "scope-1", "scope_inc_status")
        .await
        .unwrap();
    for (id, kind, overlay, completion, operations) in [
        (
            DRAFT,
            "baseline",
            None,
            None,
            json!([{"kind": "addObservation", "observationId": "job.done", "enabled": true,
                    "description": "When a job finishes",
                    "versions": [{"definitionId": "def_source", "description": null}]}]),
        ),
        (
            counting,
            "overlay",
            Some(PREVIEW.to_owned()),
            Some(json!({"expiresAfterSeconds": 300})),
            json!([{"kind": "addObservation", "observationId": format!("{prefix}job.done"),
                    "enabled": true, "description": "Preview of job.done",
                    "versions": [{"definitionId": "def_07preview", "description": null}]}]),
        ),
    ] {
        tx.create_draft(DraftRow {
            id: id.into(),
            scope_id: "scope-1".into(),
            target_kind: kind.into(),
            target_overlay_id: overlay,
            expected_target_revision: 0,
            dependencies: json!([]),
            completion,
            operations,
            validation: validation.clone(),
            created_by: Some("token:admin".into()),
            creator: Some(actor.clone()),
            created_at: published(),
        })
        .await
        .unwrap();
    }
    assert!(tx
        .create_overlay(OverlayRow {
            scope_id: "scope-1".into(),
            overlay_id: PREVIEW.into(),
            revision: 1,
            expires_at: at(300),
            expiry_generation: 1,
            ended_at: None,
            preview_id: Some(PREVIEW.into()),
            created_at: published(),
            updated_at: published(),
        })
        .await
        .unwrap());
    tx.record_publication(PublicationRow {
        id: "c0c5a1e0-0000-4000-8000-00000000bbbb".into(),
        scope_id: "scope-1".into(),
        draft_id: counting.into(),
        revision: 1,
        target_revision: 1,
        expires_at: Some(at(300)),
        published_by: Some("token:admin".into()),
        publisher: Some(actor),
        created_at: published(),
    })
    .await
    .unwrap();
    tx.create_or_get_definition(DefinitionRow {
        content_digest: "sha256:def_07preview".into(),
        id: "def_07preview".into(),
        artifact_format: "sil-definition/1".into(),
        language_version: "0.1.0".into(),
        normalization_version: "sil-normalized/1".into(),
        artifact_json: json!({"artifact_format": "sil-definition/1", "definition":
            {"target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"}}})
        .to_string(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    clock.set(now);

    let store = Arc::new(MemoryStore::new());
    ensure_admin_key(
        store.as_ref(),
        clock.as_ref(),
        AdminKeySource::Given(ADMIN_KEY.into()),
    )
    .await
    .unwrap();
    let app = App::new(AppParts {
        store,
        clock,
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_telemetry(Telemetry::new(reads))
    .with_observations(Observations::new(
        memory,
        ObservationsConfig {
            build_in_background: false,
            ..ObservationsConfig::default()
        },
    ));
    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/observations/previews/{PREVIEW}"))
        .header("host", "localhost")
        .header("authorization", format!("Bearer {ADMIN_KEY}"))
        .body(Body::empty())
        .unwrap();
    let response = router(InstallationKeys::new(app), Limits::default())
        .oneshot(request)
        .await
        .unwrap();
    let code = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn connection() -> Connection {
    Connection {
        endpoint: std::env::var("STRUCT_API_TEST_CLICKHOUSE")
            .expect("set STRUCT_API_TEST_CLICKHOUSE to a ClickHouse HTTP endpoint"),
        user: std::env::var("STRUCT_API_TEST_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
        password: std::env::var("STRUCT_API_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default(),
        timeout: Duration::from_secs(120),
    }
}

/// A TCP proxy in front of ClickHouse that relays everything and counts its open connections.
struct Proxy {
    address: std::net::SocketAddr,
    open: Arc<AtomicUsize>,
}

async fn proxy(upstream: String) -> Proxy {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = Proxy {
        address: listener.local_addr().unwrap(),
        open: Arc::new(AtomicUsize::new(0)),
    };
    let open = proxy.open.clone();
    tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            let (open, upstream) = (open.clone(), upstream.clone());
            tokio::spawn(async move {
                open.fetch_add(1, Ordering::SeqCst);
                relay(client, &upstream).await;
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    proxy
}

/// Relay one connection until the client closes it; ClickHouse closing its side ends it too.
async fn relay(client: tokio::net::TcpStream, upstream: &str) {
    let mut server = tokio::net::TcpStream::connect(upstream).await.unwrap();
    let mut client = client;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
}

/// The preview reads of `database` that ClickHouse is running now: `[counts, health]`.
async fn reads_running(client: &ClickHouse, database: &str) -> [u64; 2] {
    #[derive(serde::Deserialize)]
    struct Running {
        counts: u64,
        health: u64,
    }
    let rows: Vec<Running> = client
        .rows(
            &format!(
                "SELECT countIf(position(query, '{database}.metrics_sum') > 0) AS counts, \
                 countIf(position(query, '{database}.logs') > 0) AS health \
                 FROM system.processes WHERE position(query, 'system.processes') = 0"
            ),
            &[],
        )
        .await
        .unwrap();
    [rows[0].counts, rows[0].health]
}

#[tokio::test]
#[ignore = "needs a ClickHouse: STRUCT_API_TEST_CLICKHOUSE"]
async fn an_abandoned_status_stops_its_reads_and_leaves_no_connection_behind() {
    let database = format!("struct_api_preview_cancellation_{}", std::process::id());
    let client = clickhouse_support::fresh(&connection(), &database, true).await;
    // One process's counter points of the preview, each counting one match, all in its window,
    // in a table like `otel_metrics_sum`: copies of its part are attached to `otel_metrics_sum`
    // until the counts read takes long enough, with merges stopped so each copy stays to be read.
    let template = format!("{database}.preview_points");
    for statement in [
        format!("CREATE TABLE {template} AS {database}.otel_metrics_sum"),
        format!(
            "INSERT INTO {template} (ResourceAttributes, ServiceName, ScopeName, MetricName, \
             MetricUnit, Attributes, StartTimeUnix, TimeUnix, Value, AggregationTemporality, \
             IsMonotonic) \
             SELECT map('deployment.environment.name', 'production', \
             'service.instance.id', 'i-slow'), 'checkout', 'struct-sdk.observations', \
             'observation_preview', '{{match}}', \
             map('observation_preview.id', '{PREVIEW}', \
             'observation_preview.observation_id', 'job.done', \
             'observation_preview.output', '/emit/event'), \
             toDateTime64('{start}', 9), toDateTime64('{last}', 9) + toIntervalNanosecond(number), \
             1, 1, true \
             FROM numbers({POINTS}) SETTINGS max_block_size = 65536, max_insert_threads = 1",
            start = published().format("%Y-%m-%d %H:%M:%S"),
            last = at(50).format("%Y-%m-%d %H:%M:%S"),
        ),
        format!("SYSTEM STOP MERGES {database}.otel_metrics_sum"),
    ] {
        client.execute(&statement, &[]).await.unwrap();
    }
    let partition = published().format("%Y%m%d");
    let direct: Arc<dyn TelemetryReader> = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(connection()).unwrap(),
        &database,
    ));
    let mut copies = 0;
    let mut took = Duration::ZERO;
    while took < SLOW && copies < MAX_COPIES {
        // As many copies as the last read suggests the read needs, and a quarter more.
        let wanted = if copies == 0 {
            1
        } else {
            let needed = f64::from(copies) * SLOW.as_secs_f64() * 1.25 / took.as_secs_f64();
            (needed.ceil() as u32).clamp(copies + 1, MAX_COPIES)
        };
        while copies < wanted {
            client
                .execute(
                    &format!(
                        "ALTER TABLE {database}.otel_metrics_sum \
                         ATTACH PARTITION ID '{partition}' FROM {template}"
                    ),
                    &[],
                )
                .await
                .unwrap();
            copies += 1;
        }
        let started = tokio::time::Instant::now();
        let (code, answer) = status(at(60), direct.clone()).await;
        took = started.elapsed();
        println!("{copies} copies of {POINTS} points: a status that waits took {took:?}");
        assert_eq!(code, 200, "{answer}");
        assert_eq!(answer["outputs"][0]["matches"], u64::from(copies) * POINTS);
    }
    assert!(took >= SLOW, "{copies} copies were read in {took:?}");
    let upstream = connection()
        .endpoint
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    let proxy = proxy(upstream).await;
    let through = Connection {
        endpoint: format!("http://{}", proxy.address),
        ..connection()
    };
    let reader: Arc<dyn TelemetryReader> = Arc::new(ClickHouseTelemetry::new(
        ClickHouse::new(through).unwrap(),
        &database,
    ));
    for _ in 0..2 {
        let abandoned =
            tokio::time::timeout(Duration::from_secs(2), status(at(60), reader.clone()));
        let probe = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            reads_running(&client, &database).await
        };
        let (outcome, during) = tokio::join!(abandoned, probe);
        assert!(
            outcome.is_err(),
            "the status answered within 2 s: {outcome:?}"
        );
        let stopped = tokio::time::Instant::now();
        while reads_running(&client, &database).await[0] > 0
            && stopped.elapsed() < Duration::from_secs(21)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let gone = stopped.elapsed();
        let after = reads_running(&client, &database).await;
        // A pooled connection idle for the client's 5-second timeout closes at the pool's next
        // sweep, which runs once per timeout: within 10 s of its last use.
        let idle = tokio::time::Instant::now();
        while proxy.open.load(Ordering::SeqCst) > 0 && idle.elapsed() < Duration::from_secs(12) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let open = proxy.open.load(Ordering::SeqCst);
        println!(
            "Abandoned after 2 s: running 1 s in [counts, health] {during:?}; the counts read gone \
             {gone:?} after; then {after:?}; {open} proxy connections open after {:?}",
            idle.elapsed()
        );
        assert_eq!(during[0], 1, "the counts read was not running: {during:?}");
        assert!(
            gone < Duration::from_secs(1),
            "the counts read ran on for {gone:?}"
        );
        assert_eq!(after, [0, 0]);
        assert_eq!(open, 0, "{open} connections open");
    }
    let started = tokio::time::Instant::now();
    let (code, answer) = status(at(60), reader).await;
    let took = started.elapsed();
    println!(
        "Waited for: {code} after {took:?}, outputs {}",
        answer["outputs"]
    );
    assert_eq!(code, 200, "{answer}");
    assert_eq!(answer["outputs"][0]["matches"], u64::from(copies) * POINTS);
    // Abandoned at 2 s, the read stopped within 1 s, well before it would have ended.
    assert!(took > Duration::from_secs(4), "{took:?}");
    if std::env::var("STRUCT_API_TEST_KEEP").is_err() {
        client
            .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
            .await
            .unwrap();
    }
}
