//! OTLP protobuf encoding of OpenTelemetry Python SDK spans and log records, for the Struct SDK's
//! own span and log exporters. It produces the same `ExportTraceServiceRequest` and
//! `ExportLogsServiceRequest` bytes as `opentelemetry-exporter-otlp-proto-common`'s
//! `encode_spans` and `encode_logs` (1.45), reading the SDK objects' fields directly instead of
//! building one Python protobuf message per value. It can also add resource attributes the
//! resource lacks and redact attribute values by key pattern, so the exporter needs no wrapper
//! objects. Nothing here logs; ordinary faults come back as `ValueError`, a `BaseException` that is
//! not an `Exception` propagates unchanged, and a panic is contained.

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{
    any_value::Value, AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList,
};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::bytes::Bytes;
use prost::Message;
use pyo3::exceptions::PyValueError;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple, PyType};

use std::cell::RefCell;
use std::sync::Arc;

use crate::cpython::guard;
use crate::waiting_spans::{Waiting, WaitingSpan};

/// The trace messages, declared here with the tags of `opentelemetry/proto/trace/v1`: the
/// `trace` feature of `opentelemetry-proto` would also link the Rust OpenTelemetry SDK.
mod pb {
    use opentelemetry_proto::tonic::common::v1::{InstrumentationScope, KeyValue};
    use opentelemetry_proto::tonic::resource::v1::Resource;

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct ExportTraceServiceRequest {
        #[prost(message, repeated, tag = "1")]
        pub resource_spans: Vec<ResourceSpans>,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct ResourceSpans {
        #[prost(message, optional, tag = "1")]
        pub resource: Option<Resource>,
        #[prost(message, repeated, tag = "2")]
        pub scope_spans: Vec<ScopeSpans>,
        #[prost(string, tag = "3")]
        pub schema_url: String,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct ScopeSpans {
        #[prost(message, optional, tag = "1")]
        pub scope: Option<InstrumentationScope>,
        /// Each one an encoded `Span`, which has the same form on the wire as the message.
        #[prost(bytes = "bytes", repeated, tag = "2")]
        pub spans: Vec<::prost::bytes::Bytes>,
        #[prost(string, tag = "3")]
        pub schema_url: String,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Span {
        #[prost(bytes = "vec", tag = "1")]
        pub trace_id: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub span_id: Vec<u8>,
        #[prost(string, tag = "3")]
        pub trace_state: String,
        #[prost(bytes = "vec", tag = "4")]
        pub parent_span_id: Vec<u8>,
        #[prost(string, tag = "5")]
        pub name: String,
        #[prost(int32, tag = "6")]
        pub kind: i32,
        #[prost(fixed64, tag = "7")]
        pub start_time_unix_nano: u64,
        #[prost(fixed64, tag = "8")]
        pub end_time_unix_nano: u64,
        #[prost(message, repeated, tag = "9")]
        pub attributes: Vec<KeyValue>,
        #[prost(uint32, tag = "10")]
        pub dropped_attributes_count: u32,
        #[prost(message, repeated, tag = "11")]
        pub events: Vec<Event>,
        #[prost(uint32, tag = "12")]
        pub dropped_events_count: u32,
        #[prost(message, repeated, tag = "13")]
        pub links: Vec<Link>,
        #[prost(uint32, tag = "14")]
        pub dropped_links_count: u32,
        #[prost(message, optional, tag = "15")]
        pub status: Option<Status>,
        #[prost(fixed32, tag = "16")]
        pub flags: u32,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Event {
        #[prost(fixed64, tag = "1")]
        pub time_unix_nano: u64,
        #[prost(string, tag = "2")]
        pub name: String,
        #[prost(message, repeated, tag = "3")]
        pub attributes: Vec<KeyValue>,
        #[prost(uint32, tag = "4")]
        pub dropped_attributes_count: u32,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Link {
        #[prost(bytes = "vec", tag = "1")]
        pub trace_id: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub span_id: Vec<u8>,
        #[prost(string, tag = "3")]
        pub trace_state: String,
        #[prost(message, repeated, tag = "4")]
        pub attributes: Vec<KeyValue>,
        #[prost(uint32, tag = "5")]
        pub dropped_attributes_count: u32,
        #[prost(fixed32, tag = "6")]
        pub flags: u32,
    }

    #[derive(Clone, PartialEq, ::prost::Message)]
    pub struct Status {
        #[prost(string, tag = "2")]
        pub message: String,
        #[prost(int32, tag = "3")]
        pub code: i32,
    }
}

const SPAN_FLAGS_CONTEXT_HAS_IS_REMOTE_MASK: u32 = 0x100;
const SPAN_FLAGS_CONTEXT_IS_REMOTE_MASK: u32 = 0x200;
/// Deeper values refuse the whole batch, which OpenTelemetry's encoder then sends. That encoder
/// leaves out an attribute nested past what its protobuf runtime accepts (upb: 50 lists or 33
/// mappings deep), so this bound sits below any of those, where both encoders always agree.
const MAX_DEPTH: usize = 32;
const REDACTED: &str = "[REDACTED]";

/// Why a value or a batch could not be encoded.
#[derive(Debug)]
pub(crate) enum Fault {
    /// A batch this encoder refuses where OpenTelemetry's encoder may not: the whole batch then
    /// takes OpenTelemetry's encoder.
    Refused(String),
    /// A Python error, kept so that a `BaseException` that is not an `Exception` (a
    /// `KeyboardInterrupt`, a `SystemExit`) reaches the caller unchanged.
    Python(PyErr),
}

impl From<PyErr> for Fault {
    fn from(error: PyErr) -> Self {
        Fault::Python(error)
    }
}

impl Fault {
    /// Whether OpenTelemetry's `_encode_attributes` would leave the attribute out and go on:
    /// it catches `Exception`, so a control exception and a refusal of this encoder's own pass.
    fn skips_attribute(&self, py: Python<'_>) -> bool {
        match self {
            Fault::Refused(_) => false,
            Fault::Python(error) => error.is_instance_of::<pyo3::exceptions::PyException>(py),
        }
    }
}

pub(crate) type Encoded<T> = Result<T, Fault>;

fn fault<T>(message: &str) -> Encoded<T> {
    Err(Fault::Refused(message.to_owned()))
}

/// The Python types the encoder recognizes as OpenTelemetry's, imported on first use.
struct Types<'py> {
    bounded_attributes: Bound<'py, PyType>,
    bounded_list: Bound<'py, PyType>,
    resource: Bound<'py, PyType>,
    ordered_dict: Bound<'py, PyType>,
    instrumentation_scope: Bound<'py, PyType>,
    trace_flags: Bound<'py, PyType>,
    /// `ReadableSpan`, `Span` and `_Span`: the SDK's own span classes.
    spans: [Bound<'py, PyType>; 3],
    event: Bound<'py, PyType>,
    link: Bound<'py, PyType>,
    span_context: Bound<'py, PyType>,
    trace_state: Bound<'py, PyType>,
    status: Bound<'py, PyType>,
    deque: Bound<'py, PyType>,
    readable_log_record: Bound<'py, PyType>,
    log_record: Bound<'py, PyType>,
    severity_number: Bound<'py, PyType>,
    span_kind: Bound<'py, PyType>,
    status_code: Bound<'py, PyType>,
}

static BOUNDED_ATTRIBUTES: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static BOUNDED_LIST: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static RESOURCE: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static ORDERED_DICT: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static INSTRUMENTATION_SCOPE: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static TRACE_FLAGS: PyOnceLock<Py<PyType>> = PyOnceLock::new();
pub(crate) static READABLE_SPAN: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static SDK_SPAN: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static PRIVATE_SPAN: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static EVENT: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static LINK: PyOnceLock<Py<PyType>> = PyOnceLock::new();
pub(crate) static SPAN_CONTEXT: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static TRACE_STATE: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static STATUS: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static DEQUE: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static READABLE_LOG_RECORD: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static LOG_RECORD: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static SEVERITY_NUMBER: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static SPAN_KIND: PyOnceLock<Py<PyType>> = PyOnceLock::new();
static STATUS_CODE: PyOnceLock<Py<PyType>> = PyOnceLock::new();

impl<'py> Types<'py> {
    fn load(py: Python<'py>) -> PyResult<Self> {
        Ok(Types {
            bounded_attributes: BOUNDED_ATTRIBUTES
                .import(py, "opentelemetry.attributes", "BoundedAttributes")?
                .clone(),
            bounded_list: BOUNDED_LIST
                .import(py, "opentelemetry.sdk.util", "BoundedList")?
                .clone(),
            resource: RESOURCE
                .import(py, "opentelemetry.sdk.resources", "Resource")?
                .clone(),
            ordered_dict: ORDERED_DICT
                .import(py, "collections", "OrderedDict")?
                .clone(),
            instrumentation_scope: INSTRUMENTATION_SCOPE
                .import(
                    py,
                    "opentelemetry.sdk.util.instrumentation",
                    "InstrumentationScope",
                )?
                .clone(),
            trace_flags: TRACE_FLAGS
                .import(py, "opentelemetry.trace", "TraceFlags")?
                .clone(),
            spans: [
                READABLE_SPAN
                    .import(py, "opentelemetry.sdk.trace", "ReadableSpan")?
                    .clone(),
                SDK_SPAN
                    .import(py, "opentelemetry.sdk.trace", "Span")?
                    .clone(),
                PRIVATE_SPAN
                    .import(py, "opentelemetry.sdk.trace", "_Span")?
                    .clone(),
            ],
            event: EVENT
                .import(py, "opentelemetry.sdk.trace", "Event")?
                .clone(),
            link: LINK.import(py, "opentelemetry.trace", "Link")?.clone(),
            span_context: SPAN_CONTEXT
                .import(py, "opentelemetry.trace", "SpanContext")?
                .clone(),
            trace_state: TRACE_STATE
                .import(py, "opentelemetry.trace", "TraceState")?
                .clone(),
            status: STATUS
                .import(py, "opentelemetry.trace.status", "Status")?
                .clone(),
            deque: DEQUE.import(py, "collections", "deque")?.clone(),
            readable_log_record: READABLE_LOG_RECORD
                .import(py, "opentelemetry.sdk._logs", "ReadableLogRecord")?
                .clone(),
            log_record: LOG_RECORD
                .import(py, "opentelemetry._logs", "LogRecord")?
                .clone(),
            severity_number: SEVERITY_NUMBER
                .import(py, "opentelemetry._logs", "SeverityNumber")?
                .clone(),
            span_kind: SPAN_KIND
                .import(py, "opentelemetry.trace", "SpanKind")?
                .clone(),
            status_code: STATUS_CODE
                .import(py, "opentelemetry.trace", "StatusCode")?
                .clone(),
        })
    }
}

/// Lowercase `fnmatch.fnmatchcase` patterns; a key matching one has its value replaced.
///
/// Only ASCII patterns without `[` are matched here, and only ASCII keys: CPython's bracket rules
/// and its Unicode lowercasing differ from anything short of reimplementing them, and a wrong
/// match would send a value Struct's other path redacts. Anything else refuses the whole batch,
/// which OpenTelemetry's encoder then sends through Struct's `_redacted`.
#[derive(PartialEq)]
pub(crate) struct Redaction(Vec<Vec<char>>);

impl Redaction {
    fn new(patterns: Option<Vec<String>>) -> Encoded<Self> {
        let patterns = patterns.unwrap_or_default();
        if patterns
            .iter()
            .any(|pattern| !pattern.is_ascii() || pattern.contains('['))
        {
            return fault("redaction pattern needs Python's fnmatch");
        }
        Ok(Redaction(
            patterns
                .iter()
                .map(|pattern| pattern.chars().collect())
                .collect(),
        ))
    }

    fn matches(&self, key: &str) -> Encoded<bool> {
        if self.0.is_empty() {
            return Ok(false);
        }
        if !key.is_ascii() {
            return fault("non-ASCII key under redaction");
        }
        let key: Vec<char> = key.to_ascii_lowercase().chars().collect();
        Ok(self.0.iter().any(|pattern| glob(pattern, &key)))
    }
}

/// `fnmatch.fnmatchcase` for patterns of literals, `*` and `?`.
fn glob(pattern: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    loop {
        let Some(&c) = pattern.get(p) else {
            if t == text.len() {
                return true;
            }
            match star.as_mut() {
                Some((sp, st)) => {
                    *st = st.saturating_add(1);
                    p = *sp;
                    t = *st;
                    continue;
                }
                None => return false,
            }
        };
        if c == '*' {
            p = p.saturating_add(1);
            star = Some((p, t));
            continue;
        }
        let step = match text.get(t) {
            None => false,
            Some(&ch) => c == '?' || ch == c,
        };
        if step {
            p = p.saturating_add(1);
            t = t.saturating_add(1);
        } else {
            match star.as_mut() {
                Some((sp, st)) if *st < text.len() => {
                    *st = st.saturating_add(1);
                    p = *sp;
                    t = *st;
                }
                _ => return false,
            }
        }
    }
}

pub(crate) struct Encoder<'py> {
    py: Python<'py>,
    types: Types<'py>,
    redaction: Arc<Redaction>,
    normalize_body: bool,
    /// Resources and scopes whose contents `plain_holders` has checked, by address. The batch
    /// keeps each one alive for the whole call.
    checked_holders: RefCell<Vec<usize>>,
    /// Log record classes read like OpenTelemetry's own `LogRecord`, by exact type.
    record_types: Vec<Bound<'py, PyType>>,
}

/// An attribute holder's field: the SDK's private slot when the object has it, else its public
/// property.
fn field<'py>(
    object: &Bound<'py, PyAny>,
    private: &Bound<'py, PyString>,
    public: &Bound<'py, PyString>,
) -> PyResult<Bound<'py, PyAny>> {
    match object.getattr_opt(private)? {
        Some(value) => Ok(value),
        None => object.getattr(public),
    }
}

fn optional_string(value: &Bound<'_, PyAny>) -> Encoded<String> {
    if value.is_none() {
        return Ok(String::new());
    }
    // The pure-Python protobuf runtime encodes a `str` subclass through its own methods.
    if !value.is_exact_instance_of::<PyString>() {
        return fault("string field needs Python's encoding");
    }
    Ok(value
        .cast::<PyString>()
        .map_err(PyErr::from)?
        .to_str()?
        .to_owned())
}

/// A dropped count: an exact `int`, which the pure-Python protobuf runtime converts with no code of
/// the app's; anything else converts through its own `__int__` on Python's path.
fn count(value: &Bound<'_, PyAny>) -> Encoded<u32> {
    if !value.is_exact_instance_of::<PyInt>() {
        return fault("count needs Python's conversion");
    }
    Ok(value.extract::<u32>()?)
}

fn optional_u64(value: &Bound<'_, PyAny>) -> Encoded<u64> {
    if value.is_none() {
        return Ok(0);
    }
    // Anything but an exact `int` converts through its own `__index__`, which Python's path runs.
    if !value.is_exact_instance_of::<PyInt>() {
        return fault("timestamp needs Python's conversion");
    }
    Ok(value.extract::<u64>()?)
}

fn id_bytes<const N: usize>(value: &Bound<'_, PyAny>) -> Encoded<Vec<u8>> {
    // OpenTelemetry's encoder calls the ID's own `to_bytes()`, which an `int` subclass may
    // override: that ID is Python's to convert.
    if !value.is_exact_instance_of::<PyInt>() {
        return fault("id needs Python's conversion");
    }
    let id: u128 = value.extract()?;
    let bytes = id.to_be_bytes();
    let skip = 16usize.saturating_sub(N);
    if bytes.iter().take(skip).any(|&b| b != 0) {
        return fault("id out of range");
    }
    Ok(bytes.iter().skip(skip).copied().collect())
}

/// A member of OpenTelemetry's enum `class`, its integer value read from its `_value_` slot; any
/// other object is Python's to read.
fn enum_value(member: &Bound<'_, PyAny>, class: &Bound<'_, PyType>) -> Encoded<i64> {
    if !member.get_type().is(class) {
        return fault("enum needs Python's reads");
    }
    let value = member.getattr(intern!(member.py(), "_value_"))?;
    if !value.is_exact_instance_of::<PyInt>() {
        return fault("enum needs Python's reads");
    }
    Ok(value.extract::<i64>()?)
}

impl<'py> Encoder<'py> {
    pub(crate) fn new(
        py: Python<'py>,
        redact: Option<Vec<String>>,
        normalize_body: bool,
        record_types: Vec<Bound<'py, PyType>>,
    ) -> Encoded<Self> {
        Ok(Encoder {
            py,
            types: Types::load(py)?,
            redaction: Arc::new(Redaction::new(redact)?),
            normalize_body,
            checked_holders: RefCell::new(Vec::new()),
            record_types,
        })
    }

    /// `_encode_value` for exact built-ins: bool, str, int, float, bytes, list or tuple, and a
    /// plain mapping. Any other value refuses the batch before anything of it runs: Python's path
    /// classifies it with `isinstance` (which may read its own `__class__`), converts a subclass
    /// of a scalar through its own methods in the pure-Python protobuf runtime, and formats an
    /// unsupported one into its error message with its own `__str__`.
    fn value(&self, value: &Bound<'py, PyAny>, depth: usize) -> Encoded<AnyValue> {
        let depth = depth.saturating_add(1);
        if depth > MAX_DEPTH {
            return fault("value nested too deeply");
        }
        let value = if value.is_none() {
            None
        } else if let Ok(flag) = value.cast::<PyBool>() {
            Some(Value::BoolValue(flag.is_true()))
        } else if value.is_exact_instance_of::<PyString>() {
            let text = value.cast::<PyString>().map_err(PyErr::from)?;
            Some(Value::StringValue(text.to_str()?.to_owned()))
        } else if value.is_exact_instance_of::<PyInt>() {
            Some(Value::IntValue(value.extract::<i64>()?))
        } else if value.is_exact_instance_of::<PyFloat>() {
            let number = value.cast::<PyFloat>().map_err(PyErr::from)?;
            Some(Value::DoubleValue(number.value()))
        } else if value.is_exact_instance_of::<PyBytes>() {
            let bytes = value.cast::<PyBytes>().map_err(PyErr::from)?;
            Some(Value::BytesValue(bytes.as_bytes().to_vec()))
        } else if let Some(items) = self.sequence(value, depth)? {
            Some(Value::ArrayValue(ArrayValue { values: items }))
        } else if self.is_plain_mapping(value) {
            Some(Value::KvlistValue(KeyValueList {
                values: self.mapping(value, depth)?,
            }))
        } else {
            return fault("value needs Python's encoding");
        };
        Ok(AnyValue { value })
    }

    /// An exact `dict` or `OrderedDict`, or OpenTelemetry's `BoundedAttributes`.
    fn is_plain_mapping(&self, mapping: &Bound<'py, PyAny>) -> bool {
        mapping.is_exact_instance_of::<PyDict>()
            || mapping.get_type().is(&self.types.ordered_dict)
            || mapping.get_type().is(&self.types.bounded_attributes)
    }

    fn sequence(&self, value: &Bound<'py, PyAny>, depth: usize) -> Encoded<Option<Vec<AnyValue>>> {
        // Exact lists and tuples are read directly. Any other sequence iterates through code of the
        // app's, which must run once: Python's path runs it, so the batch is refused before.
        if value.is_exact_instance_of::<PyTuple>() {
            let tuple = value.cast::<PyTuple>().map_err(PyErr::from)?;
            return tuple
                .iter()
                .map(|item| self.value(&item, depth))
                .collect::<Encoded<_>>()
                .map(Some);
        }
        if value.is_exact_instance_of::<PyList>() {
            let list = value.cast::<PyList>().map_err(PyErr::from)?;
            return list
                .iter()
                .map(|item| self.value(&item, depth))
                .collect::<Encoded<_>>()
                .map(Some);
        }
        Ok(None)
    }

    /// A nested mapping, its keys converted with `str()` as Python's encoder does.
    fn mapping(&self, value: &Bound<'py, PyAny>, depth: usize) -> Encoded<Vec<KeyValue>> {
        let mut pairs = Vec::new();
        self.each_item(value, |key, item| {
            let key = plain_key(&key)?;
            pairs.push(KeyValue {
                key,
                value: Some(self.value(&item, depth)?),
                key_strindex: 0,
            });
            Ok(())
        })?;
        Ok(pairs)
    }

    /// Refuses a mapping whose reads would run code of the app's (anything but an exact `dict`
    /// or `OrderedDict`, or OpenTelemetry's `BoundedAttributes`): Python's path runs
    /// that code once, so the batch is refused before any of it runs.
    fn plain_mapping(&self, mapping: &Bound<'py, PyAny>) -> Encoded<()> {
        if mapping.is_none() || mapping.is_exact_instance_of::<PyDict>() {
            return Ok(());
        }
        if !self.is_plain_mapping(mapping) {
            return fault("mapping needs Python's iteration");
        }
        // An `OrderedDict` or `BoundedAttributes` instance may shadow the methods Python's path
        // calls, and iterating one looks each key up, hashing it: the storage is read as stored,
        // and only keys whose hash is the interpreter's own are let through.
        shadows(mapping, &["items", "keys", "values", "get", "copy"])?;
        let storage = if mapping.get_type().is(&self.types.bounded_attributes) {
            mapping.getattr(intern!(self.py, "_dict"))?
        } else {
            mapping.clone()
        };
        if !storage.is_exact_instance_of::<PyDict>() {
            if !storage.get_type().is(&self.types.ordered_dict) {
                return fault("mapping needs Python's iteration");
            }
            shadows(&storage, &["items", "keys", "values", "get", "copy"])?;
        }
        let dict = storage.cast::<PyDict>().map_err(PyErr::from)?;
        for (key, _) in dict.iter() {
            if !(key.is_none()
                || key.is_exact_instance_of::<PyString>()
                || key.is_exact_instance_of::<PyInt>()
                || key.is_exact_instance_of::<PyFloat>()
                || key.is_exact_instance_of::<PyBool>())
            {
                return fault("mapping key needs Python's hashing");
            }
        }
        Ok(())
    }

    /// Refuses a resource or scope of a type other than OpenTelemetry's own, or holding anything
    /// but exact built-in values, before grouping hashes or compares it: a subclass, or a value of
    /// one inside, may define what hashing and comparing call (`__hash__`, `__eq__`, `__format__`,
    /// the `hex()` resource hashing calls on `bytes`), and Python's path runs that once.
    pub(crate) fn plain_holders(
        &self,
        resource: &Bound<'py, PyAny>,
        scope: &Bound<'py, PyAny>,
    ) -> Encoded<()> {
        let py = self.py;
        if !resource.is_none() && !self.checked(resource) {
            if !resource.get_type().is(&self.types.resource)
                || !plain_text(&resource.getattr(intern!(py, "_schema_url"))?)
            {
                return fault("resource needs Python's grouping");
            }
            self.plain_contents(&resource.getattr(intern!(py, "_attributes"))?)?;
            self.checked_holders
                .borrow_mut()
                .push(resource.as_ptr() as usize);
        }
        if !scope.is_none() && !self.checked(scope) {
            if !scope.get_type().is(&self.types.instrumentation_scope)
                || !plain_text(&scope.getattr(intern!(py, "_name"))?)
                || !plain_text(&scope.getattr(intern!(py, "_version"))?)
                || !plain_text(&scope.getattr(intern!(py, "_schema_url"))?)
            {
                return fault("scope needs Python's grouping");
            }
            self.plain_contents(&scope.getattr(intern!(py, "_attributes"))?)?;
            self.checked_holders
                .borrow_mut()
                .push(scope.as_ptr() as usize);
        }
        Ok(())
    }

    fn checked(&self, holder: &Bound<'py, PyAny>) -> bool {
        let address = holder.as_ptr() as usize;
        self.checked_holders.borrow().contains(&address)
    }

    /// Refuses a resource's or scope's attributes unless every key is an exact `str` and every
    /// value an exact `str`, `bool`, `int`, `float`, `bytes` or `None`, or an exact list or tuple
    /// of them.
    fn plain_contents(&self, attributes: &Bound<'py, PyAny>) -> Encoded<()> {
        self.plain_mapping(attributes)?;
        if attributes.is_none() {
            return Ok(());
        }
        let attributes = self.unwrap_attributes(attributes)?;
        self.each_item(&attributes, |key, value| {
            let plain = key.is_exact_instance_of::<PyString>()
                && (plain_scalar(&value)
                    || ((value.is_exact_instance_of::<PyTuple>()
                        || value.is_exact_instance_of::<PyList>())
                        && value
                            .try_iter()?
                            .all(|item| item.is_ok_and(|item| plain_scalar(&item)))));
            if plain {
                Ok(())
            } else {
                fault("resource or scope attribute needs Python's grouping")
            }
        })
    }

    /// Calls `visit` with each key and value of a plain mapping (`plain_mapping`), iterating an
    /// exact `dict` natively.
    fn each_item(
        &self,
        mapping: &Bound<'py, PyAny>,
        mut visit: impl FnMut(Bound<'py, PyAny>, Bound<'py, PyAny>) -> Encoded<()>,
    ) -> Encoded<()> {
        self.plain_mapping(mapping)?;
        if mapping.is_exact_instance_of::<PyDict>() {
            let dict = mapping.cast::<PyDict>().map_err(PyErr::from)?;
            for (key, item) in dict.iter() {
                visit(key, item)?;
            }
            return Ok(());
        }
        for pair in mapping
            .call_method0(intern!(self.py, "items"))?
            .try_iter()?
        {
            let pair = pair?;
            let pair = pair.cast::<PyTuple>().map_err(PyErr::from)?;
            visit(pair.get_item(0)?, pair.get_item(1)?)?;
        }
        Ok(())
    }

    /// The mapping a `BoundedAttributes` wraps, or the attributes themselves.
    fn unwrap_attributes(&self, attributes: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        if attributes.get_type().is(&self.types.bounded_attributes) {
            if let Some(inner) = attributes.getattr_opt(intern!(self.py, "_dict"))? {
                return Ok(inner);
            }
        }
        Ok(attributes.clone())
    }

    fn dropped(&self, attributes: &Bound<'py, PyAny>) -> Encoded<u32> {
        if attributes.get_type().is(&self.types.bounded_attributes) {
            return count(&attributes.getattr(intern!(self.py, "dropped"))?);
        }
        Ok(0)
    }

    /// `_encode_attributes`: a key whose value can't be encoded is left out, the rest kept.
    /// `extra` adds its keys the attributes lack, first; `redact` applies the redaction.
    fn attributes(
        &self,
        attributes: &Bound<'py, PyAny>,
        extra: Option<&Bound<'py, PyDict>>,
        redact: bool,
    ) -> Encoded<Vec<KeyValue>> {
        self.plain_mapping(attributes)?;
        // Unwrapped first: a `BoundedAttributes` answers `len()` with Python code, during which
        // another thread could run while `WaitingSpans` encodes.
        let attributes = self.unwrap_attributes(attributes)?;
        let present = !attributes.is_none() && attributes.is_truthy()?;
        let attributes = present.then_some(attributes);
        let mut encoded = Vec::new();
        if let Some(extra) = extra {
            for (key, value) in extra.iter() {
                if let Some(attributes) = &attributes {
                    if attributes.contains(&key)? {
                        continue;
                    }
                }
                if let Some(pair) = self.pair(&key, &value, false)? {
                    encoded.push(pair);
                }
            }
        }
        let Some(attributes) = attributes else {
            return Ok(encoded);
        };
        self.each_item(&attributes, |key, value| {
            if let Some(pair) = self.pair(&key, &value, redact)? {
                encoded.push(pair);
            }
            Ok(())
        })?;
        Ok(encoded)
    }

    /// One attribute, or None where OpenTelemetry's encoder would leave it out.
    fn pair(
        &self,
        key: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        redact: bool,
    ) -> Encoded<Option<KeyValue>> {
        // OpenTelemetry's encoder encodes the value before protobuf takes or rejects the key:
        // `bytes` is decoded, a `str` subclass encodes through its own methods in the pure-Python
        // runtime, and any other key is rejected only after its value's code ran. Any key but an
        // exact `str` is Python's.
        if !key.is_exact_instance_of::<PyString>() {
            return fault("attribute key needs Python's encoding");
        }
        let text = key.cast::<PyString>().map_err(PyErr::from)?;
        let key_text = match text.to_str() {
            Ok(key) => key,
            // OpenTelemetry's encoder encodes the value before protobuf rejects this key.
            Err(_) => return fault("attribute key needs Python's encoding"),
        };
        let redacted = redact && self.redaction.matches(key_text)?;
        let key = key_text;
        let value = if redacted {
            AnyValue {
                value: Some(Value::StringValue(REDACTED.to_owned())),
            }
        } else {
            match self.value(value, 0) {
                Ok(value) => value,
                Err(fault) => return skip(self.py, fault),
            }
        };
        Ok(Some(KeyValue {
            key: key.to_owned(),
            value: Some(value),
            key_strindex: 0,
        }))
    }

    /// The dictionary key OpenTelemetry's encoder groups `resource` by on Struct's other path: what
    /// Struct's `_with_identity` returns, the resource itself, or, where it is a `Resource` lacking
    /// keys of `extra`, `Resource({**missing, **attributes}, schema_url)`.
    fn resource_key(
        &self,
        resource: &Bound<'py, PyAny>,
        extra: Option<&Bound<'py, PyDict>>,
    ) -> Encoded<Bound<'py, PyAny>> {
        let py = self.py;
        let Some(extra) = extra.filter(|extra| !extra.is_empty()) else {
            return Ok(resource.clone());
        };
        if !resource.get_type().is(&self.types.resource) {
            return Ok(resource.clone());
        }
        let attributes = field(
            resource,
            intern!(py, "_attributes"),
            intern!(py, "attributes"),
        )?;
        let schema_url = field(
            resource,
            intern!(py, "_schema_url"),
            intern!(py, "schema_url"),
        )?;
        self.plain_mapping(&attributes)?;
        let attributes = self.unwrap_attributes(&attributes)?;
        let merged = PyDict::new(py);
        let present = !attributes.is_none();
        for (key, value) in extra.iter() {
            if present && attributes.contains(&key)? {
                continue;
            }
            merged.set_item(key, value)?;
        }
        if merged.is_empty() {
            return Ok(resource.clone());
        }
        if present {
            self.each_item(&attributes, |key, value| Ok(merged.set_item(key, value)?))?;
        }
        Ok(self.types.resource.call1((merged, schema_url))?)
    }

    pub(crate) fn resource(
        &self,
        resource: &Bound<'py, PyAny>,
        extra: Option<&Bound<'py, PyDict>>,
    ) -> Encoded<(Resource, String)> {
        let py = self.py;
        if resource.is_none() {
            return fault("missing resource");
        }
        let attributes = field(
            resource,
            intern!(py, "_attributes"),
            intern!(py, "attributes"),
        )?;
        let schema_url = field(
            resource,
            intern!(py, "_schema_url"),
            intern!(py, "schema_url"),
        )?;
        Ok((
            Resource {
                attributes: self.attributes(&attributes, extra, false)?,
                dropped_attributes_count: 0,
                entity_refs: Vec::new(),
            },
            optional_string(&schema_url)?,
        ))
    }

    pub(crate) fn scope(
        &self,
        scope: Option<&Bound<'py, PyAny>>,
    ) -> Encoded<(InstrumentationScope, String)> {
        let py = self.py;
        let Some(scope) = scope else {
            return Ok((InstrumentationScope::default(), String::new()));
        };
        let name = field(scope, intern!(py, "_name"), intern!(py, "name"))?;
        let version = field(scope, intern!(py, "_version"), intern!(py, "version"))?;
        let schema_url = field(scope, intern!(py, "_schema_url"), intern!(py, "schema_url"))?;
        let attributes = match scope.getattr_opt(intern!(py, "_attributes"))? {
            Some(attributes) => attributes,
            None => scope
                .getattr_opt(intern!(py, "attributes"))?
                .unwrap_or_else(|| py.None().into_bound(py)),
        };
        Ok((
            InstrumentationScope {
                name: optional_string(&name)?,
                version: optional_string(&version)?,
                attributes: self.attributes(&attributes, None, false)?,
                dropped_attributes_count: 0,
            },
            optional_string(&schema_url)?,
        ))
    }
}

/// None for an attribute OpenTelemetry's encoder leaves out; any other fault goes on up.
fn skip<T>(py: Python<'_>, fault: Fault) -> Encoded<Option<T>> {
    if fault.skips_attribute(py) {
        Ok(None)
    } else {
        Err(fault)
    }
}

/// One resource's items, grouped by instrumentation scope (`None` for no scope).
type ScopeGroups<'py, T> = Vec<(Option<Bound<'py, PyAny>>, Vec<T>)>;

