//! Reads one record's body by the signature of the entry it names. A record that fails is
//! refused alone; nothing here touches the batch's other records.

use super::parse::{attributes, Attributes, Entry};
use super::{Completion, RecordKind, StatusCode, MAX_CONTRIBUTIONS, MAX_LINKS};
use super::{TraceContext, MAX_SMALL_ATTRIBUTES};
use super::{MAX_EXPONENTIAL_BUCKETS, MAX_SCALE, MIN_SCALE};
use crate::decode::value;
use crate::wire::Reader;
use crate::{
    EncodingDefinition, FieldState, FieldValue, Instrument, MetricDefinition, SpanDefinition,
    ValueType,
};

/// Why one record is refused. The batch's other records are not affected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordError {
    /// The entry's kind or signature is not the stored definition's.
    SignatureMismatch,
    /// The body does not decode by its entry's signature: a value that is not of its type (a
    /// boolean other than 0 or 1, a captured float that is not finite, a string that is not
    /// UTF-8, a varint not in shortest form), a slot or trace reference the batch does not
    /// have, a slot of another kind, or bytes before or after the record's length.
    ValueTypeMismatch(&'static str),
}

impl RecordError {
    /// The refusal reason the consumer counts.
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::SignatureMismatch => "signature_mismatch",
            Self::ValueTypeMismatch(_) => "value_type_mismatch",
        }
    }
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignatureMismatch => write!(f, "signature_mismatch"),
            Self::ValueTypeMismatch(detail) => write!(f, "value_type_mismatch: {detail}"),
        }
    }
}

impl std::error::Error for RecordError {}

type Checked<T> = Result<T, RecordError>;

/// What a record's references resolve against: the batch it came in, or a dead-lettered
/// record's own copy of the entries and trace IDs it names, under their original numbers.
pub trait RecordContext<'a> {
    fn base_time_ns(&self) -> u64;
    /// The definition-table entry at this slot.
    fn entry(&self, slot: u64) -> Option<&Entry<'a>>;
    /// The trace ID at this index of the trace table (a record's trace reference minus one).
    fn trace(&self, index: u64) -> Option<[u8; 16]>;
}

fn mismatch<T>(detail: &'static str) -> Checked<T> {
    Err(RecordError::ValueTypeMismatch(detail))
}

/// Any decode failure inside a body is the record's own.
fn body<T>(result: Result<T, crate::DecodeError>) -> Checked<T> {
    result.map_err(|error| {
        RecordError::ValueTypeMismatch(match error {
            crate::DecodeError::Malformed(detail) => detail,
            crate::DecodeError::LimitExceeded(_) => "a value is over a format limit",
            crate::DecodeError::UnknownDefinitions(_) => "unknown definition",
        })
    })
}

fn field_state(byte: u8) -> Option<FieldState> {
    FieldState::ALL
        .into_iter()
        .find(|state| *state as u8 == byte)
}

/// A slot's entry, which must be of `kind`.
fn slot<'r, 'a>(
    reader: &mut Reader<'_>,
    context: &'r impl RecordContext<'a>,
    kind: RecordKind,
) -> Checked<(u64, &'r Entry<'a>)> {
    let slot = body(reader.varint())?;
    let Some(entry) = context.entry(slot) else {
        return mismatch("slot out of range");
    };
    if entry.kind != kind {
        return mismatch("the slot names an entry of another kind");
    }
    Ok((slot, entry))
}

/// One state and value per signature entry. `cut` allows the `truncated` state, which event
/// fields and span contributions carry. Metric points keep `limit_exceeded`: a cut metric point
/// attribute would change the point's series.
fn fields<'a>(
    reader: &mut Reader<'a>,
    entry: &Entry<'_>,
    cut: bool,
) -> Checked<Vec<FieldValue<'a>>> {
    let mut fields = Vec::with_capacity(entry.signature_len());
    each_field(reader, entry, cut, |field| fields.push(field))?;
    Ok(fields)
}

