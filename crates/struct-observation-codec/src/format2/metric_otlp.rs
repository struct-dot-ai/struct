//! Rebuilds checked format 2 metric points into OTLP metrics requests, each within a byte cap.
//!
//! As for logs: each request is measured with the code that writes it before it is allocated,
//! the cuts depend only on the inputs (a replay writes the same bytes), and a point whose rebuilt
//! size alone is over the cap is left out and reported. Each point is its own `Metric` (name,
//! unit, one data point): the collector writes one row per data point either way, and a point's
//! size then does not depend on its neighbours.
//!
//! Counters, up-down counters and gauges keep today's rows: the definition's lowercase name and
//! unit, no description, delta counters, cumulative up-down counters and gauges, gauges with no
//! start time (as OpenTelemetry's Python SDK sends them), and no exemplars. A histogram changes
//! from today's explicit buckets to OpenTelemetry's base-2 exponential histogram (delta), with no
//! bucket bounds. An Observation's points go
//! under the batch's scope; the built-in self-metrics go under [`super::metrics::SCOPE_NAME`],
//! the former private meter's scope, so a request has up to two `ScopeMetrics`.

use std::ops::Range;

use super::logs::{attribute_view, header_digest, resource_len, scope_view_len, write_scope};
use super::parse::{Entry, Header};
use super::record::{
    check_point, DecodedAggregate, DecodedBuckets, DecodedExponentialHistogram, DecodedMetricPoint,
};
use super::{metrics, RecordKind, OVERFLOW_ATTRIBUTE};
use crate::decode::{
    attribute, bytes_field, delimited_len, fixed64_field, message_len, tag, varint, Count, Out,
    BYTES, FIXED64, RESOURCE_ATTRIBUTES, VARINT,
};
use crate::wire::{varint_len, zigzag};
use crate::{DecodeError, FieldValue, Instrument, MetricDefinition, Value};

/// One metric point to rebuild: the point, the entry it names and that entry's stored
/// definition, which [`super::check_metric_signature`] and [`super::check_point`] have accepted.
#[derive(Clone, Copy, Debug)]
pub struct MetricInput<'r, 'a> {
    pub point: &'r DecodedMetricPoint<'a>,
    pub entry: &'r Entry<'a>,
    pub definition: &'r MetricDefinition,
}

impl MetricInput<'_, '_> {
    /// Built-in self-metric points go under their own scope.
    fn builtin(&self) -> bool {
        metrics::is_builtin(self.definition)
    }
}

/// Where each request starts and ends, and which inputs are over the cap alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetricsPlan {
    /// Each input's framed `Metric` length, or `None` when it alone is over the cap.
    lens: Vec<Option<usize>>,
    /// Each request: the inputs it covers (skipping any that are `None`) and the framed metric
    /// bytes it holds under the batch's scope and under the built-in scope.
    requests: Vec<(Range<usize>, Records)>,
    header_lens: HeaderLens,
    /// As for logs: a plan is never written with another header.
    header_digest: [u8; 32],
}

/// Framed metric bytes under each scope of one request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Records {
    batch: usize,
    builtin: usize,
}

impl Records {
    fn add(self, builtin: bool, framed: usize) -> Self {
        if builtin {
            Self {
                builtin: self.builtin.saturating_add(framed),
                ..self
            }
        } else {
            Self {
                batch: self.batch.saturating_add(framed),
                ..self
            }
        }
    }

    fn is_empty(self) -> bool {
        self.batch == 0 && self.builtin == 0
    }
}

/// An input whose entry is not its definition's metric entry, or whose point does not carry one
/// value or state per point attribute or is not its instrument's, would be written wrong:
/// refuse it.
fn check_input(input: &MetricInput<'_, '_>) -> Result<(), DecodeError> {
    if input.entry.encoding_id != input.definition.encoding_id()
        || input.entry.kind != RecordKind::MetricPoint
        || input.point.attributes.len() != input.definition.fields().len()
        || check_point(input.point, input.definition).is_err()
    {
        return Err(DecodeError::Malformed(
            "an input's point, entry and definition do not match",
        ));
    }
    Ok(())
}

impl MetricsPlan {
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

    /// The inputs whose rebuilt point alone is over the cap, as indices into the inputs.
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
struct HeaderLens {
    resource: usize,
    scope: usize,
    scope_schema_url: usize,
    resource_schema_url: usize,
}

/// The built-in scope's body: its name only.
fn builtin_scope_len() -> usize {
    message_len(metrics::SCOPE_NAME.len())
}

fn write_builtin_scope(out: &mut impl Out) {
    bytes_field(out, 1, metrics::SCOPE_NAME.as_bytes());
}

impl HeaderLens {
    fn new(header: &Header<'_>) -> Self {
        Self {
            resource: resource_len(&header.resource),
            scope: scope_view_len(&header.scope),
            scope_schema_url: header.scope.schema_url.len(),
            resource_schema_url: header.resource_schema_url.len(),
        }
    }