/// Refuses a batch other than an exact list or tuple, whose iteration may be the app's.
fn plain_batch(batch: &Bound<'_, PyAny>) -> Encoded<()> {
    if batch.is_exact_instance_of::<PyList>() || batch.is_exact_instance_of::<PyTuple>() {
        Ok(())
    } else {
        fault("batch needs Python's iteration")
    }
}

/// Refuses an object whose own instance dictionary holds any of `names` (a method Python's path
/// calls on it, which the instance would answer instead of its class) or a key that is not an
/// exact `str`. The dictionary is iterated as stored, so nothing is hashed or compared.
fn shadows(object: &Bound<'_, PyAny>, names: &[&str]) -> Encoded<()> {
    let Some(instance) = object.getattr_opt(intern!(object.py(), "__dict__"))? else {
        return Ok(());
    };
    let Ok(instance) = instance.cast::<PyDict>() else {
        return fault("object needs Python's reads");
    };
    for (key, _) in instance.iter() {
        if !key.is_exact_instance_of::<PyString>() {
            return fault("object needs Python's reads");
        }
        let key = key.cast::<PyString>().map_err(PyErr::from)?.to_cow()?;
        if names.contains(&key.as_ref()) {
            return fault("object needs Python's reads");
        }
    }
    Ok(())
}

