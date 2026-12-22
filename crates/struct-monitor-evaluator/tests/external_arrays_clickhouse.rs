//! Arrays the evaluator moves into its request's external table read back as the form fields it
//! sends otherwise, from a real ClickHouse. Not run by default: each test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_EVALUATOR_TEST_CLICKHOUSE_URL=http://127.0.0.1:8123 \
//! STRUCT_EVALUATOR_TEST_CLICKHOUSE_USER=default STRUCT_EVALUATOR_TEST_CLICKHOUSE_PASSWORD=... \
//! cargo test -p struct-monitor-evaluator --test external_arrays_clickhouse -- --ignored
//! ```
//!
//! - A String array split into two pieces, with empty strings, duplicates, quotes, backslashes,
//!   tabs, newlines, a carriage return and Unicode on both sides of the cut, reads back in order
//!   with every element and its multiplicity, and membership of a present and an absent string,
//!   as the whole array sent as a form field does.
//! - A split UInt64 array moves the request's small String and Float64 arrays into the table too.
//!   They, a scalar and membership read back as when every array goes as a form field: zero,
//!   negative zero, the smallest normal value, NaN and both infinities included.

use struct_monitor_evaluator::clickhouse::native::{self, Decoded};
use struct_monitor_evaluator::clickhouse::request::{self, ClientSettings};
use struct_ql::ParamValue;

