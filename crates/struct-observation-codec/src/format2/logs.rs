//! Rebuilds checked format 2 events into OTLP logs requests, each within a byte cap.
//!
//! Each request is measured with the code that writes it before it is allocated, so a batch
//! whose rebuilt size is far past its wire size never holds more than one capped request. The
//! cuts depend only on the inputs, so a replay cuts at the same records and writes the same
//! bytes. A record whose rebuilt size alone is over the cap is left out of every request and
//! reported, so the caller can refuse it alone.

use std::ops::Range;

use sha2::{Digest, Sha256};

use super::health;
use super::parse::{AttributeView, Attributes, Entry, Header, ScopeView};
use super::record::DecodedEvent;
use crate::decode::{
    any_len, any_scalar, attribute, bytes_field, delimited_len, event_id, field_states_len,
    fixed64_field, hex, json_attribute, message_len, tag, varint, write_field_states, write_tail,
    Count, Out, BYTES, FIELD_STATES, FIXED32, LOG_ATTRIBUTES, LOG_EVENT_NAME, LOG_FLAGS,
    LOG_OBSERVED_TIME, LOG_SEVERITY_NUMBER, LOG_SEVERITY_TEXT, LOG_SPAN_ID, LOG_TIME, LOG_TRACE_ID,
    RESOURCE_ATTRIBUTES, VARINT,
};
use crate::{DecodeError, EncodingDefinition, FieldValue, Value};

/// The log record attribute naming the Observation span an event fired in, as 16 lowercase hex
/// characters. Written on every event that has one, even when it equals the parent span.
pub const ENCLOSING_SPAN_ID: &str = "struct.capture.enclosing_span_id";

/// One event to rebuild: its original position in the batch (event IDs derive from it), the
/// event, the entry it names and that entry's stored definition, which
/// [`super::check_signature`] has accepted.
#[derive(Clone, Copy, Debug)]
pub struct LogInput<'r, 'a> {
    pub position: usize,
    pub event: &'r DecodedEvent<'a>,
    pub entry: &'r Entry<'a>,
    pub definition: &'r EncodingDefinition,
}

/// Where each request starts and ends, and which inputs are over the cap alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogsPlan {
    /// Each input's encoded `LogRecord` length, or `None` when it alone is over the cap.
    lens: Vec<Option<usize>>,
    /// Each request: the inputs it covers (skipping any that are `None`) and the sum of their
    /// framed record lengths.
    requests: Vec<(Range<usize>, usize)>,
    header_lens: HeaderLens,
    /// SHA-256 of every header field the writer reads, so a plan is never written with
    /// another header of the same shape, nor with a copied header whose fields were changed
    /// (another seed would change every event ID, another stream ID every health record).
    header_digest: [u8; 32],
}

pub(crate) fn header_digest(header: &Header<'_>) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(header.seed);
    digest.update(header.stream_id);
    for (count, bytes) in [header.resource.raw(), header.scope.attributes.raw()] {
        digest.update((count as u64).to_le_bytes());
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    for text in [
        header.resource_schema_url,
        header.scope.name,
        header.scope.version,
        header.scope.schema_url,
    ] {
        digest.update((text.len() as u64).to_le_bytes());
        digest.update(text.as_bytes());
    }
    digest.finalize().into()
}

/// An input whose entry is not its definition's, or whose event does not carry one value or
/// state per field, would lose values without saying so: refuse it.
fn check_input(input: &LogInput<'_, '_>) -> Result<(), DecodeError> {
    if input.entry.encoding_id != input.definition.encoding_id()
        || input.event.fields.len() != input.definition.fields().len()
    {
        return Err(DecodeError::Malformed(
            "an input's event, entry and definition do not match",
        ));
    }
    Ok(())
}

impl LogsPlan {
    /// How many requests the inputs make.
    pub fn request_count(&self) -> usize {
        self.requests.len()
    }

    /// The exact length of request `index`.
    pub fn request_len(&self, index: usize) -> Option<usize> {
        let (_, records) = self.requests.get(index)?;
        Some(self.header_lens.request_len(*records))
    }

    /// The inputs that request `index` carries, as indices into the inputs, in order.
    pub fn request_inputs(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        let range = self
            .requests
            .get(index)
            .map_or(0..0, |(range, _)| range.clone());
        range.filter(|input| matches!(self.lens.get(*input), Some(Some(_))))
    }

    /// The inputs whose rebuilt record alone is over the cap, as indices into the inputs.
    pub fn too_large(&self) -> impl Iterator<Item = usize> + '_ {
        self.lens
            .iter()
            .enumerate()
            .filter(|(_, len)| len.is_none())
            .map(|(input, _)| input)
    }
}

