//! Rebuilds checked format 2 spans into OTLP traces requests, each within a byte cap.
//!
//! The logs contract again: each request is measured with the code that writes it before it is
//! allocated, the cuts depend only on the inputs (a replay writes the same bytes), and a span
//! whose rebuilt size alone is over the cap is left out and reported.
//!
//! A span is the sum of its contributions, resolved as part 2 and the native spans addendum
//! decide, so the rows match what today's Python path writes:
//!
//! - **Name**: the last contribution whose encoding sets one (a literal, or a captured non-empty
//!   string in `struct.span.name`). The creator's always does.
//! - **Kind**: the creator's encoding (contribution 0).
//! - **Attributes**: every contribution's captured values and statics, the last write per name
//!   winning, in the order names were first set.
//! - **`code.*`**: key by key, from the last contribution whose binding has that key.
//! - **`struct.capture.refs`**: one per contributing output, deduplicated by (Observation,
//!   definition, output, owner), each with its completion; the creator's moved last, carrying the
//!   span's completion.
//! - **`struct.capture.field_states`**: a name with no value in any contribution keeps the last
//!   state it was given; a name whose winning value was cut is `truncated`. As today, the map is
//!   written per contribution once one carries a state (`{}` when later values cleared them), and
//!   a map past 128 states or 16 KiB is not written, so the last one within them stands.
//! - **`struct.capture.metadata_version`**, **`completion`**, **`completion_reason`**: as today.
//! - Status, links, IDs, times, flags and trace state: the record.

use std::collections::HashMap;
use std::ops::Range;

use super::logs::{attribute_view, header_digest, write_scope, HeaderLens};
use super::parse::{Entry, Header};
use super::record::{check_span, DecodedSpan};
use super::{Completion, RecordKind};
use crate::decode::{
    attribute, bytes_field, field_states_len, fixed64_field, json_attribute_at, message_len, tag,
    varint, write_field_states, Count, Out, BYTES, FIXED32, RESOURCE_ATTRIBUTES, VARINT,
};
use crate::json::{write_string, Text, TextLen};
use crate::{Binding, DecodeError, FieldValue, SpanDefinition, SpanName, Value, SPAN_NAME_FIELD};

/// One span to rebuild, with each contribution's entry and that entry's stored definition, in
/// contribution order, which [`super::check_span_signature`] and [`super::check_span`] have
/// accepted.
#[derive(Clone, Copy, Debug)]
pub struct TraceInput<'r, 'a> {
    pub span: &'r DecodedSpan<'a>,
    pub contributions: &'r [(&'r Entry<'a>, &'r SpanDefinition)],
}

/// Where each request starts and ends, and which spans are over the cap alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TracesPlan {
    /// Each input's framed `Span` length, or `None` when it alone is over the cap.
    lens: Vec<Option<usize>>,
    requests: Vec<(Range<usize>, usize)>,
    header_lens: HeaderLens,
    header_digest: [u8; 32],
}

impl TracesPlan {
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

    /// The inputs whose rebuilt span alone is over the cap, as indices into the inputs.
    pub fn too_large(&self) -> impl Iterator<Item = usize> + '_ {
        self.lens
            .iter()
            .enumerate()
            .filter(|(_, len)| len.is_none())
            .map(|(input, _)| input)
    }
}

/// An input whose contributions are not its entries' definitions, or are not a creator and then
/// updates, or whose values are not one per field, would be written wrong: refuse it.
fn check_input(input: &TraceInput<'_, '_>) -> Result<(), DecodeError> {
    const WRONG: DecodeError =
        DecodeError::Malformed("an input's span, entries and definitions do not match");
    if input.contributions.len() != input.span.contributions.len() {
        return Err(WRONG);
    }
    let definitions: Vec<&SpanDefinition> = input
        .contributions
        .iter()
        .map(|(_, definition)| *definition)
        .collect();
    let matched = input
        .contributions
        .iter()
        .zip(&input.span.contributions)
        .all(|((entry, definition), contribution)| {
            entry.encoding_id == definition.encoding_id()
                && entry.kind == RecordKind::Span
                && contribution.fields.len() == definition.fields().len()
        });
    if !matched || check_span(input.span, &definitions).is_err() {
        return Err(WRONG);
    }
    Ok(())
}

