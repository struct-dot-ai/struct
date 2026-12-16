//! The check, delivery and cleanup loops for one installation.
//!
//! `struct-evaluator` supplies the store and its schema. Each loop uses the same
//! catalog of control statements through [`crate::postgres::InstalledControl`].

use std::sync::Arc;

pub(crate) use self::assembly::Assembly;
pub use self::assembly::Evaluator;
pub use self::refresh::Refresh;
use crate::check::CheckRunner;
use crate::clock::Clock;
use crate::config::EvaluatorConfig;
use crate::delivery::DeliverySender;
use crate::postgres::PgControl;
use crate::signals::{MetricsSink, PostgresLoad};
use crate::watermark::Watermark;

#[path = "assembly.rs"]
mod assembly;
#[path = "refresh.rs"]
mod refresh;
#[path = "schedulers.rs"]
mod schedulers;

/// Components supplied by `struct-evaluator` for one installation.
pub struct Parts<C> {
    /// The installation's schema: the only schema the loops use.
    pub schema: String,
    /// The control statements and the cleanup's steps ([`crate::postgres::InstalledControl`]).
    pub repository: Arc<PgControl<C>>,
    /// The check ([`crate::join::JoinedChecks`] over a store on one installation's tables), connected
    /// to the evaluator's delivery loop once it is built
    /// ([`crate::join::JoinedChecks::connect_delivery_loop`]).
    pub runner: Arc<dyn CheckRunner>,
    pub sender: Arc<dyn DeliverySender>,
    pub watermark: Arc<dyn Watermark>,
    /// `None` records no metrics.
    pub metrics: Option<Arc<dyn MetricsSink>>,
    pub load: Arc<PostgresLoad>,
    pub clock: Arc<dyn Clock>,
}

include!("parts.rs");

#[cfg(test)]
#[path = "one_installation_pg.rs"]
mod one_installation_pg;
