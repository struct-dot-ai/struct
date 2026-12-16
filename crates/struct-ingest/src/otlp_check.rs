//! Decode-only check of an OTLP request body.
//!
//! Ingest acknowledges a request once it is on the queue, so a body the
//! collector cannot read would be accepted and then dropped. This check
//! rejects such bodies with 400 before they reach the queue. It reads the
//! body and builds nothing: no message tree, no copies, nothing rewritten.
//!
//! It is deliberately no stricter than the collector's decoder, so a body
//! the collector accepts today is never refused here:
//!
//! - Protobuf is walked as wire format against the OTLP message layout. Tags,
//!   lengths and nesting must be well formed, and every field that holds an
//!   OTLP message must hold a valid one. String fields are not checked for
//!   UTF-8, because the collector stores invalid UTF-8 as is. Unknown fields
//!   are skipped, as protobuf requires, including well-formed unknown groups.
//!   An empty body is a valid, empty request.
//! - JSON must start with one object, or `null` (an empty request). Every
//!   `resourceSpans`/`resource_spans` member (`resourceMetrics`,
//!   `resourceLogs` for the other signals) must be an array or null; repeated
//!   members are allowed and each is checked. Input after that first value is
//!   ignored, and strings are not checked for UTF-8, as in the collector.
//!   Deeper JSON shapes are left to the collector.
//!
//! Each of these choices was checked against otelcol-contrib 0.161.0's
//! OTLP/HTTP receiver (see `collector_0_161_*` tests).
//!
//! Anything that gets past this and still fails in the collector is skipped
//! and counted there.

use std::fmt;

use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};

/// The OTLP signal a request carries, from its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Signal {
    Traces,
    Metrics,
    Logs,
}

impl Signal {
    pub fn from_path(path: &str) -> Option<Self> {
        match path {
            "/v1/traces" => Some(Self::Traces),
            "/v1/metrics" => Some(Self::Metrics),
            "/v1/logs" => Some(Self::Logs),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Traces => "traces",
            Self::Metrics => "metrics",
            Self::Logs => "logs",
        }
    }

    /// The request path that carries this signal; `from_path` reverses it.
    pub fn path(self) -> &'static str {
        match self {
            Self::Traces => "/v1/traces",
            Self::Metrics => "/v1/metrics",
            Self::Logs => "/v1/logs",
        }
    }
}

/// How the body is encoded, from its Content-Type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    Protobuf,
    Json,
}

impl Encoding {
    pub fn from_content_type(content_type: &str) -> Option<Self> {
        if content_type.contains("application/x-protobuf") {
            Some(Self::Protobuf)
        } else if content_type.contains("application/json") {
            Some(Self::Json)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Protobuf => "proto",
            Self::Json => "json",
        }
    }
}

/// Why a body was refused. The message is returned to the sender.
#[derive(Debug, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

/// Checks a body and, for protobuf, counts its records on the way: the spans, log records or
/// metric data points it holds, which ingest puts on the queued record for the usage meter
/// (`x-struct-record-count`). The walk already visits every one of them, so counting adds no
/// pass over the body and refuses nothing more. `None` for JSON, which is checked at its top
/// level only.
pub fn check(signal: Signal, encoding: Encoding, body: &[u8]) -> Result<Option<u64>, Malformed> {
    match encoding {
        Encoding::Protobuf => {
            let root = match signal {
                Signal::Traces => Msg::ExportTraces,
                Signal::Metrics => Msg::ExportMetrics,
                Signal::Logs => Msg::ExportLogs,
            };
            let mut records = 0;
            walk(root, body, 0, &mut records)
                .map(|()| Some(records))
                .map_err(|_| Malformed("Request body is not a valid OTLP protobuf message"))
        }
        Encoding::Json => check_json(signal, body).map(|()| None),
    }
}

// ── Protobuf ──

