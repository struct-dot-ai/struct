//! What happened to an admitted request, for its log line.
//!
//! The pipeline never names who sent a request: admission decides that, and the pipeline only
//! carries what admission returned ([`crate::admission::Admitted`]). So the lines about an
//! admitted request are not logged where they happen. The pipeline reports an [`Event`] to
//! the admitted value, and [`log_event!`] writes the line, with whatever fields the admitted
//! value adds in front of the event's own. Each line is written here once, with its level,
//! target, message and fields; one installation adds no fields, and the cloud adds the fields
//! that name its sender.

use struct_observation_codec::Limit;

use crate::telemetry::Totals;

/// What happened to an admitted request, with everything its log line says about it.
#[derive(Debug)]
pub enum Event<'a> {
    /// A gzip body refused on arrival or while it was decoded: `reason` is `busy`, `too_large`
    /// or `invalid`.
    GzipRefused { path: &'a str, reason: &'static str },
    /// A body on the Observation batch route in neither format this route reads.
    UnsupportedBatchFormat,
    /// A compact Observation batch refused on arrival: no gzip permit was free for its decode.
    BatchBusy { path: &'a str },
    /// An OTLP body the decode check refused (`400`).
    MalformedOtlp {
        path: &'a str,
        encoding: &'static str,
    },
    /// A request that passed every check, on its way to the sink.
    Ingesting {
        path: &'a str,
        body_bytes: u64,
        decoded_bytes: usize,
    },
    /// An all-native Observation batch that passed its framing check, on its way to the queue.
    IngestingBatch {
        path: &'static str,
        body_bytes: u64,
        decoded_bytes: usize,
        records: usize,
    },
    /// The queue stored the request's record.
    Queued { topic: &'a str },
    /// The queue refused an OTLP request's record for its size: the sender's (`413`).
    RecordTooLarge {
        topic: &'a str,
        decoded_bytes: usize,
    },
    /// The queue refused an all-native batch for its size: a topic set up wrongly, so Struct's,
    /// and answered as an outage.
    BatchTooLargeForQueue {
        topic: &'a str,
        decoded_bytes: usize,
    },
    /// The queue did not store the record.
    QueueFailed { topic: &'a str, error: &'a str },
    /// The task that framed an all-native batch on the blocking pool failed.
    BatchCheckFailed { error: &'a str },
    /// An all-native batch refused whole.
    BatchRefused {
        reason: &'static str,
        detail: &'a str,
        decoded_bytes: usize,
    },
    /// The collector accepted the forwarded request.
    Forwarded,
    /// A compact batch whose definitions were fetched found no gzip permit for its second decode.
    RebuildBusy,
    /// A compact batch still missing a definition after every one it names was pinned: a bug.
    StillUnresolved,
    /// A compact batch that does not read.
    MalformedCompactBatch { reason: &'static str },
    /// A compact batch over one of the format's limits.
    CompactBatchOverLimit { limit: Limit },
    /// A compact batch naming more definition bytes than one batch may.
    TooManyDefinitionBytes { limit_bytes: usize },
    /// A compact batch refused because definitions it names could not be resolved.
    DefinitionsUnresolved {
        reason: &'static str,
        unresolved: usize,
        encoding_ids: &'a str,
    },
    /// The definition store could not answer a fetch.
    DefinitionLookupFailed { error: &'a str },
    /// Stored definition text that is not the definition its encoding ID names.
    DefinitionMismatch {
        encoding_id: &'a str,
        source: &'static str,
    },
    /// What one sender sent to one path in one encoding over `window_ms`: the `Telemetry totals`
    /// line.
    Totals {
        path: &'static str,
        encoding: &'static str,
        totals: &'a Totals,
        window_ms: u64,
    },
}

/// Write `$event`'s line, with `$who` (the admitted value's own fields, each `name = value,`)
/// in front of the event's fields:
///
/// ```ignore
/// log_event!(event,); // one installation: no fields of its own
/// log_event!(event, sender = %sender,); // fields come first, then the event's
/// ```
///
/// Alerts and queries match these messages and field names: change one only together with its
/// readers. Exported, so an admission defined outside this crate writes its lines here too.
#[macro_export]
macro_rules! log_event {
    ($event:expr, $($who:tt)*) => {
        match $event {
            $crate::events::Event::GzipRefused { path, reason } => ::tracing::warn!(
                target: "struct_ingest",
                $($who)* path = %path, reason, "Gzip body refused"
            ),
            $crate::events::Event::UnsupportedBatchFormat => ::tracing::warn!(
                target: "struct_ingest",
                $($who)* reason = "unsupported_format_version", "Observation batch refused"
            ),
            $crate::events::Event::BatchBusy { path } => ::tracing::warn!(
                target: "struct_ingest",
                $($who)* path = %path, reason = "busy", "Observation batch refused"
            ),
            $crate::events::Event::MalformedOtlp { path, encoding } => ::tracing::warn!(
                target: "struct_ingest",
                $($who)* path = %path, encoding, "Malformed OTLP body refused"
            ),
            $crate::events::Event::Ingesting { path, body_bytes, decoded_bytes } => ::tracing::debug!(
                target: "struct_ingest",
                $($who)* path = %path, body_bytes, decoded_bytes, "Ingesting telemetry"
            ),
            $crate::events::Event::IngestingBatch { path, body_bytes, decoded_bytes, records } => ::tracing::debug!(
                target: "struct_ingest",
                $($who)* path, body_bytes, decoded_bytes, records, "Ingesting telemetry"
            ),
            $crate::events::Event::Queued { topic } => ::tracing::debug!(
                target: "struct_ingest",
                $($who)* topic = %topic, "Queued"
            ),
            $crate::events::Event::RecordTooLarge { topic, decoded_bytes } => ::tracing::warn!(
                target: "struct_ingest",
                $($who)* topic = %topic, decoded_bytes, "Record too large for the queue"
            ),
            $crate::events::Event::BatchTooLargeForQueue { topic, decoded_bytes } => ::tracing::error!(
                target: "struct_ingest",
                $($who)* topic = %topic, decoded_bytes, "Record too large for the queue"
            ),
            $crate::events::Event::QueueFailed { topic, error } => ::tracing::error!(
                target: "struct_ingest",
                $($who)* topic = %topic, error = %error, "Failed to queue"
            ),
            $crate::events::Event::BatchCheckFailed { error } => ::tracing::error!(
                target: "struct_ingest",
                $($who)* error = %error, "Observation batch check task failed"
            ),
            $crate::events::Event::BatchRefused { reason, detail, decoded_bytes } => ::tracing::warn!(
                target: "struct_ingest",
                $($who)* reason, detail = %detail, decoded_bytes, "Observation batch refused"
            ),
            $crate::events::Event::Forwarded => ::tracing::debug!(
                target: "struct_ingest",
                $($who)* "Forwarded to collector"
            ),
            $crate::events::Event::RebuildBusy => ::tracing::warn!(
                target: "struct_ingest::observations",
                $($who)* reason = "busy", "Observation batch refused"
            ),
            $crate::events::Event::StillUnresolved => ::tracing::error!(
                target: "struct_ingest::observations",
                $($who)* "Observation batch still unresolved after its definitions were pinned"
            ),
            $crate::events::Event::MalformedCompactBatch { reason } => ::tracing::warn!(
                target: "struct_ingest::observations",
                $($who)* reason, "Malformed observation batch refused"
            ),
            $crate::events::Event::CompactBatchOverLimit { limit } => ::tracing::warn!(
                target: "struct_ingest::observations",
                $($who)* limit = ?limit, "Observation batch over a limit refused"
            ),
            $crate::events::Event::TooManyDefinitionBytes { limit_bytes } => ::tracing::warn!(
                target: "struct_ingest::observations",
                $($who)* limit_bytes, "Observation batch names too many definition bytes; refused"
            ),
            $crate::events::Event::DefinitionsUnresolved { reason, unresolved, encoding_ids } => ::tracing::warn!(
                target: "struct_ingest::observations",
                $($who)* reason, unresolved, encoding_ids = %encoding_ids,
                "Observation batch refused: definitions unresolved"
            ),
            $crate::events::Event::DefinitionLookupFailed { error } => ::tracing::debug!(
                target: "struct_ingest::observations",
                $($who)* error = %error, "Observation definition lookup failed"
            ),
            $crate::events::Event::DefinitionMismatch { encoding_id, source } => ::tracing::warn!(
                target: "struct_ingest::observations",
                $($who)* encoding_id = %encoding_id, source,
                "Stored observation definition does not match its encoding ID"
            ),
            $crate::events::Event::Totals { path, encoding, totals, window_ms } => ::tracing::info!(
                target: "struct_ingest",
                $($who)* path, encoding,
                received = totals.received,
                accepted = totals.accepted,
                body_bytes = totals.body_bytes,
                decoded_bytes = totals.decoded_bytes,
                max_body_bytes = totals.max_body_bytes,
                window_ms,
                "Telemetry totals"
            ),
        }
    };
}
pub use crate::log_event;