/// Read one value or state per signature field, handing each to `visit`: reading past fields
/// (`|_| {}`) allocates nothing.
fn each_field<'a>(
    reader: &mut Reader<'a>,
    entry: &Entry<'_>,
    cut: bool,
    mut visit: impl FnMut(FieldValue<'a>),
) -> Checked<()> {
    for value_type in entry.signature() {
        visit(match body(reader.u8())? {
            0 => FieldValue::Value(body(value(reader, value_type))?),
            crate::TRUNCATED_STATE if !cut => {
                return mismatch("only an event or span field can be truncated");
            }
            crate::TRUNCATED_STATE if value_type == ValueType::String => {
                FieldValue::Truncated(body(reader.string())?)
            }
            crate::TRUNCATED_STATE => return mismatch("a truncated value is not a string"),
            byte => match field_state(byte) {
                Some(state) => FieldValue::Unusable(state),
                None => return mismatch("unknown field state"),
            },
        });
    }
    Ok(())
}

fn time(reader: &mut Reader<'_>, base_time_ns: u64) -> Checked<u64> {
    match base_time_ns.checked_add_signed(body(reader.zigzag())?) {
        Some(time) => Ok(time),
        None => mismatch("a time is out of range"),
    }
}

fn nonzero_span_id(reader: &mut Reader<'_>) -> Checked<[u8; 8]> {
    let span_id = body(reader.array::<8>())?;
    if span_id == [0; 8] {
        return mismatch("a span ID is all zero");
    }
    Ok(span_id)
}

fn optional_span_id(reader: &mut Reader<'_>) -> Checked<Option<[u8; 8]>> {
    match body(reader.u8())? {
        0 => Ok(None),
        1 => nonzero_span_id(reader).map(Some),
        _ => mismatch("unknown presence flag"),
    }
}

fn flags32(reader: &mut Reader<'_>) -> Checked<u32> {
    match u32::try_from(body(reader.varint())?) {
        Ok(flags) => Ok(flags),
        Err(_) => mismatch("flags are over 32 bits"),
    }
}

fn completion(reader: &mut Reader<'_>) -> Checked<Completion> {
    match Completion::from_byte(body(reader.u8())?) {
        Some(completion) => Ok(completion),
        None => mismatch("unknown completion"),
    }
}

fn finite(reader: &mut Reader<'_>) -> Checked<f64> {
    let number = f64::from_le_bytes(body(reader.array())?);
    if !number.is_finite() {
        return mismatch("a float is NaN or infinite");
    }
    Ok(number)
}

/// Any IEEE-754 value: a metric aggregate.
fn raw_float(reader: &mut Reader<'_>) -> Checked<f64> {
    Ok(f64::from_le_bytes(body(reader.array())?))
}

fn end(reader: &Reader<'_>) -> Checked<()> {
    if !reader.is_empty() {
        return mismatch("bytes after the record's last value");
    }
    Ok(())
}

/// Whether the entry is of `kind` and its encoding ID and signature are the stored ones.
fn same_entry(
    entry: &Entry<'_>,
    kind: RecordKind,
    encoding_id: [u8; 32],
    fields: &[(String, ValueType)],
) -> Checked<()> {
    let same = entry.encoding_id == encoding_id
        && entry.kind == kind
        && entry.signature_len() == fields.len()
        && entry
            .signature()
            .zip(fields)
            .all(|(wire, (_, stored))| wire == *stored);
    if same {
        Ok(())
    } else {
        Err(RecordError::SignatureMismatch)
    }
}

/// Whether an event entry's encoding ID and signature are the stored event definition's.
/// Metric and span entries are checked by [`check_metric_signature`] and
/// [`check_span_signature`], respectively.
pub fn check_signature(entry: &Entry<'_>, definition: &EncodingDefinition) -> Checked<()> {
    same_entry(
        entry,
        RecordKind::Event,
        definition.encoding_id(),
        definition.fields(),
    )
}

/// Whether a metric entry's encoding ID and signature are the stored metric definition's. The
/// signature covers only the point attributes; [`check_point`] checks each point's aggregate
/// against the instrument.
pub fn check_metric_signature(entry: &Entry<'_>, definition: &MetricDefinition) -> Checked<()> {
    same_entry(
        entry,
        RecordKind::MetricPoint,
        definition.encoding_id(),
        definition.fields(),
    )
}

/// Whether a span entry's encoding ID and signature are the stored span definition's. Each
/// contribution names its own entry; [`check_span`] checks the contributions' roles.
pub fn check_span_signature(entry: &Entry<'_>, definition: &SpanDefinition) -> Checked<()> {
    same_entry(
        entry,
        RecordKind::Span,
        definition.encoding_id(),
        definition.fields(),
    )
}

