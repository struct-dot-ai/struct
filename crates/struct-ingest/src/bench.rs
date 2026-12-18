//! The benchmark build (`--features bench`). It is never part of a deployed build: every hook in
//! this crate's modules sits behind `#[cfg(feature = "bench")]`.
//!
//! - **Parameters.** Each capacity limit in [`Params`] reads `INGEST_BENCH_<NAME>` once, at
//!   startup, and defaults to the constant every deployed build uses.
//! - **Measurements.** Stage timings, requests by signal and content encoding, responses by
//!   status, requests in flight, admission refusals, the Tokio runtime and the container's cgroup
//!   CPU and memory, as Prometheus text ([`write_requests`], [`write_runtime`]) that the binary
//!   linking this crate serves on a port of its own.

use std::{
    str::FromStr,
    sync::{
        atomic::{AtomicI64, AtomicU64, Ordering::Relaxed},
        OnceLock,
    },
    time::{Duration, Instant},
};

use axum::{extract::Request, http::header, middleware::Next, response::Response};

use crate::admission::Admission;
use crate::state::Ingest;

/// axum's default request body limit, which deployed builds keep (`limits.rs:WIRE_BODY_LIMIT`).
const AXUM_DEFAULT_BODY_LIMIT: usize = crate::limits::WIRE_BODY_LIMIT;

/// The limits of this crate the benchmark varies. Defaults are the constants deployed builds use.
#[derive(Debug, Clone, PartialEq)]
pub struct Params {
    pub max_body_size: usize,
    pub body_limit_bytes: usize,
    pub max_decompressed_body_size: usize,
    pub max_concurrent_gzip_bodies: usize,
    pub inline_check_max_bytes: usize,
}

impl Params {
    /// The parameters `lookup` gives, each defaulting to the constant deployed builds use.
    pub fn from(lookup: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            max_body_size: parameter(
                &lookup,
                "INGEST_BENCH_MAX_BODY_SIZE",
                crate::limits::MAX_BODY_SIZE,
            ),
            body_limit_bytes: parameter(
                &lookup,
                "INGEST_BENCH_BODY_LIMIT_BYTES",
                AXUM_DEFAULT_BODY_LIMIT,
            ),
            max_decompressed_body_size: parameter(
                &lookup,
                "INGEST_BENCH_MAX_DECOMPRESSED_BODY_SIZE",
                crate::limits::MAX_DECOMPRESSED_BODY_SIZE,
            ),
            max_concurrent_gzip_bodies: parameter(
                &lookup,
                "INGEST_BENCH_MAX_CONCURRENT_GZIP_BODIES",
                crate::limits::MAX_CONCURRENT_GZIP_BODIES,
            ),
            inline_check_max_bytes: parameter(
                &lookup,
                "INGEST_BENCH_INLINE_CHECK_MAX_BYTES",
                crate::limits::INLINE_CHECK_MAX_BYTES,
            ),
        }
    }
}

/// One benchmark parameter, `default` when `lookup` has none. A value that does not parse stops
/// the build from starting, naming the parameter.
pub fn parameter<T: FromStr>(
    lookup: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: T,
) -> T {
    match lookup(name) {
        None => default,
        Some(raw) => raw
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("benchmark parameter {name} has an invalid value {raw:?}")),
    }
}

/// A benchmark parameter given in milliseconds.
pub fn millis(lookup: &impl Fn(&str) -> Option<String>, name: &str, default: Duration) -> Duration {
    Duration::from_millis(parameter(lookup, name, default.as_millis() as u64))
}

static PARAMS: OnceLock<Params> = OnceLock::new();

/// The parameters, read from the environment on first use.
pub fn params() -> &'static Params {
    PARAMS.get_or_init(|| Params::from(|name| std::env::var(name).ok()))
}

/// Upper bounds, in seconds, of the latency histogram buckets.
const BUCKETS: [f64; 16] = [
    0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5,
    5.0, 10.0,
];

struct Histogram {
    // One count per bucket plus +Inf; cumulative only when rendered.
    buckets: [AtomicU64; BUCKETS.len() + 1],
    sum_ns: AtomicU64,
    count: AtomicU64,
}

