//! A writer whose tables predate the tail columns (migration 0042) sets
//! [`set_tail_columns`]`(TailColumns::Absent)` once at startup. It then writes as it did before the
//! tail existed: a record of more than eight fields is refused alone as `signature_mismatch`, the
//! records beside it keep their head inserts, and no insert names a tail column. Every test here
//! sets `Absent`, the switch being one per process, so none of them runs beside a test of the
//! default.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use struct_observation_codec::format2::{
    AttributeValue, BatchEncoder, BatchHeader, Completion, Contribution, Event, RecordKind, Scope,
    Span, StatusCode, Trailer,
};
use struct_observation_codec::{
    Binding, Definition, EncodingDefinition, FieldValue, SpanDefinition, Value,
};
use struct_observations::channel::channel;
use struct_observations::clickhouse::{CatalogCache, ClickHouse, Settings, INSERTS_IN_FLIGHT};
use struct_observations::collector::CollectorSink;
use struct_observations::dead_letter_table::ClickHouseDeadLetters;
use struct_observations::deadletter::{self, Kept};
use struct_observations::installation::{Installation, InstallationCounts};
use struct_observations::process::{self, Origin, Processed};
use struct_observations::run::{self, TypedWriter};
use struct_observations::store::MemoryEncodings;
use struct_observations::typed::{
    set_tail_columns, Prefix, TailColumns, EVENT_COLUMNS, SPAN_COLUMNS,
};

const BASE: u64 = 1_800_000_000_000_000_000;
/// The first migration whose columns an `Absent` writer must not name.
const TAIL_MIGRATION: u32 = 42;

fn header(seed: u8) -> BatchHeader<'static> {
    BatchHeader {
        stream_id: [5; 16],
        sequence: 1,
        seed: [seed; 16],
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
    }
}

fn binding() -> Binding<'static> {
    Binding {
        observation_id: "obs_tail",
        overlay_id: None,
        publication_revision: 1,
        code_function_name: None,
        code_file_path: None,
        code_line_number: None,
    }
}

/// `width` fields `f1`, `f2`, ..., their types repeating int, float, bool, string, as JSON.
fn fields(width: usize) -> String {
    (0..width)
        .map(|i| {
            let kind = ["int", "float", "bool", "string"][i % 4];
            format!(r#"{{"name":"f{}","type":"{kind}"}}"#, i + 1)
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn event_definition(width: usize) -> String {
    format!(
        r#"{{"version":1,"kind":"event","definition_id":"def_e{width}","output_id":"out_e{width}","event_name":"event{width}","severity":"INFO","fields":[{}],"static":[]}}"#,
        fields(width)
    )
}

/// A span creator of `width` fields, or an update of `width` fields whose first is its name.
fn span_definition(id: &str, width: usize, update: bool) -> String {
    let (kind, name, fields) = if update {
        let rest = fields(width - 1);
        let named = r#"{"name":"struct.span.name","type":"string"}"#;
        let fields = if rest.is_empty() {
            named.to_string()
        } else {
            format!("{named},{rest}")
        };
        (
            "null".to_string(),
            r#"{"field":"struct.span.name"}"#.to_string(),
            fields,
        )
    } else {
        (
            r#""internal""#.to_string(),
            format!(r#"{{"literal":"op{id}"}}"#),
            fields(width),
        )
    };
    format!(
        r#"{{"version":1,"kind":"span","definition_id":"def_s{id}","output_id":"out_s{id}","span_kind":{kind},"span_name":{name},"fields":[{fields}],"static":[]}}"#
    )
}

fn values(width: usize) -> Vec<FieldValue<'static>> {
    (0..width)
        .map(|i| match i % 4 {
            0 => FieldValue::Value(Value::Int(i as i64 + 100)),
            1 => FieldValue::Value(Value::Float(i as f64 + 0.25)),
            2 => FieldValue::Value(Value::Bool(i % 8 == 2)),
            _ => FieldValue::Value(Value::Str("v")),
        })
        .collect()
}

/// A batch of one event under each of `events`' widths, then one span for each of `spans`: a
/// creator of its first width and an update of each later one. With the definitions the store
/// holds for them.
fn batch(seed: u8, events: &[usize], spans: &[&[usize]]) -> (Vec<u8>, Vec<String>) {
    let mut encoder = BatchEncoder::new(&header(seed)).unwrap();
    let mut known = Vec::new();
    for width in events {
        let text = event_definition(*width);
        let definition = EncodingDefinition::from_json(text.as_bytes()).unwrap();
        let slot = encoder
            .add_event_definition(&definition, &binding())
            .unwrap();
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: BASE,
                trace: None,
                enclosing_span_id: None,
                fields: &values(*width),
            })
            .unwrap();
        known.push(text);
    }
    for (id, widths) in spans.iter().enumerate() {
        let mut slots = Vec::new();
        let mut fields = Vec::new();
        for (j, width) in widths.iter().enumerate() {
            let text = span_definition(&format!("{id}_{j}"), *width, j > 0);
            let definition = SpanDefinition::from_json(text.as_bytes()).unwrap();
            slots.push(
                encoder
                    .add_span_definition(&definition, &binding())
                    .unwrap(),
            );
            fields.push(if j > 0 {
                let mut named = vec![FieldValue::Value(Value::Str("renamed"))];
                named.extend(values(width - 1));
                named
            } else {
                values(*width)
            });
            known.push(text);
        }
        let contributions: Vec<Contribution<'_>> = slots
            .iter()
            .zip(&fields)
            .map(|(slot, fields)| Contribution {
                slot: *slot,
                completion: Completion::Ended,
                fields,
            })
            .collect();
        encoder
            .add_span(&Span {
                trace_id: [7; 16],
                span_id: [u8::try_from(id).unwrap() + 1; 8],
                parent_span_id: None,
                flags: 1,
                trace_state: "",
                start_unix_nano: BASE,
                duration_ns: 1_000,
                status_code: StatusCode::Unset,
                status_message: "",
                completion: Completion::Ended,
                links: &[],
                contributions: &contributions,
            })
            .unwrap();
    }
    (encoder.finish(&Trailer::default()).unwrap(), known)
}

fn checked<'a>(batch: &'a [u8], known: &[String]) -> Processed<'a> {
    let definitions: HashMap<_, _> = known
        .iter()
        .map(|text| {
            let definition = Definition::from_json(text.as_bytes()).unwrap();
            (definition.encoding_id(), Arc::new(definition))
        })
        .collect();
    process::process(
        batch,
        Origin::default(),
        Prefix::none(),
        &definitions,
        struct_observation_codec::MAX_OTLP_BYTES,
    )
}

