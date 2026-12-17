use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::to_bytes;
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use struct_api::auth::{Caller, Scope};
use struct_api::contract::Status;
use struct_api::dashboards::{
    probe::{PanelReader, ProbeRead},
    routes::{dashboard_caller, get_for, list_for},
    service::{ListRequest, SaveRequest},
    DashboardCaller, DashboardError, Dashboards, DashboardsConfig, InstallationNames,
    ADMIN_USER_ID,
};
use struct_api::server::contract_routes;
use struct_api::store::{
    dashboards::{MemoryDashboards, PRIVATE, TEAM},
    MemoryStore,
};
use struct_ql::limits::{BudgetLimit, DASHBOARD_READ_BUDGET, DASHBOARD_SERIES_BUCKETS};
use struct_ql::parse::{filter_variables, VariablePosition, MAX_DEPTH, MAX_TEXT};
use struct_ql::results::{QueryAnswer, QueryEnd, QueryOptions, QueryRun, QueryStep};
use struct_ql::scope::ReadScope;
use struct_ql::validate::{validate_condition, Document};
use struct_ql::{Json, ReadOutcome, SettingValue, TextParser, Timestamp};
use tokio::time::Instant;

fn run(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(test);
}

fn now() -> DateTime<Utc> {
    "2026-01-01T12:00:00Z".parse().unwrap()
}

fn admin() -> DashboardCaller {
    dashboard_caller(&Caller::Admin {
        key_id: "local".into(),
    })
}

fn key() -> DashboardCaller {
    dashboard_caller(&Caller::ApiKey {
        key_id: "automation".into(),
        scopes: vec![Scope::DashboardsRead, Scope::DashboardsWrite],
    })
}

fn board() -> Value {
    json!({
        "format":"struct.dashboard/v1", "title":"Queue", "time":{"range":"1h"}, "folder":"Jobs",
        "queries":{"size":{"kind":"query","result":"scalar","queries":[
            {"name":"n","signal":"traces","aggregation":"count()"}
        ]}},
        "panels":{"depth":{"type":"stat","query":"size"}}, "layout":[["depth"]]
    })
}

fn save(doc: &Value, version: i32) -> SaveRequest {
    SaveRequest {
        document: format!("{doc:#}\n"),
        expected_version: version,
        ..Default::default()
    }
}

struct Reader {
    scope: ReadScope,
    documents: Mutex<Vec<Json>>,
    stop: Option<BudgetLimit>,
}

#[async_trait]
impl PanelReader for Reader {
    fn scope(&self) -> &ReadScope {
        &self.scope
    }

    async fn read(
        &self,
        document: &Json,
        at: DateTime<Utc>,
        options: QueryOptions,
        deadline: Instant,
    ) -> ProbeRead {
        assert_eq!(at, now());
        assert!(deadline > Instant::now());
        assert_eq!(options.budget, Some(DASHBOARD_READ_BUDGET));
        assert_eq!(options.series_buckets, Some(DASHBOARD_SERIES_BUCKETS));
        assert!(!options.window_estimates);
        self.documents.lock().unwrap().push(document.clone());
        let parser = TextParser::shared();
        let validation = validate_condition(document, None, &*parser).unwrap();
        assert!(validation.ok, "{:?}", validation.errors);
        let Some(Document::Query(doc)) = validation.document else {
            panic!("expected query")
        };
        let time = Timestamp::from_unix_micros(at.timestamp_micros()).unwrap();
        let mut query = QueryRun::new(doc, time, self.scope.clone(), "example", options, parser);
        let mut step = query.start();
        let mut reads = 0;
        let mut outcome = loop {
            match step {
                QueryStep::NeedRead(request) => {
                    reads += 1;
                    assert!(request
                        .settings
                        .contains(&("max_rows_to_read".into(), SettingValue::Int(10_000_000))));
                    assert!(request
                        .settings
                        .contains(&("max_execution_time".into(), SettingValue::Int(10))));
                    step = query.resume(QueryAnswer::Read(ReadOutcome::Rows(vec![])));
                }
                QueryStep::Done(result) => break result,
                _ => panic!("unexpected query step"),
            }
        };
        assert!(reads > 0);
        assert!(matches!(outcome.end, QueryEnd::Result { .. }));
        if self.stop.is_some() {
            outcome.end = QueryEnd::Failed("budget reached".into());
        }
        ProbeRead {
            outcome,
            summary: None,
            stop: self.stop,
        }
    }
}