/// `complete`, or `incomplete` with why, as today's refs and `struct.capture.completion` say.
fn completion(completion: Completion) -> (&'static str, Option<&'static str>) {
    match completion {
        Completion::Ended => ("complete", None),
        other => ("incomplete", Some(other.as_str())),
    }
}

/// One `struct.capture.refs` entry.
#[derive(Clone, Copy)]
struct Ref<'r> {
    completion: (&'static str, Option<&'static str>),
    definition: &'r SpanDefinition,
    binding: &'r Binding<'r>,
}

impl Ref<'_> {
    /// The identity today's path deduplicates refs by.
    fn same(&self, other: &Ref<'_>) -> bool {
        self.binding.observation_id == other.binding.observation_id
            && self.definition.definition_id() == other.definition.definition_id()
            && self.definition.output_id() == other.definition.output_id()
            && self.binding.overlay_id == other.binding.overlay_id
    }
}

/// `struct.capture.refs`: today's JSON, keys sorted, no whitespace.
fn write_refs(out: &mut impl Text, refs: &[Ref<'_>]) {
    out.text("[");
    for (index, reference) in refs.iter().enumerate() {
        out.text(if index == 0 { "{" } else { ",{" });
        out.text("\"completion\":");
        write_string(reference.completion.0, out);
        if let Some(reason) = reference.completion.1 {
            out.text(",\"completion_reason\":");
            write_string(reason, out);
        }
        out.text(",\"definition_id\":");
        write_string(reference.definition.definition_id(), out);
        out.text(",\"observation_id\":");
        write_string(reference.binding.observation_id, out);
        out.text(",\"output_id\":");
        write_string(reference.definition.output_id(), out);
        match reference.binding.overlay_id {
            None => out.text(",\"owner\":{\"kind\":\"baseline\"}"),
            Some(overlay_id) => {
                out.text(",\"owner\":{\"kind\":\"overlay\",\"overlay_id\":");
                write_string(overlay_id, out);
                out.text("}");
            }
        }
        out.text(",\"publication_revision\":");
        out.text(&reference.binding.publication_revision.to_string());
        out.text("}");
    }
    out.text("]");
}

/// A span's contributions, resolved into what its OTLP span carries.
struct Resolved<'r> {
    name: &'r str,
    /// Attribute name, value, and whether the value is a cut string's kept start.
    attributes: Vec<(&'r str, Value<'r>, bool)>,
    states: Vec<(&'r str, &'static str)>,
    /// Whether `struct.capture.field_states` was written: `states` is then the last map written,
    /// `{}` once every state is cleared.
    states_written: bool,
    code_function_name: Option<&'r str>,
    code_file_path: Option<&'r str>,
    code_line_number: Option<i64>,
    refs: Vec<Ref<'r>>,
}

/// Attribute values in the order their names were first set, the last write winning.
#[derive(Default)]
struct Values<'r> {
    attributes: Vec<(&'r str, Value<'r>, bool)>,
    index: HashMap<&'r str, usize>,
}

impl<'r> Values<'r> {
    fn set(&mut self, name: &'r str, value: Value<'r>, cut: bool) {
        match self.index.get(name).copied() {
            Some(position) => {
                if let Some(slot) = self.attributes.get_mut(position) {
                    *slot = (name, value, cut);
                }
            }
            None => {
                self.index.insert(name, self.attributes.len());
                self.attributes.push((name, value, cut));
            }
        }
    }

    fn has(&self, name: &str) -> bool {
        self.index.contains_key(name)
    }

    /// Whether `name`'s winning value is a cut string's kept start.
    fn is_cut(&self, name: &str) -> bool {
        self.index
            .get(name)
            .and_then(|position| self.attributes.get(*position))
            .is_some_and(|(_, _, cut)| *cut)
    }
}

