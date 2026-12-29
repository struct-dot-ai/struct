//! The Observation store with surroundings of its own ([`Surroundings`]): settings and keys kept in
//! another schema, as a binary that keeps them outside the store's tables would. Every reader and
//! writer of the Observations switch, and the key check under a publication's lock, goes through
//! them, in the store's own transaction, and the installation's `settings` and `keys` tables are
//! never read. When they withhold Observations for a reason of their own, the three places the
//! switch refuses answer as they do while it is off, and the switch still reads and changes as
//! stored.
//!
//! Withholding takes turns with publication: a publication's locked read of it holds a change that
//! withholds until the publication ends, also when nothing was kept yet (the surroundings make the
//! row before they lock it, and a second first reader waits for that row); a change committed
//! first refuses the publication, which then writes nothing; a preview withheld after its first
//! check is refused when it publishes; and a read held past the publication's lock timeout answers
//! busy, writes nothing, and the retry publishes. Through the server's routes, an SDK's descriptor
//! and package refuse while Observations are withheld and come back after, and a read of
//! withholding that fails answers each route's error, writes nothing and leaves nothing locked.
//!
//! A draft admitted under a lock on its caller's authorization keeps the lock until the draft is
//! written: a revocation waits for the draft, two first drafts of one scope share the scope and
//! their definition, and once the authorization is revoked a draft or a preview's counting copy is
//! refused and writes nothing.
//!
//! A draft that fails or is dropped under that lock writes nothing and leaves nothing locked.
//!
//! An MCP client acting for a person publishes a draft created for a review as the person would.
//!
//! The tests are `#[ignore]`d: they need `STRUCT_STORE_TEST_ADMIN_URL` and read
//! `STRUCT_STORE_TEST_URL`, as `tests/postgres.rs` does (README.md, "Tests that need PostgreSQL"),
//! and the `api` feature. Each makes a database of its own and drops it when it passes.

#![cfg(feature = "api")]

#[path = "common/postgres.rs"]
mod postgres;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::postgres::PgPool;
use sqlx::{Executor, PgConnection};
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::conformance::{send, Answer, CaseRequest, ADMIN_KEY};
use struct_api::observations::error::ObservationError;
use struct_api::observations::model::ObservationActor;
use struct_api::observations::preview::PreviewAttemptHook;
use struct_api::observations::publication::Publisher;
use struct_api::observations::request::{create_draft, CreateDraftRequest};
use struct_api::observations::restriction::{DraftReview, Restriction};
use struct_api::observations::runtime::{ClientRule, PrivateBuildRule};
use struct_api::observations::store::DraftAdmission;
use struct_api::observations::{Failure, Observations, ObservationsConfig};
use struct_api::store::MemoryStore;
use struct_api::time::SystemClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_store::{migrate, MigrateOptions, PgObservations, Schema, Surroundings};
use tokio::sync::Notify;

use postgres::TestDb;

const DOCUMENT: &str = r#"{"version": "0.1.0", "runtime": "python", "observations": [
  {"id": "job.done", "description": "When a job finishes", "versions": [{"definition": {
    "target": {"module": "acme.jobs", "symbol": "run"}, "at": {"event": "return"},
    "capture": {"status": {"read": "result", "type": "int"}},
    "emit": {"event": {"name": "job.done", "attributes": {"job.status": {"field": "status"}}},
             "metrics": [{"type": "counter", "name": "jobs.finished", "unit": "{job}", "value": 1}]}}}]}]}"#;

/// The first statement of a locked read of withholding: the row it is read from, made when there is
/// none.
const GUARD: &str =
    "INSERT INTO elsewhere.withholding (id, withheld) VALUES (1, false) ON CONFLICT (id) DO NOTHING";
/// Something beside the store withholds Observations, where its row is kept.
const WITHHOLD: &str = "UPDATE elsewhere.withholding SET withheld = true WHERE id = 1";
/// The same, where no row was kept yet.
const WITHHOLD_FIRST: &str = "INSERT INTO elsewhere.withholding (id, withheld) VALUES (1, true) \
                              ON CONFLICT (id) DO UPDATE SET withheld = true";

/// Settings in `elsewhere.kept`, publishers in `elsewhere.publishers`, and whether Observations
/// are withheld in the one row of `elsewhere.withholding` (none kept: not withheld), each call
/// written down.
#[derive(Default)]
struct Elsewhere {
    calls: Mutex<Vec<String>>,
    pause: Mutex<Option<Pause>>,
}

/// Where the next locked read of withholding waits, once it has read and locked its row: it
/// notifies `entered`, then goes on when `release` is notified.
struct Pause {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl Elsewhere {
    fn called(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    /// The calls since the last time they were taken.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    /// Hold the next locked read of withholding (a publication's, under its lock) once it has read
    /// and locked its row: the first is notified when it waits there, and notifying the second lets
    /// it go on.
    fn pause_next(&self) -> (Arc<Notify>, Arc<Notify>) {
        hold_next(&self.pause)
    }
}

/// Hold whatever next reaches the pause kept in `slot`: the first is notified when it waits there,
/// and notifying the second lets it go on.
fn hold_next(slot: &Mutex<Option<Pause>>) -> (Arc<Notify>, Arc<Notify>) {
    let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *slot.lock().unwrap() = Some(Pause {
        entered: entered.clone(),
        release: release.clone(),
    });
    (entered, release)
}

#[async_trait]
impl Surroundings for Elsewhere {
    async fn key_permits(
        &self,
        tx: &mut PgConnection,
        key_id: &str,
        api_key_scope: &str,
        _now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        self.called(format!("key {key_id} {api_key_scope}"));
        let permitted: Option<bool> = sqlx::query_scalar(
            "SELECT may_publish FROM elsewhere.publishers WHERE id = $1 FOR SHARE",
        )
        .persistent(false)
        .bind(key_id)
        .fetch_optional(tx)
        .await?;
        Ok(permitted == Some(true))
    }

    async fn withheld(&self, tx: &mut PgConnection, lock: bool) -> sqlx::Result<bool> {
        self.called(format!("withheld lock={lock}"));
        let withheld: Option<bool> = if lock {
            // A no read from no row would lock nothing, and a first change that withholds would not
            // wait for the publication: make the row first, as a setting's row is made before it is
            // locked. A second first reader waits on this insert, then reads what this transaction
            // kept.
            sqlx::query(GUARD)
                .persistent(false)
                .execute(&mut *tx)
                .await?;
            sqlx::query_scalar("SELECT withheld FROM elsewhere.withholding WHERE id = 1 FOR SHARE")
                .persistent(false)
                .fetch_optional(&mut *tx)
                .await?
        } else {
            sqlx::query_scalar("SELECT withheld FROM elsewhere.withholding WHERE id = 1")
                .persistent(false)
                .fetch_optional(&mut *tx)
                .await?
        };
        let pause = if lock {
            self.pause.lock().unwrap().take()
        } else {
            None
        };
        if let Some(pause) = pause {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
        Ok(withheld == Some(true))
    }
}

/// The test's database ([`TestDb`]), migrated, with the `elsewhere` schema beside the store's.
struct Database {
    test: TestDb,
    /// The test database's direct connections ([`TestDb::admin`]), for looking and for acting
    /// beside the store.
    admin: PgPool,
    /// The store's connections, as the server reaches the database.
    pool: PgPool,
}

impl Database {
    async fn create(prefix: &str) -> Database {
        let test = TestDb::create(prefix).await;
        let pool = test.runner_pool(8).await;
        migrate(&pool, &schema(), &MigrateOptions::default())
            .await
            .unwrap();
        test.admin
            .execute(
                "CREATE SCHEMA elsewhere; \
                 CREATE TABLE elsewhere.kept (name text PRIMARY KEY, value jsonb NOT NULL); \
                 CREATE TABLE elsewhere.publishers (id text PRIMARY KEY, may_publish boolean NOT NULL); \
                 CREATE TABLE elsewhere.withholding (id integer PRIMARY KEY CHECK (id = 1), \
                                                     withheld boolean NOT NULL); \
                 INSERT INTO elsewhere.publishers VALUES ('publisher', true), ('revoked', false); \
                 CREATE TABLE elsewhere.authorizations (id text PRIMARY KEY, granted boolean NOT NULL); \
                 INSERT INTO elsewhere.authorizations VALUES ('ada', true);",
            )
            .await
            .unwrap();
        Database {
            admin: test.admin.clone(),
            test,
            pool,
        }
    }