fn service(stop: Option<BudgetLimit>) -> (Dashboards, Arc<Reader>) {
    let reader = Arc::new(Reader {
        scope: ReadScope::single("example"),
        documents: Mutex::default(),
        stop,
    });
    let dashboards = Dashboards::new(
        Arc::new(MemoryDashboards::new()),
        DashboardsConfig::default(),
        reader.clone(),
    );
    (dashboards, reader)
}

#[test]
fn library_does_not_register_dashboard_routes() {
    let routes: Vec<_> = contract_routes()
        .into_iter()
        .filter(|(e, _)| e.group == "dashboards")
        .collect();
    assert_eq!(routes.len(), 15);
    for (endpoint, handler) in routes {
        assert_eq!(endpoint.status, Status::Later);
        assert!(handler.is_none());
        let refusal = struct_api::error::ApiError::not_built_yet(
            endpoint.method.as_str(),
            &endpoint.full_path(),
        );
        assert_eq!(refusal.status, 501);
        assert_eq!(refusal.body()["detail"]["code"], "not_built_yet");
    }
}

#[test]
fn retries_history_panel_edits_and_restore_keep_exact_versions() {
    run(async {
        let (db, _) = service(None);
        let keys = MemoryStore::new();
        let names = InstallationNames {
            keys: &keys,
            now: now(),
        };
        let owner = admin();
        let mut first = save(&board(), 0);
        first.idempotency_key = Some("create".into());
        let (created, row) = db
            .create(&names, &owner, first.clone(), now())
            .await
            .unwrap();
        let id = row.unwrap().id;
        let detail = created.dashboard.unwrap();
        assert_eq!(detail.document_text, first.document);
        assert_eq!(detail.dashboard.link, format!("/dashboards/{id}"));
        assert_eq!(detail.dashboard.visibility, PRIVATE);
        assert_eq!(detail.dashboard.owner.unwrap().name, "Administrator");
        assert_eq!(owner.user_id(), Some(ADMIN_USER_ID));
        let (retry, row) = db
            .create(&names, &owner, first.clone(), now())
            .await
            .unwrap();
        assert!(row.is_none() && !retry.changed);
        let mut edited = board();
        edited["title"] = json!("Workers");
        let mut write = save(&edited, 1);
        write.idempotency_key = Some("edit".into());
        let (saved, _) = db
            .update(&names, &owner, &id, write.clone(), now())
            .await
            .unwrap();
        assert_eq!(saved.dashboard.unwrap().version.version, 2);
        assert!(
            !db.update(&names, &owner, &id, write, now())
                .await
                .unwrap()
                .0
                .changed
        );
        assert!(matches!(
            db.update(&names, &owner, &id, save(&board(), 1), now())
                .await,
            Err(DashboardError::Conflict(_))
        ));
        let panel = Json::parse(r#"{"type":"stat","title":"Backlog","query":"size"}"#).unwrap();
        let (updated, _) = db
            .update_panel(&names, &owner, &id, "depth", panel, 2, None, false, now())
            .await
            .unwrap();
        assert_eq!(updated.dashboard.unwrap().version.version, 3);
        let diff = db.diff(&owner, &id, 1, None).await.unwrap();
        assert_eq!((diff.from_version, diff.to_version), (Some(1), Some(3)));
        assert!(diff.changes.iter().any(|c| c.path == "/title"));
        let (restored, _) = db
            .restore_version(&names, &owner, &id, 1, 3, None, now())
            .await
            .unwrap();
        let latest = restored.dashboard.unwrap();
        assert_eq!(latest.document_text, first.document);
        assert_eq!(latest.version.restored_from_version, Some(1));
        assert_eq!(
            db.get(&names, &owner, "queue", Some(2))
                .await
                .unwrap()
                .document_text,
            save(&edited, 1).document
        );
        let page = db.versions(&names, &owner, &id, None, 2).await.unwrap();
        assert_eq!(
            page.versions.iter().map(|v| v.version).collect::<Vec<_>>(),
            [4, 3]
        );
        assert_eq!(page.next_before, Some(3));
    });
}

#[test]
fn visibility_home_and_deletion_follow_the_reader() {
    run(async {
        let (db, _) = service(None);
        let keys = MemoryStore::new();
        let names = InstallationNames {
            keys: &keys,
            now: now(),
        };
        let (owner, machine) = (admin(), key());
        assert!(machine.user_id().is_none());
        let mut request = save(&board(), 0);
        request.visibility = Some(PRIVATE.into());
        assert!(matches!(
            db.create(&names, &machine, request.clone(), now()).await,
            Err(DashboardError::Forbidden(_))
        ));
        let (_, row) = db.create(&names, &owner, request, now()).await.unwrap();
        let row = row.unwrap();
        let id = &row.id;
        assert!(matches!(
            db.get(&names, &machine, id, None).await,
            Err(DashboardError::NotFound)
        ));
        assert!(db.folders(&machine).await.unwrap().folders.is_empty());
        assert!(matches!(
            db.set_home(&names, &owner, Some(id), now()).await,
            Err(DashboardError::Private(_))
        ));
        db.set_visibility(&names, &owner, id, TEAM, 1, row.updated_at, now())
            .await
            .unwrap();
        assert!(matches!(
            db.set_visibility(&names, &owner, id, PRIVATE, 1, row.updated_at, now())
                .await,
            Err(DashboardError::Conflict(_))
        ));
        assert_eq!(db.home(&names).await.unwrap().source, "automatic");
        assert_eq!(
            db.set_home(&names, &owner, Some("queue"), now())
                .await
                .unwrap()
                .0
                .source,
            "chosen"
        );
        assert_eq!(db.folders(&owner).await.unwrap().folders[0].name, "Jobs");
        let shown = get_for(&db, &machine, &names, "queue", None).await.unwrap();
        assert_eq!(shown.status(), 200);
        assert_eq!(shown.headers()["cache-control"], "private, no-store");
        let listed = list_for(&db, &machine, &names, Some("folder=Jobs"), now())
            .await
            .unwrap();
        let bytes = to_bytes(listed.into_body(), 65536).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["dashboards"][0]["id"],
            *id
        );
        assert!(matches!(
            db.delete(&names, &machine, id, 1, now()).await,
            Err(DashboardError::Forbidden(_))
        ));
        db.delete(&names, &owner, id, 1, now()).await.unwrap();
        assert!(db.home(&names).await.unwrap().dashboard.is_none());
        let deleted = ListRequest {
            limit: 10,
            deleted: true,
            ..Default::default()
        };
        assert!(db
            .list(&names, &machine, deleted.clone(), now())
            .await
            .unwrap()
            .dashboards
            .is_empty());
        assert_eq!(
            db.list(&names, &owner, deleted, now())
                .await
                .unwrap()
                .dashboards
                .len(),
            1
        );
        assert!(matches!(
            db.restore(&names, &owner, id, now() + Duration::days(31))
                .await,
            Err(DashboardError::NotFound)
        ));
        db.restore(&names, &owner, id, now()).await.unwrap();
        assert_eq!(db.home(&names).await.unwrap().source, "chosen");
    });
}

