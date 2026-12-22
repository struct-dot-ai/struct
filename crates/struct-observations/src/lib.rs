//! The Observation consumer, as a library: it reads native Observation batches (format 2), checks
//! each record against its definition, and writes events and spans as typed rows to ClickHouse,
//! health records and metric points as OTLP, and each refused record as a dead letter.
//!
//! - [`process`] is one batch in, everything it writes described: a pure function of the batch
//!   and its definitions, so the same batch always gives the same bytes and a batch written twice
//!   is dropped by ClickHouse's deduplication.
//! - [`typed`] is the typed rows' serialiser and [`clickhouse`] their inserts.
//! - [`run`] is the loop: where batches come from is a [`source::BatchSource`], where the OTLP and
//!   the dead letters go are a [`sink::OtlpSink`] and a [`sink::DeadLetterSink`], and what the
//!   deployment decides per batch is a [`run::Deployment`].
//! - [`definitions`] reads definitions through a [`definitions::Lookup`], with a cache in front.
//!
//! A batch is acknowledged to its source only after everything it produced is acknowledged, so a
//! batch is written at least once and never lost once acknowledged.
//!
//! # One installation, with no queue
//!
//! - [`channel`]: ingest hands batches to the consumer in the same process, through a bounded
//!   channel with back-pressure; a batch is acknowledged to its sender once it is written.
//! - [`installation::Installation`]: definitions from the installation's store ([`store`] keeps
//!   them in memory; the PostgreSQL store answers the same lookup), and typed rows with no
//!   leading columns.
//! - [`collector::CollectorSink`]: health records and metric points go to the collector beside the
//!   consumer, over OTLP/HTTP.
//! - [`dead_letter_table::ClickHouseDeadLetters`]: dead letters go to a ClickHouse table beside
//!   the typed rows.

pub mod channel;
pub mod clickhouse;
pub mod collector;
pub mod combine;
pub mod dead_letter_table;
pub mod deadletter;
pub mod definitions;
pub mod event_times;
pub mod fence;
pub mod installation;
pub mod native;
pub mod process;
pub mod run;
pub mod settings;
pub mod shared;
pub mod sink;
pub mod source;
pub mod store;
pub mod typed;
