//! Telemetry intake: OTLP over HTTP and Observation batches, for one installation.
//!
//! The [`sink`] picks where an accepted request goes:
//! - forwarded to the OTel Collector over OTLP/HTTP; 200 with an OTLP response once the
//!   collector accepted it.
//! - written to a record queue ([`queue::RecordQueue`]): a Kafka or Redpanda producer, which the
//!   binary that links this crate supplies, or the queue inside the process ([`in_process`]); 200
//!   once the queue stored it. The body is first checked to be readable OTLP ([`otlp_check`]), so
//!   nothing the collector would drop reaches the queue.
//!
//! The pipeline never modifies telemetry content. The one transformation is
//! undoing gzip transport compression (`Content-Encoding: gzip`, the
//! OTLP/HTTP default for many exporters), with a cap on the decompressed
//! size, so downstream always receives plain OTLP. All OTLP processing is done
//! by the OTel Collector.
//!
//! `POST /v1/observations/batches` is the one route that is not OTLP on the
//! wire. An all-native batch ([`native_batches`]) is checked by its frames
//! and queued as sent for the Observation consumer; a compact batch
//! ([`observations`]) is rebuilt into the OTLP logs request it stands for,
//! then takes the `/v1/logs` path unchanged.
//!
//! The pipeline is generic over an [`Admission`](admission::Admission): the routes and the process
//! ([`routes`], [`server`]), one request ([`handler`]), the limits that protect the process
//! ([`limits`], [`body`]), the OTLP check and answers ([`otlp_check`], [`otlp_response`]),
//! Observation batches ([`observations`], [`native_batches`]), where accepted requests go
//! ([`sink`], [`queue`], [`in_process`]), the periodic lines ([`telemetry`], [`events`]) and one
//! installation's admission ([`installation`]). It never names who sent a request: an admission
//! decides that, and adds its own fields to the lines and its own headers to the queued records.

/// A capacity limit: the constant itself in every deployed build. The `bench` build reads the named
/// benchmark parameter instead, which defaults to the same constant.
#[cfg(not(feature = "bench"))]
macro_rules! limit {
    ($constant:expr, $parameter:ident) => {
        $constant
    };
}
#[cfg(feature = "bench")]
macro_rules! limit {
    ($constant:expr, $parameter:ident) => {
        crate::bench::params().$parameter
    };
}

/// A refusal's text: the deployed text in every deployed build; the bench build names the limit it
/// was given, since its parameters can move the boundary.
#[cfg(not(feature = "bench"))]
macro_rules! limit_message {
    ($deployed:expr, $($format:tt)*) => {
        $deployed
    };
}
#[cfg(feature = "bench")]
macro_rules! limit_message {
    ($deployed:expr, $($format:tt)*) => {
        format!($($format)*)
    };
}

/// The `target` of the process's own lines (start, drain, stop, totals), whichever module writes
/// them. Alerts and queries read a line's target with its message, so a binary that links this
/// crate gives its own such lines this target too.
pub const LOG_TARGET: &str = "struct_ingest";

pub mod admission;
pub mod body;
pub mod events;
pub mod handler;
pub mod host_sampler;
pub mod in_process;
pub mod installation;
pub mod limits;
pub mod logging;
pub mod native_batches;
pub mod observations;
pub mod otlp_check;
pub mod otlp_response;
pub mod queue;
pub mod routes;
pub mod server;
pub mod sink;
pub mod state;
pub mod telemetry;

#[cfg(feature = "bench")]
pub mod bench;