/// `None` or an exact `str`: formatting, hashing and comparing it run no code of the app's.
fn plain_text(value: &Bound<'_, PyAny>) -> bool {
    value.is_none() || value.is_exact_instance_of::<PyString>()
}

/// A value whose hashing, comparison and JSON form run no code of the app's.
fn plain_scalar(value: &Bound<'_, PyAny>) -> bool {
    plain_text(value)
        || value.is_exact_instance_of::<PyBool>()
        || value.is_exact_instance_of::<PyInt>()
        || value.is_exact_instance_of::<PyFloat>()
        || value.is_exact_instance_of::<PyBytes>()
}

/// Items grouped by resource, then by instrumentation scope, in first-seen order, with Python's
/// dictionary semantics: identical objects share a group without a call, and distinct objects
/// share one when `==` says they are equal. Resources are looked up in a Python `dict`, as
/// OpenTelemetry's encoder does (hash, then `==`), by the key it groups by on Struct's other path:
/// the resource with Struct's identity added.
struct Groups<'py, T> {
    resources: Vec<(Bound<'py, PyAny>, ScopeGroups<'py, T>)>,
    keys: Bound<'py, PyDict>,
    seen_resources: Vec<(Bound<'py, PyAny>, usize)>,
    seen_scopes: Vec<(usize, Option<Bound<'py, PyAny>>, usize)>,
}

impl<'py, T> Groups<'py, T> {
    fn new(py: Python<'py>) -> Self {
        Groups {
            resources: Vec::new(),
            keys: PyDict::new(py),
            seen_resources: Vec::new(),
            seen_scopes: Vec::new(),
        }
    }

    fn push(
        &mut self,
        resource: Bound<'py, PyAny>,
        resource_key: impl FnOnce(&Bound<'py, PyAny>) -> Encoded<Bound<'py, PyAny>>,
        scope: Bound<'py, PyAny>,
        item: T,
    ) -> Encoded<()> {
        let r = match self
            .seen_resources
            .iter()
            .find(|(seen, _)| seen.is(&resource))
        {
            Some(&(_, index)) => index,
            None => {
                let resource_key = resource_key(&resource)?;
                let index = match self.keys.get_item(&resource_key)? {
                    Some(index) => index.extract::<usize>()?,
                    None => {
                        let index = self.resources.len();
                        self.keys.set_item(resource_key, index)?;
                        self.resources.push((resource.clone(), Vec::new()));
                        index
                    }
                };
                self.seen_resources.push((resource, index));
                index
            }
        };
        let identical = |seen: &Option<Bound<'py, PyAny>>| match seen {
            Some(seen) => seen.is(&scope),
            None => scope.is_none(),
        };
        let cached = self
            .seen_scopes
            .iter()
            .find(|(resource, seen, _)| *resource == r && identical(seen))
            .map(|&(_, _, index)| index);
        let Some((_, scopes)) = self.resources.get_mut(r) else {
            return fault("group index");
        };
        let s = match cached {
            Some(index) => index,
            None => {
                let key = if scope.is_none() || !scope.is_truthy()? {
                    None
                } else {
                    Some(scope.clone())
                };
                let mut found = None;
                for (index, (existing, _)) in scopes.iter().enumerate() {
                    let equal = match (existing, &key) {
                        (None, None) => true,
                        (Some(existing), Some(key)) => existing.eq(key)?,
                        _ => false,
                    };
                    if equal {
                        found = Some(index);
                        break;
                    }
                }
                let index = match found {
                    Some(index) => index,
                    None => {
                        scopes.push((key, Vec::new()));
                        scopes.len().saturating_sub(1)
                    }
                };
                self.seen_scopes
                    .push((r, if scope.is_none() { None } else { Some(scope) }, index));
                index
            }
        };
        match scopes.get_mut(s) {
            Some((_, items)) => items.push(item),
            None => return fault("group index"),
        }
        Ok(())
    }
}

fn span_flags(encoder: &Encoder<'_>, context: &Bound<'_, PyAny>) -> Encoded<u32> {
    plain_context(encoder, context, true)?;
    if context.is_none() || !context.is_truthy()? {
        return Ok(SPAN_FLAGS_CONTEXT_HAS_IS_REMOTE_MASK);
    }
    // The context stores `is_remote` as given; anything but an exact `bool` may define its truth.
    let remote = context_part(encoder, context, 2, "is_remote")?;
    if !remote.is_exact_instance_of::<PyBool>() {
        return fault("is_remote needs Python's truthiness");
    }
    let remote = remote.is_truthy()?;
    Ok(if remote {
        SPAN_FLAGS_CONTEXT_HAS_IS_REMOTE_MASK | SPAN_FLAGS_CONTEXT_IS_REMOTE_MASK
    } else {
        SPAN_FLAGS_CONTEXT_HAS_IS_REMOTE_MASK
    })
}

/// Refuses a span context other than OpenTelemetry's own `SpanContext` (or `None`, where `optional`)
/// before anything reads it: a subclass may define the properties and truthiness Python's path
/// reads, which the positional reads here would bypass.
fn plain_context(encoder: &Encoder<'_>, context: &Bound<'_, PyAny>, optional: bool) -> Encoded<()> {
    if (optional && context.is_none()) || context.get_type().is(&encoder.types.span_context) {
        Ok(())
    } else {
        fault("span context needs Python's reads")
    }
}

/// A `SpanContext` field: it is a tuple of (trace_id, span_id, is_remote, trace_flags,
/// trace_state, is_valid), read by position; anything else by name.
fn context_part<'py>(
    encoder: &Encoder<'py>,
    context: &Bound<'py, PyAny>,
    index: usize,
    name: &str,
) -> Encoded<Bound<'py, PyAny>> {
    if let Ok(tuple) = context.cast::<PyTuple>() {
        if tuple.len() >= 5 {
            return Ok(tuple.get_item(index)?);
        }
    }
    Ok(context.getattr(PyString::new(encoder.py, name))?)
}

