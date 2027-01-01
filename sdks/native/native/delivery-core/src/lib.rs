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
    use crate::event_compact::{CompactPlan, RingRecord};
    use crate::event_queue::{EventQueue, Offered};
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use struct_observation_core::event_ring::OneWriter;

    thread_local! {
        static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }

    /// The system allocator, counting each thread's allocations for [`allocations_in`].
    struct Counting;

    // SAFETY: every call goes to the system allocator unchanged; counting touches only a
    // thread-local `Cell`, which neither allocates nor reenters the allocator.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
            // SAFETY: the caller's contract is passed on unchanged.
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: the caller's contract is passed on unchanged.
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
            // SAFETY: the caller's contract is passed on unchanged.
            unsafe { System.realloc(ptr, layout, size) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    /// How many times this thread allocated while `body` ran.
    pub(crate) fn allocations_in(body: impl FnOnce()) -> usize {
        let before = ALLOCATIONS.with(Cell::get);
        body();
        ALLOCATIONS.with(Cell::get) - before
    }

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

    /// The queue's writer calls, made with [`TestWriter`].
    pub(crate) trait Held {
        fn offer_compact(&self, record: &impl RingRecord, slot: u32, plan: &CompactPlan)
            -> Offered;
        fn offer_span(&self, bytes: &[u8], refusal_plan: &CompactPlan) -> (Offered, bool);
    }

    impl Held for EventQueue {
        fn offer_compact(
            &self,
            record: &impl RingRecord,
            slot: u32,
            plan: &CompactPlan,
        ) -> Offered {
            self.offer_compact_as(TestWriter, record, slot, plan)
        }

        fn offer_span(&self, bytes: &[u8], refusal_plan: &CompactPlan) -> (Offered, bool) {
            self.offer_span_as(TestWriter, bytes, refusal_plan)
        }
    }
}
