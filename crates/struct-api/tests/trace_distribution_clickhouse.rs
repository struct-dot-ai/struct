//! The distribution of trace durations over more traces than a statement can hold IDs for, through
//! the query route on a disposable ClickHouse.

mod clickhouse_support;
mod wide_support;

use std::sync::Arc;

use chrono::{DateTime, DurationRound, SecondsFormat, TimeDelta, Utc};
use serde_json::{json, Value};
use struct_api::store::telemetry::encodings::StoredEncodings;
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_ql::scope::ReadScope;
use struct_telemetry::ClickHouse;
use wide_support::{answer, answer_from, catalog_row, connection, encoding_id, outcome_from};

/// Each trace's one OpenTelemetry span. ClickHouse holds this many IDs in more than the query
/// route's 500 MB.
const TRACES: u64 = 2_400_000;

fn log_buckets(result: &Value) -> Vec<(f64, u64)> {
    result["result"]["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["lower"].as_f64().unwrap(), b["count"].as_u64().unwrap()))
        .filter(|(_, count)| *count > 0)
        .collect()
}

/// Trace `n` holds an OpenTelemetry span of 4 ms, or of no time when `n` is odd; every fourth also
/// an Observation span of 28 ms that starts 100 ms after it, so that trace takes 128 ms.
#[tokio::test]
#[ignore]
async fn millions_of_traces_are_counted_exactly_within_the_memory_limit() {
    let db = "struct_api_trace_distribution";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let at = Utc::now().duration_trunc(TimeDelta::minutes(1)).unwrap() - TimeDelta::minutes(5);
    let start = at.timestamp_micros();
    let (id, encoding) = encoding_id(1);
    let fields = [("typed.key".to_string(), "string")];
    for statement in [
        format!(
            "INSERT INTO {db}.observation_bindings VALUES \
             ({encoding}, {encoding}, 'request', '', 1, NULL, NULL, NULL, now())"
        ),
        format!(
            "INSERT INTO {db}.observation_resources VALUES \
             (7, '', map('typed.host', 'host'), '', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
             SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}",
            catalog_row(encoding, &fields, -1)
        ),
        format!(
            "INSERT INTO {db}.otel_traces (Timestamp, ServiceName, TraceId, SpanId, SpanAttributes, Duration) \
             SELECT fromUnixTimestamp64Micro({start} - number * 1000, 'UTC'), 'otel', \
             lower(hex(sipHash128(number))), toString(number), \
             map('tier', if(number % 3 = 0, 'gold', 'basic')), if(number % 2 = 0, 4000000, 0) \
             FROM numbers({TRACES})"
        ),
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contributions, Timestamp, Duration, TraceId, SpanId, StatePack, Str1) \
             SELECT 'typed', {encoding}, {encoding}, 7, 1, \
             fromUnixTimestamp64Micro({start} - number * 1000 + 100000, 'UTC'), 28000000, \
             sipHash128(number), reinterpretAsFixedString(number + 1), 0, \
             if(number < 40, 'rare', 'usual') FROM numbers({TRACES}) WHERE number % 4 = 0"
        ),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let definition = json!({
        "kind": "span", "version": 1, "static": [], "definition_id": "def_span",
        "output_id": "out_span", "span_name": {"literal": "typed request"}, "span_kind": "internal",
        "fields": [{"name": "typed.key", "type": "string"}]
    });
    let telemetry =
        Telemetry::new(Arc::new(ClickHouseTelemetry::new(admin.clone(), db))).with_encodings(
            Arc::new(StoredEncodings::new(1, vec![(id, definition.to_string())])),
        );
    let document = |filter: Option<&str>, buckets: Value| {
        let mut query = json!({"name": "spans", "signal": "traces"});
        if let Some(filter) = filter {
            query["filter"] = json!(filter);
        }
        let mut document = json!({
            "result": "distribution", "count": "traces", "field": "duration", "queries": [query]
        });
        for (name, value) in buckets.as_object().unwrap() {
            document[name] = value.clone();
        }
        document
    };
    let log = || json!({"scale": "log"});
    let (none, short, long) = (0.0, 4.0, 128.0);
    for (filter, expected) in [
        (
            None,
            vec![(none, TRACES / 2), (short, TRACES / 4), (long, TRACES / 4)],
        ),
        // Matched by the Observation span, a trace still counts its other span's time.
        (Some("service.name = 'typed'"), vec![(long, TRACES / 4)]),
        // A field no Observation span has.
        (
            Some("tier = 'gold'"),
            vec![
                (none, TRACES / 6),
                (short, TRACES / 12),
                (long, TRACES / 12),
            ],
        ),
        (
            Some("tier = 'gold' OR service.name = 'typed'"),
            vec![(none, TRACES / 6), (short, TRACES / 12), (long, TRACES / 4)],
        ),
        (Some("typed.key = 'rare'"), vec![(long, 10)]),
    ] {
        let found = answer(&telemetry, at, document(filter, log())).await;
        assert_eq!(log_buckets(&found), expected, "{filter:?}");
    }
    // Equal widths of 32 ms, from the shortest trace to the longest, then by hour too.
    let found = answer(&telemetry, at, document(None, json!({"buckets": 4}))).await;
    let counts: Vec<u64> = found["result"]["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["count"].as_u64().unwrap())
        .collect();
    assert_eq!(counts, [TRACES / 4 * 3, 0, 0, TRACES / 4]);
    let heatmap = document(
        Some("service.name = 'otel'"),
        json!({"buckets": 4, "step": "1h"}),
    );
    let found = answer(&telemetry, at, heatmap).await;
    let steps = found["result"]["steps"].as_array().unwrap();
    let last: u64 = steps.iter().map(|s| s["counts"][3].as_u64().unwrap()).sum();
    assert_eq!(last, TRACES / 4);
    admin
        .execute(&format!("DROP DATABASE {db} SYNC"), &[])
        .await
        .unwrap();
}