/// Whether a span's contributions, given their definitions in order, are a creator and then
/// updates: the first contribution's encoding is a `span` output's (it sets the kind and a
/// literal name) and every later one is a `span_update`'s. Else `signature_mismatch`.
pub fn check_span(span: &DecodedSpan<'_>, definitions: &[&SpanDefinition]) -> Checked<()> {
    let roles = definitions.len() == span.contributions.len()
        && definitions
            .iter()
            .enumerate()
            .all(|(index, definition)| definition.is_creator() == (index == 0));
    if roles {
        Ok(())
    } else {
        Err(RecordError::SignatureMismatch)
    }
}

/// Whether a point's aggregate is its instrument's: a sum for a counter or up-down counter, a
/// gauge value for a gauge, and an exponential histogram for a histogram (else
/// `signature_mismatch`). A counter's sum is never negative (else `value_type_mismatch`);
/// NaN and infinity pass and are exported as they are.
pub fn check_point(point: &DecodedMetricPoint<'_>, definition: &MetricDefinition) -> Checked<()> {
    let negative = match (definition.instrument(), &point.aggregate) {
        (Instrument::Counter, DecodedAggregate::IntSum(sum)) => *sum < 0,
        (Instrument::Counter, DecodedAggregate::FloatSum(sum)) => *sum < 0.0,
        (
            Instrument::UpDownCounter,
            DecodedAggregate::IntSum(_) | DecodedAggregate::FloatSum(_),
        )
        | (Instrument::Gauge, DecodedAggregate::IntGauge(_) | DecodedAggregate::FloatGauge(_)) => {
            false
        }
        (Instrument::Histogram, DecodedAggregate::ExponentialHistogram(_)) => false,
        _ => return Err(RecordError::SignatureMismatch),
    };
    if negative {
        return mismatch("a counter's sum is negative");
    }
    Ok(())
}

/// An event record, read.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedEvent<'a> {
    pub slot: u64,
    pub time_unix_nano: u64,
    pub trace: Option<TraceContext>,
    pub enclosing_span_id: Option<[u8; 8]>,
    pub fields: Vec<FieldValue<'a>>,
}

/// Read an event record's body.
pub fn decode_event<'a, 'b>(
    context: &impl RecordContext<'a>,
    record: &'b [u8],
) -> Checked<DecodedEvent<'b>> {
    let mut reader = Reader::new(record);
    let (slot, entry) = slot(&mut reader, context, RecordKind::Event)?;
    let time_unix_nano = time(&mut reader, context.base_time_ns())?;
    let trace = match body(reader.varint())? {
        0 => None,
        trace_ref => {
            let Some(trace_id) = context.trace(trace_ref.saturating_sub(1)) else {
                return mismatch("trace reference out of range");
            };
            Some(TraceContext {
                trace_id,
                span_id: body(reader.array())?,
                flags: body(reader.u8())?,
            })
        }
    };
    let enclosing_span_id = optional_span_id(&mut reader)?;
    let fields = fields(&mut reader, entry, true)?;
    end(&reader)?;
    Ok(DecodedEvent {
        slot,
        time_unix_nano,
        trace,
        enclosing_span_id,
        fields,
    })
}

/// A span link, read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedLink<'a> {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub trace_state: &'a str,
    pub flags: u32,
    pub attributes: Attributes<'a>,
}

/// One contribution to a span, read.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedContribution<'a> {
    pub slot: u64,
    pub completion: Completion,
    pub fields: Vec<FieldValue<'a>>,
}

/// A span record, read.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedSpan<'a> {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    pub flags: u32,
    pub trace_state: &'a str,
    pub start_unix_nano: u64,
    pub duration_ns: u64,
    pub status_code: StatusCode,
    pub status_message: &'a str,
    pub completion: Completion,
    pub links: Vec<DecodedLink<'a>>,
    pub contributions: Vec<DecodedContribution<'a>>,
}