    /// The Observation services over the store with these surroundings. Keys are checked again
    /// under the lock (the default), against the surroundings: no key is in the installation's
    /// `keys` table.
    fn observations(&self, surroundings: Arc<Elsewhere>) -> Observations {
        self.observations_with(surroundings, ObservationsConfig::default().lock_timeout_ms)
    }

    /// The same, with a publication's locks waited for `lock_timeout_ms` at most.
    fn observations_with(
        &self,
        surroundings: Arc<Elsewhere>,
        lock_timeout_ms: u64,
    ) -> Observations {
        let store =
            PgObservations::new(self.pool.clone(), schema()).with_surroundings(surroundings);
        Observations::new(
            Arc::new(store),
            ObservationsConfig {
                build_in_background: false,
                lock_timeout_ms,
                ..ObservationsConfig::default()
            },
        )
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&self.admin)
            .await
            .unwrap()
    }

    /// Have the surroundings withhold Observations, or stop.
    async fn withhold(&self, withheld: bool) {
        sqlx::query(
            "INSERT INTO elsewhere.withholding (id, withheld) VALUES (1, $1) \
             ON CONFLICT (id) DO UPDATE SET withheld = EXCLUDED.withheld",
        )
        .bind(withheld)
        .execute(&self.admin)
        .await
        .unwrap();
    }

    /// What a publication writes: the publications, outbox entries, overlays and memberships, and
    /// each scope's revisions.
    async fn written(&self) -> Written {
        Written {
            publications: self.count("struct.observation_publications").await,
            outbox: self.count("struct.observation_outbox").await,
            overlays: self.count("struct.observation_overlays").await,
            memberships: self.count("struct.observation_memberships").await,
            revisions: sqlx::query_scalar(
                "SELECT coalesce(string_agg(service || '/' || environment || ' ' || head_revision \
                 || ' ' || baseline_revision, ', ' ORDER BY service, environment), '') \
                 FROM struct.observation_scopes",
            )
            .fetch_one(&self.admin)
            .await
            .unwrap(),
        }
    }

    /// Wait until the statement `sql` waits for a lock in this database: the sessions it waits
    /// for. Its session is found in `pg_stat_activity`, so nothing is assumed about timing.
    async fn waits(&self, sql: &str) -> Vec<i32> {
        for _ in 0..400 {
            let blockers: Option<Vec<i32>> = sqlx::query_scalar(
                "SELECT pg_blocking_pids(pid) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' AND query = $1",
            )
            .bind(sql)
            .fetch_optional(&self.admin)
            .await
            .unwrap();
            if let Some(blockers) = blockers.filter(|pids| !pids.is_empty()) {
                return blockers;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{sql:?} never waited for a lock");
    }

    /// What the sessions `pids` are doing: their state and last statement.
    async fn sessions(&self, pids: &[i32]) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT state || ': ' || query FROM pg_stat_activity WHERE pid = ANY($1) ORDER BY pid",
        )
        .bind(pids)
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }

    /// Wait until a session whose statement starts with `start` waits for a lock: that session,
    /// and the sessions it waits for.
    async fn waiting(&self, start: &str) -> (i32, Vec<i32>) {
        for _ in 0..400 {
            let found: Option<(i32, Vec<i32>)> = sqlx::query_as(
                "SELECT pid, pg_blocking_pids(pid) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' \
                   AND starts_with(query, $1)",
            )
            .bind(start)
            .fetch_optional(&self.admin)
            .await
            .unwrap();
            if let Some(found) = found.filter(|(_, blockers)| !blockers.is_empty()) {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no statement starting {start:?} waited for a lock");
    }

    /// The sessions holding a row of `elsewhere.authorizations` for share, as `pg_locks` shows
    /// them: each holds the table's `RowShareLock` until its transaction ends.
    async fn authorization_holders(&self) -> Vec<i32> {
        sqlx::query_scalar(
            "SELECT pid FROM pg_locks WHERE relation = 'elsewhere.authorizations'::regclass \
             AND mode = 'RowShareLock' AND granted ORDER BY pid",
        )
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }

    /// What creating drafts writes: every scope, whole, and the IDs of the definitions and the
    /// drafts.
    async fn drafted(&self) -> Value {
        sqlx::query_scalar(
            "SELECT json_build_object( \
               'scopes', (SELECT coalesce(json_agg(s ORDER BY s.id), '[]') \
                          FROM struct.observation_scopes s), \
               'definitions', (SELECT coalesce(json_agg(id ORDER BY id), '[]') \
                               FROM struct.observation_definitions), \
               'drafts', (SELECT coalesce(json_agg(id ORDER BY id), '[]') \
                          FROM struct.observation_drafts))",
        )
        .fetch_one(&self.admin)
        .await
        .unwrap()
    }

    /// Ada's authorization grants again, or no more.
    async fn authorize(&self, granted: bool) {
        sqlx::query("UPDATE elsewhere.authorizations SET granted = $1 WHERE id = 'ada'")
            .bind(granted)
            .execute(&self.admin)
            .await
            .unwrap();
    }

    /// The sessions of this database still in a transaction or waiting for a lock, once those the
    /// pool is still rolling back are done (they end within the wait).
    async fn held(&self) -> Vec<String> {
        let mut held = Vec::new();
        for _ in 0..200 {
            held = sqlx::query_scalar(
                "SELECT state || ': ' || query FROM pg_stat_activity \
                 WHERE datname = current_database() AND pid <> pg_backend_pid() \
                   AND (state LIKE 'idle in transaction%' OR wait_event_type = 'Lock')",
            )
            .fetch_all(&self.admin)
            .await
            .unwrap();
            if held.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        held
    }

    async fn finish(self) {
        self.pool.close().await;
        self.test.finish().await;
    }
}

/// What [`Database::written`] reads.
#[derive(Debug, PartialEq)]
struct Written {
    publications: i64,
    outbox: i64,
    overlays: i64,
    memberships: i64,
    revisions: String,
}

fn schema() -> Schema {
    Schema::new("struct").unwrap()
}

/// A draft for `service` in production that adds the Observation `id`, from a document of its own,
/// with the target at revision `expected`.
fn adding(service: &str, expected: i64, id: &str) -> Value {
    let document = json!({"version": "0.1.0", "runtime": "python", "observations": [
        {"id": id, "description": "When a job finishes", "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": id.replace('.', "_")},
            "at": {"event": "return"},
            "capture": {"status": {"read": "result", "type": "int"}},
            "emit": {"event": {"name": id, "attributes": {"job.status": {"field": "status"}}},
                     "metrics": [{"type": "counter", "name": format!("{id}.finished"),
                                  "unit": "{job}", "value": 1}]}}}]}]});
    json!({
        "serviceName": service, "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": expected, "document": document.to_string(),
        "operations": [{"kind": "addObservation", "observationId": id}],
    })
}

fn draft_request(body: &Value) -> CreateDraftRequest {
    create_draft(Some(body)).unwrap()
}

fn publisher(key_id: &str) -> Publisher {
    Publisher {
        actor: ObservationActor::key(key_id),
        key_id: key_id.into(),
        api_key: false,
        restriction: None,
    }
}

fn request(expected: i64) -> struct_api::observations::request::CreateDraftRequest {
    create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": expected, "document": DOCUMENT,
        "operations": [{"kind": "addObservation", "observationId": "job.done"}],
    })))
    .unwrap()
}

fn code(result: Result<impl std::fmt::Debug, Failure>) -> String {
    let error = refusal(result);
    format!("{} {}", error.status.as_u16(), error.code)
}

