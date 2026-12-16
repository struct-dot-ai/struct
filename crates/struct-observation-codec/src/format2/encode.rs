//! Builds one format 2 batch. Every refusal leaves the batch as it was.

use std::collections::HashMap;

use super::record::{
    type_of, EXPONENTIAL_HISTOGRAM, FLOAT_GAUGE, FLOAT_SUM, INT_GAUGE, INT_SUM, NEW_SERIES,
    OVERFLOW_SERIES,
};
use super::{
    Aggregate, Attribute, AttributeValue, BatchHeader, Contribution, EntryDefinition, Event,
    MetricPoint, RecordKind, Refusals, Span, Trailer, MAGIC, MAX_CONTRIBUTIONS,
    MAX_EXPONENTIAL_BUCKETS, MAX_LINKS, MAX_REASONS, MAX_REASON_BYTES, MAX_REFUSAL_BYTES,
    MAX_RESOURCE_ATTRIBUTES, MAX_SCALE, MAX_SMALL_ATTRIBUTES, MAX_TRAILER_BYTES, MIN_SCALE,
};
use crate::wire::{put_string, put_varint, string_fits, varint_len, zigzag};
use crate::{
    Binding, EncodeError, EncodingDefinition, FieldState, FieldValue, Limit, MetricDefinition,
    Value, ValueType, MAX_ATTRIBUTES, MAX_BATCH_BYTES, MAX_DEFINITIONS, MAX_RECORDS, MAX_TRACES,
};

type Encoded<T> = Result<T, EncodeError>;

const ARRAY_TAG: u8 = 4;

/// Most record scratch the encoder keeps between calls.
const RETAINED_SCRATCH_BYTES: usize = 64 * 1024;

fn string(out: &mut Vec<u8>, text: &str) -> Encoded<()> {
    if !string_fits(text) {
        return Err(EncodeError::LimitExceeded(Limit::StringChars));
    }
    put_string(out, text);
    Ok(())
}

/// A captured value: floats finite.
fn value(out: &mut Vec<u8>, value: Value<'_>) -> Encoded<()> {
    match value {
        Value::Int(value) => put_varint(out, zigzag(value)),
        Value::Float(value) if value.is_finite() => out.extend_from_slice(&value.to_le_bytes()),
        Value::Float(_) => return Err(EncodeError::Invalid("a float is NaN or infinite")),
        Value::Bool(value) => out.push(u8::from(value)),
        Value::Str(value) => string(out, value)?,
    }
    Ok(())
}

fn finite(out: &mut Vec<u8>, number: f64) -> Encoded<()> {
    value(out, Value::Float(number))
}