/// Read a span record's body.
pub fn decode_span<'a, 'b>(
    context: &impl RecordContext<'a>,
    record: &'b [u8],
) -> Checked<DecodedSpan<'b>> {
    let mut reader = Reader::new(record);
    let trace_ref = body(reader.varint())?;
    let trace_id = match trace_ref
        .checked_sub(1)
        .and_then(|index| context.trace(index))
    {
        Some(trace_id) => trace_id,
        None => return mismatch("a span needs a trace reference in range"),
    };
    let span_id = nonzero_span_id(&mut reader)?;
    let parent_span_id = optional_span_id(&mut reader)?;
    let flags = flags32(&mut reader)?;
    let trace_state = body(reader.string())?;
    let start_unix_nano = time(&mut reader, context.base_time_ns())?;
    let duration_ns = body(reader.varint())?;
    if start_unix_nano.checked_add(duration_ns).is_none() {
        return mismatch("a span ends out of range");
    }
    let status_code = match StatusCode::from_byte(body(reader.u8())?) {
        Some(code) => code,
        None => return mismatch("unknown status code"),
    };
    let status_message = body(reader.string())?;
    let span_completion = completion(&mut reader)?;

    let link_count = body(reader.count())?;
    if link_count > MAX_LINKS {
        return mismatch("too many links");
    }
    let mut links = Vec::new();
    for _ in 0..link_count {
        let trace_id = body(reader.array::<16>())?;
        if trace_id == [0; 16] {
            return mismatch("a trace ID is all zero");
        }
        links.push(DecodedLink {
            trace_id,
            span_id: nonzero_span_id(&mut reader)?,
            trace_state: body(reader.string())?,
            flags: flags32(&mut reader)?,
            attributes: body(attributes(&mut reader, Some(MAX_SMALL_ATTRIBUTES)))?,
        });
    }

    let contribution_count = body(reader.count())?;
    if contribution_count == 0 {
        return mismatch("a span needs at least one contribution");
    }
    if contribution_count > MAX_CONTRIBUTIONS {
        return mismatch("too many contributions");
    }
    let mut contributions = Vec::new();
    for _ in 0..contribution_count {
        let (slot, entry) = slot(&mut reader, context, RecordKind::Span)?;
        let completion = completion(&mut reader)?;
        contributions.push(DecodedContribution {
            slot,
            completion,
            fields: fields(&mut reader, entry, true)?,
        });
    }
    end(&reader)?;
    Ok(DecodedSpan {
        trace_id,
        span_id,
        parent_span_id,
        flags,
        trace_state,
        start_unix_nano,
        duration_ns,
        status_code,
        status_message,
        completion: span_completion,
        links,
        contributions,
    })
}

/// One side of an exponential histogram, read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DecodedBuckets {
    pub offset: i32,
    pub counts: Vec<u64>,
}

/// An exponential histogram aggregate, read.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedExponentialHistogram {
    pub count: u64,
    pub sum: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub zero_count: u64,
    pub scale: i32,
    pub positive: DecodedBuckets,
    pub negative: DecodedBuckets,
}

/// A metric point's value, read.
#[derive(Clone, Debug, PartialEq)]
pub enum DecodedAggregate {
    IntSum(i64),
    FloatSum(f64),
    IntGauge(i64),
    FloatGauge(f64),
    ExponentialHistogram(DecodedExponentialHistogram),
}

/// A metric point record, read.
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedMetricPoint<'a> {
    pub slot: u64,
    pub attributes: Vec<FieldValue<'a>>,
    pub time_unix_nano: u64,
    pub start_time_unix_nano: u64,
    pub flags: u32,
    pub new_series: bool,
    /// The instrument's overflow series: every point attribute is `missing`, and the rebuilt
    /// point has only `otel.metric.overflow = true`.
    pub overflow: bool,
    pub aggregate: DecodedAggregate,
}

pub(crate) const INT_SUM: u8 = 0;
pub(crate) const FLOAT_SUM: u8 = 1;
pub(crate) const INT_GAUGE: u8 = 2;
pub(crate) const FLOAT_GAUGE: u8 = 3;
/// 4 was an explicit-bucket histogram, which nothing sends; it reads as an unknown kind.
pub(crate) const EXPONENTIAL_HISTOGRAM: u8 = 5;

/// Series flags: first sent on this stream.
pub(crate) const NEW_SERIES: u8 = 1;
/// Series flags: the instrument's overflow series.
pub(crate) const OVERFLOW_SERIES: u8 = 2;

