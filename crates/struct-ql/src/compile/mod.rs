//! Compile condition queries to ClickHouse SQL, run them and decode their rows.
//!
//! - [`spans`]: time intervals (SEMANTICS §1);
//! - [`sql`]: parameters, filters, aggregations and `having`;
//! - [`backend`]: the request/result contract and `compile_query`;
//! - [`raw`]: the raw backend;
//! - [`decode`]: rows to per-group values (group keys, labels);
//! - [`formulas`]: formulas with the union rule, and comparisons;
//! - [`runner`]: plan, compile, read and decode one evaluation's queries;
//! - [`series`]: every query and formula per time bucket.

pub mod backend;
pub mod decode;
pub mod formulas;
pub mod observation;
pub mod raw;
pub mod runner;
pub mod series;
pub mod spans;
pub mod sql;
