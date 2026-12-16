//! Builds one compact batch. Every refusal leaves the batch as it was.

use std::collections::HashMap;

use crate::decode::{
    attribute_len, field_states_attribute_len, field_states_len, record_context_len,
    record_fixed_len, record_len, request_len, tail_len,
};
use crate::wire::{put_string, put_varint, string_fits, varint_len, zigzag};
use crate::{
    EncodeError, EncodingDefinition, FieldState, FieldValue, Limit, Value, ValueType, MAGIC,
    MAX_BATCH_BYTES, MAX_DEFINITIONS, MAX_RECORDS, MAX_TRACES,
};

type Encoded<T> = Result<T, EncodeError>;

/// What a batch says once: who sent it, the seed its event IDs derive from, and the resource.
#[derive(Clone, Copy, Debug)]
pub struct BatchHeader<'a> {
    /// Random per process and queue.
    pub stream_id: [u8; 16],
    pub sequence: u64,
    /// Fresh from the OS random source for every batch, never reused. A retry resends the
    /// finished bytes, so it carries the same seed and the same event IDs.
    pub seed: [u8; 16],
    /// Record times are offsets from this.
    pub base_time_ns: u64,
    pub resource: &'a [(&'a str, Value<'a>)],
    pub schema_url: &'a str,
}

/// What the definition table adds to an encoding definition: the facts that vary per snapshot
/// or per process, so the server-owned definition cannot hold them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding<'a> {
    pub observation_id: &'a str,
    /// `None` for a baseline observation, the overlay's ID for an overlay.
    pub overlay_id: Option<&'a str>,
    pub publication_revision: u64,
    pub code_function_name: Option<&'a str>,
    pub code_file_path: Option<&'a str>,
    pub code_line_number: Option<u64>,
}

/// The trace context an event was recorded in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceContext {
    /// Never all zero: pass `None` for an event outside a trace.
    pub trace_id: [u8; 16],
    /// All zero is allowed, and decodes to a record with no span ID.
    pub span_id: [u8; 8],
    pub flags: u8,
}

/// Builds one batch. Add each definition once, then its records, then [`Self::finish`].
pub struct BatchEncoder {
    head: Vec<u8>,
    base_time_ns: u64,
    definitions: Vec<u8>,
    slots: Vec<Slot>,
    traces: Vec<[u8; 16]>,
    trace_refs: HashMap<[u8; 16], u64>,
    records: Vec<u8>,
    record_count: usize,
    max_otlp_bytes: usize,
    /// Sizes of the OTLP request this batch decodes to: resource attributes, schema URL, and
    /// the records so far.
    otlp_resource: usize,
    otlp_schema_url: usize,
    otlp_records: usize,
}

/// What the encoder keeps of a definition-table entry.
struct Slot {
    fields: Vec<(String, ValueType)>,
    /// The decoded size of a record of this entry before its times, trace and fields.
    otlp_fixed: usize,
}

fn string(out: &mut Vec<u8>, text: &str) -> Encoded<()> {
    if !string_fits(text) {
        return Err(EncodeError::LimitExceeded(Limit::StringChars));
    }
    put_string(out, text);
    Ok(())
}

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

const fn type_of(value: Value<'_>) -> ValueType {
    match value {
        Value::Int(_) => ValueType::Int,
        Value::Float(_) => ValueType::Float,
        Value::Bool(_) => ValueType::Bool,
        Value::Str(_) => ValueType::String,
    }
}

