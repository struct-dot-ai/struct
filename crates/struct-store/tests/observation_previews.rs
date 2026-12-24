//! Observation previews against PostgreSQL itself, through the API's Observation services. Every
//! test is `#[ignore]`d: it needs `STRUCT_STORE_TEST_ADMIN_URL` and reads `STRUCT_STORE_TEST_URL`,
//! as `tests/postgres.rs` does (README.md, "Tests that need PostgreSQL"), and the `api` feature.
//! Each test makes a database of its own and drops it when it passes.

#![cfg(feature = "api")]

#[path = "common/postgres.rs"]
mod postgres;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use struct_api::observations::encoding::metric_encodings;
use struct_api::observations::model::ObservationActor;
use struct_api::observations::preview::PreviewAttemptHook;
use struct_api::observations::publication::Publisher;
use struct_api::observations::request::create_draft;
use struct_api::observations::service::read_configuration;
use struct_api::observations::{Failure, ObservationStore, Observations, ObservationsConfig};
use struct_api::store::telemetry::{MemoryTelemetry, Telemetry};
use struct_api::time::SystemClock;
use struct_store::{migrate, MigrateOptions, PgObservations, Schema};

use postgres::TestDb;

const DOCUMENT: &str = r#"{"version": "0.1.0", "runtime": "python", "observations": [
  {"id": "job.done", "description": "When a job finishes", "versions": [{"definition": {
    "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
    "capture": {"status": {"read": "result", "type": "int"}},
    "emit": {"event": {"name": "job.done", "attributes": {"job.status": {"field": "status"}}},
             "metrics": [{"type": "counter", "name": "jobs.finished", "unit": "{job}", "value": 1}]}}}]}]}"#;

fn admin() -> Publisher {
    Publisher {
        actor: ObservationActor::key("admin"),
        key_id: "admin".into(),
        api_key: false,
        restriction: None,
    }
}

async fn services(db: &TestDb) -> (Arc<Observations>, Arc<PgObservations>) {
    let pool = db.runner_pool(8).await;
    let schema = Schema::new("struct").unwrap();
    migrate(&pool, &schema, &MigrateOptions::default())
        .await
        .unwrap();
    let store = Arc::new(PgObservations::new(pool, schema).with_keys_here(false));
    let observations = Arc::new(Observations::new(
        store.clone(),
        ObservationsConfig {
            build_in_background: false,
            ..ObservationsConfig::default()
        },
    ));
    (observations, store)
}

fn draft_request(service: &str) -> struct_api::observations::request::CreateDraftRequest {
    create_draft(Some(&json!({
        "serviceName": service, "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 0, "document": DOCUMENT,
        "operations": [{"kind": "addObservation", "observationId": "job.done"}],
    })))
    .unwrap()
}

