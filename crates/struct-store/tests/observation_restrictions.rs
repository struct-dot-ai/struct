//! The publishers a caller embedding the API restricts, against PostgreSQL itself
//! ([`restriction_support`]): the store's reads of the IDs a scope's history removed and of the
//! publications capture began in, the latter in a savepoint with a second's statement timeout,
//! and the second key check of a publisher restricted to its reviews, just before its revision.
//!
//! The tests are `#[ignore]`d: they need `STRUCT_STORE_TEST_ADMIN_URL` and read
//! `STRUCT_STORE_TEST_URL`, as `tests/postgres.rs` does (README.md, "Tests that need PostgreSQL"),
//! and the `api` feature. Each makes a database of its own and drops it when it passes.

#![cfg(feature = "api")]

#[path = "common/postgres.rs"]
mod postgres;
#[path = "../../struct-api/tests/restriction_support/mod.rs"]
mod restriction_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use struct_api::observations::ObservationStore;
use struct_store::{migrate, MigrateOptions, PgObservations, Schema, Surroundings};

use postgres::TestDb;
use restriction_support::{
    adding, admin, baseline_revision, draft, land, publish, reviewed, service,
};

/// The store, its keys checked again through `keys` under a publication's lock, or not at all.
async fn store(db: &TestDb, keys: Option<Arc<dyn Surroundings>>) -> Arc<dyn ObservationStore> {
    let pool = db.runner_pool(8).await;
    let schema = Schema::new("struct").unwrap();
    migrate(&pool, &schema, &MigrateOptions::default())
        .await
        .unwrap();
    let store = PgObservations::new(pool, schema);
    Arc::new(match keys {
        Some(keys) => store.with_surroundings(keys),
        None => store.with_keys_here(false),
    })
}

macro_rules! scenario {
    ($name:ident) => {
        #[tokio::test]
        #[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
        async fn $name() {
            let db = TestDb::create("obs_restricted").await;
            restriction_support::$name(store(&db, None).await).await;
            db.finish().await;
        }
    };
}

scenario!(a_reviewed_draft_keeps_its_pin);
scenario!(a_publisher_restricted_to_its_reviews_publishes_only_its_own_reviewed_drafts);
scenario!(a_publisher_restricted_to_its_reviews_changes_only_capture_its_kind_published_first);
scenario!(a_publisher_restricted_to_its_reviews_adds_back_nothing_removed);
scenario!(a_publisher_restricted_to_its_own_additions_publishes_only_new_baseline_additions);
scenario!(a_preview_restricted_to_reviews_publishes_reviewed_drafts);
scenario!(
    a_publisher_restricted_to_its_reviews_keeps_the_order_up_to_a_version_another_kind_published
);
scenario!(
    a_publisher_restricted_to_its_reviews_extends_no_overlay_over_capture_another_kind_published
);

/// Keys that may publish until `allowed` checks were made since the last [`Counted::allow`], and
/// no longer after.
#[derive(Default)]
struct Counted {
    made: AtomicUsize,
    allowed: AtomicUsize,
}

impl Counted {
    fn allow(&self, allowed: usize) {
        self.made.store(0, Ordering::SeqCst);
        self.allowed.store(allowed, Ordering::SeqCst);
    }

    fn made(&self) -> usize {
        self.made.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Surroundings for Counted {
    async fn key_permits(
        &self,
        _tx: &mut PgConnection,
        _key_id: &str,
        _api_key_scope: &str,
        _now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        Ok(self.made.fetch_add(1, Ordering::SeqCst) < self.allowed.load(Ordering::SeqCst))
    }
}

/// A publisher restricted to its reviews has its key checked once more than any other, just
/// before the revision is taken: a key that stops permitting there refuses the publication, which
/// writes nothing, and the retry publishes.
#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_publisher_restricted_to_its_reviews_is_checked_again_before_its_revision() {
    let db = TestDb::create("obs_restricted_keys").await;
    let keys = Arc::new(Counted::default());
    let service = service(store(&db, Some(keys.clone())).await);
    keys.allow(usize::MAX);
    let first = land(&service, &admin(), adding(&["key.obs"], 0)).await;
    let checks = keys.made();
    assert!(checks > 0);

    let agent = reviewed("a1");
    let id = draft(&service, &agent, adding(&["agent.obs"], 1)).await;
    keys.allow(checks);
    let (status, code, _) = publish(&service, &agent, &id).await.unwrap_err();
    assert_eq!((status, code.as_str()), (403, "publication_forbidden"));
    assert_eq!(baseline_revision(&service, &first.scope_id).await, 1);

    keys.allow(checks + 1);
    let receipt = publish(&service, &agent, &id).await.unwrap();
    assert_eq!(keys.made(), checks + 1);
    assert_eq!(receipt.target_revision, 2);
    db.finish().await;
}