impl BatchEncoder {
    /// Start a batch. `max_otlp_bytes` caps the OTLP request the batch decodes to, so a batch
    /// is never sent that the receiver would refuse for its expanded size: pass the receiver's
    /// limit ([`crate::MAX_OTLP_BYTES`] for ingest).
    pub fn new(header: &BatchHeader<'_>, max_otlp_bytes: usize) -> Encoded<Self> {
        let mut head = Vec::with_capacity(256);
        head.extend_from_slice(MAGIC);
        head.extend_from_slice(&header.stream_id);
        put_varint(&mut head, header.sequence);
        head.extend_from_slice(&header.seed);
        head.extend_from_slice(&header.base_time_ns.to_le_bytes());
        put_varint(&mut head, header.resource.len() as u64);
        let mut otlp_resource = 0usize;
        for (name, attribute) in header.resource {
            string(&mut head, name)?;
            head.push(type_of(*attribute) as u8);
            value(&mut head, *attribute)?;
            otlp_resource = otlp_resource.saturating_add(attribute_len(name, *attribute));
        }
        string(&mut head, header.schema_url)?;
        let encoder = Self {
            head,
            base_time_ns: header.base_time_ns,
            definitions: Vec::new(),
            slots: Vec::new(),
            traces: Vec::new(),
            trace_refs: HashMap::new(),
            records: Vec::new(),
            record_count: 0,
            max_otlp_bytes,
            otlp_resource,
            otlp_schema_url: header.schema_url.len(),
            otlp_records: 0,
        };
        encoder.fits(0, 0, 0, 0)?;
        Ok(encoder)
    }

    /// Whether the batch stays within its limits if the tables and records grow by this much
    /// and the decoded records by `otlp` bytes.
    fn fits(&self, definitions: usize, traces: usize, records: usize, otlp: usize) -> Encoded<()> {
        let trace_count = self.traces.len().saturating_add(traces);
        let size = [
            self.head.len(),
            varint_len(self.slots.len().saturating_add(definitions) as u64),
            self.definitions.len(),
            varint_len(trace_count as u64),
            trace_count.saturating_mul(16),
            varint_len(self.record_count.saturating_add(records) as u64),
            self.records.len(),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add);
        if size > MAX_BATCH_BYTES {
            return Err(EncodeError::LimitExceeded(Limit::BatchBytes));
        }
        let decoded = request_len(
            self.otlp_resource,
            self.otlp_records.saturating_add(otlp),
            self.otlp_schema_url,
        );
        if decoded > self.max_otlp_bytes {
            return Err(EncodeError::LimitExceeded(Limit::OtlpBytes));
        }
        Ok(())
    }

    /// The exact size of the OTLP request the batch so far decodes to. A batch that has been
    /// attempted can never be split, so the size is capped here, before the first send.
    pub fn otlp_len(&self) -> usize {
        request_len(self.otlp_resource, self.otlp_records, self.otlp_schema_url)
    }

    /// Add one definition-table entry and return its slot. The entry, not the definition, holds
    /// the capture-time provenance, so the same definition may be added again with a different
    /// binding (a baseline and an overlay of one observation, or two publication revisions) and
    /// each record decodes with the provenance of the slot it names.
    pub fn add_definition(
        &mut self,
        definition: &EncodingDefinition,
        binding: &Binding<'_>,
    ) -> Encoded<u64> {
        if self.slots.len() >= MAX_DEFINITIONS {
            return Err(EncodeError::LimitExceeded(Limit::Definitions));
        }
        let start = self.definitions.len();
        let written = self
            .write_definition(definition, binding)
            .and_then(|()| self.fits(1, 0, 0, 0));
        if let Err(error) = written {
            self.definitions.truncate(start);
            return Err(error);
        }
        let slot = self.slots.len() as u64;
        self.slots.push(Slot {
            fields: definition.fields().to_vec(),
            otlp_fixed: record_fixed_len(definition, tail_len(definition, binding)),
        });
        Ok(slot)
    }