fn trace_state(encoder: &Encoder<'_>, state: &Bound<'_, PyAny>) -> Encoded<String> {
    if state.is_none() {
        return Ok(String::new());
    }
    // A subclass may define the `items()` Python's path reads; `_dict` would bypass it.
    if !state.get_type().is(&encoder.types.trace_state) {
        return fault("trace state needs Python's reads");
    }
    shadows(state, &["items", "keys", "values", "get"])?;
    let entries = match state.getattr_opt(intern!(encoder.py, "_dict"))? {
        Some(entries) => entries,
        None => state.clone(),
    };
    let mut text = String::new();
    encoder.each_item(&entries, |key, value| {
        if !text.is_empty() {
            text.push(',');
        }
        // OpenTelemetry formats each entry with an f-string; for anything but an exact `str`
        // that runs the object's own `__format__`, which Python's path then runs once.
        if !key.is_exact_instance_of::<PyString>() || !value.is_exact_instance_of::<PyString>() {
            return fault("trace state needs Python's formatting");
        }
        text.push_str(&key.cast::<PyString>().map_err(PyErr::from)?.to_cow()?);
        text.push('=');
        text.push_str(&value.cast::<PyString>().map_err(PyErr::from)?.to_cow()?);
        Ok(())
    })?;
    Ok(text)
}

