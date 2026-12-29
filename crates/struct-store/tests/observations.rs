//! The Observation store against PostgreSQL itself, through the API's Observation services. Every
//! test is `#[ignore]`d: it needs `STRUCT_STORE_TEST_ADMIN_URL` and reads `STRUCT_STORE_TEST_URL`,
//! as `tests/postgres.rs` does (README.md, "Tests that need PostgreSQL"). Each test makes a
//! database of its own and drops it when it passes.

#[path = "common/postgres.rs"]
mod postgres;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use struct_api::observations::model::ObservationActor;
use struct_api::observations::publication::Publisher;
use struct_api::observations::request::{create_draft, ArchiveScopeRequest};
use struct_api::observations::runtime::Descriptor;
use struct_api::observations::store::{reads_due_by, ObservationStore, StoreError, StoreResult};
use struct_api::observations::{encodings_by_id, Failure, Observations, ObservationsConfig};
use struct_store::{migrate, MigrateOptions, PgObservations, Schema};
use tokio::time::Instant;

use postgres::TestDb;

/// What only this suite asks of its database.
impl TestDb {
    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM struct.{table}"
        )))
        .fetch_one(&self.admin)
        .await
        .unwrap()
    }
}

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

async fn observations(db: &TestDb, keys_here: bool) -> Arc<Observations> {
    let pool = db.runner_pool(8).await;
    let schema = Schema::new("struct").unwrap();
    migrate(&pool, &schema, &MigrateOptions::default())
        .await
        .unwrap();
    Arc::new(Observations::new(
        Arc::new(PgObservations::new(pool, schema).with_keys_here(keys_here)),
        ObservationsConfig {
            build_in_background: false,
            ..ObservationsConfig::default()
        },
    ))
}