/// The parts of a request that every request of a batch repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HeaderLens {
    pub(crate) resource: usize,
    pub(crate) scope: usize,
    scope_schema_url: usize,
    resource_schema_url: usize,
}

impl HeaderLens {
    pub(crate) fn new(header: &Header<'_>) -> Self {
        Self {
            resource: resource_len(&header.resource),
            scope: scope_view_len(&header.scope),
            scope_schema_url: header.scope.schema_url.len(),
            resource_schema_url: header.resource_schema_url.len(),
        }
    }

    pub(crate) fn scope_logs_len(&self, records: usize) -> usize {
        message_len(self.scope)
            .saturating_add(records)
            .saturating_add(delimited_len(self.scope_schema_url))
    }

    pub(crate) fn resource_logs_len(&self, records: usize) -> usize {
        message_len(self.resource)
            .saturating_add(message_len(self.scope_logs_len(records)))
            .saturating_add(delimited_len(self.resource_schema_url))
    }

    /// `ExportLogsServiceRequest { resource_logs: [ResourceLogs { resource, scope_logs:
    /// [ScopeLogs { scope, log_records, schema_url }], schema_url }] }`.
    pub(crate) fn request_len(&self, records: usize) -> usize {
        message_len(self.resource_logs_len(records))
    }
}

const SCOPE_NAME: u64 = 1;
const SCOPE_VERSION: u64 = 2;
const SCOPE_ATTRIBUTES: u64 = 3;
const ANY_ARRAY: u64 = 5;

/// The body of an `ArrayValue`: each element an `AnyValue`.
fn array_body_len(array: &super::ArrayView<'_>) -> usize {
    array
        .iter()
        .map(|element| message_len(any_len(element)))
        .fold(0, usize::saturating_add)
}

fn any_view_len(view: AttributeView<'_>) -> usize {
    match view {
        AttributeView::Scalar(value) => any_len(value),
        AttributeView::Array(array) => message_len(array_body_len(&array)),
    }
}

fn key_value_view_len(key: &str, view: AttributeView<'_>) -> usize {
    delimited_len(key.len()).saturating_add(message_len(any_view_len(view)))
}

/// One `KeyValue` whose value may be an array, as a repeated field of its parent.
pub(crate) fn attribute_view(out: &mut impl Out, field: u64, key: &str, view: AttributeView<'_>) {
    match view {
        AttributeView::Scalar(value) => attribute(out, field, key, value),
        AttributeView::Array(array) => {
            tag(out, field, BYTES);
            varint(out, key_value_view_len(key, view) as u64);
            bytes_field(out, 1, key.as_bytes());
            let body = array_body_len(&array);
            tag(out, 2, BYTES);
            varint(out, message_len(body) as u64);
            tag(out, ANY_ARRAY, BYTES);
            varint(out, body as u64);
            for element in array.iter() {
                tag(out, 1, BYTES);
                varint(out, any_len(element) as u64);
                any_scalar(out, element);
            }
        }
    }
}

fn attributes_len(field: u64, attributes: &Attributes<'_>) -> usize {
    let mut count = Count(0);
    for (key, view) in attributes.iter() {
        attribute_view(&mut count, field, key, view);
    }
    count.0
}

