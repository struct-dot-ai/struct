use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use struct_ql::scope::ReadScope;
use struct_ql::{ReadRequest, ReadSummary, Row, RowValue, SettingValue};
use tokio::time::Instant;

use super::*;
use crate::auth::Caller;
use crate::dashboards::check::check_with_warnings;
use crate::dashboards::routes::dashboard_caller;
use crate::dashboards::service::SaveRequest;
use crate::dashboards::{text, Dashboards, DashboardsConfig, InstallationNames};
use crate::store::dashboards::{DashboardStore, DashboardTx, MemoryDashboards};
use crate::store::telemetry::names::{lookup_settings, Reason};
use crate::store::telemetry::{
    Arrival, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use crate::store::{MemoryStore, StoreError};

fn run(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(test);
}

fn board(filter: &str) -> Value {
    json!({
        "format":"struct.dashboard/v1","title":"Regions","time":{"range":"1h"},
        "queries":{"jobs":{"kind":"query","result":"scalar","queries":[
            {"name":"total","signal":"traces","aggregation":"count()","filter":filter}
        ]}},
        "panels":{"jobs":{"type":"stat","query":"jobs"},"goal":{"type":"slo","slo":"target"}},
        "layout":[["jobs","goal"]]
    })
}

fn omitted() -> Value {
    let mut doc =
        board("resource.cluster=$region AND resource.zone IN $zones AND resource.live='yes'");
    doc["variables"] = json!([
        {"name":"region","field":"resource.picker","default":"all"},
        {"name":"zones","field":"resource.zone","multi":true},
        {"name":"unused","field":"resource.ignored"}
    ]);
    doc["queries"]["extra"] =
        board("resource.live='no' AND tag.region='east'")["queries"]["jobs"].clone();
    doc
}

fn paths(items: &[Issue]) -> Vec<&str> {
    items.iter().map(|i| i.at.as_str()).collect()
}

#[test]
fn collect_used_pickers_all_declarations_and_both_filter_forms_once() {
    let surface = text::parse(&omitted().to_string()).unwrap();
    let validated = check_with_warnings(&surface, &ReadScope::single("site")).unwrap();
    let mut batch = collect(&surface, &validated);
    assert!(!batch.incomplete);
    assert_eq!(
        batch
            .asked
            .iter()
            .map(NameLookup::written)
            .collect::<Vec<_>>(),
        [
            "tag.region",
            "resource.cluster",
            "resource.live",
            "resource.picker",
            "resource.zone"
        ]
    );
    let query = batch.queries.iter().find(|q| q.id == "jobs").unwrap();
    assert_eq!(query.forms.len(), 2);
    let questions = |index: usize| {
        catalog_lookups(&query.forms[index], &*TextParser::shared())
            .unwrap()
            .iter()
            .map(NameLookup::written)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        questions(0),
        ["resource.cluster", "resource.live", "resource.zone"]
    );
    assert_eq!(questions(1), ["resource.live"]);
    let mut catalog = TelemetryCatalog::default();
    let fields = catalog.fields.entry(Signal::Traces).or_default();
    fields.resource.extend(["live".into(), "zone".into()]);
    let problems = errors(&validated, &mut batch, &catalog);
    assert_eq!(
        paths(&problems),
        [
            "/variables/0/field",
            "/queries/extra/queries/0/filter",
            "/queries/jobs/queries/0/filter"
        ]
    );
    assert!(problems[2].problem.contains("resource.cluster"));
}

#[test]
fn a_picker_is_checked_on_every_signal_that_uses_it() {
    let mut doc = board("service.name=$route");
    doc["variables"] = json!([{"name":"route","field":"resource.region"}]);
    doc["queries"]["other"] = doc["queries"]["jobs"].clone();
    doc["queries"]["other"]["queries"][0]["signal"] = json!("logs");
    let surface = text::parse(&doc.to_string()).unwrap();
    let validated = check_with_warnings(&surface, &ReadScope::single("site")).unwrap();
    let mut batch = collect(&surface, &validated);
    assert!(!batch.incomplete);
    assert_eq!(
        batch.asked.iter().map(|q| q.signal).collect::<Vec<_>>(),
        [Signal::Logs, Signal::Traces]
    );
    let mut catalog = TelemetryCatalog::default();
    catalog
        .fields
        .entry(Signal::Traces)
        .or_default()
        .resource
        .insert("region".into());
    catalog.fields.entry(Signal::Logs).or_default();
    let problems = errors(&validated, &mut batch, &catalog);
    assert_eq!(paths(&problems), ["/variables/0/field"]);
    assert!(problems[0].problem.contains("logs"));
}

#[test]
fn metric_name_and_type_are_checked_unless_the_answer_is_unchecked() {
    let mut doc = board("duration>0");
    doc["queries"]["jobs"]["queries"][0] = json!({
        "name":"n","signal":"metrics",
        "metric":{"metric":"jobs.depth","time":"latest","space":"max"}
    });
    let surface = text::parse(&doc.to_string()).unwrap();
    let validated = check_with_warnings(&surface, &ReadScope::single("site")).unwrap();
    let mut batch = collect(&surface, &validated);
    assert!(!batch.incomplete);
    assert_eq!(batch.asked.len(), 1);
    let question = batch.asked.first().unwrap();
    assert_eq!(question.kind, LookupKind::Metric);
    assert_eq!(question.written(), "jobs.depth");
    let mut catalog = TelemetryCatalog {
        metric_types: Some(Default::default()),
        ..Default::default()
    };
    let missing = errors(&validated, &mut batch, &catalog);
    assert_eq!(paths(&missing), ["/queries/jobs/queries/0/metric"]);
    catalog
        .metric_types
        .as_mut()
        .unwrap()
        .insert("jobs.depth".into(), struct_ql::MetricType::Histogram);
    let shape = errors(&validated, &mut batch, &catalog);
    assert_eq!(paths(&shape), ["/queries/jobs/queries/0/metric/time"]);
    catalog.unchecked_metrics.insert("jobs.depth".into());
    assert!(errors(&validated, &mut batch, &catalog).is_empty());
}

type Events = Arc<Mutex<Vec<&'static str>>>;

/// The dashboards in memory, whose SLO lookup is recorded and can take a while.
struct Ids {
    store: MemoryDashboards,
    events: Events,
    delay: u64,
}

#[async_trait]
impl DashboardStore for Ids {
    async fn begin(&self) -> Result<Box<dyn DashboardTx>, StoreError> {
        self.store.begin().await
    }

    async fn slo_ids(&self) -> Result<Option<BTreeSet<String>>, StoreError> {
        self.events.lock().unwrap().push("ids");
        if self.delay != 0 {
            tokio::time::sleep(Duration::from_secs(self.delay)).await;
        }
        Ok(Some(BTreeSet::from(["target".into()])))
    }
}

struct Feed {
    scope: ReadScope,
    events: Events,
    present: bool,
    lookup_seconds: u64,
    stall: bool,
}

impl Feed {
    fn new(place: &str, present: bool) -> Self {
        Self {
            scope: ReadScope::single(place),
            events: Events::default(),
            present,
            lookup_seconds: 0,
            stall: false,
        }
    }

    fn probe(self) -> (Arc<dyn PanelReader>, Events) {
        let events = self.events.clone();
        let telemetry = Telemetry::new(Arc::new(self));
        (telemetry.dashboard_reader("test"), events)
    }
}

#[async_trait]
impl TelemetryReader for Feed {
    fn scope(&self) -> &ReadScope {
        &self.scope
    }
    async fn service_arrivals(
        &self,
        _: DateTime<Utc>,
        _: DateTime<Utc>,
        _: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        panic!("unexpected arrivals")
    }
    async fn query_bound(&self, _: &Read) -> Result<Vec<Row>, QueryReadError> {
        Ok(Vec::new())
    }
    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        if !request.settings.starts_with(&lookup_settings()) {
            return Ok(Vec::new());
        }
        self.events.lock().unwrap().push("ask");
        if self.lookup_seconds != 0 {
            tokio::time::sleep(Duration::from_secs(self.lookup_seconds)).await;
        }
        self.events.lock().unwrap().push("answer");
        Ok(vec![Row::new(vec![(
            "found".into(),
            RowValue::Int(i128::from(self.present)),
        )])])
    }
    async fn query_summarized(
        &self,
        request: &ReadRequest,
    ) -> Result<(Vec<Row>, Option<ReadSummary>), QueryReadError> {
        self.events.lock().unwrap().push("data");
        if self.stall {
            assert!(request
                .settings
                .contains(&("max_execution_time".into(), SettingValue::Int(5))));
            return std::future::pending().await;
        }
        Ok((
            vec![Row::new(vec![("value".into(), RowValue::Int(4))])],
            None,
        ))
    }
}