impl Histogram {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; BUCKETS.len() + 1],
            sum_ns: AtomicU64::new(0),
            count: AtomicU64::new(0),
        }
    }

    fn observe(&self, elapsed: Duration) {
        let seconds = elapsed.as_secs_f64();
        let bucket = BUCKETS
            .iter()
            .position(|bound| seconds <= *bound)
            .unwrap_or(BUCKETS.len());
        self.buckets[bucket].fetch_add(1, Relaxed);
        self.sum_ns.fetch_add(elapsed.as_nanos() as u64, Relaxed);
        self.count.fetch_add(1, Relaxed);
    }

    fn render(&self, out: &mut String, name: &str, labels: &str) {
        let mut cumulative = 0;
        for (bucket, bound) in BUCKETS
            .iter()
            .map(Some)
            .chain(std::iter::once(None))
            .enumerate()
        {
            cumulative += self.buckets[bucket].load(Relaxed);
            let le = bound.map_or_else(|| "+Inf".to_string(), |bound| bound.to_string());
            out.push_str(&format!(
                "{name}_bucket{{{labels},le=\"{le}\"}} {cumulative}\n"
            ));
        }
        let sum = self.sum_ns.load(Relaxed) as f64 / 1e9;
        out.push_str(&format!("{name}_sum{{{labels}}} {sum}\n"));
        out.push_str(&format!(
            "{name}_count{{{labels}}} {}\n",
            self.count.load(Relaxed)
        ));
    }
}

/// The request stages that are timed.
#[derive(Clone, Copy)]
pub enum Stage {
    /// The whole request, from routing to the response (the middleware).
    Request,
    /// Admission's `admit`: the key lookup.
    Auth,
    /// Gzip expansion: the attempt on the request's task for a small body and, when that gives
    /// nothing or the body is larger, `gunzip_limited` on the blocking pool, including the wait
    /// for a blocking thread.
    Gunzip,
    /// The OTLP decode check on the async worker (bodies up to the inline limit).
    CheckInline,
    /// The OTLP decode check on the blocking pool (larger bodies).
    CheckBlocking,
    /// `RecordQueue::send`: waiting for room in the producer buffer, then the acknowledgement.
    Produce,
}

const STAGES: [(Stage, &str); 6] = [
    (Stage::Request, "request"),
    (Stage::Auth, "auth"),
    (Stage::Gunzip, "gunzip"),
    (Stage::CheckInline, "check_inline"),
    (Stage::CheckBlocking, "check_blocking"),
    (Stage::Produce, "produce"),
];

/// Refusals counted where they happen; every other outcome shows in the status counts.
#[derive(Clone, Copy)]
pub enum Refusal {
    /// 503: the gzip bodies admitted per replica were all in flight.
    GzipBusy,
    /// 503: the key could not be checked.
    KeyUnavailable,
    /// 503: the queue did not take the record in time.
    QueueUnavailable,
    /// 503: every request permit was taken (`admission.rs:admit`, `INGEST_MAX_IN_FLIGHT`).
    Overloaded,
}

const REFUSALS: [(Refusal, &str); 4] = [
    (Refusal::GzipBusy, "gzip_busy"),
    (Refusal::KeyUnavailable, "key_unavailable"),
    (Refusal::QueueUnavailable, "queue_unavailable"),
    (Refusal::Overloaded, "overloaded"),
];

const SIGNALS: [&str; 4] = ["traces", "metrics", "logs", "other"];
const ENCODINGS: [&str; 2] = ["identity", "gzip"];
const STATUSES: [u16; 12] = [200, 202, 400, 401, 404, 405, 413, 415, 500, 502, 503, 0];

struct Metrics {
    stages: [Histogram; STAGES.len()],
    refusals: [AtomicU64; REFUSALS.len()],
    requests: [[AtomicU64; ENCODINGS.len()]; SIGNALS.len()],
    // The last slot counts every status not listed.
    statuses: [AtomicU64; STATUSES.len()],
    wire_bytes: AtomicU64,
    decoded_bytes: AtomicU64,
    in_flight: AtomicI64,
}