    /// `ScopeMetrics { scope, metrics, schema_url }`.
    fn scope_metrics_len(scope: usize, records: usize, schema_url: usize) -> usize {
        message_len(scope)
            .saturating_add(records)
            .saturating_add(delimited_len(schema_url))
    }

    fn batch_scope_len(&self, records: usize) -> usize {
        Self::scope_metrics_len(self.scope, records, self.scope_schema_url)
    }

    fn builtin_scope_metrics_len(records: usize) -> usize {
        Self::scope_metrics_len(builtin_scope_len(), records, 0)
    }

    /// A `ScopeMetrics` is written only when it holds a metric.
    fn resource_metrics_len(&self, records: Records) -> usize {
        let mut len = message_len(self.resource);
        if records.batch > 0 {
            len = len.saturating_add(message_len(self.batch_scope_len(records.batch)));
        }
        if records.builtin > 0 {
            len = len.saturating_add(message_len(Self::builtin_scope_metrics_len(
                records.builtin,
            )));
        }
        len.saturating_add(delimited_len(self.resource_schema_url))
    }

    /// `ExportMetricsServiceRequest { resource_metrics: [ResourceMetrics { resource,
    /// scope_metrics, schema_url }] }`.
    fn request_len(&self, records: Records) -> usize {
        message_len(self.resource_metrics_len(records))
    }
}

const METRIC_NAME: u64 = 1;
const METRIC_UNIT: u64 = 3;
const METRIC_GAUGE: u64 = 5;
const METRIC_SUM: u64 = 7;
const METRIC_EXPONENTIAL_HISTOGRAM: u64 = 10;
const DATA_POINTS: u64 = 1;
const DATA_TEMPORALITY: u64 = 2;
const SUM_MONOTONIC: u64 = 3;
const POINT_START: u64 = 2;
const POINT_TIME: u64 = 3;
const NUMBER_DOUBLE: u64 = 4;
const NUMBER_INT: u64 = 6;
const NUMBER_ATTRIBUTES: u64 = 7;
const NUMBER_FLAGS: u64 = 8;
// `ExponentialHistogramDataPoint`.
const EXPONENTIAL_ATTRIBUTES: u64 = 1;
const EXPONENTIAL_COUNT: u64 = 4;
const EXPONENTIAL_SUM: u64 = 5;
const EXPONENTIAL_SCALE: u64 = 6;
const EXPONENTIAL_ZERO_COUNT: u64 = 7;
const EXPONENTIAL_POSITIVE: u64 = 8;
const EXPONENTIAL_NEGATIVE: u64 = 9;
const EXPONENTIAL_FLAGS: u64 = 10;
const EXPONENTIAL_MIN: u64 = 12;
const EXPONENTIAL_MAX: u64 = 13;
// `ExponentialHistogramDataPoint.Buckets`.
const BUCKETS_OFFSET: u64 = 1;
const BUCKETS_COUNTS: u64 = 2;

fn double_field(out: &mut impl Out, field: u64, value: f64) {
    tag(out, field, FIXED64);
    out.put(&value.to_le_bytes());
}

fn flags_field(out: &mut impl Out, field: u64, flags: u32) {
    if flags != 0 {
        tag(out, field, VARINT);
        varint(out, u64::from(flags));
    }
}

/// A `sint32`, left out when zero as proto3 leaves it.
fn sint32_field(out: &mut impl Out, field: u64, value: i32) {
    if value != 0 {
        tag(out, field, VARINT);
        varint(out, zigzag(i64::from(value)));
    }
}

/// A `Buckets` body: its offset, and its counts as a packed `uint64` field, left out when empty.
fn write_buckets(out: &mut impl Out, buckets: &DecodedBuckets) {
    sint32_field(out, BUCKETS_OFFSET, buckets.offset);
    if !buckets.counts.is_empty() {
        let len = buckets
            .counts
            .iter()
            .map(|count| varint_len(*count))
            .fold(0usize, usize::saturating_add);
        tag(out, BUCKETS_COUNTS, BYTES);
        varint(out, len as u64);
        for count in &buckets.counts {
            varint(out, *count);
        }
    }
}

fn buckets_len(buckets: &DecodedBuckets) -> usize {
    let mut count = Count(0);
    write_buckets(&mut count, buckets);
    count.0
}

/// The point attributes that have a value, then the definition's static attributes. An overflow
/// point has only `otel.metric.overflow = true`. A point attribute in an unusable state is left
/// out: a built-in's optional `error.type` is sent that way.
fn write_attributes(out: &mut impl Out, field: u64, input: &MetricInput<'_, '_>) {
    if input.point.overflow {
        attribute(out, field, OVERFLOW_ATTRIBUTE, Value::Bool(true));
        return;
    }
    for ((name, _), value) in input
        .definition
        .fields()
        .iter()
        .zip(&input.point.attributes)
    {
        if let FieldValue::Value(value) = value {
            attribute(out, field, name, *value);
        }
    }
    for (name, value) in input.definition.static_attributes() {
        attribute(out, field, name, value);
    }
}

/// A `NumberDataPoint` body.
fn write_number_point(out: &mut impl Out, input: &MetricInput<'_, '_>) {
    let point = input.point;
    // OpenTelemetry's Python SDK sends a gauge with no start time.
    if input.definition.instrument() != Instrument::Gauge {
        fixed64_field(out, POINT_START, point.start_time_unix_nano);
    }
    fixed64_field(out, POINT_TIME, point.time_unix_nano);
    match point.aggregate {
        DecodedAggregate::FloatSum(value) | DecodedAggregate::FloatGauge(value) => {
            double_field(out, NUMBER_DOUBLE, value);
        }
        DecodedAggregate::IntSum(value) | DecodedAggregate::IntGauge(value) => {
            tag(out, NUMBER_INT, FIXED64);
            out.put(&value.to_le_bytes());
        }
        // `check_input` matched the aggregate to the instrument.
        DecodedAggregate::ExponentialHistogram(_) => {}
    }
    write_attributes(out, NUMBER_ATTRIBUTES, input);
    flags_field(out, NUMBER_FLAGS, point.flags);
}

/// An `ExponentialHistogramDataPoint` body. Both sides are written, even when empty, and the
/// zero threshold is left at 0, its default, which is the SDK's.
fn write_exponential_point(
    out: &mut impl Out,
    input: &MetricInput<'_, '_>,
    histogram: &DecodedExponentialHistogram,
) {
    let point = input.point;
    write_attributes(out, EXPONENTIAL_ATTRIBUTES, input);
    fixed64_field(out, POINT_START, point.start_time_unix_nano);
    fixed64_field(out, POINT_TIME, point.time_unix_nano);
    fixed64_field(out, EXPONENTIAL_COUNT, histogram.count);
    double_field(out, EXPONENTIAL_SUM, histogram.sum);
    sint32_field(out, EXPONENTIAL_SCALE, histogram.scale);
    fixed64_field(out, EXPONENTIAL_ZERO_COUNT, histogram.zero_count);
    for (field, side) in [
        (EXPONENTIAL_POSITIVE, &histogram.positive),
        (EXPONENTIAL_NEGATIVE, &histogram.negative),
    ] {
        tag(out, field, BYTES);
        varint(out, buckets_len(side) as u64);
        write_buckets(out, side);
    }
    flags_field(out, EXPONENTIAL_FLAGS, point.flags);
    if let Some(min) = histogram.min {
        double_field(out, EXPONENTIAL_MIN, min);
    }
    if let Some(max) = histogram.max {
        double_field(out, EXPONENTIAL_MAX, max);
    }
}

fn write_point(out: &mut impl Out, input: &MetricInput<'_, '_>) {
    match &input.point.aggregate {
        DecodedAggregate::ExponentialHistogram(histogram) => {
            write_exponential_point(out, input, histogram)
        }
        _ => write_number_point(out, input),
    }
}

fn point_len(input: &MetricInput<'_, '_>) -> usize {
    let mut count = Count(0);
    write_point(&mut count, input);
    count.0
}

/// A `Gauge`, `Sum` or `ExponentialHistogram` body holding the one point.
fn write_data(out: &mut impl Out, input: &MetricInput<'_, '_>) {
    let definition = input.definition;
    tag(out, DATA_POINTS, BYTES);
    varint(out, point_len(input) as u64);
    write_point(out, input);
    if definition.instrument() != Instrument::Gauge {
        tag(out, DATA_TEMPORALITY, VARINT);
        varint(out, definition.temporality() as u64);
    }
    if definition.monotonic() {
        tag(out, SUM_MONOTONIC, VARINT);
        out.put(&[1]);
    }
}

fn data_len(input: &MetricInput<'_, '_>) -> usize {
    let mut count = Count(0);
    write_data(&mut count, input);
    count.0
}

/// One `Metric` body: name, unit and its data.
fn write_metric(out: &mut impl Out, input: &MetricInput<'_, '_>) {
    let definition = input.definition;
    bytes_field(out, METRIC_NAME, definition.name().as_bytes());
    bytes_field(out, METRIC_UNIT, definition.unit().as_bytes());
    let field = match definition.instrument() {
        Instrument::Gauge => METRIC_GAUGE,
        Instrument::Counter | Instrument::UpDownCounter => METRIC_SUM,
        Instrument::Histogram => METRIC_EXPONENTIAL_HISTOGRAM,
    };
    tag(out, field, BYTES);
    varint(out, data_len(input) as u64);
    write_data(out, input);
}

fn metric_len(input: &MetricInput<'_, '_>) -> usize {
    let mut count = Count(0);
    write_metric(&mut count, input);
    count.0
}

/// Measure every input and cut requests, in input order, at the first point that would take
/// the current request past `max_bytes`. Inside a request, the batch scope's points come first,
/// then the built-in scope's, each in input order. Allocates one length per input and one range
/// per request.
///
/// Refuses an input whose entry is not its definition's metric entry, whose point does not carry
/// one value or state per point attribute, or whose aggregate is not its instrument's. A batch
/// whose resource and scope alone leave no room under `max_bytes` for even an empty metric is
/// refused whole with [`crate::Limit::OtlpBytes`], as for logs.
pub fn plan_metrics(
    header: &Header<'_>,
    inputs: &[MetricInput<'_, '_>],
    max_bytes: usize,
) -> Result<MetricsPlan, DecodeError> {
    let header_lens = HeaderLens::new(header);
    for input in inputs {
        check_input(input)?;
    }
    let empty = Records::default().add(false, message_len(0));
    if header_lens.request_len(empty) > max_bytes {
        return Err(DecodeError::LimitExceeded(crate::Limit::OtlpBytes));
    }
    let mut lens = Vec::with_capacity(inputs.len());
    let mut requests = Vec::new();
    let mut start = 0usize;
    let mut records = Records::default();
    for (index, input) in inputs.iter().enumerate() {
        let framed = message_len(metric_len(input));
        let builtin = input.builtin();
        if header_lens.request_len(Records::default().add(builtin, framed)) > max_bytes {
            lens.push(None);
            continue;
        }
        if !records.is_empty() && header_lens.request_len(records.add(builtin, framed)) > max_bytes
        {
            requests.push((start..index, records));
            start = index;
            records = Records::default();
        }
        records = records.add(builtin, framed);
        lens.push(Some(framed));
    }
    if !records.is_empty() {
        requests.push((start..inputs.len(), records));
    }
    Ok(MetricsPlan {
        lens,
        requests,
        header_lens,
        header_digest: header_digest(header),
    })
}

/// Write request `index` of `plan`, allocated once at its exact length. `header` and `inputs`
/// must be the ones the plan was made from.
pub fn write_metrics(
    header: &Header<'_>,
    inputs: &[MetricInput<'_, '_>],
    plan: &MetricsPlan,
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
    varint(&mut out, lens.resource_metrics_len(*records) as u64);
    tag(&mut out, 1, BYTES);
    varint(&mut out, lens.resource as u64);
    for (key, view) in header.resource.iter() {
        attribute_view(&mut out, RESOURCE_ATTRIBUTES, key, view);
    }
    let mut written = Records::default();
    for builtin in [false, true] {
        let scope_records = if builtin {
            records.builtin
        } else {
            records.batch
        };
        if scope_records == 0 {
            continue;
        }
        tag(&mut out, 2, BYTES);
        if builtin {
            varint(
                &mut out,
                HeaderLens::builtin_scope_metrics_len(scope_records) as u64,
            );
            tag(&mut out, 1, BYTES);
            varint(&mut out, builtin_scope_len() as u64);
            write_builtin_scope(&mut out);
        } else {
            varint(&mut out, lens.batch_scope_len(scope_records) as u64);
            tag(&mut out, 1, BYTES);
            varint(&mut out, lens.scope as u64);
            write_scope(&mut out, &header.scope);
        }
        for input in plan.request_inputs(index) {
            let (Some(input), Some(Some(framed))) = (inputs.get(input), plan.lens.get(input))
            else {
                return Err(CHANGED);
            };
            if input.builtin() != builtin {
                continue;
            }
            check_input(input)?;
            let len = metric_len(input);
            if message_len(len) != *framed {
                return Err(CHANGED);
            }
            written = written.add(builtin, *framed);
            tag(&mut out, 2, BYTES);
            varint(&mut out, len as u64);
            write_metric(&mut out, input);
        }
        if !builtin {
            bytes_field(&mut out, 3, header.scope.schema_url.as_bytes());
        }
    }
    bytes_field(&mut out, 3, header.resource_schema_url.as_bytes());
    if written != *records || out.len() != total {
        return Err(CHANGED);
    }
    Ok(out)
}
