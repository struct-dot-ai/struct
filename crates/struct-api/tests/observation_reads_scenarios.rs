//! The Observation routes that read telemetry, at their limits: checks four at a time, the first
//! failure stopping the rest, the two ends of the verification's budget, a scope of 501
//! Observations and publications between its pages, seven declared metrics, and a delivering-only
//! listing over several catalog batches with a failed or late batch. Each scenario
//! (`reads_support`) runs over memory here, with every read answered at once unless a scenario
//! holds, delays or fails it; struct-store's `observation_reads_stores.rs` runs the same scenarios
//! over PostgreSQL and ClickHouse. Waits for a budget run on a paused clock here, so none of them
//! takes real time.

mod reads_support;

use std::sync::Arc;
use std::time::Duration;

use reads_support::*;
use struct_api::store::telemetry::encodings::Encodings;
use struct_ql::results::QueryReply;

const SERVER_LIMIT: Duration = Duration::from_secs(60);

#[tokio::test]
async fn four_checks_run_at_a_time_and_the_first_failure_stops_the_rest() {
    let env = Env::memory(SERVER_LIMIT).await;
    four_checks_at_a_time_and_the_first_failure_stops_the_rest(&env).await;
}

#[tokio::test]
async fn a_read_refused_for_capacity_answers_busy_with_retry_after() {
    let env = Env::memory(SERVER_LIMIT).await;
    a_read_refused_for_capacity_answers_busy(&env).await;
}

#[tokio::test]
async fn a_read_running_at_the_budget_end_answers_502_before_the_routes_504() {
    let env = Env::memory(Duration::from_secs(5)).await;
    a_read_running_at_the_budget_end_fails_its_document(&env, Duration::from_secs(4)).await;
}

#[tokio::test]
async fn a_store_read_past_the_budget_answers_504_before_the_server_limit() {
    let env = Env::memory(Duration::from_secs(5)).await;
    a_store_read_past_the_budget_answers_504(&env, Duration::from_secs(5)).await;
}

#[tokio::test]
async fn the_last_of_501_observations_is_found_across_pages_and_publications() {
    let env = Env::memory(SERVER_LIMIT).await;
    the_last_of_501_observations_and_publications_between_pages(&env).await;
}

#[tokio::test]
async fn a_baseline_awaiting_code_is_told_from_its_live_status() {
    let env = Env::memory(SERVER_LIMIT).await;
    a_baseline_awaiting_code_says_so_beside_its_status(&env).await;
}

#[tokio::test]
async fn seven_declared_metrics_read_the_first_six() {
    let env = Env::memory(SERVER_LIMIT).await;
    seven_declared_metrics_check_the_first_six(&env).await;
}

#[tokio::test]
async fn a_delivering_listing_pages_over_failed_and_late_batches() {
    let env = Env::memory(SERVER_LIMIT).await;
    a_status_filter_pages_over_batches(&env, Duration::from_secs(11)).await;
}

/// The installation's encodings are read once per version and kept across requests: the same
/// catalog until a publication's build adds encodings, then the new version's.
#[tokio::test]
async fn the_encodings_are_kept_across_requests_until_their_version_changes() {
    let env = Env::memory(SERVER_LIMIT).await;
    publish(
        &env.side,
        "kept",
        "production",
        vec![counting("kept.one", 1)],
    )
    .await;
    env.build().await;
    let encodings = env.app.observations().unwrap().encodings();
    let first = encodings.catalog().await.unwrap();
    let again = encodings.catalog().await.unwrap();
    assert!(first.version > 0);
    assert!(Arc::ptr_eq(&first, &again), "read once for its version");
    let QueryReply::Catalog(shared) = encodings.query_encodings(first.version).await.unwrap()
    else {
        panic!("the query should reuse the parsed catalog");
    };
    assert!(Arc::ptr_eq(&first, &shared));
    publish(
        &env.side,
        "kept",
        "production",
        vec![counting("kept.two", 1)],
    )
    .await;
    env.build().await;
    let next = encodings.catalog().await.unwrap();
    assert!(next.version > first.version);
    assert!(!Arc::ptr_eq(&first, &next));
    assert!(Arc::ptr_eq(&next, &encodings.catalog().await.unwrap()));
    let QueryReply::Catalog(shared) = encodings.query_encodings(next.version).await.unwrap() else {
        panic!("the query should use the new parsed catalog");
    };
    assert!(Arc::ptr_eq(&next, &shared));
}

