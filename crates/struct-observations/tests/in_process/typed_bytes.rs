//! Version 2 reference vectors, independent of the Rust writer. To reconstruct:
//! hash the compact, key-sorted definition JSON, then use the full digest in
//! the v1 binding preimage (u64 little-endian lengths, one-byte option tags).
//! Take the low-address eight digest bytes as little-endian IDs. Pack the
//! table names/types header and rows in schema order, including unused slots
//! and null flags, then SHA-256 the whole insert. The one-int cases in
//! the parent use the same event header and 233-byte rows, with status in
//! Int1 and the other slots zeroed.

use struct_observation_codec::format2::{Completion, Contribution, Span, StatusCode};
use struct_observation_codec::{FieldState, SpanDefinition};
use struct_observations::typed;

use super::*;

const MIXED: &str = r#"{"definition_id":"def_mix","event_name":"mixed",
    "fields":[{"name":"tag","type":"string"},
        {"name":"count","type":"int"},
        {"name":"ready","type":"bool"},
        {"name":"ratio","type":"float"},
        {"name":"other","type":"int"},
        {"name":"ok","type":"bool"},
        {"name":"avg","type":"float"},
        {"name":"note","type":"string"}],
    "kind":"event","output_id":"out_mix","severity":"INFO",
    "static":[],"version":1}"#;
const EMPTY: &str = r#"{"definition_id":"def_empty","event_name":"empty",
    "fields":[],
    "kind":"event","output_id":"out_empty","severity":"INFO",
    "static":[],"version":1}"#;
const START: &str = r#"{"definition_id":"def_span",
    "fields":[],
    "kind":"span","output_id":"out_start","span_kind":"internal","span_name":{"literal":"start"},
    "static":[],"version":1}"#;
const UPDATE: &str = r#"{"definition_id":"def_span",
    "fields":[{"name":"tag","type":"string"},
        {"name":"count","type":"int"},
        {"name":"struct.span.name","type":"string"},
        {"name":"ok","type":"bool"}],
    "kind":"span","output_id":"out_span","span_kind":null,"span_name":{"field":"struct.span.name"},
    "static":[],"version":1}"#;
const DAY: u64 = 86_400_000_000_000;

fn wide() -> String {
    MIXED.replace("}],", r#"},{"name":"extra","type":"bool"}],"#)
}

fn fixture() -> Vec<u8> {
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let mixed = EncodingDefinition::from_json(MIXED.as_bytes()).unwrap();
    let mut current = binding("obs_one");
    let mut add = |b: &Binding<'_>| encoder.add_event_definition(&mixed, b).unwrap();
    let a = add(&current);
    current.overlay_id = Some("ov_1");
    let b = add(&current);
    current.publication_revision = 2;
    let c = add(&current);
    current.code_function_name = Some("work");
    let d = add(&current);
    current.code_file_path = Some("app.rs");
    let e = add(&current);
    current.code_line_number = Some(7);
    let f = add(&current);
    current.observation_id = "obs_other";
    let g = add(&current);

    let original = binding("obs_one");
    let empty = EncodingDefinition::from_json(EMPTY.as_bytes()).unwrap();
    let nine = EncodingDefinition::from_json(wide().as_bytes()).unwrap();
    let blank = encoder.add_event_definition(&empty, &original).unwrap();
    let bad = encoder.add_event_definition(&nine, &original).unwrap();
    let order = [a, a, b, a, b, c, d, e, f, g, a, blank, bad, a];
    for (position, slot) in order.into_iter().enumerate() {
        let fields = [
            FieldValue::Value(Value::Str("x")),
            FieldValue::Value(Value::Int(-7 - position as i64)),
            FieldValue::Value(Value::Bool(false)),
            FieldValue::Value(Value::Float(1.5)),
            FieldValue::Value(Value::Int(42)),
            FieldValue::Value(Value::Bool(true)),
            FieldValue::Unusable(FieldState::Missing),
            FieldValue::Truncated("cut"),
            FieldValue::Value(Value::Bool(true)),
        ];
        let count = match position {
            11 => 0,
            12 => 9,
            _ => 8,
        };
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: if position == 1 { BASE + 2 * DAY } else { BASE },
                trace: None,
                enclosing_span_id: None,
                fields: &fields[..count],
            })
            .unwrap();
    }

    let start = SpanDefinition::from_json(START.as_bytes()).unwrap();
    let update = SpanDefinition::from_json(UPDATE.as_bytes()).unwrap();
    let creator = encoder.add_span_definition(&start, &original).unwrap();
    let rename = encoder.add_span_definition(&update, &original).unwrap();
    encoder
        .add_span(&Span {
            trace_id: [3; 16],
            span_id: [4; 8],
            parent_span_id: None,
            flags: 1,
            trace_state: "",
            start_unix_nano: BASE + DAY,
            duration_ns: 50,
            status_code: StatusCode::Ok,
            status_message: "",
            completion: Completion::Ended,
            links: &[],
            contributions: &[
                Contribution {
                    slot: creator,
                    completion: Completion::Ended,
                    fields: &[],
                },
                Contribution {
                    slot: rename,
                    completion: Completion::Ended,
                    fields: &[
                        FieldValue::Value(Value::Str("y")),
                        FieldValue::Unusable(FieldState::Missing),
                        FieldValue::Truncated("read"),
                        FieldValue::Value(Value::Bool(true)),
                    ],
                },
            ],
        })
        .unwrap();
    encoder.finish(&Trailer::default()).unwrap()
}

