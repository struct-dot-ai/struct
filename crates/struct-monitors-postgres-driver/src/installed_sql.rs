use std::sync::Arc;

use sqlx::postgres::{PgPool, PgRow};
use struct_monitors::model::RowOwner;
use struct_monitors::store::{CheckLifecycle, FenceRefusal, GuardError, StoreResult};
use struct_monitors_postgres_core::catalog::Catalog;
use tokio::sync::OwnedSemaphorePermit;

use crate::meter::Tx;
use crate::store::{InstallationStore, PgGuard, PgStore};

#[path = "installed/binding.rs"]
mod binding;
#[path = "queries.rs"]
mod queries;

pub(crate) use queries::*;

pub(crate) mod slot {
    pub(crate) use struct_monitors_postgres_core::store::Slot::{
        Action as ACTION, Attempts as ATTEMPTS, CheckAt as CHECK_AT, Delay as DELAY, Due as DUE,
        Evaluated as EVALUATED, Firing as FIRING, Horizon as HORIZON, Id as ID,
        Interval as INTERVAL, Key as KEY, Monitor as MONITOR, Owner as OWNER,
        Receivers as RECEIVERS, Status as STATUS, Token as TOKEN,
    };
}

#[derive(Clone)]
pub(crate) struct Tables {
    catalog: Arc<Catalog>,
    schema: String,
}

pub(crate) type Source = Tables;

impl std::fmt::Debug for Tables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OneInstallation")
    }
}

impl PgStore {
    pub fn open_installed(pool: PgPool, schema: &str) -> Result<Self, String> {
        let count = Self::guard_capacity(&pool)?;
        let slots = Self::slots(count);
        let catalog = Arc::new(Catalog::open(schema)?);
        let schema = format!("\"{}\"", catalog.schema().replace('"', "\"\""));
        Ok(Self::assemble(pool, slots, Tables { catalog, schema }))
    }

    pub fn catalog(&self) -> &Arc<Catalog> {
        &self.layout.catalog
    }

    pub fn installation(&self) -> InstallationStore {
        self.bind_installation(self.catalog().schema(), self.layout.clone())
    }
}

impl InstallationStore {
    pub(crate) fn tables(&self) -> StoreResult<Tables> {
        Ok(self.layout.clone())
    }

    pub(crate) fn lock_tables(&self) -> Tables {
        self.layout.clone()
    }

    pub(crate) async fn complete_guard(
        &self,
        tx: Tx<'static>,
        slot: OwnedSemaphorePermit,
        monitor_id: &str,
        _pipeline: &str,
    ) -> Result<PgGuard, GuardError> {
        Ok(PgGuard::held(tx, monitor_id, slot))
    }

    pub(crate) async fn lifecycle(&self) -> StoreResult<CheckLifecycle> {
        Ok(CheckLifecycle::Active)
    }
}

impl Tables {
    pub(crate) fn part(&self, _part: Part) -> &'static str {
        ""
    }

    pub(crate) fn raw(&self) -> &str {
        self.catalog.schema()
    }
}

impl std::fmt::Display for Tables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.schema)
    }
}

impl std::ops::Deref for Tables {
    type Target = str;

    fn deref(&self) -> &str {
        &self.schema
    }
}

pub(crate) fn row_owner(_row: &PgRow, tables: &Tables) -> Result<RowOwner, sqlx::Error> {
    Ok(RowOwner::NotStored {
        installation: tables.raw().to_owned(),
    })
}

pub(crate) fn refusal(
    row: Option<&PgRow>,
    _pipeline: &str,
    _tables: &Tables,
) -> StoreResult<Option<FenceRefusal>> {
    Ok(row.is_none().then_some(FenceRefusal::LeaseLost))
}

pub(crate) struct Exported(&'static str);

impl Exported {
    pub(crate) fn prepare<'a>(&self, tables: &'a Tables) -> StoreResult<binding::Prepared<'a>> {
        binding::prepare(&tables.catalog, self.0)
    }
}

pub(crate) const WRITE_GUARD_LOCK: Exported = Exported("write_guard_lock");
pub(crate) const FENCE: Exported = Exported("fence");
pub(crate) const INSERT_DELIVERY: Exported = Exported("insert_delivery");
pub(crate) const INSERT_DELIVERY_REPEAT: Exported = Exported("insert_delivery_repeat");
pub(crate) const INSERT_DELIVERY_REPEAT_RECEIVERS: Exported =
    Exported("insert_delivery_repeat_receivers");
pub(crate) const INSERT_DELIVERY_REPEAT_INTERVAL: Exported =
    Exported("insert_delivery_repeat_interval");
pub(crate) const RELEASE: Exported = Exported("release");
pub(crate) const WRITE_BACK_COMPLETED: Exported = Exported("write_back_completed");
pub(crate) const WRITE_BACK_COMPLETED_HORIZON: Exported = Exported("write_back_completed_horizon");
pub(crate) const WRITE_BACK_COMPLETED_RETRY: Exported = Exported("write_back_completed_retry");
pub(crate) const WRITE_BACK_COMPLETED_RETRY_HORIZON: Exported =
    Exported("write_back_completed_retry_horizon");
pub(crate) const WRITE_BACK_SKIPPED: Exported = Exported("write_back_skipped");
pub(crate) const WRITE_BACK_HORIZON_SKIPPED_HORIZON: Exported =
    Exported("write_back_horizon_skipped_horizon");
pub(crate) const WRITE_BACK_RETRY_SCHEDULED: Exported = Exported("write_back_retry_scheduled");
pub(crate) const WRITE_BACK_LIFECYCLE_REFUSED: Exported = Exported("write_back_lifecycle_refused");
pub(crate) const WRITE_BACK_DROPPED: Exported = Exported("write_back_dropped");
pub(crate) const PAGE_UNATTEMPTED_OR_SENDING: Exported = Exported("page_unattempted_or_sending");