/// The OTLP messages whose fields can hold other messages. Only those fields
/// are listed in `child`; every other field is a scalar, string or bytes and
/// is skipped by its wire type.
#[derive(Clone, Copy, Debug)]
enum Msg {
    ExportTraces,
    ExportMetrics,
    ExportLogs,
    ResourceSpans,
    ResourceMetrics,
    ResourceLogs,
    Resource,
    EntityRef,
    ScopeSpans,
    ScopeMetrics,
    ScopeLogs,
    Scope,
    KeyValue,
    AnyValue,
    ArrayValue,
    KeyValueList,
    Span,
    SpanEvent,
    SpanLink,
    Status,
    Metric,
    Gauge,
    Sum,
    Histogram,
    ExponentialHistogram,
    Summary,
    NumberDataPoint,
    HistogramDataPoint,
    ExponentialHistogramDataPoint,
    Buckets,
    SummaryDataPoint,
    ValueAtQuantile,
    Exemplar,
    LogRecord,
}

impl Msg {
    /// Whether this message is one record of its signal: a span, a log record or a metric data
    /// point of any kind. These are what `check` counts.
    fn is_record(self) -> bool {
        matches!(
            self,
            Msg::Span
                | Msg::LogRecord
                | Msg::NumberDataPoint
                | Msg::HistogramDataPoint
                | Msg::ExponentialHistogramDataPoint
                | Msg::SummaryDataPoint
        )
    }
}

/// The message type of field `field` in `msg`, if that field holds a message.
/// Field numbers are from opentelemetry-proto v1.
fn child(msg: Msg, field: u64) -> Option<Msg> {
    use Msg::*;
    Some(match (msg, field) {
        (ExportTraces, 1) => ResourceSpans,
        (ExportMetrics, 1) => ResourceMetrics,
        (ExportLogs, 1) => ResourceLogs,
        (ResourceSpans, 1) | (ResourceMetrics, 1) | (ResourceLogs, 1) => Resource,
        (ResourceSpans, 2) => ScopeSpans,
        (ResourceMetrics, 2) => ScopeMetrics,
        (ResourceLogs, 2) => ScopeLogs,
        (Resource, 1) => KeyValue,
        (Resource, 3) => EntityRef,
        (ScopeSpans, 1) | (ScopeMetrics, 1) | (ScopeLogs, 1) => Scope,
        (ScopeSpans, 2) => Span,
        (ScopeMetrics, 2) => Metric,
        (ScopeLogs, 2) => LogRecord,
        (Scope, 3) => KeyValue,
        (KeyValue, 2) => AnyValue,
        (AnyValue, 5) => ArrayValue,
        (AnyValue, 6) => KeyValueList,
        (ArrayValue, 1) => AnyValue,
        (KeyValueList, 1) => KeyValue,
        (Span, 9) => KeyValue,
        (Span, 11) => SpanEvent,
        (Span, 13) => SpanLink,
        (Span, 15) => Status,
        (SpanEvent, 3) | (SpanLink, 4) => KeyValue,
        (Metric, 5) => Gauge,
        (Metric, 7) => Sum,
        (Metric, 9) => Histogram,
        (Metric, 10) => ExponentialHistogram,
        (Metric, 11) => Summary,
        (Metric, 12) => KeyValue,
        (Gauge, 1) | (Sum, 1) => NumberDataPoint,
        (Histogram, 1) => HistogramDataPoint,
        (ExponentialHistogram, 1) => ExponentialHistogramDataPoint,
        (Summary, 1) => SummaryDataPoint,
        (NumberDataPoint, 7) => KeyValue,
        (NumberDataPoint, 5) => Exemplar,
        (HistogramDataPoint, 9) => KeyValue,
        (HistogramDataPoint, 8) => Exemplar,
        (ExponentialHistogramDataPoint, 1) => KeyValue,
        (ExponentialHistogramDataPoint, 8) | (ExponentialHistogramDataPoint, 9) => Buckets,
        (ExponentialHistogramDataPoint, 11) => Exemplar,
        (SummaryDataPoint, 7) => KeyValue,
        (SummaryDataPoint, 6) => ValueAtQuantile,
        (Exemplar, 7) => KeyValue,
        (LogRecord, 5) => AnyValue,
        (LogRecord, 6) => KeyValue,
        _ => return None,
    })
}

