//! Compact Observation format 2 (`SOC2`): format 1's layout plus the changes the part 1 end-state
//! spec lists under "Wire format 2". See `README.md`, section "Format 2", for the byte layout.
//!
//! - [`BatchEncoder`] builds one batch of event, span and metric point records.
//! - [`parse`](fn@parse) checks a batch without definitions: the header, the definition table and
//!   every record's frame. Ingest's framing check is this call. Record bodies are not read.
//! - [`decode_event`], [`decode_span`] and [`decode_metric_point`] read one record's body by
//!   the signature of the definition-table entry it names. A record that fails is refused
//!   alone ([`RecordError`]); the batch's other records are not affected.
//! - [`check_signature`], [`check_metric_signature`] and [`check_span_signature`] compare an
//!   entry's encoding ID, kind and signature with the stored event, metric or span definition;
//!   [`check_point`] compares a metric point's aggregate with its instrument, and [`check_span`] a
//!   span's contributions with their roles (a creator, then updates).
//! - [`record_refs`] lists the entries and trace IDs a record names, as far as its body reads,
//!   so a refused record can be dead-lettered with them; [`Standalone`] decodes it again alone.
//! - [`plan_logs`] and [`write_logs`] rebuild checked events into OTLP logs requests, and
//!   [`plan_metrics`] and [`write_metrics`] checked metric points into OTLP metrics requests, and
//!   [`plan_traces`] and [`write_traces`] checked spans into OTLP traces requests, each within a
//!   byte cap, cut at the same records every time.
//! - [`health`] holds the two built-in health definitions and the list of every built-in event
//!   definition ([`health::all`]), [`preview`] the built-in preview coverage receipt, and
//!   [`metrics`] the built-in self-metric definitions, that the consumer knows without a lookup.
//!
//! Format 1 stays beside it until the SDK and ingest switch; nothing here changes what format 1
//! means.

mod encode;
pub mod health;
mod logs;
mod metric_otlp;
pub mod metrics;
mod parse;
pub mod preview;
mod record;
mod traces;

pub use encode::{refusals_len, BatchEncoder};
pub use logs::{plan_logs, write_logs, LogInput, LogsPlan, ENCLOSING_SPAN_ID};
pub use metric_otlp::{plan_metrics, write_metrics, MetricInput, MetricsPlan};
pub use parse::{
    is_format2, parse, parse_header, parse_record_header, read_header, ArrayView, AttributeView,
    Attributes, Batch, Entry, Header, RecordFrame, RefusalCounterView, ScopeView,
};
pub use record::{
    check_metric_signature, check_point, check_signature, check_span, check_span_signature,
    decode_event, decode_metric_point, decode_span, record_refs, DecodedAggregate, DecodedBuckets,
    DecodedContribution, DecodedEvent, DecodedExponentialHistogram, DecodedLink,
    DecodedMetricPoint, DecodedSpan, RecordContext, RecordError, RecordRefs, Standalone,
};
pub use traces::{plan_traces, write_traces, TraceInput, TracesPlan};

pub use crate::{Binding, FieldState, FieldValue, TraceContext, Value, ValueType};

/// The first four bytes of every format 2 batch.
pub const MAGIC: &[u8; 4] = b"SOC2";
/// Largest refusal-count section of a header, in bytes: reason totals and per-definition
/// counters together. The SDK carries what fits and rotates the rest (the values are
/// cumulative, so a reader keeps the largest).
pub const MAX_REFUSAL_BYTES: usize = 64 * 1024;
/// Longest refusal reason name, in bytes. A name is lowercase ASCII letters, digits and `_`.
pub const MAX_REASON_BYTES: usize = 64;
/// Most refusal reasons one header names.
pub const MAX_REASONS: usize = 64;
/// Most links on one span.
pub const MAX_LINKS: usize = 4;
/// Most contributions to one span, as many as a batch has entries (a slot may repeat).
pub const MAX_CONTRIBUTIONS: usize = crate::MAX_DEFINITIONS;
/// Most resource attributes.
pub const MAX_RESOURCE_ATTRIBUTES: usize = 256;
/// Largest rebuilt OTLP resource and scope together, in bytes. Every request of a batch
/// repeats them, so this bounds what a batch's own bytes can add to each request.
pub const MAX_HEADER_OTLP_BYTES: usize = 128 * 1024;
/// Most bytes the liveness ages and refusal counts take after the record header. The encoder
/// keeps this much of [`crate::MAX_BATCH_BYTES`] free until [`BatchEncoder::finish`] writes
/// them.
pub const MAX_TRAILER_BYTES: usize = MAX_REFUSAL_BYTES + 21;
/// Most attributes on one link, and most attributes in the scope block.
pub const MAX_SMALL_ATTRIBUTES: usize = 128;
/// Most buckets on each side of an exponential histogram point: OpenTelemetry's default
/// `max_size`, which the SDK uses.
pub const MAX_EXPONENTIAL_BUCKETS: usize = 160;
/// The coarsest scale an exponential histogram point may have, as OpenTelemetry bounds it.
pub const MIN_SCALE: i32 = -10;
/// The finest scale, OpenTelemetry's default `max_scale`, where the SDK starts.
pub const MAX_SCALE: i32 = 20;
/// The only attribute of a rebuilt overflow point, set `true`, as OpenTelemetry names the series
/// that takes measurements past an instrument's series limit.
pub const OVERFLOW_ATTRIBUTE: &str = "otel.metric.overflow";