pub(crate) fn write_scope(out: &mut impl Out, scope: &ScopeView<'_>) {
    bytes_field(out, SCOPE_NAME, scope.name.as_bytes());
    bytes_field(out, SCOPE_VERSION, scope.version.as_bytes());
    for (key, view) in scope.attributes.iter() {
        attribute_view(out, SCOPE_ATTRIBUTES, key, view);
    }
}

/// The body of the rebuilt `InstrumentationScope`.
pub(crate) fn scope_view_len(scope: &ScopeView<'_>) -> usize {
    let mut count = Count(0);
    write_scope(&mut count, scope);
    count.0
}

/// The body of the rebuilt `Resource`.
pub(crate) fn resource_len(resource: &Attributes<'_>) -> usize {
    attributes_len(RESOURCE_ATTRIBUTES, resource)
}

/// One `LogRecord` body. Attributes: captured fields that have a value, the definition's
/// static attributes, `code.*`, `struct.capture.metadata_version`, `struct.capture.refs`,
/// `struct.capture.field_states` (when a field is unusable or truncated and the JSON is within
/// [`crate::MAX_FIELD_STATES_BYTES`]; today's path leaves it out past that),
/// `struct.capture.enclosing_span_id` and `log.record.uid`.
fn write_record(out: &mut impl Out, header: &Header<'_>, input: &LogInput<'_, '_>) {
    let definition = input.definition;
    let event = input.event;
    let severity = health::severity(definition, &event.fields);
    fixed64_field(out, LOG_TIME, event.time_unix_nano);
    tag(out, LOG_SEVERITY_NUMBER, VARINT);
    out.put(&[severity.number()]);
    bytes_field(out, LOG_SEVERITY_TEXT, severity.text().as_bytes());
    let mut states: Vec<(&str, &str)> = Vec::new();
    for ((name, _), field) in definition.fields().iter().zip(&event.fields) {
        match field {
            FieldValue::Value(value) => attribute(out, LOG_ATTRIBUTES, name, *value),
            FieldValue::Unusable(state) => states.push((name, state.as_str())),
            // As today's path writes it: the start that fits, and the field named truncated.
            FieldValue::Truncated(start) => {
                attribute(out, LOG_ATTRIBUTES, name, Value::Str(start));
                states.push((name, crate::TRUNCATED));
            }
        }
    }
    if health::is_builtin(definition) {
        // A built-in record (health or a preview receipt) names no Observation binding or
        // code location: its stream says which SDK start sent it.
        attribute(
            out,
            LOG_ATTRIBUTES,
            health::STREAM_ID,
            Value::Str(&hex(&header.stream_id)),
        );
    } else {
        write_tail(out, definition, &input.entry.binding);
    }
    if let Some(len) = (!states.is_empty())
        .then(|| field_states_len(&mut states))
        .flatten()
    {
        let states = &states;
        json_attribute(out, FIELD_STATES, len, |out| {
            write_field_states(out, states);
        });
    }
    if let Some(span_id) = event.enclosing_span_id {
        attribute(
            out,
            LOG_ATTRIBUTES,
            ENCLOSING_SPAN_ID,
            Value::Str(&hex(&span_id)),
        );
    }
    let uid = hex(&event_id(&header.seed, input.position as u64));
    attribute(out, LOG_ATTRIBUTES, "log.record.uid", Value::Str(&uid));
    if let Some(trace) = event.trace {
        if trace.flags != 0 {
            tag(out, LOG_FLAGS, FIXED32);
            out.put(&u32::from(trace.flags).to_le_bytes());
        }
        bytes_field(out, LOG_TRACE_ID, &trace.trace_id);
        if trace.span_id != [0; 8] {
            bytes_field(out, LOG_SPAN_ID, &trace.span_id);
        }
    }
    fixed64_field(out, LOG_OBSERVED_TIME, event.time_unix_nano);
    bytes_field(out, LOG_EVENT_NAME, definition.event_name().as_bytes());
}

fn record_len(header: &Header<'_>, input: &LogInput<'_, '_>) -> usize {
    let mut count = Count(0);
    write_record(&mut count, header, input);
    count.0
}