/// A span's events or links and their dropped count: a `BoundedList`'s deque, or the sequence.
fn bounded_items<'py>(
    encoder: &Encoder<'py>,
    items: &Bound<'py, PyAny>,
) -> Encoded<(Vec<Bound<'py, PyAny>>, u32)> {
    if items.is_none() {
        return Ok((Vec::new(), 0));
    }
    // Only containers whose iteration runs no code of the app's are read: OpenTelemetry's own
    // `BoundedList` (its deque), or an exact list or tuple.
    let (source, dropped) = if items.get_type().is(&encoder.types.bounded_list) {
        let dropped = count(&items.getattr(intern!(encoder.py, "dropped"))?)?;
        (items.getattr(intern!(encoder.py, "_dq"))?, dropped)
    } else {
        (items.clone(), 0)
    };
    if !source.get_type().is(&encoder.types.deque)
        && !source.is_exact_instance_of::<PyList>()
        && !source.is_exact_instance_of::<PyTuple>()
    {
        return fault("events or links need Python's iteration");
    }
    let mut collected = Vec::new();
    for item in source.try_iter()? {
        collected.push(item?);
    }
    Ok((collected, dropped))
}

/// An event's, link's or span's attributes and dropped count.
fn holder_attributes<'py>(
    encoder: &Encoder<'py>,
    holder: &Bound<'py, PyAny>,
    redact: bool,
) -> Encoded<(Vec<KeyValue>, u32)> {
    let py = encoder.py;
    match holder.getattr_opt(intern!(py, "_attributes"))? {
        Some(attributes) => Ok((
            encoder.attributes(&attributes, None, redact)?,
            encoder.dropped(&attributes)?,
        )),
        None => {
            let attributes = holder.getattr(intern!(py, "attributes"))?;
            let dropped = match holder.getattr_opt(intern!(py, "dropped_attributes"))? {
                Some(dropped) => count(&dropped)?,
                None => 0,
            };
            Ok((encoder.attributes(&attributes, None, redact)?, dropped))
        }
    }
}