/// Events and span contributions of one to eight fields are planned in the head columns alone. An
/// event of nine or 121 fields is refused as `signature_mismatch`, and so is a span with a
/// contribution of nine, whole, under its creator's encoding: its narrow contributions write no row
/// either. Neither adds a tail column
/// to the inserts of the others, and a span of two narrow contributions is written.
#[test]
fn records_of_more_than_eight_fields_are_refused_and_the_rest_keep_the_head_columns() {
    set_tail_columns(TailColumns::Absent);
    let (bytes, known) = batch(
        11,
        &[1, 9, 8, 121],
        &[&[2], &[9], &[8], &[2, 9], &[2, 3], &[9, 3]],
    );
    let processed = checked(&bytes, &known);
    let id = |text: &String| {
        Definition::from_json(text.as_bytes())
            .unwrap()
            .encoding_id()
    };
    let refused: Vec<_> = processed
        .refused
        .iter()
        .map(|r| (r.encoding_id, r.reason))
        .collect();
    assert_eq!(
        refused,
        [1, 3, 5, 7, 11].map(|i| (Some(id(&known[i])), "signature_mismatch")),
        "the nine- and 121-field events, and each span with a nine-field contribution, by its creator"
    );
    assert_eq!(processed.event_columns(), EVENT_COLUMNS);
    assert_eq!(processed.event_insert_count(), 1);
    assert!(processed.event_insert(0).windows(4).all(|w| w != b"Tail"));
    assert_eq!(processed.span_columns(), SPAN_COLUMNS);
    assert_eq!(processed.span_insert_count(), 1);
    assert!(processed.span_insert(0).windows(4).all(|w| w != b"Tail"));
}