fn request(expected: i64) -> struct_api::observations::request::CreateDraftRequest {
    create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": expected, "document": DOCUMENT,
        "operations": [{"kind": "addObservation", "observationId": "job.done"}],
    })))
    .unwrap()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_publication_is_built_pulled_and_its_encodings_read() {
    let db = TestDb::create("obs_pipeline").await;
    let observations = observations(&db, false).await;
    let actor = ObservationActor::key("admin");

    let draft = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    assert_eq!(draft.definitions.len(), 1);
    // Four publications of one draft at once commit once and share the receipt.
    let receipts = futures_util::future::join_all((0..4).map(|_| {
        let observations = observations.clone();
        let id = draft.id.clone();
        async move { observations.publish(&admin(), &id).await }
    }))
    .await;
    let first = receipts[0].as_ref().unwrap().clone();
    for receipt in &receipts {
        assert_eq!(receipt.as_ref().unwrap(), &first);
    }
    assert_eq!(first.publication_revision, 1);
    assert_eq!(db.count("observation_publications").await, 1);
    assert_eq!(db.count("observation_outbox").await, 1);
    assert_eq!(
        db.count("observation_history_records").await,
        2,
        "a checkpoint marker and one change"
    );

    // Preparing until built; then the descriptor names the package.
    let now = chrono::Utc::now();
    let preparing = observations
        .runtime_config("local", "checkout", "production", now)
        .await
        .unwrap_err();
    assert_eq!(preparing.code, "configuration_preparing");
    observations.builder().drain().await;
    let status = observations
        .get_publication(&first.scope_id, 1)
        .await
        .unwrap();
    assert_eq!(status.delivery_status, "ready");
    let Descriptor::Full {
        scope,
        artifact_id,
        revision,
        compressed_bytes,
        ..
    } = observations
        .runtime_config("local", "checkout", "production", now)
        .await
        .unwrap()
    else {
        panic!("a full descriptor")
    };
    assert_eq!(scope["scopeId"], "local");
    assert_eq!(revision, 1);
    assert_eq!(Some(&artifact_id), status.artifact_id.as_ref());
    let artifact = observations
        .runtime_artifact("checkout", "production", &artifact_id, now)
        .await
        .unwrap();
    assert_eq!(
        artifact.payload.as_ref().map(|p| p.len() as i64),
        Some(compressed_bytes)
    );
    // Another pair never reads it.
    assert!(observations
        .runtime_artifact("billing", "production", &artifact_id, now)
        .await
        .is_err());

    // The consumer's read: both encodings, by ID, and the encoding version counted once.
    let stored: Vec<(String,)> =
        sqlx::query_as("SELECT encoding_id FROM struct.observation_encodings ORDER BY 1")
            .fetch_all(&db.admin)
            .await
            .unwrap();
    assert_eq!(stored.len(), 2);
    let ids: Vec<[u8; 32]> = stored
        .iter()
        .map(|(hex,)| {
            let mut id = [0u8; 32];
            for (index, byte) in id.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).unwrap();
            }
            id
        })
        .collect();
    let found = encodings_by_id(observations.store(), &ids).await.unwrap();
    assert_eq!(found.len(), 2);
    let version: i64 =
        sqlx::query_scalar("SELECT version FROM struct.observation_encoding_versions")
            .fetch_one(&db.admin)
            .await
            .unwrap();
    assert_eq!(version, 1);

    // A second build of the same revision stores nothing new.
    observations.builder().drain().await;
    assert_eq!(db.count("observation_artifacts").await, 1);

    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_stale_draft_is_refused_and_a_revoked_key_cannot_publish() {
    let db = TestDb::create("obs_refusals").await;
    let observations = observations(&db, true).await;
    let actor = ObservationActor::key("admin");
    sqlx::query(
        "INSERT INTO struct.keys (id, kind, name, prefix, key_hash) \
         VALUES ('admin', 'admin', 'administrator', 'ak-aaaaa', repeat('a', 64))",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    let first = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    let second = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    observations.publish(&admin(), &first.id).await.unwrap();
    let Err(Failure::Observation(stale)) = observations.publish(&admin(), &second.id).await else {
        panic!("a stale draft is refused")
    };
    assert_eq!(stale.code, "target_revision_stale");
    assert_eq!(stale.status.as_u16(), 409);

    sqlx::query("DELETE FROM struct.keys WHERE id = 'admin'")
        .execute(&db.admin)
        .await
        .unwrap();
    let third = observations
        .create_draft(&actor, &request(1))
        .await
        .unwrap();
    let Err(Failure::Observation(forbidden)) = observations.publish(&admin(), &third.id).await
    else {
        panic!("a revoked key is refused")
    };
    assert_eq!(forbidden.code, "publication_forbidden");
    db.finish().await;
}

/// The archive version a draft's validation stores, as the draft row holds it.
async fn stored_archive_version(db: &TestDb, draft_id: &str) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT (validation->>'archiveVersion')::bigint FROM struct.observation_drafts WHERE id = $1",
    )
    .bind(draft_id)
    .fetch_one(&db.admin)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_draft_keeps_its_scope_s_archive_version_and_is_refused_once_the_scope_moves_on() {
    let db = TestDb::create("obs_archive_version").await;
    let observations = observations(&db, true).await;
    let actor = ObservationActor::key("admin");
    sqlx::query(
        "INSERT INTO struct.keys (id, kind, name, prefix, key_hash) \
         VALUES ('admin', 'admin', 'administrator', 'ak-aaaaa', repeat('a', 64))",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    let before = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    assert_eq!(stored_archive_version(&db, &before.id).await, Some(0));

    // The scope is archived and reopened after that draft: each moves its archive version on.
    sqlx::query("UPDATE struct.observation_scopes SET archive_version = archive_version + 2")
        .execute(&db.admin)
        .await
        .unwrap();
    let Err(Failure::Observation(refused)) = observations.publish(&admin(), &before.id).await
    else {
        panic!("a draft made before the scope moved on is refused")
    };
    assert_eq!(
        (
            refused.status.as_u16(),
            refused.code.as_str(),
            refused.message.as_str()
        ),
        (
            409,
            "scope_archive_state_stale",
            "This scope was archived or reopened since the draft. Create a new draft."
        )
    );
    let Err(Failure::Observation(refused)) = observations
        .start_preview(&admin(), &before.id, 600, chrono::Utc::now())
        .await
    else {
        panic!("its preview is refused")
    };
    assert_eq!(refused.code, "scope_archive_state_stale");
    assert_eq!(db.count("observation_publications").await, 0);

    // A draft made now keeps the scope's version and publishes.
    let after = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    assert_eq!(stored_archive_version(&db, &after.id).await, Some(2));
    observations.publish(&admin(), &after.id).await.unwrap();
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_publication_that_reaches_the_scope_s_lock_after_it_moved_on_is_refused_there() {
    let db = TestDb::create("obs_archive_locked").await;
    let observations = observations(&db, true).await;
    sqlx::query(
        "INSERT INTO struct.keys (id, kind, name, prefix, key_hash) \
         VALUES ('admin', 'admin', 'administrator', 'ak-aaaaa', repeat('a', 64))",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    let draft = observations
        .create_draft(&ObservationActor::key("admin"), &request(0))
        .await
        .unwrap();
    // Another session holds the scope's row and moves its archive version on without committing:
    // the publication's reads before its lock still see the version the draft was made at.
    let mut holder = db.admin.begin().await.unwrap();
    sqlx::query("SELECT id FROM struct.observation_scopes FOR UPDATE")
        .fetch_all(&mut *holder)
        .await
        .unwrap();
    sqlx::query("UPDATE struct.observation_scopes SET archive_version = archive_version + 1")
        .execute(&mut *holder)
        .await
        .unwrap();
    let publishing = tokio::spawn({
        let observations = observations.clone();
        let id = draft.id.clone();
        async move { observations.publish(&admin(), &id).await }
    });
    // Once the publication waits for the scope's lock, the change commits.
    let waiting = "SELECT count(*) FROM pg_stat_activity \
                   WHERE datname = current_database() AND wait_event_type = 'Lock'";
    let mut waited = 0;
    while sqlx::query_scalar::<_, i64>(waiting)
        .fetch_one(&db.admin)
        .await
        .unwrap()
        == 0
    {
        waited += 1;
        assert!(
            waited < 500,
            "the publication never waited for the scope's lock"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    holder.commit().await.unwrap();
    let Err(Failure::Observation(refused)) = publishing.await.unwrap() else {
        panic!("refused under the lock")
    };
    assert_eq!(
        (refused.status.as_u16(), refused.code.as_str()),
        (409, "scope_archive_state_stale")
    );
    let head: i64 = sqlx::query_scalar("SELECT head_revision FROM struct.observation_scopes")
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(head, 0);
    for table in [
        "observation_publications",
        "observation_memberships",
        "observation_history_records",
        "observation_outbox",
    ] {
        assert_eq!(db.count(table).await, 0, "{table}");
    }
    db.finish().await;
}

/// The administrator key, and an API key that may publish.
async fn keys(db: &TestDb) {
    sqlx::query(
        "INSERT INTO struct.keys (id, kind, name, prefix, key_hash, scopes) VALUES \
         ('admin', 'admin', 'administrator', 'ak-aaaaa', repeat('a', 64), '{}'), \
         ('publisher', 'api', 'ci', 'sk-aaaaa', repeat('b', 64), '{observations:publish}')",
    )
    .execute(&db.admin)
    .await
    .unwrap();
}

fn seen(head: i64, version: i64) -> ArchiveScopeRequest {
    ArchiveScopeRequest {
        expected_head_revision: head,
        expected_archive_version: version,
    }
}

fn refused<T: std::fmt::Debug>(result: Result<T, Failure>) -> (u16, String) {
    match result {
        Err(Failure::Observation(error)) => (error.status.as_u16(), error.code),
        other => panic!("not refused: {other:?}"),
    }
}

/// Until a session of this database waits for a lock.
async fn until_waiting(db: &TestDb) {
    let waiting = "SELECT count(*) FROM pg_stat_activity \
                   WHERE datname = current_database() AND wait_event_type = 'Lock'";
    for _ in 0..500 {
        let found: i64 = sqlx::query_scalar(waiting)
            .fetch_one(&db.admin)
            .await
            .unwrap();
        if found > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("nothing waited for the lock");
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn an_archive_changes_only_the_scope_and_only_for_an_administrator() {
    let db = TestDb::create("obs_archive_scope").await;
    let observations = observations(&db, true).await;
    keys(&db).await;
    let actor = ObservationActor::key("admin");
    let draft = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    let scope = draft.scope_id.clone();
    observations.publish(&admin(), &draft.id).await.unwrap();
    let archive = |caller: Publisher, head, version| {
        let (observations, scope) = (&observations, &scope);
        async move {
            observations
                .archive_scope(&caller, scope, &seen(head, version))
                .await
        }
    };
    let not_empty = (409, "scope_not_empty".to_owned());
    assert_eq!(refused(archive(admin(), 1, 0).await), not_empty);
    let remove = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 1,
        "operations": [{"kind": "removeObservation", "observationId": "job.done"}],
    })))
    .unwrap();
    let remove = observations.create_draft(&actor, &remove).await.unwrap();
    observations.publish(&admin(), &remove.id).await.unwrap();
    let not_ready = (409, "scope_empty_config_not_ready".to_owned());
    assert_eq!(refused(archive(admin(), 2, 0).await), not_ready);
    observations.builder().drain().await;

    // An API key that may publish, however it is described, is not the administrator key.
    let forbidden = (403, "scope_archive_forbidden".to_owned());
    for api_key in [true, false] {
        let publisher = Publisher {
            key_id: "publisher".into(),
            api_key,
            ..admin()
        };
        assert_eq!(refused(archive(publisher, 2, 0).await), forbidden);
    }
    assert_eq!(archive_state(&db).await, (false, 0, 2));

    let kept = [
        "observation_publications",
        "observation_history_records",
        "observation_outbox",
        "observation_artifacts",
        "observation_drafts",
    ];
    let mut before = Vec::new();
    for table in kept {
        before.push(db.count(table).await);
    }
    // What SDKs are offered, whose ETag leaves out only the time of the answer.
    let now = chrono::Utc::now();
    let config = || observations.runtime_config("local", "checkout", "production", now);
    let offered = config().await.unwrap().etag();
    // The same request four times at once archives once, and each is answered with the scope.
    let answers = futures_util::future::join_all((0..4).map(|_| archive(admin(), 2, 0))).await;
    for answer in &answers {
        let archived = answer.as_ref().unwrap();
        assert_eq!((archived.archive_version, archived.head_revision), (1, 2));
        assert_eq!(
            archived.archived_at,
            answers[0].as_ref().unwrap().archived_at
        );
    }
    assert_eq!(archive_state(&db).await, (true, 1, 2));
    for (table, count) in kept.into_iter().zip(before) {
        assert_eq!(db.count(table).await, count, "{table}");
    }
    assert_eq!(config().await.unwrap().etag(), offered);

    let fresh = observations
        .create_draft(&actor, &request(2))
        .await
        .unwrap();
    observations.publish(&admin(), &fresh.id).await.unwrap();
    assert_eq!(archive_state(&db).await, (false, 2, 3));
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn an_archive_waits_for_the_scope_s_lock_and_then_checks_the_scope_and_its_caller() {
    let db = TestDb::create("obs_archive_waits").await;
    let observations = observations(&db, true).await;
    keys(&db).await;
    let draft = observations
        .create_draft(&ObservationActor::key("admin"), &request(0))
        .await
        .unwrap();
    // A lock held past the archive's wait: busy, and nothing written.
    let mut holder = db.admin.begin().await.unwrap();
    sqlx::query("SELECT id FROM struct.observation_scopes FOR UPDATE")
        .fetch_all(&mut *holder)
        .await
        .unwrap();
    let busy = observations
        .archive_scope(&admin(), &draft.scope_id, &seen(0, 0))
        .await;
    assert_eq!(refused(busy), (503, "scope_archive_busy".to_owned()));
    holder.rollback().await.unwrap();
    assert_eq!(archive_state(&db).await, (false, 0, 0));

    // Another session changes a row the archive locks, and commits once the archive waits for it.
    for (change, expected) in [
        (
            "UPDATE struct.observation_scopes SET head_revision = head_revision + 1",
            (409, "scope_archive_conflict"),
        ),
        (
            "DELETE FROM struct.keys WHERE id = 'admin'",
            (403, "scope_archive_forbidden"),
        ),
    ] {
        let (_, _, head) = archive_state(&db).await;
        let mut holder = db.admin.begin().await.unwrap();
        sqlx::query(change).execute(&mut *holder).await.unwrap();
        let archiving = tokio::spawn({
            let (observations, scope) = (observations.clone(), draft.scope_id.clone());
            async move {
                observations
                    .archive_scope(&admin(), &scope, &seen(head, 0))
                    .await
            }
        });
        until_waiting(&db).await;
        holder.commit().await.unwrap();
        let (status, code) = refused(archiving.await.unwrap());
        assert_eq!((status, code.as_str()), expected);
        assert!(!archive_state(&db).await.0);
    }
    db.finish().await;
}

/// Archives the suite's one scope as whatever manages scopes around the server does: it stamps
/// the archive time and moves the archive version on.
async fn archive(db: &TestDb) {
    sqlx::query(
        "UPDATE struct.observation_scopes \
         SET archived_at = now(), archive_version = archive_version + 1",
    )
    .execute(&db.admin)
    .await
    .unwrap();
}

/// Whether the suite's one scope is archived, its archive version and its head revision.
async fn archive_state(db: &TestDb) -> (bool, i64, i64) {
    sqlx::query_as(
        "SELECT archived_at IS NOT NULL, archive_version, head_revision \
         FROM struct.observation_scopes",
    )
    .fetch_one(&db.admin)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_publication_into_an_archived_scope_reopens_it() {
    let db = TestDb::create("obs_archive_reopen").await;
    let observations = observations(&db, true).await;
    let actor = ObservationActor::key("admin");
    sqlx::query(
        "INSERT INTO struct.keys (id, kind, name, prefix, key_hash) \
         VALUES ('admin', 'admin', 'administrator', 'ak-aaaaa', repeat('a', 64))",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    let before = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    archive(&db).await;
    assert!(observations
        .list_scopes(false)
        .await
        .unwrap()
        .scopes
        .is_empty());

    // A draft made before the archive is still refused, and reopens nothing.
    let Err(Failure::Observation(refused)) = observations.publish(&admin(), &before.id).await
    else {
        panic!("a draft made before the archive is refused")
    };
    assert_eq!(refused.code, "scope_archive_state_stale");
    assert_eq!(archive_state(&db).await, (true, 1, 0));

    // Two drafts made while the scope is archived: the first to publish reopens the scope, and
    // its receipt is a publication's like any other.
    let reopening = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    let waiting = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    assert_eq!(stored_archive_version(&db, &reopening.id).await, Some(1));
    let receipt = observations.publish(&admin(), &reopening.id).await.unwrap();
    assert_eq!(receipt.publication_revision, 1);
    assert_eq!(archive_state(&db).await, (false, 2, 1));
    let listed = observations.list_scopes(false).await.unwrap().scopes;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].archived_at, listed[0].archive_version),
        (None, 2)
    );

    // The reopen moved the version on, as an archive does: the other draft made while the scope
    // was archived is stale now.
    let Err(Failure::Observation(refused)) = observations.publish(&admin(), &waiting.id).await
    else {
        panic!("a draft made while the scope was archived is refused once it reopened")
    };
    assert_eq!(refused.code, "scope_archive_state_stale");

    // A second publication sees the scope open: it reopens nothing and keeps the version.
    let next = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 1,
        "operations": [{"kind": "setDescription", "observationId": "job.done", "description": "Done"}],
    })))
    .unwrap();
    let next = observations.create_draft(&actor, &next).await.unwrap();
    assert_eq!(stored_archive_version(&db, &next.id).await, Some(2));
    observations.publish(&admin(), &next.id).await.unwrap();
    assert_eq!(archive_state(&db).await, (false, 2, 2));
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_reopening_publication_passes_a_database_that_holds_the_archive_rule() {
    let db = TestDb::create("obs_archive_guard").await;
    let observations = observations(&db, true).await;
    let actor = ObservationActor::key("admin");
    sqlx::query(
        "INSERT INTO struct.keys (id, kind, name, prefix, key_hash) \
         VALUES ('admin', 'admin', 'administrator', 'ak-aaaaa', repeat('a', 64))",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    // Whatever manages scopes around the server may hold the archive rule in the database too: a
    // publication's row is refused while its scope is archived, or when its draft was validated
    // against another archive version. A reopen clears the archive time before the publication's
    // row and moves the version on after it, so such a database accepts it.
    for statement in [
        "CREATE FUNCTION struct.publication_meets_archive_state() RETURNS trigger \
         LANGUAGE plpgsql AS $body$ \
         DECLARE archived timestamptz; version bigint; \
         BEGIN \
           SELECT archived_at, archive_version INTO archived, version \
             FROM struct.observation_scopes WHERE id = NEW.scope_id; \
           IF archived IS NOT NULL OR NOT EXISTS ( \
             SELECT 1 FROM struct.observation_drafts \
              WHERE id = NEW.draft_id \
                AND coalesce((validation ->> 'archiveVersion')::bigint, 0) = version) THEN \
             RAISE EXCEPTION 'the publication does not meet its scope''s archive state'; \
           END IF; \
           RETURN NEW; \
         END $body$",
        "CREATE TRIGGER publication_meets_archive_state AFTER INSERT \
         ON struct.observation_publications \
         FOR EACH ROW EXECUTE FUNCTION struct.publication_meets_archive_state()",
    ] {
        sqlx::query(statement).execute(&db.admin).await.unwrap();
    }
    observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    archive(&db).await;
    let reopening = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    observations.publish(&admin(), &reopening.id).await.unwrap();
    assert_eq!(archive_state(&db).await, (false, 2, 1));
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn an_overlay_is_published_built_and_ended() {
    let db = TestDb::create("obs_overlay").await;
    let observations = observations(&db, false).await;
    let actor = ObservationActor::key("admin");
    let baseline = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    let first = observations.publish(&admin(), &baseline.id).await.unwrap();
    let tried = DOCUMENT.replace("\"name\": \"job.done\"", "\"name\": \"job.tried\"");
    let offer = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production",
        "target": {"kind": "overlay", "id": "try-1"}, "expectedTargetRevision": 0,
        "document": tried, "completion": {"expiresAfterSeconds": 3600},
        "dependencies": [{"observationId": "job.done", "baselineRevision": 1}],
        "operations": [{"kind": "prependVersions", "observationId": "job.done"}],
    })))
    .unwrap();
    let offer = observations.create_draft(&actor, &offer).await.unwrap();
    assert!(
        offer.validation.findings.is_empty(),
        "{:?}",
        offer.validation.findings
    );
    observations.publish(&admin(), &offer.id).await.unwrap();

    let page = observations
        .list_observations(&first.scope_id, None, 100, false)
        .await
        .unwrap();
    assert_eq!(page.overlays.len(), 1);
    assert_eq!(page.observations[0].overlay_id.as_deref(), Some("try-1"));
    assert_eq!(page.observations[0].versions.len(), 2);
    assert_eq!(db.count("observation_overlay_reservations").await, 1);

    let end = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production",
        "target": {"kind": "overlay", "id": "try-1"}, "expectedTargetRevision": 1,
        "operations": [{"kind": "endOverlay"}],
    })))
    .unwrap();
    let end = observations.create_draft(&actor, &end).await.unwrap();
    let ended = observations.publish(&admin(), &end.id).await.unwrap();
    assert_eq!(ended.publication_revision, 3);
    let page = observations
        .list_observations(&first.scope_id, None, 100, false)
        .await
        .unwrap();
    assert!(page.overlays.is_empty());
    assert_eq!(page.observations[0].overlay_id, None);
    assert_eq!(page.observations[0].versions.len(), 1);
    assert_eq!(db.count("observation_overlay_reservations").await, 0);

    // Every revision builds, and the newest package is what SDKs are offered.
    observations.builder().drain().await;
    assert_eq!(db.count("observation_artifacts").await, 3);
    let status = observations
        .get_publication(&first.scope_id, 3)
        .await
        .unwrap();
    assert_eq!(status.delivery_status, "ready");
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_draft_diff_pages_against_the_published_state_and_its_cursor_goes_stale() {
    let db = TestDb::create("obs_diff").await;
    let observations = observations(&db, false).await;
    let actor = ObservationActor::key("admin");
    let baseline = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    observations.publish(&admin(), &baseline.id).await.unwrap();

    // A draft made against revision 0 that changes job.done and adds job.failed.
    let document = json!({"version": "0.1.0", "runtime": "python", "observations": [
        {"id": "job.done", "description": "When a job finishes", "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
            "capture": {"status": {"read": "result", "type": "int"}},
            "emit": {"event": {"name": "job.finished", "attributes": {"job.status": {"field": "status"}}}}}}]},
        {"id": "job.failed", "description": "When a job fails", "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
            "capture": {"status": {"read": "result", "type": "int"}},
            "emit": {"event": {"name": "job.failed", "attributes": {"job.status": {"field": "status"}}}}}}]},
    ]});
    let draft = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 0, "document": document.to_string(),
        "operations": [
            {"kind": "setVersions", "observationId": "job.done"},
            {"kind": "addObservation", "observationId": "job.failed"},
        ],
    })))
    .unwrap();
    let draft = observations.create_draft(&actor, &draft).await.unwrap();
    let publications = db.count("observation_publications").await;

    let first = observations.diff(&draft.id, None, 1).await.unwrap();
    assert_eq!(first.compared_to_revision, 1);
    assert_eq!(
        (
            first.summary.added,
            first.summary.changed,
            first.summary.removed
        ),
        (1, 1, 0)
    );
    assert_eq!(first.changes.len(), 1);
    assert!(first
        .findings
        .iter()
        .any(|finding| finding.code == "target_revision_stale"));
    let cursor = first.next_cursor.clone().expect("a second page");
    let second = observations
        .diff(&draft.id, Some(&cursor), 1)
        .await
        .unwrap();
    assert_eq!(second.summary, first.summary);
    assert_eq!(second.changes.len(), 1);
    assert_ne!(
        second.changes[0].observation_id,
        first.changes[0].observation_id
    );
    assert!(second.findings.is_empty());
    assert_eq!(second.next_cursor, None);

    let detail = observations
        .diff_detail(&draft.id, &["job.done".into(), "job.nothing".into()])
        .await
        .unwrap();
    assert_eq!(detail.changes.len(), 1);
    assert!(!detail.changes[0].content_changes[0].fields.is_empty());
    assert_eq!(detail.missing, vec!["job.nothing".to_owned()]);
    assert_eq!(db.count("observation_publications").await, publications);

    // A publication moves the head: the old cursor is refused.
    let next = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 1,
        "operations": [{"kind": "setDescription", "observationId": "job.done", "description": "Done"}],
    })))
    .unwrap();
    let next = observations.create_draft(&actor, &next).await.unwrap();
    observations.publish(&admin(), &next.id).await.unwrap();
    let Err(Failure::Observation(stale)) = observations.diff(&draft.id, Some(&cursor), 1).await
    else {
        panic!("a cursor from before a publication is refused")
    };
    assert_eq!(
        (stale.status.as_u16(), stale.code.as_str()),
        (409, "cursor_stale")
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn history_merges_publications_and_drafts_newest_first() {
    let db = TestDb::create("obs_history").await;
    let observations = observations(&db, false).await;
    let actor = ObservationActor::key("admin");
    let first = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    let published = observations.publish(&admin(), &first.id).await.unwrap();
    let two = json!({"version": "0.1.0", "runtime": "python", "observations": [
        {"id": "job.done", "description": "When a job finishes", "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
            "emit": {"event": {"name": "job.finished"}}}}]},
        {"id": "job.failed", "description": "When a job fails", "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
            "emit": {"event": {"name": "job.failed"}}}}]},
    ]});
    let pending = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 1, "document": two.to_string(),
        "operations": [
            {"kind": "addObservation", "observationId": "job.failed"},
            {"kind": "setVersions", "observationId": "job.done"},
        ],
    })))
    .unwrap();
    let pending = observations.create_draft(&actor, &pending).await.unwrap();

    let all = observations
        .history(None, true, None, None, 100)
        .await
        .unwrap();
    let kinds: Vec<&str> = all.entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["draft", "publication"]);
    let draft = &all.entries[0];
    assert_eq!(draft.id, pending.id);
    let counts = &draft.operations.as_ref().unwrap().counts.0;
    // A JSONB object's order: the shorter key first.
    assert_eq!(
        counts,
        &[
            ("setVersions".to_owned(), 1),
            ("addObservation".to_owned(), 1)
        ]
    );
    assert_eq!(
        draft.operations.as_ref().unwrap().observation_ids,
        // Stored operations are in Observation ID order.
        ["job.done", "job.failed"]
    );
    assert_eq!(
        all.entries[1].revision,
        Some(published.publication_revision)
    );

    // A scope's listing continues from its cursor.
    let scoped = observations
        .history(Some(&published.scope_id), false, None, None, 1)
        .await
        .unwrap();
    assert_eq!(scoped.entries.len(), 1);
    assert_eq!(scoped.entries[0].kind, "publication");
    let page = observations
        .history(None, true, None, None, 1)
        .await
        .unwrap();
    let cursor = page.next_cursor.clone().expect("more entries");
    let rest = observations
        .history(None, true, None, Some(&cursor), 1)
        .await
        .unwrap();
    let ids: Vec<&str> = page
        .entries
        .iter()
        .chain(rest.entries.iter())
        .map(|e| e.id.as_str())
        .collect();
    let all_ids: Vec<&str> = all.entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, all_ids);
    assert_eq!(rest.next_cursor, None);
    // Narrowed to one Observation: the publication and the draft name it.
    let named = observations
        .history(None, true, Some("job.done"), None, 100)
        .await
        .unwrap();
    assert_eq!(named.entries.len(), 2);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn history_names_a_drafts_first_20_observations_and_counts_the_rest() {
    let db = TestDb::create("obs_history_many").await;
    let observations = observations(&db, false).await;
    let ids: Vec<String> = (1..=22).map(|n| format!("job.n{n:02}")).collect();
    let document = json!({"version": "0.1.0", "runtime": "python", "observations": ids.iter().map(|id| json!(
        {"id": id, "description": "When a job finishes", "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
            "emit": {"event": {"name": id}}}}]})).collect::<Vec<_>>()});
    let operations: Vec<_> = ids
        .iter()
        .rev()
        .map(|id| json!({"kind": "addObservation", "observationId": id}))
        .collect();
    let request = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 0, "document": document.to_string(), "operations": operations,
    })))
    .unwrap();
    let draft = observations
        .create_draft(&ObservationActor::key("admin"), &request)
        .await
        .unwrap();

    let listed = observations
        .history(None, true, None, None, 100)
        .await
        .unwrap();
    assert_eq!(listed.entries.len(), 1);
    let summary = listed.entries[0].operations.as_ref().unwrap();
    // Stored in Observation ID order: the first 20 are named and the other two counted.
    assert_eq!(summary.observation_ids, ids[..20].to_vec());
    assert_eq!(summary.observation_ids_omitted, 2);
    assert_eq!(summary.counts.0, [("addObservation".to_owned(), 22)]);
    // Narrowed to an Observation past the first 20, the draft is found.
    let named = observations
        .history(None, true, Some("job.n22"), None, 100)
        .await
        .unwrap();
    let named: Vec<&str> = named.entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(named, [draft.id.as_str()]);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn history_pages_entries_of_one_instant_by_their_ids() {
    let db = TestDb::create("obs_history_ties").await;
    let observations = observations(&db, false).await;
    let actor = ObservationActor::key("admin");
    let first = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();
    observations.publish(&admin(), &first.id).await.unwrap();
    observations
        .create_draft(&actor, &request(1))
        .await
        .unwrap();
    // Every entry at one instant, as writers at the same moment would leave them, alongside a
    // retained legacy switch-history row at the same instant that history must ignore.
    sqlx::query(
        "INSERT INTO struct.observation_switch_changes (id, enabled, reason, actor, created_at, updated_at) \
         VALUES ('zzzz-legacy-switch', false, 'legacy', '{\"kind\":\"api_key\",\"channel\":\"api\",\"credentialId\":\"admin\"}'::jsonb, \
                 '2026-12-03T14:00:00Z', '2026-12-03T14:00:00Z')",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    for table in ["observation_publications", "observation_drafts"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE struct.{table} SET created_at = '2026-12-03T14:00:00Z'"
        )))
        .execute(&db.admin)
        .await
        .unwrap();
    }

    let all = observations
        .history(None, true, None, None, 100)
        .await
        .unwrap();
    let ids: Vec<String> = all.entries.iter().map(|e| e.id.clone()).collect();
    assert_eq!(ids.len(), 2);
    assert!(all.entries.iter().all(|e| e.id != "zzzz-legacy-switch"));
    let mut by_id = ids.clone();
    by_id.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(ids, by_id);
    // Page at limit 1 with drafts included/excluded and scope/Observation filters: every eligible
    // entry appears once, in order, and no retained switch row leaks through.
    async fn page_all(
        observations: &Observations,
        max_len: usize,
        scope: Option<&str>,
        drafts: bool,
        obs: Option<&str>,
    ) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = observations
                .history(scope, drafts, obs, cursor.as_deref(), 1)
                .await
                .unwrap();
            out.extend(page.entries.iter().map(|e| e.id.clone()));
            assert!(out.len() <= max_len, "the pages repeat entries: {out:?}");
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        out
    }
    assert_eq!(
        page_all(&observations, ids.len(), None, true, None).await,
        ids
    );
    assert_eq!(
        page_all(&observations, ids.len(), Some(&first.scope_id), true, None).await,
        ids
    );
    assert_eq!(
        page_all(&observations, ids.len(), None, true, Some("job.done")).await,
        ids
    );
    let pubs_only = page_all(&observations, ids.len(), None, false, None).await;
    assert_eq!(pubs_only.len(), 1);
    assert_eq!(
        page_all(
            &observations,
            ids.len(),
            Some(&first.scope_id),
            false,
            Some("job.done")
        )
        .await,
        pubs_only
    );
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_second_builder_waits_for_a_claimed_lease_then_takes_the_build_over() {
    let db = TestDb::create("obs_lease").await;
    let first = observations(&db, false).await;
    let second = observations(&db, false).await;
    let actor = ObservationActor::key("admin");
    let draft = first.create_draft(&actor, &request(0)).await.unwrap();
    let published = first.publish(&admin(), &draft.id).await.unwrap();

    // The first builder claims the work and stops before building, as a process that died would.
    let mut tx = first.store().begin().await.unwrap();
    let claimed = tx
        .claim_outbox(1, chrono::Duration::seconds(120))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(claimed.len(), 1);

    // The second builder finds nothing it may take while the lease holds.
    second.builder().drain().await;
    assert_eq!(db.count("observation_artifacts").await, 0);
    let status = second
        .get_publication(&published.scope_id, 1)
        .await
        .unwrap();
    assert_eq!(status.delivery_status, "preparing");

    // Once the lease has run out, it takes the build over: one package, one encoding version.
    sqlx::query(
        "UPDATE struct.observation_outbox SET lease_expires_at = now() - interval '1 second'",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    second.builder().drain().await;
    assert_eq!(db.count("observation_artifacts").await, 1);
    let (attempts, done): (i32, bool) =
        sqlx::query_as("SELECT attempts, completed_at IS NOT NULL FROM struct.observation_outbox")
            .fetch_one(&db.admin)
            .await
            .unwrap();
    assert_eq!((attempts, done), (2, true));
    let version: i64 =
        sqlx::query_scalar("SELECT version FROM struct.observation_encoding_versions")
            .fetch_one(&db.admin)
            .await
            .unwrap();
    assert_eq!(version, 1);
    let status = second
        .get_publication(&published.scope_id, 1)
        .await
        .unwrap();
    assert_eq!(status.delivery_status, "ready");
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn builds_replay_history_across_pages_and_the_checkpoint() {
    let db = TestDb::create("obs_replay").await;
    let observations = observations(&db, false).await;
    let actor = ObservationActor::key("admin");
    let ids: Vec<String> = (0..6).map(|n| format!("job.step{n}")).collect();
    let document = json!({"version": "0.1.0", "runtime": "python", "observations": ids.iter().map(|id| json!(
        {"id": id, "description": "A step", "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
            "emit": {"event": {"name": id}}}}]})).collect::<Vec<_>>()});
    let operations = |kind: &str| -> Vec<serde_json::Value> {
        ids.iter()
            .map(|id| json!({"kind": kind, "observationId": id}))
            .collect()
    };
    let first = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 0, "document": document.to_string(), "operations": operations("addObservation"),
    })))
    .unwrap();
    let first = observations.create_draft(&actor, &first).await.unwrap();
    let scope_id = observations
        .publish(&admin(), &first.id)
        .await
        .unwrap()
        .scope_id;
    // 105 more revisions, each stopping or restoring all six: 630 change records, past one page
    // of 500 and past the checkpoint at revision 100.
    for revision in 2..=106 {
        let kind = if revision % 2 == 0 {
            "stopObservation"
        } else {
            "restoreObservation"
        };
        let draft = create_draft(Some(&json!({
            "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
            "expectedTargetRevision": revision - 1, "operations": operations(kind),
        })))
        .unwrap();
        let draft = observations.create_draft(&actor, &draft).await.unwrap();
        observations.publish(&admin(), &draft.id).await.unwrap();
    }
    observations.builder().drain().await;
    assert_eq!(db.count("observation_artifacts").await, 106);
    let checkpoints: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT revision) FROM struct.observation_history_records WHERE entry_kind = 'checkpoint'",
    )
    .fetch_one(&db.admin)
    .await
    .unwrap();
    assert_eq!(checkpoints, 2, "the first publication's and revision 100's");
    for (revision, enabled) in [(99, true), (100, false), (101, true), (106, false)] {
        let status = observations
            .get_publication(&scope_id, revision)
            .await
            .unwrap();
        let artifact_id = status.artifact_id.expect("built");
        let artifact = observations
            .runtime_artifact("checkout", "production", &artifact_id, chrono::Utc::now())
            .await;
        // Only the newest package is served; the older ones are read from the store.
        let payload = match artifact {
            Ok(artifact) => artifact.payload.unwrap(),
            Err(_) => {
                let mut tx = observations.store().begin().await.unwrap();
                let stored = tx.artifact(&artifact_id, true).await.unwrap().unwrap();
                tx.commit().await.unwrap();
                stored.payload.unwrap()
            }
        };
        let mut text = String::new();
        std::io::Read::read_to_string(
            &mut flate2::read::GzDecoder::new(payload.as_slice()),
            &mut text,
        )
        .unwrap();
        let records: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|record: &serde_json::Value| record["kind"] == "observation")
            .collect();
        assert_eq!(records.len(), 6, "revision {revision}");
        assert!(
            records.iter().all(|record| record["enabled"] == enabled),
            "revision {revision}"
        );
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn blob_backed_runtime_artifacts_hydrate_from_blob_and_refuse_missing_or_corrupt_bytes() {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use struct_api::observations::model::ArtifactRow;
    use struct_api::observations::ArtifactBlobReader;

    struct FakeBlobReader {
        objects: Mutex<HashMap<String, Vec<u8>>>,
    }

    #[async_trait]
    impl ArtifactBlobReader for FakeBlobReader {
        async fn read_artifact(&self, artifact: &ArtifactRow) -> Result<Vec<u8>, String> {
            let key = artifact
                .blob_key
                .as_deref()
                .ok_or_else(|| "missing blob_key".to_owned())?;
            self.objects
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .ok_or_else(|| "blob not found".to_owned())
        }
    }

    let db = TestDb::create("obs_blob_artifacts").await;
    let pool = db.runner_pool(8).await;
    let schema = Schema::new("struct").unwrap();
    migrate(&pool, &schema, &MigrateOptions::default())
        .await
        .unwrap();

    let reader = Arc::new(FakeBlobReader {
        objects: Mutex::new(HashMap::new()),
    });
    let observations = Arc::new(
        Observations::new(
            Arc::new(PgObservations::new(pool.clone(), schema.clone()).with_keys_here(false)),
            ObservationsConfig {
                build_in_background: false,
                ..ObservationsConfig::default()
            },
        )
        .with_artifact_blobs(reader.clone()),
    );
    let observations_no_blobs = Arc::new(Observations::new(
        Arc::new(PgObservations::new(pool, schema).with_keys_here(false)),
        ObservationsConfig {
            build_in_background: false,
            ..ObservationsConfig::default()
        },
    ));

    let draft = observations
        .create_draft(&ObservationActor::key("admin"), &request(0))
        .await
        .unwrap();
    let published = observations.publish(&admin(), &draft.id).await.unwrap();
    observations.builder().drain().await;

    let status = observations
        .get_publication(&published.scope_id, 1)
        .await
        .unwrap();
    let artifact_id = status.artifact_id.expect("built artifact");
    let now = chrono::Utc::now();

    // 1. Inline row works as before.
    let inline = observations
        .runtime_artifact("checkout", "production", &artifact_id, now)
        .await
        .unwrap();
    let expected_bytes = inline.payload.expect("inline payload");
    assert_eq!(expected_bytes.len() as i64, inline.compressed_bytes);

    // 2. Relocate row to Blob-only (`payload = NULL`, `blob_key = 'observations/v1/test.gz'`),
    //    matching Python's Blob writes.
    let blob_key = "observations/v1/test.gz";
    sqlx::query(
        "UPDATE struct.observation_artifacts SET blob_key = $1, payload = NULL WHERE id = $2",
    )
    .bind(blob_key)
    .bind(&artifact_id)
    .execute(&db.admin)
    .await
    .unwrap();

    // Missing blob -> 503 configuration_unavailable (never empty 200).
    let missing = observations
        .runtime_artifact("checkout", "production", &artifact_id, now)
        .await
        .unwrap_err();
    assert_eq!(missing.status.as_u16(), 503);
    assert_eq!(missing.code, "configuration_unavailable");

    // Put valid bytes into fake Blob -> hydrates to exact bytes!
    reader
        .objects
        .lock()
        .unwrap()
        .insert(blob_key.to_owned(), expected_bytes.clone());
    let hydrated = observations
        .runtime_artifact("checkout", "production", &artifact_id, now)
        .await
        .unwrap();
    assert_eq!(hydrated.blob_key.as_deref(), Some(blob_key));
    assert_eq!(hydrated.payload.as_deref(), Some(expected_bytes.as_slice()));

    // Without a configured Blob reader, Blob-backed rows refuse with 503.
    let unconfigured = observations_no_blobs
        .runtime_artifact("checkout", "production", &artifact_id, now)
        .await
        .unwrap_err();
    assert_eq!(unconfigured.status.as_u16(), 503);
    assert_eq!(unconfigured.code, "configuration_unavailable");

    // Corrupt bytes (SHA-256 mismatch) -> 503 configuration_unavailable.
    let mut corrupt = expected_bytes.clone();
    corrupt[0] ^= 0xff;
    reader
        .objects
        .lock()
        .unwrap()
        .insert(blob_key.to_owned(), corrupt);
    let bad_sha = observations
        .runtime_artifact("checkout", "production", &artifact_id, now)
        .await
        .unwrap_err();
    assert_eq!(bad_sha.status.as_u16(), 503);
    assert_eq!(bad_sha.code, "configuration_unavailable");

    // Truncated bytes (size mismatch) -> 503 configuration_unavailable.
    reader
        .objects
        .lock()
        .unwrap()
        .insert(blob_key.to_owned(), expected_bytes[..5].to_vec());
    let bad_len = observations
        .runtime_artifact("checkout", "production", &artifact_id, now)
        .await
        .unwrap_err();
    assert_eq!(bad_len.status.as_u16(), 503);
    assert_eq!(bad_len.code, "configuration_unavailable");

    db.finish().await;
}