fn encode_span(encoder: &Encoder<'_>, span: &Bound<'_, PyAny>) -> Encoded<pb::Span> {
    let py = encoder.py;
    let context = span.getattr(intern!(py, "_context"))?;
    plain_context(encoder, &context, false)?;
    let parent = field(span, intern!(py, "_parent"), intern!(py, "parent"))?;
    plain_context(encoder, &parent, true)?;
    let parent_span_id = if !parent.is_none() && parent.is_truthy()? {
        id_bytes::<8>(&context_part(encoder, &parent, 1, "span_id")?)?
    } else {
        Vec::new()
    };
    let kind = enum_value(
        &field(span, intern!(py, "_kind"), intern!(py, "kind"))?,
        &encoder.types.span_kind,
    )?;
    if !(0..=4).contains(&kind) {
        return fault("unknown span kind");
    }
    let status = field(span, intern!(py, "_status"), intern!(py, "status"))?;
    let status = if status.is_none() {
        None
    } else {
        // A subclass may define the properties Python's path reads; the slots would bypass them.
        if !status.get_type().is(&encoder.types.status) {
            return fault("status needs Python's reads");
        }
        let code = field(
            &status,
            intern!(py, "_status_code"),
            intern!(py, "status_code"),
        )?;
        let message = field(
            &status,
            intern!(py, "_description"),
            intern!(py, "description"),
        )?;
        Some(pb::Status {
            code: i32::try_from(enum_value(&code, &encoder.types.status_code)?)
                .map_err(|_| Fault::Refused("status code".into()))?,
            message: optional_string(&message)?,
        })
    };
    let (attributes, dropped_attributes_count) = holder_attributes(encoder, span, true)?;
    let (events, dropped_events_count) = bounded_items(
        encoder,
        &field(span, intern!(py, "_events"), intern!(py, "events"))?,
    )?;
    let events = events
        .iter()
        .map(|event| {
            if !event.get_type().is(&encoder.types.event) {
                return fault("event needs Python's reads");
            }
            let (attributes, dropped_attributes_count) = holder_attributes(encoder, event, true)?;
            Ok(pb::Event {
                time_unix_nano: optional_u64(&field(
                    event,
                    intern!(py, "_timestamp"),
                    intern!(py, "timestamp"),
                )?)?,
                name: optional_string(&field(event, intern!(py, "_name"), intern!(py, "name"))?)?,
                attributes,
                dropped_attributes_count,
            })
        })
        .collect::<Encoded<Vec<_>>>()?;
    let (links, dropped_links_count) = bounded_items(
        encoder,
        &field(span, intern!(py, "_links"), intern!(py, "links"))?,
    )?;
    let links = links
        .iter()
        .map(|link| {
            if !link.get_type().is(&encoder.types.link) {
                return fault("link needs Python's reads");
            }
            let context = link.getattr(intern!(py, "_context"))?;
            plain_context(encoder, &context, false)?;
            let (attributes, dropped_attributes_count) = holder_attributes(encoder, link, false)?;
            Ok(pb::Link {
                trace_id: id_bytes::<16>(&context_part(encoder, &context, 0, "trace_id")?)?,
                span_id: id_bytes::<8>(&context_part(encoder, &context, 1, "span_id")?)?,
                trace_state: String::new(),
                attributes,
                dropped_attributes_count,
                flags: span_flags(encoder, &context)?,
            })
        })
        .collect::<Encoded<Vec<_>>>()?;
    Ok(pb::Span {
        trace_id: id_bytes::<16>(&context_part(encoder, &context, 0, "trace_id")?)?,
        span_id: id_bytes::<8>(&context_part(encoder, &context, 1, "span_id")?)?,
        trace_state: trace_state(encoder, &context_part(encoder, &context, 4, "trace_state")?)?,
        parent_span_id,
        name: optional_string(&field(span, intern!(py, "_name"), intern!(py, "name"))?)?,
        kind: i32::try_from(kind.saturating_add(1))
            .map_err(|_| Fault::Refused("span kind".into()))?,
        start_time_unix_nano: optional_u64(&field(
            span,
            intern!(py, "_start_time"),
            intern!(py, "start_time"),
        )?)?,
        end_time_unix_nano: optional_u64(&field(
            span,
            intern!(py, "_end_time"),
            intern!(py, "end_time"),
        )?)?,
        attributes,
        dropped_attributes_count,
        events,
        dropped_events_count,
        links,
        dropped_links_count,
        status,
        flags: span_flags(encoder, &parent)?,
    })
}