/// Write a count and the attributes. Stops as soon as `out` passes 1 MiB, refusing with
/// `over`: nothing that long fits a batch, so the scratch never grows far past it.
fn attributes(
    out: &mut Vec<u8>,
    attributes: &[Attribute<'_>],
    limit: usize,
    over: Limit,
) -> Encoded<()> {
    if attributes.len() > limit {
        return Err(EncodeError::Invalid("too many attributes"));
    }
    let within = |out: &Vec<u8>| {
        if out.len() > MAX_BATCH_BYTES {
            Err(EncodeError::LimitExceeded(over))
        } else {
            Ok(())
        }
    };
    put_varint(out, attributes.len() as u64);
    for (name, attribute) in attributes {
        string(out, name)?;
        match attribute {
            AttributeValue::Scalar(scalar) => {
                out.push(type_of(*scalar) as u8);
                value(out, *scalar)?;
            }
            AttributeValue::Array { element, values } => {
                out.push(ARRAY_TAG);
                out.push(*element as u8);
                put_varint(out, values.len() as u64);
                for item in *values {
                    if type_of(*item) != *element {
                        return Err(EncodeError::Invalid("an array mixes types"));
                    }
                    value(out, *item)?;
                    within(out)?;
                }
            }
        }
        within(out)?;
    }
    Ok(())
}

fn reason_name(name: &str) -> Encoded<()> {
    let valid = !name.is_empty()
        && name.len() <= MAX_REASON_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if valid {
        Ok(())
    } else {
        Err(EncodeError::Invalid(
            "a refusal reason is not a short snake_case name",
        ))
    }
}

/// The record header: format version to the end of the scope block.
fn header(header: &BatchHeader<'_>) -> Encoded<Vec<u8>> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&header.stream_id);
    put_varint(&mut out, header.sequence);
    out.extend_from_slice(&header.seed);
    out.extend_from_slice(&header.base_time_ns.to_le_bytes());
    attributes(
        &mut out,
        header.resource,
        MAX_RESOURCE_ATTRIBUTES,
        Limit::HeaderBytes,
    )?;
    string(&mut out, header.resource_schema_url)?;
    let scope = header.scope;
    string(&mut out, scope.name)?;
    string(&mut out, scope.version)?;
    string(&mut out, scope.schema_url)?;
    attributes(
        &mut out,
        scope.attributes,
        MAX_SMALL_ATTRIBUTES,
        Limit::HeaderBytes,
    )?;
    // The receiver bounds the rebuilt resource and scope; refuse what it would refuse.
    match super::parse_record_header(&out) {
        Ok(_) => Ok(out),
        Err(crate::DecodeError::LimitExceeded(limit)) => Err(EncodeError::LimitExceeded(limit)),
        Err(_) => Err(EncodeError::Invalid("the header does not read back")),
    }
}

fn refusals(out: &mut Vec<u8>, refusals: &Refusals<'_>) -> Encoded<()> {
    if refusals.reasons.len() > MAX_REASONS {
        return Err(EncodeError::Invalid("too many refusal reasons"));
    }
    let start = out.len();
    put_varint(out, refusals.reasons.len() as u64);
    for (index, (name, total)) in refusals.reasons.iter().enumerate() {
        reason_name(name)?;
        if refusals
            .reasons
            .iter()
            .take(index)
            .any(|(seen, _)| seen == name)
        {
            return Err(EncodeError::Invalid("a refusal reason is repeated"));
        }
        put_string(out, name);
        put_varint(out, *total);
    }
    put_varint(out, refusals.counters.len() as u64);
    for counter in refusals.counters {
        if counter.reason >= refusals.reasons.len() {
            return Err(EncodeError::Invalid("a refusal counter names no reason"));
        }
        out.extend_from_slice(&counter.encoding_id);
        put_varint(out, counter.epoch);
        put_varint(out, counter.reason as u64);
        put_varint(out, counter.count);
        // Stop as soon as the section is over its limit, so a long slice is never written out.
        if out.len().saturating_sub(start) > MAX_REFUSAL_BYTES {
            return Err(EncodeError::LimitExceeded(Limit::RefusalBytes));
        }
    }
    if out.len().saturating_sub(start) > MAX_REFUSAL_BYTES {
        return Err(EncodeError::LimitExceeded(Limit::RefusalBytes));
    }
    Ok(())
}

/// The bytes these refusal counts take in a batch, or why they cannot be carried. The SDK
/// carries every reason total and the per-definition counters that fit in
/// [`MAX_REFUSAL_BYTES`], rotating the rest.
pub fn refusals_len(counts: &Refusals<'_>) -> Encoded<usize> {
    let mut out = Vec::new();
    refusals(&mut out, counts)?;
    Ok(out.len())
}

fn trailer(out: &mut Vec<u8>, trailer: &Trailer<'_>) -> Encoded<()> {
    let liveness = trailer.liveness;
    out.push(
        u8::from(liveness.tick_age_ns.is_some()) | u8::from(liveness.swap_age_ns.is_some()) << 1,
    );
    for age in [liveness.tick_age_ns, liveness.swap_age_ns]
        .into_iter()
        .flatten()
    {
        put_varint(out, age);
    }
    refusals(out, &trailer.refusals)
}

/// Builds one format 2 batch. Add entries, then records in any order of kind, then
/// [`Self::finish`]. A refused call leaves the batch exactly as it was.
pub struct BatchEncoder {
    head: Vec<u8>,
    base_time_ns: u64,
    definitions: Vec<u8>,
    /// Each entry's kind, signature and encoded length.
    entries: Vec<(RecordKind, Vec<ValueType>, usize)>,
    traces: Vec<[u8; 16]>,
    trace_refs: HashMap<[u8; 16], u64>,
    records: Vec<u8>,
    record_count: usize,
    /// Reused for the record being written, before it is known to fit.
    body: Vec<u8>,
}

impl BatchEncoder {
    /// Start a batch. Refuses a header that is not valid or whose resource and scope rebuild
    /// past [`super::MAX_HEADER_OTLP_BYTES`]. The liveness ages and refusal counts are written
    /// by [`Self::finish`], so they are read when the batch is finished; the batch keeps
    /// [`MAX_TRAILER_BYTES`] free for them.
    pub fn new(header_fields: &BatchHeader<'_>) -> Encoded<Self> {
        let encoder = Self {
            head: header(header_fields)?,
            base_time_ns: header_fields.base_time_ns,
            definitions: Vec::new(),
            entries: Vec::new(),
            traces: Vec::new(),
            trace_refs: HashMap::new(),
            records: Vec::new(),
            record_count: 0,
            body: Vec::new(),
        };
        encoder.fits(0, 0, 0)?;
        Ok(encoder)
    }

    /// The batch's size so far, as encoded, before compression and without its trailer.
    pub fn len(&self) -> usize {
        self.size(0, 0, 0).saturating_sub(MAX_TRAILER_BYTES)
    }

    pub fn is_empty(&self) -> bool {
        self.record_count == 0
    }

    pub fn record_count(&self) -> usize {
        self.record_count
    }

    fn size(&self, definitions: usize, traces: usize, record: usize) -> usize {
        let trace_count = self.traces.len().saturating_add(traces);
        let record_count = self.record_count.saturating_add(usize::from(record > 0));
        [
            self.head.len(),
            MAX_TRAILER_BYTES,
            varint_len(self.entries.len().saturating_add(definitions) as u64),
            self.definitions.len(),
            varint_len(trace_count as u64),
            trace_count.saturating_mul(16),
            varint_len(record_count as u64),
            self.records.len(),
            record,
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }

    fn fits(&self, definitions: usize, traces: usize, record: usize) -> Encoded<()> {
        if self.size(definitions, traces, record) > MAX_BATCH_BYTES {
            return Err(EncodeError::LimitExceeded(Limit::BatchBytes));
        }
        Ok(())
    }

    /// Add one definition-table entry and return its slot. The binding holds the capture-time
    /// provenance, so one definition may be added again with another binding.
    pub fn add_entry(
        &mut self,
        definition: &EntryDefinition<'_>,
        binding: &Binding<'_>,
    ) -> Encoded<u64> {
        if self.entries.len() >= MAX_DEFINITIONS {
            return Err(EncodeError::LimitExceeded(Limit::Definitions));
        }
        if definition.signature.len() > MAX_ATTRIBUTES {
            return Err(EncodeError::Invalid("a signature has too many fields"));
        }
        let start = self.definitions.len();
        let written = self
            .write_entry(definition, binding)
            .and_then(|()| self.fits(1, 0, 0));
        if let Err(error) = written {
            self.definitions.truncate(start);
            return Err(error);
        }
        let slot = self.entries.len() as u64;
        self.entries.push((
            definition.kind,
            definition.signature.to_vec(),
            self.definitions.len().saturating_sub(start),
        ));
        Ok(slot)
    }

    /// [`Self::add_entry`] for an event definition: its signature is its fields' types.
    pub fn add_event_definition(
        &mut self,
        definition: &EncodingDefinition,
        binding: &Binding<'_>,
    ) -> Encoded<u64> {
        let signature: Vec<ValueType> = definition.fields().iter().map(|(_, t)| *t).collect();
        self.add_entry(
            &EntryDefinition {
                encoding_id: definition.encoding_id(),
                kind: RecordKind::Event,
                signature: &signature,
            },
            binding,
        )
    }

    /// [`Self::add_entry`] for a metric definition: its signature is its point attributes'
    /// types. Today a metric entry carries [`super::health::BINDING`]: a series is the
    /// instrument's, shared by every Observation that emits it.
    pub fn add_metric_definition(
        &mut self,
        definition: &MetricDefinition,
        binding: &Binding<'_>,
    ) -> Encoded<u64> {
        let signature: Vec<ValueType> = definition.fields().iter().map(|(_, t)| *t).collect();
        self.add_entry(
            &EntryDefinition {
                encoding_id: definition.encoding_id(),
                kind: RecordKind::MetricPoint,
                signature: &signature,
            },
            binding,
        )
    }

    /// [`Self::add_entry`] for a span definition: its signature is its fields' types in the
    /// definition's listed order. Each contribution to a span names its own entry.
    pub fn add_span_definition(
        &mut self,
        definition: &crate::SpanDefinition,
        binding: &Binding<'_>,
    ) -> Encoded<u64> {
        let signature: Vec<ValueType> = definition.fields().iter().map(|(_, t)| *t).collect();
        self.add_entry(
            &EntryDefinition {
                encoding_id: definition.encoding_id(),
                kind: RecordKind::Span,
                signature: &signature,
            },
            binding,
        )
    }

    fn write_entry(
        &mut self,
        definition: &EntryDefinition<'_>,
        binding: &Binding<'_>,
    ) -> Encoded<()> {
        if binding
            .code_line_number
            .is_some_and(|line| i64::try_from(line).is_err())
        {
            return Err(EncodeError::Invalid(
                "a line number is over the signed 64-bit range",
            ));
        }
        let out = &mut self.definitions;
        out.extend_from_slice(&definition.encoding_id);
        out.push(definition.kind as u8);
        put_varint(out, definition.signature.len() as u64);
        out.extend(
            definition
                .signature
                .iter()
                .map(|value_type| *value_type as u8),
        );
        string(out, binding.observation_id)?;
        match binding.overlay_id {
            None => out.push(0),
            Some(overlay_id) => {
                out.push(1);
                string(out, overlay_id)?;
            }
        }
        put_varint(out, binding.publication_revision);
        out.push(
            u8::from(binding.code_function_name.is_some())
                | u8::from(binding.code_file_path.is_some()) << 1
                | u8::from(binding.code_line_number.is_some()) << 2,
        );
        for text in [binding.code_function_name, binding.code_file_path]
            .into_iter()
            .flatten()
        {
            string(out, text)?;
        }
        if let Some(line) = binding.code_line_number {
            put_varint(out, line);
        }
        Ok(())
    }

    /// The entry at `slot`, which must be of `kind`.
    fn signature(&self, slot: u64, kind: RecordKind) -> Encoded<&[ValueType]> {
        let (entry_kind, signature, _) = usize::try_from(slot)
            .ok()
            .and_then(|slot| self.entries.get(slot))
            .ok_or(EncodeError::Invalid("unknown definition slot"))?;
        if *entry_kind != kind {
            return Err(EncodeError::Invalid(
                "the slot names an entry of another kind",
            ));
        }
        Ok(signature)
    }

    fn offset(&self, time_unix_nano: u64) -> Encoded<u64> {
        let offset = i128::from(time_unix_nano).saturating_sub(i128::from(self.base_time_ns));
        let offset = i64::try_from(offset)
            .map_err(|_| EncodeError::Invalid("time is too far from the batch's base time"))?;
        Ok(zigzag(offset))
    }

    /// The trace table reference for a trace ID, and whether the ID is new to the table.
    fn trace_ref(&self, trace_id: [u8; 16]) -> Encoded<(u64, bool)> {
        if trace_id == [0; 16] {
            return Err(EncodeError::Invalid("a trace ID is all zero"));
        }
        match self.trace_refs.get(&trace_id) {
            Some(trace_ref) => Ok((*trace_ref, false)),
            None if self.traces.len() >= MAX_TRACES => {
                Err(EncodeError::LimitExceeded(Limit::Traces))
            }
            None => Ok(((self.traces.len() as u64).saturating_add(1), true)),
        }
    }

    /// The size of a batch holding only this record, its entries and its trace ID, as a fresh
    /// batch would number them: slots from zero in order of first use, trace reference 1.
    fn alone(&self, body: usize, slots: &[u64], trace_ref: Option<u64>) -> usize {
        let mut entries = 0usize;
        let mut distinct: Vec<u64> = Vec::new();
        // Reference widths as written here and as a fresh batch would write them, summed apart:
        // renumbering can shrink one reference and grow another.
        let mut written = 0usize;
        let mut fresh_widths = 0usize;
        for slot in slots {
            let fresh = match distinct.iter().position(|seen| seen == slot) {
                Some(fresh) => fresh,
                None => {
                    let len = usize::try_from(*slot)
                        .ok()
                        .and_then(|slot| self.entries.get(slot))
                        .map_or(0, |(_, _, len)| *len);
                    entries = entries.saturating_add(len);
                    distinct.push(*slot);
                    distinct.len().saturating_sub(1)
                }
            };
            written = written.saturating_add(varint_len(*slot));
            fresh_widths = fresh_widths.saturating_add(varint_len(fresh as u64));
        }
        if let Some(trace_ref) = trace_ref {
            written = written.saturating_add(varint_len(trace_ref));
            fresh_widths = fresh_widths.saturating_add(1);
        }
        let body = body.saturating_sub(written).saturating_add(fresh_widths);
        [
            self.head.len(),
            MAX_TRAILER_BYTES,
            varint_len(distinct.len() as u64),
            entries,
            // Trace count and, with a trace, its ID.
            1,
            if trace_ref.is_some() { 16 } else { 0 },
            // Record count, then the record's frame.
            1,
            1,
            varint_len(body as u64),
            body,
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }

    /// Keep the record scratch for the next call unless a large record grew it: the encoder
    /// never holds more than [`RETAINED_SCRATCH_BYTES`] of it between calls.
    fn keep_scratch(&mut self, body: Vec<u8>) {
        if body.capacity() <= RETAINED_SCRATCH_BYTES {
            self.body = body;
        }
    }

    /// Append the record if it fits, registering its new trace ID. A record that could not fit
    /// even an empty batch with this header, its entries and its trace ID is refused with
    /// [`Limit::RecordBytes`], so the caller never retries it in a new batch.
    fn commit(
        &mut self,
        kind: RecordKind,
        body: &[u8],
        slots: &[u64],
        trace_ref: Option<u64>,
        new_trace: Option<[u8; 16]>,
    ) -> Encoded<()> {
        let framed = 1usize
            .saturating_add(varint_len(body.len() as u64))
            .saturating_add(body.len());
        if self.alone(body.len(), slots, trace_ref) > MAX_BATCH_BYTES {
            return Err(EncodeError::LimitExceeded(Limit::RecordBytes));
        }
        if self.record_count >= MAX_RECORDS {
            return Err(EncodeError::LimitExceeded(Limit::Records));
        }
        self.fits(0, usize::from(new_trace.is_some()), framed)?;
        self.records.push(kind as u8);
        put_varint(&mut self.records, body.len() as u64);
        self.records.extend_from_slice(body);
        if let Some(trace_id) = new_trace {
            self.traces.push(trace_id);
            self.trace_refs.insert(trace_id, self.traces.len() as u64);
        }
        self.record_count = self.record_count.saturating_add(1);
        Ok(())
    }

    /// Add one event. [`Limit::RecordBytes`] means the record can never be sent: count it as
    /// too large. Any other `LimitExceeded` except `StringChars` means this batch is full:
    /// finish it and add the record to the next one. The same holds for every `add_*` call.
    pub fn add_event(&mut self, event: &Event<'_>) -> Encoded<()> {
        let mut body = std::mem::take(&mut self.body);
        body.clear();
        let written = self
            .write_event(&mut body, event)
            .and_then(|(trace_ref, new_trace)| {
                self.commit(
                    RecordKind::Event,
                    &body,
                    &[event.slot],
                    trace_ref,
                    new_trace,
                )
            });
        self.keep_scratch(body);
        written
    }

    /// Write the event's body. Returns the trace reference it wrote, and its trace ID when the
    /// ID is new to the table.
    fn write_event(
        &self,
        out: &mut Vec<u8>,
        event: &Event<'_>,
    ) -> Encoded<(Option<u64>, Option<[u8; 16]>)> {
        let signature = self.signature(event.slot, RecordKind::Event)?;
        put_varint(out, event.slot);
        put_varint(out, self.offset(event.time_unix_nano)?);
        let mut new_trace = None;
        let mut written_ref = None;
        match event.trace {
            None => out.push(0),
            Some(trace) => {
                let (trace_ref, new) = self.trace_ref(trace.trace_id)?;
                new_trace = new.then_some(trace.trace_id);
                written_ref = Some(trace_ref);
                put_varint(out, trace_ref);
                out.extend_from_slice(&trace.span_id);
                out.push(trace.flags);
            }
        }
        optional_span_id(out, event.enclosing_span_id)?;
        fields(out, signature, event.fields, true)?;
        Ok((written_ref, new_trace))
    }

    /// Add one span.
    pub fn add_span(&mut self, span: &Span<'_>) -> Encoded<()> {
        let mut body = std::mem::take(&mut self.body);
        body.clear();
        let written = self
            .write_span(&mut body, span)
            .and_then(|(trace_ref, new_trace)| {
                let slots: Vec<u64> = span.contributions.iter().map(|c| c.slot).collect();
                self.commit(RecordKind::Span, &body, &slots, Some(trace_ref), new_trace)
            });
        self.keep_scratch(body);
        written
    }

    /// Write the span's body. Returns its trace reference, and its trace ID when the ID is new
    /// to the table.
    fn write_span(&self, out: &mut Vec<u8>, span: &Span<'_>) -> Encoded<(u64, Option<[u8; 16]>)> {
        let (trace_ref, new) = self.trace_ref(span.trace_id)?;
        put_varint(out, trace_ref);
        span_id(out, span.span_id)?;
        optional_span_id(out, span.parent_span_id)?;
        put_varint(out, u64::from(span.flags));
        string(out, span.trace_state)?;
        put_varint(out, self.offset(span.start_unix_nano)?);
        if span.start_unix_nano.checked_add(span.duration_ns).is_none() {
            return Err(EncodeError::Invalid("a span ends out of range"));
        }
        put_varint(out, span.duration_ns);
        out.push(span.status_code as u8);
        string(out, span.status_message)?;
        out.push(span.completion as u8);
        if span.links.len() > MAX_LINKS {
            return Err(EncodeError::Invalid("too many links"));
        }
        put_varint(out, span.links.len() as u64);
        for link in span.links {
            if link.trace_id == [0; 16] {
                return Err(EncodeError::Invalid("a trace ID is all zero"));
            }
            out.extend_from_slice(&link.trace_id);
            span_id(out, link.span_id)?;
            string(out, link.trace_state)?;
            put_varint(out, u64::from(link.flags));
            attributes(
                out,
                link.attributes,
                MAX_SMALL_ATTRIBUTES,
                Limit::RecordBytes,
            )?;
            within_body(out)?;
        }
        if span.contributions.is_empty() || span.contributions.len() > MAX_CONTRIBUTIONS {
            return Err(EncodeError::Invalid(
                "a span needs one to 256 contributions",
            ));
        }
        put_varint(out, span.contributions.len() as u64);
        for Contribution {
            slot,
            completion,
            fields: values,
        } in span.contributions
        {
            let signature = self.signature(*slot, RecordKind::Span)?;
            put_varint(out, *slot);
            out.push(*completion as u8);
            fields(out, signature, values, true)?;
        }
        Ok((trace_ref, new.then_some(span.trace_id)))
    }

    /// Add one metric point.
    pub fn add_metric_point(&mut self, point: &MetricPoint<'_>) -> Encoded<()> {
        let mut body = std::mem::take(&mut self.body);
        body.clear();
        let written = self
            .write_metric_point(&mut body, point)
            .and_then(|()| self.commit(RecordKind::MetricPoint, &body, &[point.slot], None, None));
        self.keep_scratch(body);
        written
    }

    fn write_metric_point(&self, out: &mut Vec<u8>, point: &MetricPoint<'_>) -> Encoded<()> {
        let signature = self.signature(point.slot, RecordKind::MetricPoint)?;
        put_varint(out, point.slot);
        fields(out, signature, point.attributes, false)?;
        put_varint(out, self.offset(point.time_unix_nano)?);
        put_varint(out, self.offset(point.start_time_unix_nano)?);
        put_varint(out, u64::from(point.flags));
        if point.overflow
            && point
                .attributes
                .iter()
                .any(|value| *value != FieldValue::Unusable(FieldState::Missing))
        {
            return Err(EncodeError::Invalid(
                "an overflow point's attributes must all be missing",
            ));
        }
        out.push(
            if point.new_series { NEW_SERIES } else { 0 }
                | if point.overflow { OVERFLOW_SERIES } else { 0 },
        );
        match point.aggregate {
            Aggregate::IntSum(sum) => {
                out.push(INT_SUM);
                put_varint(out, zigzag(sum));
            }
            Aggregate::FloatSum(sum) => {
                out.push(FLOAT_SUM);
                out.extend_from_slice(&sum.to_le_bytes());
            }
            Aggregate::IntGauge(last) => {
                out.push(INT_GAUGE);
                put_varint(out, zigzag(last));
            }
            Aggregate::FloatGauge(last) => {
                out.push(FLOAT_GAUGE);
                finite(out, last)?;
            }
            Aggregate::ExponentialHistogram(histogram) => {
                out.push(EXPONENTIAL_HISTOGRAM);
                put_varint(out, histogram.count);
                out.extend_from_slice(&histogram.sum.to_le_bytes());
                out.push(
                    u8::from(histogram.min.is_some()) | u8::from(histogram.max.is_some()) << 1,
                );
                for bound in [histogram.min, histogram.max].into_iter().flatten() {
                    finite(out, bound)?;
                }
                if !(MIN_SCALE..=MAX_SCALE).contains(&histogram.scale) {
                    return Err(EncodeError::Invalid("a histogram scale is out of range"));
                }
                let mut total = Some(histogram.zero_count);
                for side in [histogram.positive, histogram.negative] {
                    if side.counts.len() > MAX_EXPONENTIAL_BUCKETS {
                        return Err(EncodeError::Invalid("too many histogram buckets"));
                    }
                    total = side
                        .counts
                        .iter()
                        .try_fold(total, |total, count| total.map(|t| t.checked_add(*count)))
                        .flatten();
                }
                if total != Some(histogram.count) {
                    return Err(EncodeError::Invalid(
                        "histogram buckets do not add up to its count",
                    ));
                }
                put_varint(out, histogram.zero_count);
                put_varint(out, zigzag(i64::from(histogram.scale)));
                for side in [histogram.positive, histogram.negative] {
                    put_varint(out, zigzag(i64::from(side.offset)));
                    put_varint(out, side.counts.len() as u64);
                    for count in side.counts {
                        put_varint(out, *count);
                    }
                }
            }
        }
        Ok(())
    }

    /// The batch's bytes, with the liveness ages and refusal counts read now. An empty batch
    /// is refused: there is nothing to send. Refused counts leave the batch as it was, so the
    /// caller can finish it again with fewer counters.
    pub fn finish(&self, process: &Trailer<'_>) -> Encoded<Vec<u8>> {
        if self.record_count == 0 {
            return Err(EncodeError::Invalid("a batch needs at least one record"));
        }
        let mut out = Vec::with_capacity(self.len().saturating_add(MAX_TRAILER_BYTES));
        out.extend_from_slice(&self.head);
        trailer(&mut out, process)?;
        put_varint(&mut out, self.entries.len() as u64);
        out.extend_from_slice(&self.definitions);
        put_varint(&mut out, self.traces.len() as u64);
        for trace_id in &self.traces {
            out.extend_from_slice(trace_id);
        }
        put_varint(&mut out, self.record_count as u64);
        out.extend_from_slice(&self.records);
        Ok(out)
    }
}

fn span_id(out: &mut Vec<u8>, span_id: [u8; 8]) -> Encoded<()> {
    if span_id == [0; 8] {
        return Err(EncodeError::Invalid("a span ID is all zero"));
    }
    out.extend_from_slice(&span_id);
    Ok(())
}

fn optional_span_id(out: &mut Vec<u8>, id: Option<[u8; 8]>) -> Encoded<()> {
    match id {
        None => out.push(0),
        Some(id) => {
            out.push(1);
            span_id(out, id)?;
        }
    }
    Ok(())
}

/// One state and value per signature entry, each value of the signature's type. `cut` allows a
/// truncated string, which event fields and span contributions carry; a metric point's attributes
/// never do.
fn fields(
    out: &mut Vec<u8>,
    signature: &[ValueType],
    values: &[FieldValue<'_>],
    cut: bool,
) -> Encoded<()> {
    if signature.len() != values.len() {
        return Err(EncodeError::Invalid(
            "wrong number of fields for the definition",
        ));
    }
    for (expected, field) in signature.iter().zip(values) {
        match field {
            FieldValue::Unusable(state) => out.push(*state as u8),
            FieldValue::Truncated(_) if !cut => {
                return Err(EncodeError::Invalid(
                    "only an event or span field can be truncated",
                ));
            }
            FieldValue::Truncated(start) if *expected == ValueType::String => {
                out.push(crate::TRUNCATED_STATE);
                string(out, start)?;
            }
            FieldValue::Truncated(_) => {
                return Err(EncodeError::Invalid("only a string field can be truncated"));
            }
            FieldValue::Value(field) if type_of(*field) == *expected => {
                out.push(0);
                value(out, *field)?;
            }
            FieldValue::Value(_) => {
                return Err(EncodeError::Invalid("a value is not of the field's type"));
            }
        }
        within_body(out)?;
    }
    Ok(())
}

/// Stop writing a record body as soon as it is past any batch: renumbering in a fresh batch
/// saves at most a few hundred bytes, far less than the trailer the batch keeps free, so such
/// a record can never be sent. Bounds the scratch a refused record grows.
fn within_body(out: &[u8]) -> Encoded<()> {
    if out.len() > MAX_BATCH_BYTES {
        return Err(EncodeError::LimitExceeded(Limit::RecordBytes));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format2::{Completion, Contribution, Scope, StatusCode};

    fn header() -> BatchHeader<'static> {
        BatchHeader {
            stream_id: [7; 16],
            sequence: 1,
            seed: [9; 16],
            base_time_ns: 1_000,
            resource: &[],
            resource_schema_url: "",
            scope: Scope::default(),
        }
    }

    const BINDING: Binding<'static> = Binding {
        observation_id: "obs",
        overlay_id: None,
        publication_revision: 1,
        code_function_name: None,
        code_file_path: None,
        code_line_number: None,
    };

    fn with_entries(count: usize) -> BatchEncoder {
        let mut encoder = BatchEncoder::new(&header()).unwrap();
        for _ in 0..count {
            encoder
                .add_entry(
                    &EntryDefinition {
                        encoding_id: [1; 32],
                        kind: RecordKind::Span,
                        signature: &[ValueType::Int],
                    },
                    &BINDING,
                )
                .unwrap();
        }
        encoder
    }

    #[test]
    fn a_record_alone_counts_references_that_grow_when_renumbered() {
        // Slot 128 first: renumbered it shrinks to 0, while 127 grows to 128.
        let order: Vec<u64> = std::iter::once(128).chain(0..128).collect();
        let fields = [FieldValue::Value(Value::Int(1))];
        let contributions: Vec<Contribution<'_>> = order
            .iter()
            .map(|slot| Contribution {
                slot: *slot,
                completion: Completion::Ended,
                fields: &fields,
            })
            .collect();
        let span = Span {
            trace_id: [3; 16],
            span_id: [4; 8],
            parent_span_id: None,
            flags: 1,
            trace_state: "",
            start_unix_nano: 1_000,
            duration_ns: 5,
            status_code: StatusCode::Unset,
            status_message: "",
            completion: Completion::Ended,
            links: &[],
            contributions: &contributions,
        };
        let busy = with_entries(129);
        let mut body = Vec::new();
        let (trace_ref, _) = busy.write_span(&mut body, &span).unwrap();
        let estimate = busy.alone(body.len(), &order, Some(trace_ref));

        // A fresh batch holding the same entries, numbered by first use.
        let mut fresh = with_entries(129);
        let renumbered: Vec<Contribution<'_>> = (0..129)
            .map(|slot| Contribution {
                slot,
                completion: Completion::Ended,
                fields: &fields,
            })
            .collect();
        fresh
            .add_span(&Span {
                contributions: &renumbered,
                ..span
            })
            .unwrap();
        assert_eq!(estimate, fresh.len().saturating_add(MAX_TRAILER_BYTES));
    }

    #[test]
    fn a_refused_large_record_leaves_no_large_scratch() {
        let long = "a".repeat(4_096);
        let fields = [FieldValue::Value(Value::Str(&long))];
        let wide: Vec<Contribution<'_>> = (0..256)
            .map(|slot| Contribution {
                slot,
                completion: Completion::Ended,
                fields: &fields,
            })
            .collect();
        let mut strings = BatchEncoder::new(&header()).unwrap();
        for _ in 0..256 {
            strings
                .add_entry(
                    &EntryDefinition {
                        encoding_id: [2; 32],
                        kind: RecordKind::Span,
                        signature: &[ValueType::String],
                    },
                    &BINDING,
                )
                .unwrap();
        }
        let span = Span {
            trace_id: [3; 16],
            span_id: [4; 8],
            parent_span_id: None,
            flags: 1,
            trace_state: "",
            start_unix_nano: 1_000,
            duration_ns: 5,
            status_code: StatusCode::Unset,
            status_message: "",
            completion: Completion::Ended,
            links: &[],
            contributions: &wide,
        };
        assert_eq!(
            strings.add_span(&span),
            Err(EncodeError::LimitExceeded(Limit::RecordBytes))
        );
        assert!(strings.body.capacity() <= RETAINED_SCRATCH_BYTES);
    }

    #[test]
    fn a_body_stops_being_written_once_it_is_past_any_batch() {
        // 255 contributions of 8 KiB each, and a last one with a value of the wrong type:
        // writing stops at 1 MiB, so the error is the size, never the type.
        let mut strings = BatchEncoder::new(&header()).unwrap();
        for _ in 0..256 {
            strings
                .add_entry(
                    &EntryDefinition {
                        encoding_id: [2; 32],
                        kind: RecordKind::Span,
                        signature: &[ValueType::String],
                    },
                    &BINDING,
                )
                .unwrap();
        }
        let long = "é".repeat(4_096);
        let good = [FieldValue::Value(Value::Str(&long))];
        let wrong = [FieldValue::Value(Value::Int(1))];
        let mut contributions: Vec<Contribution<'_>> = (0..255)
            .map(|slot| Contribution {
                slot,
                completion: Completion::Ended,
                fields: &good,
            })
            .collect();
        contributions.push(Contribution {
            slot: 255,
            completion: Completion::Ended,
            fields: &wrong,
        });
        let span = Span {
            trace_id: [3; 16],
            span_id: [4; 8],
            parent_span_id: None,
            flags: 1,
            trace_state: "",
            start_unix_nano: 1_000,
            duration_ns: 5,
            status_code: StatusCode::Unset,
            status_message: "",
            completion: Completion::Ended,
            links: &[],
            contributions: &contributions,
        };
        let mut body = Vec::new();
        assert_eq!(
            strings.write_span(&mut body, &span),
            Err(EncodeError::LimitExceeded(Limit::RecordBytes))
        );
        assert!(body.len() <= MAX_BATCH_BYTES + 8_300);

        // A link whose one array attribute is over a batch stops inside the array.
        let ints = vec![Value::Int(i64::MAX); 200_000];
        let attributes = [(
            "acme.ints",
            AttributeValue::Array {
                element: ValueType::Int,
                values: &ints,
            },
        )];
        let links = [crate::format2::Link {
            trace_id: [5; 16],
            span_id: [6; 8],
            trace_state: "",
            flags: 0,
            attributes: &attributes,
        }];
        let mut body = Vec::new();
        assert_eq!(
            strings.write_span(
                &mut body,
                &Span {
                    links: &links,
                    ..span
                }
            ),
            Err(EncodeError::LimitExceeded(Limit::RecordBytes))
        );
        assert!(body.len() <= MAX_BATCH_BYTES + 16);
    }
}