fn checked(bytes: &[u8]) -> Processed<'_> {
    checked_with(bytes, &[MIXED, EMPTY, &wide(), START, UPDATE])
}

#[test]
fn v2_full_repaired_and_catalog_bodies_match_fixed_vectors() {
    assert_eq!(typed::SERIALISER_VERSION, 2);
    let bytes = fixture();
    let batch = checked(&bytes);
    assert_eq!(batch.refused.len(), 1);
    assert_eq!(batch.refused[0].reason, "signature_mismatch");
    assert_eq!(batch.accepted(), 14);
    assert_eq!(batch.event_insert_count(), 1);
    assert_eq!(batch.span_insert_count(), 1);
    assert_body(
        &batch.event_insert(0),
        "b517a0080721f58ffa67a2287dbded2e7886bbf80bcb829be3809dcc28c1f58d",
    );
    // Removing B from A,A,B,A leaves three consecutive uses of A.
    let stored = [2].into_iter().collect();
    assert_body(
        &batch.missing_event_rows(&stored).unwrap(),
        "aa9201ab859303b8c66d5af443b1df94c5ee91f73ef0b013f7bba2557436498d",
    );
    let all = (0..14).filter(|&i| i != 12).collect();
    assert!(batch.missing_event_rows(&all).is_none());
    assert_body(
        &batch.span_insert(0),
        "d3f68535f98d3cf50ef6821a0efae170b55a15310bac122816923ac092bd63bc",
    );
    let keys = batch.catalog_keys();
    // Four encodings, ten bindings and one resource. The refused definition
    // contributes none. The newest time for A precedes its last occurrence.
    assert_eq!(keys.len(), 15);
    let resource = keys.last().unwrap();
    assert_eq!(resource.table, typed::RESOURCES);
    assert_eq!(resource.id, 15_607_155_798_973_444_199);
    assert_eq!(resource.last_seen, 1_800_230_400);
    assert_body(
        &batch.catalog_insert(typed::ENCODINGS, &keys),
        "3c967b8a5d53742c2abac4b52c043e0ea5e1fdc331e038583ec89e6c5878badb",
    );
    assert_body(
        &batch.catalog_insert(typed::BINDINGS, &keys),
        "f6d735e869ee3330bd37708cb25b0b60386b7c3c655af9be3452d8aeda3a6289",
    );
}