fn buckets(reader: &mut Reader<'_>) -> Checked<(DecodedBuckets, u64)> {
    let offset = match i32::try_from(body(reader.zigzag())?) {
        Ok(offset) => offset,
        Err(_) => return mismatch("a bucket offset is over 32 bits"),
    };
    let len = body(reader.count())?;
    if len > MAX_EXPONENTIAL_BUCKETS {
        return mismatch("too many histogram buckets");
    }
    // Each count takes at least one byte: refuse a length the body cannot hold before reading,
    // and grow only as counts are read.
    if len > reader.len() {
        return mismatch("histogram buckets past the record's end");
    }
    let mut counts = Vec::new();
    let mut total = 0u64;
    for _ in 0..len {
        let count = body(reader.varint())?;
        total = match total.checked_add(count) {
            Some(total) => total,
            None => return mismatch("histogram buckets add up past 64 bits"),
        };
        counts.push(count);
    }
    Ok((DecodedBuckets { offset, counts }, total))
}

fn exponential_histogram(reader: &mut Reader<'_>) -> Checked<DecodedExponentialHistogram> {
    let count = body(reader.varint())?;
    let sum = raw_float(reader)?;
    let present = body(reader.u8())?;
    if present > 3 {
        return mismatch("unknown histogram flags");
    }
    let min = if present & 1 == 0 {
        None
    } else {
        Some(finite(reader)?)
    };
    let max = if present & 2 == 0 {
        None
    } else {
        Some(finite(reader)?)
    };
    let zero_count = body(reader.varint())?;
    let scale = match i32::try_from(body(reader.zigzag())?) {
        Ok(scale) if (MIN_SCALE..=MAX_SCALE).contains(&scale) => scale,
        _ => return mismatch("a histogram scale is out of range"),
    };
    let (positive, positives) = buckets(reader)?;
    let (negative, negatives) = buckets(reader)?;
    let total = zero_count
        .checked_add(positives)
        .and_then(|total| total.checked_add(negatives));
    if total != Some(count) {
        return mismatch("histogram buckets do not add up to its count");
    }
    Ok(DecodedExponentialHistogram {
        count,
        sum,
        min,
        max,
        zero_count,
        scale,
        positive,
        negative,
    })
}

/// Read a metric point record's body.
pub fn decode_metric_point<'a, 'b>(
    context: &impl RecordContext<'a>,
    record: &'b [u8],
) -> Checked<DecodedMetricPoint<'b>> {
    let mut reader = Reader::new(record);
    let (slot, entry) = slot(&mut reader, context, RecordKind::MetricPoint)?;
    let attributes = fields(&mut reader, entry, false)?;
    let time_unix_nano = time(&mut reader, context.base_time_ns())?;
    let start_time_unix_nano = time(&mut reader, context.base_time_ns())?;
    let flags = flags32(&mut reader)?;
    let series = body(reader.u8())?;
    if series & !(NEW_SERIES | OVERFLOW_SERIES) != 0 {
        return mismatch("unknown series flags");
    }
    let overflow = series & OVERFLOW_SERIES != 0;
    if overflow
        && attributes
            .iter()
            .any(|value| *value != FieldValue::Unusable(FieldState::Missing))
    {
        return mismatch("an overflow point carries an attribute");
    }
    let aggregate = match body(reader.u8())? {
        INT_SUM => DecodedAggregate::IntSum(body(reader.zigzag())?),
        FLOAT_SUM => DecodedAggregate::FloatSum(raw_float(&mut reader)?),
        INT_GAUGE => DecodedAggregate::IntGauge(body(reader.zigzag())?),
        FLOAT_GAUGE => DecodedAggregate::FloatGauge(finite(&mut reader)?),
        EXPONENTIAL_HISTOGRAM => {
            DecodedAggregate::ExponentialHistogram(exponential_histogram(&mut reader)?)
        }
        _ => return mismatch("unknown aggregate kind"),
    };
    end(&reader)?;
    Ok(DecodedMetricPoint {
        slot,
        attributes,
        time_unix_nano,
        start_time_unix_nano,
        flags,
        new_series: series & NEW_SERIES != 0,
        overflow,
        aggregate,
    })
}

/// What a record names in its batch: entry slots and trace-table indexes, in the order its body
/// names them, each once. A refused record is dead-lettered with these entries and traces under
/// their original numbers, so it decodes alone later.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordRefs {
    pub slots: Vec<u64>,
    pub trace_indexes: Vec<u64>,
    /// False when the body stopped reading before every reference was found (a span whose
    /// later contributions could not be reached). Keep every entry of the batch then.
    pub complete: bool,
}

