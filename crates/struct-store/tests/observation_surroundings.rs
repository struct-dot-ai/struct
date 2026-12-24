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
//! The tests are `#[ignore]`d: they need `STRUCT_STORE_TEST_ADMIN_URL` and read
//! `STRUCT_STORE_TEST_URL`, as `tests/postgres.rs` does (README.md, "Tests that need PostgreSQL"),
//! and the `api` feature. Each makes a database of its own and drops it when it passes.

#![cfg(feature = "api")]

#[path = "common/postgres.rs"]
mod postgres;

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
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *self.pause.lock().unwrap() = Some(Pause {
            entered: entered.clone(),
            release: release.clone(),
        });
        (entered, release)
    }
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
                 INSERT INTO elsewhere.publishers VALUES ('publisher', true), ('revoked', false);",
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