/// Against ClickHouse at migrations 0001 to 0041 (no tail column), through the real loop. One batch:
/// a nine-field event between two narrow ones, then four spans of two contributions each: a narrow
/// creator with a nine-field update, two narrow ones, a nine-field creator with a narrow update
/// and two narrow ones again. The batch is acknowledged. The narrow events and every contribution
/// of the narrow spans are stored with their values; each refused record is one
/// `signature_mismatch` dead letter that keeps the whole record, and the refused spans write no
/// row. No insert names a tail column or fails.
#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn wide_records_are_dead_lettered_whole_before_the_tail_columns() {
    set_tail_columns(TailColumns::Absent);
    let endpoint = std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_URL").unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"));
    let settings = Settings {
        endpoint: endpoint.clone(),
        username: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_USER").unwrap(),
        password: std::env::var("STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD").unwrap(),
        database: format!("tail_absent_{}", std::process::id()),
        timeout: Duration::from_secs(10),
    };
    let db = settings.database.clone();
    let admin = ClickHouse::with_inserts(settings.clone(), 1).unwrap();
    admin
        .select(&format!("DROP DATABASE IF EXISTS {db} SYNC"))
        .await
        .unwrap();
    admin
        .select(&format!("CREATE DATABASE {db}"))
        .await
        .unwrap();
    for migration in struct_telemetry::migrations::all()
        .into_iter()
        .filter(|m| m.version < TAIL_MIGRATION)
    {
        for statement in migration.statements(&db) {
            admin.select(&statement).await.unwrap();
        }
    }
    let tail = admin
        .select(&format!(
            "SELECT count() FROM system.columns WHERE database = '{db}' AND name LIKE 'Tail%' \
             FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(tail.trim(), "0", "no tail column before 0042");

    let (bytes, known) = batch(12, &[1, 9, 8], &[&[2, 9], &[2, 3], &[9, 3], &[2, 3]]);
    let store = MemoryEncodings::new();
    for text in &known {
        store.insert(text).unwrap();
    }
    let installation = Installation::new(store);
    let collector = CollectorSink::new(&endpoint).unwrap();
    let dead_letters = ClickHouseDeadLetters::new(settings.clone()).unwrap();
    let typed = TypedWriter {
        clickhouse: ClickHouse::with_inserts(settings.clone(), INSERTS_IN_FLIGHT).unwrap(),
        catalogs: CatalogCache::default(),
    };
    let (sender, source) = channel(1 << 20);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let consumer = tokio::spawn(async move {
        let mut counts = InstallationCounts::default();
        run::run_window(
            &source,
            &installation,
            &collector,
            &dead_letters,
            &mut counts,
            &typed,
            run::Window::default(),
            usize::MAX,
            async {
                let _ = stopped.await;
            },
        )
        .await;
    });
    let acknowledged = sender.send(bytes, 1_800_000_000_000).await.unwrap();
    let acknowledged = tokio::time::timeout(Duration::from_secs(30), acknowledged)
        .await
        .expect("the batch is acknowledged");
    assert_eq!(acknowledged, Ok(()));

    let stored = admin
        .select(&format!(
            "SELECT Position, Int1 FROM {db}.observation_events \
             WHERE BatchSeed = unhex(repeat('0C', 16)) ORDER BY Position FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(
        stored, "0\t100\n2\t100\n",
        "the narrow events, at their positions"
    );
    let letters = admin
        .select(&format!(
            "SELECT Reason, hex(Envelope) FROM {db}.observation_dead_letters FORMAT TSV"
        ))
        .await
        .unwrap();
    let mut kept: Vec<(u64, RecordKind, usize)> = letters
        .lines()
        .map(|line| {
            let (reason, envelope) = line.split_once('\t').unwrap();
            assert_eq!(reason, "signature_mismatch");
            let envelope = hex::decode(envelope).unwrap();
            let letter = deadletter::decode(&envelope).unwrap();
            assert_eq!(letter.reason, "signature_mismatch");
            let Kept::Record(record) = letter.kept else {
                panic!("a record, not a batch");
            };
            (record.position, record.kind, record.entries.len())
        })
        .collect();
    kept.sort_by_key(|(position, _, _)| *position);
    assert_eq!(
        kept,
        [
            (1, RecordKind::Event, 1),
            (3, RecordKind::Span, 2),
            (5, RecordKind::Span, 2),
        ],
        "the nine-field event, and each span with a nine-field contribution with both its entries"
    );
    let spans = admin
        .select(&format!(
            "SELECT hex(SpanId), Contribution, Contributions, Int1 FROM {db}.observation_spans \
             ORDER BY SpanId, Contribution FORMAT TSV"
        ))
        .await
        .unwrap();
    let narrow = ["02", "04"].map(|id| {
        let id = id.repeat(8);
        format!("{id}\t0\t2\t100\n{id}\t1\t2\t100\n")
    });
    assert_eq!(
        spans,
        narrow.concat(),
        "both contributions of each narrow span, none of the others"
    );

    admin.select("SYSTEM FLUSH LOGS").await.unwrap();
    let inserts = admin
        .select(&format!(
            "SELECT countIf(type = 'QueryFinish'), countIf(type != 'QueryFinish'), \
             countIf(position(query, 'Tail') > 0) FROM system.query_log \
             WHERE query_kind = 'Insert' AND has(databases, '{db}') AND type != 'QueryStart' \
             FORMAT TSV"
        ))
        .await
        .unwrap();
    let inserts: Vec<&str> = inserts.trim().split('\t').collect();
    assert_ne!(inserts[0], "0", "the inserts finished");
    assert_eq!(
        inserts[1..],
        ["0", "0"],
        "none failed, none named a tail column"
    );

    drop(sender);
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(30), consumer)
        .await
        .unwrap()
        .unwrap();
    admin
        .select(&format!("DROP DATABASE {db} SYNC"))
        .await
        .unwrap();
}
