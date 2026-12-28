//! Native half of `struct-sdk-native`: the capture core linked to the CPython 3.12 adapter that
//! feeds it, target discovery over loaded modules, and the `sil-core` compiler's Python binding for
//! Struct's server. Internal native monitoring callbacks drive independent prepared boundary reads;
//! the customer SDK's initialization and the paired lifecycle are not wired to them.
//! Importing this module runs no adapter code and no compiler code.
//!
//! Nothing here may panic into the host. The lints below keep panicking operations out of the
//! library code, and every `unsafe` block states why it is sound.

// The test surface is test code and panics on purpose. CI's clippy builds without it.
#![cfg_attr(
    not(any(test, feature = "adapter-test-surface")),
    deny(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]
#![deny(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

#[cfg(feature = "adapter-test-surface")]
mod adapter_test_surface;
pub mod cpython;

#[cfg(feature = "adapter-test-surface")]
use adapter_test_surface::register as register_test_surface;
use pyo3::prelude::*;

#[cfg(not(feature = "adapter-test-surface"))]
fn register_test_surface(_module: &Bound<'_, PyModule>) -> PyResult<()> {
    Ok(())
}

mod boundary_plan;
mod config_package;
mod context_native;
mod discovery;
mod discovery_state;
mod event_budget;
mod event_decode;
mod event_output;
mod event_queue;
mod fork;
mod host_interrupt;
mod installer;
mod lifecycle;
mod masks;
mod metrics;
mod monitoring;
mod otlp_encode;
mod plan_lowering;
mod policy_native;
mod rewrites;
mod sil;
mod span_context;
mod spans;
mod suppression;
mod waiting_spans;

// The runtime-neutral modules live in the shared crate, which the Node core links too. They keep
// their paths here, so `crate::event_compact` and the rest still name them.
#[cfg(feature = "adapter-test-surface")]
use struct_observation_core::event_id;
use struct_observation_core::{
    event_compact, event_layout, ordered, output_binding_budget, selection,
};
// Rust delivery lives in its own crate, which any host that sends its own batches links. The
// event queue keeps a module here for CPython's half (`event_queue.rs`).
use struct_delivery_core::delivery;

#[pymodule]
mod _native {
    use pyo3::prelude::*;

    #[pymodule_export]
    use crate::discovery::{
        close_watch, definition_requirements, resolve_targets, select_versions, selected_function,
        watch_stats, CandidateReport, Discovery, LoadedTarget, Selection, TargetWatch,
    };

    #[pymodule_export]
    use crate::rewrites::{original_code, prune_rewrites, register_rewrite};

    #[pymodule_export]
    use crate::monitoring::{BoundaryCapture, BoundaryFaults, BoundaryMonitor};

    #[pymodule_export]
    use crate::lifecycle::{LifecycleMonitor, LifecycleRecord, Requests};

    #[pymodule_export]
    use crate::masks::Journal;

    #[pymodule_export]
    use crate::otlp_encode::{encode_otlp_logs, encode_otlp_spans};

    #[pymodule_export]
    use crate::waiting_spans::{WaitingSpan, WaitingSpans};

    #[pymodule_export]
    use crate::event_budget::{EventExportBudget, EventExportReservation};

    #[pymodule_export]
    use crate::event_output::ObservationEvents;

    #[pymodule_export]
    use crate::suppression::CaptureSuppression;

    #[pymodule_export]
    use crate::boundary_plan::BoundaryPlan;

    #[pymodule_export]
    use crate::config_package::parse_config_package;

    #[pymodule_export]
    use crate::installer::{Installer, Pace};

    #[pymodule_export]
    use crate::plan_lowering::{load_artifact_plan, lower_boundary_plan};

    #[pymodule_export]
    use crate::sil::{
        sil_compile_definition, sil_compile_document, sil_prepare_definition,
        sil_validate_document, ArtifactOutput, CompiledDefinition, CompiledObservation,
        CompiledVersion, ConfigurationIndex, DefinitionArtifact, Diagnostic, PreparedDefinition,
        Requirements,
    };

    #[pymodule_export]
    const SIL_LANGUAGE_VERSION: &str = sil_core::LANGUAGE_VERSION;
    #[pymodule_export]
    const SIL_NORMALIZATION_VERSION: &str = sil_core::NORMALIZATION_VERSION;
    #[pymodule_export]
    const SIL_ARTIFACT_FORMAT: &str = sil_core::ARTIFACT_FORMAT;

    /// The crate version compiled into this module.
    #[pyfunction]
    fn native_version() -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    /// Whether reads can start: this interpreter passed the adapter's version check and layout
    /// probe. Builds a few throwaway objects until it has a verdict. False can be temporary: out
    /// of memory, no Python frame running, or a patched `object`.
    #[pyfunction]
    fn adapter_layout_verified(py: Python<'_>) -> bool {
        crate::cpython::verified_layout(py).is_ok()
    }

