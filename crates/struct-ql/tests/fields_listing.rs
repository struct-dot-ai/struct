//! How a listing without `select` reads a key that a row's map holds more than once.

use struct_ql::contract::QueryDoc;
use struct_ql::results::{QueryOptions, QueryRun, QueryStep};
use struct_ql::scope::ReadScope;
use struct_ql::{TextParser, Timestamp};

#[test]
fn repeated_keys_are_read_without_a_copy_of_the_map_for_each() {
    let doc = r#"{"kind": "query", "version": "struct-condition/1", "result": "fields",
        "range": {"last": "1d"}, "queries": [{"name": "logs", "signal": "logs"}]}"#;
    let mut run = QueryRun::new(
        QueryDoc::from_text(doc).unwrap(),
        Timestamp::from_civil(2026, 6, 1, 9, 0, 0, 0).unwrap(),
        ReadScope::single("telemetry"),
        "local",
        QueryOptions::default(),
        TextParser::shared(),
    );
    let QueryStep::NeedRead(read) = run.start() else {
        panic!("no statement");
    };
    // The map's own values, unless a key repeats: then each repeat takes its key's first value.
    let attributes = "mapKeys(LogAttributes), \
        if(arrayUniq(mapKeys(LogAttributes)) = length(mapKeys(LogAttributes)), mapValues(LogAttributes), \
        arrayMap(pairs -> arraySort((value, place) -> place, arrayFill(pair -> pair.2 = 1, pairs).4, pairs.3), \
        [arraySort(arrayZip(mapKeys(LogAttributes), arrayEnumerateUniq(mapKeys(LogAttributes)), \
        arrayEnumerate(mapKeys(LogAttributes)), mapValues(LogAttributes)))])[1]))";
    assert!(read.sql.contains(attributes), "{}", read.sql);
    assert_eq!(read.sql.matches("arrayFill(").count(), 2, "{}", read.sql);
    assert!(!read.sql.contains("arrayMap(x -> "), "{}", read.sql);
}
