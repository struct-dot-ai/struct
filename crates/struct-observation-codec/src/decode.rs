//! Rebuilds OTLP logs from an untrusted compact batch.
//!
//! The protobuf is written by hand, in field-number order with defaults left out, which is what
//! `prost` writes. That keeps `opentelemetry-proto` out of this crate's dependencies: ingest and
//! the SDK's native module pin different versions of it. The tests decode the result with the
//! real types.

use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::json::{write_string, Text, TextLen};
use crate::wire::{put_varint, varint_len, Reader};
use crate::{
    Binding, DecodeError, EncodingDefinition, Limit, TraceContext, Value, ValueType, MAGIC,
    MAX_BATCH_BYTES, MAX_DEFINITIONS, MAX_FIELD_STATES_BYTES, MAX_RECORDS, MAX_TRACES,
};

type Decoded<T> = Result<T, DecodeError>;

/// A decoded batch, ready for the existing OTLP sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedBatch {
    /// An encoded `ExportLogsServiceRequest`: one resource, the `struct.capture` scope, and one
    /// log record per compact record, in batch order.
    pub otlp: Vec<u8>,
    pub record_count: usize,
    pub stream_id: [u8; 16],
    pub sequence: u64,
}

/// The ID of the record at `index` in a batch with this seed: the first 16 bytes of
/// `SHA-256(seed || varint(index))` with the UUIDv4 version and variant bits set. Exported as
/// `log.record.uid`, 32 lowercase hex characters.
pub fn event_id(seed: &[u8; 16], index: u64) -> [u8; 16] {
    let mut input = Vec::with_capacity(26);
    input.extend_from_slice(seed);
    put_varint(&mut input, index);
    let mut id = [0u8; 16];
    for (index, (byte, hashed)) in id.iter_mut().zip(Sha256::digest(&input)).enumerate() {
        *byte = match index {
            6 => (hashed & 0x0f) | 0x40,
            8 => (hashed & 0x3f) | 0x80,
            _ => hashed,
        };
    }
    id
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        for nibble in [byte >> 4, byte & 0x0f] {
            out.push(char::from_digit(u32::from(nibble), 16).unwrap_or('0'));
        }
    }
    out
}

// Protobuf field numbers of the OTLP messages written here.
pub(crate) const LOG_TIME: u64 = 1;
pub(crate) const LOG_SEVERITY_NUMBER: u64 = 2;
pub(crate) const LOG_SEVERITY_TEXT: u64 = 3;
pub(crate) const LOG_ATTRIBUTES: u64 = 6;
pub(crate) const LOG_FLAGS: u64 = 8;
pub(crate) const LOG_TRACE_ID: u64 = 9;
pub(crate) const LOG_SPAN_ID: u64 = 10;
pub(crate) const LOG_OBSERVED_TIME: u64 = 11;
pub(crate) const LOG_EVENT_NAME: u64 = 12;
pub(crate) const RESOURCE_ATTRIBUTES: u64 = 1;
const SCOPE_NAME: &str = "struct.capture";

pub(crate) const VARINT: u64 = 0;
pub(crate) const FIXED64: u64 = 1;
pub(crate) const BYTES: u64 = 2;
pub(crate) const FIXED32: u64 = 5;

/// Where encoded bytes go: the request being written, or a count of them. Both passes use the
/// same writers. The counting pass builds no JSON and no OTLP section buffers.
pub(crate) trait Out {
    fn put(&mut self, bytes: &[u8]);
}

impl Out for Vec<u8> {
    fn put(&mut self, bytes: &[u8]) {
        self.extend_from_slice(bytes);
    }
}

/// Counts the bytes it is given and keeps none.
pub(crate) struct Count(pub(crate) usize);

impl Out for Count {
    fn put(&mut self, bytes: &[u8]) {
        self.0 = self.0.saturating_add(bytes.len());
    }
}

/// An unsigned LEB128 varint, as `wire::put_varint` writes it.
pub(crate) fn varint(out: &mut impl Out, mut value: u64) {
    while value >= 0x80 {
        out.put(&[(value as u8 & 0x7f) | 0x80]);
        value >>= 7;
    }
    out.put(&[value as u8]);
}