fn filtered(filter: &str, default: &str) -> Value {
    let mut doc = board();
    doc["variables"] = json!([{"name":"pick","field":"service.name","default":default}]);
    doc["queries"]["size"]["queries"][0]["filter"] = json!(filter);
    doc
}

fn adjacent_defaults(length: usize, picker: &str) -> Value {
    let mut doc = board();
    doc["queries"]["size"]["queries"][0]["filter"] =
        json!("(service.name=$y)a=$x(resource.fast='ok')");
    doc["variables"] = json!([
        {"name":"x","field":picker,"default":"all"},
        {"name":"y","field":"service.name","default":"a".repeat(length)}
    ]);
    doc
}

#[test]
fn default_overflow_refuses_before_a_probe_write_or_retry() {
    run(async {
        let (db, reader) = service(None);
        let names = InstallationNames {
            keys: &MemoryStore::new(),
            now: now(),
        };
        let owner = admin();
        let issue = |error| {
            let DashboardError::Invalid { errors, warnings } = error else {
                panic!("expected a static filter refusal")
            };
            assert!(warnings.is_empty());
            assert_eq!(errors.len(), 1);
            assert_eq!(errors[0].at, "/queries/size/queries/0/filter");
            errors.into_iter().next().unwrap().problem
        };
        let invalid = adjacent_defaults(9_953, "service.name");
        for dry_run in [true, false] {
            let mut request = save(&invalid, 0);
            request.dry_run = dry_run;
            let problem = issue(db.create(&names, &owner, request, now()).await.unwrap_err());
            assert_eq!(problem, "Query 'size' filter exceeds the 10000-character StructQL limit after variable expansion. Shorten the filter or reduce variable defaults.");
        }
        let huge = adjacent_defaults(10_000, "service.name");
        let problem = issue(
            db.create(&names, &owner, save(&huge, 0), now())
                .await
                .unwrap_err(),
        );
        assert!(problem.contains("after expanding variable '$y'"));
        assert!(reader.documents.lock().unwrap().is_empty());
        assert!(db.folders(&owner).await.unwrap().folders.is_empty());

        let mut valid = save(&adjacent_defaults(9_952, "service.name"), 0);
        valid.idempotency_key = Some("first".into());
        let (created, row) = db.create(&names, &owner, valid, now()).await.unwrap();
        let id = row.unwrap().id;
        let mut retry = save(&invalid, 1);
        retry.idempotency_key = Some("first".into());
        issue(
            db.create(&names, &owner, retry.clone(), now())
                .await
                .unwrap_err(),
        );
        issue(
            db.update(&names, &owner, &id, retry, now())
                .await
                .unwrap_err(),
        );
        assert_eq!(
            db.get(&names, &owner, &id, None).await.unwrap(),
            created.dashboard.unwrap()
        );
        assert_eq!(reader.documents.lock().unwrap().len(), 1);
    });
}