/// Messages nested deeper than this (only `AnyValue` arrays and maps can be)
/// are still bounds-checked but not walked, so a deep value never refuses a
/// body the collector would take.
const MAX_DEPTH: usize = 64;

struct WireError;

const WIRE_VARINT: u64 = 0;
const WIRE_I64: u64 = 1;
const WIRE_LEN: u64 = 2;
const WIRE_START_GROUP: u64 = 3;
const WIRE_END_GROUP: u64 = 4;
const WIRE_I32: u64 = 5;
const MAX_FIELD: u64 = (1 << 29) - 1;

/// Walks `buf` as a `msg` and adds the records under it to `records` (`Msg::is_record`). Every
/// occurrence on the wire counts: a `Metric` that encodes more than one of its `data` members
/// is counted for all of them, though protobuf keeps only the last. Records sit at most five
/// messages deep, well below `MAX_DEPTH`, so none is ever left uncounted for depth.
fn walk(msg: Msg, mut buf: &[u8], depth: usize, records: &mut u64) -> Result<(), WireError> {
    while !buf.is_empty() {
        let key = read_varint(&mut buf)?;
        let field = key >> 3;
        if field == 0 || field > MAX_FIELD {
            return Err(WireError);
        }
        // A message-typed field must be length-delimited.
        if key & 7 != WIRE_LEN && child(msg, field).is_some() {
            return Err(WireError);
        }
        match key & 7 {
            WIRE_LEN => {
                let value = read_len(&mut buf)?;
                if let Some(inner) = child(msg, field) {
                    if inner.is_record() {
                        *records += 1;
                    }
                    if depth < MAX_DEPTH {
                        walk(inner, value, depth + 1, records)?;
                    }
                }
            }
            // An unknown field sent as a group (OTLP defines none) is skipped,
            // as the collector does.
            WIRE_START_GROUP => skip_group(&mut buf, field)?,
            wire => skip_scalar(&mut buf, wire)?,
        }
    }
    Ok(())
}

/// Skips a varint, fixed64 or fixed32 value. An end-group tag outside a group,
/// and the undefined wire types 6 and 7, are malformed.
fn skip_scalar(buf: &mut &[u8], wire: u64) -> Result<(), WireError> {
    match wire {
        WIRE_VARINT => read_varint(buf).map(drop),
        WIRE_I64 => buf.get(8..).map(|rest| *buf = rest).ok_or(WireError),
        WIRE_I32 => buf.get(4..).map(|rest| *buf = rest).ok_or(WireError),
        _ => Err(WireError),
    }
}

fn read_len<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8], WireError> {
    let len = usize::try_from(read_varint(buf)?).map_err(|_| WireError)?;
    let (value, rest) = buf.split_at_checked(len).ok_or(WireError)?;
    *buf = rest;
    Ok(value)
}

/// Groups opened inside an unknown group, at most. The collector refuses even
/// one nested group, so a limit here never refuses what it accepts, and it
/// bounds the stack below.
const MAX_GROUP_DEPTH: usize = 16;

/// Skips an unknown group after its start tag: everything up to the matching
/// end tag. Iterative, with nesting bounded by `MAX_GROUP_DEPTH`.
fn skip_group(buf: &mut &[u8], field: u64) -> Result<(), WireError> {
    let mut open = [0u64; MAX_GROUP_DEPTH + 1];
    open[0] = field;
    let mut depth = 1;
    while depth > 0 {
        let key = read_varint(buf)?;
        let inner = key >> 3;
        if inner == 0 || inner > MAX_FIELD {
            return Err(WireError);
        }
        match key & 7 {
            WIRE_LEN => {
                read_len(buf)?;
            }
            WIRE_START_GROUP if depth <= MAX_GROUP_DEPTH => {
                open[depth] = inner;
                depth += 1;
            }
            WIRE_END_GROUP if open[depth - 1] == inner => depth -= 1,
            WIRE_START_GROUP | WIRE_END_GROUP => return Err(WireError),
            wire => skip_scalar(buf, wire)?,
        }
    }
    Ok(())
}