    fn write_definition(
        &mut self,
        definition: &EncodingDefinition,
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
        out.extend_from_slice(&definition.encoding_id());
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

    /// Add one event. `fields` are the definition's fields, in its order, each a value of the
    /// declared type or the reason there is none.
    ///
    /// A `LimitExceeded` other than `StringChars` or `FieldStates` means the batch is full: finish it and add
    /// the record to the next one. If it comes from an empty batch, the record can never be
    /// sent compactly and needs today's path.
    pub fn add_record(
        &mut self,
        slot: u64,
        time_unix_nano: u64,
        trace: Option<&TraceContext>,
        fields: &[FieldValue<'_>],
    ) -> Encoded<()> {
        if self.record_count >= MAX_RECORDS {
            return Err(EncodeError::LimitExceeded(Limit::Records));
        }
        let start = self.records.len();
        let written = self
            .write_record(slot, time_unix_nano, trace, fields)
            .and_then(|(new_trace, otlp)| {
                self.fits(0, usize::from(new_trace), 1, otlp)?;
                Ok((new_trace, otlp))
            });
        let (new_trace, otlp) = match written {
            Ok(written) => written,
            Err(error) => {
                self.records.truncate(start);
                return Err(error);
            }
        };
        if let (true, Some(trace)) = (new_trace, trace) {
            self.traces.push(trace.trace_id);
            self.trace_refs
                .insert(trace.trace_id, self.traces.len() as u64);
        }
        self.record_count = self.record_count.saturating_add(1);
        self.otlp_records = self.otlp_records.saturating_add(otlp);
        Ok(())
    }

    /// Write the record's bytes. Returns whether its trace ID is new to the trace table, which
    /// the caller adds only once the record is known to fit, and the bytes the record adds to
    /// the decoded OTLP request.
    fn write_record(
        &mut self,
        slot: u64,
        time_unix_nano: u64,
        trace: Option<&TraceContext>,
        fields: &[FieldValue<'_>],
    ) -> Encoded<(bool, usize)> {
        let entry = usize::try_from(slot)
            .ok()
            .and_then(|slot| self.slots.get(slot))
            .ok_or(EncodeError::Invalid("unknown definition slot"))?;
        if entry.fields.len() != fields.len() {
            return Err(EncodeError::Invalid(
                "wrong number of fields for the definition",
            ));
        }
        let offset = i128::from(time_unix_nano).saturating_sub(i128::from(self.base_time_ns));
        let offset = i64::try_from(offset)
            .map_err(|_| EncodeError::Invalid("time is too far from the batch's base time"))?;
        let out = &mut self.records;
        put_varint(out, slot);
        put_varint(out, zigzag(offset));
        let mut new_trace = false;
        match trace {
            None => out.push(0),
            Some(trace) => {
                if trace.trace_id == [0; 16] {
                    return Err(EncodeError::Invalid("a trace ID is all zero"));
                }
                let trace_ref = match self.trace_refs.get(&trace.trace_id) {
                    Some(trace_ref) => *trace_ref,
                    None if self.traces.len() >= MAX_TRACES => {
                        return Err(EncodeError::LimitExceeded(Limit::Traces));
                    }
                    None => {
                        new_trace = true;
                        (self.traces.len() as u64).saturating_add(1)
                    }
                };
                put_varint(out, trace_ref);
                out.extend_from_slice(&trace.span_id);
                out.push(trace.flags);
            }
        }
        let mut otlp = entry
            .otlp_fixed
            .saturating_add(record_context_len(time_unix_nano, trace));
        let mut states: Vec<(&str, &str)> = Vec::new();
        for (field, (name, expected)) in fields.iter().zip(&entry.fields) {
            match field {
                FieldValue::Truncated(_) => {
                    return Err(EncodeError::Invalid("format 1 has no truncated values"));
                }
                FieldValue::Unusable(FieldState::Redacted | FieldState::InvalidString) => {
                    return Err(EncodeError::Invalid("format 1 has no such field state"));
                }
                FieldValue::Unusable(state) => {
                    out.push(*state as u8);
                    states.push((name, state.as_str()));
                }
                FieldValue::Value(field) if type_of(*field) == *expected => {
                    out.push(0);
                    value(out, *field)?;
                    otlp = otlp.saturating_add(attribute_len(name, *field));
                }
                FieldValue::Value(_) => {
                    return Err(EncodeError::Invalid("a value is not of the field's type"));
                }
            }
        }
        if !states.is_empty() {
            // Measured, never built: the encoder only needs the size the decoder will write.
            let len = field_states_len(&mut states)
                .ok_or(EncodeError::LimitExceeded(Limit::FieldStates))?;
            otlp = otlp.saturating_add(field_states_attribute_len(len));
        }
        Ok((new_trace, record_len(otlp)))
    }

    pub fn record_count(&self) -> usize {
        self.record_count
    }

    /// The batch's bytes. An empty batch is refused: there is nothing to send.
    pub fn finish(self) -> Encoded<Vec<u8>> {
        if self.record_count == 0 {
            return Err(EncodeError::Invalid("a batch needs at least one record"));
        }
        let mut out = self.head;
        put_varint(&mut out, self.slots.len() as u64);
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