/// An encoded `Span` message, and the resource and scope an upload groups it by.
pub(crate) struct EncodedSpan {
    pub(crate) resource: Py<PyAny>,
    pub(crate) scope: Py<PyAny>,
    pub(crate) span: Bytes,
    pub(crate) redaction: Arc<Redaction>,
}

/// Encodes a span of OpenTelemetry's own classes; any other span is Python's. `check` refuses a
/// resource or scope, as `Encoder::plain_holders` does, before anything of the span is read.
pub(crate) fn encode_ended<'py>(
    encoder: &Encoder<'py>,
    span: &Bound<'py, PyAny>,
    check: impl FnOnce(&Bound<'py, PyAny>, &Bound<'py, PyAny>) -> Encoded<()>,
) -> Encoded<EncodedSpan> {
    let py = encoder.py;
    let span_type = span.get_type();
    if !encoder.types.spans.iter().any(|class| span_type.is(class)) {
        return fault("span needs Python's reads");
    }
    shadows(span, &["get_span_context"])?;
    let resource = field(span, intern!(py, "_resource"), intern!(py, "resource"))?;
    let scope = field(
        span,
        intern!(py, "_instrumentation_scope"),
        intern!(py, "instrumentation_scope"),
    )?;
    check(&resource, &scope)?;
    Ok(EncodedSpan {
        span: encode_span(encoder, span)?.encode_to_vec().into(),
        redaction: encoder.redaction.clone(),
        resource: resource.unbind(),
        scope: scope.unbind(),
    })
}

fn encode_spans_request<'py>(
    encoder: &Encoder<'py>,
    spans: &Bound<'py, PyAny>,
    extra: Option<&Bound<'py, PyDict>>,
) -> Encoded<pb::ExportTraceServiceRequest> {
    let mut groups = Groups::new(encoder.py);
    plain_batch(spans)?;
    for item in spans.try_iter()? {
        let item = item?;
        let waiting = match item.cast_exact::<WaitingSpan>() {
            Ok(waiting) => waiting.get().contents(encoder.py),
            Err(_) => Waiting::Span(item.unbind()),
        };
        let EncodedSpan {
            resource,
            scope,
            span,
            ..
        } = match waiting {
            Waiting::Span(span) => encode_ended(encoder, span.bind(encoder.py), |r, s| {
                encoder.plain_holders(r, s)
            })?,
            Waiting::Encoded(encoded) => {
                if encoded.redaction != encoder.redaction {
                    return fault("redaction changed while spans were queued");
                }
                encoder.plain_holders(
                    encoded.resource.bind(encoder.py),
                    encoded.scope.bind(encoder.py),
                )?;
                encoded
            }
        };
        let (resource, scope) = (
            resource.into_bound(encoder.py),
            scope.into_bound(encoder.py),
        );
        groups.push(resource, |r| encoder.resource_key(r, extra), scope, span)?;
    }
    let mut resource_spans = Vec::with_capacity(groups.resources.len());
    for (resource, scopes) in groups.resources {
        let (resource, schema_url) = encoder.resource(&resource, extra)?;
        let mut scope_spans = Vec::with_capacity(scopes.len());
        for (scope, spans) in scopes {
            let (scope, schema_url) = encoder.scope(scope.as_ref())?;
            scope_spans.push(pb::ScopeSpans {
                scope: Some(scope),
                spans,
                schema_url,
            });
        }
        resource_spans.push(pb::ResourceSpans {
            resource: Some(resource),
            scope_spans,
            schema_url,
        });
    }
    Ok(pb::ExportTraceServiceRequest { resource_spans })
}

/// The Struct SDK's `_body_value`: scalars kept, mappings and lists or tuples converted
/// recursively, anything else replaced by its `str()`.
fn normalized_body(
    encoder: &Encoder<'_>,
    body: &Bound<'_, PyAny>,
    depth: usize,
) -> Encoded<AnyValue> {
    let depth = depth.saturating_add(1);
    if depth > MAX_DEPTH {
        return fault("body nested too deeply");
    }
    if body.is_exact_instance_of::<PyString>()
        || body.is_exact_instance_of::<PyBytes>()
        || body.is_exact_instance_of::<PyInt>()
        || body.is_exact_instance_of::<PyBool>()
        || body.is_exact_instance_of::<PyFloat>()
    {
        // `value` counts its own level: this one is already counted.
        return encoder.value(body, depth.saturating_sub(1));
    }
    if body.is_none() {
        return Ok(AnyValue {
            value: Some(Value::StringValue("None".to_owned())),
        });
    }
    if encoder.is_plain_mapping(body) {
        // A dict comprehension, kept in a Python dict: an equal key keeps the first one's position
        // and text and takes the last one's value. Only exact `str`, `int`, `float` and `bool` keys
        // are converted here, whose `str()` runs no code of the app's and returns an exact `str`;
        // any other key refuses the batch before anything of it runs, so Python's two-stage
        // conversion (`_body_value`, then OpenTelemetry's `str()`) handles it once.
        let mut pairs: Vec<KeyValue> = Vec::new();
        let positions = PyDict::new(encoder.py);
        encoder.each_item(body, |key, value| {
            let key = PyString::new(encoder.py, &plain_key(&key)?);
            let value = Some(normalized_body(encoder, &value, depth)?);
            match positions.get_item(&key)? {
                Some(index) => {
                    if let Some(pair) = pairs.get_mut(index.extract::<usize>()?) {
                        pair.value = value;
                    }
                }
                None => {
                    positions.set_item(&key, pairs.len())?;
                    pairs.push(KeyValue {
                        key: key.to_str()?.to_owned(),
                        value,
                        key_strindex: 0,
                    });
                }
            }
            Ok(())
        })?;
        return Ok(AnyValue {
            value: Some(Value::KvlistValue(KeyValueList { values: pairs })),
        });
    }
    if body.is_instance_of::<PyList>() || body.is_instance_of::<PyTuple>() {
        if !body.is_exact_instance_of::<PyList>() && !body.is_exact_instance_of::<PyTuple>() {
            return fault("body needs Python's iteration");
        }
        let mut values = Vec::new();
        for item in body.try_iter()? {
            values.push(normalized_body(encoder, &item?, depth)?);
        }
        return Ok(AnyValue {
            value: Some(Value::ArrayValue(ArrayValue { values })),
        });
    }
    // Anything else becomes its `str()`, which is code of the app's: Python's path runs it once.
    fault("body value needs Python's str()")
}

/// The text of a mapping key whose `str()` runs no code of the app's (an exact `str`, `int`,
/// `float`, `bool` or `None`); any other key refuses the batch before its `str()` runs.
fn plain_key(key: &Bound<'_, PyAny>) -> Encoded<String> {
    if key.is_exact_instance_of::<PyString>() {
        // A key with a lone surrogate fails only after Python's path encoded its value.
        return match key.cast::<PyString>().map_err(PyErr::from)?.to_str() {
            Ok(text) => Ok(text.to_owned()),
            Err(_) => fault("mapping key needs Python's encoding"),
        };
    }
    if key.is_none()
        || key.is_exact_instance_of::<PyInt>()
        || key.is_exact_instance_of::<PyFloat>()
        || key.is_exact_instance_of::<PyBool>()
    {
        return Ok(key.str()?.to_str()?.to_owned());
    }
    fault("mapping key needs Python's str()")
}