/// Measure every input and cut requests, in input order, at the first record that would take
/// the current request past `max_bytes`. Inputs keep their order inside and across requests.
/// Allocates one length per input and one range per request.
///
/// Refuses an input whose entry is not its definition's or whose event's fields are not one
/// per definition field.
///
/// A batch whose resource and scope alone leave no room under `max_bytes` for even an empty
/// record is refused whole with [`crate::Limit::OtlpBytes`]: the fault is the batch's, not any
/// record's. `parse` bounds the resource and scope bodies by [`super::MAX_HEADER_OTLP_BYTES`];
/// the request cap must also cover both schema URLs and the protobuf framing around them.
pub fn plan_logs(
    header: &Header<'_>,
    inputs: &[LogInput<'_, '_>],
    max_bytes: usize,
) -> Result<LogsPlan, DecodeError> {
    let header_lens = HeaderLens::new(header);
    for input in inputs {
        check_input(input)?;
    }
    if header_lens.request_len(message_len(0)) > max_bytes {
        return Err(DecodeError::LimitExceeded(crate::Limit::OtlpBytes));
    }
    let mut lens = Vec::with_capacity(inputs.len());
    let mut requests = Vec::new();
    let mut start = 0usize;
    let mut records = 0usize;
    for (index, input) in inputs.iter().enumerate() {
        let framed = message_len(record_len(header, input));
        if header_lens.request_len(framed) > max_bytes {
            lens.push(None);
            continue;
        }
        if records > 0 && header_lens.request_len(records.saturating_add(framed)) > max_bytes {
            requests.push((start..index, records));
            start = index;
            records = 0;
        }
        records = records.saturating_add(framed);
        lens.push(Some(framed));
    }
    if records > 0 {
        requests.push((start..inputs.len(), records));
    }
    Ok(LogsPlan {
        lens,
        requests,
        header_lens,
        header_digest: header_digest(header),
    })
}

/// Write request `index` of `plan`, allocated once at its exact length. `header` and `inputs`
/// must be the ones the plan was made from.
pub fn write_logs(
    header: &Header<'_>,
    inputs: &[LogInput<'_, '_>],
    plan: &LogsPlan,
    index: usize,
) -> Result<Vec<u8>, DecodeError> {
    const CHANGED: DecodeError =
        DecodeError::Malformed("the inputs are not the ones the plan was made from");
    let Some((_, records)) = plan.requests.get(index) else {
        return Err(DecodeError::Malformed("no such request"));
    };
    let lens = plan.header_lens;
    if header_digest(header) != plan.header_digest || HeaderLens::new(header) != lens {
        return Err(CHANGED);
    }
    let total = lens.request_len(*records);
    let mut out = Vec::with_capacity(total);
    tag(&mut out, 1, BYTES);
    varint(&mut out, lens.resource_logs_len(*records) as u64);
    tag(&mut out, 1, BYTES);
    varint(&mut out, lens.resource as u64);
    for (key, view) in header.resource.iter() {
        attribute_view(&mut out, RESOURCE_ATTRIBUTES, key, view);
    }
    tag(&mut out, 2, BYTES);
    varint(&mut out, lens.scope_logs_len(*records) as u64);
    tag(&mut out, 1, BYTES);
    varint(&mut out, lens.scope as u64);
    write_scope(&mut out, &header.scope);
    for input in plan.request_inputs(index) {
        let (Some(input), Some(Some(framed))) = (inputs.get(input), plan.lens.get(input)) else {
            return Err(CHANGED);
        };
        check_input(input)?;
        let len = record_len(header, input);
        if message_len(len) != *framed {
            return Err(CHANGED);
        }
        tag(&mut out, 2, BYTES);
        varint(&mut out, len as u64);
        write_record(&mut out, header, input);
    }
    bytes_field(&mut out, 3, header.scope.schema_url.as_bytes());
    bytes_field(&mut out, 3, header.resource_schema_url.as_bytes());
    if out.len() != total {
        return Err(CHANGED);
    }
    Ok(out)
}