impl RecordRefs {
    fn slot(&mut self, slot: u64) {
        if !self.slots.contains(&slot) {
            self.slots.push(slot);
        }
    }
}

/// List what a record names, reading its body only as far as it reads. Never fails: a body
/// that stops early gives what was found and `complete: false`. A slot or trace reference out
/// of the batch's range is still listed; the dead letter simply has no entry for it.
pub fn record_refs<'a>(
    context: &impl RecordContext<'a>,
    kind: RecordKind,
    record: &[u8],
) -> RecordRefs {
    let mut refs = RecordRefs::default();
    let mut reader = Reader::new(record);
    refs.complete = match kind {
        RecordKind::Event | RecordKind::MetricPoint => match reader.varint() {
            Ok(slot) => {
                refs.slot(slot);
                if kind == RecordKind::Event {
                    let trace = reader.zigzag().and_then(|_| reader.varint());
                    if let Ok(trace_ref @ 1..) = trace {
                        refs.trace_indexes.push(trace_ref.saturating_sub(1));
                    }
                    trace.is_ok()
                } else {
                    true
                }
            }
            Err(_) => false,
        },
        RecordKind::Span => span_refs(context, &mut reader, &mut refs).is_ok(),
    };
    refs
}

fn span_refs<'a>(
    context: &impl RecordContext<'a>,
    reader: &mut Reader<'_>,
    refs: &mut RecordRefs,
) -> Checked<()> {
    walk_span(context, reader, refs)
}

impl<'a> SpanVisitor<'a> for RecordRefs {
    fn trace(&mut self, trace_ref: u64) {
        if let trace_ref @ 1.. = trace_ref {
            self.trace_indexes.push(trace_ref.saturating_sub(1));
        }
    }

    fn contribution(&mut self, slot: u64, _entry: Option<&Entry<'a>>) {
        self.slot(slot);
    }
}

/// What reading a span record's body ([`decode_span`]) can hold: its contributions, and the values
/// they and its links carry, and the bytes of its trace state and status message, which each of
/// its rows repeats.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpanExtent {
    pub contributions: usize,
    pub values: usize,
    pub span_text: usize,
}

/// The [`SpanExtent`] of a span record, read without allocating. Each contribution counts its
/// definition's whole signature once its slot is read, as decoding sizes its values then, so a
/// record that fails partway (a trailing byte, a cut value) counts everything decoding would have
/// held before it failed.
pub fn span_extent<'a>(context: &impl RecordContext<'a>, record: &[u8]) -> SpanExtent {
    let mut extent = SpanExtent::default();
    let _ = walk_span(context, &mut Reader::new(record), &mut extent);
    extent
}

impl<'a> SpanVisitor<'a> for SpanExtent {
    fn text(&mut self, bytes: usize) {
        self.span_text = self.span_text.saturating_add(bytes);
    }

    fn link(&mut self, attributes: usize) {
        self.values = self.values.saturating_add(attributes);
    }

    fn contribution(&mut self, _slot: u64, entry: Option<&Entry<'a>>) {
        if let Some(entry) = entry {
            self.contributions = self.contributions.saturating_add(1);
            self.values = self.values.saturating_add(entry.signature_len());
        }
    }
}

/// What a walk over a span record's body ([`walk_span`]) is told, in body order.
trait SpanVisitor<'a> {
    /// The trace reference, as written (0 for none).
    fn trace(&mut self, _trace_ref: u64) {}
    /// The length of the span's trace state, then of its status message.
    fn text(&mut self, _bytes: usize) {}
    /// A link's attribute count.
    fn link(&mut self, _attributes: usize) {}
    /// A contribution's slot and the entry it names, before its values are read.
    fn contribution(&mut self, _slot: u64, _entry: Option<&Entry<'a>>) {}
}