fn service(probe: Arc<dyn PanelReader>, events: &Events, delay: u64) -> Dashboards {
    Dashboards::new(
        Arc::new(Ids {
            store: MemoryDashboards::new(),
            events: events.clone(),
            delay,
        }),
        DashboardsConfig::default(),
        probe,
    )
}

async fn save(
    db: &Dashboards,
    doc: &Value,
) -> Result<super::super::model::SaveResult, DashboardError> {
    let now = "2026-02-01T12:00:00Z".parse().unwrap();
    let names = InstallationNames {
        keys: &MemoryStore::new(),
        now,
    };
    let owner = dashboard_caller(&Caller::Admin {
        key_id: "local".into(),
    });
    let (result, row) = db
        .create(
            &names,
            &owner,
            SaveRequest {
                document: doc.to_string(),
                dry_run: true,
                ..Default::default()
            },
            now,
        )
        .await?;
    assert!(row.is_none());
    Ok(result)
}

#[test]
fn standard_fields_do_not_start_a_name_lookup() {
    run(async {
        let (probe, events) = Feed::new("site", false).probe();
        let db = service(probe, &events, 0);
        let saved = save(&db, &board("duration>0")).await.unwrap();
        assert!(saved.warnings.iter().all(|w| w.at != "/queries"));
        assert_eq!(*events.lock().unwrap(), ["ids", "data"]);
    });
}

