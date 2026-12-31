//! The runtime-neutral delivery of Observation batches every native host that sends its own
//! batches links: CPython's (`struct-sdk-native`) today, and any host that writes compact records
//! into the shared event ring.
//!
//! Nothing here calls a language runtime. What differs between hosts reaches these modules through
//! a seam: the one-writer rule through `struct_observation_core::event_ring::OneWriter` (CPython:
//! the interpreter lock), panic containment through `struct_observation_core::guard`, the host's
//! own process-wide refusal counts through [`event_queue::HostReasons`], what the host resets in a
//! forked child through [`fork::register`], and the proxy and trust roots through
//! [`delivery::http::Routing`], which the host resolves its own way.
//!
//! | Module | What it holds |
//! |---|---|
//! | [`event_queue`] | The ring's batcher: compact batches (format 2, gzip level 1), their leases, flushes and loss counts |
//! | [`delivery`] | Two sender threads, the retry and timeout rules, and one HTTPS attempt with `ureq` over `rustls` and `ring` |
//! | [`delivery_socket`] | Delivery's TCP sockets, each registered in the fork guard's slots for its whole life |
//! | [`fork`] | The `pthread_atfork` handlers that move the fork generation, and the delivery socket registry a forked child closes |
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

pub mod delivery;
pub mod delivery_socket;
pub mod event_queue;
pub mod fork;

// The shared Observation modules these use, under the paths they had in the CPython crate.
use struct_observation_core::{event_budget, event_compact, event_id, event_ring, guard, metrics};

/// What this crate's tests stand in for a host with.
#[cfg(test)]
mod testing {
    use std::sync::Arc;

    use crate::event_compact::{CompactPlan, CompactRecord};
    use crate::event_queue::{EventQueue, Offered};
    use crate::metrics::owner::Metrics;
    use crate::metrics::table::{Instrument, Kind, Num};
    use struct_observation_codec::MetricDefinition;
    use struct_observation_core::event_ring::OneWriter;

    /// The tests' one-writer proof.
    #[derive(Clone, Copy)]
    pub(crate) struct TestWriter;

    // SAFETY: each test makes its own queues and writes each one's ring from one thread at a
    // time, the test's own (or a callback the test runs while it waits on that call).
    unsafe impl OneWriter for TestWriter {}

    /// A host's own refusal total, carried in every trailer as CPython's are.
    pub(crate) fn host_reasons(reasons: &mut Vec<(&'static str, u64)>) {
        reasons.push(("policy_unproven", 0));
    }

    /// Tables of `instruments` counters, each with one point for the next collection.
    pub(crate) fn metrics_with_points(instruments: usize) -> Arc<Metrics> {
        let metrics = Metrics::new(crate::fork::generation(), 1_000, 1);
        for slot in 0..instruments {
            let json = format!(
                r#"{{"fields":[],"instrument":"counter","kind":"metric","monotonic":true,"name":"calls.{slot}","static":[],"temporality":"delta","unit":"1","version":1}}"#
            );
            let definition = MetricDefinition::from_json(json.as_bytes()).unwrap();
            let instrument = Arc::new(Instrument {
                kind: Kind::Counter,
                self_metric: false,
                encoding_id: definition.encoding_id(),
                definition: Some(Arc::new(definition)),
                masked: Box::new([]),
            });
            // SAFETY: no other thread has these tables yet.
            unsafe {
                assert!(metrics.install(slot, instrument));
                metrics.add(slot, &[], Num::Int(1), || 1_000);
            }
        }
        Arc::new(metrics)
    }

    /// The queue's writer calls, made with [`TestWriter`].
    pub(crate) trait Held {
        fn offer_compact(&self, record: &CompactRecord, slot: u32, plan: &CompactPlan) -> Offered;
        fn offer_span(&self, bytes: &[u8], refusal_plan: &CompactPlan) -> (Offered, bool);
    }

    impl Held for EventQueue {
        fn offer_compact(&self, record: &CompactRecord, slot: u32, plan: &CompactPlan) -> Offered {
            self.offer_compact_as(TestWriter, record, slot, plan)
        }

        fn offer_span(&self, bytes: &[u8], refusal_plan: &CompactPlan) -> (Offered, bool) {
            self.offer_span_as(TestWriter, bytes, refusal_plan)
        }
    }
}