/// The most field states today's path writes on a span (`outputs.py::_bounded_metadata`); the
/// other bound is the codec's `MAX_FIELD_STATES_BYTES`, the same 16 KiB.
const MAX_SPAN_FIELD_STATES: usize = 128;

/// One field-state write as `outputs.py::_span_ref` makes it: `own` merged into the last map
/// written, the names that now have a value dropped (a cut winning value is `truncated`), and the
/// map kept only within the bounds; past them the last map written stands.
fn write_states<'r>(
    written: &mut Option<Vec<(&'r str, &'static str)>>,
    own: &[(&'r str, &'static str)],
    values: &Values<'r>,
) {
    let mut map = written.clone().unwrap_or_default();
    for (name, state) in own {
        match map.iter_mut().find(|(earlier, _)| earlier == name) {
            Some(slot) => slot.1 = state,
            None => map.push((name, state)),
        }
    }
    // A name some write gave a value keeps it: an absence never deletes it, and a value clears
    // its earlier state.
    map.retain(|(name, _)| !values.has(name) || values.is_cut(name));
    for slot in &mut map {
        if values.is_cut(slot.0) {
            slot.1 = crate::TRUNCATED;
        }
    }
    if map.len() <= MAX_SPAN_FIELD_STATES && field_states_len(&mut map).is_some() {
        *written = Some(map);
    }
}

fn resolve<'r>(input: &TraceInput<'r, '_>) -> Resolved<'r> {
    let span = input.span;
    let mut resolved = Resolved {
        name: "",
        attributes: Vec::new(),
        states: Vec::new(),
        states_written: false,
        code_function_name: None,
        code_file_path: None,
        code_line_number: None,
        refs: Vec::new(),
    };
    let mut values = Values::default();
    // The field states as last written, as today's `outputs.py::_span_ref` writes them: once a
    // contribution carries a state, each contribution merges its own into the last written map,
    // drops the names that now have a value, and writes it only within the bounds; a map past
    // them is not written, and the last one stands.
    let mut written: Option<Vec<(&'r str, &'static str)>> = None;
    for ((entry, definition), contribution) in input.contributions.iter().zip(&span.contributions) {
        let mut own: Vec<(&'r str, &'static str)> = Vec::new();
        for ((name, _), field) in definition.fields().iter().zip(&contribution.fields) {
            let name = name.as_str();
            if name == SPAN_NAME_FIELD {
                if let FieldValue::Value(Value::Str(text)) | FieldValue::Truncated(text) = field {
                    if !text.is_empty() {
                        resolved.name = text;
                    }
                }
                continue;
            }
            match field {
                FieldValue::Value(value) => values.set(name, *value, false),
                FieldValue::Truncated(start) => {
                    values.set(name, Value::Str(start), true);
                    own.push((name, crate::TRUNCATED));
                }
                FieldValue::Unusable(state) => own.push((name, state.as_str())),
            }
        }
        for (name, value) in definition.static_attributes() {
            values.set(name, value, false);
        }
        if !own.is_empty() || written.is_some() {
            write_states(&mut written, &own, &values);
        }
        if let SpanName::Literal(name) = definition.span_name() {
            resolved.name = name;
        }
        let binding = &entry.binding;
        resolved.code_function_name = binding.code_function_name.or(resolved.code_function_name);
        resolved.code_file_path = binding.code_file_path.or(resolved.code_file_path);
        if let Some(line) = binding
            .code_line_number
            .and_then(|line| i64::try_from(line).ok())
        {
            resolved.code_line_number = Some(line);
        }
    }
    // Each update's ref, deduplicated as today's path does (a repeat replaces the earlier one and
    // goes last), then the creator's, carrying the span's completion.
    let push = |refs: &mut Vec<Ref<'r>>, reference: Ref<'r>| {
        refs.retain(|earlier| !earlier.same(&reference));
        refs.push(reference);
    };
    for ((entry, definition), contribution) in
        input.contributions.iter().zip(&span.contributions).skip(1)
    {
        push(
            &mut resolved.refs,
            Ref {
                completion: completion(contribution.completion),
                definition,
                binding: &entry.binding,
            },
        );
    }
    if let Some((entry, definition)) = input.contributions.first() {
        push(
            &mut resolved.refs,
            Ref {
                completion: completion(span.completion),
                definition,
                binding: &entry.binding,
            },
        );
    }
    // The span's end writes once more with no states of its own (`_end` → `_span_ref(.., {})`),
    // so names valued since the last map written was accepted are cleared from it.
    if written.is_some() {
        write_states(&mut written, &[], &values);
    }
    resolved.attributes = values.attributes;
    resolved.states_written = written.is_some();
    resolved.states = written.unwrap_or_default();
    resolved
}

