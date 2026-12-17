//! What one batch holds on the heap while it is processed and its event rows are built, against
//! what it reserves of the consumer's unpacked bound. A test binary of its own, with one test, so
//! the counting allocator sees nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use struct_observation_codec::format2::{
    AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals, Scope, Trailer,
};
use struct_observation_codec::{
    Binding, Definition, EncodingDefinition, FieldValue, Value, MAX_RECORDS,
};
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

/// `records` events under `definition`, each with `fields`, all at the batch's base time with no
/// trace context: the densest framing the format allows.
fn batch(definition: &str, records: usize, fields: &[FieldValue<'_>]) -> Vec<u8> {
    let header = BatchHeader {
        stream_id: [5; 16],
        sequence: 1,
        seed: [6; 16],
        base_time_ns: BASE,
        resource: &[(
            "service.name",
            AttributeValue::Scalar(Value::Str("acme-api")),
        )],
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    };
    let definition = EncodingDefinition::from_json(definition.as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(&header).unwrap();
    let slot = encoder
        .add_event_definition(
            &definition,
            &Binding {
                observation_id: "obs_one",
                overlay_id: None,
                publication_revision: 1,
                code_function_name: None,
                code_file_path: None,
                code_line_number: None,
            },
        )
        .unwrap();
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

/// The most the heap held above its level before, while `payload` was processed and its event
/// rows were built and kept, as a writer waiting on ClickHouse keeps them.
fn held(payload: &[u8], definition: &str) -> usize {
    let definition = Definition::from_json(definition.as_bytes()).unwrap();
    let definitions: HashMap<_, _> = [(definition.encoding_id(), Arc::new(definition))].into();
    let before = LIVE.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    let processed = process::process(
        payload,
        Origin::default(),
        Prefix::none(),
        &definitions,
        struct_observation_codec::MAX_OTLP_BYTES,
    );
    let rows = processed.event_rows();
    assert!(rows.is_some(), "the batch's events are one insert");
    let peak = PEAK.load(Ordering::SeqCst) - before;
    drop((rows, processed));
    peak
}

#[test]
fn a_batch_holds_no_more_than_it_reserves_of_the_unpacked_bound() {
    let int = [FieldValue::Value(Value::Int(200))];
    let text = [
        FieldValue::Value(Value::Str("/api/v1/orders/{id}")),
        FieldValue::Value(Value::Int(200)),
        FieldValue::Value(Value::Float(0.125)),
    ];
    for (name, definition, payload) in [
        (
            "4,096 zero-field events",
            EMPTY,
            batch(EMPTY, MAX_RECORDS, &[]),
        ),
        ("1 zero-field event", EMPTY, batch(EMPTY, 1, &[])),
        (
            "4,096 one-int events",
            ONE_INT,
            batch(ONE_INT, MAX_RECORDS, &int),
        ),
        ("512 one-int events", ONE_INT, batch(ONE_INT, 512, &int)),
        ("512 three-field events", TEXT, batch(TEXT, 512, &text)),
    ] {
        let held = held(&payload, definition);
        let charge = process::unpacked_charge(&payload);
        println!(
            "{name}: {} packed bytes, held {held} bytes ({:.0} a record), charged {charge}",
            payload.len(),
            held as f64
                / name
                    .split(' ')
                    .next()
                    .unwrap()
                    .replace(',', "")
                    .parse::<f64>()
                    .unwrap(),
        );
        assert!(
            held <= charge,
            "{name}: held {held} bytes, charged {charge}"
        );
    }
}