#[test]
fn the_save_probe_keeps_the_first_filter_only_if_the_second_expansion_overflows() {
    run(async {
        let (db, reader) = service(None);
        let names = InstallationNames {
            keys: &MemoryStore::new(),
            now: now(),
        };
        for (n, gap) in [(9_958, " AND "), (9_959, "a=0"), (9_960, "a=0")] {
            let mut request = save(&adjacent_defaults(n, "duration"), 0);
            request.dry_run = true;
            let (preview, row) = db.create(&names, &admin(), request, now()).await.unwrap();
            assert!(preview.dry_run && row.is_none());
            let sent = reader.documents.lock().unwrap().pop().unwrap();
            let sub = &sent.get("queries").unwrap().as_array().unwrap()[0];
            let expected = format!(
                "(service.name='{}'){gap}(resource.fast='ok')",
                "a".repeat(n)
            );
            assert_eq!(
                sub.get("filter").and_then(Json::as_str),
                Some(expected.as_str())
            );
        }
    });
}

#[test]
fn shared_filter_grammar_binds_defaults_and_preserves_surviving_text() {
    run(async {
        let (db, reader) = service(None);
        let keys = MemoryStore::new();
        let names = InstallationNames {
            keys: &keys,
            now: now(),
        };
        for (input, default, want) in [
            (
                "name='雪🌱' AND service.name=$pick",
                "jobs",
                Some("name='雪🌱' AND service.name='jobs'"),
            ),
            (
                "name='雪🌱' OR(service.name=$pick) AND duration>1",
                "all",
                Some("name='雪🌱' OR duration>1"),
            ),
            (
                "NOT ( name='abc'  or service.name=$pick OR name='xyz' )  and duration>1",
                "all",
                Some("NOT ( name='abc' OR name='xyz' )  and duration>1"),
            ),
            ("NOT (service.name=$pick)", "all", None),
        ] {
            let vars = filter_variables(input).unwrap();
            assert_eq!(vars.len(), 1);
            assert_eq!(vars[0].start, input.chars().position(|c| c == '$').unwrap());
            let mut doc = filtered(input, default);
            doc["panels"]["again"] = doc["panels"]["depth"].clone();
            doc["layout"] = json!([["depth", "again"]]);
            let mut request = save(&doc, 0);
            request.dry_run = true;
            let (result, row) = db.create(&names, &admin(), request, now()).await.unwrap();
            assert!(
                row.is_none() && result.dashboard.is_none() && result.dry_run && result.changed
            );
            assert_eq!(result.panels.len(), 2);
            let mut docs = reader.documents.lock().unwrap();
            assert_eq!(docs.len(), 1);
            let sent = docs.pop().unwrap();
            let sub = &sent.get("queries").unwrap().as_array().unwrap()[0];
            assert_eq!(sub.get("filter").and_then(Json::as_str), want);
        }
        assert!(db.folders(&admin()).await.unwrap().folders.is_empty());
    });
}