/// Read a span record's body as [`decode_span`] does, allocating nothing, telling `visitor` what
/// it finds. One grammar for references and memory accounting.
fn walk_span<'a>(
    context: &impl RecordContext<'a>,
    reader: &mut Reader<'_>,
    visitor: &mut impl SpanVisitor<'a>,
) -> Checked<()> {
    visitor.trace(body(reader.varint())?);
    nonzero_span_id(reader)?;
    optional_span_id(reader)?;
    flags32(reader)?;
    visitor.text(body(reader.string())?.len());
    body(reader.zigzag())?;
    body(reader.varint())?;
    body(reader.u8())?;
    visitor.text(body(reader.string())?.len());
    body(reader.u8())?;
    let link_count = body(reader.count())?;
    if link_count > MAX_LINKS {
        return mismatch("too many links");
    }
    for _ in 0..link_count {
        body(reader.array::<16>())?;
        body(reader.array::<8>())?;
        body(reader.string())?;
        flags32(reader)?;
        visitor.link(body(attributes(reader, Some(MAX_SMALL_ATTRIBUTES)))?.len());
    }
    let contribution_count = body(reader.count())?;
    if contribution_count > MAX_CONTRIBUTIONS {
        return mismatch("too many contributions");
    }
    for _ in 0..contribution_count {
        let slot = body(reader.varint())?;
        let entry = context.entry(slot);
        visitor.contribution(slot, entry);
        body(reader.u8())?;
        let Some(entry) = entry else {
            return mismatch("slot out of range");
        };
        each_field(reader, entry, true, |_| {})?;
    }
    Ok(())
}

/// The values reading a metric point record's body ([`decode_metric_point`]) can hold: its
/// attributes (its definition's whole signature) and, for a histogram, each bucket count it
/// declares, counted once the length is read, so a body that fails partway counts what decoding
/// had sized before it failed. Reads without allocating.
pub fn metric_point_values<'a>(context: &impl RecordContext<'a>, record: &[u8]) -> usize {
    let mut values = 0usize;
    let _ = walk_metric_point(context, &mut Reader::new(record), &mut values);
    values
}

fn walk_metric_point<'a>(
    context: &impl RecordContext<'a>,
    reader: &mut Reader<'_>,
    values: &mut usize,
) -> Checked<()> {
    let (_, entry) = slot(reader, context, RecordKind::MetricPoint)?;
    *values = values.saturating_add(entry.signature_len());
    each_field(reader, entry, false, |_| {})?;
    body(reader.zigzag())?;
    body(reader.zigzag())?;
    flags32(reader)?;
    body(reader.u8())?;
    if body(reader.u8())? != EXPONENTIAL_HISTOGRAM {
        return Ok(());
    }
    body(reader.varint())?;
    raw_float(reader)?;
    let present = body(reader.u8())?;
    if present & 1 != 0 {
        finite(reader)?;
    }
    if present & 2 != 0 {
        finite(reader)?;
    }
    body(reader.varint())?;
    body(reader.zigzag())?;
    for _ in 0..2 {
        body(reader.zigzag())?;
        let len = body(reader.count())?;
        if len > MAX_EXPONENTIAL_BUCKETS || len > reader.len() {
            return mismatch("histogram buckets past the record's end");
        }
        // One value each: a value's share covers the decoder's vector growing to twice the length.
        *values = values.saturating_add(len);
        for _ in 0..len {
            body(reader.varint())?;
        }
    }
    Ok(())
}

/// A record's context kept apart from its batch: the record header and the entries and trace
/// IDs it names, under their original slot numbers and indexes. A dead-lettered record decodes
/// through this exactly as it would have in its batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Standalone<'a> {
    pub header: super::Header<'a>,
    pub entries: Vec<(u64, Entry<'a>)>,
    pub traces: Vec<(u64, [u8; 16])>,
}

impl<'a> RecordContext<'a> for Standalone<'a> {
    fn base_time_ns(&self) -> u64 {
        self.header.base_time_ns
    }

    fn entry(&self, slot: u64) -> Option<&Entry<'a>> {
        self.entries
            .iter()
            .find(|(original, _)| *original == slot)
            .map(|(_, entry)| entry)
    }

    fn trace(&self, index: u64) -> Option<[u8; 16]> {
        self.traces
            .iter()
            .find(|(original, _)| *original == index)
            .map(|(_, trace)| *trace)
    }
}

/// The value type a signature byte names; used by the encoder to check fields.
pub(crate) fn type_of(value: crate::Value<'_>) -> ValueType {
    match value {
        crate::Value::Int(_) => ValueType::Int,
        crate::Value::Float(_) => ValueType::Float,
        crate::Value::Bool(_) => ValueType::Bool,
        crate::Value::Str(_) => ValueType::String,
    }
}