#[test]
fn omitted_and_unused_queries_cannot_hide_a_missing_name() {
    run(async {
        let mut dropped = board("resource.route=$path");
        dropped["variables"] = json!([{"name":"path","field":"service.name"}]);
        let mut unused = board("duration>0");
        unused["queries"]["unused"] = board("resource.route='x'")["queries"]["jobs"].clone();
        for (doc, location) in [
            (dropped, "/queries/jobs/queries/0/filter"),
            (unused, "/queries/unused/queries/0/filter"),
        ] {
            let (probe, events) = Feed::new("site", false).probe();
            let db = service(probe, &events, 0);
            let Err(DashboardError::Invalid { errors, .. }) = save(&db, &doc).await else {
                panic!("expected a refusal before membership")
            };
            assert_eq!(paths(&errors), [location]);
            assert_eq!(*events.lock().unwrap(), ["ask", "answer"]);
        }
    });
}

#[test]
fn an_oversized_default_is_refused_before_any_name_is_looked_up() {
    run(async {
        let mut doc = board("resource.route='east'");
        doc["variables"] =
            json!([{"name":"site","field":"service.name","default":"a".repeat(10_000)}]);
        doc["queries"]["large"] = board("service.name=$site")["queries"]["jobs"].clone();
        let (probe, events) = Feed::new("site", false).probe();
        let db = service(probe, &events, 0);
        let Err(DashboardError::Invalid { errors, .. }) = save(&db, &doc).await else {
            panic!("expected the default's filter to be refused")
        };
        assert_eq!(paths(&errors), ["/queries/large/queries/0/filter"]);
        assert!(events.lock().unwrap().is_empty());
    });
}

#[test]
fn two_windows_share_the_same_unchecked_answer_without_an_extra_wait() {
    run(async {
        let mut doc = board("resource.route='east'");
        doc["panels"]["later"] = json!({"type":"stat","query":"jobs","time":{"range":"6h"}});
        doc["layout"] = json!([["jobs", "goal", "later"]]);
        let (probe, events) = Feed {
            lookup_seconds: 9,
            ..Feed::new("site", true)
        }
        .probe();
        let db = service(probe, &events, 0);
        let start = Instant::now();
        let saved = save(&db, &doc).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        assert_eq!(
            saved.warnings.iter().filter(|w| w.at == "/queries").count(),
            1
        );
        assert_eq!(*events.lock().unwrap(), ["ask", "ids", "data", "data"]);
    });
}

