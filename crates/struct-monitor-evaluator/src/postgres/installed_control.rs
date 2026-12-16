//! [`InstalledControl`] uses [`PgControl`] to run the control statements from the
//! installation's catalog on the appropriate pool for each transaction.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::future::BoxFuture;
use sqlx::postgres::{PgPool, PgRow, Postgres};
use sqlx::{Connection, Decode, Row, Type};
use struct_monitors_postgres::{psycopg_class, PgStore};
use struct_monitors_postgres_core::catalog::Catalog;

use super::bind::Binder;
use super::bound::Bound;
use super::exec::{self, End, Ran};
use super::installed::ControlSource;
use super::value::PgNumeric;
use crate::clock::Wall;
use crate::config::PIPELINE_OLD;
use crate::housekeeping::{CleanupSteps, Orphan};
use crate::model::{
    ClaimRound, ClaimedCheck, ClaimedDelivery, ClaimedJob, DeliveryIntent, DeliveryStatus,
    EvaluationHealth, HeldPoint, LateMonitor, LeaseToken, StaleMonitor, WriteBackResult,
};
use crate::repository::{
    ClaimRequest, DeliveryClaim, EvaluatorRepository, FinishCheck, HealthRequest, RenewRequest,
    RepoError, RepoResult,
};

/// The control statements over one installation's PostgreSQL tables, from the catalog of its store.
/// Cheap to share behind an `Arc`. Two pools: `control`, the reserved
/// control pool, and the work pool of `store`.
pub struct PgControl<C> {
    control: PgPool,
    store: Arc<PgStore>,
    binder: Binder<C>,
    /// Where `monitor_evaluator.postgres_load` counts this repository's statements, per pool.
    load: Option<Arc<crate::signals::PostgresLoad>>,
    /// Whether a switch row says which evaluator owns the context: none on one installation,
    /// since nothing moves it to another evaluator.
    switch_row: bool,
}

pub type InstalledControl = PgControl<Arc<Catalog>>;

impl PgControl<Arc<Catalog>> {
    /// The repository of `pipeline` over `control` and the catalog `store` opened
    /// ([`PgStore::open_installed`], which checked the pool and sized the guard first): refused
    /// unless the catalog's control statements are the evaluator's, `pipeline` is an evaluator's,
    /// and every binding fills from the catalog, once with sample values.
    pub fn open(
        control: PgPool,
        store: Arc<PgStore>,
        pipeline: &str,
        load: Arc<crate::signals::PostgresLoad>,
    ) -> Result<Self, String> {
        let binder = Binder::installed(Arc::clone(store.catalog()), pipeline)?;
        Ok(Self {
            control,
            store,
            binder,
            load: Some(load),
            switch_row: false,
        })
    }

    pub fn catalog(&self) -> &Arc<Catalog> {
        self.binder.catalog()
    }
}

include!("operations.rs");