/// The refusal a call answered with; its answer's body is made from it alone.
fn refusal(result: Result<impl std::fmt::Debug, Failure>) -> ObservationError {
    match result {
        Err(Failure::Observation(error)) => error,
        other => panic!("not refused: {other:?}"),
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn observations_withheld_are_refused() {
    let db = Database::create("obs_withheld").await;
    let surroundings = Arc::new(Elsewhere::default());
    let observations = db.observations(surroundings.clone());
    let actor = ObservationActor::key("publisher");
    let draft = observations
        .create_draft(&actor, &request(0))
        .await
        .unwrap();

    // A refused key can't publish.
    assert_eq!(
        code(observations.publish(&publisher("revoked"), &draft.id).await),
        "403 publication_forbidden"
    );
    assert!(surroundings
        .take()
        .contains(&"key revoked observations:publish".to_owned()));

    // Surroundings withhold Observations.
    db.withhold(true).await;
    surroundings.take();

    assert_eq!(
        observations.switch_refusal().await.unwrap(),
        Some("observations_turned_off")
    );
    assert_eq!(surroundings.take(), ["withheld lock=false"]);
    assert_eq!(
        refusal(
            observations
                .start_preview(&publisher("publisher"), &draft.id, 120, Utc::now())
                .await
        )
        .code,
        "observations_turned_off"
    );
    assert!(surroundings
        .take()
        .contains(&"withheld lock=false".to_owned()));
    assert_eq!(
        refusal(
            observations
                .publish(&publisher("publisher"), &draft.id)
                .await
        )
        .code,
        "observations_turned_off"
    );
    let calls = surroundings.take();
    assert!(
        calls.contains(&"key publisher observations:publish".to_owned())
            && calls.contains(&"withheld lock=true".to_owned()),
        "{calls:?}"
    );

    // What only stops capture still publishes while withheld.
    db.withhold(false).await;
    observations
        .publish(&publisher("publisher"), &draft.id)
        .await
        .unwrap();
    db.withhold(true).await;
    let stop = create_draft(Some(&json!({
        "serviceName": "checkout", "environment": "production", "target": {"kind": "baseline"},
        "expectedTargetRevision": 1,
        "operations": [{"kind": "stopObservation", "observationId": "job.done"}],
    })))
    .unwrap();
    let stop = observations.create_draft(&actor, &stop).await.unwrap();
    surroundings.take();
    observations
        .publish(&publisher("publisher"), &stop.id)
        .await
        .unwrap();
    assert!(surroundings
        .take()
        .contains(&"withheld lock=true".to_owned()));

    // Nothing withheld: nothing refused.
    db.withhold(false).await;
    assert_eq!(observations.switch_refusal().await.unwrap(), None);
    assert_eq!(db.count("struct.keys").await, 0);
    db.finish().await;
}

// ── Withholding takes turns with publication ──

/// The locked read of withholding, as a session waiting on it sees the publication that made it.
const LOCKED_READ: &str =
    "idle in transaction: SELECT withheld FROM elsewhere.withholding WHERE id = 1 FOR SHARE";

/// Publish `draft_id` with the permitted key, in a task of its own.
fn publishing(
    observations: &Arc<Observations>,
    draft_id: &str,
) -> tokio::task::JoinHandle<Result<i64, Failure>> {
    let (observations, draft_id) = (observations.clone(), draft_id.to_owned());
    tokio::spawn(async move {
        observations
            .publish(&publisher("publisher"), &draft_id)
            .await
            .map(|receipt| receipt.publication_revision)
    })
}

/// Wait until a locked read of withholding stops at its pause. A publication that does not read
/// it under its lock never comes: that fails here instead of waiting forever.
async fn arrived(entered: &Notify) {
    tokio::time::timeout(Duration::from_secs(30), entered.notified())
        .await
        .expect("no locked read of withholding came to the pause");
}

/// Run `sql` beside the store, in a task of its own: the rows it changed.
fn beside(db: &Database, sql: &'static str) -> tokio::task::JoinHandle<u64> {
    let admin = db.admin.clone();
    tokio::spawn(async move {
        sqlx::query(sql)
            .execute(&admin)
            .await
            .unwrap()
            .rows_affected()
    })
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_change_that_withholds_waits_for_the_publication_that_read_it() {
    let db = Database::create("obs_withheld_turns").await;
    let surroundings = Arc::new(Elsewhere::default());
    let observations = Arc::new(db.observations(surroundings.clone()));
    db.withhold(false).await;
    let actor = ObservationActor::key("publisher");
    let draft = observations
        .create_draft(&actor, &draft_request(&adding("checkout", 0, "job.done")))
        .await
        .unwrap();

    // The publication stops after its locked read of withholding, which says no. A change to yes
    // waits on the row that read locked, and is made only once the publication has committed.
    let (entered, release) = surroundings.pause_next();
    let publication = publishing(&observations, &draft.id);
    arrived(&entered).await;
    let change = beside(&db, WITHHOLD);
    let blockers = db.waits(WITHHOLD).await;
    assert_eq!(db.sessions(&blockers).await, [LOCKED_READ]);
    assert!(!change.is_finished() && !publication.is_finished());
    release.notify_one();
    assert_eq!(publication.await.unwrap().unwrap(), 1);
    assert_eq!(change.await.unwrap(), 1);
    let calls = surroundings.take();
    assert!(
        calls.contains(&"withheld lock=true".to_owned()),
        "{calls:?}"
    );

    // The change committed first: the next publication is refused as with the switch off, and
    // writes no publication, outbox entry, membership or revision.
    let next = observations
        .create_draft(&actor, &draft_request(&adding("checkout", 1, "job.other")))
        .await
        .unwrap();
    let before = db.written().await;
    assert_eq!(
        code(
            observations
                .publish(&publisher("publisher"), &next.id)
                .await
        ),
        "409 observations_turned_off"
    );
    assert_eq!(db.written().await, before);
    assert!(db.held().await.is_empty());
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn withholding_kept_nowhere_yet_is_made_and_locked_by_the_first_publication() {
    let db = Database::create("obs_withheld_first").await;
    let surroundings = Arc::new(Elsewhere::default());
    // The second first reader waits on the first's row for as long as the test holds the first:
    // its lock timeout is long enough that only the pause decides when it goes on.
    let observations = Arc::new(db.observations_with(surroundings.clone(), 30_000));
    let actor = ObservationActor::key("publisher");
    let checkout = observations
        .create_draft(&actor, &draft_request(&adding("checkout", 0, "job.done")))
        .await
        .unwrap();
    let billing = observations
        .create_draft(&actor, &draft_request(&adding("billing", 0, "job.done")))
        .await
        .unwrap();
    assert_eq!(db.count("elsewhere.withholding").await, 0);

    // Two first readers, publishing two scopes: the first makes the row and locks it; the second
    // waits on that insert, then reads what the first kept. Both publish.
    let (entered, release) = surroundings.pause_next();
    let first = publishing(&observations, &checkout.id);
    arrived(&entered).await;
    let second = publishing(&observations, &billing.id);
    let blockers = db.waits(GUARD).await;
    assert_eq!(db.sessions(&blockers).await, [LOCKED_READ]);
    release.notify_one();
    assert_eq!(first.await.unwrap().unwrap(), 1);
    assert_eq!(second.await.unwrap().unwrap(), 1);
    assert_eq!(db.count("elsewhere.withholding").await, 1);

    // Nothing kept again: the first change that withholds waits for the publication that made the
    // row, and refuses the next one.
    sqlx::query("DELETE FROM elsewhere.withholding")
        .execute(&db.admin)
        .await
        .unwrap();
    let next = observations
        .create_draft(&actor, &draft_request(&adding("checkout", 1, "job.other")))
        .await
        .unwrap();
    let (entered, release) = surroundings.pause_next();
    let publication = publishing(&observations, &next.id);
    arrived(&entered).await;
    let change = beside(&db, WITHHOLD_FIRST);
    let blockers = db.waits(WITHHOLD_FIRST).await;
    assert_eq!(db.sessions(&blockers).await, [LOCKED_READ]);
    assert!(!change.is_finished());
    release.notify_one();
    assert_eq!(publication.await.unwrap().unwrap(), 2);
    assert_eq!(change.await.unwrap(), 1);
    let last = observations
        .create_draft(&actor, &draft_request(&adding("checkout", 2, "job.third")))
        .await
        .unwrap();
    let before = db.written().await;
    assert_eq!(
        code(
            observations
                .publish(&publisher("publisher"), &last.id)
                .await
        ),
        "409 observations_turned_off"
    );
    assert_eq!(db.written().await, before);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_preview_withheld_after_its_first_check_is_refused_by_its_publication() {
    let db = Database::create("obs_withheld_preview").await;
    let surroundings = Arc::new(Elsewhere::default());
    db.withhold(false).await;
    // Withheld between the start's first check, which passes, and its publication.
    let hook: PreviewAttemptHook = {
        let admin = db.admin.clone();
        Arc::new(move |attempt| {
            let admin = admin.clone();
            Box::pin(async move {
                if attempt == 1 {
                    sqlx::query(WITHHOLD).execute(&admin).await.unwrap();
                }
            })
        })
    };
    let observations = db
        .observations(surroundings.clone())
        .with_preview_attempt_hook(hook);
    let draft = observations
        .create_draft(
            &ObservationActor::key("publisher"),
            &draft_request(&adding("checkout", 0, "job.done")),
        )
        .await
        .unwrap();
    surroundings.take();
    let before = db.written().await;
    assert_eq!(
        code(
            observations
                .start_preview(&publisher("publisher"), &draft.id, 120, Utc::now())
                .await
        ),
        "409 observations_turned_off"
    );
    let calls = surroundings.take();
    let first = calls.iter().position(|call| call == "withheld lock=false");
    let locked = calls.iter().position(|call| call == "withheld lock=true");
    assert!(
        matches!((first, locked), (Some(first), Some(locked)) if first < locked),
        "{calls:?}"
    );
    // No preview overlay, publication or outbox entry: only the preview's counting draft is kept.
    assert_eq!(db.written().await, before);
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_publication_held_on_withholding_past_its_lock_timeout_is_busy_and_a_retry_publishes() {
    let db = Database::create("obs_withheld_busy").await;
    let surroundings = Arc::new(Elsewhere::default());
    let observations = db.observations_with(surroundings.clone(), 300);
    db.withhold(false).await;
    let draft = observations
        .create_draft(
            &ObservationActor::key("publisher"),
            &draft_request(&adding("checkout", 0, "job.done")),
        )
        .await
        .unwrap();
    let before = db.written().await;

    // Something beside the store holds the row longer than the publication waits for a lock.
    let mut holder = db.admin.begin().await.unwrap();
    sqlx::query("SELECT withheld FROM elsewhere.withholding WHERE id = 1 FOR UPDATE")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    surroundings.take();
    assert_eq!(
        code(
            observations
                .publish(&publisher("publisher"), &draft.id)
                .await
        ),
        "503 publication_busy"
    );
    // It waited in its locked read of withholding (then looked, under no lock of withholding's,
    // for a receipt of the same draft published meanwhile).
    let calls = surroundings.take();
    assert!(
        calls.contains(&"withheld lock=true".to_owned()),
        "{calls:?}"
    );
    assert_eq!(db.written().await, before);

    // Once it lets go, the same draft publishes.
    holder.rollback().await.unwrap();
    let receipt = observations
        .publish(&publisher("publisher"), &draft.id)
        .await
        .unwrap();
    assert_eq!(receipt.publication_revision, 1);
    assert!(db.held().await.is_empty());
    db.finish().await;
}

// ── The routes ──

/// The headers of an SDK the server approves.
const CLIENT: [(&str, &str); 3] = [
    ("X-Struct-Client", "struct-sdk-python/0.6.0"),
    ("X-Struct-Native", "struct-sdk-native/0.1.13; module=0.1.13"),
    (
        "X-Struct-Capabilities",
        "config:struct-config/1 artifact:sil-definition/1 native:cpython312 remote-disable",
    ),
];

/// A server over the store with these surroundings, its keys in memory: the administrator key
/// [`ADMIN_KEY`], which the surroundings let publish.
async fn server(db: &Database, surroundings: Arc<Elsewhere>) -> App {
    server_with_observations(db, db.observations(surroundings)).await
}

async fn server_with_observations(db: &Database, observations: Observations) -> App {
    let store = Arc::new(MemoryStore::new());
    ensure_admin_key(
        store.as_ref(),
        &SystemClock,
        AdminKeySource::Given(ADMIN_KEY.into()),
    )
    .await
    .unwrap();
    for key in store.keys() {
        sqlx::query("INSERT INTO elsewhere.publishers VALUES ($1, true)")
            .bind(&key.id)
            .execute(&db.admin)
            .await
            .unwrap();
    }
    App::new(AppParts {
        store,
        clock: Arc::new(SystemClock),
        signing_secret: SigningSecret::generate("k1").unwrap(),
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_observations(observations)
}

/// `method` `path` (with its query) as the holder of `key` sends it, with `json` and `headers`.
async fn call(
    app: &App,
    method: &str,
    path: &str,
    key: &str,
    json: Option<Value>,
    headers: &[(&str, &str)],
) -> Answer {
    let (path, query) = match path.split_once('?') {
        Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
        None => (path.to_owned(), None),
    };
    let request = CaseRequest {
        method: method.into(),
        path,
        query,
        headers: headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        json,
        body: None,
    };
    let routes = router(InstallationKeys::new(app.clone()), Limits::default());
    send(&routes, &request, Some(format!("Bearer {key}")))
        .await
        .unwrap()
}

/// An answer's status and its refusal's code (empty when it has none).
fn answered(answer: &Answer) -> (u16, String) {
    let code = answer
        .json()
        .and_then(|body| body["detail"]["code"].as_str().map(str::to_owned))
        .unwrap_or_default();
    (answer.status, code)
}

fn text(answer: &Answer) -> String {
    String::from_utf8_lossy(&answer.body).into_owned()
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn only_approved_rust_polls_record_a_runtime_and_a_failed_write_is_retried() {
    let db = Database::create("obs_rust_polls").await;
    let mut config = ObservationsConfig::default();
    config.client_policy.clients.insert(
        "struct-sdk-rust".into(),
        ClientRule {
            min_version: Some("1.0.0".into()),
            private_builds: Some(PrivateBuildRule::default()),
            ..ClientRule::default()
        },
    );
    let store = PgObservations::new(db.pool.clone(), schema())
        .with_surroundings(Arc::new(Elsewhere::default()));
    let app = server_with_observations(&db, Observations::new(Arc::new(store), config)).await;
    let key = call(
        &app,
        "POST",
        "/api/ingest-keys/",
        ADMIN_KEY,
        Some(json!({"name": "sdk"})),
        &[],
    )
    .await;
    assert_eq!(key.status, 200);
    let ingest = key.json().unwrap()["token"].as_str().unwrap().to_owned();
    let config = "/api/observations/runtime/config?service=checkout&environment=production";
    let release = [("X-Struct-Client", "struct-sdk-rust/1.0.0")];
    let private = [("X-Struct-Client", "struct-sdk-rust/0.0.0-dev.12")];
    let old = [("X-Struct-Client", "struct-sdk-rust/0.9.9")];
    db.admin
        .execute("ALTER TABLE struct.observation_client_runtimes ADD CONSTRAINT deny_write CHECK (false)")
        .await
        .unwrap();
    let first = call(&app, "GET", config, &ingest, None, &release).await;
    assert_eq!(first.status, 200);
    let body = first.json().unwrap();
    assert_eq!(body["kind"], "full");
    let artifact = format!(
        "/api/observations/runtime/artifacts/{}?service=checkout&environment=production",
        body["result"]["artifactId"].as_str().unwrap()
    );
    assert_eq!(db.count("struct.observation_client_runtimes").await, 0);
    db.admin
        .execute("ALTER TABLE struct.observation_client_runtimes DROP CONSTRAINT deny_write")
        .await
        .unwrap();
    for (withheld, headers, code) in [
        (false, &old, "client_not_approved"),
        (true, &release, "observations_turned_off"),
    ] {
        db.withhold(withheld).await;
        let poll = call(&app, "GET", config, &ingest, None, headers).await;
        assert_eq!(poll.status, 200);
        let disabled = poll.json().unwrap();
        assert_eq!(disabled["kind"], "disabled");
        assert_eq!(disabled["reason"]["code"], code);
        let package = call(&app, "GET", &artifact, &ingest, None, headers).await;
        assert_eq!(answered(&package), (403, code.into()));
        assert_eq!(db.count("struct.observation_client_runtimes").await, 0);
    }
    db.withhold(false).await;
    for headers in [&release, &private, &private] {
        let poll = call(&app, "GET", config, &ingest, None, headers).await;
        assert_eq!(poll.status, 200);
        let full = poll.json().unwrap();
        assert_eq!(full["kind"], "full");
        assert_eq!(full["result"], body["result"]);
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT service, environment, runtime FROM struct.observation_client_runtimes",
        )
        .fetch_all(&db.admin)
        .await
        .unwrap();
        assert_eq!(
            rows,
            [("checkout".into(), "production".into(), "rust".into())]
        );
        let package = call(&app, "GET", &artifact, &ingest, None, headers).await;
        assert_eq!(package.status, 200);
    }
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn the_routes_refuse_while_withheld_and_answer_a_failing_read_of_it_with_their_errors() {
    let db = Database::create("obs_withheld_routes").await;
    let surroundings = Arc::new(Elsewhere::default());
    let app = server(&db, surroundings.clone()).await;
    db.withhold(false).await;

    // Checkout's configuration in production, published and built, and an ingest key for an SDK.
    let draft = call(
        &app,
        "POST",
        "/api/observations/drafts",
        ADMIN_KEY,
        Some(adding("checkout", 0, "job.done")),
        &[],
    )
    .await;
    assert_eq!(draft.status, 201, "{}", text(&draft));
    let draft_id = draft.json().unwrap()["id"].as_str().unwrap().to_owned();
    let published = call(
        &app,
        "POST",
        &format!("/api/observations/drafts/{draft_id}/publish"),
        ADMIN_KEY,
        None,
        &[],
    )
    .await;
    assert_eq!(published.status, 200, "{}", text(&published));
    app.observations().unwrap().builder().drain().await;
    let key = call(
        &app,
        "POST",
        "/api/ingest-keys/",
        ADMIN_KEY,
        Some(json!({"name": "sdk"})),
        &[],
    )
    .await;
    assert_eq!(key.status, 200, "{}", text(&key));
    let ingest = key.json().unwrap()["token"].as_str().unwrap().to_owned();
    let config = "/api/observations/runtime/config?service=checkout&environment=production";
    let delivered = call(&app, "GET", config, &ingest, None, &CLIENT).await;
    assert_eq!(delivered.status, 200, "{}", text(&delivered));
    let descriptor = delivered.json().unwrap();
    assert_eq!(descriptor["kind"], "full", "{descriptor}");
    let artifact = format!(
        "/api/observations/runtime/artifacts/{}?service=checkout&environment=production",
        descriptor["result"]["artifactId"].as_str().unwrap()
    );
    let package = call(&app, "GET", &artifact, &ingest, None, &CLIENT).await;
    assert_eq!(package.status, 200, "{}", text(&package));
    assert_eq!(
        package.body.len() as u64,
        descriptor["compressedBytes"].as_u64().unwrap()
    );

    // Withheld, the stored switch on: the disabled descriptor, and no package.
    db.withhold(true).await;
    let disabled = call(&app, "GET", config, &ingest, None, &CLIENT).await;
    assert_eq!(disabled.status, 200, "{}", text(&disabled));
    let disabled = disabled.json().unwrap();
    assert_eq!(disabled["kind"], "disabled", "{disabled}");
    assert_eq!(disabled["reason"]["code"], "observations_turned_off");
    let refused = call(&app, "GET", &artifact, &ingest, None, &CLIENT).await;
    assert_eq!(answered(&refused), (403, "observations_turned_off".into()));
    assert_eq!(
        refused
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );

    // Withheld no more: the same configuration, and the same package.
    db.withhold(false).await;
    let again = call(&app, "GET", config, &ingest, None, &CLIENT).await;
    assert_eq!(again.status, 200, "{}", text(&again));
    assert_eq!(again.json().unwrap()["result"], descriptor["result"]);
    let package_again = call(&app, "GET", &artifact, &ingest, None, &CLIENT).await;
    assert_eq!(package_again.status, 200);
    assert_eq!(package_again.body, package.body);

    // A read of withholding that fails, its table gone: each route answers its own error, nothing
    // is written, and no session is left in a transaction or waiting on a lock.
    let next = call(
        &app,
        "POST",
        "/api/observations/drafts",
        ADMIN_KEY,
        Some(adding("checkout", 1, "job.other")),
        &[],
    )
    .await;
    assert_eq!(next.status, 201, "{}", text(&next));
    let next_id = next.json().unwrap()["id"].as_str().unwrap().to_owned();
    let preview = format!("/api/observations/drafts/{next_id}/preview");
    let publish = format!("/api/observations/drafts/{next_id}/publish");
    sqlx::query("ALTER TABLE elsewhere.withholding RENAME TO withholding_gone")
        .execute(&db.admin)
        .await
        .unwrap();
    let before = db.written().await;
    let drafts = db.count("struct.observation_drafts").await;
    let failed = [
        call(&app, "GET", config, &ingest, None, &CLIENT).await,
        call(&app, "GET", &artifact, &ingest, None, &CLIENT).await,
        call(
            &app,
            "POST",
            &preview,
            ADMIN_KEY,
            Some(json!({"durationSeconds": 120})),
            &[],
        )
        .await,
        call(&app, "POST", &publish, ADMIN_KEY, None, &[]).await,
    ];
    let answers: Vec<(u16, String)> = failed.iter().map(answered).collect();
    assert_eq!(
        answers,
        [
            (503, "configuration_unavailable".to_owned()),
            (503, "configuration_unavailable".to_owned()),
            (500, String::new()),
            (503, "configuration_store_unavailable".to_owned()),
        ],
        "{:?}",
        failed.iter().map(text).collect::<Vec<_>>()
    );
    assert_eq!(db.written().await, before);
    assert_eq!(db.count("struct.observation_drafts").await, drafts);
    assert_eq!(db.held().await, Vec::<String>::new());

    // The table back: the SDK's routes deliver, the preview starts and the draft publishes.
    sqlx::query("ALTER TABLE elsewhere.withholding_gone RENAME TO withholding")
        .execute(&db.admin)
        .await
        .unwrap();
    let restored = call(&app, "GET", config, &ingest, None, &CLIENT).await;
    assert_eq!(restored.status, 200, "{}", text(&restored));
    assert_eq!(restored.json().unwrap()["kind"], "full");
    assert_eq!(
        call(&app, "GET", &artifact, &ingest, None, &CLIENT)
            .await
            .status,
        200
    );
    let started = call(
        &app,
        "POST",
        &preview,
        ADMIN_KEY,
        Some(json!({"durationSeconds": 120})),
        &[],
    )
    .await;
    assert_eq!(started.status, 200, "{}", text(&started));
    let preview_revision = started.json().unwrap()["publication"]["publicationRevision"]
        .as_i64()
        .unwrap();
    let published = call(&app, "POST", &publish, ADMIN_KEY, None, &[]).await;
    assert_eq!(published.status, 200, "{}", text(&published));
    assert_eq!(
        published.json().unwrap()["publicationRevision"],
        preview_revision + 1
    );
    db.finish().await;
}

// ── A draft's admission ──

/// Surroundings that admit every draft as `.0` says, and let every key publish.
struct Admitting(DraftAdmission);

#[async_trait]
impl Surroundings for Admitting {
    async fn key_permits(
        &self,
        _tx: &mut PgConnection,
        _key_id: &str,
        _api_key_scope: &str,
        _now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        Ok(true)
    }

    async fn draft_admission(&self, _tx: &mut PgConnection) -> sqlx::Result<DraftAdmission> {
        Ok(self.0)
    }
}

/// A draft's admission is asked in the transaction that writes its first scope. Refused, the draft
/// answers 403 `publication_forbidden` and no scope is written. Locked, the scope and the draft are
/// written by that one transaction. Ordinary, the scope commits first, as the installation's
/// tables have it.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn the_surroundings_admit_a_draft_in_the_transaction_of_its_first_scope() {
    let db = Database::create("obs_admission").await;
    let admitted = |admission| {
        let store = PgObservations::new(db.pool.clone(), schema())
            .with_surroundings(Arc::new(Admitting(admission)));
        Observations::new(Arc::new(store), ObservationsConfig::default())
    };
    let actor = ObservationActor::key("publisher");
    let draft = |service: &str| draft_request(&adding(service, 0, "job.done"));
    // Whether the draft's row and its scope's were written by one transaction.
    let together = |draft_id: String| {
        sqlx::query_scalar::<_, bool>(
            "SELECT s.xmin::text = d.xmin::text FROM struct.observation_drafts d \
             JOIN struct.observation_scopes s ON s.id = d.scope_id WHERE d.id = $1",
        )
        .bind(draft_id)
        .fetch_one(&db.admin)
    };

    let refused = admitted(DraftAdmission::Forbidden)
        .create_draft(&actor, &draft("refused"))
        .await;
    assert_eq!(code(refused), "403 publication_forbidden");
    assert_eq!(db.count("struct.observation_scopes").await, 0);
    assert_eq!(db.count("struct.observation_drafts").await, 0);

    let locked = admitted(DraftAdmission::Locked)
        .create_draft(&actor, &draft("locked"))
        .await
        .unwrap();
    assert!(together(locked.id).await.unwrap());

    let ordinary = admitted(DraftAdmission::Ordinary)
        .create_draft(&actor, &draft("ordinary"))
        .await
        .unwrap();
    assert!(!together(ordinary.id).await.unwrap());
    assert!(db.held().await.is_empty());
    db.finish().await;
}

// ── A draft admitted under a lock ──

/// The read of Ada's authorization that admits her drafts, as the session holding it shows it.
const AUTHORIZED: &str = "SELECT granted FROM elsewhere.authorizations WHERE id = 'ada' FOR SHARE";
/// Something beside the store revokes Ada's authorization.
const REVOKE: &str = "UPDATE elsewhere.authorizations SET granted = false WHERE id = 'ada'";
/// How the statement that writes a draft starts.
const DRAFT_INSERT: &str = "INSERT INTO observation_drafts ";
/// How the statement that writes a scope starts.
const SCOPE_INSERT: &str = "INSERT INTO observation_scopes ";

/// Surroundings that admit a draft under a lock on Ada's authorization, a row of
/// `elsewhere.authorizations`: the draft's transaction reads it `FOR SHARE`, waiting
/// `lock_timeout_ms` at most for any lock from then on, and the draft is admitted under that lock
/// while the row grants ([`DraftAdmission::Locked`]), else refused. Every key may publish. While
/// `failing`, the read fails. The next admission can be held once it has its lock.
struct Authorizing {
    lock_timeout_ms: u64,
    failing: AtomicBool,
    pause: Mutex<Option<Pause>>,
}

impl Authorizing {
    fn new(lock_timeout_ms: u64) -> Arc<Authorizing> {
        Arc::new(Authorizing {
            lock_timeout_ms,
            failing: AtomicBool::new(false),
            pause: Mutex::default(),
        })
    }

    /// Hold the next admission once it has read and locked Ada's authorization.
    fn pause_next(&self) -> (Arc<Notify>, Arc<Notify>) {
        hold_next(&self.pause)
    }
}

#[async_trait]
impl Surroundings for Authorizing {
    async fn key_permits(
        &self,
        _tx: &mut PgConnection,
        _key_id: &str,
        _api_key_scope: &str,
        _now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        Ok(true)
    }

    async fn draft_admission(&self, tx: &mut PgConnection) -> sqlx::Result<DraftAdmission> {
        sqlx::query("SELECT set_config('lock_timeout', $1, true)")
            .persistent(false)
            .bind(format!("{}ms", self.lock_timeout_ms))
            .execute(&mut *tx)
            .await?;
        let read = if self.failing.load(Ordering::SeqCst) {
            "SELECT granted FROM elsewhere.no_such_table WHERE id = 'ada' FOR SHARE"
        } else {
            AUTHORIZED
        };
        let granted: Option<bool> = sqlx::query_scalar(read)
            .persistent(false)
            .fetch_optional(&mut *tx)
            .await?;
        let pause = self.pause.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
        Ok(if granted == Some(true) {
            DraftAdmission::Locked
        } else {
            DraftAdmission::Forbidden
        })
    }
}

/// The Observation services over `pool` with these surroundings, building packages only when asked.
fn admitted_by(pool: &PgPool, surroundings: Arc<dyn Surroundings>) -> Observations {
    let store = PgObservations::new(pool.clone(), schema()).with_surroundings(surroundings);
    Observations::new(
        Arc::new(store),
        ObservationsConfig {
            build_in_background: false,
            ..ObservationsConfig::default()
        },
    )
}

/// Create the draft `body` describes, as the key `publisher`, in a task of its own: its ID.
fn drafting(
    observations: &Arc<Observations>,
    body: Value,
) -> tokio::task::JoinHandle<Result<String, Failure>> {
    let observations = observations.clone();
    tokio::spawn(async move {
        observations
            .create_draft(&ObservationActor::key("publisher"), &draft_request(&body))
            .await
            .map(|draft| draft.id)
    })
}

/// Hold every write of a draft beside the store, until the transaction returned ends.
async fn holding_draft_writes(db: &Database) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut holder = db.admin.begin().await.unwrap();
    sqlx::query("LOCK TABLE struct.observation_drafts IN SHARE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    holder
}

/// The length of the list `name` in what [`Database::drafted`] read.
fn listed(drafted: &Value, name: &str) -> usize {
    drafted[name].as_array().unwrap().len()
}

/// A draft admitted under a lock on its caller's authorization keeps that lock until it is written:
/// a revocation waits while the draft's session holds the authorization, and still waits once that
/// session has written the scope and the definition and waits to write the draft; it goes on when
/// the draft has committed. Revoked first, the next draft is refused 403 `publication_forbidden`
/// and writes no scope, definition or draft. Both hold for a first draft, which makes its scope,
/// and for a draft of a scope that exists, which leaves the scope's row as it was.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_revocation_waits_for_the_draft_admitted_under_its_lock_and_refuses_the_next() {
    let db = Database::create("obs_admission_revoked").await;
    let surroundings = Authorizing::new(30_000);
    let observations = Arc::new(admitted_by(&db.pool, surroundings.clone()));
    let actor = ObservationActor::key("publisher");
    for (id, first) in [("job.done", true), ("job.other", false)] {
        let before = db.drafted().await;
        let writes = holding_draft_writes(&db).await;
        let (entered, release) = surroundings.pause_next();
        let draft = drafting(&observations, adding("checkout", 0, id));
        arrived(&entered).await;
        let revocation = beside(&db, REVOKE);
        let blockers = db.waits(REVOKE).await;
        assert_eq!(
            db.sessions(&blockers).await,
            [format!("idle in transaction: {AUTHORIZED}")]
        );
        assert_eq!(db.authorization_holders().await, blockers);

        release.notify_one();
        let (writer, _) = db.waiting(DRAFT_INSERT).await;
        assert_eq!([writer], blockers.as_slice());
        assert_eq!(db.waits(REVOKE).await, blockers);
        assert!(!revocation.is_finished() && !draft.is_finished());
        writes.rollback().await.unwrap();
        draft.await.unwrap().unwrap();
        assert_eq!(revocation.await.unwrap(), 1);
        let after = db.drafted().await;
        assert_eq!(listed(&after, "drafts"), listed(&before, "drafts") + 1);
        assert_eq!(
            listed(&after, "definitions"),
            listed(&before, "definitions") + 1
        );
        if first {
            assert_eq!(listed(&after, "scopes"), 1);
        } else {
            assert_eq!(after["scopes"], before["scopes"]);
        }

        for (service, id) in [("checkout", "job.third"), ("billing", "job.done")] {
            let refused = observations
                .create_draft(&actor, &draft_request(&adding(service, 0, id)))
                .await;
            assert_eq!(code(refused), "403 publication_forbidden", "{service}");
        }
        assert_eq!(db.drafted().await, after);
        db.authorize(true).await;
    }
    assert!(db.held().await.is_empty());
    assert!(db.authorization_holders().await.is_empty());
    db.finish().await;
}

/// Two first drafts of one scope admitted under the same authorization, offering the same
/// definition: the second waits for the scope the first is writing, both are written, sharing one
/// scope and one definition, and neither deadlocks. Both hold the authorization while they are
/// written, so a revocation waits for them.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn first_drafts_admitted_together_share_one_scope_and_their_definition() {
    let db = Database::create("obs_admission_together").await;
    let observations = Arc::new(admitted_by(&db.pool, Authorizing::new(30_000)));
    let body = adding("checkout", 0, "job.done");
    let writes = holding_draft_writes(&db).await;
    let first = drafting(&observations, body.clone());
    let (first_session, _) = db.waiting(DRAFT_INSERT).await;
    let second = drafting(&observations, body);
    let (second_session, waits_for) = db.waiting(SCOPE_INSERT).await;
    assert_eq!(waits_for, [first_session]);
    // The revocation waits for the holders of the row one at a time, and both hold it.
    let revocation = beside(&db, REVOKE);
    let blockers = db.waits(REVOKE).await;
    let mut both = vec![first_session, second_session];
    both.sort();
    assert!(
        blockers.iter().all(|session| both.contains(session)),
        "{blockers:?}"
    );
    assert_eq!(db.authorization_holders().await, both);

    writes.rollback().await.unwrap();
    let ids = [
        first.await.unwrap().unwrap(),
        second.await.unwrap().unwrap(),
    ];
    assert_eq!(revocation.await.unwrap(), 1);
    let drafted = db.drafted().await;
    assert_eq!(
        (
            listed(&drafted, "scopes"),
            listed(&drafted, "definitions"),
            listed(&drafted, "drafts")
        ),
        (1, 1, 2)
    );
    let scopes: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT scope_id) FROM struct.observation_drafts WHERE id = ANY($1)",
    )
    .bind(&ids[..])
    .fetch_one(&db.admin)
    .await
    .unwrap();
    assert_eq!(scopes, 1);
    assert!(db.held().await.is_empty());
    assert!(db.authorization_holders().await.is_empty());
    db.finish().await;
}

/// A preview's counting copy is a draft too: it is admitted under the lock, which a revocation
/// waits for until the copy is written. Revoked first, a preview's start is refused 403
/// `publication_forbidden` and writes no draft, definition, overlay or publication.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_preview_s_counting_copy_is_admitted_under_the_lock_and_refused_once_revoked() {
    let db = Database::create("obs_admission_preview").await;
    let surroundings = Authorizing::new(30_000);
    let observations = Arc::new(admitted_by(&db.pool, surroundings.clone()));
    let actor = ObservationActor::key("publisher");
    let mut sources = Vec::new();
    for service in ["checkout", "billing"] {
        let draft = observations
            .create_draft(&actor, &draft_request(&adding(service, 0, "job.done")))
            .await
            .unwrap();
        sources.push(draft.id);
    }

    let writes = holding_draft_writes(&db).await;
    let (entered, release) = surroundings.pause_next();
    let preview = {
        let (observations, source) = (observations.clone(), sources[0].clone());
        tokio::spawn(async move {
            observations
                .start_preview(&publisher("publisher"), &source, 120, Utc::now())
                .await
                .map(|preview| preview.preview_id)
        })
    };
    arrived(&entered).await;
    let revocation = beside(&db, REVOKE);
    let blockers = db.waits(REVOKE).await;
    assert_eq!(
        db.sessions(&blockers).await,
        [format!("idle in transaction: {AUTHORIZED}")]
    );
    release.notify_one();
    let (writer, _) = db.waiting(DRAFT_INSERT).await;
    assert_eq!([writer], blockers.as_slice());
    assert_eq!(db.waits(REVOKE).await, blockers);
    assert!(!revocation.is_finished() && !preview.is_finished());
    writes.rollback().await.unwrap();
    preview.await.unwrap().unwrap();
    assert_eq!(revocation.await.unwrap(), 1);

    let (drafted, written) = (db.drafted().await, db.written().await);
    let refused = observations
        .start_preview(&publisher("publisher"), &sources[1], 120, Utc::now())
        .await;
    assert_eq!(code(refused), "403 publication_forbidden");
    assert_eq!((db.drafted().await, db.written().await), (drafted, written));
    assert!(db.held().await.is_empty());
    assert!(db.authorization_holders().await.is_empty());
    db.finish().await;
}

/// The status a refused call answered with.
fn status(result: Result<impl std::fmt::Debug, Failure>) -> u16 {
    match result {
        Err(failure) => failure.into_response().status().as_u16(),
        Ok(answer) => panic!("not refused: {answer:?}"),
    }
}

/// A draft admitted under a lock writes nothing when its admission waits for the authorization past
/// its lock timeout (503 `draft_busy`), when the admission's read fails, when the draft's own write
/// fails after its scope and definition, or when its request is dropped while the lock is held, at
/// the admission or waiting to write the draft: no new scope or definition is left, and a scope
/// that existed is as it was. None leaves a lock or a transaction open, and the next draft is
/// written through the same two connections. An ordinary admission still commits a first scope
/// before the draft is written.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_draft_admitted_under_a_lock_that_fails_or_is_dropped_writes_nothing() {
    let db = Database::create("obs_admission_failures").await;
    let pool = db.test.runner_pool(2).await;
    let quick = Authorizing::new(300);
    let patient = Authorizing::new(30_000);
    let impatient = Arc::new(admitted_by(&pool, quick.clone()));
    let observations = Arc::new(admitted_by(&pool, patient.clone()));
    let actor = ObservationActor::key("publisher");
    observations
        .create_draft(&actor, &draft_request(&adding("checkout", 0, "job.done")))
        .await
        .unwrap();
    for service in ["billing", "checkout"] {
        let body = adding(service, 0, &format!("{service}.next"));
        let before = db.drafted().await;

        let mut holder = db.admin.begin().await.unwrap();
        sqlx::query("SELECT granted FROM elsewhere.authorizations WHERE id = 'ada' FOR UPDATE")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        let busy = impatient.create_draft(&actor, &draft_request(&body)).await;
        assert_eq!(code(busy), "503 draft_busy", "{service}");
        holder.rollback().await.unwrap();
        assert_eq!(db.drafted().await, before, "{service}: lock timeout");

        quick.failing.store(true, Ordering::SeqCst);
        let failed = impatient.create_draft(&actor, &draft_request(&body)).await;
        assert_eq!(status(failed), 500, "{service}");
        quick.failing.store(false, Ordering::SeqCst);
        assert_eq!(db.drafted().await, before, "{service}: failed read");

        db.admin
            .execute("ALTER TABLE struct.observation_drafts ADD CONSTRAINT deny_write CHECK (false) NOT VALID")
            .await
            .unwrap();
        let failed = observations
            .create_draft(&actor, &draft_request(&body))
            .await;
        assert_eq!(status(failed), 500, "{service}");
        db.admin
            .execute("ALTER TABLE struct.observation_drafts DROP CONSTRAINT deny_write")
            .await
            .unwrap();
        assert_eq!(db.drafted().await, before, "{service}: failed write");

        let (entered, _release) = patient.pause_next();
        let dropped = drafting(&observations, body.clone());
        arrived(&entered).await;
        dropped.abort();
        assert!(dropped.await.unwrap_err().is_cancelled());
        assert!(db.held().await.is_empty(), "{service}");
        assert!(db.authorization_holders().await.is_empty(), "{service}");
        assert_eq!(
            db.drafted().await,
            before,
            "{service}: dropped at admission"
        );

        // Dropped while its statement waits: the session goes on holding the lock until that
        // statement ends, then rolls back.
        let writes = holding_draft_writes(&db).await;
        let dropped = drafting(&observations, body.clone());
        let (writer, _) = db.waiting(DRAFT_INSERT).await;
        dropped.abort();
        assert!(dropped.await.unwrap_err().is_cancelled());
        assert_eq!(db.authorization_holders().await, [writer], "{service}");
        writes.rollback().await.unwrap();
        assert!(db.held().await.is_empty(), "{service}");
        assert!(db.authorization_holders().await.is_empty(), "{service}");
        assert_eq!(db.drafted().await, before, "{service}: dropped writing");

        observations
            .create_draft(&actor, &draft_request(&body))
            .await
            .unwrap();
        let after = db.drafted().await;
        assert_eq!(listed(&after, "drafts"), listed(&before, "drafts") + 1);
        assert!(pool.size() <= 2);
    }

    // Admitted as ordinary, a first scope commits before its draft's write fails.
    let ordinary = admitted_by(&pool, Arc::new(Admitting(DraftAdmission::Ordinary)));
    let before = db.drafted().await;
    db.admin
        .execute("ALTER TABLE struct.observation_drafts ADD CONSTRAINT deny_write CHECK (false) NOT VALID")
        .await
        .unwrap();
    let failed = ordinary
        .create_draft(&actor, &draft_request(&adding("search", 0, "search.next")))
        .await;
    assert_eq!(status(failed), 500);
    let after = db.drafted().await;
    assert_eq!(listed(&after, "scopes"), listed(&before, "scopes") + 1);
    assert_eq!(after["drafts"], before["drafts"]);
    assert!(db.held().await.is_empty());
    pool.close().await;
    db.finish().await;
}

// ── An MCP client publishes a draft created for a review ──

/// The publisher the routes make of an MCP client acting for Ada, as a sign-in vouches for it: its
/// credential `mcp-ada` is checked again under the lock, against the surroundings' publishers;
/// under the rules for API keys when `key_rules`.
fn mcp_client(key_rules: bool) -> Publisher {
    Publisher {
        actor: ObservationActor {
            kind: "mcp_client".into(),
            channel: "mcp".into(),
            user_id: Some("ada".into()),
            credential_id: Some("mcp-ada".into()),
            ..ObservationActor::default()
        },
        key_id: "mcp-ada".into(),
        api_key: key_rules,
        restriction: None,
    }
}

/// The ID of a draft the key `publisher` created for Ada's review, from `body`.
async fn reviewed(observations: &Observations, body: Value) -> String {
    reviewed_by(observations, &ObservationActor::key("publisher"), body).await
}

/// The ID of a draft `creator` created for Ada's review, from `body`.
async fn reviewed_by(
    observations: &Observations,
    creator: &ObservationActor,
    body: Value,
) -> String {
    let review = DraftReview {
        requester: Some("ada".into()),
    };
    observations
        .create_reviewed_draft(creator, &draft_request(&body), &review)
        .await
        .unwrap()
        .id
}

/// Set `value` at `path` in a draft's review pin, as another writer of the store may.
async fn repin(db: &Database, draft_id: &str, path: &str, value: Value) {
    sqlx::query(
        "UPDATE struct.observation_drafts \
         SET validation = jsonb_set(validation, ARRAY['agentReview', $2], $3) WHERE id = $1",
    )
    .bind(draft_id)
    .bind(path)
    .bind(value)
    .execute(&db.admin)
    .await
    .unwrap();
}

/// An MCP client acting for a person publishes a draft created for a review once, while the review
/// holds: one publication and one outbox entry, recorded as the MCP client's, and a retry answers
/// the same receipt. A review pinned to another incarnation of the scope, past its deadline, or
/// validated against an earlier head is refused 409 `agent_review_stale`, writing nothing. With its
/// credential revoked it is refused 403 `publication_forbidden`, the retry of what it published
/// included; under the rules for API keys, a draft another actor created is refused before its
/// receipt is looked up.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn an_mcp_client_publishes_a_reviewed_draft_once_while_the_review_and_its_credential_hold() {
    let db = Database::create("obs_mcp_review").await;
    sqlx::query("INSERT INTO elsewhere.publishers VALUES ('mcp-ada', true)")
        .execute(&db.admin)
        .await
        .unwrap();
    let observations = db.observations(Arc::new(Elsewhere::default()));
    let draft = reviewed(&observations, adding("checkout", 0, "job.done")).await;
    let before = db.written().await;
    let receipt = observations
        .publish(&mcp_client(false), &draft)
        .await
        .unwrap();
    let by = receipt.published_by.clone().unwrap();
    assert_eq!(
        (by.kind.as_str(), by.user_id.as_deref()),
        ("mcp_client", Some("ada"))
    );
    let published = db.written().await;
    assert_eq!(
        (published.publications, published.outbox),
        (before.publications + 1, before.outbox + 1)
    );
    let again = observations.publish(&mcp_client(false), &draft).await;
    assert_eq!(again.unwrap(), receipt);
    assert_eq!(db.written().await, published);

    let incarnation = reviewed(&observations, adding("checkout", 1, "job.other")).await;
    repin(
        &db,
        &incarnation,
        "scopeIncarnation",
        json!("scope_inc_replaced"),
    )
    .await;
    let deadline = reviewed(&observations, adding("checkout", 1, "job.third")).await;
    repin(&db, &deadline, "validUntil", json!("2026-01-01T00:00:00Z")).await;
    for stale in [&incarnation, &deadline] {
        let refused = observations.publish(&mcp_client(false), stale).await;
        assert_eq!(code(refused), "409 agent_review_stale");
    }
    assert_eq!(db.written().await, published);
    let head = reviewed(&observations, adding("checkout", 1, "job.fourth")).await;
    let mut overlay = adding("checkout", 0, "job.tried");
    overlay["target"] = json!({"kind": "overlay", "id": "try-1"});
    overlay["completion"] = json!({"expiresAfterSeconds": 3600});
    let overlay = observations
        .create_draft(
            &ObservationActor::key("publisher"),
            &draft_request(&overlay),
        )
        .await
        .unwrap();
    observations
        .publish(&publisher("publisher"), &overlay.id)
        .await
        .unwrap();
    let moved = db.written().await;
    let refused = observations.publish(&mcp_client(false), &head).await;
    assert_eq!(code(refused), "409 agent_review_stale");
    assert_eq!(db.written().await, moved);

    let current = reviewed(&observations, adding("checkout", 1, "job.fifth")).await;
    sqlx::query("UPDATE elsewhere.publishers SET may_publish = false WHERE id = 'mcp-ada'")
        .execute(&db.admin)
        .await
        .unwrap();
    for revoked in [&draft, &current] {
        let refused = observations.publish(&mcp_client(false), revoked).await;
        assert_eq!(code(refused), "403 publication_forbidden");
    }
    assert_eq!(db.written().await, moved);
    sqlx::query("UPDATE elsewhere.publishers SET may_publish = true WHERE id = 'mcp-ada'")
        .execute(&db.admin)
        .await
        .unwrap();
    let refused = observations.publish(&mcp_client(true), &draft).await;
    assert_eq!(code(refused), "403 api_key_observation_draft_not_permitted");
    assert_eq!(db.written().await, moved);
    let receipt = observations
        .publish(&mcp_client(false), &current)
        .await
        .unwrap();
    assert_eq!(receipt.publication_revision, 3);
    db.finish().await;
}

/// An MCP client restricted to its own additions publishes its own draft created for a review once:
/// one publication and one outbox entry, and a retry answers the same receipt. The review opens
/// nothing else to it: a draft another actor created, published or not, an overlay's, one that
/// carries a dependency or an expiry, and one that does more than add are each refused 403
/// `agent_additions_only`, and one that adds back what a publication removed 409
/// `observation_removed`. A refusal writes nothing.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn an_mcp_client_restricted_to_its_own_additions_publishes_only_its_own_reviewed_additions() {
    let db = Database::create("obs_mcp_additions").await;
    sqlx::query("INSERT INTO elsewhere.publishers VALUES ('mcp-ada', true)")
        .execute(&db.admin)
        .await
        .unwrap();
    let observations = db.observations(Arc::new(Elsewhere::default()));
    let restricted = Publisher {
        restriction: Some(Restriction::OwnAdditions),
        ..mcp_client(false)
    };
    let own = &restricted.actor;
    let only = |reason: &str| {
        (
            403,
            "agent_additions_only".to_owned(),
            format!("Struct's agents can only add new baseline observations: {reason}."),
        )
    };
    let refused = async |draft: &str| {
        let error = refusal(observations.publish(&restricted, draft).await);
        (error.status.as_u16(), error.code, error.message)
    };

    let draft = reviewed_by(&observations, own, adding("checkout", 0, "job.done")).await;
    let before = db.written().await;
    let receipt = observations.publish(&restricted, &draft).await.unwrap();
    assert_eq!(receipt.published_by.as_ref(), Some(own));
    let published = db.written().await;
    assert_eq!(
        (published.publications, published.outbox),
        (before.publications + 1, before.outbox + 1)
    );
    let again = observations.publish(&restricted, &draft).await;
    assert_eq!(again.unwrap(), receipt);
    assert_eq!(db.written().await, published);

    let keyed = reviewed(&observations, adding("checkout", 1, "job.keyed")).await;
    let not_its_own = only("the draft was not created by this agent");
    assert_eq!(refused(&keyed).await, not_its_own);
    assert_eq!(db.written().await, published);
    observations
        .publish(&mcp_client(false), &keyed)
        .await
        .unwrap();
    let landed = db.written().await;
    assert_eq!(refused(&keyed).await, not_its_own);

    let mut overlay = adding("checkout", 0, "job.tried");
    overlay["target"] = json!({"kind": "overlay", "id": "try-1"});
    overlay["completion"] = json!({"expiresAfterSeconds": 3600});
    let overlay = reviewed_by(&observations, own, overlay).await;
    let mut stop = adding("checkout", 2, "job.done");
    stop.as_object_mut().unwrap().remove("document");
    stop["operations"] = json!([{"kind": "stopObservation", "observationId": "job.done"}]);
    let stop = reviewed_by(&observations, own, stop).await;
    // No request makes these two; another writer of the store may.
    let depends = reviewed_by(&observations, own, adding("checkout", 2, "job.depends")).await;
    sqlx::query("UPDATE struct.observation_drafts SET dependencies = $2 WHERE id = $1")
        .bind(&depends)
        .bind(json!([{"observationId": "job.done", "baselineRevision": 1}]))
        .execute(&db.admin)
        .await
        .unwrap();
    let expires = reviewed_by(&observations, own, adding("checkout", 2, "job.expires")).await;
    sqlx::query("UPDATE struct.observation_drafts SET completion = $2 WHERE id = $1")
        .bind(&expires)
        .bind(json!({"expiresAfterSeconds": 3600}))
        .execute(&db.admin)
        .await
        .unwrap();
    for (draft, reason) in [
        (&overlay, "the draft targets an overlay"),
        (
            &depends,
            "the draft carries overlay dependencies or an expiry",
        ),
        (
            &expires,
            "the draft carries overlay dependencies or an expiry",
        ),
        (
            &stop,
            "the draft does something other than add new observations",
        ),
    ] {
        assert_eq!(refused(draft).await, only(reason));
    }
    assert_eq!(db.written().await, landed);

    let mut remove = adding("checkout", 2, "job.keyed");
    remove.as_object_mut().unwrap().remove("document");
    remove["operations"] = json!([{"kind": "removeObservation", "observationId": "job.keyed"}]);
    let remove = observations
        .create_draft(&ObservationActor::key("publisher"), &draft_request(&remove))
        .await
        .unwrap();
    observations
        .publish(&publisher("publisher"), &remove.id)
        .await
        .unwrap();
    let removed = db.written().await;
    let back = reviewed_by(&observations, own, adding("checkout", 3, "job.keyed")).await;
    let (status, code, _) = refused(&back).await;
    assert_eq!((status, code.as_str()), (409, "observation_removed"));
    assert_eq!(db.written().await, removed);

    let next = reviewed_by(&observations, own, adding("checkout", 3, "job.next")).await;
    let receipt = observations.publish(&restricted, &next).await.unwrap();
    assert_eq!(receipt.publication_revision, 4);
    db.finish().await;
}
