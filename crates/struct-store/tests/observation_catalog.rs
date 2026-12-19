//! The installation's Observation catalog in PostgreSQL (`list_catalog`), through the API's
//! Observation services. Ignored by default: it needs `STRUCT_STORE_TEST_ADMIN_URL` and reads
//! `STRUCT_STORE_TEST_URL`, as `tests/postgres.rs` does (README.md, "Tests that need PostgreSQL").
//! It makes a database of its own and drops it when it passes.

#[path = "common/postgres.rs"]
mod postgres;

use std::sync::Arc;

use chrono::Utc;
use serde_json::{json, Value};
use struct_api::observations::catalog::{CatalogQuery, CatalogRow, Lifetime, LATE_DATA_GRACE};
use struct_api::observations::model::ObservationActor;
use struct_api::observations::publication::Publisher;
use struct_api::observations::request::create_draft;
use struct_api::observations::{Observations, ObservationsConfig};
use struct_store::{migrate, MigrateOptions, PgObservations, Schema};

use postgres::TestDb;

fn metrics(id: &str, enabled: bool) -> Value {
    let mut item = json!({
        "id": id, "description": format!("Counts {id}"),
        "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
            "emit": {"metrics": [{"type": "counter", "name": format!("{id}.total"), "unit": "{job}", "value": 1}]}}}],
    });
    if !enabled {
        item["enabled"] = json!(false);
    }
    item
}

fn admin() -> Publisher {
    Publisher {
        actor: ObservationActor::key("admin"),
        key_id: "admin".into(),
        api_key: false,
        restriction: None,
    }
}

/// Publish one draft: `observations` added to `service`'s baseline, or to `overlay`.
async fn publish(
    store: &Observations,
    service: &str,
    observations: &[Value],
    overlay: Option<&str>,
    operations: Option<Value>,
    expected: i64,
) {
    let ids: Vec<Value> = observations
        .iter()
        .map(|o| json!({"kind": "addObservation", "observationId": o["id"]}))
        .collect();
    let mut body = json!({
        "serviceName": service, "environment": "production",
        "target": match overlay {
            None => json!({"kind": "baseline"}),
            Some(id) => json!({"kind": "overlay", "id": id}),
        },
        "expectedTargetRevision": expected,
        "operations": operations.unwrap_or(Value::Array(ids)),
    });
    if !observations.is_empty() {
        body["document"] = json!(
            json!({"version": "0.1.0", "runtime": "python", "observations": observations})
                .to_string()
        );
    }
    if overlay.is_some() && expected == 0 {
        body["completion"] = json!({"expiresAfterSeconds": 3600});
    }
    let draft = store
        .create_draft(
            &ObservationActor::key("admin"),
            &create_draft(Some(&body)).unwrap(),
        )
        .await
        .unwrap();
    store.publish(&admin(), &draft.id).await.unwrap();
}

/// A preview as starting one stores it: its overlay, its draft adding `observation`, and the
/// publication that made the overlay, the overlay ending `ended_minutes_ago` (or running).
async fn preview(
    db: &TestDb,
    scope_id: &str,
    id: &str,
    observation: &str,
    revision: i64,
    ended_minutes_ago: Option<i64>,
) {
    let now = Utc::now();
    let ended = ended_minutes_ago.map(|m| now - chrono::Duration::minutes(m));
    sqlx::query(
        "INSERT INTO struct.observation_overlays (scope_id, overlay_id, expires_at, ended_at, preview_id) \
         VALUES ($1, $2, $3, $4, $2)",
    )
    .bind(scope_id)
    .bind(id)
    .bind(now + chrono::Duration::minutes(10))
    .bind(ended)
    .execute(&db.admin)
    .await
    .unwrap();
    let draft = format!("draft-{id}");
    let operations = json!([
        {"kind": "addObservation", "observationId": observation, "description": "Counts a preview",
         "enabled": true, "versions": []},
        {"kind": "stopObservation", "observationId": "job.done"},
    ]);
    sqlx::query(
        "INSERT INTO struct.observation_drafts (id, scope_id, target_kind, target_overlay_id, \
         expected_target_revision, operations, validation) VALUES ($1, $2, 'overlay', $3, 0, $4, '{}')",
    )
    .bind(&draft)
    .bind(scope_id)
    .bind(id)
    .bind(operations)
    .execute(&db.admin)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO struct.observation_publications (id, scope_id, draft_id, revision, target_revision) \
         VALUES ($1, $2, $3, $4, 1)",
    )
    .bind(format!("publication-{id}"))
    .bind(scope_id)
    .bind(&draft)
    .bind(revision)
    .execute(&db.admin)
    .await
    .unwrap();
}

fn query() -> CatalogQuery {
    CatalogQuery {
        q: None,
        services: Vec::new(),
        environments: Vec::new(),
        lifetime: Lifetime::All,
        as_of: Utc::now(),
        preview_since: None,
        after: None,
        limit: 50,
    }
}

async fn read(store: &Observations, query: &CatalogQuery) -> Vec<CatalogRow> {
    let mut tx = store.store().begin().await.unwrap();
    let rows = tx.list_catalog(query).await.unwrap();
    tx.commit().await.unwrap();
    rows
}

