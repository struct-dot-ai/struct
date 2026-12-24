//! What one batch holds on the heap while it is processed and its event rows are built, against
//! what it reserves of the consumer's unpacked bound. A test binary of its own, with one test, so
//! the counting allocator sees nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use struct_observation_codec::format2::{
    parse, Aggregate, AttributeValue, BatchEncoder, BatchHeader, Buckets, Completion, Contribution,
    Event, ExponentialHistogram, Liveness, MetricPoint, RecordKind, Refusals, Scope, Span,
    StatusCode, Trailer,
};
use struct_observation_codec::{
    Binding, Definition, EncodingDefinition, FieldState, FieldValue, MetricDefinition,
    SpanDefinition, Value, MAX_RECORDS,
};
use struct_observations::dead_letter_table;
use struct_observations::process::{self, Origin};
use struct_observations::typed::Prefix;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let now = LIVE.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
        PEAK.fetch_max(now, Ordering::SeqCst);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            let now = LIVE.fetch_add(new_size - layout.size(), Ordering::SeqCst)
                + (new_size - layout.size());
            PEAK.fetch_max(now, Ordering::SeqCst);
        } else {
            LIVE.fetch_sub(layout.size() - new_size, Ordering::SeqCst);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const BASE: u64 = 1_800_000_000_000_000_000;
const EMPTY: &str = r#"{"version":1,"kind":"event","definition_id":"def_empty","output_id":"out_empty","event_name":"empty","severity":"INFO","fields":[],"static":[]}"#;
const ONE_INT: &str = r#"{"version":1,"kind":"event","definition_id":"def_one","output_id":"out_one","event_name":"observed","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;
const TEXT: &str = r#"{"version":1,"kind":"event","definition_id":"def_text","output_id":"out_text","event_name":"request","severity":"INFO","fields":[{"name":"route","type":"string"},{"name":"status","type":"int"},{"name":"took","type":"float"}],"static":[]}"#;

fn header() -> BatchHeader<'static> {
    header_for("acme-api")
}

/// A header naming `service` as its `service.name`.
fn header_for(service: &'static str) -> BatchHeader<'static> {
    let resource: &'static [_] = Box::leak(Box::new([(
        "service.name",
        AttributeValue::Scalar(Value::Str(service)),
    )]));
    BatchHeader {
        stream_id: [5; 16],
        sequence: 1,
        seed: [6; 16],
        base_time_ns: BASE,
        resource,
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    }
}

const BINDING: Binding<'static> = Binding {
    observation_id: "obs_one",
    overlay_id: None,
    publication_revision: 1,
    code_function_name: None,
    code_file_path: None,
    code_line_number: None,
};

fn finish(encoder: BatchEncoder) -> Vec<u8> {
    encoder
        .finish(&Trailer {
            liveness: Liveness {
                tick_age_ns: Some(500_000_000),
                swap_age_ns: None,
            },
            refusals: Refusals::default(),
        })
        .unwrap()
}