static METRICS: Metrics = Metrics {
    stages: [const { Histogram::new() }; STAGES.len()],
    refusals: [const { AtomicU64::new(0) }; REFUSALS.len()],
    requests: [const { [const { AtomicU64::new(0) }; ENCODINGS.len()] }; SIGNALS.len()],
    statuses: [const { AtomicU64::new(0) }; STATUSES.len()],
    wire_bytes: AtomicU64::new(0),
    decoded_bytes: AtomicU64::new(0),
    in_flight: AtomicI64::new(0),
};

/// Record how long a stage took, from `started`.
pub fn stage(stage: Stage, started: Instant) {
    METRICS.stages[stage as usize].observe(started.elapsed());
}

pub fn refused(refusal: Refusal) {
    METRICS.refusals[refusal as usize].fetch_add(1, Relaxed);
}

/// The body length after gzip, as forwarded.
pub fn decoded(bytes: usize) {
    METRICS.decoded_bytes.fetch_add(bytes as u64, Relaxed);
}

/// Decrements the in-flight count however the request ends, a dropped connection included.
struct InFlight;

impl InFlight {
    fn enter() -> Self {
        METRICS.in_flight.fetch_add(1, Relaxed);
        Self
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        METRICS.in_flight.fetch_sub(1, Relaxed);
    }
}

/// Router middleware: requests in flight, the whole request's time, and counts by signal,
/// content encoding and status.
pub async fn observe(request: Request, next: Next) -> Response {
    let signal = match request.uri().path() {
        "/v1/traces" => 0,
        "/v1/metrics" => 1,
        "/v1/logs" => 2,
        _ => 3,
    };
    let headers = request.headers();
    let gzip = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let value = value.trim();
            value.eq_ignore_ascii_case("gzip") || value.eq_ignore_ascii_case("x-gzip")
        });
    let wire = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let _in_flight = InFlight::enter();
    let started = Instant::now();
    let response = next.run(request).await;
    stage(Stage::Request, started);
    METRICS.requests[signal][usize::from(gzip)].fetch_add(1, Relaxed);
    METRICS.wire_bytes.fetch_add(wire, Relaxed);
    let status = response.status().as_u16();
    let slot = STATUSES
        .iter()
        .position(|code| *code == status)
        .unwrap_or(STATUSES.len() - 1);
    METRICS.statuses[slot].fetch_add(1, Relaxed);
    response
}

/// One sample in Prometheus text.
pub fn gauge(out: &mut String, name: &str, labels: &str, value: impl std::fmt::Display) {
    if labels.is_empty() {
        out.push_str(&format!("{name} {value}\n"));
    } else {
        out.push_str(&format!("{name}{{{labels}}} {value}\n"));
    }
}

/// A cgroup v2 value as a Prometheus sample: `max` (no limit) is `+Inf`, not a bare word.
fn cgroup_value(raw: &str) -> &str {
    match raw.trim() {
        "max" => "+Inf",
        value => value,
    }
}

/// The requests' measurements, from which replica answered to the gzip permits in use.
pub fn write_requests<A: Admission>(out: &mut String, state: &Ingest<A>) {
    // Which replica answered: behind a load balancer, a scrape lands on any one of them.
    let replica = std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".into());
    gauge(
        out,
        "ingest_bench_replica_info",
        &format!("name=\"{replica}\""),
        1,
    );
    for (stage, name) in STAGES {
        METRICS.stages[stage as usize].render(
            out,
            "ingest_bench_stage_seconds",
            &format!("stage=\"{name}\""),
        );
    }
    for (refusal, name) in REFUSALS {
        gauge(
            out,
            "ingest_bench_refused_total",
            &format!("reason=\"{name}\""),
            METRICS.refusals[refusal as usize].load(Relaxed),
        );
    }
    for (signal, signal_name) in SIGNALS.iter().enumerate() {
        for (encoding, encoding_name) in ENCODINGS.iter().enumerate() {
            let labels = format!("signal=\"{signal_name}\",content_encoding=\"{encoding_name}\"");
            gauge(
                out,
                "ingest_bench_requests_total",
                &labels,
                METRICS.requests[signal][encoding].load(Relaxed),
            );
        }
    }
    for (slot, code) in STATUSES.iter().enumerate() {
        let label = if *code == 0 {
            "other".to_string()
        } else {
            code.to_string()
        };
        gauge(
            out,
            "ingest_bench_responses_total",
            &format!("status=\"{label}\""),
            METRICS.statuses[slot].load(Relaxed),
        );
    }
    gauge(
        out,
        "ingest_bench_wire_bytes_total",
        "",
        METRICS.wire_bytes.load(Relaxed),
    );
    gauge(
        out,
        "ingest_bench_decoded_bytes_total",
        "",
        METRICS.decoded_bytes.load(Relaxed),
    );
    gauge(
        out,
        "ingest_bench_in_flight_requests",
        "",
        METRICS.in_flight.load(Relaxed),
    );
    let admitted = params().max_concurrent_gzip_bodies;
    gauge(out, "ingest_bench_gzip_permits", "", admitted);
    gauge(
        out,
        "ingest_bench_gzip_permits_in_use",
        "",
        admitted.saturating_sub(state.gzip_permits.available_permits()),
    );
}