/// What a record is. Every record's frame starts with this byte, so a receiver can count
/// records by kind without definitions. A definition-table entry has one kind too, and a
/// record names only entries of its own kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecordKind {
    Event = 0,
    Span = 1,
    MetricPoint = 2,
}

impl RecordKind {
    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        [Self::Event, Self::Span, Self::MetricPoint]
            .into_iter()
            .find(|kind| *kind as u8 == byte)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Event => "event",
            Self::Span => "span",
            Self::MetricPoint => "metric_point",
        }
    }
}

/// Controller liveness, as ages on the SDK's own monotonic clock when it encoded the batch:
/// now minus its last tick, and now minus its last metric swap. `None` when there has been
/// none yet. The server dates each age from the batch's arrival time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Liveness {
    pub tick_age_ns: Option<u64>,
    pub swap_age_ns: Option<u64>,
}

/// A resource, scope or link attribute value. Arrays are homogeneous, as OpenTelemetry's
/// attribute arrays are (`process.command_args`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AttributeValue<'a> {
    Scalar(Value<'a>),
    /// Every element has `element`'s type; the array may be empty.
    Array {
        element: ValueType,
        values: &'a [Value<'a>],
    },
}

/// One attribute: name and value.
pub type Attribute<'a> = (&'a str, AttributeValue<'a>);

/// The instrumentation scope every record of the batch shares.
#[derive(Clone, Copy, Debug, Default)]
pub struct Scope<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub schema_url: &'a str,
    pub attributes: &'a [Attribute<'a>],
}

/// One per-definition refusal counter: cumulative for the stream since the counter was created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefusalCounter {
    pub encoding_id: [u8; 32],
    /// Process-local, incremented whenever a counter is created. A reader keeps the largest
    /// count per (stream, definition, reason, epoch) and sums across epochs.
    pub epoch: u64,
    /// Index into [`Refusals::reasons`].
    pub reason: usize,
    pub count: u64,
}

/// The SDK's own refusals, cumulative for the stream since it started. Records the consumer
/// refuses never appear here.
#[derive(Clone, Copy, Debug, Default)]
pub struct Refusals<'a> {
    /// Every reason with its total for the life of the process. Names are unique.
    pub reasons: &'a [(&'a str, u64)],
    /// Nonzero per-definition counters that fit; (encoding ID, epoch, reason) is unique.
    pub counters: &'a [RefusalCounter],
}

/// What a batch says once about its records: the record header.
#[derive(Clone, Copy, Debug)]
pub struct BatchHeader<'a> {
    /// Random per process and queue.
    pub stream_id: [u8; 16],
    pub sequence: u64,
    /// Fresh for every batch; event IDs derive from it and each record's position.
    pub seed: [u8; 16],
    /// Record times are offsets from this.
    pub base_time_ns: u64,
    pub resource: &'a [Attribute<'a>],
    pub resource_schema_url: &'a str,
    /// To keep today's event rows, the SDK sends the scope today's events have: the name
    /// `struct.capture` and nothing else.
    pub scope: Scope<'a>,
}

/// What a batch says about its process, read when the batch is finished: the controller's
/// ages on the SDK's monotonic clock at that moment, and the refusal counts that fit.
#[derive(Clone, Copy, Debug, Default)]
pub struct Trailer<'a> {
    pub liveness: Liveness,
    pub refusals: Refusals<'a>,
}

/// A definition-table entry's server-side half: which definition, its record kind, and the type
/// of each value a record of it carries, in order.
#[derive(Clone, Copy, Debug)]
pub struct EntryDefinition<'a> {
    pub encoding_id: [u8; 32],
    pub kind: RecordKind,
    pub signature: &'a [ValueType],
}

/// One event.
#[derive(Clone, Copy, Debug)]
pub struct Event<'a> {
    pub slot: u64,
    pub time_unix_nano: u64,
    pub trace: Option<TraceContext>,
    /// The open Observation span the event fired in, which is not necessarily its parent.
    /// Never all zero.
    pub enclosing_span_id: Option<[u8; 8]>,
    /// One per signature entry, in order.
    pub fields: &'a [FieldValue<'a>],
}