pub(crate) fn tag(out: &mut impl Out, field: u64, wire_type: u64) {
    varint(out, (field << 3) | wire_type);
}

/// A length-delimited field. Empty strings and bytes are defaults, so they are left out.
pub(crate) fn bytes_field(out: &mut impl Out, field: u64, bytes: &[u8]) {
    if !bytes.is_empty() {
        message_field(out, field, bytes);
    }
}

/// A nested message, written even when empty.
pub(crate) fn message_field(out: &mut impl Out, field: u64, body: &[u8]) {
    tag(out, field, BYTES);
    varint(out, body.len() as u64);
    out.put(body);
}

pub(crate) fn fixed64_field(out: &mut impl Out, field: u64, value: u64) {
    if value != 0 {
        tag(out, field, FIXED64);
        out.put(&value.to_le_bytes());
    }
}

/// The bytes a `message_field` takes for a body of this length.
pub(crate) fn message_len(body: usize) -> usize {
    1usize
        .saturating_add(varint_len(body as u64))
        .saturating_add(body)
}

/// The bytes a `bytes_field` takes for a body of this length.
pub(crate) fn delimited_len(body: usize) -> usize {
    if body == 0 {
        0
    } else {
        message_len(body)
    }
}

/// The bytes of an `AnyValue` holding this value. It is a oneof, so its member is written even
/// when it is a default.
pub(crate) fn any_len(value: Value<'_>) -> usize {
    match value {
        Value::Str(text) => message_len(text.len()),
        Value::Bool(_) => 2,
        Value::Int(number) => 1usize.saturating_add(varint_len(number as u64)),
        Value::Float(_) => 9,
    }
}

pub(crate) fn key_value_len(key: &str, value: Value<'_>) -> usize {
    delimited_len(key.len()).saturating_add(message_len(any_len(value)))
}

/// The bytes [`attribute`] writes.
pub(crate) fn attribute_len(key: &str, value: Value<'_>) -> usize {
    message_len(key_value_len(key, value))
}

/// One `KeyValue`, as a repeated field of its parent. Sizes are computed first, so nothing is
/// buffered.
pub(crate) fn attribute(out: &mut impl Out, field: u64, key: &str, value: Value<'_>) {
    let any_len = any_len(value);
    tag(out, field, BYTES);
    varint(out, key_value_len(key, value) as u64);
    bytes_field(out, 1, key.as_bytes());
    tag(out, 2, BYTES);
    varint(out, any_len as u64);
    any_scalar(out, value);
}

/// The body of an `AnyValue` holding this scalar, every oneof value written even when it is
/// empty, false or zero; [`any_len`] measures it. Both formats' attribute writers use it.
pub(crate) fn any_scalar(out: &mut impl Out, value: Value<'_>) {
    match value {
        Value::Str(text) => {
            tag(out, 1, BYTES);
            varint(out, text.len() as u64);
            out.put(text.as_bytes());
        }
        Value::Bool(flag) => {
            tag(out, 2, VARINT);
            out.put(&[u8::from(flag)]);
        }
        Value::Int(number) => {
            tag(out, 3, VARINT);
            varint(out, number as u64);
        }
        Value::Float(number) => {
            tag(out, 4, FIXED64);
            out.put(&number.to_le_bytes());
        }
    }
}

/// One wire value of a known type.
pub(crate) fn value<'a>(reader: &mut Reader<'a>, value_type: ValueType) -> Decoded<Value<'a>> {
    Ok(match value_type {
        ValueType::Int => Value::Int(reader.zigzag()?),
        ValueType::Float => {
            let number = f64::from_le_bytes(reader.array()?);
            if !number.is_finite() {
                return Err(DecodeError::Malformed("a float is NaN or infinite"));
            }
            Value::Float(number)
        }
        ValueType::Bool => match reader.u8()? {
            0 => Value::Bool(false),
            1 => Value::Bool(true),
            _ => return Err(DecodeError::Malformed("a boolean is not 0 or 1")),
        },
        ValueType::String => Value::Str(reader.string()?),
    })
}