const SPAN_TRACE_ID: u64 = 1;
const SPAN_ID: u64 = 2;
const SPAN_TRACE_STATE: u64 = 3;
const SPAN_PARENT_SPAN_ID: u64 = 4;
const SPAN_NAME: u64 = 5;
const SPAN_KIND: u64 = 6;
const SPAN_START: u64 = 7;
const SPAN_END: u64 = 8;
const SPAN_ATTRIBUTES: u64 = 9;
const SPAN_LINKS: u64 = 13;
const SPAN_STATUS: u64 = 15;
const SPAN_FLAGS: u64 = 16;
const LINK_TRACE_ID: u64 = 1;
const LINK_SPAN_ID: u64 = 2;
const LINK_TRACE_STATE: u64 = 3;
const LINK_ATTRIBUTES: u64 = 4;
const LINK_FLAGS: u64 = 6;
const STATUS_MESSAGE: u64 = 2;
const STATUS_CODE: u64 = 3;

fn fixed32_field(out: &mut impl Out, field: u64, value: u32) {
    if value != 0 {
        tag(out, field, FIXED32);
        out.put(&value.to_le_bytes());
    }
}

fn write_link(out: &mut impl Out, link: &super::record::DecodedLink<'_>) {
    bytes_field(out, LINK_TRACE_ID, &link.trace_id);
    bytes_field(out, LINK_SPAN_ID, &link.span_id);
    bytes_field(out, LINK_TRACE_STATE, link.trace_state.as_bytes());
    for (key, view) in link.attributes.iter() {
        attribute_view(out, LINK_ATTRIBUTES, key, view);
    }
    fixed32_field(out, LINK_FLAGS, link.flags);
}

fn link_len(link: &super::record::DecodedLink<'_>) -> usize {
    let mut count = Count(0);
    write_link(&mut count, link);
    count.0
}

fn write_status(out: &mut impl Out, span: &DecodedSpan<'_>) {
    bytes_field(out, STATUS_MESSAGE, span.status_message.as_bytes());
    if span.status_code as u8 != 0 {
        tag(out, STATUS_CODE, VARINT);
        varint(out, span.status_code as u64);
    }
}

fn status_len(span: &DecodedSpan<'_>) -> usize {
    let mut count = Count(0);
    write_status(&mut count, span);
    count.0
}