fn ids(rows: &[CatalogRow]) -> Vec<String> {
    rows.iter()
        .map(|row| format!("{}/{}", row.service_name, row.observation_id))
        .collect()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn the_catalog_lists_live_observations_and_previews_in_order() {
    let db = TestDb::create("obs_catalog").await;
    let pool = db.runner_pool(8).await;
    let schema = Schema::new("struct").unwrap();
    migrate(&pool, &schema, &MigrateOptions::default())
        .await
        .unwrap();
    let store = Arc::new(Observations::new(
        // The key was checked when the request started: no key rows here.
        Arc::new(PgObservations::new(pool, schema).with_keys_here(false)),
        ObservationsConfig {
            build_in_background: false,
            ..ObservationsConfig::default()
        },
    ));
    let checkout = [
        metrics("job.done", true),
        metrics("job.failed", true),
        metrics("job.idle", false),
    ];
    publish(&store, "checkout", &checkout, None, None, 0).await;
    publish(
        &store,
        "billing",
        &[metrics("invoice.sent", true)],
        None,
        None,
        0,
    )
    .await;
    store.builder().drain().await;
    // An overlay that runs, one that ended: checkout's newest publication is not built.
    publish(
        &store,
        "checkout",
        &[metrics("job.try", true)],
        Some("try-1"),
        None,
        0,
    )
    .await;
    publish(
        &store,
        "checkout",
        &[metrics("job.gone", true)],
        Some("gone"),
        None,
        0,
    )
    .await;
    publish(
        &store,
        "checkout",
        &[],
        Some("gone"),
        Some(json!([{"kind": "endOverlay"}])),
        1,
    )
    .await;

    let all = read(&store, &query()).await;
    assert_eq!(
        ids(&all),
        [
            "billing/invoice.sent",
            "checkout/job.done",
            "checkout/job.failed",
            "checkout/job.idle",
            "checkout/job.try"
        ]
    );
    let checkout_scope = all[1].scope_id.clone();
    assert!(all[0].artifact_ready && !all[1].artifact_ready);
    assert!(!all[3].enabled && all[2].enabled);
    assert_eq!(all[4].overlay_id.as_deref(), Some("try-1"));
    assert!(all[4].expires_at.is_some() && all[1].expires_at.is_none());
    assert!(all
        .iter()
        .all(|row| row.preview_id.is_none() && row.published_at.is_none()));

    let lifetime = |lifetime| CatalogQuery {
        lifetime,
        ..query()
    };
    assert_eq!(
        ids(&read(&store, &lifetime(Lifetime::Expiring)).await),
        ["checkout/job.try"]
    );
    assert_eq!(read(&store, &lifetime(Lifetime::Permanent)).await.len(), 4);

    let filtered = |q: Option<&str>, services: &[&str], environments: &[&str]| CatalogQuery {
        q: q.map(str::to_owned),
        services: services.iter().map(|s| s.to_string()).collect(),
        environments: environments.iter().map(|e| e.to_string()).collect(),
        ..query()
    };
    assert_eq!(
        ids(&read(&store, &filtered(None, &["billing"], &[])).await),
        ["billing/invoice.sent"]
    );
    assert!(read(&store, &filtered(None, &[], &["staging"]))
        .await
        .is_empty());
    assert_eq!(
        ids(&read(&store, &filtered(Some("FAIL"), &[], &[])).await),
        ["checkout/job.failed"]
    );
    // Wildcards are text: no ID holds "job_" or "%".
    assert!(read(&store, &filtered(Some("job_"), &[], &[]))
        .await
        .is_empty());
    assert!(read(&store, &filtered(Some("%"), &[], &[]))
        .await
        .is_empty());
    // A description or a service holds it too.
    assert_eq!(
        read(&store, &filtered(Some("COUNTS JOB"), &[], &[]))
            .await
            .len(),
        4
    );
    assert_eq!(
        read(&store, &filtered(Some("illi"), &[], &[])).await.len(),
        1
    );

    let page = CatalogQuery {
        after: Some((
            "checkout".into(),
            "production".into(),
            "job.failed".into(),
            checkout_scope.clone(),
        )),
        limit: 1,
        ..query()
    };
    assert_eq!(ids(&read(&store, &page).await), ["checkout/job.idle"]);

    // Previews: one running, one that ended two minutes ago, one ended before the grace.
    preview(
        &db,
        &checkout_scope,
        "preview-1",
        "observation_preview.p1.job",
        90,
        None,
    )
    .await;
    preview(
        &db,
        &checkout_scope,
        "preview-2",
        "observation_preview.p2.job",
        91,
        Some(10),
    )
    .await;
    preview(
        &db,
        &checkout_scope,
        "preview-3",
        "observation_preview.p3.job",
        92,
        Some(2),
    )
    .await;
    let now = Utc::now();
    let previews = CatalogQuery {
        preview_since: Some(now - LATE_DATA_GRACE),
        as_of: now,
        ..query()
    };
    let rows = read(&store, &previews).await;
    assert_eq!(
        ids(&rows),
        [
            "checkout/observation_preview.p1.job",
            "checkout/observation_preview.p3.job"
        ]
    );
    assert_eq!(rows[0].preview_state.as_deref(), Some("active"));
    assert!(rows[0].enabled && rows[0].published_at.is_some());
    assert_eq!(rows[1].preview_state.as_deref(), Some("ended"));
    assert!(!rows[1].enabled);
    assert_eq!(rows[1].overlay_id.as_deref(), Some("preview-3"));
    assert!(rows[1].expires_at.unwrap() < now);
    assert_eq!(rows[0].description, "Counts a preview");
    let permanent = CatalogQuery {
        lifetime: Lifetime::Permanent,
        ..previews.clone()
    };
    assert!(read(&store, &permanent).await.is_empty());
    // A running preview's Observation is never in the live listing.
    assert_eq!(read(&store, &query()).await.len(), 5);

    // Every encoding, by ID.
    let mut tx = store.store().begin().await.unwrap();
    let encodings = tx.all_encodings().await.unwrap();
    tx.commit().await.unwrap();
    assert!(!encodings.is_empty());
    assert!(encodings.windows(2).all(|pair| pair[0].0 < pair[1].0));

    db.finish().await;
}