fn read_varint(buf: &mut &[u8]) -> Result<u64, WireError> {
    let mut value = 0u64;
    for i in 0..10 {
        let (&byte, rest) = buf.split_first().ok_or(WireError)?;
        *buf = rest;
        value |= u64::from(byte & 0x7f) << (7 * i);
        if byte < 0x80 {
            return Ok(value);
        }
    }
    Err(WireError)
}

// ── JSON ──

/// The member that holds a request's resources, under the two names the
/// collector reads. Other members, including differently cased ones, are
/// ignored as unknown, as the collector does.
fn resource_keys(signal: Signal) -> [&'static [u8]; 2] {
    match signal {
        Signal::Traces => [b"resourceSpans", b"resource_spans"],
        Signal::Metrics => [b"resourceMetrics", b"resource_metrics"],
        Signal::Logs => [b"resourceLogs", b"resource_logs"],
    }
}

fn check_json(signal: Signal, body: &[u8]) -> Result<(), Malformed> {
    // Reads the first JSON value only and never calls `end()`: the collector
    // also stops after the first value and ignores what follows it.
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    RequestSeed(signal)
        .deserialize(&mut deserializer)
        .map_err(|_| Malformed("Request body is not a valid OTLP JSON object"))
}

/// The top-level value: an object, or `null` for an empty request.
struct RequestSeed(Signal);

