//! Node's Observation capture core: the shared crates (`sil-core`, `struct-capture-core`,
//! `struct-observation-core`, `struct-observation-codec`) built for `wasm32-unknown-unknown`.
//!
//! It reads application values only through the host functions Node's guard runtime provides
//! ([`host::Host`]), over opaque handles, with the record's rules for JavaScript values
//! ([`access`]). It has no threads, no system clock and no network: clocks and randomness come
//! from imports, and the runtime POSTs the batches it drains. The exports and imports are listed
//! in this crate's README.
//!
//! Nothing here may panic into the host. The lints below keep panicking operations out of the
//! library code. A WebAssembly build aborts on a panic, which traps: the runtime catches the trap
//! and stops calling the core.

#![cfg_attr(
    not(test),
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

pub mod access;
pub mod core;
/// Test fixtures and the batch reader the harnesses use: host builds only.
#[cfg(not(target_family = "wasm"))]
pub mod fixtures;
pub mod host;
#[cfg(target_family = "wasm")]
mod wasm;

/// Node's one-writer proof: the main thread, whose event loop runs one capture, drain or tick at
/// a time. Made by the WebAssembly exports, which run on the main thread of a build with no
/// threads, and by single-threaded tests.
#[derive(Clone, Copy)]
pub struct MainThread(std::marker::PhantomData<*const ()>);

impl MainThread {
    /// The proof.
    ///
    /// # Safety
    ///
    /// While any proof exists, no other thread may push to or retire the rings it is used with,
    /// or call the `*_as` methods of the metric tables and output registry it is used with, and
    /// nothing may call them reentrantly: the caller is the one thread that drives them (the WebAssembly exports, on a build with no
    /// threads; a test driving its own core from one thread). A proof is not `Send`, so it stays
    /// on the thread that made it.
    pub unsafe fn here() -> Self {
        Self(std::marker::PhantomData)
    }
}

// SAFETY: a proof exists only through `MainThread::here`, whose callers promise they are the one
// thread driving the ring, and it can't leave that thread.
unsafe impl struct_observation_core::event_ring::OneWriter for MainThread {}
