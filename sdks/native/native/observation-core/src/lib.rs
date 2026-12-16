//! The runtime-neutral Observation pieces both capture cores link: CPython's (`struct-sdk-native`)
//! and Node's (`struct-observation-wasm`, built for WebAssembly).
//!
//! Nothing here calls a language runtime. What differs between runtimes reaches these modules
//! through a seam: application values through `struct_capture_core::ObjectAccess`, the one-writer
//! rule through [`event_ring::OneWriter`] (CPython: the interpreter lock; Node: the main thread),
//! held configuration objects through [`config_package::Held`], the process generation through
//! [`generation`] (only CPython's fork guard moves it), and the wall clock through [`wall_clock`]
//! (a WebAssembly host hands its own in).
//!
//! | Module | What it holds |
//! |---|---|
//! | [`plan_lowering`], [`boundary_plan`] | A compiled SIL definition lowered to capture-core plans, and one trigger's evaluation |
//! | [`selection`] | Which offered version of an Observation binds, and the runtime an artifact is for |
//! | [`event_layout`] | An event output's layout, its server encoding, and the compact plan they prepare |
//! | [`event_compact`], [`span_encoding`], [`span_record`] | Compact event and span records, and the batch encoder |
//! | [`event_id`] | Random bytes for a batch's seed and a queue's stream ID |
//! | [`event_ring`] | The segmented ring captures write records into |
//! | [`event_budget`], [`output_binding_budget`] | The shared admission budget and the binding budget |
//! | [`spans`] | The span table and each binding's span outputs |
//! | [`metrics`] | Metric outputs: the tables and their owner, the fold and the batch encoder |
//! | [`config_package`], [`strict_json`], [`ordered`] | `struct-config/1` verification and staging |
//! | [`guard`] | Panic containment at every entry from a host |
//!
//! Nothing here may panic into the host. The lints below keep panicking operations out of the
//! library code, and every `unsafe` block states why it is sound.

// The test surface is test code and panics on purpose. CI's clippy builds without it. The test
// fixtures (`test-support`) allow these lints themselves, so they stay denied everywhere else.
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

pub mod boundary_plan;
pub mod config_package;
pub mod event_budget;
pub mod event_compact;
pub mod event_id;
pub mod event_layout;
pub mod event_ring;
pub mod generation;
pub mod guard;
pub mod metrics;
pub mod ordered;
pub mod output_binding_budget;
pub mod plan_lowering;
pub mod selection;
pub mod span_encoding;
pub mod span_record;
pub mod spans;
pub mod strict_json;
pub mod wall_clock;