/// The next test's traces. They start 15 ms apart from an hour before its range, none on the edge of
/// an hour.
const SPREAD: u64 = 960_000;
const HOUR: i64 = 3_600_000;
/// An Observation span starts this long after its trace's OpenTelemetry span, and takes `TYPED_MS`.
const LATER: i64 = 90 * 60_000;
const TYPED_MS: i64 = 1_000;

/// Which spans a filter matches: OpenTelemetry's, and the Observation spans of trace `n`.
type Matches = (bool, fn(u64) -> bool);

/// The heatmap, in 4 buckets, of the traces with a matching span in `read`. A trace's duration covers
/// each of its spans in `read`, whichever of them match, except the Observation spans of the traces
/// that `leaves_out` picks. Such a span can still match, and its trace counts if it has another span
/// there. Times are milliseconds from `zero`, and each step is labelled `shift` after its own start.
fn heatmap(
    zero: DateTime<Utc>,
    (otel, typed): Matches,
    leaves_out: fn(u64) -> bool,
    read: (i64, i64),
    (step, text): (i64, &str),
    shift: i64,
) -> Value {
    let traces: Vec<(i64, i64)> = (0..SPREAD)
        .filter_map(|n| {
            let first = n as i64 * 15 + 7 - HOUR;
            let later = (first + LATER, first + LATER + TYPED_MS, typed(n));
            let mut within = vec![(first, first, otel), later];
            within.retain(|(at, ..)| read.0 < *at && *at < read.1);
            let matched = within.iter().any(|s| s.2);
            within.retain(|s| *s != later || !leaves_out(n));
            let start = within.iter().map(|s| s.0).min()?;
            let finish = within.iter().map(|s| s.1).max()?;
            matched.then_some((start, finish - start))
        })
        .collect();
    let shortest = traces.iter().map(|t| t.1).min().unwrap() as f64;
    let longest = traces.iter().map(|t| t.1).max().unwrap() as f64;
    let width = (longest - shortest) / 4.0;
    let mut steps = vec![[0u64; 4]; ((read.1 - read.0) / step) as usize];
    for (start, duration) in traces {
        let bucket = (((duration as f64 - shortest) / width) as usize).min(3);
        steps[((start - read.0) / step) as usize][bucket] += 1;
    }
    let buckets: Vec<Value> = (0..4)
        .map(|i| {
            let count: u64 = steps.iter().map(|counts| counts[i]).sum();
            let lower = shortest + i as f64 * width;
            json!({"lower": lower, "upper": lower + width, "count": count})
        })
        .collect();
    let steps: Vec<Value> = steps
        .iter()
        .enumerate()
        .map(|(i, counts)| {
            let at = zero + TimeDelta::milliseconds(read.0 + shift + i as i64 * step);
            json!({"bucket": at.to_rfc3339_opts(SecondsFormat::Secs, true), "counts": counts})
        })
        .collect();
    json!({"buckets": buckets, "step": text, "steps": steps})
}

