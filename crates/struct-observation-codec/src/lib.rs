//! Compact Observation format v1 (`SOC1`): a batch of Observation events as typed values
//! against server-owned encoding definitions, and the decoder that rebuilds standard OTLP logs.
//! [`format2`] (`SOC2`) replaces it once ingest and the SDK switch.
//! See `README.md` for the byte layout.
//!
//! - [`EncodingDefinition`] is what the server stores for an event output, [`MetricDefinition`]
//!   for a metric output and [`SpanDefinition`] for a span output: strict JSON in, canonical
//!   bytes and the content ID out. [`Definition`] reads any of them.
//! - [`BatchEncoder`] builds one batch. It refuses anything over a limit and never truncates.
//! - [`decode_to_otlp`] turns untrusted batch bytes into an encoded `ExportLogsServiceRequest`.
//!
//! The decoder faces untrusted input, so nothing here may panic and no length taken from the
//! input sizes an allocation. The lints below keep panicking operations out of the library code;
//! tests may use them. Gzip is not part of the format: HTTP `Content-Encoding` carries it.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

mod decode;
mod definition;
mod encode;
pub mod format2;
mod json;
mod metric;
mod span;
mod wire;

pub use decode::{decode_to_otlp, event_id, DecodedBatch};
pub use definition::{EncodingDefinition, InvalidDefinition, Severity, ValueType};
pub use encode::{BatchEncoder, BatchHeader, Binding, TraceContext};
pub use metric::{Definition, Instrument, MetricDefinition, Temporality};
pub use span::{SpanDefinition, SpanKind, SpanName, SPAN_NAME_FIELD};

/// The first four bytes of every batch.
pub const MAGIC: &[u8; 4] = b"SOC1";
/// Most entries in one batch's definition table.
pub const MAX_DEFINITIONS: usize = 256;
/// Most records in one batch.
pub const MAX_RECORDS: usize = 4_096;
/// Most distinct trace IDs in one batch.
pub const MAX_TRACES: usize = 65_536;
/// Largest batch, in bytes, before any HTTP compression.
pub const MAX_BATCH_BYTES: usize = 1 << 20;
/// Longest string anywhere in a batch or a definition, in characters: the SDK's default
/// `attribute_value_length_limit`.
pub const MAX_STRING_CHARS: usize = 4_096;
/// Most emitted attributes (`fields` plus `static`) in one definition: the SDK's default
/// `attribute_count_limit`, and the most entries `struct.capture.field_states` may hold.
pub const MAX_ATTRIBUTES: usize = 128;
/// Largest encoding definition, as JSON bytes.
pub const MAX_DEFINITION_BYTES: usize = 64 * 1024;
/// UTF-8 bytes of one record's `struct.capture.field_states` JSON. The Python SDK's former OTel
/// output path left the attribute out past this size, so a record over it is refused here. This
/// is the format's own ceiling, not the whole parity rule: that path also cut the attribute at
/// the sender's attribute length limit, so a sender must hold compact records to the smaller of
/// the two.
pub const MAX_FIELD_STATES_BYTES: usize = 16 * 1024;
/// Ingest's cap on a decompressed OTLP body: the usual `max_otlp_bytes` for [`BatchEncoder::new`]
/// and [`decode_to_otlp`], which both refuse a batch that would expand past the size given.
pub const MAX_OTLP_BYTES: usize = 16 << 20;

/// One typed value: a captured field, a static attribute or a resource attribute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value<'a> {
    Int(i64),
    /// Always finite. The SDK captures no NaN or infinity, so the format carries none.
    Float(f64),
    Bool(bool),
    Str(&'a str),
}

/// Why a field has no value: the SDK's `ValueIssue`, with the names it exports in
/// `struct.capture.field_states`. The wire byte is the discriminant; `0` means a value follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldState {
    Missing = 1,
    Null = 2,
    TypeMismatch = 3,
    BlockedRead = 4,
    LimitExceeded = 5,
    /// Format 2 only: the plan redacts the field, so its value is never read.
    Redacted = 6,
    /// Format 2 only: the value is a string that cannot be sent as UTF-8 (a lone surrogate).
    InvalidString = 7,
}