#[test]
fn rejected_filters_do_not_reach_the_reader_or_store() {
    run(async {
        let (db, reader) = service(None);
        let keys = MemoryStore::new();
        let names = InstallationNames {
            keys: &keys,
            now: now(),
        };
        for (input, position) in [
            ("service.name!=$pick", VariablePosition::Unsupported),
            ("service.name=$pick AND", VariablePosition::Unparsed),
        ] {
            assert_eq!(filter_variables(input).unwrap()[0].position, position);
            let result = db
                .create(&names, &admin(), save(&filtered(input, "jobs"), 0), now())
                .await;
            let Err(DashboardError::Invalid { errors, .. }) = result else {
                panic!("invalid filter accepted")
            };
            assert!(
                errors.iter().any(|issue| issue.at.ends_with("/filter")),
                "{errors:?}"
            );
        }
        assert!(reader.documents.lock().unwrap().is_empty());
        assert!(db.folders(&admin()).await.unwrap().folders.is_empty());
    });
}

#[test]
fn unknown_variables_and_parser_limits_fail_before_reads() {
    run(async {
        let (db, reader) = service(None);
        let keys = MemoryStore::new();
        let names = InstallationNames {
            keys: &keys,
            now: now(),
        };
        let deep = format!(
            "{}service.name=$pick{}",
            "(".repeat(MAX_DEPTH + 1),
            ")".repeat(MAX_DEPTH + 1)
        );
        let long = format!("service.name=$pick AND name='{}'", "雪".repeat(MAX_TEXT));
        for (input, message) in [
            ("service.name=$unknown", "undefined variable"),
            ("service.name=$pick AND", "syntax"),
            (
                "s)ervice.name=$pick",
                "filter variables could not be checked",
            ),
            (&deep, "nested parentheses"),
            (&long, "characters long"),
        ] {
            for default in ["jobs", "all"] {
                let result = db
                    .create(&names, &admin(), save(&filtered(input, default), 0), now())
                    .await;
                let Err(DashboardError::Invalid { errors, .. }) = result else {
                    panic!("expected refusal: {message} ({default})")
                };
                assert!(
                    errors.iter().any(|issue| issue.at.ends_with("/filter")
                        && issue.problem.to_lowercase().contains(message)),
                    "{message}: {errors:?}"
                );
                assert!(reader.documents.lock().unwrap().is_empty());
            }
        }
        assert!(db.folders(&admin()).await.unwrap().folders.is_empty());
    });
}

#[test]
fn an_omitted_sibling_cannot_hide_invalid_syntax() {
    run(async {
        let (db, reader) = service(None);
        let keys = MemoryStore::new();
        let names = InstallationNames {
            keys: &keys,
            now: now(),
        };
        for index in [0, 1] {
            let mut doc = filtered("service.name=$pick AND", "jobs");
            doc["variables"].as_array_mut().unwrap().push(json!({
                "name":"other", "field":"service.name"
            }));
            let parts = doc["queries"]["size"]["queries"].as_array_mut().unwrap();
            parts.insert(1 - index, json!({
                "name":"m", "signal":"traces", "aggregation":"count()", "filter":"service.name=$other"
            }));
            doc["queries"]["size"]["output"] = json!("n");
            let result = db.create(&names, &admin(), save(&doc, 0), now()).await;
            let Err(DashboardError::Invalid { errors, .. }) = result else {
                panic!("accepted malformed subquery at {index}")
            };
            assert!(
                errors.iter().any(|issue| issue.at
                    == format!("/queries/size/queries/{index}/filter")
                    && issue.problem.contains("syntax error at position")),
                "{errors:?}"
            );
            assert!(reader.documents.lock().unwrap().is_empty());
        }
        assert!(db.folders(&admin()).await.unwrap().folders.is_empty());
    });
}