fn send(sql: &str, parameters: &[(String, ParamValue)]) -> (Decoded, String) {
    let url = std::env::var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_URL")
        .expect("STRUCT_EVALUATOR_TEST_CLICKHOUSE_URL");
    let user = std::env::var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_USER").unwrap_or("default".into());
    let password = std::env::var("STRUCT_EVALUATOR_TEST_CLICKHOUSE_PASSWORD").unwrap_or_default();
    let client = ClientSettings::python_defaults();
    static SENT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let query_id = format!(
        "external-arrays-{}-{}",
        std::process::id(),
        SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let sent = request::build(&client, "default", sql, parameters, &[], &query_id, "b0");
    let body = String::from_utf8(sent.body.clone()).unwrap();
    let answer = reqwest::blocking::Client::new()
        .post(&url)
        .query(&sent.query)
        .header("Content-Type", &sent.content_type)
        .basic_auth(user, Some(password))
        .body(sent.body)
        .send()
        .unwrap();
    let status = answer.status();
    let bytes = answer.bytes().unwrap();
    assert!(
        status.is_success(),
        "{status}: {}",
        String::from_utf8_lossy(&bytes)
    );
    let decoded = native::decode(&bytes, client.protocol_version.is_some()).unwrap();
    (decoded, body)
}

/// Whether the request carried `name` as a form field, and whether it carried the external table.
fn carried(body: &str, name: &str) -> (bool, bool) {
    (
        body.contains(&format!("name=\"param_{name}\"")),
        body.contains("name=\"_struct_arrays\"; filename=\"arrays.tsv\""),
    )
}

/// One row's columns, printed so NaN equals NaN and -0.0 differs from 0.0.
fn printed(decoded: &Decoded) -> Vec<(String, String)> {
    assert_eq!(decoded.rows.len(), 1, "{decoded:?}");
    decoded.rows[0]
        .columns
        .iter()
        .map(|(name, value)| (name.clone(), format!("{value:?}")))
        .collect()
}

fn strings(items: &[String]) -> ParamValue {
    ParamValue::Array(items.iter().map(|s| ParamValue::str(s.as_str())).collect())
}

/// Strings a TabSeparated or form spelling could get wrong.
fn tricky() -> Vec<String> {
    [
        "",
        "",
        "it's",
        "it's",
        "back\\slash",
        "ends with \\",
        "\\'",
        "tab\there",
        "\t",
        "new\nline",
        "\n",
        "cr\rreturn",
        "`tick`",
        "\"double\"",
        "ünïcødé ✓ 漢字 🦀",
        "a,b",
        "[x]",
        "{p0:String}",
        "\\N",
        "NULL",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

#[test]
#[ignore]
fn a_split_string_array_reads_back_as_the_whole_array_sent_as_a_form_field() {
    // Each piece ends and starts with the tricky strings, around 300 plain ones, so the
    // parameters pass the form threshold and the cut falls between two tricky strings.
    let filler = |piece: usize| (0..300).map(move |i| format!("piece {piece} item {i}"));
    let first: Vec<String> = tricky()
        .into_iter()
        .chain(filler(0))
        .chain(tricky().into_iter().rev())
        .collect();
    let second: Vec<String> = tricky()
        .into_iter()
        .chain(filler(1))
        .chain(tricky())
        .collect();
    let whole: Vec<String> = first.iter().chain(&second).cloned().collect();
    let probes = |at: usize| {
        vec![
            (format!("p{at}"), ParamValue::str("tab\there")),
            (format!("p{}", at + 1), ParamValue::str("absent\tstring")),
            (format!("p{}", at + 2), ParamValue::str("")),
            (format!("p{}", at + 3), ParamValue::str("it's")),
        ]
    };
    let reads = |array: &str, at: usize| {
        format!(
            "SELECT {array} AS a, length({array}) AS n, has({array}, {{p{at}:String}}) AS yes, \
             has({array}, {{p{}:String}}) AS no, countEqual({array}, {{p{}:String}}) AS empties, \
             countEqual({array}, {{p{}:String}}) AS quotes",
            at + 1,
            at + 2,
            at + 3
        )
    };

    let split = reads("arrayConcat({p0:Array(String)}, {p1:Array(String)})", 2);
    let mut parameters = vec![
        ("p0".to_string(), strings(&first)),
        ("p1".to_string(), strings(&second)),
    ];
    parameters.extend(probes(2));
    let (moved, body) = send(&split, &parameters);
    assert_eq!(carried(&body, "p0"), (false, true), "the split array moved");
    assert!(carried(&body, "p2").0, "a scalar stays a form field");

    let as_field = reads("{p0:Array(String)}", 1);
    let mut parameters = vec![("p0".to_string(), strings(&whole))];
    parameters.extend(probes(1));
    let (field, body) = send(&as_field, &parameters);
    assert_eq!(
        carried(&body, "p0"),
        (true, false),
        "the whole array is a form field"
    );

    assert_eq!(printed(&moved), printed(&field));
    let row = &moved.rows[0];
    let expected: Vec<struct_ql::RowValue> = whole
        .iter()
        .map(|s| struct_ql::RowValue::Str(s.clone()))
        .collect();
    assert_eq!(row.get("a"), Some(&struct_ql::RowValue::Array(expected)));
    let count = |name: &str| row.get(name).unwrap().clone();
    assert_eq!(count("n"), struct_ql::RowValue::Int(whole.len() as i128));
    assert_eq!(count("yes"), struct_ql::RowValue::Int(1));
    assert_eq!(count("no"), struct_ql::RowValue::Int(0));
    assert_eq!(count("empties"), struct_ql::RowValue::Int(8));
    assert_eq!(count("quotes"), struct_ql::RowValue::Int(8));
}

#[test]
#[ignore]
fn arrays_moved_beside_a_split_one_read_back_as_form_fields_do() {
    let ids = |from: i128| ParamValue::Array((from..from + 600).map(ParamValue::Int).collect());
    let names = strings(&tricky());
    let floats = ParamValue::Array(
        [
            0.0,
            -0.0,
            1.5,
            -2.25,
            1e300,
            2.2250738585072014e-308,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ]
        .into_iter()
        .map(ParamValue::Float)
        .collect(),
    );
    let rest = |at: usize| {
        vec![
            (format!("p{at}"), names.clone()),
            (format!("p{}", at + 1), floats.clone()),
            (
                format!("p{}", at + 2),
                ParamValue::str("it's\ta \\ scalar\n"),
            ),
            (format!("p{}", at + 3), ParamValue::str("\\'")),
            (format!("p{}", at + 4), ParamValue::str("\\")),
        ]
    };
    let reads = |ids: &str, at: usize| {
        format!(
            "SELECT {ids} AS ids, {{p{at}:Array(String)}} AS names, \
             {{p{f}:Array(Float64)}} AS xs, {{p{s}:String}} AS scalar, \
             has({{p{at}:Array(String)}}, {{p{y}:String}}) AS yes, \
             has({{p{at}:Array(String)}}, {{p{n}:String}}) AS no, \
             has({{p{f}:Array(Float64)}}, -2.25) AS has_float, \
             arrayCount(x -> isNaN(x), {{p{f}:Array(Float64)}}) AS nans",
            f = at + 1,
            s = at + 2,
            y = at + 3,
            n = at + 4
        )
    };

    let split = reads("arrayConcat({p0:Array(UInt64)}, {p1:Array(UInt64)})", 2);
    let mut parameters = vec![("p0".to_string(), ids(0)), ("p1".to_string(), ids(600))];
    parameters.extend(rest(2));
    let (moved, body) = send(&split, &parameters);
    assert_eq!(carried(&body, "p0"), (false, true));
    assert!(
        !carried(&body, "p2").0 && !carried(&body, "p3").0,
        "small arrays moved too"
    );
    assert!(carried(&body, "p4").0, "the scalar stays a form field");

    let as_field = reads("{p0:Array(UInt64)}", 1);
    let mut parameters = vec![(
        "p0".to_string(),
        ParamValue::Array((0..1200).map(ParamValue::Int).collect()),
    )];
    parameters.extend(rest(1));
    let (field, body) = send(&as_field, &parameters);
    assert_eq!(carried(&body, "p0"), (true, false));

    assert_eq!(printed(&moved), printed(&field));
    let row = &moved.rows[0];
    let int = |n: i128| struct_ql::RowValue::Int(n);
    assert_eq!(
        row.get("ids"),
        Some(&struct_ql::RowValue::Array((0..1200).map(int).collect()))
    );
    assert_eq!(
        row.get("names"),
        Some(&struct_ql::RowValue::Array(
            tricky().into_iter().map(struct_ql::RowValue::Str).collect()
        ))
    );
    let struct_ql::RowValue::Array(xs) = row.get("xs").unwrap() else {
        panic!("{row:?}");
    };
    let bits: Vec<u64> = xs
        .iter()
        .map(|x| match x {
            struct_ql::RowValue::Float(f) => f.to_bits(),
            other => panic!("{other:?}"),
        })
        .collect();
    let want: Vec<u64> = [
        0.0f64,
        -0.0,
        1.5,
        -2.25,
        1e300,
        2.2250738585072014e-308,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ]
    .iter()
    .map(|f| f.to_bits())
    .collect();
    assert_eq!(bits.len(), want.len());
    for (got, want) in bits.iter().zip(&want) {
        if f64::from_bits(*want).is_nan() {
            assert!(f64::from_bits(*got).is_nan());
        } else {
            assert_eq!(got, want);
        }
    }
    assert_eq!(
        row.get("scalar"),
        Some(&struct_ql::RowValue::Str("it's\ta \\ scalar\n".into()))
    );
    assert_eq!(row.get("yes"), Some(&int(1)));
    assert_eq!(row.get("no"), Some(&int(0)));
    assert_eq!(row.get("has_float"), Some(&int(1)));
    assert_eq!(row.get("nans"), Some(&int(1)));
    assert_eq!(moved.columns.len(), 8, "{:?}", moved.columns);
}