/// One `Span` body.
fn write_span(out: &mut impl Out, input: &TraceInput<'_, '_>, resolved: &Resolved<'_>) {
    let span = input.span;
    bytes_field(out, SPAN_TRACE_ID, &span.trace_id);
    bytes_field(out, SPAN_ID, &span.span_id);
    bytes_field(out, SPAN_TRACE_STATE, span.trace_state.as_bytes());
    if let Some(parent) = span.parent_span_id {
        bytes_field(out, SPAN_PARENT_SPAN_ID, &parent);
    }
    bytes_field(out, SPAN_NAME, resolved.name.as_bytes());
    let kind = input
        .contributions
        .first()
        .and_then(|(_, definition)| definition.span_kind())
        .map_or(0, |kind| kind as u64);
    if kind != 0 {
        tag(out, SPAN_KIND, VARINT);
        varint(out, kind);
    }
    fixed64_field(out, SPAN_START, span.start_unix_nano);
    fixed64_field(
        out,
        SPAN_END,
        span.start_unix_nano.saturating_add(span.duration_ns),
    );
    for (name, value, _) in &resolved.attributes {
        attribute(out, SPAN_ATTRIBUTES, name, *value);
    }
    for (name, text) in [
        ("code.function.name", resolved.code_function_name),
        ("code.file.path", resolved.code_file_path),
    ] {
        if let Some(text) = text {
            attribute(out, SPAN_ATTRIBUTES, name, Value::Str(text));
        }
    }
    if let Some(line) = resolved.code_line_number {
        attribute(out, SPAN_ATTRIBUTES, "code.line.number", Value::Int(line));
    }
    attribute(
        out,
        SPAN_ATTRIBUTES,
        "struct.capture.metadata_version",
        Value::Int(1),
    );
    let (complete, reason) = completion(span.completion);
    attribute(
        out,
        SPAN_ATTRIBUTES,
        "struct.capture.completion",
        Value::Str(complete),
    );
    if let Some(reason) = reason {
        attribute(
            out,
            SPAN_ATTRIBUTES,
            "struct.capture.completion_reason",
            Value::Str(reason),
        );
    }
    let mut refs = TextLen(0);
    write_refs(&mut refs, &resolved.refs);
    json_attribute_at(out, SPAN_ATTRIBUTES, "struct.capture.refs", refs.0, |out| {
        write_refs(out, &resolved.refs);
    });
    let mut states = resolved.states.clone();
    if let Some(len) = resolved
        .states_written
        .then(|| field_states_len(&mut states))
        .flatten()
    {
        let states = &states;
        json_attribute_at(
            out,
            SPAN_ATTRIBUTES,
            crate::decode::FIELD_STATES,
            len,
            |out| {
                write_field_states(out, states);
            },
        );
    }
    for link in &span.links {
        tag(out, SPAN_LINKS, BYTES);
        varint(out, link_len(link) as u64);
        write_link(out, link);
    }
    // Always present, as today's exporter writes it, even when it is empty.
    tag(out, SPAN_STATUS, BYTES);
    varint(out, status_len(span) as u64);
    write_status(out, span);
    fixed32_field(out, SPAN_FLAGS, span.flags);
}

fn span_len(input: &TraceInput<'_, '_>, resolved: &Resolved<'_>) -> usize {
    let mut count = Count(0);
    write_span(&mut count, input, resolved);
    count.0
}

/// Measure every span and cut requests, in input order, at the first span that would take the
/// current request past `max_bytes`, as [`super::plan_logs`] does. Refuses an input whose
/// contributions are not a creator then updates, under their entries' definitions, with one value
/// or state per field. A batch whose resource and scope alone leave no room for even an empty span
/// is refused whole with [`crate::Limit::OtlpBytes`].
pub fn plan_traces(
    header: &Header<'_>,
    inputs: &[TraceInput<'_, '_>],
    max_bytes: usize,
) -> Result<TracesPlan, DecodeError> {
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
        let framed = message_len(span_len(input, &resolve(input)));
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
    Ok(TracesPlan {
        lens,
        requests,
        header_lens,
        header_digest: header_digest(header),
    })
}

/// Write request `index` of `plan`, allocated once at its exact length: one `ResourceSpans` with
/// the batch's resource and one `ScopeSpans` with its scope. `header` and `inputs` must be the
/// ones the plan was made from.
pub fn write_traces(
    header: &Header<'_>,
    inputs: &[TraceInput<'_, '_>],
    plan: &TracesPlan,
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
        let resolved = resolve(input);
        let len = span_len(input, &resolved);
        if message_len(len) != *framed {
            return Err(CHANGED);
        }
        tag(&mut out, 2, BYTES);
        varint(&mut out, len as u64);
        write_span(&mut out, input, &resolved);
    }
    bytes_field(&mut out, 3, header.scope.schema_url.as_bytes());
    bytes_field(&mut out, 3, header.resource_schema_url.as_bytes());
    if out.len() != total {
        return Err(CHANGED);
    }
    Ok(out)
}