/// `records` events under `definition`, each with `fields`, all at the batch's base time with no
/// trace context: the densest framing the format allows.
fn batch(definition: &str, records: usize, fields: &[FieldValue<'_>]) -> Vec<u8> {
    batch_of(&header(), definition, records, fields)
}

/// [`batch`] under `header`.
fn batch_of(
    header: &BatchHeader<'_>,
    definition: &str,
    records: usize,
    fields: &[FieldValue<'_>],
) -> Vec<u8> {
    let definition = EncodingDefinition::from_json(definition.as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(header).unwrap();
    let slot = encoder.add_event_definition(&definition, &BINDING).unwrap();
    for _ in 0..records {
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: BASE,
                trace: None,
                enclosing_span_id: None,
                fields,
            })
            .unwrap();
    }
    finish(encoder)
}

/// `count` names `prefix0`.. of `kind`, as a definition's fields.
fn field_names(prefix: &str, count: usize, kind: &str) -> String {
    (0..count)
        .map(|index| format!(r#"{{"name":"{prefix}{index}","type":"{kind}"}}"#))
        .collect::<Vec<_>>()
        .join(",")
}

/// A gauge with 128 int attributes.
fn wide_gauge() -> String {
    format!(
        r#"{{"version":1,"kind":"metric","instrument":"gauge","name":"pool.load","unit":"1","temporality":"cumulative","monotonic":false,"fields":[{}],"static":[]}}"#,
        field_names("a", 128, "int")
    )
}

/// 4,096 points of [`wide_gauge`], every attribute missing, every number zero.
fn gauge_batch() -> Vec<u8> {
    let definition = MetricDefinition::from_json(wide_gauge().as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let slot = encoder
        .add_metric_definition(&definition, &BINDING)
        .unwrap();
    let missing = [FieldValue::Unusable(FieldState::Missing); 128];
    for _ in 0..MAX_RECORDS {
        encoder
            .add_metric_point(&MetricPoint {
                slot,
                attributes: &missing,
                time_unix_nano: BASE,
                start_time_unix_nano: BASE,
                flags: 0,
                new_series: false,
                overflow: false,
                aggregate: Aggregate::IntGauge(0),
            })
            .unwrap();
    }
    finish(encoder)
}

/// A histogram with no attributes.
const HISTOGRAM: &str = r#"{"version":1,"kind":"metric","instrument":"histogram","name":"queue.wait","unit":"ms","temporality":"delta","monotonic":false,"fields":[],"static":[]}"#;

/// `points` points of [`HISTOGRAM`], each with `buckets` zero counts on each side, every other
/// number zero.
fn histogram_batch(points: usize, buckets: usize) -> Vec<u8> {
    let zeros = vec![0u64; buckets];
    histograms(points, &zeros, &zeros, None, None)
}

/// `points` points of [`HISTOGRAM`] with these bucket counts, `min` and `max`.
fn histograms(
    points: usize,
    positive: &[u64],
    negative: &[u64],
    min: Option<f64>,
    max: Option<f64>,
) -> Vec<u8> {
    let definition = MetricDefinition::from_json(HISTOGRAM.as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let slot = encoder
        .add_metric_definition(&definition, &BINDING)
        .unwrap();
    let count = positive.iter().chain(negative).sum();
    for _ in 0..points {
        encoder
            .add_metric_point(&MetricPoint {
                slot,
                attributes: &[],
                time_unix_nano: BASE,
                start_time_unix_nano: BASE,
                flags: 0,
                new_series: false,
                overflow: false,
                aggregate: Aggregate::ExponentialHistogram(ExponentialHistogram {
                    count,
                    sum: 0.0,
                    min,
                    max,
                    zero_count: 0,
                    scale: 0,
                    positive: Buckets {
                        offset: 0,
                        counts: positive,
                    },
                    negative: Buckets {
                        offset: 0,
                        counts: negative,
                    },
                }),
            })
            .unwrap();
    }
    finish(encoder)
}

/// The span creator's definition: no fields.
const CREATOR: &str = r#"{"version":1,"kind":"span","definition_id":"def_span","output_id":"out_start","span_kind":"internal","span_name":{"literal":"work"},"fields":[],"static":[]}"#;

/// A definition contributing `fields` int fields to a span another created.
fn contributor(fields: usize) -> String {
    format!(
        r#"{{"version":1,"kind":"span","definition_id":"def_span","output_id":"out_more","span_kind":null,"span_name":null,"fields":[{}],"static":[]}}"#,
        field_names("f", fields, "int")
    )
}

/// A definition contributing `fields` string fields to a span another created.
fn string_contributor(fields: usize) -> String {
    format!(
        r#"{{"version":1,"kind":"span","definition_id":"def_span","output_id":"out_more","span_kind":null,"span_name":null,"fields":[{}],"static":[]}}"#,
        field_names("s", fields, "string")
    )
}

/// As many spans as fit under the 1 MiB a batch may take, each created by [`CREATOR`] with
/// `contributions - 1` more contributions of [`string_contributor`]'s `fields`, each `state`.
fn wide_string_spans(contributions: usize, fields: usize, state: FieldState) -> Vec<u8> {
    let build = |spans: usize| {
        let creator = SpanDefinition::from_json(CREATOR.as_bytes()).unwrap();
        let more = SpanDefinition::from_json(string_contributor(fields).as_bytes()).unwrap();
        let mut encoder = BatchEncoder::new(&header()).unwrap();
        let first = encoder.add_span_definition(&creator, &BINDING).unwrap();
        let slot = encoder.add_span_definition(&more, &BINDING).unwrap();
        let unusable = vec![FieldValue::Unusable(state); fields];
        let each: Vec<Contribution<'_>> = (0..contributions)
            .map(|index| Contribution {
                slot: if index == 0 { first } else { slot },
                completion: Completion::Ended,
                fields: if index == 0 { &[] } else { &unusable },
            })
            .collect();
        for index in 0..spans as u64 {
            let added = encoder.add_span(&Span {
                trace_id: [7; 16],
                span_id: (index + 1).to_le_bytes(),
                parent_span_id: None,
                flags: 0,
                trace_state: "",
                start_unix_nano: BASE,
                duration_ns: 0,
                status_code: StatusCode::Unset,
                status_message: "",
                completion: Completion::Ended,
                links: &[],
                contributions: &each,
            });
            if added.is_err() {
                break;
            }
        }
        finish(encoder)
    };
    let (one, two) = (build(1).len(), build(2).len());
    let spans = ((1 << 20) - one) / (two - one);
    let payload = build(spans.min(MAX_RECORDS));
    assert!(payload.len() < 1 << 20, "{} bytes", payload.len());
    payload
}

/// As many spans as fit, each created by [`CREATOR`] with `contributions - 1` more contributions
/// of `fields` missing values each.
fn span_batch(contributions: usize, fields: usize) -> Vec<u8> {
    spans_of(MAX_RECORDS, contributions, fields)
}

/// [`span_batch`], with at most `spans` spans.
fn spans_of(spans: usize, contributions: usize, fields: usize) -> Vec<u8> {
    spans_saying(spans, contributions, fields, "")
}

/// [`spans_of`], each span with `status_message` (and the same trace state).
fn spans_saying(
    spans: usize,
    contributions: usize,
    fields: usize,
    status_message: &str,
) -> Vec<u8> {
    let creator = SpanDefinition::from_json(CREATOR.as_bytes()).unwrap();
    let more = SpanDefinition::from_json(contributor(fields).as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let first = encoder.add_span_definition(&creator, &BINDING).unwrap();
    let slot = encoder.add_span_definition(&more, &BINDING).unwrap();
    let missing = vec![FieldValue::Unusable(FieldState::Missing); fields];
    let each: Vec<Contribution<'_>> = (0..contributions)
        .map(|index| Contribution {
            slot: if index == 0 { first } else { slot },
            completion: Completion::Ended,
            fields: if index == 0 { &[] } else { &missing },
        })
        .collect();
    for index in 0..spans as u64 {
        let added = encoder.add_span(&Span {
            trace_id: [7; 16],
            span_id: (index + 1).to_le_bytes(),
            parent_span_id: None,
            flags: 0,
            trace_state: status_message,
            start_unix_nano: BASE,
            duration_ns: 0,
            status_code: StatusCode::Unset,
            status_message,
            completion: Completion::Ended,
            links: &[],
            contributions: &each,
        });
        if added.is_err() {
            break;
        }
    }
    finish(encoder)
}

/// `payload` with every span record's body replaced by `change` of it, its frame length fixed.
fn reframe(payload: &[u8], change: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    reframe_kind(payload, RecordKind::Span, change)
}

/// `payload` with every `kind` record's body replaced by `change` of it, its frame length fixed.
fn reframe_kind(payload: &[u8], kind: RecordKind, change: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let batch = parse(payload).unwrap();
    let mut out = Vec::with_capacity(payload.len() + MAX_RECORDS);
    let mut done = 0;
    for frame in batch.records.iter().filter(|frame| frame.kind == kind) {
        let start = frame.body.as_ptr() as usize - payload.as_ptr() as usize;
        let length = varint(frame.body.len()).len();
        out.extend_from_slice(&payload[done..start - length]);
        let body = change(frame.body);
        out.extend_from_slice(&varint(body.len()));
        out.extend_from_slice(&body);
        done = start + frame.body.len();
    }
    out.extend_from_slice(&payload[done..]);
    out
}

fn varint(mut value: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            bytes.push(byte);
            return bytes;
        }
        bytes.push(byte | 0x80);
    }
}

/// The most the heap held above its level before while `unpacked_charge` read `payload`, and
/// the charge.
fn estimated(payload: &[u8]) -> (usize, usize) {
    let before = LIVE.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    let charge = process::unpacked_charge(payload);
    (PEAK.load(Ordering::SeqCst) - before, charge)
}

/// The most the heap held above its level before, while `payload` was processed and everything it
/// writes was built and kept (event rows, span inserts, metric and log requests), as a writer
/// waiting on ClickHouse and the collector keeps them. Then, once those are dropped and what was
/// decoded is released, the most it held while its dead letters were built two at a time (one
/// handed on, one held while the queue is full), and the charge it keeps for them.
fn held(payload: &[u8], known: &[String], refusals: bool) -> (usize, usize, usize) {
    let definitions: HashMap<_, _> = known
        .iter()
        .map(|text| {
            let definition = Definition::from_json(text.as_bytes()).unwrap();
            (definition.encoding_id(), Arc::new(definition))
        })
        .collect();
    let before = LIVE.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    let processed = process::process(
        payload,
        Origin::default(),
        Prefix::none(),
        &definitions,
        struct_observation_codec::MAX_OTLP_BYTES,
    );
    if let Some(refused) = processed.refused.first().filter(|_| !refusals) {
        panic!(
            "{} records refused: {}",
            processed.refused.len(),
            refused.reason
        );
    }
    let rows = processed.event_rows();
    let spans: Vec<Vec<u8>> = (0..processed.span_insert_count())
        .map(|index| processed.span_insert(index))
        .collect();
    let points: Vec<Option<Vec<u8>>> = (0..processed.point_request_count())
        .map(|index| processed.point_request(index))
        .collect();
    let logs: Vec<Option<Vec<u8>>> = (0..processed.request_count())
        .map(|index| processed.request(index))
        .collect();
    let peak = PEAK.load(Ordering::SeqCst) - before;
    drop((rows, spans, points, logs));
    let mut processed = processed;
    processed.release_decoded();
    PEAK.store(LIVE.load(Ordering::SeqCst), Ordering::SeqCst);
    let mut held_back = None;
    for letter in &processed.letters {
        let body = dead_letter_table::insert_body(&processed.dead_letter(letter));
        held_back = Some(body);
    }
    let letters = PEAK.load(Ordering::SeqCst) - before;
    let charge = processed.letters_charge();
    drop((held_back, processed));
    (peak, letters, charge)
}

/// A legal resource attribute or span text of 4,096 characters.
static LONG_NAME: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| "a".repeat(4_096));
static FOUR_BYTE_TEXT: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| "\u{1F600}".repeat(4_096));

#[test]
fn a_batch_holds_no_more_than_it_reserves_of_the_unpacked_bound() {
    let int = [FieldValue::Value(Value::Int(200))];
    let text = [
        FieldValue::Value(Value::Str("/api/v1/orders/{id}")),
        FieldValue::Value(Value::Int(200)),
        FieldValue::Value(Value::Float(0.125)),
    ];
    let one = |text: &str| vec![text.to_string()];
    let spans = |fields| vec![CREATOR.to_string(), contributor(fields)];
    let wide = spans(128);
    let trailing = |body: &[u8]| [body, &[0]].concat();
    let cut = |body: &[u8]| body[..body.len() - 1].to_vec();
    let empty_events = reframe_kind(&batch(EMPTY, MAX_RECORDS, &[]), RecordKind::Event, |_| {
        Vec::new()
    });
    // Two-byte counts, so a cut can stop inside one; a negative side of none ends a body with
    // its offset and length, one byte each.
    let wide_counts = [300u64; 129];
    let points = |negative: &[u64]| histograms(1_024, &wide_counts, negative, None, None);
    let cut_points = |payload: Vec<u8>, bytes: usize| {
        reframe_kind(&payload, RecordKind::MetricPoint, |body| {
            body[..body.len() - bytes].to_vec()
        })
    };
    let histogram = || one(HISTOGRAM);
    let refused_cases = [
        (
            "4,096 empty event bodies",
            one(EMPTY),
            empty_events.clone(),
        ),
        (
            "4,096 empty event bodies and a trailing byte",
            one(EMPTY),
            [empty_events.as_slice(), &[0]].concat(),
        ),
        (
            "1,024 histogram points, each cut inside its last positive count of 129",
            histogram(),
            cut_points(points(&[]), 3),
        ),
        (
            "1,024 histogram points, 129 positive counts whole, each cut inside its last negative count of 129",
            histogram(),
            cut_points(points(&wide_counts), 1),
        ),
        (
            "1,024 histogram points, each declaring 129 positive counts with 128 bytes left",
            histogram(),
            cut_points(histograms(1_024, &[1; 129], &[], None, None), 3),
        ),
        (
            "spans of 256 contributions, 128 missing fields",
            wide.clone(),
            span_batch(256, 128),
        ),
        (
            "spans of 256 contributions, 128 missing fields, a trailing byte in each",
            wide.clone(),
            reframe(&span_batch(256, 128), trailing),
        ),
        (
            "one span of 256 contributions, 128 missing fields, and a trailing byte",
            wide.clone(),
            reframe(&spans_of(1, 256, 128), trailing),
        ),
        (
            "one span of 256 contributions, 128 missing fields, its last value cut",
            wide.clone(),
            reframe(&spans_of(1, 256, 128), cut),
        ),
        (
            "spans of 256 contributions, 128 missing fields, each one's last value cut",
            wide.clone(),
            reframe(&span_batch(256, 128), cut),
        ),
    ];
    let cases = [
        (
            "4,096 zero-field events",
            one(EMPTY),
            batch(EMPTY, MAX_RECORDS, &[]),
        ),
        ("1 zero-field event", one(EMPTY), batch(EMPTY, 1, &[])),
        (
            "4,096 one-int events",
            one(ONE_INT),
            batch(ONE_INT, MAX_RECORDS, &int),
        ),
        (
            "512 one-int events",
            one(ONE_INT),
            batch(ONE_INT, 512, &int),
        ),
        ("512 three-field events", one(TEXT), batch(TEXT, 512, &text)),
        (
            "4,096 gauge points, 128 missing attributes",
            one(&wide_gauge()),
            gauge_batch(),
        ),
        (
            "2,048 histogram points, 129 zero buckets a side",
            one(HISTOGRAM),
            histogram_batch(2_048, 129),
        ),
        (
            "2,048 histogram points, min only, 129 zero buckets a side",
            one(HISTOGRAM),
            histograms(2_048, &[0; 129], &[0; 129], Some(1.0), None),
        ),
        (
            "2,048 histogram points, max only, 129 zero buckets a side",
            one(HISTOGRAM),
            histograms(2_048, &[0; 129], &[0; 129], None, Some(2.0)),
        ),
        (
            "2,048 histogram points, min and max, 129 zero buckets a side",
            one(HISTOGRAM),
            histograms(2_048, &[0; 129], &[0; 129], Some(1.0), Some(2.0)),
        ),
        (
            "1 histogram point, 160 zero buckets a side",
            one(HISTOGRAM),
            histogram_batch(1, 160),
        ),
        (
            "spans of 256 contributions, 8 missing fields",
            spans(8),
            span_batch(256, 8),
        ),
        (
            "spans of 256 contributions, no fields",
            spans(0),
            span_batch(256, 0),
        ),
        (
            "spans of 2 contributions, 8 missing fields",
            spans(8),
            span_batch(2, 8),
        ),
        (
            "2,048 zero-field events, a 4,096-character service name",
            one(EMPTY),
            batch_of(&header_for(&LONG_NAME), EMPTY, 2_048, &[]),
        ),
        (
            "spans of 256 contributions, no fields, a 2,048-character trace state and status message",
            spans(0),
            spans_saying(MAX_RECORDS, 256, 0, &LONG_NAME[..2_048]),
        ),
        (
            "spans of 129 contributions, no fields, a trace state and status message of 4,096 \
             four-byte characters",
            spans(0),
            spans_saying(MAX_RECORDS, 129, 0, &FOUR_BYTE_TEXT),
        ),
    ];
    let wide_strings = || vec![CREATOR.to_string(), string_contributor(121)];
    let cases = cases.into_iter().chain([
        (
            "spans of a creator and 255 updates of 121 missing string fields, under 1 MiB",
            wide_strings(),
            wide_string_spans(256, 121, FieldState::Missing),
        ),
        (
            "spans of a creator and 255 updates of 121 null string fields, under 1 MiB",
            wide_strings(),
            wide_string_spans(256, 121, FieldState::Null),
        ),
        (
            "spans of 2 contributions, 121 null string fields",
            wide_strings(),
            wide_string_spans(2, 121, FieldState::Null),
        ),
    ]);
    let all = cases
        .into_iter()
        .map(|(name, known, payload)| (name, known, payload, false))
        .chain(
            refused_cases
                .into_iter()
                .map(|(name, known, payload)| (name, known, payload, true)),
        );
    for (name, known, payload, refusals) in all {
        let (estimating, charge) = estimated(&payload);
        let framing = process::framing_charge(&payload);
        let (held, letters, letters_charge) = held(&payload, &known, refusals);
        println!(
            "{name}: {} packed bytes, estimating held {estimating} of {framing}, processing held \
             {held}, charged {charge}; while its dead letters are built held {letters}, charged \
             {letters_charge}",
            payload.len()
        );
        assert!(
            letters <= letters_charge,
            "{name}: while its dead letters are built held {letters} bytes, charged {letters_charge}"
        );
        assert!(
            estimating <= framing,
            "{name}: estimating held {estimating} bytes within {framing}"
        );
        assert!(
            held <= charge,
            "{name}: held {held} bytes, charged {charge}"
        );
    }
}
