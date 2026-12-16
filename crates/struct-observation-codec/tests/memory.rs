//! What decoding holds in memory, for the batches that ask for the most. The decoder faces
//! untrusted input and ingest admits batches against a memory budget, so its peak is pinned
//! here: the request it returns, plus bounded slot metadata and record lengths. A batch that is
//! refused for its rebuilt size holds only the latter.
//!
//! This is its own test binary because it replaces the allocator with one that counts.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use struct_observation_codec::{
    decode_to_otlp, BatchEncoder, BatchHeader, Binding, DecodeError, EncodeError,
    EncodingDefinition, FieldState, FieldValue, Limit, Value, MAX_BATCH_BYTES, MAX_OTLP_BYTES,
};

/// The system allocator, counting the bytes live on the thread that asked to be counted.
struct Counting;

thread_local! {
    static COUNTED: Cell<bool> = const { Cell::new(false) };
}
static LIVE: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);

fn count(delta: isize) {
    if COUNTED.try_with(Cell::get).unwrap_or(false) {
        let live = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
        PEAK.fetch_max(live, Ordering::Relaxed);
    }
}

// SAFETY: every call goes to the system allocator unchanged; the counting touches only atomics
// and a thread-local that needs no allocation and no destructor.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            count(layout.size() as isize);
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            count(layout.size() as isize);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        count(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(pointer, layout, new_size) };
        if !new.is_null() {
            count(new_size as isize - layout.size() as isize);
        }
        new
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A definition with `fields` integer fields and `statics` static strings of `chars` characters.
fn definition(name: &str, fields: usize, statics: usize, chars: usize) -> Arc<EncodingDefinition> {
    let fields: Vec<String> = (0..fields)
        .map(|i| format!(r#"{{"name":"f.{i:03}","type":"int"}}"#))
        .collect();
    let statics: Vec<String> = (0..statics)
        .map(|i| {
            format!(
                r#"{{"name":"pad.{i:03}","type":"string","value":"{}"}}"#,
                "x".repeat(chars)
            )
        })
        .collect();
    let json = format!(
        r#"{{"version":1,"kind":"event","definition_id":"def_{name}","output_id":"out_{name}","event_name":"{name}","severity":"INFO","fields":[{}],"static":[{}]}}"#,
        fields.join(","),
        statics.join(",")
    );
    Arc::new(EncodingDefinition::from_json(json.as_bytes()).unwrap())
}

/// What a shape puts in a batch besides its definition-table entries.
struct Shape<'a> {
    name: &'static str,
    resource: &'a [(&'a str, Value<'a>)],
    /// One table entry each: the definition and its `code.file.path`.
    entries: Vec<(Arc<EncodingDefinition>, &'a str)>,
    /// Every field of every record has this state instead of a value.
    unusable: Option<FieldState>,
}

/// The fullest batch of this shape: records over its entries in turn until the encoder says the
/// batch is full, by wire bytes, by rebuilt bytes or by record count.
fn fullest(shape: &Shape<'_>) -> Vec<u8> {
    let header = BatchHeader {
        stream_id: [7; 16],
        sequence: 1,
        seed: [9; 16],
        base_time_ns: 1_800_000_000_000_000_000,
        resource: shape.resource,
        schema_url: "",
    };
    let mut encoder = BatchEncoder::new(&header, MAX_OTLP_BYTES).unwrap();
    let mut slots = Vec::new();
    for (revision, (definition, path)) in shape.entries.iter().enumerate() {
        let binding = Binding {
            observation_id: "obs_1",
            overlay_id: None,
            publication_revision: revision as u64,
            code_function_name: None,
            code_file_path: (!path.is_empty()).then_some(*path),
            code_line_number: None,
        };
        match encoder.add_definition(definition, &binding) {
            Ok(slot) => slots.push((slot, definition.fields().len())),
            Err(EncodeError::LimitExceeded(Limit::BatchBytes)) => break,
            Err(e) => panic!("{e:?}"),
        }
    }
    for i in 0.. {
        let (slot, fields) = slots[i % slots.len()];
        let field = match shape.unusable {
            Some(state) => FieldValue::Unusable(state),
            None => FieldValue::Value(Value::Int(1)),
        };
        match encoder.add_record(slot, i as u64, None, &vec![field; fields]) {
            Ok(()) => {}
            Err(EncodeError::LimitExceeded(_)) => break,
            Err(e) => panic!("{e:?}"),
        }
    }
    encoder.finish().unwrap()
}

/// The rebuilt size, or the refusal, and the most bytes live while decoding, the returned
/// request included. The definitions and the batch belong to the caller and are not counted.
fn decode_counted(
    shape: &Shape<'_>,
    batch: &[u8],
    max_otlp_bytes: usize,
) -> (Result<usize, DecodeError>, usize) {
    let known: Vec<Arc<EncodingDefinition>> =
        shape.entries.iter().map(|(d, _)| d.clone()).collect();
    counted(batch, max_otlp_bytes, |id| {
        known.iter().find(|d| d.encoding_id() == *id).cloned()
    })
}

/// [`decode_counted`] with the caller's lookup. One measurement at a time: the counters are
/// shared by the tests in this binary.
fn counted(
    batch: &[u8],
    max_otlp_bytes: usize,
    lookup: impl Fn(&[u8; 32]) -> Option<Arc<EncodingDefinition>>,
) -> (Result<usize, DecodeError>, usize) {
    let (decoded, peak) = peak_of(|| decode_to_otlp(batch, max_otlp_bytes, lookup));
    (decoded.map(|decoded| decoded.otlp.len()), peak)
}

/// What `work` returns and the most bytes it had live at once, counting from zero.
fn peak_of<T>(work: impl FnOnce() -> T) -> (T, usize) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    COUNTED.with(|counted| counted.set(true));
    LIVE.store(0, Ordering::Relaxed);
    PEAK.store(0, Ordering::Relaxed);
    let result = work();
    let peak = PEAK.load(Ordering::Relaxed) as usize;
    COUNTED.with(|counted| counted.set(false));
    (result, peak)
}

/// Beyond the request it returns, decoding may hold this much, on any path, accepted or
/// refused. Every allocation the decoder makes, at its largest:
///
/// | What | Most | Bytes |
/// |---|---|---:|
/// | Slot metadata: an `Arc` and strings borrowed from the batch | 256 entries of 96 bytes | 24,576 |
/// | Which slots have been seen | 256 flags | 256 |
/// | Unknown encoding IDs (only on that refusal, before any record) | 256 of 32 bytes | 8,192 |
/// | One length per record | 4,096 of 8 bytes | 32,768 |
/// | The absent fields of the record in hand, as borrowed pairs | 128 of 32 bytes | 4,096 |
/// | A record's event ID: its hash input and its hex text | | 58 |
/// | A revision number as text | 20 digits | 20 |
///
/// About 62 KB together. No JSON is built: the refs and the field states are measured and then
/// written into the request, and a record whose field states are over their limit is refused
/// on the measurement. Nothing here grows with what the batch expands to, with its strings, or
/// with how they escape.
const DECODE_OVERHEAD_BYTES: usize = 96 * 1024;
/// A batch that will be refused for its rebuilt size is refused before the request is
/// allocated, so a refusal may hold no more than that overhead.
const SMALL_CAP: usize = 1_024;

#[test]
fn decoding_holds_the_request_and_little_else_whatever_the_batch_asks_for() {
    let path = "p".repeat(4_000);
    let big = "r".repeat(4_000);
    let names: Vec<String> = (0..250).map(|i| format!("resource.{i:03}")).collect();
    let resource: Vec<(&str, Value<'_>)> = names
        .iter()
        .map(|name| (name.as_str(), Value::Str(&big)))
        .collect();
    let one_large = definition("large", 1, 15, 4_000);
    // One compact byte each, ten bytes of protobuf value: the section that expands the most.
    let dense: Vec<(&str, Value<'_>)> = (0..240_000).map(|_| ("x", Value::Int(-1))).collect();
    let shapes = [
        // One 60 KB definition in 256 entries, each with its own revision and a long code
        // path: every entry's records end with a different 64 KB of attributes.
        Shape {
            name: "one large definition in 256 entries with long code paths",
            resource: &[("service.name", Value::Str("acme-api"))],
            entries: (0..256)
                .map(|_| (one_large.clone(), path.as_str()))
                .collect(),
            unusable: None,
        },
        Shape {
            name: "17 large definitions",
            resource: &[("service.name", Value::Str("acme-api"))],
            entries: (0..17)
                .map(|i| (definition(&format!("large{i:02}"), 1, 15, 4_000), ""))
                .collect(),
            unusable: None,
        },
        Shape {
            name: "256 small definitions, 4,096 records",
            resource: &[("service.name", Value::Str("acme-api"))],
            entries: (0..256)
                .map(|i| (definition(&format!("small{i:03}"), 1, 1, 3_800), ""))
                .collect(),
            unusable: None,
        },
        // The full 128 attributes: 100 fields without values and 28 static strings. Each
        // record also carries field-state metadata for its 100 absent fields.
        Shape {
            name: "100 fields without values, 28 static strings, long code paths",
            resource: &[("service.name", Value::Str("acme-api"))],
            entries: (0..256)
                .map(|_| (definition("wide", 100, 28, 2_000), path.as_str()))
                .collect(),
            unusable: Some(FieldState::LimitExceeded),
        },
        // 240,000 negative integers as resource attributes: under a megabyte on the wire,
        // over five of protobuf, with records of large statics filling the rest.
        Shape {
            name: "240,000 integer resource attributes, large statics",
            resource: &dense,
            entries: vec![(one_large.clone(), "")],
            unusable: None,
        },
        // A megabyte of string resource attributes.
        Shape {
            name: "1 MiB of resource attributes",
            resource: &resource,
            entries: vec![(one_large.clone(), "")],
            unusable: None,
        },
    ];
    for shape in &shapes {
        let batch = fullest(shape);
        assert!(batch.len() <= MAX_BATCH_BYTES);
        let (otlp, peak) = decode_counted(shape, &batch, MAX_OTLP_BYTES);
        let otlp = otlp.unwrap();
        // The same batch against a small output cap: refused, having allocated next to nothing.
        let (refused, refusal_peak) = decode_counted(shape, &batch, SMALL_CAP);
        assert_eq!(
            refused,
            Err(DecodeError::LimitExceeded(Limit::OtlpBytes)),
            "{}",
            shape.name
        );
        println!(
            "{}: {} wire bytes, {} OTLP bytes ({:.2} MiB), peak {} bytes ({:.2} MiB), \
             {} bytes beyond the request; refused at a {SMALL_CAP}-byte cap holding {} bytes",
            shape.name,
            batch.len(),
            otlp,
            otlp as f64 / 1_048_576.0,
            peak,
            peak as f64 / 1_048_576.0,
            peak - otlp,
            refusal_peak,
        );
        assert!(
            refusal_peak <= DECODE_OVERHEAD_BYTES,
            "{}: a refusal held {refusal_peak} bytes",
            shape.name
        );
        assert!(otlp <= MAX_OTLP_BYTES);
        assert!(
            peak <= otlp + DECODE_OVERHEAD_BYTES,
            "{}: peak {peak} bytes for {otlp} bytes of OTLP",
            shape.name
        );
    }
}

/// A definition with these IDs and `fields` integer fields named by `name`.
fn named(
    definition_id: &str,
    output_id: &str,
    fields: usize,
    name: impl Fn(usize) -> String,
) -> Arc<EncodingDefinition> {
    let fields: Vec<String> = (0..fields)
        .map(|i| format!(r#"{{"name":"{}","type":"int"}}"#, name(i)))
        .collect();
    let json = format!(
        r#"{{"version":1,"kind":"event","definition_id":"{definition_id}","output_id":"{output_id}","event_name":"e","severity":"INFO","fields":[{}],"static":[]}}"#,
        fields.join(",")
    );
    Arc::new(EncodingDefinition::from_json(json.as_bytes()).unwrap())
}

#[test]
fn a_record_refused_for_its_field_states_holds_no_more_than_an_accepted_one() {
    // Everything that could be held at once, in one 74 KB batch: 256 table entries, 4,096
    // records, a first record whose four IDs are 4,096 control characters each (six bytes of
    // refs JSON per character, 98 KB in all), and a last record with 128 absent fields.
    let control = "\u{1}".repeat(4_096);
    let escaped = "\\u0001".repeat(4_096);
    let ids = named(&escaped, &escaped, 1, |_| "status".into());
    let one = named("def_one", "out_one", 1, |_| "status".into());
    let short = named("def_wide", "out_wide", 128, |i| format!("f{i:03}"));
    // The same shape with 475-character names: its field-state JSON would be 62 KB, over the
    // 16 KiB a record may carry. The encoder refuses to send such a record, so the batch is
    // built against `short` and the lookup answers with this one, as a hostile sender's would.
    let long = named("def_wide", "out_wide", 128, |i| {
        format!("{i:03}{}", "n".repeat(472))
    });
    // IDs of plain text for building; the lookup answers `ids` for it.
    let plain_ids = named("def_ids", "out_ids", 1, |_| "status".into());

    let header = BatchHeader {
        stream_id: [7; 16],
        sequence: 1,
        seed: [9; 16],
        base_time_ns: 1_800_000_000_000_000_000,
        resource: &[("service.name", Value::Str("acme-api"))],
        schema_url: "",
    };
    let mut encoder = BatchEncoder::new(&header, MAX_OTLP_BYTES).unwrap();
    let binding = |observation_id, overlay_id, revision| Binding {
        observation_id,
        overlay_id,
        publication_revision: revision,
        code_function_name: None,
        code_file_path: None,
        code_line_number: None,
    };
    let first = encoder
        .add_definition(&plain_ids, &binding(&control, Some(&control), 0))
        .unwrap();
    let middle: Vec<u64> = (1..255)
        .map(|revision| {
            encoder
                .add_definition(&one, &binding("obs", None, revision))
                .unwrap()
        })
        .collect();
    let last = encoder
        .add_definition(&short, &binding("obs", None, 255))
        .unwrap();
    let value = [FieldValue::Value(Value::Int(1))];
    encoder.add_record(first, 0, None, &value).unwrap();
    for i in 0..4_094 {
        encoder
            .add_record(middle[i % middle.len()], i as u64, None, &value)
            .unwrap();
    }
    let absent = vec![FieldValue::Unusable(FieldState::LimitExceeded); 128];
    encoder.add_record(last, 0, None, &absent).unwrap();
    let batch = encoder.finish().unwrap();

    let lookup = |wide: &Arc<EncodingDefinition>| {
        let (ids, one, wide) = (ids.clone(), one.clone(), wide.clone());
        let (plain_id, one_id, wide_id) = (
            plain_ids.encoding_id(),
            one.encoding_id(),
            short.encoding_id(),
        );
        move |id: &[u8; 32]| {
            [(plain_id, &ids), (one_id, &one), (wide_id, &wide)]
                .into_iter()
                .find(|(known, _)| known == id)
                .map(|(_, definition)| definition.clone())
        }
    };

    let (refused, refusal_peak) = counted(&batch, MAX_OTLP_BYTES, lookup(&long));
    assert_eq!(refused, Err(DecodeError::LimitExceeded(Limit::FieldStates)));
    let (accepted, peak) = counted(&batch, MAX_OTLP_BYTES, lookup(&short));
    let otlp = accepted.unwrap();
    let (unknown, unknown_peak) = counted(&batch, MAX_OTLP_BYTES, |_| None);
    assert!(matches!(unknown, Err(DecodeError::UnknownDefinitions(_))));
    println!(
        "256 entries, 4,096 records, 98 KB of refs JSON, 128 absent fields: {} wire bytes; \
         refused for field states holding {refusal_peak} bytes; accepted ({otlp} OTLP bytes) \
         holding {} bytes beyond the request; refused for unknown definitions holding \
         {unknown_peak} bytes",
        batch.len(),
        peak - otlp,
    );
    assert!(
        refusal_peak <= DECODE_OVERHEAD_BYTES,
        "{refusal_peak} bytes"
    );
    assert!(
        unknown_peak <= DECODE_OVERHEAD_BYTES,
        "{unknown_peak} bytes"
    );
    assert!(
        peak <= otlp + DECODE_OVERHEAD_BYTES,
        "{} bytes",
        peak - otlp
    );
}

#[test]
fn the_encoder_measures_a_record_s_field_states_without_building_them() {
    // The sender's side of the same record: 128 absent fields with 475-character names. The
    // encoder only needs the size the decoder will write, so it refuses on the measurement.
    let long = named("def_wide", "out_wide", 128, |i| {
        format!("{i:03}{}", "n".repeat(472))
    });
    let short = named("def_wide", "out_wide", 128, |i| format!("f{i:03}"));
    let header = BatchHeader {
        stream_id: [7; 16],
        sequence: 1,
        seed: [9; 16],
        base_time_ns: 1_800_000_000_000_000_000,
        resource: &[("service.name", Value::Str("acme-api"))],
        schema_url: "",
    };
    let binding = Binding {
        observation_id: "obs",
        overlay_id: None,
        publication_revision: 1,
        code_function_name: None,
        code_file_path: None,
        code_line_number: None,
    };
    let absent = vec![FieldValue::Unusable(FieldState::LimitExceeded); 128];
    let mut encoder = BatchEncoder::new(&header, MAX_OTLP_BYTES).unwrap();
    let refused_slot = encoder.add_definition(&long, &binding).unwrap();
    let accepted_slot = encoder.add_definition(&short, &binding).unwrap();
    // One record first, so the batch's own buffers have grown before the measurement.
    encoder.add_record(accepted_slot, 0, None, &absent).unwrap();

    let (refused, refusal_peak) = peak_of(|| encoder.add_record(refused_slot, 0, None, &absent));
    assert_eq!(refused, Err(EncodeError::LimitExceeded(Limit::FieldStates)));
    let (accepted, peak) = peak_of(|| encoder.add_record(accepted_slot, 0, None, &absent));
    accepted.unwrap();
    println!(
        "encoder, one record of 128 absent fields: refused for field states holding \
         {refusal_peak} bytes; accepted holding {peak} bytes"
    );
    // The absent fields as borrowed pairs, and nothing sized by their names.
    assert!(refusal_peak <= 8 * 1024, "{refusal_peak} bytes");
    assert!(peak <= 8 * 1024, "{peak} bytes");
}