fn code(failure: Failure) -> String {
    match failure {
        Failure::Observation(error) => error.code,
        Failure::Api(error) => format!("{error:?}"),
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn scope_reads_can_include_archived_rows_without_a_write_action() {
    let db = TestDb::create("obs_archive_reads").await;
    let (observations, store) = services(&db).await;
    let mut tx = store.begin().await.unwrap();
    tx.get_or_create_scope("checkout", "production", "hidden", "scope-hidden")
        .await
        .unwrap();
    tx.get_or_create_scope("payments", "production", "shown", "scope-shown")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("UPDATE struct.observation_scopes SET archived_at = now(), archive_version = 1 WHERE id = 'hidden'")
        .execute(&db.admin)
        .await
        .unwrap();

    let visible = observations.list_scopes(false).await.unwrap().scopes;
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].id, "shown");
    let all = observations.list_scopes(true).await.unwrap().scopes;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, "hidden");
    assert!(all[0].archived_at.is_some());
    let direct = observations.get_scope("hidden").await.unwrap();
    assert_eq!(direct.archive_version, 1);
    assert_eq!(direct.incarnation, "scope-hidden");

    let mut tx = store.begin().await.unwrap();
    let runtime = tx
        .runtime_snapshot("checkout", "production")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(runtime.scope.id, direct.id);
    assert_eq!(runtime.scope.incarnation, direct.incarnation);
    assert!(runtime.artifact.is_none());
    tx.commit().await.unwrap();

    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_preview_starts_lists_stops_and_reads_back() {
    let db = TestDb::create("obs_previews").await;
    let (observations, store) = services(&db).await;
    let actor = ObservationActor::key("admin");
    let draft = observations
        .create_draft(&actor, &draft_request("checkout"))
        .await
        .unwrap();

    let started = observations
        .start_preview(&admin(), &draft.id, 120, chrono::Utc::now())
        .await
        .unwrap();
    let preview_id = format!("preview-{}-1", draft.id);
    assert_eq!(started.preview_id, preview_id);
    assert_eq!(started.observations.len(), 1);
    assert_eq!(
        started.observations[0].preview_observation_id,
        format!("observation_preview.{}.1.job.done", draft.id)
    );
    assert_eq!(
        started.observations[0].outputs,
        vec!["/emit/event", "/emit/metrics/0"]
    );
    let published_at = started.publication.published_at;
    assert_eq!(
        started.expires_at - published_at,
        chrono::Duration::seconds(120)
    );
    // The overlay is a preview's, and the copy's draft names the reserved IDs.
    let (overlay, stored_preview): (String, Option<String>) =
        sqlx::query_as("SELECT overlay_id, preview_id FROM struct.observation_overlays")
            .fetch_one(&db.admin)
            .await
            .unwrap();
    assert_eq!(
        (overlay.as_str(), stored_preview.as_deref()),
        (preview_id.as_str(), Some(preview_id.as_str()))
    );
    let (operations,): (Value,) = sqlx::query_as(
        "SELECT d.operations FROM struct.observation_drafts d \
         JOIN struct.observation_publications p ON p.draft_id = d.id WHERE d.target_overlay_id = $1",
    )
    .bind(&preview_id)
    .fetch_one(&db.admin)
    .await
    .unwrap();
    assert_eq!(
        operations[0]["observationId"],
        json!(format!("observation_preview.{}.1.job.done", draft.id))
    );

    // A second start is refused while the first counts.
    let again = observations
        .start_preview(&admin(), &draft.id, 120, chrono::Utc::now())
        .await
        .unwrap_err();
    assert_eq!(code(again), "preview_active");

    // Listed, with who started it and when.
    let now = chrono::Utc::now();
    let listed = observations
        .list_previews(None, false, 100, now)
        .await
        .unwrap();
    assert_eq!(listed.previews.len(), 1);
    assert!(!listed.truncated);
    let summary = &listed.previews[0];
    assert_eq!(summary.state, "active");
    assert_eq!(summary.published_at, Some(published_at));
    assert_eq!(summary.started_by.as_ref(), Some(&actor));
    let other_scope = observations
        .list_previews(Some("not-a-scope"), true, 100, now)
        .await
        .unwrap();
    assert!(other_scope.previews.is_empty());

    // The store's preview reads.
    {
        let mut tx = store.begin().await.unwrap();
        let scope_id = &started.scope_id;
        assert_eq!(
            tx.overlay_published_at(scope_id, &preview_id)
                .await
                .unwrap(),
            Some(published_at)
        );
        let definitions = tx
            .overlay_definition_ids(scope_id, &preview_id)
            .await
            .unwrap();
        // The counting copy and the call counter beside it.
        assert_eq!(definitions.len(), 2);
        assert!(
            !definitions.contains(&draft.definitions[0].definition_id),
            "the copy is its own definition"
        );
        assert_eq!(
            tx.preview_attempts(scope_id, &format!("preview-{}-", draft.id))
                .await
                .unwrap()
                .len(),
            1
        );
        // A prefix's `_` and `%` are not patterns.
        assert!(tx
            .preview_attempts(scope_id, "preview-%")
            .await
            .unwrap()
            .is_empty());
        tx.commit().await.unwrap();
    }

    // Stopped early: an endOverlay publication; stopping again changes nothing.
    let clock = SystemClock;
    let stopped = observations
        .stop_preview(&admin(), &preview_id, &clock)
        .await
        .unwrap();
    assert_eq!(stopped.summary.state, "ended");
    assert_eq!(stopped.publication.as_ref().unwrap().target_revision, 2);
    assert!(stopped.summary.ended_at.is_some());
    let again = observations
        .stop_preview(&admin(), &preview_id, &clock)
        .await
        .unwrap();
    assert!(again.publication.is_none());
    assert_eq!(again.summary.ended_at, stopped.summary.ended_at);
    let reservations: (i64,) =
        sqlx::query_as("SELECT count(*) FROM struct.observation_overlay_reservations")
            .fetch_one(&db.admin)
            .await
            .unwrap();
    assert_eq!(
        reservations.0, 0,
        "the stop released the copy's reservations"
    );
    let now = chrono::Utc::now();
    assert!(observations
        .list_previews(None, false, 100, now)
        .await
        .unwrap()
        .previews
        .is_empty());
    let ended = observations
        .list_previews(None, true, 100, now)
        .await
        .unwrap();
    assert_eq!(ended.previews[0].state, "ended");

    // The next attempt is the second.
    let second = observations
        .start_preview(&admin(), &draft.id, 60, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(second.preview_id, format!("preview-{}-2", draft.id));
    let both = observations
        .list_previews(None, true, 1, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(both.previews.len(), 1);
    assert!(both.truncated);
    assert_eq!(
        both.previews[0].preview_id, preview_id,
        "the latest deadline first"
    );

    // Its status finds it; ClickHouse answers nothing here, so its counts can't be read.
    let telemetry = Telemetry::new(Arc::new(MemoryTelemetry::default()));
    let status = observations
        .preview_status(Some(&telemetry), &second.preview_id, &clock)
        .await
        .unwrap_err();
    assert_eq!(code(status), "telemetry_unavailable");
    let missing = observations
        .preview_status(Some(&telemetry), &format!("preview-{}-3", draft.id), &clock)
        .await
        .unwrap_err();
    assert_eq!(code(missing), "preview_not_found");
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn starts_racing_for_one_draft_start_one_preview() {
    let db = TestDb::create("obs_preview_race").await;
    let (observations, _store) = services(&db).await;
    let draft = observations
        .create_draft(&ObservationActor::key("admin"), &draft_request("checkout"))
        .await
        .unwrap();
    let outcomes = futures_util::future::join_all((0..4).map(|_| {
        let observations = observations.clone();
        let id = draft.id.clone();
        async move {
            observations
                .start_preview(&admin(), &id, 300, chrono::Utc::now())
                .await
        }
    }))
    .await;
    let started: Vec<_> = outcomes.iter().filter(|o| o.is_ok()).collect();
    assert_eq!(started.len(), 1, "{outcomes:?}");
    for outcome in outcomes {
        if let Err(failure) = outcome {
            let code = code(failure);
            assert!(
                code == "preview_active"
                    || code == "publication_busy"
                    || code == "sil_compiler_busy",
                "{code}"
            );
        }
    }
    let overlays: (i64,) = sqlx::query_as("SELECT count(*) FROM struct.observation_overlays")
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(overlays.0, 1);
    db.finish().await;
}

// ── Publications racing a start, and capacity ──

/// The store in a migrated database, and services over it: one that pauses before each attempt
/// to publish a preview, when given `hook`.
async fn store(db: &TestDb) -> Arc<PgObservations> {
    let pool = db.runner_pool(8).await;
    let schema = Schema::new("struct").unwrap();
    migrate(&pool, &schema, &MigrateOptions::default())
        .await
        .unwrap();
    Arc::new(PgObservations::new(pool, schema).with_keys_here(false))
}

fn over(store: &Arc<PgObservations>, hook: Option<PreviewAttemptHook>) -> Observations {
    let observations = Observations::new(
        store.clone(),
        ObservationsConfig {
            build_in_background: false,
            ..ObservationsConfig::default()
        },
    );
    match hook {
        Some(hook) => observations.with_preview_attempt_hook(hook),
        None => observations,
    }
}

fn document(observations: Vec<Value>) -> String {
    json!({"version": "0.1.0", "runtime": "python", "observations": observations}).to_string()
}

fn observation(id: &str, emit: Value) -> Value {
    json!({"id": id, "description": "An Observation of a preview test", "versions": [{"definition": {
        "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
        "capture": {"status": {"read": "result", "type": "int"}}, "emit": emit}}]})
}

fn counter(name: &str) -> Value {
    json!({"type": "counter", "name": name, "unit": "1", "value": 1})
}

async fn baseline_revision(observations: &Observations, service: &str) -> i64 {
    observations
        .list_scopes(false)
        .await
        .unwrap()
        .scopes
        .iter()
        .find(|scope| scope.service_name == service)
        .map_or(0, |scope| scope.baseline_revision)
}

/// Create and publish a baseline draft adding `added` to `service`.
async fn add_and_publish(observations: &Observations, service: &str, added: Vec<Value>) {
    let ids: Vec<Value> = added
        .iter()
        .map(|o| json!({"kind": "addObservation", "observationId": o["id"]}))
        .collect();
    let expected = baseline_revision(observations, service).await;
    let request = create_draft(Some(&json!({
        "serviceName": service, "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": expected, "document": document(added), "operations": ids,
    })))
    .unwrap();
    let draft = observations
        .create_draft(&ObservationActor::key("admin"), &request)
        .await
        .unwrap();
    observations.publish(&admin(), &draft.id).await.unwrap();
}

/// Observations whose metric outputs take `slots` distinct encodings together, eight to one.
fn metric_observations(slots: usize) -> Vec<Value> {
    (0..slots.div_ceil(8))
        .map(|index| {
            let metrics: Vec<Value> = (index * 8..((index + 1) * 8).min(slots))
                .map(|n| counter(&format!("fill.m{n}")))
                .collect();
            observation(&format!("fill.o{index}"), json!({ "metrics": metrics }))
        })
        .collect()
}

/// A draft adding one Observation with an event and a counter: a two-counter preview.
async fn two_output_draft(observations: &Observations, service: &str, id: &str) -> String {
    let request = create_draft(Some(&json!({
        "serviceName": service, "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 1,
        "document": document(vec![observation(id, json!({"event": {"name": format!("{id}.done")},
                                                          "metrics": [counter(&format!("{id}.count"))]}))]),
        "operations": [{"kind": "addObservation", "observationId": id}],
    })))
    .unwrap();
    observations
        .create_draft(&ObservationActor::key("admin"), &request)
        .await
        .unwrap()
        .id
}

async fn count(db: &TestDb, sql: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(&db.admin)
        .await
        .unwrap()
}

/// What the store keeps of previews: their overlays, the publications of counting drafts, their
/// build work, and history that names a preview.
async fn preview_writes(db: &TestDb) -> [i64; 4] {
    [
        count(db, "SELECT count(*) FROM struct.observation_overlays WHERE overlay_id LIKE 'preview-%'").await,
        count(
            db,
            "SELECT count(*) FROM struct.observation_publications p \
             JOIN struct.observation_drafts d ON d.id = p.draft_id WHERE d.target_overlay_id LIKE 'preview-%'",
        )
        .await,
        count(
            db,
            "SELECT count(*) FROM struct.observation_outbox o \
             JOIN struct.observation_publications p ON p.id = o.publication_id \
             JOIN struct.observation_drafts d ON d.id = p.draft_id WHERE d.target_overlay_id LIKE 'preview-%'",
        )
        .await,
        count(
            db,
            "SELECT count(*) FROM struct.observation_history_records WHERE record::text LIKE '%preview-%'",
        )
        .await,
    ]
}

/// A pause before each publication try that counts it and, while `racing`, publishes a new
/// metric definition into `checkout` through `side`.
fn racing_hook(
    side: Arc<Observations>,
    tries: Arc<AtomicUsize>,
    racing: Arc<AtomicUsize>,
) -> PreviewAttemptHook {
    // Each racing publication adds an Observation of its own, whatever the tries counted.
    let published = Arc::new(AtomicUsize::new(0));
    Arc::new(move |_| {
        let (side, tries, racing, published) = (
            side.clone(),
            tries.clone(),
            racing.clone(),
            published.clone(),
        );
        Box::pin(async move {
            let n = tries.fetch_add(1, Ordering::SeqCst) + 1;
            if racing.load(Ordering::SeqCst) >= n {
                let n = published.fetch_add(1, Ordering::SeqCst) + 1;
                let id = format!("racing.o{n}");
                add_and_publish(
                    &side,
                    "checkout",
                    vec![observation(
                        &id,
                        json!({"metrics": [counter(&format!("racing.m{n}"))]}),
                    )],
                )
                .await;
            }
        })
    })
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_start_prepares_what_a_racing_publication_adds_and_gives_up_after_three() {
    let db = TestDb::create("obs_preview_retry").await;
    let store = store(&db).await;
    let side = Arc::new(over(&store, None));
    add_and_publish(
        &side,
        "checkout",
        vec![observation("base", json!({"metrics": [counter("base.m")]}))],
    )
    .await;

    // One racing publication: prepared outside the lock, then exactly one preview publication.
    let (tries, racing) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(1)));
    let main = over(
        &store,
        Some(racing_hook(side.clone(), tries.clone(), racing.clone())),
    );
    let first = two_output_draft(&side, "checkout", "first.two").await;
    let started = main
        .start_preview(&admin(), &first, 300, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    assert_eq!(started.publication.publication_revision, 3);
    assert_eq!(preview_writes(&db).await[..2], [1, 1]);

    // A publication racing every try: refused, and nothing of the preview is kept.
    let before = preview_writes(&db).await;
    tries.store(0, Ordering::SeqCst);
    racing.store(3, Ordering::SeqCst);
    let second = two_output_draft(&side, "checkout", "second.two").await;
    let busy = main
        .start_preview(&admin(), &second, 300, chrono::Utc::now())
        .await
        .unwrap_err();
    assert_eq!(code(busy), "preview_scope_busy");
    assert_eq!(tries.load(Ordering::SeqCst), 3);
    assert_eq!(
        preview_writes(&db).await,
        before,
        "no overlay, publication, outbox or history"
    );
    let left: String =
        sqlx::query_scalar("SELECT id FROM struct.observation_drafts WHERE target_overlay_id = $1")
            .bind(format!("preview-{second}-1"))
            .fetch_one(&db.admin)
            .await
            .unwrap();

    // Once the scope stops changing, it starts; the counting draft left behind never publishes.
    racing.store(0, Ordering::SeqCst);
    tries.store(0, Ordering::SeqCst);
    let again = main
        .start_preview(&admin(), &second, 300, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(again.preview_id, format!("preview-{second}-1"));
    assert_eq!(tries.load(Ordering::SeqCst), 1);
    let reserved = side.publish(&admin(), &left).await.unwrap_err();
    assert_eq!(code(reserved), "reserved_id");
    db.finish().await;
}

/// The distinct metric encodings of `service`'s enabled definitions.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_start_whose_scope_moves_on_before_its_copy_publishes_is_refused_and_keeps_nothing() {
    let db = TestDb::create("obs_preview_archive").await;
    let store = store(&db).await;
    let side = Arc::new(over(&store, None));
    add_and_publish(
        &side,
        "checkout",
        vec![observation("base", json!({"metrics": [counter("base.m")]}))],
    )
    .await;
    let draft = two_output_draft(&side, "checkout", "first.two").await;
    // After the start's own check and its counting copy, before the copy publishes, the scope is
    // archived and reopened: its archive version moves on.
    let pool = db.admin.clone();
    let moved = Arc::new(AtomicUsize::new(0));
    let hook: PreviewAttemptHook = {
        let moved = moved.clone();
        Arc::new(move |_attempt| {
            let pool = pool.clone();
            let moved = moved.clone();
            Box::pin(async move {
                sqlx::query(
                    "UPDATE struct.observation_scopes SET archive_version = archive_version + 2",
                )
                .execute(&pool)
                .await
                .unwrap();
                moved.fetch_add(1, Ordering::SeqCst);
            })
        })
    };
    let main = over(&store, Some(hook));
    let before = preview_writes(&db).await;
    let refused = main
        .start_preview(&admin(), &draft, 600, chrono::Utc::now())
        .await
        .unwrap_err();
    assert_eq!(code(refused), "scope_archive_state_stale");
    assert_eq!(
        moved.load(Ordering::SeqCst),
        1,
        "refused at its first attempt"
    );
    assert_eq!(
        preview_writes(&db).await,
        before,
        "no overlay, publication, outbox or history"
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_preview_started_in_an_archived_scope_reopens_it() {
    let db = TestDb::create("obs_preview_reopen").await;
    let (observations, _) = services(&db).await;
    let actor = ObservationActor::key("admin");
    let before = observations
        .create_draft(&actor, &draft_request("checkout"))
        .await
        .unwrap();
    // Whatever manages scopes around the server archives the scope.
    sqlx::query(
        "UPDATE struct.observation_scopes \
         SET archived_at = now(), archive_version = archive_version + 1",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    let refused = observations
        .start_preview(&admin(), &before.id, 600, chrono::Utc::now())
        .await
        .unwrap_err();
    assert_eq!(code(refused), "scope_archive_state_stale");

    let draft = observations
        .create_draft(&actor, &draft_request("checkout"))
        .await
        .unwrap();
    let started = observations
        .start_preview(&admin(), &draft.id, 600, chrono::Utc::now())
        .await
        .unwrap();
    let scope = observations
        .get_scope(&started.publication.scope_id)
        .await
        .unwrap();
    assert_eq!(
        (
            scope.archived_at,
            scope.archive_version,
            scope.head_revision
        ),
        (None, 2, 1)
    );
    db.finish().await;
}

async fn committed_slots(db: &TestDb, store: &Arc<PgObservations>, service: &str) -> usize {
    let scope_id: String =
        sqlx::query_scalar("SELECT id FROM struct.observation_scopes WHERE service = $1")
            .bind(service)
            .fetch_one(&db.admin)
            .await
            .unwrap();
    let mut tx = store.begin().await.unwrap();
    let state = read_configuration(tx.as_mut(), &scope_id, None)
        .await
        .unwrap();
    let ids: Vec<String> = state
        .effective()
        .values()
        .filter(|item| item.enabled)
        .flat_map(|item| item.versions.iter().map(|v| v.definition_id.clone()))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let rows = tx.definitions(&ids).await.unwrap();
    tx.commit().await.unwrap();
    rows.iter()
        .flat_map(|row| metric_encodings(&row.artifact_json))
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn previews_are_admitted_up_to_the_sdk_s_slots_even_when_they_race() {
    let db = TestDb::create("obs_preview_capacity").await;
    let store = store(&db).await;
    let side = Arc::new(over(&store, None));
    add_and_publish(&side, "checkout", metric_observations(986)).await;
    add_and_publish(&side, "billing", metric_observations(987)).await;

    // A two-output preview takes 3 slots with its call counter: 987 + 3 is past the 989 the SDK leaves.
    let over_draft = two_output_draft(&side, "billing", "over.two").await;
    let refused = side
        .start_preview(&admin(), &over_draft, 300, chrono::Utc::now())
        .await
        .unwrap_err();
    assert_eq!(code(refused), "preview_capacity");

    // Two previews prepared against 986: B publishes while A pauses, and A is refused.
    let (a, b) = (
        two_output_draft(&side, "checkout", "a.two").await,
        two_output_draft(&side, "checkout", "b.two").await,
    );
    let hook: PreviewAttemptHook = {
        let (side, b) = (side.clone(), b.clone());
        Arc::new(move |n| {
            let (side, b) = (side.clone(), b.clone());
            Box::pin(async move {
                if n == 1 {
                    side.start_preview(&admin(), &b, 300, chrono::Utc::now())
                        .await
                        .unwrap();
                }
            })
        })
    };
    let main = over(&store, Some(hook));
    let raced = main
        .start_preview(&admin(), &a, 300, chrono::Utc::now())
        .await
        .unwrap_err();
    assert_eq!(code(raced), "preview_capacity");
    assert_eq!(committed_slots(&db, &store, "checkout").await, 989);
    let overlays: Vec<String> = sqlx::query_scalar(
        "SELECT overlay_id FROM struct.observation_overlays ORDER BY overlay_id",
    )
    .fetch_all(&db.admin)
    .await
    .unwrap();
    assert_eq!(overlays, vec![format!("preview-{b}-1")], "only B's");
    assert_eq!(
        preview_writes(&db).await[1..3],
        [1, 1],
        "one publication and its build work"
    );
    db.finish().await;
}

/// A draft adding one single-output Observation `id` to `service`.
async fn one_output_draft(observations: &Observations, service: &str, id: &str) -> String {
    let request = create_draft(Some(&json!({
        "serviceName": service, "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 0,
        "document": document(vec![observation(id, json!({"event": {"name": "done"}}))]),
        "operations": [{"kind": "addObservation", "observationId": id}],
    })))
    .unwrap();
    observations
        .create_draft(&ObservationActor::key("admin"), &request)
        .await
        .unwrap()
        .id
}

/// The Observation IDs a preview's counting draft writes.
async fn copied_ids(db: &TestDb, preview_id: &str) -> Vec<String> {
    let (operations,): (Value,) = sqlx::query_as(
        "SELECT d.operations FROM struct.observation_drafts d \
         JOIN struct.observation_publications p ON p.draft_id = d.id WHERE d.target_overlay_id = $1",
    )
    .bind(preview_id)
    .fetch_one(&db.admin)
    .await
    .unwrap();
    operations
        .as_array()
        .unwrap()
        .iter()
        .map(|operation| operation["observationId"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_call_counter_id_of_255_characters_is_published_and_one_of_256_is_left_out() {
    let db = TestDb::create("obs_preview_call_ids").await;
    let store = store(&db).await;
    let observations = over(&store, None);
    // A draft ID is a UUID: a call counter's ID is 85 characters longer than its source's.
    for (length, published) in [(170, true), (171, false)] {
        let source = format!("job.{}", "x".repeat(length - 4));
        let service = format!("ids{length}");
        let draft = one_output_draft(&observations, &service, &source).await;
        assert_eq!(draft.len(), 36);
        let started = observations
            .start_preview(&admin(), &draft, 120, chrono::Utc::now())
            .await
            .unwrap();
        let copy = format!("observation_preview.{draft}.1.{source}");
        let calls = format!("observation_preview.{draft}.1.observation_preview.calls.{source}");
        assert_eq!(calls.chars().count(), 255 + usize::from(!published));
        assert_eq!(
            started
                .observations
                .iter()
                .map(|item| item.preview_observation_id.as_str())
                .collect::<Vec<_>>(),
            [copy.as_str()]
        );
        let expected = if published {
            vec![copy, calls]
        } else {
            vec![copy]
        };
        assert_eq!(
            copied_ids(&db, &started.preview_id).await,
            expected,
            "{length}"
        );
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_preview_whose_call_counters_pass_the_document_limit_is_refused_and_writes_nothing() {
    let db = TestDb::create("obs_preview_document_limit").await;
    let store = store(&db).await;
    let observations = over(&store, None);
    for (size, refused) in [(200, true), (100, false)] {
        // `count` baseline Observations all pointed at one stored definition of about 30 KiB: their
        // counting copies alone fit in 8 MiB, with their call counters 200 of them don't.
        let service = format!("big{size}");
        let names: Vec<String> = (0..size).map(|index| format!("job{index:03}")).collect();
        let mut added: Vec<Value> = names
            .iter()
            .map(|name| observation(name, json!({"event": {"name": "done"}})))
            .collect();
        let mut big = observation("big", json!({"event": {"name": "done"}}));
        big["versions"][0]["definition"]["capture"] =
            json!({"weight": {"read": {"literal": "x".repeat(30_000)}, "type": "string"}});
        added.push(big);
        add_and_publish(&observations, &service, added).await;
        let big_id: String = sqlx::query_scalar(
            "SELECT id FROM struct.observation_definitions WHERE length(artifact_json) > 30000 \
             ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(&db.admin)
        .await
        .unwrap();
        let operations: Vec<Value> = names
            .iter()
            .map(|name| json!({"kind": "setVersions", "observationId": name, "definitionIds": [big_id]}))
            .collect();
        let request = create_draft(Some(&json!({
            "serviceName": service, "environment": "production", "target": {"kind": "baseline"},
            "expectedTargetRevision": 1, "operations": operations,
        })))
        .unwrap();
        let draft = observations
            .create_draft(&ObservationActor::key("admin"), &request)
            .await
            .unwrap();
        let writes = preview_writes(&db).await;
        let definitions = count(&db, "SELECT count(*) FROM struct.observation_definitions").await;
        let drafts = count(&db, "SELECT count(*) FROM struct.observation_drafts").await;
        let started = observations
            .start_preview(&admin(), &draft.id, 120, chrono::Utc::now())
            .await;
        if refused {
            let Err(Failure::Observation(error)) = started else {
                panic!("{size} Observations started");
            };
            assert_eq!(
                (error.status.as_u16(), error.code.as_str()),
                (413, "document_too_large")
            );
            assert_eq!(preview_writes(&db).await, writes);
            assert_eq!(
                count(&db, "SELECT count(*) FROM struct.observation_definitions").await,
                definitions
            );
            assert_eq!(
                count(&db, "SELECT count(*) FROM struct.observation_drafts").await,
                drafts
            );
        } else {
            let started = started.unwrap();
            assert_eq!(started.observations.len(), size);
            assert_eq!(copied_ids(&db, &started.preview_id).await.len(), 2 * size);
        }
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_condition_reading_an_argument_no_capture_reads_publishes_no_call_counter() {
    let db = TestDb::create("obs_preview_call_bindings").await;
    let store = store(&db).await;
    let observations = over(&store, None);
    // Version 1 on `run` reads `old` only in its condition: where `run` has no `old`, an SDK
    // selects version 2, on `finish`. `kept` captures `old` too, so its call counter binds alike.
    let version = |symbol: &str, capture: Value| {
        json!({"definition": {"target": {"module": "acme.jobs", "symbol": symbol}, "at": {"event": "enter"},
               "when": {"present": {"path": "args['old']"}}, "capture": capture,
               "emit": {"event": {"name": "done"}}}})
    };
    let fallback = json!({"definition": {"target": {"module": "acme.jobs", "symbol": "finish"},
                          "at": {"event": "enter"}, "emit": {"event": {"name": "done"}}}});
    let documented = json!([
        {"id": "reads", "description": "Reads an argument only in its condition",
         "versions": [version("run", json!({})), fallback]},
        {"id": "kept", "description": "Captures the argument its condition reads",
         "versions": [version("run", json!({"old": {"read": "args['old']", "type": "int"}}))]},
    ]);
    let request = create_draft(Some(&json!({
        "serviceName": "bindings", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 0, "document": document(documented.as_array().unwrap().clone()),
        "operations": [{"kind": "addObservation", "observationId": "reads"},
                       {"kind": "addObservation", "observationId": "kept"}],
    })))
    .unwrap();
    let draft = observations
        .create_draft(&ObservationActor::key("admin"), &request)
        .await
        .unwrap()
        .id;
    let started = observations
        .start_preview(&admin(), &draft, 120, chrono::Utc::now())
        .await
        .unwrap();
    let mut ids = copied_ids(&db, &started.preview_id).await;
    ids.sort();
    let mut expected = vec![
        format!("observation_preview.{draft}.1.kept"),
        format!("observation_preview.{draft}.1.observation_preview.calls.kept"),
        format!("observation_preview.{draft}.1.reads"),
    ];
    expected.sort();
    assert_eq!(ids, expected);
    db.finish().await;
}

/// The stored normalized definition whose artifact holds `marker`.
async fn stored_definition(
    db: &TestDb,
    marker: &str,
) -> struct_api::observations::definitions::Json {
    let artifact: String = sqlx::query_scalar(
        "SELECT artifact_json FROM struct.observation_definitions WHERE artifact_json LIKE $1 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(format!("%{marker}%"))
    .fetch_one(&db.admin)
    .await
    .unwrap();
    struct_api::observations::definitions::Json::parse(&artifact)
        .unwrap()
        .get("definition")
        .cloned()
        .unwrap()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_call_counter_the_compiler_refuses_is_left_out_and_the_copy_publishes() {
    use struct_api::observations::definitions::Json;
    use struct_api::observations::preview::{
        calls_definition, counter_definition, preview_calls_label,
    };

    let db = TestDb::create("obs_preview_refused_calls").await;
    let store = store(&db).await;
    let observations = over(&store, None);
    let padded = |id: &str, marker: &str, padding: usize| {
        json!({"id": id, "description": "An Observation of a preview test", "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "enter"},
            "capture": {"pad": {"read": {"literal": format!("{marker}{}", "x".repeat(padding))}, "type": "string"}},
            "emit": {"event": {"name": "done"}}}}]})
    };
    let draft = |service: &str, added: Vec<Value>| {
        let ids: Vec<Value> = added
            .iter()
            .map(|o| json!({"kind": "addObservation", "observationId": o["id"]}))
            .collect();
        create_draft(Some(&json!({
            "serviceName": service, "environment": "production", "target": {"kind": "baseline"},
            "expectedTargetRevision": 0, "document": document(added), "operations": ids,
        })))
        .unwrap()
    };
    let actor = ObservationActor::key("admin");
    let compact = |value: &Json| serde_json::to_string(&value.to_value()).unwrap().len();
    // The compiler refuses a definition over 32 KiB of compact JSON; a call counter is its copy's
    // definition with the 26-character `observation_preview.calls.` label. Size a copy to exactly
    // 32 KiB from one with a known padding: a draft ID is a UUID, so every preview ID has the same
    // length.
    let preview_id = format!("preview-{}-1", "0".repeat(36));
    observations
        .create_draft(
            &actor,
            &draft("measured", vec![padded("big", "measure", 1000)]),
        )
        .await
        .unwrap();
    let copy_size = |definition: &Json| {
        compact(
            &counter_definition(definition, &["/emit/event".to_owned()], &preview_id, "big")
                .unwrap(),
        )
    };
    let measured = copy_size(&stored_definition(&db, "measure").await);
    let padding = 32 * 1024 - (measured - 1000);
    let source = observations
        .create_draft(
            &actor,
            &draft(
                "refused",
                vec![
                    padded("big", "refused", padding),
                    observation("plain", json!({"event": {"name": "done"}})),
                ],
            ),
        )
        .await
        .unwrap()
        .id;
    let big = stored_definition(&db, "refused").await;
    let call = calls_definition(&big, &preview_id, &preview_calls_label("big")).unwrap();
    assert_eq!(
        (copy_size(&big), compact(&call)),
        (32 * 1024, 32 * 1024 + 26)
    );
    let checked = struct_api::observations::compiler::validate(
        json!({"version": "0.1.0", "runtime": "python", "observations": [
            {"id": "observation_preview.calls.big", "description": "Calls of big",
             "versions": [{"definition": call.to_value()}]}]})
        .to_string()
        .as_bytes(),
    )
    .unwrap_err();
    assert_eq!(
        checked
            .iter()
            .map(|problem| problem.code.as_str())
            .collect::<Vec<_>>(),
        ["definition_too_large"]
    );

    let started = observations
        .start_preview(&admin(), &source, 120, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(
        started
            .observations
            .iter()
            .map(|item| item.preview_observation_id.as_str())
            .collect::<Vec<_>>(),
        [
            format!("observation_preview.{source}.1.big").as_str(),
            format!("observation_preview.{source}.1.plain").as_str()
        ]
    );
    let mut ids = copied_ids(&db, &started.preview_id).await;
    ids.sort();
    assert_eq!(
        ids,
        [
            format!("observation_preview.{source}.1.big"),
            format!("observation_preview.{source}.1.observation_preview.calls.plain"),
            format!("observation_preview.{source}.1.plain"),
        ]
    );
    db.finish().await;
}