pub(crate) fn state_name(state: u8) -> Decoded<&'static str> {
    use crate::FieldState::{BlockedRead, LimitExceeded, Missing, Null, TypeMismatch};
    [Missing, Null, TypeMismatch, BlockedRead, LimitExceeded]
        .into_iter()
        .find(|known| *known as u8 == state)
        .map(crate::FieldState::as_str)
        .ok_or(DecodeError::Malformed("unknown field state"))
}

/// A definition-table entry, resolved: the definition and the entry's own provenance. The
/// attributes every one of its records ends with are written straight into each record and
/// never kept, so an entry costs nothing beyond its lookup however many entries share a
/// definition or carry long provenance.
struct Slot<'a> {
    definition: Arc<EncodingDefinition>,
    binding: Binding<'a>,
}

/// Read one definition-table entry. `None` when the lookup does not know its encoding ID, which
/// is recorded in `missing`; the entry is still read to its end, so a malformed table is
/// reported as malformed.
fn slot<'a>(
    reader: &mut Reader<'a>,
    lookup: &impl Fn(&[u8; 32]) -> Option<Arc<EncodingDefinition>>,
    missing: &mut Vec<[u8; 32]>,
) -> Decoded<Option<Slot<'a>>> {
    let encoding_id: [u8; 32] = reader.array()?;
    let observation_id = reader.string()?;
    let overlay_id = match reader.u8()? {
        0 => None,
        1 => Some(reader.string()?),
        _ => return Err(DecodeError::Malformed("unknown owner kind")),
    };
    let publication_revision = reader.varint()?;
    let code_present = reader.u8()?;
    if code_present > 7 {
        return Err(DecodeError::Malformed("unknown code flags"));
    }
    let function_name = if code_present & 1 == 0 {
        None
    } else {
        Some(reader.string()?)
    };
    let file_path = if code_present & 2 == 0 {
        None
    } else {
        Some(reader.string()?)
    };
    let line_number = if code_present & 4 == 0 {
        None
    } else {
        let line = reader.varint()?;
        if i64::try_from(line).is_err() {
            return Err(DecodeError::Malformed(
                "a line number is over the signed 64-bit range",
            ));
        }
        Some(line)
    };
    let Some(definition) = lookup(&encoding_id) else {
        if !missing.contains(&encoding_id) {
            missing.push(encoding_id);
        }
        return Ok(None);
    };
    let binding = Binding {
        observation_id,
        overlay_id,
        publication_revision,
        code_function_name: function_name,
        code_file_path: file_path,
        code_line_number: line_number,
    };
    Ok(Some(Slot {
        definition,
        binding,
    }))
}

/// The attributes every record of one definition-table entry ends with, encoded: static
/// attributes, `code.*`, `struct.capture.metadata_version` and `struct.capture.refs`. The
/// provenance comes from the entry, so two entries sharing an encoding ID keep their own.
pub(crate) fn tail_len(definition: &EncodingDefinition, binding: &Binding<'_>) -> usize {
    let mut tail = Count(0);
    write_tail(&mut tail, definition, binding);
    tail.0
}

/// JSON text written straight into encoded output.
pub(crate) struct Json<'o, O>(pub(crate) &'o mut O);

impl<O: Out> Text for Json<'_, O> {
    fn text(&mut self, text: &str) {
        self.0.put(text.as_bytes());
    }
}