impl FieldState {
    /// Every state, in code order (1 to 7). With 0 (captured) and [`TRUNCATED_STATE`] (8), these
    /// are `contracts/sil/field-states/states.json`, which every reader and writer of
    /// field states is tested against.
    pub const ALL: [Self; 7] = [
        Self::Missing,
        Self::Null,
        Self::TypeMismatch,
        Self::BlockedRead,
        Self::LimitExceeded,
        Self::Redacted,
        Self::InvalidString,
    ];

    /// The name written into `struct.capture.field_states`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Null => "null",
            Self::TypeMismatch => "type_mismatch",
            Self::BlockedRead => "blocked_read",
            Self::LimitExceeded => "limit_exceeded",
            Self::Redacted => "redacted",
            Self::InvalidString => "invalid_string",
        }
    }
}

/// One field of a record, in the definition's field order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FieldValue<'a> {
    Value(Value<'a>),
    Unusable(FieldState),
    /// Format 2 only, for a string field: a string over the read limit, sent as the start of it
    /// that fits (a stack trace as its innermost frames) and marked `truncated`.
    /// Format 1 refuses it.
    Truncated(&'a str),
}

/// The state byte of a [`FieldValue::Truncated`] field in format 2: the string follows.
pub const TRUNCATED_STATE: u8 = 8;
/// The name [`FieldValue::Truncated`] has in `struct.capture.field_states`.
pub const TRUNCATED: &str = "truncated";

/// Which limit a batch went over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    BatchBytes,
    Definitions,
    Records,
    Traces,
    StringChars,
    OtlpBytes,
    /// The record's `struct.capture.field_states` text is over [`MAX_FIELD_STATES_BYTES`].
    FieldStates,
    /// Format 2: a header's refusal counts are over [`format2::MAX_REFUSAL_BYTES`].
    RefusalBytes,
    /// Format 2: a header's resource and scope rebuild past [`format2::MAX_HEADER_OTLP_BYTES`].
    HeaderBytes,
    /// Format 2: the record cannot fit any batch with this header, even an empty one. Count it
    /// as too large; never retry it in a new batch.
    RecordBytes,
}

/// Why a batch could not be built. Nothing was added by the call that returned it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// `BatchBytes`, `OtlpBytes`, `Definitions`, `Records` or `Traces` from an `add_*` call
    /// means this batch is full: finish it and start another. `StringChars` or `FieldStates`
    /// means the record needs today's path.
    LimitExceeded(Limit),
    /// The input cannot be expressed in v1, such as a value of the wrong type or a NaN.
    Invalid(&'static str),
}

/// Why a batch could not be decoded. Ingest answers each kind differently.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Not a v1 batch. Retrying the same bytes cannot succeed.
    Malformed(&'static str),
    /// A well-formed batch over a limit. Retrying the same bytes cannot succeed.
    LimitExceeded(Limit),
    /// The lookup did not resolve these encoding IDs (each listed once, in table order). The
    /// batch may be fine: the caller retries once the definitions can be read.
    UnknownDefinitions(Vec<[u8; 32]>),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LimitExceeded(limit) => write!(f, "compact batch limit exceeded: {limit:?}"),
            Self::Invalid(reason) => write!(f, "cannot encode compact batch: {reason}"),
        }
    }
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(reason) => write!(f, "malformed compact batch: {reason}"),
            Self::LimitExceeded(limit) => write!(f, "compact batch limit exceeded: {limit:?}"),
            Self::UnknownDefinitions(ids) => {
                write!(f, "{} unknown encoding definition(s)", ids.len())
            }
        }
    }
}

impl std::error::Error for EncodeError {}
impl std::error::Error for DecodeError {}