#[test]
fn independent_scopes_never_share_answers_and_a_miss_stops_before_ids() {
    run(async {
        let doc = board("resource.route='a' AND resource.route!='b'");
        let (left, a) = Feed::new("left", true).probe();
        let (right, b) = Feed::new("right", false).probe();
        let left = service(left, &a, 0);
        let right = service(right, &b, 0);
        let result = save(&left, &doc).await.unwrap();
        assert_eq!(
            result
                .panels
                .iter()
                .find(|p| p.panel_id == "jobs")
                .unwrap()
                .status,
            "has_data"
        );
        assert_eq!(*a.lock().unwrap(), ["ask", "answer", "ids", "data"]);
        let Err(DashboardError::Invalid { errors, .. }) = save(&right, &doc).await else {
            panic!("expected missing field")
        };
        assert!(errors
            .iter()
            .all(|e| e.at == "/queries/jobs/queries/0/filter"));
        assert!(!errors.is_empty());
        assert_eq!(*b.lock().unwrap(), ["ask", "answer"]);
        save(&left, &doc).await.unwrap();
        assert_eq!(a.lock().unwrap().iter().filter(|s| **s == "ask").count(), 1);
    });
}

#[test]
fn late_answer_is_kept_for_the_next_check_not_this_saves_panel() {
    run(async {
        let (probe, events) = Feed {
            lookup_seconds: 3,
            ..Feed::new("site", false)
        }
        .probe();
        let db = service(probe, &events, 2);
        let doc = board("resource.route='a'");
        let start = Instant::now();
        let saved = save(&db, &doc).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(4));
        assert_eq!(saved.warnings[0].at, "/queries");
        assert!(
            saved.warnings[0].problem.contains("resource.route")
                && saved.warnings[0].problem.contains("(pending)")
        );
        assert_eq!(*events.lock().unwrap(), ["ask", "ids", "answer", "data"]);
        assert!(matches!(
            save(&db, &doc).await,
            Err(DashboardError::Invalid { .. })
        ));
        assert_eq!(*events.lock().unwrap(), ["ask", "ids", "answer", "data"]);
    });
}

#[test]
fn two_seconds_for_the_dashboard_leave_only_the_remainder_for_reads() {
    run(async {
        let (probe, events) = Feed {
            lookup_seconds: 4,
            stall: true,
            ..Feed::new("site", true)
        }
        .probe();
        let db = service(probe, &events, 23);
        let mut doc = board("resource.route='a'");
        doc["queries"]["jobs"]["queries"][0]["groupBy"] = json!(["resource.zone"]);
        let start = Instant::now();
        let saved = save(&db, &doc).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        assert_eq!(
            saved
                .warnings
                .iter()
                .filter(|w| w.at == "/queries" && w.problem.contains("(pending)"))
                .count(),
            2
        );
        assert_eq!(
            saved
                .panels
                .iter()
                .find(|p| p.panel_id == "jobs")
                .unwrap()
                .status,
            "timed_out"
        );
        assert_eq!(
            *events.lock().unwrap(),
            ["ask", "ask", "ids", "answer", "answer", "data"]
        );
    });
}

#[test]
fn an_unchecked_name_keeps_its_signal_written_name_and_reason() {
    for (reason, label) in [
        (Reason::Busy, "busy"),
        (Reason::Pending, "pending"),
        (Reason::Timeout, "timeout"),
        (Reason::Memory, "memory"),
        (Reason::BytesRead, "bytes_read"),
        (Reason::Error, "error"),
    ] {
        let issue = warning(UncheckedName {
            signal: "logs",
            name: "resource.region".into(),
            reason,
        });
        assert_eq!(issue.at, "/queries");
        assert!(issue
            .problem
            .contains(&format!("logs name 'resource.region' exists ({label})")));
        assert!(issue.problem.contains("describe_telemetry"));
    }
}
