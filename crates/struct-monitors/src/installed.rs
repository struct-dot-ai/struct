//! One check of the Struct monitor evaluator, from claim to final write-back.
//!
//! For scheduled checks, bind a [`Host`] to the reader's scope with [`Installed::new`] and pass
//! the binding to [`check_runner::CheckRunner`]. The store, reader, signals and caches are separate.
//!
//! For save-time validation ([`monitor_evaluation_service::not_ported_before_reading`]), the API
//! passes its own host. The check uses the telemetry reader's scope or skips when there is no
//! reader. Callers that already have a binding can pass it instead: it keeps its own scope.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

pub mod caches;
pub mod check_runner;
pub mod host;
mod lifecycle_refusal;
pub mod model;
pub mod monitor_activities;
pub mod monitor_alert_facts;
pub mod monitor_anomaly_bands;
pub mod monitor_batch_summary;
pub mod monitor_cant_check;
pub mod monitor_check_retry;
#[path = "installed_conditions.rs"]
pub mod monitor_conditions;
pub mod monitor_evaluation_outcome_repository;
pub mod monitor_evaluation_outcomes;
pub mod monitor_evaluation_service;
pub mod monitor_evaluator_repository;
pub mod monitor_health;
pub mod monitor_results;
pub mod monitor_utils;
pub mod monitor_write_scope;
pub mod named_sets;
pub mod pyjson;
pub mod reader;
#[path = "installed_signal_names.rs"]
mod signal_names;
pub mod signals;
pub mod store;
pub mod words;

#[path = "installed_save_binding.rs"]
mod save_binding;

pub use caches::Caches;
pub use check_runner::{CheckConfig, CheckOutcome, CheckRunner};
pub use host::Host;
pub use reader::Reader;
pub use signals::Signals;
pub use store::MonitorStore;

use std::future::Future;

use struct_ql::scope::ReadScope;
use struct_ql::Timestamp;

use host::WriteSlot;
use store::PagePending;
pub(crate) use Installed as Bound;

/// The process host and the read scope its checks are compiled in, as their reader reports it.
pub struct Installed<'a, H> {
    host: &'a H,
    scope: ReadScope,
}

impl<'a, H: Host> Installed<'a, H> {
    /// Binds `host` to `scope`, the read scope the checks' reader reports, so every statement is
    /// compiled in the scope it is read in. The binding takes the scope as given and never builds
    /// one of its own.
    pub fn new(host: &'a H, scope: ReadScope) -> Self {
        Self { host, scope }
    }
}

impl<H: Host> Host for Installed<'_, H> {
    /// The scope this binding was given, whoever the owner: the one its checks read in. It never asks
    /// the host it binds, so a binding passed where a host is asked for its scope keeps its own.
    fn read_scope(&self, _owner_str: &str) -> Option<ReadScope> {
        Some(self.scope.clone())
    }

    fn now(&self) -> Timestamp {
        self.host.now()
    }

    fn retry_now(&self) -> Timestamp {
        self.host.retry_now()
    }

    fn wall_now(&self) -> Timestamp {
        self.host.wall_now()
    }

    fn monotonic(&self) -> f64 {
        self.host.monotonic()
    }

    fn sleep(&self, seconds: f64) -> impl Future<Output = ()> + Send {
        self.host.sleep(seconds)
    }

    fn random(&self) -> f64 {
        self.host.random()
    }

    fn new_uuid(&self) -> String {
        self.host.new_uuid()
    }

    fn named_set(&self, name: &str, owner_str: &str) -> Option<Vec<String>> {
        self.host.named_set(name, owner_str)
    }

    fn write_slot(&self) -> impl Future<Output = WriteSlot> + Send {
        self.host.write_slot()
    }

    fn page_wait_until(&self) -> Option<f64> {
        self.host.page_wait_until()
    }

    fn page_held_by(&self, pending: &PagePending) -> String {
        self.host.page_held_by(pending)
    }

    fn page_wait_cut(&self, owner_str: &str, pending: &PagePending) -> bool {
        self.host.page_wait_cut(owner_str, pending)
    }
}