#[test]
fn an_omitted_predicate_does_not_skip_validation_of_literal_filters() {
    run(async {
        let (db, reader) = service(None);
        let keys = MemoryStore::new();
        let names = InstallationNames {
            keys: &keys,
            now: now(),
        };
        let literal = "service.name = 'checkout'";
        for index in [0, 1] {
            let mut doc = board();
            doc["variables"] = json!([{"name":"other","field":"service.name"}]);
            let query = &mut doc["queries"]["size"];
            query["output"] = json!("n");
            let parts = query["queries"].as_array_mut().unwrap();
            parts[0]["filter"] = json!(format!("{literal} AND"));
            parts.insert(1 - index, json!({
                "name":"m","signal":"traces","aggregation":"count()","filter":"service.name=$other"
            }));
            for default in [None, Some(Value::Null), Some(json!("all"))] {
                let null_default = default == Some(Value::Null);
                if let Some(value) = default {
                    doc["variables"][0]["default"] = value;
                }
                let result = db.create(&names, &admin(), save(&doc, 0), now()).await;
                let Err(DashboardError::Invalid { errors, .. }) = result else {
                    panic!("accepted invalid literal at {index}")
                };
                if null_default {
                    assert_eq!(errors[0].at, "/variables/0/default");
                } else {
                    assert!(
                        errors.iter().any(|issue| issue.at
                            == format!("/queries/size/queries/{index}/filter")
                            && issue.problem.contains("syntax error at position")),
                        "{errors:?}"
                    );
                }
                assert!(reader.documents.lock().unwrap().is_empty());
                assert!(db.folders(&admin()).await.unwrap().folders.is_empty());
            }
            doc["variables"][0]
                .as_object_mut()
                .unwrap()
                .remove("default");
            doc["queries"]["size"]["queries"][index]["filter"] = json!(literal);
            let mut preview = save(&doc, 0);
            preview.dry_run = true;
            let (result, row) = db.create(&names, &admin(), preview, now()).await.unwrap();
            assert!(row.is_none() && result.dry_run && result.dashboard.is_none());
            let mut docs = reader.documents.lock().unwrap();
            assert_eq!(docs.len(), 1);
            let sent = docs.pop().unwrap();
            let bound = sent.get("queries").unwrap().as_array().unwrap();
            assert_eq!(
                bound[index].get("filter").and_then(Json::as_str),
                Some(literal)
            );
            assert!(bound[1 - index].get("filter").is_none());
        }
        assert!(db.folders(&admin()).await.unwrap().folders.is_empty());
    });
}

#[test]
fn an_unmarked_query_keeps_its_ordinary_limits() {
    use struct_api::store::telemetry::{answer_document, MemoryTelemetry, Telemetry};
    use struct_api::time::FixedClock;
    run(async {
        let mut query = board()["queries"]["size"].clone();
        query["range"] = json!({"last":"1h"});
        let input = Json::parse(&query.to_string()).unwrap();
        let memory = Arc::new(MemoryTelemetry::default());
        let telemetry = Telemetry::new(memory.clone());
        let _ = answer_document(
            &telemetry,
            Arc::new(FixedClock::new(now())),
            "example",
            input,
        )
        .await;
        let reads = memory.asked();
        assert!(
            reads
                .iter()
                .any(|(_, _, settings)| settings
                    .contains(&("max_execution_time".into(), "30".into())))
        );
        assert!(reads
            .iter()
            .all(|(_, _, settings)| !settings
                .contains(&("max_rows_to_read".into(), "10000000".into()))));
    });
}

#[test]
fn row_stop_refuses_a_save_but_a_time_stop_warns() {
    run(async {
        let keys = MemoryStore::new();
        let names = InstallationNames {
            keys: &keys,
            now: now(),
        };
        let (db, _) = service(Some(BudgetLimit::Rows));
        assert!(matches!(
            db.create(&names, &admin(), save(&board(), 0), now()).await,
            Err(DashboardError::Invalid { .. })
        ));
        assert!(db.folders(&admin()).await.unwrap().folders.is_empty());
        let (db, _) = service(Some(BudgetLimit::Time));
        let (saved, _) = db
            .create(&names, &admin(), save(&board(), 0), now())
            .await
            .unwrap();
        assert!(saved.changed && !saved.warnings.is_empty());
        assert_eq!(saved.panels[0].status, "timed_out");
    });
}
