//! Metric points into all-native batches (wire format 2's metric point records), off the
//! caller: the batcher encodes them under the ring's reader lock, so their batches take their
//! place in the stream's gap-free sequence.

use std::collections::{HashMap, VecDeque};

use struct_observation_codec::format2::{
    health, Aggregate, BatchEncoder, Buckets, ExponentialHistogram, FieldState, FieldValue,
    MetricPoint, Trailer,
};
use struct_observation_codec::{EncodeError, Limit};

use super::fold::{Point, PointValue};
use super::table::{decode_key, Num};
use struct_observation_codec::Value;

/// What encoding one batch of points did.
pub struct Encoded {
    /// The batch, when at least one point went in.
    pub body: Option<Vec<u8>>,
    /// Points the batch took.
    pub taken: usize,
    /// Points that can never be encoded (too large alone, or a definition the codec refuses):
    /// they left the queue and are counted `encode_failed`.
    pub dropped: usize,
}

/// The codec's aggregate for a point. A histogram is OpenTelemetry's base-2 exponential
/// histogram, with no negative buckets (Observation histograms take no negative values).
fn aggregate(value: &PointValue) -> Aggregate<'_> {
    match value {
        PointValue::Sum(Num::Int(sum)) => Aggregate::IntSum(*sum),
        PointValue::Sum(Num::Float(sum)) => Aggregate::FloatSum(*sum),
        PointValue::Gauge(Num::Int(last)) => Aggregate::IntGauge(*last),
        PointValue::Gauge(Num::Float(last)) => Aggregate::FloatGauge(*last),
        PointValue::Histogram {
            count,
            sum,
            min,
            max,
            scale,
            zero_count,
            offset,
            buckets,
        } => Aggregate::ExponentialHistogram(ExponentialHistogram {
            count: *count,
            sum: sum.as_f64(),
            min: Some(*min),
            max: Some(*max),
            zero_count: *zero_count,
            scale: *scale,
            positive: Buckets {
                offset: *offset,
                counts: buckets,
            },
            negative: Buckets::default(),
        }),
    }
}

/// Encodes points from the front of `pending` into one batch made by `encoder`, stopping where
/// the codec says the batch is full. Each instrument's definition is added once, with the empty
/// binding: a metric point names its instrument, never an Observation.
pub fn encode(
    mut encoder: BatchEncoder,
    pending: &mut VecDeque<Point>,
    trailer: &Trailer<'_>,
) -> Encoded {
    let mut slots: HashMap<[u8; 32], u64> = HashMap::new();
    // The canonical JSON of the distinct definitions this batch names, held to the same bound as
    // an event batch's (`MAX_BATCH_DEFINITION_BYTES`).
    let mut named_bytes = 0usize;
    let mut taken = 0usize;
    let mut dropped = 0usize;
    while let Some(point) = pending.front() {
        let Some(definition) = point.instrument.definition.as_deref() else {
            pending.pop_front();
            dropped = dropped.saturating_add(1);
            continue;
        };
        let id = point.instrument.encoding_id;
        let slot = match slots.get(&id) {
            Some(slot) => *slot,
            None => {
                let with_this = named_bytes.saturating_add(definition.canonical_bytes().len());
                // Past the bound for the definitions one batch names: this point starts the next.
                if with_this > crate::event_compact::MAX_BATCH_DEFINITION_BYTES && taken > 0 {
                    break;
                }
                match encoder.add_metric_definition(definition, &health::BINDING) {
                    Ok(slot) => {
                        slots.insert(id, slot);
                        named_bytes = with_this;
                        slot
                    }
                    // The table or the batch is full: this point starts the next batch.
                    Err(EncodeError::LimitExceeded(_)) if taken > 0 => break,
                    Err(_) => {
                        pending.pop_front();
                        dropped = dropped.saturating_add(1);
                        continue;
                    }
                }
            }
        };
        let fields = definition.fields().len();
        let masked = &point.instrument.masked;
        // A built-in self-metric's absent attribute (no `error.type`) is an empty string in its
        // key, and is sent `missing`, so the series has no such attribute, as today.
        let builtin = struct_observation_codec::format2::metrics::builtin(&id).is_some();
        let attributes: Vec<FieldValue<'_>> = if point.overflow {
            vec![FieldValue::Unusable(FieldState::Missing); fields]
        } else if masked.is_empty() {
            match decode_key(&point.key) {
                Some(values) if values.len() == fields => values
                    .into_iter()
                    .map(|value| match value {
                        Value::Str("") if builtin => FieldValue::Unusable(FieldState::Missing),
                        value => FieldValue::Value(value),
                    })
                    .collect(),
                _ => {
                    pending.pop_front();
                    dropped = dropped.saturating_add(1);
                    continue;
                }
            }
        } else if masked.len() == fields {
            let unmasked = masked.iter().filter(|&&is_masked| !is_masked).count();
            match decode_key(&point.key) {
                Some(values) if values.len() == unmasked => {
                    let mut iter = values.into_iter();
                    let mut out = Vec::with_capacity(fields);
                    for &is_masked in masked.iter() {
                        if is_masked {
                            out.push(FieldValue::Unusable(FieldState::Redacted));
                        } else if let Some(value) = iter.next() {
                            out.push(match value {
                                Value::Str("") if builtin => {
                                    FieldValue::Unusable(FieldState::Missing)
                                }
                                value => FieldValue::Value(value),
                            });
                        }
                    }
                    if out.len() != fields {
                        pending.pop_front();
                        dropped = dropped.saturating_add(1);
                        continue;
                    }
                    out
                }
                _ => {
                    pending.pop_front();
                    dropped = dropped.saturating_add(1);
                    continue;
                }
            }
        } else {
            pending.pop_front();
            dropped = dropped.saturating_add(1);
            continue;
        };
        let added = encoder.add_metric_point(&MetricPoint {
            slot,
            attributes: &attributes,
            time_unix_nano: point.time_ns,
            start_time_unix_nano: point.start_ns,
            flags: 0,
            new_series: point.new_series,
            overflow: point.overflow,
            aggregate: aggregate(&point.value),
        });
        match added {
            Ok(()) => {
                pending.pop_front();
                taken = taken.saturating_add(1);
            }
            // Full: the rest go in the next batch.
            Err(EncodeError::LimitExceeded(limit)) if limit != Limit::RecordBytes && taken > 0 => {
                break
            }
            // Never encodable: too large alone, or refused outright.
            Err(_) => {
                pending.pop_front();
                dropped = dropped.saturating_add(1);
            }
        }
    }
    let body = if taken > 0 {
        encoder.finish(trailer).ok()
    } else {
        None
    };
    Encoded {
        taken: if body.is_some() { taken } else { 0 },
        dropped: if body.is_some() {
            dropped
        } else {
            dropped.saturating_add(taken)
        },
        body,
    }
}

