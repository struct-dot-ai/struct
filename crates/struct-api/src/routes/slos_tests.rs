//! The SLO routes over memory: their answers, the two monitors each SLO owns, the monitor routes'
//! refusals of writes to them, what is put back when a write fails part way or its request goes,
//! and what is logged when that fails too.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::response::IntoResponse;
use bytes::Bytes;
use chrono::{DateTime, TimeDelta, Utc};
use http::{HeaderMap, Method, StatusCode};
use serde_json::{json, Value};
use struct_ql::scope::ReadScope;
use struct_ql::{Row, RowValue, Timestamp};
use tokio::sync::{Notify, Semaphore};
use tracing_subscriber::layer::SubscriberExt;

use super::super::monitors::{create_monitor, delete_monitor, update_monitor};
use super::super::slos_alerts::{DELETE_FAILED, PUT_BACK_FAILED, UNDO_CREATE_FAILED};
use super::super::slos_burn::{burn_condition, monitor_name, Definition, Indicator, FAST, SLOW};
use super::super::slos_ownership::{as_slo, SloWrite, SLO_ALERT_LABEL, SLO_LABEL};
use super::{
    create_slo, delete_slo, get_slo, get_slo_panel, list_slos, preview_slo, routes, update_slo,
    MAX_SLOS,
};
use crate::app::{ApiConfig, App, AppParts};
use crate::auth::signing::SigningSecret;
use crate::auth::Caller;
use crate::error::ApiError;
use crate::server::{Ctx, Handler};
use crate::store::monitoring::{
    AnomalyBandRecord, AnomalyBandSummary, DetailQuery, FiringDetail, FiringQuery, FiringRecord,
    FiringRedispatched, FiringResolved, GroupCreated, GroupDeleted, GroupMoved, GroupRecord,
    GroupUpdate, GroupUpdated, GroupsCheck, ListedFiring, MemoryMonitorStore, MonitorChange,
    MonitorChanged, MonitorCreated, MonitorRecord, MonitorStore, Monitoring, MoveCheck,
    ReviewFacts, RowCursorRecord, SaveChecks, SilenceChanged, SilenceRecord,
};
use crate::store::slos::{
    HeldLock, MemorySloStore, SloAlertAdmission, SloAlertChange, SloAlertWrite, SloChange,
    SloRecord, SloStore, SloStoreError, SloWriteLock, Slos,
};
use crate::store::telemetry::room::{at_login_query_cap, random_jitter, with_room, Jitter};
use crate::store::telemetry::{
    Arrival, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use crate::store::{MemoryStore, StoreError};
use crate::time::FixedClock;

const NOW: &str = "2026-12-13T06:30:00Z";
const REFUSAL: &str =
    "This monitor is one of an SLO's two burn alerts. Change, turn off or delete the SLO instead.";

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("a time")
        .with_timezone(&Utc)
}

type Answer = (StatusCode, Value);

/// An installation's server over memory, with three notification groups. Its monitor store is the
/// memory store as a test scripts it ([`Scripted`]), and its SLO store the memory store with the
/// failures a test asks for ([`Faulty`]); `monitors` and `slos` reach the memory stores directly.
struct Server {
    app: App,
    monitors: Arc<MemoryMonitorStore>,
    scripted: Arc<Scripted>,
    slos: Arc<MemorySloStore>,
    faults: Arc<Faulty>,
}

impl Server {
    fn new() -> Server {
        Server::built(
            true,
            Telemetry::for_cases(None).expect("telemetry"),
            SaveChecks::Pass,
        )
    }

    fn without_slos() -> Server {
        Server::built(
            false,
            Telemetry::for_cases(None).expect("telemetry"),
            SaveChecks::Pass,
        )
    }

    /// Over `telemetry`, each enabled alert's save checked against it.
    fn checking(telemetry: Telemetry) -> Server {
        Server::built(true, telemetry, SaveChecks::Run)
    }

    /// Reading `telemetry`.
    fn reading(telemetry: Telemetry) -> Server {
        Server::built(true, telemetry, SaveChecks::Pass)
    }

    fn built(given: bool, telemetry: Telemetry, save_checks: SaveChecks) -> Server {
        Server::assembled(given, telemetry, save_checks, false).0
    }

    /// Over `telemetry`, its SLOs given the admission a test keeps ([`Admitting`]).
    fn admitting(telemetry: Telemetry, save_checks: SaveChecks) -> (Server, Arc<Admitting>) {
        let (server, admitting) = Server::assembled(true, telemetry, save_checks, true);
        (server, admitting.expect("its admission"))
    }

    fn assembled(
        given: bool,
        telemetry: Telemetry,
        save_checks: SaveChecks,
        admitting: bool,
    ) -> (Server, Option<Arc<Admitting>>) {
        let monitors = Arc::new(MemoryMonitorStore::new());
        monitors
            .load(&json!({"notificationGroups": [
                {"id": "g-1", "name": "On call", "createdAt": NOW},
                {"id": "g-2", "name": "Payments", "createdAt": NOW},
                {"id": "g-3", "name": "Platform", "createdAt": NOW},
            ]}))
            .expect("the groups");
        let scripted = Arc::new(Scripted::over(monitors.clone()));
        let monitoring = Monitoring {
            store: scripted.clone(),
            save_checks,
            ..Monitoring::in_memory()
        };
        let app = App::new(AppParts {
            store: Arc::new(MemoryStore::new()),
            clock: Arc::new(FixedClock::new(at(NOW))),
            signing_secret: SigningSecret {
                key_id: "k1".into(),
                secret: [7; 32],
            },
            verify_only: Vec::new(),
            config: ApiConfig::default(),
        })
        .with_monitoring(monitoring)
        .with_telemetry(telemetry);
        let slos = Arc::new(MemorySloStore::new());
        let faults = Arc::new(Faulty::over(slos.clone()));
        let admitting = admitting.then(|| Arc::new(Admitting::over(monitors.clone())));
        let app = if given {
            let given = Slos::new(faults.clone());
            app.with_slos(match &admitting {
                Some(admitting) => given.with_admission(admitting.clone()),
                None => given,
            })
        } else {
            app
        };
        let server = Server {
            app,
            monitors,
            scripted,
            slos,
            faults,
        };
        (server, admitting)
    }

