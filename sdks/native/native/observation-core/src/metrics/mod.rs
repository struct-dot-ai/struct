//! Native accumulators for Observation metrics: every
//! instrument kind aggregated on the caller's thread into one table set per native owner (SDK
//! instance), swapped by the controller, provisioned by the ring keeper and folded and serialised
//! by delivery's batcher.
//!
//! - `table`: one set's tables, their series index, the key arena and the overflow series.
//! - `owner`: the active and spare sets, the swap and single-slot handoff, and index growth.
//! - `fold`: the batcher's series memory across intervals (running totals, start times, bounds)
//!   and the points it sends.

pub mod binding;
pub mod encode;
pub mod exponential;
pub mod fold;
pub mod owner;
pub mod table;

#[cfg(test)]
mod tests;