/// A string attribute whose value is `len` bytes of JSON that `write` produces. The value is
/// measured by the caller and written straight into `out`, so it is never built anywhere else.
pub(crate) fn json_attribute<O: Out>(
    out: &mut O,
    key: &str,
    len: usize,
    write: impl FnOnce(&mut Json<'_, O>),
) {
    json_attribute_at(out, LOG_ATTRIBUTES, key, len, write);
}

/// [`json_attribute`] as repeated field `field` of its parent: a span's attributes are field 9.
pub(crate) fn json_attribute_at<O: Out>(
    out: &mut O,
    field: u64,
    key: &str,
    len: usize,
    write: impl FnOnce(&mut Json<'_, O>),
) {
    let any_len = message_len(len);
    tag(out, field, BYTES);
    varint(
        out,
        delimited_len(key.len()).saturating_add(message_len(any_len)) as u64,
    );
    bytes_field(out, 1, key.as_bytes());
    tag(out, 2, BYTES);
    varint(out, any_len as u64);
    tag(out, 1, BYTES);
    varint(out, len as u64);
    write(&mut Json(out));
}

/// `struct.capture.refs`: the same JSON today's path writes, one ref, keys in this order, no
/// whitespace.
pub(crate) fn write_refs(
    out: &mut impl Text,
    definition: &EncodingDefinition,
    binding: &Binding<'_>,
) {
    out.text("[{\"definition_id\":");
    write_string(definition.definition_id(), out);
    out.text(",\"observation_id\":");
    write_string(binding.observation_id, out);
    out.text(",\"output_id\":");
    write_string(definition.output_id(), out);
    match binding.overlay_id {
        None => out.text(",\"owner\":{\"kind\":\"baseline\"}"),
        Some(overlay_id) => {
            out.text(",\"owner\":{\"kind\":\"overlay\",\"overlay_id\":");
            write_string(overlay_id, out);
            out.text("}");
        }
    }
    out.text(",\"publication_revision\":");
    // At most twenty digits.
    out.text(&binding.publication_revision.to_string());
    out.text("}]");
}

/// The attributes [`tail_len`] measures, appended to `tail`.
pub(crate) fn write_tail(
    tail: &mut impl Out,
    definition: &EncodingDefinition,
    binding: &Binding<'_>,
) {
    for (name, value) in definition.static_attributes() {
        attribute(tail, LOG_ATTRIBUTES, name, value);
    }
    for (name, text) in [
        ("code.function.name", binding.code_function_name),
        ("code.file.path", binding.code_file_path),
    ] {
        if let Some(text) = text {
            attribute(tail, LOG_ATTRIBUTES, name, Value::Str(text));
        }
    }
    // Both sides refuse a line number over the signed range before this is reached.
    if let Some(line) = binding
        .code_line_number
        .and_then(|line| i64::try_from(line).ok())
    {
        attribute(tail, LOG_ATTRIBUTES, "code.line.number", Value::Int(line));
    }
    attribute(
        tail,
        LOG_ATTRIBUTES,
        "struct.capture.metadata_version",
        Value::Int(1),
    );
    // The refs JSON can be many times its IDs (a control character is six bytes of JSON), so
    // it is measured and then written in place rather than built.
    let mut refs = TextLen(0);
    write_refs(&mut refs, definition, binding);
    json_attribute(tail, "struct.capture.refs", refs.0, |out| {
        write_refs(out, definition, binding);
    });
}

/// `struct.capture.field_states` as today's path writes it: attribute name to the reason it
/// has no value, sorted by name, no whitespace. `states` must be sorted.
pub(crate) fn write_field_states(out: &mut impl Text, states: &[(&str, &str)]) {
    out.text("{");
    for (position, (name, state)) in states.iter().enumerate() {
        if position > 0 {
            out.text(",");
        }
        write_string(name, out);
        out.text(":");
        write_string(state, out);
    }
    out.text("}");
}

/// Sort `states` and return the length of their JSON, or refuse a record whose field states
/// are over the limit, before any of that JSON exists.
pub(crate) fn field_states_len(states: &mut [(&str, &str)]) -> Option<usize> {
    states.sort_unstable();
    let mut json = TextLen(0);
    write_field_states(&mut json, states);
    (json.0 <= MAX_FIELD_STATES_BYTES).then_some(json.0)
}

/// The bytes [`json_attribute`] writes for `struct.capture.field_states` of this length.
pub(crate) fn field_states_attribute_len(len: usize) -> usize {
    message_len(delimited_len(FIELD_STATES.len()).saturating_add(message_len(message_len(len))))
}

pub(crate) const FIELD_STATES: &str = "struct.capture.field_states";

// The sizes below are what `decode_to_otlp` writes, so the encoder can say how large a batch
// will be once decoded. `tests/codec/common.rs::round_trip` checks both sizes on every batch.

/// The bytes of a log record that depend only on its definition-table entry.
pub(crate) fn record_fixed_len(definition: &EncodingDefinition, tail_len: usize) -> usize {
    [
        2, // severity number
        delimited_len(definition.severity().text().len()),
        tail_len,
        attribute_len(
            "log.record.uid",
            Value::Str("00000000000000000000000000000000"),
        ),
        delimited_len(definition.event_name().len()),
    ]
    .into_iter()
    .fold(0, usize::saturating_add)
}

/// The bytes of a log record's two times and trace context.
pub(crate) fn record_context_len(time: u64, trace: Option<&TraceContext>) -> usize {
    let times = if time == 0 { 0 } else { 18 };
    let context = trace.map_or(0, |trace| {
        let flags = if trace.flags == 0 { 0 } else { 5 };
        let span = if trace.span_id == [0; 8] { 0 } else { 10 };
        18usize.saturating_add(flags).saturating_add(span)
    });
    usize::saturating_add(times, context)
}

/// The bytes one record adds to the request, given its body's length.
pub(crate) fn record_len(body: usize) -> usize {
    message_len(body)
}

/// The whole request's length, from its resource attributes, its records and its schema URL.
pub(crate) fn request_len(resource: usize, records: usize, schema_url: usize) -> usize {
    let scope_logs = message_len(delimited_len(SCOPE_NAME.len())).saturating_add(records);
    message_len(
        message_len(resource)
            .saturating_add(message_len(scope_logs))
            .saturating_add(delimited_len(schema_url)),
    )
}

/// Read the batch's resource attributes and append them, encoded, to `out`.
fn resource_attributes(reader: &mut Reader<'_>, out: &mut impl Out) -> Decoded<()> {
    for _ in 0..reader.count()? {
        let name = reader.string()?;
        let value_type = match reader.u8()? {
            0 => ValueType::Int,
            1 => ValueType::Float,
            2 => ValueType::Bool,
            3 => ValueType::String,
            _ => return Err(DecodeError::Malformed("unknown type tag")),
        };
        attribute(out, RESOURCE_ATTRIBUTES, name, value(reader, value_type)?);
    }
    Ok(())
}

/// What every record of a batch is written from, and the scratch its records share.
struct Records<'s, 'a> {
    traces: &'a [[u8; 16]],
    seed: [u8; 16],
    base_time_ns: u64,
    /// The fields of the record being written that have no value: at most 128 borrowed pairs.
    states: Vec<(&'s str, &'static str)>,
}

impl<'s> Records<'s, '_> {
    /// Read the record at `index` (after its slot number) and append its `LogRecord` body to
    /// `out`. Both passes call this, so what the first measures is what the second writes.
    fn write(
        &mut self,
        reader: &mut Reader<'_>,
        slot: &'s Slot<'_>,
        index: usize,
        out: &mut impl Out,
    ) -> Decoded<()> {
        let time = self
            .base_time_ns
            .checked_add_signed(reader.zigzag()?)
            .ok_or(DecodeError::Malformed("a record's time is out of range"))?;
        let trace = match reader.count()? {
            0 => None,
            trace_ref => {
                let trace_id = self
                    .traces
                    .get(trace_ref.saturating_sub(1))
                    .ok_or(DecodeError::Malformed("trace index out of range"))?;
                Some((trace_id, reader.array::<8>()?, reader.u8()?))
            }
        };
        self.states.clear();
        fixed64_field(out, LOG_TIME, time);
        tag(out, LOG_SEVERITY_NUMBER, VARINT);
        out.put(&[slot.definition.severity().number()]);
        bytes_field(
            out,
            LOG_SEVERITY_TEXT,
            slot.definition.severity().text().as_bytes(),
        );
        for (name, value_type) in slot.definition.fields() {
            match reader.u8()? {
                0 => attribute(out, LOG_ATTRIBUTES, name, value(reader, *value_type)?),
                state => self.states.push((name, state_name(state)?)),
            }
        }
        write_tail(out, &slot.definition, &slot.binding);
        if !self.states.is_empty() {
            // The encoder refuses a record over the limit; emitting it would differ from
            // today's path. The JSON is measured first, so one that is refused is never built.
            let len = field_states_len(&mut self.states)
                .ok_or(DecodeError::LimitExceeded(Limit::FieldStates))?;
            let states = &self.states;
            json_attribute(out, FIELD_STATES, len, |out| {
                write_field_states(out, states);
            });
        }
        let uid = hex(&event_id(&self.seed, index as u64));
        attribute(out, LOG_ATTRIBUTES, "log.record.uid", Value::Str(&uid));
        if let Some((trace_id, span_id, flags)) = trace {
            if flags != 0 {
                tag(out, LOG_FLAGS, FIXED32);
                out.put(&u32::from(flags).to_le_bytes());
            }
            bytes_field(out, LOG_TRACE_ID, trace_id);
            if span_id != [0; 8] {
                bytes_field(out, LOG_SPAN_ID, &span_id);
            }
        }
        fixed64_field(out, LOG_OBSERVED_TIME, time);
        bytes_field(out, LOG_EVENT_NAME, slot.definition.event_name().as_bytes());
        Ok(())
    }
}

/// Decode a compact batch into OTLP logs.
///
/// `max_otlp_bytes` bounds the rebuilt request: a batch that would expand past it is refused
/// with [`Limit::OtlpBytes`] and nothing is produced. [`crate::MAX_OTLP_BYTES`] is ingest's own
/// cap on a decompressed OTLP body.
///
/// The caller must restrict `lookup` to definitions the authenticated sender is authorized to
/// use. An encoding ID identifies a definition but does not grant access to it. Every
/// definition-table entry is looked up, used or not; if any is unknown the result is
/// [`DecodeError::UnknownDefinitions`] and no record is decoded against anything else.
///
/// Never panics. The request it returns is allocated once, at its exact size (at most
/// `max_otlp_bytes`), only after the whole batch has been checked and measured. Beyond it the
/// decoder holds bounded slot metadata (at most 256 entries that borrow from the batch) and one
/// length per record (at most 4,096): no retained encoded records, no per-entry attribute
/// buffers, no separately encoded resource section, no JSON built outside the request and no
/// second copy of the request. A record's refs and field states are measured and then written
/// in place, so a record refused for its field states costs nothing more than an accepted one.
/// `tests/memory.rs` pins that, with every allocation listed.
pub fn decode_to_otlp(
    batch: &[u8],
    max_otlp_bytes: usize,
    lookup: impl Fn(&[u8; 32]) -> Option<Arc<EncodingDefinition>>,
) -> Decoded<DecodedBatch> {
    if batch.len() > MAX_BATCH_BYTES {
        return Err(DecodeError::LimitExceeded(Limit::BatchBytes));
    }
    let mut reader = Reader::new(batch);
    if reader.array::<4>().ok().as_ref() != Some(MAGIC) {
        return Err(DecodeError::Malformed("not a SOC1 batch"));
    }
    let stream_id: [u8; 16] = reader.array()?;
    let sequence = reader.varint()?;
    let seed: [u8; 16] = reader.array()?;
    let base_time_ns = u64::from_le_bytes(reader.array()?);

    // The resource attributes are measured here and written later, straight into the request:
    // a one-byte integer on the wire is up to ten bytes of protobuf, so encoding them into a
    // buffer of their own would hold several times the batch beside the request.
    let resource_start = reader;
    let mut resource = Count(0);
    resource_attributes(&mut reader, &mut resource)?;
    let resource_len = resource.0;
    let schema_url = reader.string()?;

    let definition_count = reader.count()?;
    if definition_count > MAX_DEFINITIONS {
        return Err(DecodeError::LimitExceeded(Limit::Definitions));
    }
    let mut slots = Vec::new();
    let mut missing = Vec::new();
    for _ in 0..definition_count {
        slots.extend(slot(&mut reader, &lookup, &mut missing)?);
    }
    if !missing.is_empty() {
        return Err(DecodeError::UnknownDefinitions(missing));
    }

    let trace_count = reader.count()?;
    if trace_count > MAX_TRACES {
        return Err(DecodeError::LimitExceeded(Limit::Traces));
    }
    let (traces, _) = reader
        .take(trace_count.saturating_mul(16))?
        .as_chunks::<16>();
    if traces.contains(&[0; 16]) {
        return Err(DecodeError::Malformed("a trace ID is all zero"));
    }

    let record_count = reader.count()?;
    if record_count > MAX_RECORDS {
        return Err(DecodeError::LimitExceeded(Limit::Records));
    }
    if record_count == 0 {
        return Err(DecodeError::Malformed("a batch needs at least one record"));
    }
    // The request is built in two passes, so that it is written once into a buffer of exactly
    // its size. The first pass checks everything and measures it with the code that writes it,
    // into a counter, so it allocates nothing that grows with the batch except one length per
    // record; a batch that will be refused is refused before the request is allocated.
    let scope_len = delimited_len(SCOPE_NAME.len());
    let mut records = Records {
        traces,
        seed,
        base_time_ns,
        states: Vec::new(),
    };
    let records_start = reader;
    let mut scope_logs_len = message_len(scope_len);
    let mut record_lens = Vec::new();
    let mut seen = Vec::new();
    seen.resize(slots.len(), false);
    for index in 0..record_count {
        let position = usize::try_from(reader.varint()?).unwrap_or(usize::MAX);
        let (slot, seen) = slots
            .get(position)
            .zip(seen.get_mut(position))
            .ok_or(DecodeError::Malformed("slot out of range"))?;
        if !*seen {
            // The definition's static attributes are the large part of a record, and their
            // size is known before the record is read: a record the output cannot hold is
            // refused here, as it always has been.
            let statics = slot
                .definition
                .static_attributes()
                .map(|(name, value)| attribute_len(name, value))
                .fold(0, usize::saturating_add);
            if scope_logs_len.saturating_add(statics) > max_otlp_bytes {
                return Err(DecodeError::LimitExceeded(Limit::OtlpBytes));
            }
            *seen = true;
        }
        let mut record = Count(0);
        records.write(&mut reader, slot, index, &mut record)?;
        record_lens.push(record.0);
        scope_logs_len = scope_logs_len.saturating_add(message_len(record.0));
        // Stop as soon as the records alone are over; the exact check follows the loop.
        if scope_logs_len > max_otlp_bytes {
            return Err(DecodeError::LimitExceeded(Limit::OtlpBytes));
        }
    }
    if !reader.is_empty() {
        return Err(DecodeError::Malformed("trailing bytes"));
    }

    // ExportLogsServiceRequest { resource_logs: [ResourceLogs { resource, scope_logs, schema_url }] }
    let resource_logs_len = message_len(resource_len)
        .saturating_add(message_len(scope_logs_len))
        .saturating_add(delimited_len(schema_url.len()));
    let otlp_len = message_len(resource_logs_len);
    if otlp_len > max_otlp_bytes {
        return Err(DecodeError::LimitExceeded(Limit::OtlpBytes));
    }

    // Second pass: the same bytes again, each section written straight into the request.
    const RESIZED: DecodeError = DecodeError::Malformed("a section changed size between passes");
    let mut otlp = Vec::with_capacity(otlp_len);
    tag(&mut otlp, 1, BYTES);
    varint(&mut otlp, resource_logs_len as u64);
    tag(&mut otlp, 1, BYTES);
    varint(&mut otlp, resource_len as u64);
    let end = otlp.len().saturating_add(resource_len);
    resource_attributes(&mut { resource_start }, &mut otlp)?;
    if otlp.len() != end {
        return Err(RESIZED);
    }
    tag(&mut otlp, 2, BYTES);
    varint(&mut otlp, scope_logs_len as u64);
    tag(&mut otlp, 1, BYTES);
    varint(&mut otlp, scope_len as u64);
    bytes_field(&mut otlp, 1, SCOPE_NAME.as_bytes());
    let mut reader = records_start;
    for (index, record_len) in record_lens.into_iter().enumerate() {
        let position = usize::try_from(reader.varint()?).unwrap_or(usize::MAX);
        let slot = slots
            .get(position)
            .ok_or(DecodeError::Malformed("slot out of range"))?;
        tag(&mut otlp, 2, BYTES);
        varint(&mut otlp, record_len as u64);
        let end = otlp.len().saturating_add(record_len);
        records.write(&mut reader, slot, index, &mut otlp)?;
        if otlp.len() != end {
            return Err(RESIZED);
        }
    }
    bytes_field(&mut otlp, 3, schema_url.as_bytes());
    // Both passes run the same code over the same bytes, so these cannot differ; if they ever
    // did, the request would be wrong, and a wrong request must not be returned.
    if otlp.len() != otlp_len {
        return Err(RESIZED);
    }
    Ok(DecodedBatch {
        otlp,
        record_count,
        stream_id,
        sequence,
    })
}