/// How a span, or one contribution to it, ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    /// Ended by the code it measures.
    Ended = 0,
    Stopped = 1,
    Expired = 2,
    Shutdown = 3,
}

impl Completion {
    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        [Self::Ended, Self::Stopped, Self::Expired, Self::Shutdown]
            .into_iter()
            .find(|completion| *completion as u8 == byte)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ended => "ended",
            Self::Stopped => "stopped",
            Self::Expired => "expired",
            Self::Shutdown => "shutdown",
        }
    }
}

/// OTLP's span status code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusCode {
    Unset = 0,
    Ok = 1,
    Error = 2,
}

impl StatusCode {
    pub(crate) fn from_byte(byte: u8) -> Option<Self> {
        [Self::Unset, Self::Ok, Self::Error]
            .into_iter()
            .find(|code| *code as u8 == byte)
    }
}

/// A link from a span to another span.
#[derive(Clone, Copy, Debug)]
pub struct Link<'a> {
    /// Never all zero.
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub trace_state: &'a str,
    /// OTLP's link flags.
    pub flags: u32,
    pub attributes: &'a [Attribute<'a>],
}

/// One Observation's values on a span.
#[derive(Clone, Copy, Debug)]
pub struct Contribution<'a> {
    pub slot: u64,
    pub completion: Completion,
    pub fields: &'a [FieldValue<'a>],
}

/// One span.
#[derive(Clone, Copy, Debug)]
pub struct Span<'a> {
    /// Never all zero.
    pub trace_id: [u8; 16],
    /// Never all zero.
    pub span_id: [u8; 8],
    /// Never all zero when present.
    pub parent_span_id: Option<[u8; 8]>,
    /// OTLP's span flags: the W3C trace flags and the remote-parent bits.
    pub flags: u32,
    pub trace_state: &'a str,
    pub start_unix_nano: u64,
    pub duration_ns: u64,
    pub status_code: StatusCode,
    pub status_message: &'a str,
    pub completion: Completion,
    /// At most [`MAX_LINKS`].
    pub links: &'a [Link<'a>],
    /// At least one, at most [`MAX_CONTRIBUTIONS`].
    pub contributions: &'a [Contribution<'a>],
}

/// One side of an exponential histogram: the counts of consecutive buckets, the first at index
/// `offset`. Bucket `i` holds values in `(base^i, base^(i+1)]`, `base = 2^(2^-scale)`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Buckets<'a> {
    pub offset: i32,
    /// At most [`MAX_EXPONENTIAL_BUCKETS`].
    pub counts: &'a [u64],
}

/// A histogram's aggregate, as OpenTelemetry's base-2 exponential histogram: no bucket bounds
/// anywhere, only a scale. Measurements of exactly zero (the zero threshold is 0) go to
/// `zero_count`.
#[derive(Clone, Copy, Debug)]
pub struct ExponentialHistogram<'a> {
    pub count: u64,
    /// Any IEEE-754 value: finite measurements can add up to infinity.
    pub sum: f64,
    /// Finite: one captured measurement.
    pub min: Option<f64>,
    /// Finite: one captured measurement.
    pub max: Option<f64>,
    pub zero_count: u64,
    /// [`MIN_SCALE`] to [`MAX_SCALE`].
    pub scale: i32,
    pub positive: Buckets<'a>,
    /// Empty for Observation histograms, whose measurements are never negative; kept so the
    /// layout is OpenTelemetry's whole.
    pub negative: Buckets<'a>,
}

/// A metric point's value, by kind.
#[derive(Clone, Copy, Debug)]
pub enum Aggregate<'a> {
    IntSum(i64),
    /// Any IEEE-754 value, written as 8 raw bytes.
    FloatSum(f64),
    IntGauge(i64),
    /// Finite: the last captured measurement.
    FloatGauge(f64),
    /// The zero count and both sides' counts add up to `count`.
    ExponentialHistogram(ExponentialHistogram<'a>),
}

/// One point of one series for one export interval.
#[derive(Clone, Copy, Debug)]
pub struct MetricPoint<'a> {
    pub slot: u64,
    /// The point attribute values, one per signature entry, in order.
    pub attributes: &'a [FieldValue<'a>],
    pub time_unix_nano: u64,
    pub start_time_unix_nano: u64,
    /// OTLP's data point flags; 0 today.
    pub flags: u32,
    /// A hint that the series was first sent on this stream in this batch. Delivery is at least
    /// once, so a reader may see it twice or never.
    pub new_series: bool,
    /// The instrument's overflow series, which takes measurements past its series limit. Every
    /// point attribute must be `missing`; the rebuilt point has only [`OVERFLOW_ATTRIBUTE`].
    pub overflow: bool,
    pub aggregate: Aggregate<'a>,
}