/// The columns the combined writer takes hold the rows the RowBinary insert writes, byte for
/// byte: every binding, the empty and refused definitions, truncated and missing values, two
/// record days, with and without a deployment's leading columns.
#[test]
fn event_columns_hold_the_rows_the_rowbinary_insert_writes() {
    let bytes = fixture();
    let definitions: HashMap<_, _> = [MIXED, EMPTY, &wide(), START, UPDATE]
        .iter()
        .map(|text| {
            let definition = Definition::from_json(text.as_bytes()).unwrap();
            (definition.encoding_id(), Arc::new(definition))
        })
        .collect();
    let tenant = Prefix {
        columns: &[("Tenant", "String"), ("Region", "UInt16")],
        values: [
            typed::rowbinary_string("tenant-a"),
            7u16.to_le_bytes().to_vec(),
        ]
        .concat(),
    };
    for prefix in [Prefix::none(), tenant] {
        let columns = typed::columns(prefix.columns, &typed::EVENT_COLUMNS);
        let batch = process::process(
            &bytes,
            Origin::default(),
            prefix,
            &definitions,
            struct_observation_codec::MAX_OTLP_BYTES,
        );
        let insert = batch.event_insert(0);
        let header = typed::names_and_types(&[], &columns);
        assert!(insert.starts_with(&header));
        let rows = batch.event_rows().unwrap();
        assert_eq!(rows.count, 13);
        assert_eq!(rows.bytes, insert.len() - header.len());
        assert_eq!(rows.events.rowbinary_len(&columns), Some(rows.bytes));
        assert_eq!(rows.events.to_rowbinary(&columns), insert[header.len()..]);
        assert!(rows.events.heap_bytes() <= insert.len());
    }
}