impl<'de> DeserializeSeed<'de> for RequestSeed {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for RequestSeed {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("an OTLP request object or null")
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let keys = resource_keys(self.0);
        while let Some(RawKey(key)) = map.next_key()? {
            if keys.contains(&key.as_slice()) {
                // Every occurrence: a repeated member is appended by the
                // collector, so a malformed one anywhere fails there.
                map.next_value::<Option<Vec<IgnoredAny>>>()?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

/// A member name as bytes, so a name with invalid UTF-8 is compared rather
/// than refused.
struct RawKey(Vec<u8>);

impl<'de> de::Deserialize<'de> for RawKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> Visitor<'de> for KeyVisitor {
            type Value = RawKey;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a member name")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<RawKey, E> {
                Ok(RawKey(v.as_bytes().to_vec()))
            }

            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<RawKey, E> {
                Ok(RawKey(v.to_vec()))
            }
        }
        deserializer.deserialize_bytes(KeyVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::{
        any_value, AnyValue, ArrayValue, KeyValue, KeyValueList,
    };
    use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use opentelemetry_proto::tonic::metrics::v1::{
        exponential_histogram_data_point::Buckets, metric, number_data_point, Exemplar,
        ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram, HistogramDataPoint,
        Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum, Summary, SummaryDataPoint,
    };
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use opentelemetry_proto::tonic::trace::v1::{span, ResourceSpans, ScopeSpans, Span, Status};
    use prost::Message;

    fn kv(key: &str, value: any_value::Value) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue { value: Some(value) }),
            ..Default::default()
        }
    }

    fn attrs() -> Vec<KeyValue> {
        vec![
            kv("s", any_value::Value::StringValue("v".into())),
            kv("i", any_value::Value::IntValue(-7)),
            kv("d", any_value::Value::DoubleValue(1.5)),
            kv("b", any_value::Value::BoolValue(true)),
            kv("bytes", any_value::Value::BytesValue(vec![0, 1, 2])),
            kv(
                "arr",
                any_value::Value::ArrayValue(ArrayValue {
                    values: vec![AnyValue {
                        value: Some(any_value::Value::KvlistValue(KeyValueList {
                            values: vec![kv("nested", any_value::Value::StringValue("x".into()))],
                        })),
                    }],
                }),
            ),
        ]
    }

    fn resource() -> Option<Resource> {
        Some(Resource {
            attributes: attrs(),
            ..Default::default()
        })
    }

    fn traces() -> Vec<u8> {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: resource(),
                scope_spans: vec![ScopeSpans {
                    spans: vec![Span {
                        trace_id: vec![1; 16],
                        span_id: vec![2; 8],
                        name: "span".into(),
                        start_time_unix_nano: 1,
                        end_time_unix_nano: 2,
                        attributes: attrs(),
                        events: vec![span::Event {
                            name: "event".into(),
                            attributes: attrs(),
                            ..Default::default()
                        }],
                        links: vec![span::Link {
                            trace_id: vec![3; 16],
                            attributes: attrs(),
                            ..Default::default()
                        }],
                        status: Some(Status {
                            message: "oops".into(),
                            code: 2,
                        }),
                        flags: 1,
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                schema_url: "https://schema".into(),
            }],
        }
        .encode_to_vec()
    }

    fn metrics() -> Vec<u8> {
        let number = NumberDataPoint {
            attributes: attrs(),
            time_unix_nano: 5,
            exemplars: vec![Exemplar {
                filtered_attributes: attrs(),
                value: Some(
                    opentelemetry_proto::tonic::metrics::v1::exemplar::Value::AsDouble(1.0),
                ),
                ..Default::default()
            }],
            value: Some(number_data_point::Value::AsInt(3)),
            ..Default::default()
        };
        let metric = |name: &str, data| Metric {
            name: name.into(),
            data: Some(data),
            metadata: attrs(),
            ..Default::default()
        };
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: resource(),
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![
                        metric("g", metric::Data::Gauge(Gauge { data_points: vec![number.clone()] })),
                        metric(
                            "s",
                            metric::Data::Sum(Sum {
                                data_points: vec![number],
                                aggregation_temporality: 2,
                                is_monotonic: true,
                            }),
                        ),
                        metric(
                            "h",
                            metric::Data::Histogram(Histogram {
                                data_points: vec![HistogramDataPoint {
                                    attributes: attrs(),
                                    count: 3,
                                    sum: Some(6.0),
                                    bucket_counts: vec![1, 2, 0],
                                    explicit_bounds: vec![1.0, 5.0],
                                    min: Some(0.5),
                                    max: Some(4.0),
                                    ..Default::default()
                                }],
                                aggregation_temporality: 1,
                            }),
                        ),
                        metric(
                            "e",
                            metric::Data::ExponentialHistogram(ExponentialHistogram {
                                data_points: vec![ExponentialHistogramDataPoint {
                                    attributes: attrs(),
                                    count: 2,
                                    scale: -1,
                                    positive: Some(Buckets {
                                        offset: -2,
                                        bucket_counts: vec![1, 1],
                                    }),
                                    negative: Some(Buckets::default()),
                                    ..Default::default()
                                }],
                                aggregation_temporality: 1,
                            }),
                        ),
                        metric(
                            "q",
                            metric::Data::Summary(Summary {
                                data_points: vec![SummaryDataPoint {
                                    attributes: attrs(),
                                    count: 4,
                                    sum: 10.0,
                                    quantile_values: vec![
                                        opentelemetry_proto::tonic::metrics::v1::summary_data_point::ValueAtQuantile {
                                            quantile: 0.5,
                                            value: 2.0,
                                        },
                                    ],
                                    ..Default::default()
                                }],
                            }),
                        ),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
        .encode_to_vec()
    }

    fn logs() -> Vec<u8> {
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: resource(),
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        time_unix_nano: 1,
                        severity_number: 9,
                        severity_text: "INFO".into(),
                        body: Some(AnyValue {
                            value: Some(any_value::Value::StringValue("hello".into())),
                        }),
                        attributes: attrs(),
                        trace_id: vec![1; 16],
                        event_name: "evt".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
        .encode_to_vec()
    }

    fn proto(signal: Signal, body: &[u8]) -> Result<(), Malformed> {
        check(signal, Encoding::Protobuf, body).map(drop)
    }

    /// The records `check` counts in a protobuf body that passes.
    fn records(signal: Signal, body: &[u8]) -> Option<u64> {
        check(signal, Encoding::Protobuf, body).expect("a valid body")
    }

    #[test]
    fn a_protobuf_body_is_counted_by_its_records() {
        // One span (its event and link are not records), one data point of each of the five
        // kinds, one log record.
        assert_eq!(records(Signal::Traces, &traces()), Some(1));
        assert_eq!(records(Signal::Metrics, &metrics()), Some(5));
        assert_eq!(records(Signal::Logs, &logs()), Some(1));
        assert_eq!(
            records(Signal::Traces, b""),
            Some(0),
            "an empty request holds no records"
        );
    }

    #[test]
    fn records_are_counted_across_resources_and_scopes() {
        let span = |name: &str| Span {
            name: name.into(),
            ..Default::default()
        };
        let scope = |spans| ScopeSpans {
            spans,
            ..Default::default()
        };
        let body = ExportTraceServiceRequest {
            resource_spans: vec![
                ResourceSpans {
                    scope_spans: vec![scope(vec![span("a"), span("b")]), scope(vec![span("c")])],
                    ..Default::default()
                },
                ResourceSpans {
                    scope_spans: vec![scope(vec![]), scope(vec![span("d")])],
                    ..Default::default()
                },
            ],
        }
        .encode_to_vec();
        assert_eq!(records(Signal::Traces, &body), Some(4));

        let point = NumberDataPoint::default();
        let body = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![Metric {
                        name: "g".into(),
                        data: Some(metric::Data::Gauge(Gauge {
                            data_points: vec![point.clone(), point.clone(), point],
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
        .encode_to_vec();
        assert_eq!(
            records(Signal::Metrics, &body),
            Some(3),
            "data points are counted, not metrics"
        );
    }

    #[test]
    fn every_data_member_a_metric_carries_is_counted() {
        // A length-delimited field: its tag (field numbers here are under 16) and its length.
        fn field(number: u8, bytes: &[u8]) -> Vec<u8> {
            let mut out = vec![(number << 3) | 2];
            let mut len = bytes.len();
            while len >= 0x80 {
                out.push((len as u8 & 0x7f) | 0x80);
                len >>= 7;
            }
            out.push(len as u8);
            out.extend_from_slice(bytes);
            out
        }
        let point = NumberDataPoint::default();
        let gauge = Metric {
            name: "g".into(),
            data: Some(metric::Data::Gauge(Gauge {
                data_points: vec![point.clone()],
            })),
            ..Default::default()
        };
        let sum = Metric {
            data: Some(metric::Data::Sum(Sum {
                data_points: vec![point.clone(), point],
                ..Default::default()
            })),
            ..Default::default()
        };
        // One `Metric` that carries a one-point gauge and then a two-point sum: protobuf keeps
        // only the sum, but the count is of the wire.
        let mut both = gauge.encode_to_vec();
        both.extend(sum.encode_to_vec());
        assert_eq!(Metric::decode(both.as_slice()).unwrap().data, sum.data);
        // resource_metrics (1), scope_metrics (2), metrics (2).
        let body = field(1, &field(2, &field(2, &both)));
        assert_eq!(records(Signal::Metrics, &body), Some(3));
    }

    #[test]
    fn a_json_body_is_not_counted() {
        assert_eq!(
            check(
                Signal::Traces,
                Encoding::Json,
                br#"{"resourceSpans": [{"scopeSpans": [{"spans": [{"name": "a"}]}]}]}"#
            ),
            Ok(None)
        );
    }

    #[test]
    fn real_requests_of_every_signal_pass() {
        assert_eq!(proto(Signal::Traces, &traces()), Ok(()));
        assert_eq!(proto(Signal::Metrics, &metrics()), Ok(()));
        assert_eq!(proto(Signal::Logs, &logs()), Ok(()));
        assert_eq!(
            proto(Signal::Traces, b""),
            Ok(()),
            "an empty request is valid"
        );
    }

    #[test]
    fn every_truncation_of_a_real_request_fails() {
        // Cutting a message anywhere inside a length-delimited field leaves a
        // length that runs past the end of its parent.
        for (signal, body) in [
            (Signal::Traces, traces()),
            (Signal::Metrics, metrics()),
            (Signal::Logs, logs()),
        ] {
            let failures = (1..body.len())
                .filter(|&n| proto(signal, &body[..n]).is_err())
                .count();
            // A cut that lands exactly between two top-level resources is
            // itself a valid, shorter request; there is one resource here.
            assert_eq!(failures, body.len() - 1, "{signal:?}");
        }
    }

    #[test]
    fn invalid_utf8_in_a_string_field_passes() {
        // The collector stores invalid UTF-8 as is, so ingest must not refuse it.
        let body = traces();
        let at = body.windows(4).position(|w| w == b"span").unwrap();
        let mut bad = body.clone();
        bad[at..at + 4].copy_from_slice(&[0xff, 0xfe, 0xfd, 0xfc]);
        assert_eq!(proto(Signal::Traces, &bad), Ok(()));
    }

    #[test]
    fn garbage_and_wrong_shapes_fail() {
        assert!(proto(Signal::Traces, b"\x0a\xff\xff\xff\xff\x0fnot-otlp").is_err());
        assert!(proto(Signal::Traces, b"{\"resourceSpans\": []}").is_err());
        assert!(
            proto(Signal::Traces, &[0u8; 64]).is_err(),
            "field number 0 is invalid"
        );
        // Field 1 of the request is a message; as a varint it is malformed.
        assert!(proto(Signal::Traces, &[0x08, 0x01]).is_err());
        // A group on a message-typed field (field 1, wire type 3).
        assert!(proto(Signal::Traces, &[0x0b, 0x0c]).is_err());
        // A varint longer than ten bytes.
        assert!(proto(
            Signal::Traces,
            &[0x10, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01]
        )
        .is_err());
    }

    #[test]
    fn a_bad_nested_message_fails() {
        // A resource_spans entry whose body is not a ResourceSpans message.
        let body = [0x0a, 0x03, 0x08, 0xff, 0xff];
        assert!(proto(Signal::Traces, &body).is_err());
        // The same bytes inside a string field (trace_state, field 3 of a
        // span) are just bytes and pass.
        let span = [0x1a, 0x03, 0x08, 0xff, 0xff];
        let scope_spans = [&[0x12, span.len() as u8][..], &span].concat();
        let resource_spans = [&[0x12, scope_spans.len() as u8][..], &scope_spans].concat();
        let request = [&[0x0a, resource_spans.len() as u8][..], &resource_spans].concat();
        assert_eq!(proto(Signal::Traces, &request), Ok(()));
    }

    #[test]
    fn unknown_fields_are_skipped() {
        let mut body = traces();
        // Field 15, varint 1; field 16, 3 bytes.
        body.extend_from_slice(&[0x78, 0x01, 0x82, 0x01, 0x03, b'a', b'b', b'c']);
        assert_eq!(proto(Signal::Traces, &body), Ok(()));
    }

    #[test]
    fn deep_any_values_are_not_refused() {
        let mut value = AnyValue {
            value: Some(any_value::Value::StringValue("leaf".into())),
        };
        for _ in 0..200 {
            value = AnyValue {
                value: Some(any_value::Value::ArrayValue(ArrayValue {
                    values: vec![value],
                })),
            };
        }
        let body = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        body: Some(value),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
        .encode_to_vec();
        assert_eq!(proto(Signal::Logs, &body), Ok(()));
    }

    #[test]
    fn json_bodies() {
        let json = |signal, body: &str| check(signal, Encoding::Json, body.as_bytes()).map(drop);
        assert_eq!(json(Signal::Traces, r#"{"resourceSpans": []}"#), Ok(()));
        assert_eq!(
            json(Signal::Traces, r#"{"resource_spans": [{"x": 1}]}"#),
            Ok(())
        );
        assert_eq!(
            json(Signal::Metrics, r#"{"resourceMetrics": null}"#),
            Ok(())
        );
        assert_eq!(
            json(Signal::Logs, r#"{"resourceLogs": [], "other": {"a": [1]}}"#),
            Ok(())
        );
        assert_eq!(
            json(Signal::Traces, "{}"),
            Ok(()),
            "the collector accepts an empty object"
        );
        assert_eq!(
            json(Signal::Traces, r#"{"foo": 1}"#),
            Ok(()),
            "unknown members are ignored"
        );
        // What the collector refuses.
        assert!(json(Signal::Traces, r#"{"resourceSpans": 5}"#).is_err());
        assert!(json(Signal::Traces, "[1, 2]").is_err());
        assert!(json(Signal::Traces, r#"{"resourceSpans": ["#).is_err());
        assert!(json(Signal::Traces, "").is_err());
        assert!(json(Signal::Logs, "not json").is_err());
    }

    /// Protobuf bodies, with what otelcol-contrib 0.161.0's OTLP/HTTP traces
    /// receiver answered for each (probed 2026-10-28). Ingest must accept
    /// everything it accepted; refusing more of what it refused is optional.
    #[test]
    fn collector_0_161_protobuf_groups() {
        let accepted: &[&[u8]] = &[
            // An unknown empty group (field 2), then an empty resource_spans.
            &[0x13, 0x14, 0x0a, 0x00],
        ];
        for body in accepted {
            assert_eq!(proto(Signal::Traces, body), Ok(()), "{body:02x?}");
        }
        let refused: &[&[u8]] = &[
            &[0x13, 0x1c], // group closed with another field's end tag
            &[0x13],       // group never closed
            &[0x14],       // stray end-group tag
            &[0x0b, 0x0c], // group on resource_spans, a message field
        ];
        for body in refused {
            assert!(proto(Signal::Traces, body).is_err(), "{body:02x?}");
        }
        // The collector refused a nested group; ingest skips it, which only
        // means the collector drops and counts that record instead.
        assert_eq!(
            proto(Signal::Traces, &[0x13, 0x1b, 0x1c, 0x08, 0x01, 0x14]),
            Ok(())
        );
        // Nesting past MAX_GROUP_DEPTH is refused, which bounds the skip.
        let deep: Vec<u8> = std::iter::repeat_n(0x13, MAX_GROUP_DEPTH + 2).collect();
        assert!(proto(Signal::Traces, &deep).is_err());
    }

    /// JSON bodies, with what otelcol-contrib 0.161.0's OTLP/HTTP traces
    /// receiver answered for each (probed 2026-10-28).
    #[test]
    fn collector_0_161_json() {
        let accepted: &[&[u8]] = &[
            br#"{"resourceSpans":[],"resource_spans":[]}"#,
            br#"{"resourceSpans":[],"resourceSpans":[]}"#,
            b"null",
            b"{} trailing",
            b"{} {}",
            br#"{"ResourceSpans":5}"#,
            br#"{"resourcespans":5}"#,
            b"{\"foo\":\"\xff\xfe\"}",
        ];
        for body in accepted {
            assert_eq!(
                check(Signal::Traces, Encoding::Json, body),
                Ok(None),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        let refused: &[&[u8]] = &[
            br#"{"resourceSpans":[],"resourceSpans":5}"#,
            b"[[]]",
            b"[null]",
            b"5",
            br#""x""#,
            b"true",
            b"",
            b"   ",
            br#"{"foo": [}"#,
            br#"{"resourceSpans":{}}"#,
            br#"{"resourceSpans":true}"#,
            br#"{"resourceSpans":"x"}"#,
        ];
        for body in refused {
            assert!(
                check(Signal::Traces, Encoding::Json, body).is_err(),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        // The collector refused `{"resourceSpans":[5]}` (a resource must be an
        // object); ingest leaves array elements to the collector.
        assert_eq!(
            check(Signal::Traces, Encoding::Json, br#"{"resourceSpans":[5]}"#),
            Ok(None)
        );
    }
}
