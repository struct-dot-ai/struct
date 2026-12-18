//! Admission: who may send telemetry, decided in three steps around the replica's own limits.
//!
//! The pipeline is generic over an [`Admission`]. It owns the limits that protect the process
//! (the declared size, the request permits, the body sizes, gzip) and asks admission three
//! things:
//!
//! 1. [`Admission::screen`], before a request takes a permit or has its body read: refuse what
//!    can never be accepted, without waiting on anything.
//! 2. [`Admission::after_permit`], holding the permit, still before the body is read.
//! 3. [`Admission::admit`], once the content type and encoding are checked and before the body
//!    is decoded: who sent it, or the answer that refuses it.
//!
//! What `admit` returns ([`Admission::Admitted`]) travels with the request. The pipeline never
//! reads it; it only asks it for the headers its forward and its record carry, and gives it the
//! events its log lines report ([`Admitted`]). One installation's admission
//! ([`crate::installation`]) returns `()`: a key is valid or not, and there is nothing more to
//! say about who sent it.

use std::{
    future::Future,
    hash::Hash,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};

#[cfg(feature = "bench")]
use crate::bench;
use crate::events::{log_event, Event};
#[cfg_attr(feature = "bench", allow(unused_imports))]
use crate::limits::WIRE_BODY_LIMIT;
use crate::limits::{body_too_large, declared_length, service_unavailable};
use crate::queue::Measures;
use crate::state::Ingest;

pub const SIGNED_API_PREFIX: &str = "sk-v1.";
pub const SIGNED_INGEST_PREFIX: &str = "pk-v2.";

/// Recognize the scheme even on malformed keys. This is not signature verification.
pub fn signed_prefix(key: &str) -> Option<&'static str> {
    [SIGNED_API_PREFIX, SIGNED_INGEST_PREFIX]
        .into_iter()
        .find(|prefix| key.starts_with(prefix))
}

/// Authentication outcomes, not delivery outcomes. Count only decisions about a presented
/// key, never overload, unavailable stores or missing credentials. No key-specific labels.
#[derive(Default)]
pub struct KeyUsage {
    sk_v1_authenticated: AtomicU64,
    sk_v1_refused: AtomicU64,
    legacy_authenticated: AtomicU64,
    legacy_refused: AtomicU64,
}

impl KeyUsage {
    pub fn record(&self, key: &str, authenticated: bool) {
        let counter = match (key.starts_with(SIGNED_API_PREFIX), authenticated) {
            (true, true) => &self.sk_v1_authenticated,
            (true, false) => &self.sk_v1_refused,
            (false, true) => &self.legacy_authenticated,
            (false, false) => &self.legacy_refused,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn report(&self) {
        let sk_v1_authenticated = self.sk_v1_authenticated.swap(0, Ordering::Relaxed);
        let sk_v1_refused = self.sk_v1_refused.swap(0, Ordering::Relaxed);
        let legacy_authenticated = self.legacy_authenticated.swap(0, Ordering::Relaxed);
        let legacy_refused = self.legacy_refused.swap(0, Ordering::Relaxed);
        if sk_v1_authenticated + sk_v1_refused + legacy_authenticated + legacy_refused > 0 {
            tracing::info!(
                target: crate::LOG_TARGET,
                sk_v1_authenticated,
                sk_v1_refused,
                legacy_authenticated,
                legacy_refused,
                "Ingest authentication totals"
            );
        }
    }
}

/// What a request admission let in carries through the pipeline. The pipeline asks it for what
/// goes with the request downstream and tells it what happened, and nothing else.
pub trait Admitted: Clone + Ord + Hash + Send + Sync + std::fmt::Debug + 'static {
    /// Headers for the request forwarded to the collector, beside its content type.
    fn forward_headers(&self, _headers: &mut HeaderMap) {}

    /// Headers for the record queued for the request, in the order they are attached.
    fn record_headers(&self, _measures: &Measures) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    /// Log what happened to the request ([`log_event!`] writes every line). The default adds
    /// nothing of its own to the event's fields.
    fn log(&self, event: Event<'_>) {
        log_event!(event,);
    }
}

/// One installation's requests are admitted as nobody in particular.
impl Admitted for () {}

/// What [`Admission::screen`] decided.
#[derive(Debug)]
pub enum Screened<T> {
    /// On to the permit; `T` is what [`Admission::after_permit`] needs.
    Pass(T),
    /// Answered at once: no permit taken and the body never read.
    Refuse(Response),
}

/// Who may send telemetry to this ingest, and what their requests carry.
pub trait Admission: Send + Sync + 'static {
    /// What admission returns for a request it lets in.
    type Admitted: Admitted;
    /// What [`Self::screen`] hands to [`Self::after_permit`].
    type Held: Send;