/// Every trace has an OpenTelemetry span, and an Observation span `LATER` after it. Of every four
/// Observation spans, one has no update, one has an update that is stored, one has a resource that
/// isn't, and one has an update that isn't. A filter can't match what isn't stored, but the span
/// still counts in its trace's duration. Only where an update can rename a span is one whose update
/// isn't stored left out, with or without a filter. Its trace still counts where that span alone
/// matches.
#[tokio::test]
#[ignore]
async fn a_filter_chooses_traces_and_never_changes_their_durations() {
    let db = "struct_api_trace_distribution_filters";
    let admin = clickhouse_support::fresh(&connection(), db, true).await;
    let zero = Utc::now().duration_trunc(TimeDelta::hours(1)).unwrap() - TimeDelta::hours(5);
    let start = zero.timestamp_millis() - HOUR + 7;
    let (created, creator) = encoding_id(1);
    let (updated, update) = encoding_id(2);
    let typed_span = |number: u64, contribution: u64, outcome: &str, which: &str| {
        format!(
            "INSERT INTO {db}.observation_spans (ServiceName, EncodingId, BindingId, ResourceId, \
             Contribution, Contributions, Timestamp, Duration, TraceId, SpanId, StatePack, Str1) \
             SELECT 'typed', {number}, {number}, if(number % 4 = 2, 8, 7), {contribution}, \
             if(number % 4 IN (1, 3), 2, 1), \
             fromUnixTimestamp64Milli({start} + number * 15 + {LATER}, 'UTC'), {TYPED_MS} * 1000000, \
             sipHash128(number), reinterpretAsFixedString(number + 1), 0, '{outcome}' \
             FROM numbers({SPREAD}) WHERE {which}"
        )
    };
    let update_row = catalog_row(update, &[("outcome".to_string(), "string")], -1);
    for statement in [
        format!(
            "INSERT INTO {db}.observation_bindings SELECT id, id, 'request', '', 1, NULL, NULL, \
             NULL, now() FROM (SELECT arrayJoin([{creator}, {update}]) AS id)"
        ),
        format!(
            "INSERT INTO {db}.observation_resources VALUES \
             (7, '', map('env', 'prod'), '', '', '', map(), now())"
        ),
        format!(
            "INSERT INTO {db}.observation_encodings (EncodingId, SpanKind, SpanNameLiteral, \
             SpanNameField, FieldNames, FieldSlots, StaticAttributes, LastSeen) VALUES {}, {}",
            catalog_row(creator, &[("typed.key".to_string(), "string")], -1),
            update_row.replace("'Internal'", "''")
        ),
        format!(
            "INSERT INTO {db}.otel_traces (Timestamp, ServiceName, TraceId, SpanId, \
             ResourceAttributes, SpanAttributes, Duration) \
             SELECT fromUnixTimestamp64Milli({start} + number * 15, 'UTC'), 'otel', \
             lower(hex(sipHash128(number))), toString(number), map('env', 'prod'), \
             map('outcome', 'ok'), 0 FROM numbers({SPREAD})"
        ),
        typed_span(creator, 0, "", "1"),
        typed_span(update, 1, "ok", "number % 4 = 1"),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let definition = |name: &str, field: &str| {
        json!({
            "kind": "span", "version": 1, "static": [], "definition_id": format!("def_{name}"),
            "output_id": format!("out_{name}"), "fields": [{"name": field, "type": "string"}]
        })
    };
    let mut whole_span = definition("span", "typed.key");
    whole_span["span_name"] = json!({"literal": "typed request"});
    whole_span["span_kind"] = json!("internal");
    let encodings_with = |update: &Value| {
        let stored = [(&created, &whole_span), (&updated, update)];
        let stored = stored.map(|(id, definition)| (id.clone(), definition.to_string()));
        Arc::new(StoredEncodings::new(1, stored.to_vec()))
    };
    let encodings = encodings_with(&definition("update", "outcome"));
    // A reader whose login has `inherited` settings and that sends `fixed` ones with every read.
    let user = "struct_api_trace_distribution_reader";
    for statement in [
        format!("DROP USER IF EXISTS {user}"),
        format!(
            "CREATE USER {user} IDENTIFIED WITH plaintext_password BY 'reader' \
             SETTINGS set_overflow_mode = 'break'"
        ),
        format!("GRANT SELECT ON {db}.* TO {user}"),
        format!("GRANT SELECT ON system.view_refreshes TO {user}"),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
    let reader = |breaks: bool, fixed: &[(&str, &str)]| {
        let mut login = connection();
        if breaks {
            (login.user, login.password) = (user.into(), "reader".into());
        }
        let fixed = fixed.iter().map(|(n, v)| (n.to_string(), v.to_string()));
        let client = ClickHouse::new(login).unwrap();
        let scope = ReadScope::single(db);
        let reads = ClickHouseTelemetry::scoped(client, scope, fixed.collect()).unwrap();
        Telemetry::new(Arc::new(reads)).with_encodings(encodings.clone())
    };
    let ask = |filter: Option<&str>, step: &str, shift: Option<&str>| {
        let mut query = json!({"name": "spans", "signal": "traces"});
        for (name, value) in [("filter", filter), ("shift", shift)] {
            if let Some(value) = value {
                query[name] = json!(value);
            }
        }
        json!({
            "result": "distribution", "count": "traces", "field": "duration", "buckets": 4,
            "step": step, "queries": [query]
        })
    };
    let at = |ms: i64| zero + TimeDelta::milliseconds(ms);
    let end = at(3 * HOUR - 60_000);
    let nothing: fn(u64) -> bool = |_| false;
    let hourly = |matches: Matches| heatmap(zero, matches, nothing, (0, 3 * HOUR), (HOUR, "1h"), 0);

    let every: Matches = (true, |_| true);
    let later: Matches = (false, |_| true);
    let resource: Matches = (true, |n| n % 4 != 2);
    let outcome: Matches = (true, |n| n % 4 == 1);
    let whole = reader(false, &[]);
    for (filter, matches) in [
        (None, every),
        // More traces than a statement holds the IDs of.
        (Some("service.name = 'typed'"), later),
        (Some("resource.env = 'prod'"), resource),
        (Some("outcome = 'ok'"), outcome),
        // Few enough to hold.
        (
            Some("service.name = 'typed' AND outcome = 'ok'"),
            (false, outcome.1),
        ),
    ] {
        let found = answer_from(&whole, end, zero, ask(filter, "1h", None)).await;
        assert_eq!(found["result"], hourly(matches), "{filter:?}");
    }

    // The range an hour earlier, under its own hours, and a step too narrow for the range.
    let found = answer_from(&whole, end, at(HOUR), ask(None, "1h", Some("1h"))).await;
    let earlier = heatmap(zero, every, nothing, (0, 2 * HOUR), (HOUR, "1h"), HOUR);
    assert_eq!(found["result"], earlier);
    let filter = Some("resource.env = 'prod'");
    let found = answer_from(&whole, end, zero, ask(filter, "5s", None)).await;
    let mut widened = heatmap(zero, resource, nothing, (0, 3 * HOUR), (10_000, "10s"), 0);
    widened["requestedStep"] = json!("5s");
    assert_eq!(found["result"], widened);
    let none = ask(Some("service.name = 'none'"), "1h", None);
    let found = answer_from(&whole, end, zero, none).await;
    let empty = json!({"buckets": [], "step": "1h", "steps": []});
    assert_eq!(found["result"], empty);

    // Where the update can rename a span, the span that lacks its update is in no trace's duration.
    let mut renaming = definition("update", "outcome");
    renaming["span_name"] = json!({"field": "outcome"});
    let renamed = reader(false, &[]).with_encodings(encodings_with(&renaming));
    let typed = Some("service.name = 'typed'");
    // The last filter matches few enough traces to hold in 2 hours, and more in 3.
    for (filter, matches, hours) in [
        (None, every, 3),
        (filter, resource, 3),
        (typed, later, 2),
        (typed, later, 3),
    ] {
        let end = at(hours * HOUR - 60_000);
        let found = answer_from(&renamed, end, zero, ask(filter, "1h", None)).await;
        let lacks: fn(u64) -> bool = |n| n % 4 == 3;
        let expected = heatmap(zero, matches, lacks, (0, hours * HOUR), (HOUR, "1h"), 0);
        assert_eq!(
            found["result"], expected,
            "renamed, {filter:?}, {hours} hours"
        );
    }

    // A login or a reader that stops a set at its limit without an error still counts every trace.
    let stops = [("set_overflow_mode", "break")];
    for (name, telemetry) in [
        ("inherited", reader(true, &[])),
        ("fixed", reader(false, &stops)),
    ] {
        let found = answer_from(&telemetry, end, zero, ask(filter, "1h", None)).await;
        assert_eq!(found["result"], hourly(resource), "{name}");
    }
    // A reader's own limit on groups refuses the read. It never answers from some of the traces.
    let limited = reader(false, &[("max_rows_to_group_by", "100000")]);
    for filter in [None, filter] {
        let answer = outcome_from(&limited, end, zero, ask(filter, "1h", None)).await;
        let error = answer["error"].as_str().unwrap_or_default();
        assert!(error.contains("TOO_MANY_ROWS"), "{filter:?}: {answer}");
    }

    for statement in [
        format!("DROP USER {user}"),
        format!("DROP DATABASE {db} SYNC"),
    ] {
        admin.execute(&statement, &[]).await.unwrap();
    }
}
