//! Native Observation spans: each SDK
//! instance's open spans live in its own table, changed only by holders of the interpreter lock,
//! and a span's record is written into the compact ring when it ends.
//!
//! - `encoding`: the provisional span encoding definition, until the codec ships its own.
//! - `owner`: one SDK instance's spans: starts, updates, ends, context tokens and the lookup.
//! - `plan`: each binding's span outputs, from its definition record and per-output encodings.
//! - `table`: the open spans, their slots and generations, the start-order list expiry walks,
//!   contributions, links, status, the record-size and storage limits, and the refusals.

pub(crate) mod decode;
pub(crate) mod owner;
pub(crate) use struct_observation_core::spans::plan;
pub(crate) use struct_observation_core::spans::table;