/// The process's measurements: the Tokio runtime, and the container's cgroup CPU and memory.
pub fn write_runtime(out: &mut String) {
    let runtime = tokio::runtime::Handle::current().metrics();
    gauge(out, "ingest_bench_tokio_workers", "", runtime.num_workers());
    gauge(
        out,
        "ingest_bench_tokio_alive_tasks",
        "",
        runtime.num_alive_tasks(),
    );
    gauge(
        out,
        "ingest_bench_tokio_global_queue_depth",
        "",
        runtime.global_queue_depth(),
    );
    for worker in 0..runtime.num_workers() {
        let busy = runtime.worker_total_busy_duration(worker).as_secs_f64();
        gauge(
            out,
            "ingest_bench_tokio_worker_busy_seconds_total",
            &format!("worker=\"{worker}\""),
            busy,
        );
    }
    // cgroup v2, as Linux containers see it. Missing files (macOS) leave these out.
    if let Ok(cpu) = std::fs::read_to_string("/sys/fs/cgroup/cpu.stat") {
        for line in cpu.lines() {
            if let Some((key, value)) = line.split_once(' ') {
                if matches!(
                    key,
                    "usage_usec" | "nr_periods" | "nr_throttled" | "throttled_usec"
                ) {
                    gauge(
                        out,
                        &format!("ingest_bench_cgroup_cpu_{key}"),
                        "",
                        value.trim(),
                    );
                }
            }
        }
    }
    for file in ["memory.current", "memory.peak", "memory.max"] {
        if let Ok(value) = std::fs::read_to_string(format!("/sys/fs/cgroup/{file}")) {
            gauge(
                out,
                &format!("ingest_bench_cgroup_{}", file.replace('.', "_")),
                "",
                cgroup_value(&value),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "INGEST_BENCH_MAX_BODY_SIZE")]
    fn an_invalid_parameter_stops_the_build_from_starting() {
        Params::from(|name| (name == "INGEST_BENCH_MAX_BODY_SIZE").then(|| "five".into()));
    }

    #[test]
    fn an_unlimited_cgroup_value_is_infinity() {
        assert_eq!(cgroup_value("max\n"), "+Inf");
        assert_eq!(cgroup_value("536870912\n"), "536870912");
    }

    #[test]
    fn histograms_render_cumulative_buckets() {
        let histogram = Histogram::new();
        histogram.observe(Duration::from_micros(50));
        histogram.observe(Duration::from_millis(3));
        histogram.observe(Duration::from_secs(20));
        let mut out = String::new();
        histogram.render(&mut out, "x", "stage=\"auth\"");
        assert!(
            out.contains("x_bucket{stage=\"auth\",le=\"0.0001\"} 1\n"),
            "{out}"
        );
        assert!(
            out.contains("x_bucket{stage=\"auth\",le=\"0.005\"} 2\n"),
            "{out}"
        );
        assert!(
            out.contains("x_bucket{stage=\"auth\",le=\"10\"} 2\n"),
            "{out}"
        );
        assert!(
            out.contains("x_bucket{stage=\"auth\",le=\"+Inf\"} 3\n"),
            "{out}"
        );
        assert!(out.contains("x_count{stage=\"auth\"} 3\n"), "{out}");
    }
}