/// The fixture's events through the combined writer, as columns into a Native block with its
/// all-default columns left out, store in ClickHouse exactly the rows its RowBinary insert stores.
#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn clickhouse_stores_the_columns_native_block_as_the_rowbinary_insert() {
    use struct_observations::combine::Written;

    let settings = store_settings("columns");
    let db = ClickHouse::with_inserts(settings.clone(), 8)
        .unwrap()
        .combining(waiting(Duration::from_millis(20)));
    create_tables(&db).await;
    let name = db.database();
    db.select(&format!(
        "CREATE TABLE {name}.reference AS {name}.{}",
        typed::EVENTS
    ))
    .await
    .unwrap();
    let bytes = fixture();
    let batch = checked(&bytes);
    let columns = &typed::EVENT_COLUMNS;
    let insert = batch.event_insert(0);
    db.insert_direct("reference", columns, false, insert.into())
        .await
        .unwrap();
    let mut rows = batch.event_rows().unwrap();
    rows.held = Some(db.reserve(batch.event_insert_bytes(0)).await.unwrap());
    let written = within(db.combiner().unwrap().write(columns, rows)).await;
    assert!(matches!(written, Written::Stored));
    let all = columns
        .iter()
        .map(|(column, _)| format!("`{column}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let events = format!("{name}.{}", typed::EVENTS);
    let reference = format!("{name}.reference");
    for (from, to) in [(&events, &reference), (&reference, &events)] {
        let missing = db
            .select(&format!(
                "SELECT count() FROM (SELECT {all} FROM {from} EXCEPT ALL SELECT {all} FROM {to}) \
                 FORMAT TSV"
            ))
            .await
            .unwrap();
        assert_eq!(missing.trim(), "0", "rows in {from} and not in {to}");
    }
    let counts = db
        .select(&format!(
            "SELECT count(), uniqExact(BatchSeed, Position) FROM {events} FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(counts.trim(), "13\t13");
    db.select("SYSTEM FLUSH LOGS").await.unwrap();
    let sent = db
        .select(&format!(
            "SELECT query FROM system.query_log WHERE type = 'QueryFinish' \
             AND query_kind = 'Insert' AND position(query, '`{name}`.`{}`') > 0 FORMAT TSV",
            typed::EVENTS
        ))
        .await
        .unwrap();
    assert!(sent.contains("FORMAT Native"), "{sent}");
    assert!(
        !sent.contains("`Float8`"),
        "an all-default column is left out: {sent}"
    );
    db.select(&format!("DROP DATABASE {name} SYNC"))
        .await
        .unwrap();
}

/// Event times at the edge of what a sorted Native block may hold, through the combined writer.
/// The table's sort key buckets `Timestamp` by `toStartOfInterval(Timestamp, 10 s)`, whose
/// seconds are UInt32: a batch inside the last such bucket goes as Native, one past it, at the end
/// of DateTime64(9) (i64::MAX ns) or past it goes as RowBinary, and a time past the type is stored
/// at its end. Every case holds the same RowBinary bytes as columns and stores the rows its own
/// RowBinary insert stores, at the same positions, and the writer's room comes back.
#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn times_at_the_bucket_edge_and_past_the_type_store_as_the_rowbinary_insert() {
    use struct_observations::combine::Written;

    const SECOND: u64 = 1_000_000_000;
    let last_bucket = u64::from(u32::MAX) / 10 * 10 * SECOND;
    let next_bucket = last_bucket + 10 * SECOND;
    let end = i64::MAX as u64;
    // Name, the batch's base time, its three event times, and whether it goes as Native.
    let cases = [
        (
            "last bucket",
            last_bucket - SECOND,
            [last_bucket, next_bucket - 1, last_bucket - 1],
            true,
        ),
        (
            "next bucket",
            next_bucket - SECOND,
            [next_bucket, next_bucket - 1, next_bucket + SECOND],
            false,
        ),
        (
            "type end",
            end - SECOND,
            [end, end - 1, end - SECOND],
            false,
        ),
        ("past the type", end + 1, [end + 1, u64::MAX, end], false),
    ];
    let settings = store_settings("edges");
    let db = ClickHouse::with_inserts(settings, 8)
        .unwrap()
        .combining(waiting(Duration::from_millis(20)));
    create_tables(&db).await;
    let name = db.database();
    db.select(&format!(
        "CREATE TABLE {name}.reference AS {name}.{}",
        typed::EVENTS
    ))
    .await
    .unwrap();
    let full = db.free();
    let columns = &typed::EVENT_COLUMNS;
    let header_len = typed::names_and_types(&[], columns).len();
    let definition = EncodingDefinition::from_json(ONE_INT.as_bytes()).unwrap();
    for (seed, (case, base, times, _)) in cases.iter().enumerate() {
        let header = BatchHeader {
            seed: [seed as u8 + 1; 16],
            base_time_ns: *base,
            ..header()
        };
        let mut encoder = BatchEncoder::new(&header).unwrap();
        let slot = encoder
            .add_event_definition(&definition, &binding("obs_one"))
            .unwrap();
        for (status, time) in times.iter().enumerate() {
            let fields = [FieldValue::Value(Value::Int(status as i64))];
            encoder
                .add_event(&Event {
                    slot,
                    time_unix_nano: *time,
                    trace: None,
                    enclosing_span_id: None,
                    fields: &fields,
                })
                .unwrap();
        }
        let bytes = encoder.finish(&Trailer::default()).unwrap();
        let batch = checked_with(&bytes, &[ONE_INT]);
        assert_eq!(batch.event_insert_count(), 1, "{case}");
        let insert = batch.event_insert(0);
        let mut rows = batch.event_rows().unwrap();
        assert_eq!(rows.positions, [0, 1, 2], "{case}");
        assert_eq!(
            rows.events.to_rowbinary(columns),
            insert[header_len..],
            "{case}"
        );
        db.insert_direct("reference", columns, false, insert.into())
            .await
            .unwrap();
        rows.held = Some(db.reserve(batch.event_insert_bytes(0)).await.unwrap());
        let written = within(db.combiner().unwrap().write(columns, rows)).await;
        assert!(matches!(written, Written::Stored), "{case}");
    }

    let all = columns
        .iter()
        .map(|(column, _)| format!("`{column}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let events = format!("{name}.{}", typed::EVENTS);
    let reference = format!("{name}.reference");
    for (from, to) in [(&events, &reference), (&reference, &events)] {
        let missing = db
            .select(&format!(
                "SELECT count() FROM (SELECT {all} FROM {from} EXCEPT ALL SELECT {all} FROM {to}) \
                 FORMAT TSV"
            ))
            .await
            .unwrap();
        assert_eq!(missing.trim(), "0", "rows in {from} and not in {to}");
    }
    let stored = db
        .select(&format!(
            "SELECT BatchSeed, groupArray(Position), groupArray(toUnixTimestamp64Nano(Timestamp)) \
             FROM (SELECT * FROM {events} ORDER BY Position) GROUP BY BatchSeed \
             ORDER BY BatchSeed FORMAT TSV"
        ))
        .await
        .unwrap();
    let stored: Vec<&str> = stored.lines().collect();
    assert_eq!(stored.len(), cases.len(), "{stored:?}");
    for ((case, _, times, _), line) in cases.iter().zip(&stored) {
        let clipped = times
            .iter()
            .map(|time| (*time).min(end).to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            line.ends_with(&format!("\t[0,1,2]\t[{clipped}]")),
            "{case}: {line}"
        );
    }
    let counts = db
        .select(&format!(
            "SELECT count(), uniqExact(BatchSeed, Position) FROM {events} FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(counts.trim(), "12\t12");
    db.select("SYSTEM FLUSH LOGS").await.unwrap();
    let sent = db
        .select(&format!(
            "SELECT if(position(query, 'FORMAT Native') > 0, 'Native', 'RowBinary') \
             FROM system.query_log WHERE type = 'QueryFinish' AND query_kind = 'Insert' \
             AND position(query, '`{name}`.`{}`') > 0 ORDER BY event_time_microseconds FORMAT TSV",
            typed::EVENTS
        ))
        .await
        .unwrap();
    let expected: Vec<&str> = cases
        .iter()
        .map(|(_, _, _, native)| if *native { "Native" } else { "RowBinary" })
        .collect();
    assert_eq!(sent.lines().collect::<Vec<_>>(), expected);
    assert_eq!(db.free(), full, "every insert permit and its room are back");
    db.select(&format!("DROP DATABASE {name} SYNC"))
        .await
        .unwrap();
}

async fn create_tables(db: &ClickHouse) {
    let name = db.database();
    db.select(&format!("CREATE DATABASE {name}")).await.unwrap();
    for (table, columns) in [
        (typed::EVENTS, typed::EVENT_COLUMNS.as_slice()),
        (typed::SPANS, typed::SPAN_COLUMNS.as_slice()),
        (typed::ENCODINGS, typed::ENCODING_COLUMNS.as_slice()),
        (typed::BINDINGS, typed::BINDING_COLUMNS.as_slice()),
        (typed::RESOURCES, typed::RESOURCE_COLUMNS.as_slice()),
    ] {
        let schema = columns
            .iter()
            .map(|(column, ty)| format!("`{column}` {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        let extra = if table == typed::EVENTS {
            ", IngestedAt DateTime64(9) DEFAULT now64(9)"
        } else {
            ""
        };
        db.select(&format!(
            "CREATE TABLE {name}.{table} ({schema}{extra}) ENGINE = MergeTree \
             ORDER BY tuple() SETTINGS non_replicated_deduplication_window = 10000"
        ))
        .await
        .unwrap();
    }
}

#[tokio::test]
#[ignore = "scripts/store-tests.sh --quick"]
async fn clickhouse_repairs_mixed_rows_and_keeps_span_slots_after_reconnect() {
    let settings = store_settings("typed");
    let connect = || {
        ClickHouse::with_inserts(settings.clone(), 8)
            .unwrap()
            .combining(waiting(Duration::from_millis(20)))
    };
    let bytes = fixture();
    let batch = checked(&bytes);
    let db = connect();
    create_tables(&db).await;
    // Start with only position 2 committed. Verify that body independently too.
    let others = (0..14).filter(|&i| i != 2).collect();
    let middle = batch.missing_event_rows(&others).unwrap();
    assert_body(
        &middle,
        "e502d2e7c219c2237b71c2b17ec50b51e8e629242e70ab68feb5fd10ccf2e056",
    );
    let columns = &typed::EVENT_COLUMNS;
    db.insert(typed::EVENTS, columns, middle.len(), || middle)
        .await
        .unwrap();
    drop(db);
    let name = &settings.database;
    for _ in 0..2 {
        let writer = TypedWriter {
            clickhouse: connect(),
            catalogs: CatalogCache::default(),
        };
        within(run::write_typed(&writer, &batch, Instant::now())).await;
        let positions = writer
            .clickhouse
            .select(&format!(
                "SELECT count(), uniqExact(BatchSeed, Position) FROM {name}.observation_events"
            ))
            .await
            .unwrap();
        assert_eq!(positions.trim(), "13\t13");
    }

    let db = connect();
    let events = db
        .select(&format!(
            "SELECT Position, EncodingId, BindingId, Int1, Int2, Float1, Float2, \
             Bools, StatePack, Str1, Str2 FROM {name}.observation_events ORDER BY Position FORMAT TSV"
        ))
        .await
        .unwrap();
    // Full ordered result, so both a duplicate and an absent position fail.
    // Missing field 6 and truncated field 7 give 0x81000000. Only bool 1 is set.
    let expected = [
        (0, "14146483913946774759"),
        (1, "14146483913946774759"),
        (2, "2028396168304828748"),
        (3, "14146483913946774759"),
        (4, "2028396168304828748"),
        (5, "9642932172264086634"),
        (6, "16001802149800001968"),
        (7, "17810752022014608271"),
        (8, "12839704974531896988"),
        (9, "9185918999526039851"),
        (10, "14146483913946774759"),
        (11, "14714806547542857701"),
        (13, "14146483913946774759"),
    ]
    .into_iter()
    .map(|(i, id)| {
        if i == 11 {
            format!("11\t17360176557462766903\t{id}\t0\t0\t0\t0\t0\t0\t\t\n")
        } else {
            let count = -7 - i;
            format!("{i}\t8858662657317209769\t{id}\t{count}\t42\t1.5\t0\t2\t2164260864\tx\tcut\n")
        }
    })
    .collect::<String>();
    assert_eq!(events, expected);

    let spans = db
        .select(&format!(
            "SELECT Contribution, EncodingId, BindingId, StatePack, Bools, Str1, Str2 \
             FROM {name}.observation_spans ORDER BY Contribution FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(
        spans,
        "0\t13804126173244261146\t882921982717628055\t0\t0\t\t\n\
         1\t11650187104028771850\t16547744127371960138\t2064\t1\ty\tread\n"
    );
    let encodings = db
        .select(&format!(
            "SELECT OutputId, SpanNameField, toUInt32(LastSeen), arrayStringConcat(FieldSlots, ',') \
             FROM {name}.observation_encodings ORDER BY OutputId FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(
        encodings,
        "out_empty\t-1\t1800057600\t\n\
         out_mix\t-1\t1800230400\tStr1,Int1,Bools.0,Float1,Int2,Bools.1,Float2,Str2\n\
         out_span\t2\t1800144000\tStr1,Int1,Str2,Bools.0\n\
         out_start\t-1\t1800144000\t\n"
    );
    let bindings = db
        .select(&format!(
            "SELECT count(), uniqExact(BindingId), \
             maxIf(toUInt32(LastSeen), BindingId = 14146483913946774759) \
             FROM {name}.observation_bindings FORMAT TSV"
        ))
        .await
        .unwrap();
    assert_eq!(bindings.trim(), "10\t10\t1800230400");
    db.select(&format!("DROP DATABASE {name} SYNC"))
        .await
        .unwrap();
}