    /// Before the request takes a permit or has its body read, with the key it carries
    /// ([`ingest_key`]), if any. Never waits on anything slower than memory: a refusal here is
    /// what keeps made-up keys and floods from costing a permit.
    fn screen(&self, key: Option<&str>) -> impl Future<Output = Screened<Self::Held>> + Send;

    /// Holding the request's permit, before its body is read.
    fn after_permit(&self, held: Self::Held) -> impl Future<Output = Result<(), Response>> + Send;

    /// Once the request's content type and encoding are checked, before its body is decoded:
    /// who sent the key, or the answer that refuses it.
    fn admit(&self, key: &str) -> impl Future<Output = Result<Self::Admitted, Response>> + Send;

    /// Once every `TOTALS_INTERVAL`, right after the `Telemetry totals` lines: admission's own
    /// lines that account for the same window.
    fn report_totals(&self) {}

    /// Once every `TOTALS_INTERVAL`, right after `Requests refused at capacity`: the requests
    /// admission refused at the door since its last report.
    fn report_refusals(&self) {}
}

/// The answer to a request that carries no key the pipeline can read ([`ingest_key`]).
pub fn missing_key() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        "Missing X-Struct-Ingest-Key header",
    )
        .into_response()
}

/// Admission for the OTLP routes and the Observation batch route. A request holds one of the replica's permits from
/// before its body is read until its answer is ready, however it ends: the permit drops with this
/// future, so an answer, an error, a timeout inside the handler and a sender that hangs up all
/// give it back. With none free the request gets 503 at once and its body is never read; hyper
/// then closes the connection unless the rest of the body had already arrived. Refusals are
/// counted here and logged once per `TOTALS_INTERVAL` (`log_refusals`), never per request.
///
/// First, a request that declares a body over `WIRE_BODY_LIMIT` can never be accepted, so it gets
/// that 413 at once, at capacity or not, without a permit and without its body being read: a
/// retryable 503 would only send it back. A body whose length is not declared can only be judged
/// as it is read, after it is admitted. Next, admission screens the key the same way, at once and
/// at capacity or not ([`Admission::screen`]), and checks again once the permit is held
/// ([`Admission::after_permit`]). Where the server set a batch queue gate, an Observation batch
/// request is refused the same way, before the permit, while that queue is nearly full
/// ([`Ingest::refuse_batches_while_queue_full`]).
pub async fn admit<A: Admission>(
    State(state): State<Arc<Ingest<A>>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let wire_limit = limit!(WIRE_BODY_LIMIT, body_limit_bytes) as u64;
    if declared_length(request.headers()).is_some_and(|length| length > wire_limit) {
        return body_too_large();
    }
    let held = match state.admission.screen(ingest_key(request.headers())).await {
        Screened::Pass(held) => held,
        Screened::Refuse(refusal) => return refusal,
    };
    if request.uri().path() == crate::observations::BATCHES_PATH
        && state
            .batch_queue_gate
            .as_ref()
            .is_some_and(|queue| queue.is_at_least(crate::limits::QUEUE_ADMISSION_PERCENT))
    {
        state
            .refused_queue_full
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return service_unavailable("Telemetry queue is full; retry");
    }
    let Ok(_permit) = state.request_permits.try_acquire() else {
        state
            .refused_at_capacity
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "bench")]
        bench::refused(bench::Refusal::Overloaded);
        return service_unavailable("Ingest is at capacity; retry");
    };
    if let Err(refusal) = state.admission.after_permit(held).await {
        return refusal;
    }
    next.run(request).await
}

/// The key a request carries. A request with `x-struct-ingest-key` is read from that
/// header alone, as it always was: a value that is not visible ASCII is no key. Without it, the
/// key may come as `Authorization: Bearer <key>`, parsed as the server's `_bearer_credential`
/// does: the scheme in any case, then a space, the rest trimmed. Only an ingest key (`pk-`) or
/// a signed API key (`sk-v1.`) is taken from there; an opaque API key or a machine token is no key, so
/// it is never looked up or logged. Either way the key then takes the same lookup, and neither
/// header is forwarded (`forward_to_collector` and the queue send only what admission adds).
/// `admit` (screening) and the handler (admission) both read the key here, so the screen judges
/// exactly the key the lookup would see.
pub fn ingest_key(headers: &HeaderMap) -> Option<&str> {
    if let Some(value) = headers.get("x-struct-ingest-key") {
        return value.to_str().ok();
    }
    let value = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let (scheme, credential) = value.split_once(' ')?;
    let key = credential.trim();
    (scheme.eq_ignore_ascii_case("bearer")
        && (key.starts_with("pk-") || key.starts_with(SIGNED_API_PREFIX)))
    .then_some(key)
}