/// Rebuilds a metric point batch's OTLP metrics requests with the shared codec, as the consumer
/// does: each point checked against its definition (the codec's built-ins need none given), then
/// planned into bounded requests. Returns each `ExportMetricsServiceRequest`, the point count,
/// the stream ID and the sequence. For the benchmark harness and tests; never on a capture path.
pub fn rebuild_metrics(raw: &[u8], definitions: &[Vec<u8>]) -> Result<RebuiltMetrics, String> {
    use struct_observation_codec::format2::{
        check_metric_signature, check_point, decode_metric_point, metrics, parse, plan_metrics,
        write_metrics, MetricInput, RecordKind,
    };
    use struct_observation_codec::MetricDefinition;
    let mut known = HashMap::new();
    for text in definitions {
        let definition = MetricDefinition::from_json(text).map_err(|error| format!("{error:?}"))?;
        known.insert(definition.encoding_id(), definition);
    }
    let batch = parse(raw).map_err(|error| format!("{error:?}"))?;
    let mut points = Vec::new();
    for record in &batch.records {
        if record.kind != RecordKind::MetricPoint {
            return Err("a record that is not a metric point".into());
        }
        points
            .push(decode_metric_point(&batch, record.body).map_err(|error| format!("{error:?}"))?);
    }
    let mut chosen = Vec::with_capacity(points.len());
    for point in &points {
        let slot = usize::try_from(point.slot).map_err(|_| "no such entry")?;
        let entry = batch.entries.get(slot).ok_or("no such entry")?;
        let definition = metrics::builtin(&entry.encoding_id)
            .or_else(|| known.get(&entry.encoding_id))
            .ok_or("unknown definition")?;
        check_metric_signature(entry, definition).map_err(|error| format!("{error:?}"))?;
        check_point(point, definition).map_err(|error| format!("{error:?}"))?;
        chosen.push((entry, definition));
    }
    let inputs: Vec<MetricInput<'_, '_>> = points
        .iter()
        .zip(&chosen)
        .map(|(point, (entry, definition))| MetricInput {
            point,
            entry,
            definition,
        })
        .collect();
    let plan = plan_metrics(
        &batch.header,
        &inputs,
        struct_observation_codec::MAX_OTLP_BYTES,
    )
    .map_err(|error| format!("{error:?}"))?;
    let mut requests = Vec::new();
    for index in 0..plan.request_count() {
        requests.push(
            write_metrics(&batch.header, &inputs, &plan, index)
                .map_err(|error| format!("{error:?}"))?,
        );
    }
    Ok(RebuiltMetrics {
        requests,
        points: inputs.len(),
        stream_id: batch.header.stream_id,
        sequence: batch.header.sequence,
    })
}

/// A metric point batch rebuilt to OTLP: each `ExportMetricsServiceRequest`, the point count,
/// the stream ID and the sequence.
pub struct RebuiltMetrics {
    pub requests: Vec<Vec<u8>>,
    pub points: usize,
    pub stream_id: [u8; 16],
    pub sequence: u64,
}