fn encode_log(
    encoder: &Encoder<'_>,
    item: &Bound<'_, PyAny>,
    record: &Bound<'_, PyAny>,
) -> Encoded<LogRecord> {
    let py = encoder.py;
    let id = |name: &Bound<'_, PyString>, width: usize| -> Encoded<Vec<u8>> {
        let value = record.getattr(name)?;
        // Checked before comparing, which an `int` subclass may define.
        if !value.is_exact_instance_of::<PyInt>() {
            return fault("id needs Python's conversion");
        }
        if value.extract::<u128>().is_ok_and(|id| id == 0) {
            return Ok(Vec::new());
        }
        if width == 16 {
            id_bytes::<16>(&value)
        } else {
            id_bytes::<8>(&value)
        }
    };
    let body = record.getattr(intern!(py, "body"))?;
    let body = if encoder.normalize_body && !body.is_none() {
        normalized_body(encoder, &body, 0)?
    } else {
        encoder.value(&body, 0)?
    };
    let attributes = record.getattr(intern!(py, "attributes"))?;
    // `ReadableLogRecord.dropped_attributes` reads the attributes' `dropped`, which a subclass
    // may define: checked first.
    encoder.plain_mapping(&attributes)?;
    let dropped_attributes_count = count(&item.getattr(intern!(py, "dropped_attributes"))?)?;
    let severity = record.getattr(intern!(py, "severity_number"))?;
    let severity_number = if severity.is_none() {
        0
    } else {
        i32::try_from(enum_value(&severity, &encoder.types.severity_number)?)
            .map_err(|_| Fault::Refused("severity number".into()))?
    };
    let event_name = match record.getattr_opt(intern!(py, "event_name"))? {
        Some(name) => optional_string(&name)?,
        None => String::new(),
    };
    Ok(LogRecord {
        time_unix_nano: optional_u64(&record.getattr(intern!(py, "timestamp"))?)?,
        observed_time_unix_nano: optional_u64(&record.getattr(intern!(py, "observed_timestamp"))?)?,
        severity_number,
        severity_text: optional_string(&record.getattr(intern!(py, "severity_text"))?)?,
        body: Some(body),
        attributes: encoder.attributes(&attributes, None, true)?,
        dropped_attributes_count,
        flags: log_flags(encoder, &record.getattr(intern!(py, "trace_flags"))?)?,
        trace_id: id(intern!(py, "trace_id"), 16)?,
        span_id: id(intern!(py, "span_id"), 8)?,
        event_name,
    })
}

/// `int(record.trace_flags)` for an exact `int` or OpenTelemetry's `TraceFlags`; any other type
/// may define `__int__`, which Python's path runs once.
fn log_flags(encoder: &Encoder<'_>, flags: &Bound<'_, PyAny>) -> Encoded<u32> {
    if !flags.is_exact_instance_of::<PyInt>() && !flags.get_type().is(&encoder.types.trace_flags) {
        return fault("trace flags need Python's conversion");
    }
    Ok(flags.extract::<u32>()?)
}

fn encode_logs_request<'py>(
    encoder: &Encoder<'py>,
    batch: &Bound<'py, PyAny>,
    extra: Option<&Bound<'py, PyDict>>,
) -> Encoded<ExportLogsServiceRequest> {
    let py = encoder.py;
    let mut groups = Groups::new(py);
    plain_batch(batch)?;
    for item in batch.try_iter()? {
        let item = item?;
        // Only OpenTelemetry's own wrapper and record classes (and the exact `record_types` the
        // caller names) are read: a subclass may define getters Python's path reads instead.
        if !item.get_type().is(&encoder.types.readable_log_record) {
            return fault("log record needs Python's reads");
        }
        let record = item.getattr(intern!(py, "log_record"))?;
        let record_type = record.get_type();
        if !record_type.is(&encoder.types.log_record)
            && !encoder
                .record_types
                .iter()
                .any(|class| record_type.is(class))
        {
            return fault("log record needs Python's reads");
        }
        let resource = item.getattr(intern!(py, "resource"))?;
        let scope = item.getattr(intern!(py, "instrumentation_scope"))?;
        encoder.plain_holders(&resource, &scope)?;
        let encoded = encode_log(encoder, &item, &record)?;
        groups.push(resource, |r| encoder.resource_key(r, extra), scope, encoded)?;
    }
    let mut resource_logs = Vec::with_capacity(groups.resources.len());
    for (resource, scopes) in groups.resources {
        let (resource, schema_url) = encoder.resource(&resource, extra)?;
        let mut scope_logs = Vec::with_capacity(scopes.len());
        for (scope, log_records) in scopes {
            let (scope, schema_url) = encoder.scope(scope.as_ref())?;
            scope_logs.push(ScopeLogs {
                scope: Some(scope),
                log_records,
                schema_url,
            });
        }
        resource_logs.push(ResourceLogs {
            resource: Some(resource),
            scope_logs,
            schema_url,
        });
    }
    Ok(ExportLogsServiceRequest { resource_logs })
}

fn finish<'py, M: Message>(
    py: Python<'py>,
    built: Result<Encoded<M>, struct_capture_core::CaptureFault>,
) -> PyResult<Bound<'py, PyBytes>> {
    let message = match built {
        Ok(Ok(message)) => message,
        Ok(Err(Fault::Python(error)))
            if !error.is_instance_of::<pyo3::exceptions::PyException>(py) =>
        {
            return Err(error)
        }
        Ok(Err(Fault::Python(error))) => {
            return Err(PyValueError::new_err(format!("python error: {error}")))
        }
        Ok(Err(Fault::Refused(reason))) => return Err(PyValueError::new_err(reason)),
        Err(_) => return Err(PyValueError::new_err("encoder fault")),
    };
    let bytes = py
        .detach(|| guard::contain(|| message.encode_to_vec()))
        .map_err(|_| PyValueError::new_err("encoder fault"))?;
    Ok(PyBytes::new(py, &bytes))
}

/// The OTLP `ExportTraceServiceRequest` bytes for `spans`, as `encode_spans(spans)`
/// serializes them. `extra_resource_attributes` adds the keys each resource lacks, before its
/// own; `redact` lists lowercase key patterns whose span and event attribute values become
/// `[REDACTED]`. Raises `ValueError` when a span can't be encoded.
#[pyfunction]
#[pyo3(signature = (spans, *, extra_resource_attributes=None, redact=None))]
pub(crate) fn encode_otlp_spans<'py>(
    py: Python<'py>,
    spans: &Bound<'py, PyAny>,
    extra_resource_attributes: Option<&Bound<'py, PyDict>>,
    redact: Option<Vec<String>>,
) -> PyResult<Bound<'py, PyBytes>> {
    let built = guard::contain(|| {
        let encoder = Encoder::new(py, redact, false, Vec::new())?;
        encode_spans_request(&encoder, spans, extra_resource_attributes)
    });
    finish(py, built)
}

/// The OTLP `ExportLogsServiceRequest` bytes for `batch` (`ReadableLogRecord` items), as
/// `encode_logs(batch)` serializes them. `normalize_body` applies the Struct SDK's body
/// normalization; `record_types` names `LogRecord` subclasses of the caller's own that define
/// nothing, read like `LogRecord`; the other options are `encode_otlp_spans`'s.
#[pyfunction]
#[pyo3(signature = (batch, *, extra_resource_attributes=None, redact=None, normalize_body=false, record_types=None))]
pub(crate) fn encode_otlp_logs<'py>(
    py: Python<'py>,
    batch: &Bound<'py, PyAny>,
    extra_resource_attributes: Option<&Bound<'py, PyDict>>,
    redact: Option<Vec<String>>,
    normalize_body: bool,
    record_types: Option<Vec<Bound<'py, PyType>>>,
) -> PyResult<Bound<'py, PyBytes>> {
    let built = guard::contain(|| {
        let encoder = Encoder::new(py, redact, normalize_body, record_types.unwrap_or_default())?;
        encode_logs_request(&encoder, batch, extra_resource_attributes)
    });
    finish(py, built)
}
