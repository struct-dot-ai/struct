//! Span records of a delivered batch read back with the shared codec, for the SDK's tests and the
//! benchmark harness, as `decode_observation_batch` reads events. Until the consumer's traces
//! rebuild ships, this reads the format's own fields, not OTLP. Nothing in the SDK calls it.
//!
//! The codec's work runs with the GIL released and inside `guard::contain`, into owned values;
//! the Python dictionaries are built afterwards.
#![forbid(unsafe_code)]

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use struct_observation_codec::format2::{self, RecordKind};
use struct_observation_codec::{FieldValue, Value};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

enum Field {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
    State(&'static str),
    Truncated(String),
}

impl Field {
    fn of(value: &FieldValue<'_>) -> Self {
        match value {
            FieldValue::Value(Value::Int(v)) => Self::Int(*v),
            FieldValue::Value(Value::Float(v)) => Self::Float(*v),
            FieldValue::Value(Value::Bool(v)) => Self::Bool(*v),
            FieldValue::Value(Value::Str(v)) => Self::Str((*v).to_owned()),
            FieldValue::Unusable(state) => Self::State(state.as_str()),
            FieldValue::Truncated(start) => Self::Truncated((*start).to_owned()),
        }
    }

    fn python<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        Ok(match self {
            Self::Int(v) => v.into_pyobject(py)?.into_any(),
            Self::Float(v) => v.into_pyobject(py)?.into_any(),
            Self::Bool(v) => pyo3::types::PyBool::new(py, *v).to_owned().into_any(),
            Self::Str(v) => v.into_pyobject(py)?.into_any(),
            Self::State(state) => {
                let dict = PyDict::new(py);
                dict.set_item("state", *state)?;
                dict.into_any()
            }
            Self::Truncated(start) => {
                let dict = PyDict::new(py);
                dict.set_item("state", "truncated")?;
                dict.set_item("start", start)?;
                dict.into_any()
            }
        })
    }
}

struct Entry {
    encoding_id: String,
    observation: String,
    overlay: Option<String>,
    revision: u64,
    code_function: Option<String>,
}

struct Contribution {
    entry: Option<Entry>,
    completion: &'static str,
    fields: Vec<Field>,
}

struct Link {
    trace_id: String,
    span_id: String,
    trace_state: String,
    flags: u32,
    attributes: String,
}

struct Span {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    flags: u32,
    trace_state: String,
    start_unix_nano: u64,
    duration_ns: u64,
    status_code: u8,
    status_message: String,
    completion: &'static str,
    links: Vec<Link>,
    contributions: Vec<Contribution>,
}

/// Every span record of the batch, owned, or the codec's refusal.
fn decode(batch: &[u8], spans_only: bool) -> Result<Vec<Span>, String> {
    let parsed = format2::parse(batch).map_err(|error| format!("{error:?}"))?;
    let mut spans = Vec::new();
    for frame in &parsed.records {
        if frame.kind != RecordKind::Span {
            if spans_only {
                return Err("expected only span records".into());
            }
            continue;
        }
        let span =
            format2::decode_span(&parsed, frame.body).map_err(|error| format!("{error:?}"))?;
        let links = span
            .links
            .iter()
            .map(|link| Link {
                trace_id: hex(&link.trace_id),
                span_id: hex(&link.span_id),
                trace_state: link.trace_state.to_owned(),
                flags: link.flags,
                attributes: format!("{:?}", link.attributes),
            })
            .collect();
        let contributions = span
            .contributions
            .iter()
            .map(|contribution| Contribution {
                entry: usize::try_from(contribution.slot)
                    .ok()
                    .and_then(|slot| parsed.entries.get(slot))
                    .map(|entry| Entry {
                        encoding_id: hex(&entry.encoding_id),
                        observation: entry.binding.observation_id.to_owned(),
                        overlay: entry.binding.overlay_id.map(str::to_owned),
                        revision: entry.binding.publication_revision,
                        code_function: entry.binding.code_function_name.map(str::to_owned),
                    }),
                completion: contribution.completion.as_str(),
                fields: contribution.fields.iter().map(Field::of).collect(),
            })
            .collect();
        spans.push(Span {
            trace_id: hex(&span.trace_id),
            span_id: hex(&span.span_id),
            parent_span_id: span.parent_span_id.map(|id| hex(&id)),
            flags: span.flags,
            trace_state: span.trace_state.to_owned(),
            start_unix_nano: span.start_unix_nano,
            duration_ns: span.duration_ns,
            status_code: span.status_code as u8,
            status_message: span.status_message.to_owned(),
            completion: span.completion.as_str(),
            links,
            contributions,
        });
    }
    Ok(spans)
}

/// Every span record of an uncompressed batch, in order, as plain dicts: IDs in hex, times,
/// status, completion, links (IDs, flags, trace state and attributes as Rust debug text), and
/// contributions, each with its entry's encoding ID, Observation, overlay, revision,
/// `code_function`, completion and field values (a value, or `{"state": ...}`). Raises
/// `ValueError` for bytes the codec refuses.
pub(crate) fn decode_observation_spans<'py>(
    py: Python<'py>,
    batch: &[u8],
    spans_only: bool,
) -> PyResult<Bound<'py, PyList>> {
    let decoded = py
        .detach(|| {
            crate::cpython::guard::contain(|| decode(batch, spans_only))
                .unwrap_or_else(|_| Err("decoder fault".into()))
        })
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    let spans = PyList::empty(py);
    for span in decoded {
        let out = PyDict::new(py);
        out.set_item("trace_id", span.trace_id)?;
        out.set_item("span_id", span.span_id)?;
        out.set_item("parent_span_id", span.parent_span_id)?;
        out.set_item("flags", span.flags)?;
        out.set_item("trace_state", span.trace_state)?;
        out.set_item("start_unix_nano", span.start_unix_nano)?;
        out.set_item("duration_ns", span.duration_ns)?;
        out.set_item("status_code", span.status_code)?;
        out.set_item("status_message", span.status_message)?;
        out.set_item("completion", span.completion)?;
        let links = PyList::empty(py);
        for link in span.links {
            let item = PyDict::new(py);
            item.set_item("trace_id", link.trace_id)?;
            item.set_item("span_id", link.span_id)?;
            item.set_item("trace_state", link.trace_state)?;
            item.set_item("flags", link.flags)?;
            item.set_item("attributes", link.attributes)?;
            links.append(item)?;
        }
        out.set_item("links", links)?;
        let contributions = PyList::empty(py);
        for contribution in span.contributions {
            let item = PyDict::new(py);
            if let Some(entry) = contribution.entry {
                item.set_item("encoding_id", entry.encoding_id)?;
                item.set_item("observation", entry.observation)?;
                item.set_item("overlay", entry.overlay)?;
                item.set_item("revision", entry.revision)?;
                item.set_item("code_function", entry.code_function)?;
            }
            item.set_item("completion", contribution.completion)?;
            let fields = PyList::empty(py);
            for value in &contribution.fields {
                fields.append(value.python(py)?)?;
            }
            item.set_item("fields", fields)?;
            contributions.append(item)?;
        }
        out.set_item("contributions", contributions)?;
        spans.append(out)?;
    }
    Ok(spans)
}