    async fn send(
        &self,
        handler: Handler,
        method: Method,
        template: &'static str,
        params: &[(&str, &str)],
        query: Option<&str>,
        body: Option<Value>,
    ) -> Answer {
        let raw_body = body
            .as_ref()
            .map(|body| Bytes::from(body.to_string()))
            .unwrap_or_default();
        let ctx = Ctx {
            app: self.app.clone(),
            method,
            template,
            params: params
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            query: query.map(str::to_owned),
            headers: HeaderMap::new(),
            body,
            raw_body,
            caller: Some(Caller::Admin {
                key_id: "admin-1".into(),
            }),
            request_timeout: Duration::from_secs(60),
            channel: "api",
        };
        let answer = handler(ctx)
            .await
            .unwrap_or_else(IntoResponse::into_response);
        let status = answer.status();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .expect("the answer's body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn create(&self, body: Value) -> Answer {
        self.send(create_slo, Method::POST, "/api/slos", &[], None, Some(body))
            .await
    }

    async fn update(&self, id: &str, body: Value) -> Answer {
        let params = [("slo_id", id)];
        self.send(
            update_slo,
            Method::PATCH,
            "/api/slos/{slo_id}",
            &params,
            None,
            Some(body),
        )
        .await
    }

    async fn delete(&self, id: &str) -> Answer {
        let params = [("slo_id", id)];
        self.send(
            delete_slo,
            Method::DELETE,
            "/api/slos/{slo_id}",
            &params,
            None,
            None,
        )
        .await
    }

    async fn detail(&self, id: &str) -> Answer {
        let params = [("slo_id", id)];
        self.send(
            get_slo,
            Method::GET,
            "/api/slos/{slo_id}",
            &params,
            None,
            None,
        )
        .await
    }

    async fn list(&self, query: Option<&str>) -> Answer {
        self.send(list_slos, Method::GET, "/api/slos", &[], query, None)
            .await
    }

    async fn panel(&self, query: Option<&str>) -> Answer {
        self.send(
            get_slo_panel,
            Method::GET,
            "/api/slos/panel",
            &[],
            query,
            None,
        )
        .await
    }

    async fn preview(&self, body: Value) -> Answer {
        self.send(
            preview_slo,
            Method::POST,
            "/api/slos/preview",
            &[],
            None,
            Some(body),
        )
        .await
    }

    async fn monitor_create(&self, body: Value) -> Answer {
        self.send(
            create_monitor,
            Method::POST,
            "/api/monitors/",
            &[],
            None,
            Some(body),
        )
        .await
    }

    async fn monitor_update(&self, id: &str, body: Value) -> Answer {
        let params = [("monitor_id", id)];
        let template = "/api/monitors/{monitor_id}";
        self.send(
            update_monitor,
            Method::PUT,
            template,
            &params,
            None,
            Some(body),
        )
        .await
    }

    async fn monitor_delete(&self, id: &str) -> Answer {
        let params = [("monitor_id", id)];
        let template = "/api/monitors/{monitor_id}";
        self.send(
            delete_monitor,
            Method::DELETE,
            template,
            &params,
            None,
            None,
        )
        .await
    }

    async fn monitor(&self, id: &str) -> MonitorRecord {
        self.monitors
            .monitor(id)
            .await
            .expect("the store")
            .expect("the monitor")
    }

    /// The monitors not deleted, by name.
    async fn live(&self) -> Vec<MonitorRecord> {
        let mut live = self.monitors.live_monitors().await.expect("the store");
        live.sort_by(|a, b| a.name.cmp(&b.name));
        live
    }
}

/// A create's body: the name and groups are stripped, the group sent twice kept once.
fn checkout() -> Value {
    json!({
        "name": " Checkout ",
        "service": "checkout",
        "targetPercent": 99.9,
        "notificationGroupIds": ["g-1", " g-1 "],
    })
}

fn id_of(slo: &Value) -> String {
    slo["id"].as_str().expect("an SLO's id").to_owned()
}

fn alert_id(slo: &Value, index: usize) -> String {
    slo["alerts"][index]["monitorId"]
        .as_str()
        .expect("an alert's monitor")
        .to_owned()
}

/// A monitor's body as an SLO's alert would send it, under another name.
fn monitor_body(name: &str, labels: Value) -> Value {
    let definition = Definition {
        service: "checkout".into(),
        filter: None,
        indicator: Indicator::Availability,
        latency_threshold_ms: None,
        target_thousandths: 99_900,
    };
    json!({
        "name": name,
        "severity": "warning",
        "sourceType": "condition",
        "sourceConfig": {"condition": burn_condition(&definition, &FAST), "preset": null},
        "labels": labels,
        "notificationGroupIds": ["g-1"],
    })
}

fn record(id: &str, name: &str) -> SloRecord {
    SloRecord {
        id: id.into(),
        name: name.into(),
        service: "checkout".into(),
        filter: None,
        indicator: "availability".into(),
        latency_threshold_ms: None,
        target_thousandths: 99_900,
        window_days: 30,
        enabled: true,
        fast_monitor_id: None,
        slow_monitor_id: None,
        created_by: None,
        updated_by: None,
        created_at: at(NOW),
        updated_at: at(NOW),
    }
}

fn typed(status: StatusCode, code: &str, message: &str) -> Answer {
    (
        status,
        json!({"detail": {"code": code, "message": message}}),
    )
}

fn text(status: StatusCode, detail: &str) -> Answer {
    (status, json!({ "detail": detail }))
}

#[tokio::test]
async fn an_slo_is_made_with_its_two_burn_alerts() {
    let server = Server::new();
    let (status, slo) = server.create(checkout()).await;
    assert_eq!(status, StatusCode::CREATED, "{slo}");
    let id = id_of(&slo);
    assert_eq!(slo["name"], "Checkout");
    assert_eq!(slo["service"], "checkout");
    assert_eq!(slo["filter"], Value::Null);
    assert_eq!(slo["indicator"], "availability");
    assert_eq!(slo["targetPercent"], 99.9);
    assert_eq!(slo["windowDays"], 30);
    assert_eq!(slo["enabled"], true);
    assert_eq!(slo["notificationGroupIds"], json!(["g-1"]));
    assert_eq!(slo["noDataBehavior"], "alert");
    assert_eq!(slo["noDataThresholdSeconds"], 600);
    assert_eq!(slo["createdBy"], "token:admin-1");
    assert_eq!(slo["createdAt"], NOW);
    let alerts = slo["alerts"].as_array().expect("its alerts");
    let kinds: Vec<&Value> = alerts.iter().map(|alert| &alert["kind"]).collect();
    assert_eq!(kinds, [&json!("fast"), &json!("slow")]);
    assert_eq!(alerts[0]["severity"], "critical");
    assert_eq!(alerts[1]["severity"], "warning");
    assert_eq!(alerts[0]["burnRate"], 14.4);
    assert_eq!(alerts[1]["burnRate"], 6.0);
    assert_eq!(alerts[0]["budgetPercent"], 2.0);
    assert_eq!(alerts[1]["budgetPercent"], 5.0);
    assert_eq!(alerts[0]["cadenceSeconds"], 300);
    assert_eq!(alerts[0]["state"], "inactive");

    let stored = server.slos.slo(&id).await.unwrap().expect("its row");
    assert_eq!(alerts[0]["monitorId"], json!(stored.fast_monitor_id));
    assert_eq!(alerts[1]["monitorId"], json!(stored.slow_monitor_id));
    let live = server.live().await;
    assert_eq!(live.len(), 2);
    for (alert, monitor_id) in [
        (&FAST, &stored.fast_monitor_id),
        (&SLOW, &stored.slow_monitor_id),
    ] {
        let monitor = live
            .iter()
            .find(|monitor| Some(&monitor.id) == monitor_id.as_ref())
            .expect("the alert's monitor");
        assert_eq!(monitor.name, monitor_name("Checkout", alert));
        assert_eq!(
            monitor.labels,
            json!({SLO_LABEL: id, SLO_ALERT_LABEL: alert.kind})
        );
        assert_eq!(monitor.source_type, "condition");
        assert_eq!(monitor.notification_group_ids, ["g-1"]);
        assert_eq!(monitor.no_data_behavior, "alert");
        assert_eq!(monitor.no_data_threshold_seconds, 600);
        assert!(monitor.enabled);
    }
}

#[tokio::test]
async fn both_burn_alerts_count_only_the_routes_in_the_filter() {
    let (_logged, _guard) = capture();
    let server = Server::checking(Telemetry::new(Arc::new(SpanRollup)));
    let filter = "http.route IN ('/buy', '/pay') AND NOT (http.route = '/buy')";
    let mut body = checkout();
    body["filter"] = json!(filter);
    let ((status, slo), collected) = as_request(server.create(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{slo}");
    assert_eq!(checks(&collected), ["ok", "ok"]);
    assert_eq!(slo["filter"], filter);
    let counted = format!("service.name = 'checkout' AND kind = 'server' AND ({filter})");
    let bad = format!("{counted} AND status = 'error'");
    for index in 0..2 {
        let monitor = server.monitor(&alert_id(&slo, index)).await;
        let queries = &monitor.source_config["condition"]["queries"];
        for start in [0, 2] {
            assert_eq!(queries[start]["filter"], bad);
            assert_eq!(queries[start + 1]["filter"], counted);
        }
    }
}

#[tokio::test]
async fn missing_span_coverage_refuses_the_slow_window_and_undoes_the_fast_alert() {
    let (_logged, _guard) = capture();
    let server = Server::checking(Telemetry::new(Arc::new(NoRows)));
    let mut body = checkout();
    body["filter"] = json!("http.route = '/pay'");
    let ((status, answer), collected) = as_request(server.create(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer["detail"]["code"], "invalid_condition");
    assert!(answer["detail"]["message"]
        .as_str()
        .unwrap()
        .contains("bad_6h"));
    assert_eq!(checks(&collected), ["ok"]);
    assert!(server.slos.slos(None).await.unwrap().is_empty());
    assert!(server.live().await.is_empty());
}

#[tokio::test]
async fn filter_limits_refuse_the_definition_or_its_wrapped_monitor_without_leaving_rows() {
    let (_logged, _guard) = capture();
    let server = Server::checking(Telemetry::new(Arc::new(SpanRollup)));
    let nested = |n| format!("{}http.route = '/buy'{}", "(".repeat(n), ")".repeat(n));
    for (filter, expected, code) in [
        (
            "http.route = '/buy' OR NOT (user.id = 'u')".to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_slo",
        ),
        (
            "http.route = '/buy' AND (duration > 2)".to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_slo",
        ),
        (
            "http.route EXISTS".to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_slo",
        ),
        (
            "http.route =".to_owned(),
            StatusCode::BAD_REQUEST,
            "invalid_slo",
        ),
        (
            "http.route)".to_owned(),
            StatusCode::NOT_IMPLEMENTED,
            "not_built_yet",
        ),
        (nested(65), StatusCode::BAD_REQUEST, "invalid_slo"),
        (nested(64), StatusCode::BAD_REQUEST, "invalid_condition"),
    ] {
        let mut body = checkout();
        body["filter"] = json!(filter);
        let ((status, answer), collected) = as_request(server.create(body)).await;
        assert_eq!(status, expected, "{answer}");
        assert_eq!(answer["detail"]["code"], code, "{answer}");
        assert!(checks(&collected).is_empty());
        assert!(written(&server).is_empty());
        assert!(server.slos.slos(None).await.unwrap().is_empty());
        assert!(server.live().await.is_empty());
    }
    let mut body = checkout();
    body["filter"] = json!("x".repeat(1001));
    let ((status, _), collected) = as_request(server.create(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(checks(&collected).is_empty());
    assert!(written(&server).is_empty());
    assert!(server.slos.slos(None).await.unwrap().is_empty());
    assert!(server.live().await.is_empty());
    let mut body = checkout();
    body["filter"] = json!(nested(63));
    let ((status, answer), collected) = as_request(server.create(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(checks(&collected), ["ok", "ok"]);
    assert_eq!(server.live().await.len(), 2);
}

#[tokio::test]
async fn the_monitor_routes_leave_an_slo_s_alerts_to_it_but_their_groups() {
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let fast = alert_id(&slo, 0);
    let refused = text(StatusCode::CONFLICT, REFUSAL);
    assert_eq!(
        server
            .monitor_update(&fast, json!({"enabled": false}))
            .await,
        refused
    );
    assert_eq!(
        server
            .monitor_update(
                &fast,
                json!({"notificationGroupIds": ["g-2"], "labels": {}})
            )
            .await,
        refused
    );
    assert_eq!(server.monitor_delete(&fast).await, refused);
    let labelled = monitor_body("Mine", json!({ SLO_LABEL: id_of(&slo) }));
    assert_eq!(server.monitor_create(labelled.clone()).await, refused);
    let (status, moved) = server
        .monitor_update(&fast, json!({"notificationGroupIds": ["g-2"]}))
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let monitor = server.monitor(&fast).await;
    assert!(monitor.enabled && monitor.deleted_at.is_none());
    assert_eq!(monitor.notification_group_ids, ["g-2"]);
    assert_eq!(monitor.labels[SLO_LABEL], slo["id"]);

    // A server given no SLOs keeps no SLO's monitors, as before.
    let plain = Server::without_slos();
    let (status, made) = plain.monitor_create(labelled).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let made = made["id"].as_str().expect("its id").to_owned();
    assert_eq!(
        plain
            .monitor_update(&made, json!({"enabled": false}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(plain.monitor_delete(&made).await.0, StatusCode::OK);
}

#[tokio::test]
async fn an_slo_s_write_of_its_alert_is_not_saved_over_a_change_made_meanwhile() {
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let fast = alert_id(&slo, 0);
    let moved = server
        .monitor_update(&fast, json!({"notificationGroupIds": ["g-2"]}))
        .await;
    assert_eq!(moved.0, StatusCode::OK);
    let write = |held: &str| SloWrite {
        slo_id: id_of(&slo),
        expected: vec![("notificationGroupIds", json!([held]))],
        restoring: false,
    };
    let answer = as_slo(
        write("g-1"),
        server.monitor_update(
            &fast,
            json!({"notificationGroupIds": ["g-1"], "enabled": false}),
        ),
    )
    .await;
    assert_eq!(
        answer,
        text(
            StatusCode::CONFLICT,
            "The monitor was changed meanwhile, so this update wasn't saved. Read it again and send \
             the update again."
        )
    );
    let monitor = server.monitor(&fast).await;
    assert_eq!(monitor.notification_group_ids, ["g-2"]);
    assert!(monitor.enabled);
    let answer = as_slo(
        write("g-2"),
        server.monitor_update(
            &fast,
            json!({"notificationGroupIds": ["g-1"], "enabled": false}),
        ),
    )
    .await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert!(!server.monitor(&fast).await.enabled);
}

#[tokio::test]
async fn a_create_whose_second_alert_is_refused_keeps_nothing() {
    let server = Server::new();
    let taken = monitor_name("Checkout", &SLOW);
    assert_eq!(
        server
            .monitor_create(monitor_body(&taken, json!({})))
            .await
            .0,
        StatusCode::CREATED
    );
    // As the monitor route refuses a second monitor of that name.
    let refused = server.monitor_create(monitor_body(&taken, json!({}))).await;
    assert_eq!(refused.0, StatusCode::CONFLICT);
    assert_eq!(server.create(checkout()).await, refused);
    assert!(server.slos.slos(None).await.unwrap().is_empty());
    let names: Vec<String> = server.live().await.into_iter().map(|m| m.name).collect();
    assert_eq!(names, [taken]);
}

#[tokio::test]
async fn a_change_an_alert_refuses_is_put_back_row_and_alerts() {
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let before = server.live().await;
    let taken = monitor_name("Payments", &SLOW);
    assert_eq!(
        server
            .monitor_create(monitor_body(&taken, json!({})))
            .await
            .0,
        StatusCode::CREATED
    );
    let refused = server.monitor_create(monitor_body(&taken, json!({}))).await;
    let change = json!({
        "name": "Payments",
        "targetPercent": 99.5,
        "fastBurnSeverity": "warning",
        "notificationGroupIds": ["g-2"],
    });
    assert_eq!(server.update(&id, change).await, refused);
    let stored = server.slos.slo(&id).await.unwrap().expect("its row");
    assert_eq!(
        (stored.name.as_str(), stored.target_thousandths),
        ("Checkout", 99_900)
    );
    let after: Vec<MonitorRecord> = server
        .live()
        .await
        .into_iter()
        .filter(|monitor| monitor.name != taken)
        .collect();
    assert_eq!(after.len(), 2);
    for (was, now) in before.iter().zip(&after) {
        assert_eq!(
            (&now.id, &now.name, &now.description, &now.severity),
            (&was.id, &was.name, &was.description, &was.severity)
        );
        assert_eq!(now.source_config, was.source_config);
        assert_eq!(now.notification_group_ids, was.notification_group_ids);
        assert_eq!(now.enabled, was.enabled);
    }
    let (_, read) = server.detail(&id).await;
    assert_eq!(read["name"], "Checkout");
    assert_eq!(read["targetPercent"], 99.9);
    assert_eq!(read["alerts"][0]["severity"], "critical");
}

#[tokio::test]
async fn a_put_back_keeps_a_group_move_saved_meanwhile_and_the_monitor_route_s_refusal_is_the_answer(
) {
    let server = Server::new();
    let (status, slo) = server.create(checkout()).await;
    assert_eq!(status, StatusCode::CREATED, "{slo}");
    let id = id_of(&slo);
    let (fast, slow) = (alert_id(&slo, 0), alert_id(&slo, 1));
    // A teammate moves the fast alert to the third group while the change writes its alerts, and
    // the slow alert's write is answered busy, as while a check of the evaluator holds its guard.
    let moved = fast.clone();
    let renamed_slow = slow.clone();
    server.scripted.script(move |asked, store| {
        if asked.kind != "update" || asked.target != renamed_slow {
            return Step::Pass;
        }
        let mut fast = store
            .monitors()
            .into_iter()
            .find(|m| m.id == moved)
            .expect("the fast alert");
        fast.notification_group_ids = vec!["g-3".into()];
        fast.updated_at += TimeDelta::seconds(1);
        store.put_monitor(fast);
        Step::Busy
    });
    let answer = server
        .update(
            &id,
            json!({"name": "Payments", "notificationGroupIds": ["g-2"]}),
        )
        .await;
    assert_eq!(
        answer,
        text(
            StatusCode::CONFLICT,
            "Monitor grouping/state write is busy; retry."
        )
    );
    assert_eq!(
        server.slos.slo(&id).await.unwrap().unwrap().name,
        "Checkout"
    );
    let fast_now = server.monitor(&fast).await;
    assert_eq!(fast_now.name, monitor_name("Checkout", &FAST));
    // The teammate's move is no longer this change's to put back.
    assert_eq!(fast_now.notification_group_ids, ["g-3"]);
    let slow_now = server.monitor(&slow).await;
    assert_eq!(slow_now.name, monitor_name("Checkout", &SLOW));
    assert_eq!(slow_now.notification_group_ids, ["g-1"]);
    let writes: Vec<String> = server
        .scripted
        .asked()
        .iter()
        .map(|asked| format!("{} {}", asked.kind, asked.target))
        .collect();
    assert_eq!(
        writes,
        [
            format!("create {}", monitor_name("Checkout", &FAST)),
            format!("create {}", monitor_name("Checkout", &SLOW)),
            format!("update {fast}"),
            format!("update {slow}"),
            format!("update {fast}"),
        ]
    );
}

#[tokio::test]
async fn a_change_of_an_slo_another_change_holds_is_refused_at_once() {
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let held = server.slos.write_lock(&id).await.unwrap();
    let busy = typed(
        StatusCode::CONFLICT,
        "slo_busy",
        "Another change to this SLO is being saved. Try again in a moment.",
    );
    assert_eq!(server.update(&id, json!({"name": "Payments"})).await, busy);
    assert_eq!(server.delete(&id).await, busy);
    held.release().await;
    let (status, changed) = server.update(&id, json!({"name": "Payments"})).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["name"], "Payments");
    let names: Vec<String> = server.live().await.into_iter().map(|m| m.name).collect();
    assert_eq!(
        names,
        [
            monitor_name("Payments", &FAST),
            monitor_name("Payments", &SLOW)
        ]
    );
}

#[tokio::test]
async fn an_installation_has_at_most_a_hundred_slos() {
    let server = Server::new();
    for n in 0..MAX_SLOS {
        let slo = record(&format!("slo-{n}"), &format!("SLO {n}"));
        server.slos.add(slo, MAX_SLOS).await.unwrap();
    }
    assert_eq!(
        server.create(checkout()).await,
        typed(
            StatusCode::BAD_REQUEST,
            "invalid_slo",
            "An installation can have 100 SLOs."
        )
    );
    assert!(server.live().await.is_empty());
    assert_eq!(server.slos.slos(None).await.unwrap().len(), MAX_SLOS);
}

#[tokio::test]
async fn deleting_an_slo_deletes_its_alerts_and_keeps_their_firings() {
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let fast = alert_id(&slo, 0);
    server
        .monitors
        .load(&json!({"firings": [{
            "id": "f-1",
            "monitorId": fast,
            "state": "firing",
            "startedAt": "2026-12-13T06:00:00Z",
        }]}))
        .unwrap();
    let (status, detail) = server.detail(&id).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let firings = detail["firings"].as_array().expect("its firings");
    assert_eq!(firings.len(), 1);
    assert_eq!(firings[0]["id"], "f-1");
    assert_eq!(
        server.delete(&id).await,
        (StatusCode::OK, json!({"deleted": true}))
    );
    assert!(server.live().await.is_empty());
    assert!(server.slos.slo(&id).await.unwrap().is_none());
    let kept = server
        .monitors
        .recent_firings(&FiringQuery {
            monitor_id: Some(fast),
            open_only: false,
            since: None,
            until: None,
            states: Vec::new(),
            alerts_only: false,
            no_data_alert: None,
            severities: Vec::new(),
            search: None,
            include_deleted: true,
            limit: 10,
            offset: 0,
        })
        .await
        .unwrap();
    assert_eq!(kept.len(), 1);
    let gone = text(StatusCode::NOT_FOUND, "SLO not found");
    assert_eq!(server.detail(&id).await, gone);
    assert_eq!(server.delete(&id).await, gone);
    assert_eq!(server.update(&id, json!({"name": "Payments"})).await, gone);
}

#[tokio::test]
async fn turning_an_slo_off_and_on_turns_both_alerts_off_and_on() {
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let (status, off) = server.update(&id, json!({"enabled": false})).await;
    assert_eq!(status, StatusCode::OK, "{off}");
    assert_eq!(off["enabled"], false);
    assert!(off["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|alert| alert["enabled"] == false));
    assert!(server.live().await.iter().all(|monitor| !monitor.enabled));
    let (status, on) = server.update(&id, json!({"enabled": true})).await;
    assert_eq!(status, StatusCode::OK, "{on}");
    assert!(server.live().await.iter().all(|monitor| monitor.enabled));
}

#[tokio::test]
async fn a_change_makes_a_missing_alert_again_and_deletes_a_second_one() {
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let (fast, slow) = (alert_id(&slo, 0), alert_id(&slo, 1));
    assert!(server
        .monitors
        .delete_monitor(&slow, at(NOW))
        .await
        .unwrap());
    let mut twin = server.monitor(&fast).await;
    twin.id = "twin".into();
    twin.name = "SLO Checkout: fast burn, again".into();
    server.monitors.put_monitor(twin);
    let (status, changed) = server.update(&id, json!({"targetPercent": 99.5})).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    let live = server.live().await;
    assert_eq!(live.len(), 2);
    assert!(live.iter().all(|m| m.id != slow && m.id != "twin"));
    let stored = server.slos.slo(&id).await.unwrap().expect("its row");
    assert_eq!(stored.fast_monitor_id.as_deref(), Some(fast.as_str()));
    assert_ne!(stored.slow_monitor_id.as_deref(), Some(slow.as_str()));
    assert_eq!(
        changed["alerts"][1]["monitorId"],
        json!(stored.slow_monitor_id)
    );
    assert_eq!(changed["targetPercent"], 99.5);
}

#[tokio::test]
async fn names_are_unique_and_bodies_are_checked_as_the_hosted_models_check_them() {
    let server = Server::new();
    assert_eq!(server.create(checkout()).await.0, StatusCode::CREATED);
    assert_eq!(
        server.create(checkout()).await,
        typed(
            StatusCode::CONFLICT,
            "slo_name_taken",
            "Another SLO is named Checkout."
        )
    );
    assert_eq!(server.live().await.len(), 2);
    for (field, value) in [
        ("targetPercent", json!(100)),
        ("targetPercent", json!(99.9999)),
        ("windowDays", json!(14)),
        ("notificationGroupIds", json!([" "])),
        ("notificationGroupIds", json!([])),
        ("name", json!("  ")),
    ] {
        let mut body = checkout();
        body[field] = value;
        let (status, answer) = server.create(body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}: {answer}"
        );
    }
    let mut latency = checkout();
    latency["name"] = json!("Slow checkout");
    latency["indicator"] = json!("latency");
    latency["latencyThresholdMs"] = json!(300);
    latency["windowDays"] = json!(90);
    let (status, answer) = server.create(latency).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["detail"]["code"], "invalid_slo");
    assert_eq!(server.live().await.len(), 2);
    assert_eq!(
        server.update("missing", json!({"name": "Payments"})).await,
        text(StatusCode::NOT_FOUND, "SLO not found")
    );
}

#[tokio::test]
async fn reads_answer_with_their_error_when_the_requests_can_t_be_read() {
    let server = Server::new();
    let mut body = checkout();
    body["windowDays"] = json!(7);
    let (_, slo) = server.create(body).await;
    let id = id_of(&slo);
    let (status, list) = server.list(None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let item = &list["slos"][0];
    assert_eq!(item["id"], slo["id"]);
    assert_eq!(item["budget"]["asOf"], NOW);
    assert_eq!(item["budget"]["windowStart"], "2026-12-06T06:30:00Z");
    assert_eq!(item["budget"]["total"], Value::Null);
    assert!(item["budget"]["error"].is_string(), "{item}");
    assert_eq!(
        server.list(Some("service=payments")).await,
        (StatusCode::OK, json!({"slos": []}))
    );

    let (status, detail) = server.detail(&id).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert!(detail["budget"]["error"].is_string());
    for empty in ["budgetSeries", "burnSeries", "usedBy", "firings"] {
        assert_eq!(detail[empty], json!([]), "{empty}");
    }
    assert_eq!(detail["firstCountedAt"], Value::Null);

    let name_one = typed(
        StatusCode::BAD_REQUEST,
        "invalid_slo",
        "Name one SLO (sloId) or one service (service).",
    );
    assert_eq!(server.panel(None).await, name_one);
    assert_eq!(
        server
            .panel(Some(&format!("sloId={id}&service=checkout")))
            .await,
        name_one
    );
    for query in [format!("sloId={id}"), "service=checkout".to_owned()] {
        let (status, panel) = server.panel(Some(&query)).await;
        assert_eq!(status, StatusCode::OK, "{panel}");
        assert_eq!(panel["slos"][0]["slo"]["id"], slo["id"], "{query}");
        assert_eq!(panel["slos"][0]["budgetSeries"], json!([]));
    }
    assert_eq!(
        server.panel(Some("sloId=missing")).await,
        (StatusCode::OK, json!({"slos": []}))
    );

    let (status, preview) = server
        .preview(json!({"service": "checkout", "targetPercent": 99.9}))
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["until"], NOW);
    assert_eq!(preview["since"], "2026-12-06T06:30:00Z");
    assert!(preview["error"].is_string());
    assert_eq!(preview["points"], json!([]));
    let (status, refused) = server
        .preview(
            json!({"service": "checkout", "targetPercent": 99.9, "filter": "service.name = 'x'"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
}

#[test]
fn the_slo_routes_are_built_and_served_with_their_keys() {
    let built: Vec<(Method, &str)> = super::super::built()
        .iter()
        .filter(|route| route.path.starts_with("/slos"))
        .map(|route| (route.method.clone(), route.path))
        .collect();
    let mine: Vec<(Method, &str)> = routes()
        .iter()
        .map(|route| (route.method.clone(), route.path))
        .collect();
    assert_eq!(
        mine,
        [
            (Method::GET, "/slos"),
            (Method::POST, "/slos"),
            (Method::POST, "/slos/preview"),
            (Method::GET, "/slos/panel"),
            (Method::GET, "/slos/{slo_id}"),
            (Method::PATCH, "/slos/{slo_id}"),
            (Method::DELETE, "/slos/{slo_id}"),
        ]
    );
    assert_eq!(built, mine);
    for route in routes() {
        let path = format!("/api{}", route.path.replace("{slo_id}", "example"));
        let served = crate::server::route_for(&route.method, &path).expect("served");
        assert_eq!(served.template, format!("/api{}", route.path));
        assert_eq!(served.credential(), route.declares.credential);
        assert!(crate::server::is_built(&route.method, route.path));
    }
    // The literal paths are matched before the SLO id.
    for (method, path) in [
        (Method::POST, "/api/slos/preview"),
        (Method::GET, "/api/slos/panel"),
    ] {
        let served = crate::server::route_for(&method, path).unwrap();
        assert_eq!(served.template, path);
    }
}

// ── What the request's task sees, failures and requests that go ──

tokio::task_local! {
    /// Set around a request as an installation sets what it keeps for the request's own task (its
    /// collection of the request's records): a write made in another task does not see it.
    static MARK: ();
    /// What the request's task collects of the open core's records.
    static SINK: Arc<Mutex<Vec<Logged>>>;
}

fn marked() -> bool {
    MARK.try_with(|_| ()).is_ok()
}

/// One write the monitor routes asked the store for.
#[derive(Debug, Clone, PartialEq)]
struct Asked {
    kind: &'static str,
    /// The monitor's id, for an update or a delete; its name, for a create.
    target: String,
    /// The name the write gives the monitor; empty for a delete.
    name: String,
    /// Whether the task that asked carried [`MARK`].
    marked: bool,
}

/// What the scripted store does with one write.
enum Step {
    /// The memory store writes it.
    Pass,
    /// The store fails it.
    Fail,
    /// The store answers it busy, as while a check holds the monitor's write guard (updates).
    Busy,
    /// The store answers that the monitor changed after the update read it, writing nothing
    /// (updates).
    Changed,
    /// It waits at the gate, then the memory store writes it.
    Wait(Arc<Gate>),
}

/// Where a scripted write waits until the test opens it.
struct Gate {
    reached: Notify,
    open: Semaphore,
}

impl Gate {
    fn new() -> Arc<Gate> {
        Arc::new(Gate {
            reached: Notify::new(),
            open: Semaphore::new(0),
        })
    }

    async fn pass(&self) {
        self.reached.notify_one();
        let _ = self.open.acquire().await;
    }

    /// Returns once a write waits here.
    async fn reached(&self) {
        self.reached.notified().await
    }

    fn open(&self) {
        self.open.add_permits(1_000);
    }
}

type Script = Box<dyn FnMut(&Asked, &MemoryMonitorStore) -> Step + Send>;

/// The monitor store over memory, each create, update and delete logged and handed to the test's
/// script first, which may change what is stored, fail the write, answer it busy, or hold it.
struct Scripted {
    inner: Arc<MemoryMonitorStore>,
    script: Mutex<Option<Script>>,
    asked: Mutex<Vec<Asked>>,
}

impl Scripted {
    fn over(inner: Arc<MemoryMonitorStore>) -> Scripted {
        Scripted {
            inner,
            script: Mutex::new(None),
            asked: Mutex::new(Vec::new()),
        }
    }

    fn script(&self, script: impl FnMut(&Asked, &MemoryMonitorStore) -> Step + Send + 'static) {
        *self.script.lock().unwrap() = Some(Box::new(script));
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    async fn step(&self, kind: &'static str, target: &str, name: &str) -> Step {
        let asked = Asked {
            kind,
            target: target.to_owned(),
            name: name.to_owned(),
            marked: marked(),
        };
        self.asked.lock().unwrap().push(asked.clone());
        let step = match self.script.lock().unwrap().as_mut() {
            Some(script) => script(&asked, &self.inner),
            None => Step::Pass,
        };
        match step {
            Step::Wait(gate) => {
                gate.pass().await;
                Step::Pass
            }
            step => step,
        }
    }
}

fn scripted_failure() -> StoreError {
    StoreError("the test's script failed this write".into())
}

#[async_trait]
impl MonitorStore for Scripted {
    async fn live_groups(&self) -> Result<Vec<GroupRecord>, StoreError> {
        self.inner.live_groups().await
    }

    async fn group(&self, id: &str) -> Result<Option<GroupRecord>, StoreError> {
        self.inner.group(id).await
    }

    async fn group_monitor_counts(&self) -> Result<BTreeMap<String, u64>, StoreError> {
        self.inner.group_monitor_counts().await
    }

    async fn monitors_using_group(&self, id: &str) -> Result<Vec<(String, String)>, StoreError> {
        self.inner.monitors_using_group(id).await
    }

    async fn create_group(&self, group: GroupRecord) -> Result<GroupCreated, StoreError> {
        self.inner.create_group(group).await
    }

    async fn update_group(
        &self,
        id: &str,
        update: GroupUpdate<'_>,
    ) -> Result<GroupUpdated, StoreError> {
        self.inner.update_group(id, update).await
    }

    async fn delete_group(
        &self,
        id: &str,
        deleted_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GroupDeleted, StoreError> {
        self.inner.delete_group(id, deleted_by, now).await
    }

    async fn move_and_delete_group(
        &self,
        id: &str,
        targets: &[String],
        check: MoveCheck<'_>,
        deleted_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GroupMoved, StoreError> {
        self.inner
            .move_and_delete_group(id, targets, check, deleted_by, now)
            .await
    }

    async fn live_monitors(&self) -> Result<Vec<MonitorRecord>, StoreError> {
        self.inner.live_monitors().await
    }

    async fn monitor(&self, id: &str) -> Result<Option<MonitorRecord>, StoreError> {
        self.inner.monitor(id).await
    }

    async fn monitor_named(&self, name: &str) -> Result<Option<MonitorRecord>, StoreError> {
        self.inner.monitor_named(name).await
    }

    async fn band_summaries(
        &self,
        monitor_ids: &[String],
    ) -> Result<BTreeMap<String, AnomalyBandSummary>, StoreError> {
        self.inner.band_summaries(monitor_ids).await
    }

    async fn review_facts(
        &self,
        week_ago: DateTime<Utc>,
        quarter_ago: DateTime<Utc>,
    ) -> Result<BTreeMap<String, ReviewFacts>, StoreError> {
        self.inner.review_facts(week_ago, quarter_ago).await
    }

    async fn last_fired(
        &self,
        monitor_ids: &[String],
    ) -> Result<BTreeMap<String, DateTime<Utc>>, StoreError> {
        self.inner.last_fired(monitor_ids).await
    }

    async fn firing_summary(
        &self,
        query: &FiringQuery,
        bucket_seconds: i64,
        slices: i64,
    ) -> Result<Vec<(i64, i64, i64)>, StoreError> {
        self.inner
            .firing_summary(query, bucket_seconds, slices)
            .await
    }

    async fn firing_detail(
        &self,
        monitor_id: &str,
        firing_id: &str,
        query: &DetailQuery,
    ) -> Result<Option<FiringDetail>, StoreError> {
        self.inner.firing_detail(monitor_id, firing_id, query).await
    }

    async fn anomaly_bands(
        &self,
        monitor_id: &str,
        version: &str,
    ) -> Result<Vec<AnomalyBandRecord>, StoreError> {
        self.inner.anomaly_bands(monitor_id, version).await
    }

    async fn row_cursor(&self, monitor_id: &str) -> Result<Option<RowCursorRecord>, StoreError> {
        self.inner.row_cursor(monitor_id).await
    }

    async fn create_monitor(
        &self,
        monitor: MonitorRecord,
        groups: Option<GroupsCheck<'_>>,
    ) -> Result<MonitorCreated, StoreError> {
        let name = monitor.name.clone();
        match self.step("create", &name, &name).await {
            Step::Pass => self.inner.create_monitor(monitor, groups).await,
            _ => Err(scripted_failure()),
        }
    }

    async fn update_monitor(
        &self,
        id: &str,
        change: MonitorChange<'_>,
    ) -> Result<MonitorChanged, StoreError> {
        let name = change.changed.name.clone();
        match self.step("update", id, &name).await {
            Step::Pass => self.inner.update_monitor(id, change).await,
            Step::Busy => Ok(MonitorChanged::Busy),
            Step::Changed => Ok(MonitorChanged::Changed),
            _ => Err(scripted_failure()),
        }
    }

    async fn delete_monitor(&self, id: &str, now: DateTime<Utc>) -> Result<bool, StoreError> {
        match self.step("delete", id, "").await {
            Step::Pass => self.inner.delete_monitor(id, now).await,
            _ => Err(scripted_failure()),
        }
    }

    async fn silence_monitor(
        &self,
        silence: SilenceRecord,
        updated_by: Option<String>,
    ) -> Result<SilenceChanged<SilenceRecord>, StoreError> {
        self.inner.silence_monitor(silence, updated_by).await
    }

    async fn unsilence_monitor(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<SilenceChanged<bool>, StoreError> {
        self.inner.unsilence_monitor(id, now).await
    }

    async fn write_guard_busy(&self, monitor_id: &str) -> Result<bool, StoreError> {
        self.inner.write_guard_busy(monitor_id).await
    }

    async fn monitor_firings(
        &self,
        monitor_id: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<FiringRecord>, StoreError> {
        self.inner.monitor_firings(monitor_id, limit, offset).await
    }

    async fn recent_firings(&self, query: &FiringQuery) -> Result<Vec<ListedFiring>, StoreError> {
        self.inner.recent_firings(query).await
    }

    async fn overlapping_firings(
        &self,
        monitor_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<FiringRecord>, StoreError> {
        self.inner
            .overlapping_firings(monitor_id, start, end, limit)
            .await
    }

    async fn resolve_firing(
        &self,
        monitor_id: &str,
        firing_id: &str,
        details: Value,
        now: DateTime<Utc>,
    ) -> Result<FiringResolved, StoreError> {
        self.inner
            .resolve_firing(monitor_id, firing_id, details, now)
            .await
    }

    async fn redispatch_firing(
        &self,
        monitor_id: &str,
        firing_id: &str,
        now: DateTime<Utc>,
    ) -> Result<FiringRedispatched, StoreError> {
        self.inner
            .redispatch_firing(monitor_id, firing_id, now)
            .await
    }
}

/// The SLO store over memory, failing what a test asks it to.
struct Faulty {
    inner: Arc<MemorySloStore>,
    /// Every removal fails.
    fail_removes: AtomicBool,
    /// The changes asked for so far, and the first of them that fails, and every one after it.
    changes: AtomicUsize,
    failing_from: AtomicUsize,
    /// Whether the write locks it holds went, as a PostgreSQL lock goes with its connection.
    lost: Arc<AtomicBool>,
}

impl Faulty {
    fn over(inner: Arc<MemorySloStore>) -> Faulty {
        Faulty {
            inner,
            fail_removes: AtomicBool::new(false),
            changes: AtomicUsize::new(0),
            failing_from: AtomicUsize::new(usize::MAX),
            lost: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Fail the `n`th change from now on (the first: 1), and every one after it.
    fn fail_changes_from(&self, n: usize) {
        let asked = self.changes.load(Ordering::SeqCst);
        self.failing_from.store(asked + n - 1, Ordering::SeqCst);
    }
}

fn faulted() -> SloStoreError {
    SloStoreError::Failed("the test failed this write".into())
}

#[async_trait]
impl SloStore for Faulty {
    async fn slos(&self, service: Option<&str>) -> Result<Vec<SloRecord>, SloStoreError> {
        self.inner.slos(service).await
    }

    async fn slo(&self, id: &str) -> Result<Option<SloRecord>, SloStoreError> {
        self.inner.slo(id).await
    }

    async fn add(&self, slo: SloRecord, limit: usize) -> Result<SloRecord, SloStoreError> {
        self.inner.add(slo, limit).await
    }

    async fn change(
        &self,
        id: &str,
        change: &SloChange,
        now: DateTime<Utc>,
    ) -> Result<Option<SloRecord>, SloStoreError> {
        let asked = self.changes.fetch_add(1, Ordering::SeqCst);
        if asked >= self.failing_from.load(Ordering::SeqCst) {
            return Err(faulted());
        }
        self.inner.change(id, change, now).await
    }

    async fn remove(&self, id: &str) -> Result<bool, SloStoreError> {
        if self.fail_removes.load(Ordering::SeqCst) {
            return Err(faulted());
        }
        self.inner.remove(id).await
    }

    async fn write_lock(&self, id: &str) -> Result<SloWriteLock, SloStoreError> {
        let lock = self.inner.write_lock(id).await?;
        Ok(SloWriteLock::new(Losing {
            lock,
            lost: self.lost.clone(),
        }))
    }
}

/// A write lock of [`Faulty`]: no longer held once the test says it went.
struct Losing {
    lock: SloWriteLock,
    lost: Arc<AtomicBool>,
}

#[async_trait]
impl HeldLock for Losing {
    async fn release(self: Box<Self>) {
        self.lock.release().await
    }

    async fn holds(&self) -> bool {
        !self.lost.load(Ordering::SeqCst) && self.lock.holds().await
    }
}

/// One event the open core logged, as a test reads it.
#[derive(Debug, Clone, Default, PartialEq)]
struct Logged {
    target: String,
    event: String,
    part: String,
    outcome: String,
}

#[derive(Default)]
struct Fields(Logged);

impl tracing::field::Visit for Fields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "event" => self.0.event = value.to_owned(),
            "part" => self.0.part = value.to_owned(),
            "outcome" => self.0.outcome = value.to_owned(),
            _ => {}
        }
    }

    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

/// Takes every event into `all`, and those of a task in [`SINK`]'s scope into its sink too, as an
/// installation collects a request's records from the request's own task.
struct Capture {
    all: Arc<Mutex<Vec<Logged>>>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut logged = fields.0;
        logged.target = event.metadata().target().to_owned();
        let _ = SINK.try_with(|sink| sink.lock().unwrap().push(logged.clone()));
        self.all.lock().unwrap().push(logged);
    }
}

/// Every event of this thread, its tasks' included, while the guard lives.
fn capture() -> (Arc<Mutex<Vec<Logged>>>, tracing::subscriber::DefaultGuard) {
    let all: Arc<Mutex<Vec<Logged>>> = Arc::default();
    let subscriber = tracing_subscriber::registry().with(Capture { all: all.clone() });
    let guard = tracing::subscriber::set_default(subscriber);
    // Another test may have met these events first with no subscriber, which tracing keeps as
    // "never": ask again now that one listens.
    tracing::callsite::rebuild_interest_cache();
    (all, guard)
}

fn events(logged: &Mutex<Vec<Logged>>, event: &str) -> Vec<Logged> {
    logged
        .lock()
        .unwrap()
        .iter()
        .filter(|line| line.event == event)
        .cloned()
        .collect()
}

/// `work` as an installation runs a request: in a task of its own that carries [`MARK`], with
/// what the open core records in it collected.
async fn as_request<F: Future>(work: F) -> (F::Output, Vec<Logged>) {
    let sink: Arc<Mutex<Vec<Logged>>> = Arc::default();
    let out = SINK.scope(sink.clone(), MARK.scope((), work)).await;
    let collected = sink.lock().unwrap().clone();
    (out, collected)
}

/// Waits until the SLO's write lock is free, and returns it let go again.
async fn lock_freed(server: &Server, id: &str) {
    for _ in 0..1_000 {
        if let Ok(lock) = server.slos.write_lock(id).await {
            lock.release().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the SLO's write lock was never let go");
}

/// A reader of no rows: every read answers empty.
struct NoRows;

struct SpanRollup;

#[async_trait]
impl TelemetryReader for SpanRollup {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        let catalog = struct_ql::rollups::catalog_reads_in(self.scope());
        let row = |fields: &[(&str, &str)]| {
            Row::new(
                fields
                    .iter()
                    .map(|(k, v)| (k.to_string(), RowValue::Str(v.to_string())))
                    .collect(),
            )
        };
        if read.sql == catalog[1].0 {
            Ok(vec![row(&[
                ("view", "span_metrics_1m_refresh"),
                ("covered_until", NOW),
            ])])
        } else if read.sql == catalog[2].0 {
            Ok(vec![row(&[
                ("RollupFamily", "span_metrics"),
                ("Dimension", "struct.capture.completion"),
                ("Since", "2026-12-01T00:00:00Z"),
            ])])
        } else {
            Ok(Vec::new())
        }
    }

    fn scope(&self) -> &ReadScope {
        default_scope()
    }
}

fn default_scope() -> &'static ReadScope {
    static SCOPE: std::sync::LazyLock<ReadScope> =
        std::sync::LazyLock::new(|| ReadScope::single("default"));
    &SCOPE
}

#[async_trait]
impl TelemetryReader for NoRows {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_bound(&self, _read: &Read) -> Result<Vec<Row>, QueryReadError> {
        Ok(Vec::new())
    }

    fn scope(&self) -> &ReadScope {
        default_scope()
    }
}

const AT_CAP: &str = "Code: 202. DB::Exception: Too many simultaneous queries for user reader. \
                      Current: 2, maximum: 2. (TOO_MANY_SIMULTANEOUS_QUERIES)";

/// A reader whose login is full for each statement's first try: ClickHouse refuses it at the
/// login's query cap, and answers it with no rows when it is sent again. It waits for room as the
/// ClickHouse reader does, for an interactive read's wait.
struct FullOnce {
    tries: Mutex<Vec<String>>,
    jitter: Jitter,
}

#[async_trait]
impl TelemetryReader for FullOnce {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        with_room(
            crate::store::telemetry::room::DEFAULT_ROOM_WAIT,
            &self.jitter,
            |error: &QueryReadError| at_login_query_cap(Some(202), &error.error.message),
            || {
                let first = {
                    let mut tries = self.tries.lock().unwrap();
                    let first = !tries.contains(&read.sql);
                    tries.push(read.sql.clone());
                    first
                };
                // Once room came: a count in the window's last five minutes, of the bad requests
                // when the statement counts bad ones, else of all of them.
                let value = if read.sql.contains("StatusCode") {
                    3
                } else {
                    1000
                };
                async move {
                    if first {
                        Err(QueryReadError::server(Some(202), AT_CAP))
                    } else {
                        Ok(vec![Row::new(vec![
                            (
                                "b".into(),
                                RowValue::DateTime(
                                    Timestamp::parse_iso("2026-12-13T06:25:00Z").unwrap(),
                                ),
                            ),
                            ("value".into(), RowValue::Int(value)),
                        ])])
                    }
                }
            },
        )
        .await
    }

    fn scope(&self) -> &ReadScope {
        default_scope()
    }
}

#[tokio::test]
async fn an_slo_s_writes_and_their_put_back_run_in_the_request_s_task_and_its_records_reach_it() {
    let (logged, _guard) = capture();
    let server = Server::checking(Telemetry::new(Arc::new(NoRows)));
    // A latency SLO: its slow alert checks every hour, so both alerts' raw windows can be checked
    // without the rollups.
    let mut body = checkout();
    body["indicator"] = json!("latency");
    body["latencyThresholdMs"] = json!(300);
    let ((status, slo), collected) = as_request(server.create(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{slo}");
    let checks: Vec<&Logged> = collected
        .iter()
        .filter(|line| line.event == "monitors.save_check")
        .collect();
    assert_eq!(checks.len(), 2, "{collected:#?}");
    assert!(checks
        .iter()
        .all(|check| check.target == "struct_api::monitors" && check.outcome == "ok"));
    assert_eq!(events(&logged, "monitors.save_check").len(), 2);
    let id = id_of(&slo);
    let slow = alert_id(&slo, 1);
    server.scripted.script(move |asked, _| {
        if asked.kind == "update" && asked.target == slow {
            Step::Fail
        } else {
            Step::Pass
        }
    });
    let ((status, _), collected) =
        as_request(server.update(&id, json!({"name": "Payments"}))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        collected.iter().any(|line| line.event == "slo.put_back"),
        "{collected:#?}"
    );
    let asked = server.scripted.asked();
    assert_eq!(asked.len(), 5, "{asked:#?}");
    assert!(asked.iter().all(|asked| asked.marked), "{asked:#?}");
    assert_eq!(
        server.slos.slo(&id).await.unwrap().unwrap().name,
        "Checkout"
    );
}

#[tokio::test]
async fn a_create_whose_undo_fails_keeps_what_is_left_logs_it_and_answers_the_first_refusal() {
    let (logged, _guard) = capture();
    let server = Server::new();
    server.scripted.script(|asked, _| match asked.kind {
        "create" if asked.name.ends_with("slow burn") => Step::Fail,
        "delete" => Step::Fail,
        _ => Step::Pass,
    });
    let (status, answer) = server.create(checkout()).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    let failed = events(&logged, UNDO_CREATE_FAILED);
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(
        (failed[0].target.as_str(), failed[0].part.as_str()),
        ("struct_api::slos", "alerts")
    );
    let kept = server.slos.slos(None).await.unwrap();
    assert_eq!(kept.len(), 1);
    let names: Vec<String> = server.live().await.into_iter().map(|m| m.name).collect();
    assert_eq!(names, [monitor_name("Checkout", &FAST)]);
    assert_eq!(
        server.create(checkout()).await,
        typed(
            StatusCode::CONFLICT,
            "slo_name_taken",
            "Another SLO is named Checkout."
        )
    );
    server.scripted.script(|_, _| Step::Pass);
    let (status, changed) = server.update(&kept[0].id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(server.live().await.len(), 2);
    assert_eq!(
        server.delete(&kept[0].id).await,
        (StatusCode::OK, json!({"deleted": true}))
    );
    assert!(server.live().await.is_empty());

    // Its alerts deleted but not its row: the row is kept, and that is logged too.
    server.faults.fail_removes.store(true, Ordering::SeqCst);
    server.scripted.script(|asked, _| match asked.kind {
        "create" if asked.name.ends_with("slow burn") => Step::Fail,
        _ => Step::Pass,
    });
    assert_eq!(
        server.create(checkout()).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let failed = events(&logged, UNDO_CREATE_FAILED);
    assert_eq!(failed.len(), 2, "{failed:#?}");
    assert_eq!(failed[1].part, "row");
    assert_eq!(server.slos.slos(None).await.unwrap().len(), 1);
    assert!(server.live().await.is_empty());
}

#[tokio::test]
async fn a_put_back_that_fails_is_logged_row_and_alert_and_the_first_refusal_answered() {
    let (logged, _guard) = capture();
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let (fast, slow) = (alert_id(&slo, 0), alert_id(&slo, 1));
    let back = monitor_name("Checkout", &FAST);
    server.scripted.script(move |asked, _| match asked.kind {
        "update" if asked.target == slow => Step::Fail,
        "update" if asked.target == fast && asked.name == back => Step::Fail,
        _ => Step::Pass,
    });
    // The change's own write of the row passes; putting it back fails.
    server.faults.fail_changes_from(2);
    let (status, _) = server.update(&id, json!({"name": "Payments"})).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let failed = events(&logged, PUT_BACK_FAILED);
    let parts: Vec<&str> = failed.iter().map(|line| line.part.as_str()).collect();
    assert_eq!(parts, ["row", "fast"], "{failed:#?}");
    assert!(failed.iter().all(|line| line.target == "struct_api::slos"));
    assert!(events(&logged, "slo.put_back").is_empty());
    // What could not be put back stays for the SLO's next change.
    assert_eq!(
        server.slos.slo(&id).await.unwrap().unwrap().name,
        "Payments"
    );
}

#[tokio::test]
async fn a_create_whose_request_goes_is_undone_to_its_end_under_its_lock() {
    let server = Server::new();
    let (making, undoing) = (Gate::new(), Gate::new());
    let (held, freed) = (making.clone(), undoing.clone());
    server.scripted.script(move |asked, _| match asked.kind {
        "create" if asked.name.ends_with("slow burn") => Step::Wait(held.clone()),
        "delete" => Step::Wait(freed.clone()),
        _ => Step::Pass,
    });
    let mut request = Box::pin(server.create(checkout()));
    tokio::select! {
        biased;
        answer = &mut request => panic!("answered before it went: {answer:?}"),
        () = making.reached() => {}
    }
    drop(request);
    let id = server.slos.slos(None).await.unwrap()[0].id.clone();
    undoing.reached().await;
    // The undo holds the SLO's lock while it runs.
    assert!(matches!(
        server.slos.write_lock(&id).await,
        Err(SloStoreError::Busy)
    ));
    undoing.open();
    lock_freed(&server, &id).await;
    assert!(server.slos.slos(None).await.unwrap().is_empty());
    assert!(server.live().await.is_empty());
}

#[tokio::test]
async fn a_change_whose_request_goes_is_put_back_to_its_end_under_its_lock() {
    let (logged, _guard) = capture();
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let (fast, slow) = (alert_id(&slo, 0), alert_id(&slo, 1));
    let (writing, putting_back) = (Gate::new(), Gate::new());
    let (held, back) = (writing.clone(), putting_back.clone());
    let put_back_name = monitor_name("Checkout", &FAST);
    server.scripted.script(move |asked, _| match asked.kind {
        "update" if asked.target == slow => Step::Wait(held.clone()),
        "update" if asked.target == fast && asked.name == put_back_name => Step::Wait(back.clone()),
        _ => Step::Pass,
    });
    let mut request = Box::pin(server.update(&id, json!({"name": "Payments"})));
    tokio::select! {
        biased;
        answer = &mut request => panic!("answered before it went: {answer:?}"),
        () = writing.reached() => {}
    }
    drop(request);
    putting_back.reached().await;
    assert!(matches!(
        server.slos.write_lock(&id).await,
        Err(SloStoreError::Busy)
    ));
    putting_back.open();
    lock_freed(&server, &id).await;
    assert_eq!(
        server.slos.slo(&id).await.unwrap().unwrap().name,
        "Checkout"
    );
    let names: Vec<String> = server.live().await.into_iter().map(|m| m.name).collect();
    assert_eq!(
        names,
        [
            monitor_name("Checkout", &FAST),
            monitor_name("Checkout", &SLOW)
        ]
    );
    assert_eq!(events(&logged, "slo.put_back").len(), 1);
    assert!(events(&logged, PUT_BACK_FAILED).is_empty());
}

#[tokio::test]
async fn a_put_back_whose_request_goes_while_it_runs_starts_again_and_finishes() {
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let (fast, slow) = (alert_id(&slo, 0), alert_id(&slo, 1));
    let putting_back = Gate::new();
    let back = putting_back.clone();
    let put_back_name = monitor_name("Checkout", &FAST);
    let mut tries = 0;
    server.scripted.script(move |asked, _| match asked.kind {
        "update" if asked.target == slow => Step::Fail,
        "update" if asked.target == fast && asked.name == put_back_name => {
            tries += 1;
            if tries == 1 {
                Step::Wait(back.clone())
            } else {
                Step::Pass
            }
        }
        _ => Step::Pass,
    });
    let mut request = Box::pin(server.update(&id, json!({"name": "Payments"})));
    tokio::select! {
        biased;
        answer = &mut request => panic!("answered before it went: {answer:?}"),
        () = putting_back.reached() => {}
    }
    // The request goes while its own task puts the change back.
    drop(request);
    lock_freed(&server, &id).await;
    assert_eq!(
        server.slos.slo(&id).await.unwrap().unwrap().name,
        "Checkout"
    );
    assert_eq!(
        server.monitor(&alert_id(&slo, 0)).await.name,
        monitor_name("Checkout", &FAST)
    );
    let put_backs = server
        .scripted
        .asked()
        .iter()
        .filter(|asked| asked.kind == "update" && asked.name == monitor_name("Checkout", &FAST))
        .count();
    assert_eq!(put_backs, 2);
}

#[tokio::test]
async fn an_undo_that_fails_after_its_request_went_is_logged_with_its_marker() {
    let (logged, _guard) = capture();
    let server = Server::new();
    let making = Gate::new();
    let held = making.clone();
    server.scripted.script(move |asked, _| match asked.kind {
        "create" if asked.name.ends_with("slow burn") => Step::Wait(held.clone()),
        "delete" => Step::Fail,
        _ => Step::Pass,
    });
    let mut request = Box::pin(server.create(checkout()));
    tokio::select! {
        biased;
        answer = &mut request => panic!("answered before it went: {answer:?}"),
        () = making.reached() => {}
    }
    drop(request);
    let id = server.slos.slos(None).await.unwrap()[0].id.clone();
    lock_freed(&server, &id).await;
    let failed = events(&logged, UNDO_CREATE_FAILED);
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(
        (failed[0].target.as_str(), failed[0].part.as_str()),
        ("struct_api::slos", "alerts")
    );
    let names: Vec<String> = server.live().await.into_iter().map(|m| m.name).collect();
    assert_eq!(names, [monitor_name("Checkout", &FAST)]);

    // A change whose request goes, whose put back of its fast alert fails.
    server.scripted.script(|_, _| Step::Pass);
    let mut body = checkout();
    body["name"] = json!("Ledger");
    body["service"] = json!("ledger");
    let (status, slo) = server.create(body).await;
    assert_eq!(status, StatusCode::CREATED, "{slo}");
    let id = id_of(&slo);
    let (fast, slow) = (alert_id(&slo, 0), alert_id(&slo, 1));
    let writing = Gate::new();
    let held = writing.clone();
    let back = monitor_name("Ledger", &FAST);
    server.scripted.script(move |asked, _| match asked.kind {
        "update" if asked.target == slow => Step::Wait(held.clone()),
        "update" if asked.target == fast && asked.name == back => Step::Fail,
        _ => Step::Pass,
    });
    let mut request = Box::pin(server.update(&id, json!({"name": "Books"})));
    tokio::select! {
        biased;
        answer = &mut request => panic!("answered before it went: {answer:?}"),
        () = writing.reached() => {}
    }
    drop(request);
    lock_freed(&server, &id).await;
    let failed = events(&logged, PUT_BACK_FAILED);
    let parts: Vec<&str> = failed.iter().map(|line| line.part.as_str()).collect();
    assert_eq!(parts, ["fast"], "{failed:#?}");
    assert!(failed.iter().all(|line| line.target == "struct_api::slos"));
    assert_eq!(server.slos.slo(&id).await.unwrap().unwrap().name, "Ledger");
    assert_eq!(
        server.monitor(&alert_id(&slo, 0)).await.name,
        monitor_name("Books", &FAST)
    );
}

#[tokio::test]
async fn a_change_whose_write_lock_went_undoes_nothing_logs_it_and_answers_its_failure() {
    let (logged, _guard) = capture();
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let (fast, slow) = (alert_id(&slo, 0), alert_id(&slo, 1));
    // The slow alert's write fails as the change's lock goes with its connection: another change
    // may hold the lock by then, so neither the row nor the fast alert is put back.
    let (lost, failing) = (server.faults.lost.clone(), slow.clone());
    server.scripted.script(move |asked, _| match asked.kind {
        "update" if asked.target == failing => {
            lost.store(true, Ordering::SeqCst);
            Step::Fail
        }
        _ => Step::Pass,
    });
    let (status, _) = server.update(&id, json!({"name": "Payments"})).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        server.slos.slo(&id).await.unwrap().unwrap().name,
        "Payments"
    );
    assert_eq!(
        server.monitor(&fast).await.name,
        monitor_name("Payments", &FAST)
    );
    let updates: Vec<String> = server
        .scripted
        .asked()
        .into_iter()
        .filter(|asked| asked.kind == "update")
        .map(|asked| asked.target)
        .collect();
    assert_eq!(updates, [fast, slow]);
    let failed = events(&logged, PUT_BACK_FAILED);
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(
        (failed[0].part.as_str(), failed[0].outcome.as_str()),
        ("all", "write_lock_lost")
    );
    assert!(events(&logged, "slo.put_back").is_empty());

    // A create whose slow alert fails as its lock goes: its cleanup deletes nothing.
    server.faults.lost.store(false, Ordering::SeqCst);
    let lost = server.faults.lost.clone();
    server.scripted.script(move |asked, _| match asked.kind {
        "create" if asked.name.ends_with("slow burn") => {
            lost.store(true, Ordering::SeqCst);
            Step::Fail
        }
        _ => Step::Pass,
    });
    let mut body = checkout();
    body["name"] = json!("Ledger");
    body["service"] = json!("ledger");
    assert_eq!(
        server.create(body).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(!server
        .scripted
        .asked()
        .iter()
        .any(|asked| asked.kind == "delete"));
    let names: Vec<String> = server
        .slos
        .slos(None)
        .await
        .unwrap()
        .into_iter()
        .map(|slo| slo.name)
        .collect();
    assert_eq!(names, ["Ledger", "Payments"]);
    let failed = events(&logged, UNDO_CREATE_FAILED);
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(
        (failed[0].part.as_str(), failed[0].outcome.as_str()),
        ("all", "write_lock_lost")
    );

    // A delete whose first alert's delete fails as its lock goes: it stops there, its row kept.
    server.faults.lost.store(false, Ordering::SeqCst);
    let lost = server.faults.lost.clone();
    server.scripted.script(move |asked, _| match asked.kind {
        "delete" => {
            lost.store(true, Ordering::SeqCst);
            Step::Fail
        }
        _ => Step::Pass,
    });
    assert_eq!(
        server.delete(&id).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let deletes = server
        .scripted
        .asked()
        .iter()
        .filter(|asked| asked.kind == "delete")
        .count();
    assert_eq!(deletes, 1);
    assert!(server.slos.slo(&id).await.unwrap().is_some());
    let failed = events(&logged, DELETE_FAILED);
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(failed[0].outcome, "write_lock_lost");
}

#[tokio::test]
async fn a_change_whose_lock_went_before_its_request_went_is_not_undone_after_it() {
    let (logged, _guard) = capture();
    let server = Server::new();
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    let (fast, slow) = (alert_id(&slo, 0), alert_id(&slo, 1));
    let writing = Gate::new();
    let (held, waiting) = (writing.clone(), slow.clone());
    server.scripted.script(move |asked, _| match asked.kind {
        "update" if asked.target == waiting => Step::Wait(held.clone()),
        _ => Step::Pass,
    });
    let mut request = Box::pin(server.update(&id, json!({"name": "Payments"})));
    tokio::select! {
        biased;
        answer = &mut request => panic!("answered before it went: {answer:?}"),
        () = writing.reached() => {}
    }
    // Its lock goes with its connection, then its request goes.
    server.faults.lost.store(true, Ordering::SeqCst);
    drop(request);
    lock_freed(&server, &id).await;
    assert_eq!(
        server.slos.slo(&id).await.unwrap().unwrap().name,
        "Payments"
    );
    assert_eq!(
        server.monitor(&fast).await.name,
        monitor_name("Payments", &FAST)
    );
    let updates: Vec<String> = server
        .scripted
        .asked()
        .into_iter()
        .filter(|asked| asked.kind == "update")
        .map(|asked| asked.target)
        .collect();
    assert_eq!(updates, [fast, slow]);
    let failed = events(&logged, PUT_BACK_FAILED);
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(failed[0].outcome, "write_lock_lost");
    assert!(events(&logged, "slo.put_back").is_empty());
}

#[tokio::test]
async fn a_window_is_seven_thirty_or_ninety_whole_or_written_as_a_float() {
    let server = Server::new();
    for (name, days) in [("A", json!(7.0)), ("B", json!(30.0)), ("C", json!(90.0))] {
        let mut body = checkout();
        body["name"] = json!(name);
        body["windowDays"] = days.clone();
        let (status, slo) = server.create(body).await;
        assert_eq!(status, StatusCode::CREATED, "{days}: {slo}");
        assert_eq!(slo["windowDays"], json!(days.as_f64().unwrap() as i64));
    }
    let id = id_of(&server.list(None).await.1["slos"][0]);
    let (status, changed) = server.update(&id, json!({"windowDays": 30.0})).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["windowDays"], 30);
    for days in [
        json!(7.5),
        json!(14.0),
        json!(true),
        json!("7"),
        json!("30.0"),
        json!(null),
    ] {
        let mut body = checkout();
        body["name"] = json!("D");
        body["windowDays"] = days.clone();
        let (status, answer) = server.create(body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{days}: {answer}");
        assert_eq!(
            answer["detail"][0]["type"], "literal_error",
            "{days}: {answer}"
        );
        assert_eq!(answer["detail"][0]["loc"], json!(["body", "windowDays"]));
        // A change may send no window (null), which keeps the one it has.
        if !days.is_null() {
            let (status, _) = server.update(&id, json!({ "windowDays": days })).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{days}");
        }
    }
    assert_eq!(
        server.update(&id, json!({"windowDays": null})).await.0,
        StatusCode::OK
    );
}

#[tokio::test(start_paused = true)]
async fn a_read_refused_at_the_login_s_query_cap_waits_for_room_and_answers() {
    let reader = Arc::new(FullOnce {
        tries: Mutex::new(Vec::new()),
        jitter: random_jitter(),
    });
    let server = Server::reading(Telemetry::new(reader.clone()));
    let (status, preview) = server
        .preview(json!({"service": "checkout", "targetPercent": 99.9}))
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["error"], Value::Null, "{preview}");
    assert_eq!(
        (&preview["total"], &preview["bad"]),
        (&json!(1000), &json!(3)),
        "{preview}"
    );
    let tries = reader.tries.lock().unwrap().clone();
    let mut sent: BTreeMap<&str, usize> = BTreeMap::new();
    for sql in &tries {
        *sent.entry(sql.as_str()).or_default() += 1;
    }
    // The document's read went again once room came; nothing read went more than twice.
    assert!(sent.values().any(|n| *n == 2), "{sent:#?}");
    assert!(sent.values().all(|n| *n <= 2), "{sent:#?}");
}

// ── An installation's admission of an SLO's writes of its alerts ──

/// The cap of enabled monitors the test's admission keeps, as an installation may keep one.
const CAP: usize = 500;
const CAP_REACHED: &str = "The cap of enabled monitors is reached.";

/// An installation's admission as a test keeps it. It records each write it is asked about, as
/// `<kind> <alert> <enabled>` (an update's as read, then what it asks), and the labels it was given;
/// refuses a write that would turn on one monitor more than [`CAP`] of the store's live ones
/// (`429`); and once paused, refuses every write (`403`).
struct Admitting {
    monitors: Arc<MemoryMonitorStore>,
    paused: AtomicBool,
    asked: Mutex<Vec<String>>,
    labels: Mutex<Vec<Value>>,
}

impl Admitting {
    fn over(monitors: Arc<MemoryMonitorStore>) -> Admitting {
        Admitting {
            monitors,
            paused: AtomicBool::new(false),
            asked: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
        }
    }

    /// What it was asked since this was last read.
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

fn on(enabled: bool) -> &'static str {
    if enabled {
        "on"
    } else {
        "off"
    }
}

#[async_trait]
impl SloAlertAdmission for Admitting {
    async fn admit(&self, write: SloAlertWrite<'_>) -> Result<(), ApiError> {
        assert_eq!(write.actor, "token:admin-1");
        let alert = write.labels[SLO_ALERT_LABEL].as_str().unwrap_or("-");
        let (said, turns_on) = match write.change {
            SloAlertChange::Create { enabled } => {
                (format!("create {alert} {}", on(enabled)), enabled)
            }
            SloAlertChange::Update { enabled, requested } => (
                format!(
                    "update {alert} {}->{}",
                    on(enabled),
                    requested.map_or("-", on)
                ),
                requested == Some(true) && !enabled,
            ),
            SloAlertChange::Delete => (format!("delete {alert}"), false),
        };
        self.asked.lock().unwrap().push(said);
        self.labels.lock().unwrap().push(write.labels.clone());
        if self.paused.load(Ordering::SeqCst) {
            return Err(ApiError::typed(
                StatusCode::FORBIDDEN,
                "paused",
                "Monitor writes are paused.",
            ));
        }
        let live = self.monitors.live_monitors().await.expect("the store");
        if turns_on && live.iter().filter(|monitor| monitor.enabled).count() >= CAP {
            return Err(ApiError::text(StatusCode::TOO_MANY_REQUESTS, CAP_REACHED));
        }
        Ok(())
    }
}

/// `count` enabled monitors of no SLO, the first named `first`.
fn seed(server: &Server, count: usize, first: &str) {
    let rows: Vec<Value> = (0..count)
        .map(|n| {
            let name = if n == 0 {
                first.to_owned()
            } else {
                format!("Seed {n}")
            };
            json!({"id": format!("seed-{n}"), "name": name, "sourceType": "condition", "createdAt": NOW})
        })
        .collect();
    server
        .monitors
        .load(&json!({ "monitors": rows }))
        .expect("the seeds");
}

/// A latency SLO's create: its slow alert checks every hour, so both alerts' raw windows can be
/// checked without the rollups.
fn latency(name: &str) -> Value {
    let mut body = checkout();
    body["name"] = json!(name);
    body["indicator"] = json!("latency");
    body["latencyThresholdMs"] = json!(300);
    body
}

/// The outcome of each save check a request's task recorded.
fn checks(collected: &[Logged]) -> Vec<String> {
    collected
        .iter()
        .filter(|line| line.event == "monitors.save_check")
        .map(|line| line.outcome.clone())
        .collect()
}

/// Each write the monitor store was asked for since this was last read, as `<kind> <target>`.
fn written(server: &Server) -> Vec<String> {
    std::mem::take(&mut *server.scripted.asked.lock().unwrap())
        .iter()
        .map(|asked| format!("{} {}", asked.kind, asked.target))
        .collect()
}

fn changed_meanwhile() -> Answer {
    text(
        StatusCode::CONFLICT,
        "The monitor was changed meanwhile, so this update wasn't saved. Read it again and send \
         the update again.",
    )
}

#[tokio::test]
async fn the_admission_is_asked_about_an_slo_s_own_alert_writes_alone_and_a_stale_one_is_refused() {
    let (server, admitting) = Server::admitting(
        Telemetry::for_cases(None).expect("telemetry"),
        SaveChecks::Pass,
    );
    let (status, slo) = server.create(checkout()).await;
    assert_eq!(status, StatusCode::CREATED, "{slo}");
    let (id, fast) = (id_of(&slo), alert_id(&slo, 0));
    assert_eq!(admitting.asked(), ["create fast on", "create slow on"]);

    // No write of no SLO's is asked: a monitor's create, change and delete, and a change of an
    // alert's groups alone.
    let (status, plain) = server
        .monitor_create(monitor_body("Plain", json!({})))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{plain}");
    let plain = plain["id"].as_str().expect("its id").to_owned();
    let off = json!({"enabled": false});
    assert_eq!(server.monitor_update(&plain, off).await.0, StatusCode::OK);
    let groups = json!({"notificationGroupIds": ["g-2"]});
    assert_eq!(
        server.monitor_update(&fast, groups.clone()).await.0,
        StatusCode::OK
    );
    // A write the SLO makes of a monitor it does not own is refused, unasked and unwritten, and
    // never made as a write of no SLO's; with no admission given, it is made as before.
    let own = || SloWrite {
        slo_id: id.clone(),
        ..SloWrite::default()
    };
    for body in [json!({"enabled": true}), groups] {
        let answer = as_slo(own(), server.monitor_update(&plain, body)).await;
        assert_eq!(answer, changed_meanwhile());
    }
    let stale = as_slo(own(), server.monitor_delete(&plain)).await;
    assert_eq!(stale, changed_meanwhile());
    assert!(!server.monitor(&plain).await.enabled);
    assert!(admitting.asked().is_empty());
    let standalone = Server::new();
    let (_, made) = standalone
        .monitor_create(monitor_body("Plain", json!({})))
        .await;
    let made = made["id"].as_str().expect("its id").to_owned();
    let answer = as_slo(own(), standalone.monitor_delete(&made)).await;
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);

    // The SLO's own, each with the alert's labels: renamed, turned off, then on (asked before its
    // check and again as it is written), then deleted.
    admitting.labels.lock().unwrap().clear();
    let (status, changed) = server.update(&id, json!({"name": "Payments"})).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        admitting.asked(),
        ["update fast on->-", "update slow on->-"]
    );
    let update = |body| server.update(&id, body);
    assert_eq!(update(json!({"enabled": false})).await.0, StatusCode::OK);
    assert_eq!(
        admitting.asked(),
        ["update fast on->off", "update slow on->off"]
    );
    assert_eq!(update(json!({"enabled": true})).await.0, StatusCode::OK);
    assert_eq!(
        admitting.asked(),
        [
            "update fast off->on",
            "update fast off->on",
            "update slow off->on",
            "update slow off->on"
        ]
    );
    assert_eq!(server.delete(&id).await.0, StatusCode::OK);
    let mut deleted = admitting.asked();
    deleted.sort();
    assert_eq!(deleted, ["delete fast", "delete slow"]);
    let labels = admitting.labels.lock().unwrap().clone();
    assert_eq!(labels.len(), 10);
    assert!(labels.iter().all(|labels| labels[SLO_LABEL] == id));
}

#[tokio::test]
async fn at_the_cap_an_alert_is_refused_before_its_name_or_check_and_the_first_one_undone() {
    let (_logged, _guard) = capture();
    let refused = text(StatusCode::TOO_MANY_REQUESTS, CAP_REACHED);
    let fast_name = monitor_name("Checkout", &FAST);
    let checking = || Server::admitting(Telemetry::new(Arc::new(NoRows)), SaveChecks::Run);

    // 498: both alerts are admitted, checked and made.
    let (server, admitting) = checking();
    seed(&server, 498, "Seed 0");
    let ((status, slo), collected) = as_request(server.create(latency("Checkout"))).await;
    assert_eq!(status, StatusCode::CREATED, "{slo}");
    assert_eq!(checks(&collected), ["ok", "ok"]);
    assert_eq!(admitting.asked(), ["create fast on", "create slow on"]);

    // 499: the fast alert is checked and made; the slow one is refused before its check, and the
    // fast one is deleted again with the SLO's row.
    let (server, admitting) = checking();
    seed(&server, 499, "Seed 0");
    let (answer, collected) = as_request(server.create(latency("Checkout"))).await;
    assert_eq!(answer, refused);
    assert_eq!(checks(&collected), ["ok"]);
    assert_eq!(
        admitting.asked(),
        ["create fast on", "create slow on", "delete fast"]
    );
    let made = written(&server);
    assert_eq!(made.len(), 2, "{made:?}");
    assert_eq!(made[0], format!("create {fast_name}"));
    assert!(made[1].starts_with("delete "), "{made:?}");
    assert!(server.slos.slos(None).await.unwrap().is_empty());
    assert_eq!(server.live().await.len(), 499);

    // 500, a monitor already named as the fast alert: the cap answers before the name is looked
    // up, and nothing is checked or made.
    let (server, admitting) = checking();
    seed(&server, 500, &fast_name);
    let (answer, collected) = as_request(server.create(latency("Checkout"))).await;
    assert_eq!(answer, refused);
    assert!(checks(&collected).is_empty());
    assert!(written(&server).is_empty());
    assert_eq!(admitting.asked(), ["create fast on"]);

    // An SLO made off is admitted at 500, its alerts unchecked: the name is looked up next.
    let mut off = latency("Checkout");
    off["enabled"] = json!(false);
    let ((status, answer), collected) = as_request(server.create(off.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(admitting.asked(), ["create fast off"]);
    off["name"] = json!("Payments");
    let ((status, slo), more) = as_request(server.create(off)).await;
    assert_eq!(status, StatusCode::CREATED, "{slo}");
    assert!(checks(&collected).is_empty() && checks(&more).is_empty());
    assert_eq!(admitting.asked(), ["create fast off", "create slow off"]);
    written(&server);

    // A name another SLO has is answered first: nothing is asked, checked or written.
    let ((status, answer), collected) = as_request(server.create(latency("Payments"))).await;
    assert_eq!(
        (status, answer),
        typed(
            StatusCode::CONFLICT,
            "slo_name_taken",
            "Another SLO is named Payments."
        )
    );
    assert!(checks(&collected).is_empty());
    assert!(admitting.asked().is_empty());
    assert!(written(&server).is_empty());
}

/// A reader of no rows until a test cuts it off; from then on, each read fails as when ClickHouse
/// does not answer in time.
struct CutOff {
    off: AtomicBool,
}

#[async_trait]
impl TelemetryReader for CutOff {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_bound(&self, _read: &Read) -> Result<Vec<Row>, QueryReadError> {
        if self.off.load(Ordering::SeqCst) {
            return Err(QueryReadError::server(
                Some(209),
                "Code: 209. DB::NetException: Timeout exceeded while reading from socket. \
                 (SOCKET_TIMEOUT)",
            ));
        }
        Ok(Vec::new())
    }

    fn scope(&self) -> &ReadScope {
        default_scope()
    }
}

#[tokio::test]
async fn a_second_check_that_can_t_run_is_answered_below_the_cap_and_never_reached_at_it() {
    let (_logged, _guard) = capture();
    let fast_name = monitor_name("Checkout", &FAST);
    for (seeded, answered, outcomes) in [
        (
            498,
            StatusCode::SERVICE_UNAVAILABLE,
            vec!["ok", "monitor_check_unavailable"],
        ),
        (499, StatusCode::TOO_MANY_REQUESTS, vec!["ok"]),
    ] {
        let reader = Arc::new(CutOff {
            off: AtomicBool::new(false),
        });
        let (server, _) = Server::admitting(Telemetry::new(reader.clone()), SaveChecks::Run);
        seed(&server, seeded, "Seed 0");
        // ClickHouse stops answering once the fast alert is made.
        let fast = fast_name.clone();
        server.scripted.script(move |asked, _| {
            if asked.kind == "create" && asked.target == fast {
                reader.off.store(true, Ordering::SeqCst);
            }
            Step::Pass
        });
        let ((status, answer), collected) = as_request(server.create(latency("Checkout"))).await;
        assert_eq!(status, answered, "{answer}");
        assert_eq!(checks(&collected), outcomes);
        assert_eq!(server.live().await.len(), seeded);
        assert!(server.slos.slos(None).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn turning_an_slo_back_on_at_the_cap_is_refused_before_the_check_and_the_first_put_back() {
    let (_logged, _guard) = capture();
    for (seeded, outcomes) in [(498, vec!["ok", "ok"]), (499, vec!["ok"]), (500, vec![])] {
        let (server, admitting) =
            Server::admitting(Telemetry::new(Arc::new(NoRows)), SaveChecks::Run);
        let (_, slo) = server.create(latency("Checkout")).await;
        let (id, fast) = (id_of(&slo), alert_id(&slo, 0));
        let turned = server.update(&id, json!({"enabled": false})).await;
        assert_eq!(turned.0, StatusCode::OK);
        seed(&server, seeded, "Seed 0");
        admitting.asked();
        written(&server);
        let ((status, answer), collected) =
            as_request(server.update(&id, json!({"enabled": true}))).await;
        assert_eq!(checks(&collected), outcomes, "{seeded}");
        let (asked, made) = (admitting.asked(), written(&server));
        if seeded == 498 {
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(asked.len(), 4);
            continue;
        }
        assert_eq!(
            (status, answer),
            text(StatusCode::TOO_MANY_REQUESTS, CAP_REACHED)
        );
        if seeded == 499 {
            // What it turned on is put back off, which the cap admits.
            assert_eq!(
                asked,
                [
                    "update fast off->on",
                    "update fast off->on",
                    "update slow off->on",
                    "update fast on->off"
                ]
            );
            assert_eq!(made, [format!("update {fast}"), format!("update {fast}")]);
        } else {
            assert_eq!(asked, ["update fast off->on"]);
            assert!(made.is_empty());
        }
        let alerts = server.live().await;
        assert!(alerts
            .iter()
            .filter(|monitor| !monitor.id.starts_with("seed-"))
            .all(|alert| !alert.enabled));
        assert!(!server.slos.slo(&id).await.unwrap().unwrap().enabled);
    }
}

#[tokio::test]
async fn a_paused_admission_refuses_before_any_check_and_an_undo_it_refuses_is_logged() {
    let (logged, _guard) = capture();
    let paused = typed(
        StatusCode::FORBIDDEN,
        "paused",
        "Monitor writes are paused.",
    );

    // Paused already: the SLO's first alert is refused before any check, and nothing is left.
    let (server, admitting) = Server::admitting(Telemetry::new(Arc::new(NoRows)), SaveChecks::Run);
    admitting.paused.store(true, Ordering::SeqCst);
    let (answer, collected) = as_request(server.create(latency("Checkout"))).await;
    assert_eq!(answer, paused);
    assert!(checks(&collected).is_empty());
    assert_eq!(admitting.asked(), ["create fast on"]);
    assert!(written(&server).is_empty());
    assert!(server.slos.slos(None).await.unwrap().is_empty());

    // Paused once the fast alert is made: the slow one is refused, and so is the fast one's delete,
    // which is logged; the SLO is kept with it.
    let pausing = |server: &Server, admitting: &Arc<Admitting>, kind: &'static str| {
        let admitting = admitting.clone();
        server.scripted.script(move |asked, _| {
            if asked.kind == kind {
                admitting.paused.store(true, Ordering::SeqCst);
            }
            Step::Pass
        });
    };
    let (server, admitting) = Server::admitting(
        Telemetry::for_cases(None).expect("telemetry"),
        SaveChecks::Pass,
    );
    pausing(&server, &admitting, "create");
    assert_eq!(server.create(checkout()).await, paused);
    assert_eq!(
        admitting.asked(),
        ["create fast on", "create slow on", "delete fast"]
    );
    let failed = events(&logged, UNDO_CREATE_FAILED);
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert_eq!(failed[0].part, "alerts");
    assert_eq!(server.slos.slos(None).await.unwrap().len(), 1);
    let names: Vec<String> = server.live().await.into_iter().map(|m| m.name).collect();
    assert_eq!(names, [monitor_name("Checkout", &FAST)]);

    // Paused once the fast alert is renamed: the slow one is refused, the row put back, and the fast
    // one's put back refused and logged.
    let (server, admitting) = Server::admitting(
        Telemetry::for_cases(None).expect("telemetry"),
        SaveChecks::Pass,
    );
    let (_, slo) = server.create(checkout()).await;
    let id = id_of(&slo);
    admitting.asked();
    pausing(&server, &admitting, "update");
    let answer = server.update(&id, json!({"name": "Payments"})).await;
    assert_eq!(answer, paused);
    assert_eq!(
        admitting.asked(),
        [
            "update fast on->-",
            "update slow on->-",
            "update fast on->-"
        ]
    );
    let failed = events(&logged, PUT_BACK_FAILED);
    let parts: Vec<&str> = failed.iter().map(|line| line.part.as_str()).collect();
    assert_eq!(parts, ["fast"], "{failed:#?}");
    let row = server.slos.slo(&id).await.unwrap().unwrap();
    assert_eq!(row.name, "Checkout");
}

#[tokio::test]
async fn each_attempt_of_an_slo_s_write_asks_again_about_the_alert_as_read_again() {
    let (server, admitting) = Server::admitting(
        Telemetry::for_cases(None).expect("telemetry"),
        SaveChecks::Pass,
    );
    let (_, slo) = server.create(checkout()).await;
    let (id, fast) = (id_of(&slo), alert_id(&slo, 0));
    admitting.asked();
    admitting.labels.lock().unwrap().clear();
    // The fast alert's first write finds it changed after it was read: nothing is written, and the
    // next attempt reads it again.
    let (target, once) = (fast.clone(), AtomicBool::new(false));
    server.scripted.script(move |asked, store| {
        if asked.kind != "update" || asked.target != target || once.swap(true, Ordering::SeqCst) {
            return Step::Pass;
        }
        let mut alert = store
            .monitors()
            .into_iter()
            .find(|m| m.id == target)
            .expect("the fast alert");
        alert.labels["team"] = json!("payments");
        alert.updated_at += TimeDelta::seconds(1);
        store.put_monitor(alert);
        Step::Changed
    });
    let (status, changed) = server.update(&id, json!({"name": "Payments"})).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        admitting.asked(),
        [
            "update fast on->-",
            "update fast on->-",
            "update slow on->-"
        ]
    );
    let labels = admitting.labels.lock().unwrap().clone();
    assert_eq!(labels[0].get("team"), None);
    assert_eq!(labels[1]["team"], "payments");
    let alert = server.monitor(&fast).await;
    assert_eq!(alert.name, monitor_name("Payments", &FAST));
    assert_eq!(alert.labels["team"], "payments");
}