/// Drive the public HTTP route with a real publisher and encoding cache. Only the rows and
/// estimates from ClickHouse are scripted.
mod trace_query {
    use super::*;
    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use struct_api::conformance::answer_reading;
    use struct_api::store::telemetry::{
        encodings::StoredEncodings, Arrival, QueryReadError, Read, ReadError, Telemetry,
        TelemetryReader,
    };
    use struct_ql::compile::observation::ObservationCatalog;
    use struct_ql::scope::ReadScope;
    use struct_ql::{Row, RowValue};
    use tokio::sync::Notify;

    async fn add_span(env: &Env, symbol: &str) {
        let name = format!("orders.{symbol}");
        let observation = json!({
            "id": name, "description": name, "versions": [{"definition": {
                "target": {"module": "acme.orders", "symbol": symbol},
                "start": {"at": {"event": "enter"}}, "end": {"events": ["return", "unwind"]},
                "emit": {"span": {"name": name, "kind": "internal", "parent": "current"}}
            }}]
        });
        publish(&env.side, "orders", "production", vec![observation]).await;
        env.build().await;
    }

    /// Observe the real store's replies without substituting a newer catalog for a requested version.
    struct Source {
        inner: Arc<dyn Encodings>,
        versions: Mutex<Vec<i64>>,
        catalogs: Mutex<Vec<Arc<ObservationCatalog>>>,
    }

    #[async_trait]
    impl Encodings for Source {
        async fn version(&self) -> Result<i64, String> {
            let version = self.inner.version().await?;
            println!("version {version}");
            self.versions.lock().unwrap().push(version);
            Ok(version)
        }

        async fn query_encodings(&self, version: i64) -> Result<QueryReply, String> {
            let QueryReply::Catalog(catalog) = self.inner.query_encodings(version).await? else {
                panic!("the store should share its parsed catalog");
            };
            assert_eq!(catalog.version, version);
            println!("catalog {version}");
            self.catalogs.lock().unwrap().push(catalog.clone());
            Ok(QueryReply::Catalog(catalog))
        }

        async fn load(&self) -> Result<Arc<ObservationCatalog>, String> {
            panic!("the query must use the requested version")
        }

        async fn at(&self, _: i64) -> Result<Arc<Vec<(String, String)>>, String> {
            panic!("the query must ask for the parsed catalog")
        }
    }

    fn span(id: &str, parent: &str, name: &str) -> Row {
        Row::new(vec![
            ("id".into(), RowValue::Str(id.into())),
            ("parent".into(), RowValue::Str(parent.into())),
            ("name".into(), RowValue::Str(name.into())),
            ("service".into(), RowValue::Str("orders".into())),
            ("ts".into(), RowValue::Int(1_767_225_600_000_000_000)),
            ("duration".into(), RowValue::Float(12.5)),
            ("status".into(), RowValue::Str("Ok".into())),
        ])
    }

    #[derive(Default)]
    struct Trace {
        typed: Mutex<Vec<Row>>,
        reads: Mutex<Vec<Read>>,
        hold: AtomicBool,
        entered: Notify,
        resume: Notify,
    }

    #[async_trait]
    impl TelemetryReader for Trace {
        async fn service_arrivals(
            &self,
            _: DateTime<Utc>,
            _: DateTime<Utc>,
            _: usize,
        ) -> Result<Vec<Arrival>, ReadError> {
            unreachable!()
        }

        fn scope(&self) -> &ReadScope {
            static SCOPE: std::sync::LazyLock<ReadScope> =
                std::sync::LazyLock::new(|| ReadScope::single("scripted"));
            &SCOPE
        }