/// The encoding version, read with its reads due `within` from now (`reads_due_by`).
async fn version_due_in(store: &PgObservations, within: Duration) -> StoreResult<i64> {
    reads_due_by(Instant::now() + within, async {
        let mut tx = store.begin().await?;
        tx.encoding_version().await
    })
    .await
}

/// A read due by a deadline waits on a lock another transaction holds. Someone's cancel
/// (`pg_cancel_backend`, as an operator ends a statement) fails it at once, as any failed
/// statement; left waiting, PostgreSQL ends it at the deadline (`statement_timeout`), a read
/// past its deadline. Once the lock goes, the same read answers.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_read_cancelled_on_request_fails_and_one_left_waiting_times_out() {
    let db = TestDb::create("obs_cancel").await;
    let pool = db.runner_pool(2).await;
    let schema = Schema::new("struct").unwrap();
    migrate(&pool, &schema, &MigrateOptions::default())
        .await
        .unwrap();
    let store = PgObservations::new(pool, schema);
    let mut lock = db.admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE struct.observation_encoding_versions IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();

    let started = Instant::now();
    let (cancelled, ()) = tokio::join!(version_due_in(&store, Duration::from_secs(30)), async {
        loop {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "no read waited on the lock within 10 s"
            );
            let asked: i64 = sqlx::query_scalar(
                "SELECT count(*) FILTER (WHERE pg_cancel_backend(pid)) FROM pg_stat_activity \
                 WHERE datname = $1 AND wait_event_type = 'Lock' AND pid != pg_backend_pid()",
            )
            .bind(&db.name)
            .fetch_one(&mut *lock)
            .await
            .unwrap();
            if asked > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let took = started.elapsed();
    println!("cancelled on request: {cancelled:?} after {took:?}");
    match &cancelled {
        Err(StoreError::Failed(reason)) => {
            assert!(
                reason.contains("canceling statement due to user request"),
                "{reason}"
            )
        }
        other => panic!("a cancel on request is a failure, not {other:?}"),
    }
    assert!(took < Duration::from_secs(5), "{took:?}");

    let started = Instant::now();
    let late = version_due_in(&store, Duration::from_secs(2)).await;
    let took = started.elapsed();
    println!("left waiting: {late:?} after {took:?}");
    assert_eq!(late, Err(StoreError::TimedOut));
    assert!(
        took >= Duration::from_millis(1500) && took < Duration::from_secs(5),
        "{took:?}"
    );

    lock.rollback().await.unwrap();
    assert!(version_due_in(&store, Duration::from_secs(10))
        .await
        .is_ok());
    drop(store);
    db.finish().await;
}
