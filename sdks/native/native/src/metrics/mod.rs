//! Native accumulators for Observation metrics. The tables, their owner, the fold and the encoder
//! live in the shared crate (`struct_observation_core::metrics`), which Node's core links too.
//! This module re-exports them under their old paths and adds what only CPython has: the
//! wrappers whose `Python` token proves the interpreter lock is held. The event queue, in
//! `struct-delivery-core`, keeps the per-definition counters (`MetricCounters`).

pub(crate) use struct_observation_core::metrics::{encode, owner, table};

use struct_observation_core::metrics::owner::Metrics;

/// The shared metric outputs, with the CPython wrappers below.
pub(crate) mod binding {
    pub(crate) use struct_observation_core::metrics::binding::*;
}

use binding::{Captured, MetricOutputs, PreparedMetric, Registered, SelfMetricEntry};

use crate::event_queue::EventQueue;
use crate::monitoring::BoundaryCapture;

/// The metric tables' calls for a caller that proves it holds the interpreter lock.
pub(crate) trait HeldMetrics {
    fn active_series(&self, py: pyo3::Python<'_>) -> usize;
}

impl HeldMetrics for Metrics {
    fn active_series(&self, _py: pyo3::Python<'_>) -> usize {
        // SAFETY: the token proves the interpreter lock is held; nothing here runs Python.
        unsafe { self.active_series_unchecked() }
    }
}

/// The metric outputs' calls for a caller that proves it holds the interpreter lock.
pub(crate) trait HeldOutputs {
    fn register_held(
        &self,
        py: pyo3::Python<'_>,
        metrics: &Metrics,
        queue: &EventQueue,
        key: (u64, String, String),
        prepared: Vec<PreparedMetric>,
    ) -> Registered;
    fn unregister_held(
        &self,
        py: pyo3::Python<'_>,
        metrics: &Metrics,
        queue: &EventQueue,
        key: &(u64, String, String),
    );
    fn add_held(
        &self,
        py: pyo3::Python<'_>,
        metrics: &Metrics,
        key: (u64, &str, &str),
        capture: &BoundaryCapture,
        adding: bool,
        now: impl Fn() -> u64,
    ) -> usize;
    fn install_builtins(&self, py: pyo3::Python<'_>, metrics: &Metrics, queue: &EventQueue);
    fn report(&self, py: pyo3::Python<'_>, metrics: &Metrics, entries: &[SelfMetricEntry]);
}

impl HeldOutputs for MetricOutputs {
    fn register_held(
        &self,
        _py: pyo3::Python<'_>,
        metrics: &Metrics,
        queue: &EventQueue,
        key: (u64, String, String),
        prepared: Vec<PreparedMetric>,
    ) -> Registered {
        // SAFETY: the token proves the GIL is held.
        unsafe { self.register(metrics, queue, key, prepared) }
    }

    fn unregister_held(
        &self,
        _py: pyo3::Python<'_>,
        metrics: &Metrics,
        queue: &EventQueue,
        key: &(u64, String, String),
    ) {
        // SAFETY: the token proves the GIL is held.
        unsafe { self.unregister(metrics, queue, key) }
    }

    fn add_held(
        &self,
        _py: pyo3::Python<'_>,
        metrics: &Metrics,
        key: (u64, &str, &str),
        capture: &BoundaryCapture,
        adding: bool,
        now: impl Fn() -> u64,
    ) -> usize {
        let captured = Captured {
            actions: &capture.actions,
            fields: &capture.fields,
        };
        // SAFETY: the token proves the GIL is held for the whole call.
        unsafe { self.add(metrics, key, &captured, adding, now) }
    }

    fn install_builtins(&self, _py: pyo3::Python<'_>, metrics: &Metrics, queue: &EventQueue) {
        // SAFETY: the token proves the GIL is held.
        unsafe { self.install_builtins_unchecked(metrics, queue) }
    }

    fn report(&self, _py: pyo3::Python<'_>, metrics: &Metrics, entries: &[SelfMetricEntry]) {
        // SAFETY: the token proves the GIL is held.
        unsafe { self.report_unchecked(metrics, entries) }
    }
}