        async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
            self.reads.lock().unwrap().push(read.clone());
            if read.sql.starts_with("EXPLAIN ESTIMATE") {
                return Ok(vec![Row::new(vec![
                    ("table".into(), RowValue::Str("spans".into())),
                    ("rows".into(), RowValue::Int(5)),
                ])]);
            }
            if read.sql.contains("FROM traces ") {
                println!("traces count 1");
                return Ok(vec![span("a", "", "checkout")]);
            }
            if read.sql.contains("obs_spans") {
                // Snapshot before waiting. Only the retry can see the new span.
                let rows = self.typed.lock().unwrap().clone();
                assert!(read.sql.contains("orders.charge"));
                assert_eq!(read.sql.contains("orders.ship"), rows.len() == 2);
                if self.hold.swap(false, Ordering::SeqCst) {
                    self.entered.notify_one();
                    self.resume.notified().await;
                }
                println!("obs_spans count {}", rows.len());
                return Ok(rows);
            }
            Ok(Vec::new())
        }
    }

    async fn post(reader: &Arc<Trace>, source: Arc<dyn Encodings>) -> Value {
        let case = serde_json::from_value(json!({
            "name": "mixed trace", "route": "POST /api/telemetry/query", "source": "written",
            "now": "2026-01-01T00:01:00Z", "credential": "admin",
            "request": {"method": "POST", "path": "/api/telemetry/query", "json": {"document": {
                "version": "struct-condition/1", "kind": "query", "result": "trace",
                "range": {"last": "15m"}, "queries": [], "traceId": "0123456789abcdef0123456789abcdef"
            }}}, "response": {"status": 200}
        })).unwrap();
        let telemetry = Telemetry::new(reader.clone()).with_encodings(source);
        let response = answer_reading(&case, telemetry).await.unwrap();
        let json = body(&response);
        println!("HTTP {} {json}", response.status);
        assert_eq!(response.status, 200, "{json}");
        assert_eq!(json["ok"], true, "{json}");
        assert!(json["error"].is_null());
        json
    }

    fn expected(id: &str, parent: &str, name: &str) -> Value {
        json!({"id": id, "parent": parent, "name": name, "service": "orders",
               "start": "2026-01-01T00:00:00.000000Z", "duration": 12.5, "status": "ok"})
    }

    #[tokio::test(start_paused = true)]
    async fn a_mixed_trace_reuses_the_warm_catalog_and_retries_a_publication_during_the_read() {
        let env = Env::memory(SERVER_LIMIT).await;
        add_span(&env, "charge").await;
        let inner = env.app.observations().unwrap().shared_encodings();
        let warm = inner.catalog().await.unwrap();
        let definitions = inner.at(warm.version).await.unwrap();
        let raw = Arc::new(StoredEncodings::new(
            warm.version,
            definitions.as_ref().clone(),
        ));
        let source = Arc::new(Source {
            inner: inner.clone(),
            versions: Mutex::default(),
            catalogs: Mutex::default(),
        });
        let reader = Arc::new(Trace::default());
        reader
            .typed
            .lock()
            .unwrap()
            .push(span("b", "a", "orders.charge"));
        let from_raw = post(&reader, raw).await;
        let raw_reads = std::mem::take(&mut *reader.reads.lock().unwrap());
        let cached = post(&reader, source.clone()).await;
        let cached_reads = std::mem::take(&mut *reader.reads.lock().unwrap());
        assert_eq!(from_raw, cached);
        assert_eq!(raw_reads, cached_reads);
        assert_eq!(cached["plan"]["estimatedRows"], 10);
        let root = expected("a", "", "checkout");
        let charge = expected("b", "a", "orders.charge");
        assert_eq!(cached["result"]["spans"], json!([root, charge]));
        assert_eq!(
            std::mem::take(&mut *source.versions.lock().unwrap()),
            [warm.version; 2]
        );
        let catalogs = std::mem::take(&mut *source.catalogs.lock().unwrap());
        assert_eq!(catalogs.len(), 1);
        assert!(Arc::ptr_eq(&catalogs[0], &warm));

        reader.hold.store(true, Ordering::SeqCst);
        let request = post(&reader, source.clone());
        tokio::pin!(request);
        tokio::select! {
            _ = reader.entered.notified() => {}
            _ = &mut request => panic!("no typed read"),
        }
        add_span(&env, "ship").await;
        reader
            .typed
            .lock()
            .unwrap()
            .push(span("c", "b", "orders.ship"));
        reader.resume.notify_one();
        let retried = request.await;
        let next = inner.catalog().await.unwrap();
        assert!(next.version > warm.version);
        assert_eq!(
            *source.versions.lock().unwrap(),
            [warm.version, next.version, next.version, next.version]
        );
        let catalogs = source.catalogs.lock().unwrap();
        assert_eq!(catalogs.len(), 2);
        assert!(Arc::ptr_eq(&catalogs[0], &warm));
        assert!(Arc::ptr_eq(&catalogs[1], &next));
        assert_eq!(retried["plan"]["estimatedRows"], 20);
        let ship = expected("c", "b", "orders.ship");
        assert_eq!(retried["result"]["spans"], json!([root, charge, ship]));
    }
}
