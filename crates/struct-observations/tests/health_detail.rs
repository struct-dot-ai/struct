use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use prost::Message;
use serde_json::Value as Json;
use struct_observation_codec::format2::health;
use struct_observation_codec::{Definition, MAX_OTLP_BYTES};
use struct_observations::definitions::built_in;
use struct_observations::process::{process, reason, Origin};
use struct_observations::typed::Prefix;

#[test]
fn only_the_detail_is_refused_by_a_reader_with_the_original_health_definitions() {
    let vector: Json = serde_json::from_str(include_str!(
        "../../../contracts/sil/wire/format2/health-detail.json"
    ))
    .unwrap();
    let original_vector: Json = serde_json::from_str(include_str!(
        "../../../contracts/sil/wire/format2/health.json"
    ))
    .unwrap();
    let original = original_vector["builtin_definitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let canonical = item["canonical"].as_str().unwrap();
            let definition = Definition::from_json(canonical.as_bytes()).unwrap();
            (definition.encoding_id(), std::sync::Arc::new(definition))
        })
        .collect();
    let bytes = hex::decode(vector["batch_hex"].as_str().unwrap()).unwrap();
    let known = struct_observations::process::encoding_ids(&bytes)
        .into_iter()
        .map(|id| (id, built_in(&id).unwrap()))
        .collect();
    let read = |definitions| {
        process(
            &bytes,
            Origin::default(),
            Prefix::none(),
            definitions,
            MAX_OTLP_BYTES,
        )
    };
    let current = read(&known);
    assert!(current.letters.is_empty());
    assert_eq!(current.accepted(), 3);
    let request = current.request(0).unwrap();
    assert_eq!(hex::encode(&request), vector["otlp_logs_requests_hex"][0]);
    let logs = ExportLogsServiceRequest::decode(request.as_slice()).unwrap();
    let records = &logs.resource_logs[0].scope_logs[0].log_records;
    assert_eq!(records[1].event_name, "struct.observations.health.detail");
    for key in [
        health::STREAM_ID,
        "struct.observations.condition_key",
        "struct.observations.process_sequence",
    ] {
        let attribute = |i: usize| {
            records[i]
                .attributes
                .iter()
                .find(|kv| kv.key == key)
                .unwrap()
        };
        assert_eq!(attribute(0), attribute(1));
    }
    let old = read(&original);
    assert_eq!(old.letters.len(), 1);
    assert_eq!(old.letters[0].reason, reason::UNKNOWN_DEFINITION);
    let legacy = ExportLogsServiceRequest::decode(old.request(0).unwrap().as_slice()).unwrap();
    assert_eq!(
        legacy.resource_logs[0].scope_logs[0].log_records,
        [records[0].clone(), records[2].clone()]
    );
}