    /// Rebuilds OTLP from a compact Observation batch with the shared codec, as the consumer does:
    /// the benchmark harness reads the compact tier back with this, so what it measures is the
    /// module customers get. Takes the batch's bytes (after gzip) and the encoding definitions the
    /// receiver knows, as JSON. Returns the encoded `ExportLogsServiceRequest`, the record count,
    /// the stream ID and the sequence. Metric point and span records are left out:
    /// `decode_metric_batch` and `decode_observation_spans` read them. An unknown definition, like any refusal, raises
    /// `ValueError`. Reads documents only, with the GIL released; never on a capture path.
    #[pyfunction]
    fn decode_observation_batch<'py>(
        py: Python<'py>,
        batch: &[u8],
        definitions: Vec<Vec<u8>>,
    ) -> PyResult<(
        Bound<'py, pyo3::types::PyBytes>,
        usize,
        Bound<'py, pyo3::types::PyBytes>,
        u64,
    )> {
        crate::event_decode::decode_observation_batch(py, batch, definitions)
    }

    /// The span records of a compact batch (its bytes after gzip), read with the shared codec as
    /// plain dicts. Set `spans_only` to reject mixed batches when verifying a span-only workload.
    #[pyfunction(signature = (batch, *, spans_only=false))]
    fn decode_observation_spans<'py>(
        py: Python<'py>,
        batch: &[u8],
        spans_only: bool,
    ) -> PyResult<Bound<'py, pyo3::types::PyList>> {
        crate::spans::decode::decode_observation_spans(py, batch, spans_only)
    }

    /// Rebuilds OTLP metrics from a metric point batch with the shared codec, as the consumer
    /// does, for the benchmark harness and tests: takes the batch's bytes (after gzip) and the
    /// metric encoding definitions the receiver knows, as JSON. Returns each encoded
    /// `ExportMetricsServiceRequest`, the point count, the stream ID and the sequence. A refusal
    /// raises `ValueError`. With the GIL released; never on a capture path.
    #[pyfunction]
    fn decode_metric_batch<'py>(
        py: Python<'py>,
        batch: &[u8],
        definitions: Vec<Vec<u8>>,
    ) -> PyResult<DecodedMetrics<'py>> {
        let rebuilt = py
            .detach(|| {
                crate::cpython::guard::contain(|| {
                    crate::metrics::encode::rebuild_metrics(batch, &definitions)
                })
                .unwrap_or_else(|_| Err("decoder fault".into()))
            })
            .map_err(pyo3::exceptions::PyValueError::new_err)?;
        Ok((
            rebuilt
                .requests
                .iter()
                .map(|request| pyo3::types::PyBytes::new(py, request))
                .collect(),
            rebuilt.points,
            pyo3::types::PyBytes::new(py, &rebuilt.stream_id),
            rebuilt.sequence,
        ))
    }

    /// What `decode_metric_batch` returns: each request, the point count, the stream ID, the
    /// sequence.
    type DecodedMetrics<'py> = (
        Vec<Bound<'py, pyo3::types::PyBytes>>,
        usize,
        Bound<'py, pyo3::types::PyBytes>,
        u64,
    );

    /// Fork-guard counts held in this process (a child starts at zero). Each is a capture refused
    /// because its Observation was armed before this process was forked from it:
    /// `fork_unrepaired` in a child CPython did not repair after its fork (a fork made by C code,
    /// such as uWSGI's default pre-fork); `fork_rearming` while this child's re-arm runs;
    /// `fork_rearm_failed` when its re-arm failed (no thread, or no live runtime rebuilt);
    /// `fork_unarmed` otherwise.
    #[pyfunction]
    fn fork_counts() -> std::collections::HashMap<&'static str, u64> {
        std::collections::HashMap::from(crate::fork::counts())
    }

    /// Marks the Observation runtime live in this process (started) or not (shutdown begun). A
    /// forked child of a live process re-arms.
    #[pyfunction]
    fn set_process_live(live: bool) {
        crate::fork::set_live(live);
    }

    /// Registers the re-arm hook once per process and keeps `bootstrap`, called on a new thread
    /// with the fork generation in each repaired child of a live process. `start` stands in for
    /// `_thread.start_new_thread` in tests.
    #[pyfunction]
    #[pyo3(signature = (bootstrap, *, start=None))]
    fn register_rearm(
        py: Python<'_>,
        bootstrap: &Bound<'_, pyo3::PyAny>,
        start: Option<&Bound<'_, pyo3::PyAny>>,
    ) -> PyResult<()> {
        crate::fork::register_rearm(py, bootstrap, start)
    }

    /// This fork generation's re-arm state: `"rearming"`, `"failed"`, `"armed"`, or `None` when
    /// none started in it.
    #[pyfunction]
    fn rearm_state() -> Option<&'static str> {
        crate::fork::rearm_state()
    }

    /// Marks the re-arm started for `generation` finished. False if this process has forked
    /// since, or no re-arm is running in it.
    #[pyfunction]
    fn finish_rearm(generation: u64) -> bool {
        crate::fork::finish_rearm(generation)
    }

    /// Marks the re-arm started for `generation` failed, if it is still running: the child's
    /// runtime could not be built. False if it is not running.
    #[pyfunction]
    fn fail_rearm(generation: u64) -> bool {
        crate::fork::fail_rearm(generation)
    }

    #[pymodule_init]
    fn init(module: &Bound<'_, PyModule>) -> PyResult<()> {
        // Registered at module initialization, so every later fork moves the generation, also
        // one made by C code and one made while no lifecycle owner exists.
        crate::fork::register();
        crate::host_interrupt::register(module)?;
        crate::policy_native::register(module)?;
        crate::context_native::register(module)?;
        crate::span_context::register(module)?;
        // The hook only tells a repaired child from an unrepaired one. If it can't be registered,
        // every forked child counts as unrepaired; the module still imports.
        let _ = crate::fork::register_repair_hook(module.py());
        crate::register_test_surface(module)
    }
}
