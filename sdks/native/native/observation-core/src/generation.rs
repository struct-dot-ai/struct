//! The process generation every native owner records when it is made, and compares before it
//! touches anything it holds.
//!
//! On CPython the fork guard (`fork.rs` in `struct-delivery-core`) adds one to it in every forked
//! child, so a mismatch means the owner belongs to an ancestor process. A runtime that never
//! forks (Node's WebAssembly core) leaves it at its starting value, and every comparison holds.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};

/// Starts at 1, so 0 can mean "no generation" in a field that records one. Only the fork guard
/// changes it.
pub static GENERATION: AtomicU64 = AtomicU64::new(1);

/// The current generation: one relaxed atomic load, no system call.
pub fn current() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}
