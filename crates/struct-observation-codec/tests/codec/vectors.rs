//! The vectors shared with the server's Python implementation, read from their files.

use std::path::Path;

use sil_core::Value as Json;
use struct_observation_codec::{
    Definition, EncodingDefinition, FieldState, FieldValue, Value, ValueType,
};

use crate::common::*;

fn member<'a>(value: &'a Json, key: &str) -> &'a Json {
    match value {
        Json::Object(object) => object.get(key).unwrap_or_else(|| panic!("no {key}")),
        other => panic!("{key} of {other:?}"),
    }
}

fn text<'a>(value: &'a Json, key: &str) -> &'a str {
    match member(value, key) {
        Json::String(text) => text,
        other => panic!("{key} is {other:?}"),
    }
}

fn vector(name: &str) -> (Json, EncodingDefinition) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contracts/sil/encoding/v1")
        .join(name);
    let vector = sil_core::parse(&std::fs::read(&path).unwrap()).unwrap();
    let encoding = member(&vector, "encoding").to_json();
    let definition = EncodingDefinition::from_json(encoding.as_bytes()).unwrap();
    (vector, definition)
}

#[test]
fn canonical_bytes_and_ids_match_the_shared_vectors() {
    for (name, fields, statics) in [
        ("event-one-int.json", 1, 0),
        ("event-mixed-types.json", 4, 0),
        ("event-static-unicode.json", 1, 6),
    ] {
        let (vector, definition) = vector(name);
        assert_eq!(
            std::str::from_utf8(definition.canonical_bytes()).unwrap(),
            text(&vector, "canonical"),
            "{name}"
        );
        assert_eq!(
            definition.encoding_id_hex(),
            text(&vector, "encoding_id"),
            "{name}"
        );
        // The canonical string is itself the definition.
        let again = EncodingDefinition::from_json(text(&vector, "canonical").as_bytes()).unwrap();
        assert_eq!(again, definition);
        assert_eq!(
            (
                definition.fields().len(),
                definition.static_attributes().count()
            ),
            (fields, statics)
        );

        // The artifact is one the real compiler accepts, and the encoding is of its event.
        let artifact = member(&vector, "artifact");
        sil_core::compile_artifact(artifact.to_json().as_bytes()).unwrap();
        assert_eq!(definition.definition_id(), text(artifact, "definition_id"));
        let Json::Array(outputs) = member(artifact, "outputs") else {
            panic!()
        };
        let [output] = outputs.as_slice() else {
            panic!("one output")
        };
        assert_eq!(text(output, "action_path"), "/emit/event");
        assert_eq!(definition.output_id(), text(output, "output_id"));
        let event = member(member(member(artifact, "definition"), "emit"), "event");
        assert_eq!(definition.event_name(), text(event, "name"));
        assert_eq!(
            definition.severity().text(),
            text(event, "severity").to_uppercase()
        );
        let Json::Object(attributes) = member(event, "attributes") else {
            panic!()
        };
        assert_eq!(attributes.len(), fields + statics);
    }
}

#[test]
fn a_batch_against_each_vector_decodes() {
    for name in [
        "event-one-int.json",
        "event-mixed-types.json",
        "event-static-unicode.json",
    ] {
        let definition = std::sync::Arc::new(vector(name).1);
        let values: Vec<FieldValue<'_>> = definition
            .fields()
            .iter()
            .map(|(_, value_type)| match value_type {
                ValueType::Int => FieldValue::Value(Value::Int(7)),
                ValueType::Float => FieldValue::Value(Value::Float(0.5)),
                ValueType::Bool => FieldValue::Unusable(FieldState::Missing),
                ValueType::String => FieldValue::Value(Value::Str("interactive")),
            })
            .collect();
        let mut encoder = encoder();
        let slot = encoder
            .add_definition(&definition, &baseline("query.count"))
            .unwrap();
        encoder.add_record(slot, BASE, None, &values).unwrap();
        let request = round_trip(encoder, std::slice::from_ref(&definition));
        let [record] = records(&request) else {
            panic!("one record")
        };
        assert_eq!(record.event_name, definition.event_name());
        let attrs = attributes(record);
        for (name, _) in definition.static_attributes() {
            assert!(attrs.contains_key(name), "{name}");
        }
        if name == "event-static-unicode.json" {
            assert_eq!(
                crate::common::text(record, "query.region"),
                "São Paulo 東京 🚀 \"quoted\" back\\slash\nline\u{1}"
            );
        }
    }
}

/// Read each server encoding vector through the same kind dispatch the consumer uses.
#[test]
fn every_stored_encoding_matches_its_shared_vector() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/sil/encoding/v1");
    let mut paths: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();
    assert!(
        !paths.is_empty(),
        "no encoding vectors in {}",
        folder.display()
    );
    for path in &paths {
        let name = path.display();
        let vector = sil_core::parse(&std::fs::read(path).unwrap()).unwrap();
        let encoding = member(&vector, "encoding").to_json();
        let definition = Definition::from_json(encoding.as_bytes())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let canonical = text(&vector, "canonical").as_bytes();
        assert_eq!(definition.canonical_bytes(), canonical, "{name}");
        let id = match &definition {
            Definition::Event(event) => event.encoding_id_hex(),
            Definition::Metric(metric) => metric.encoding_id_hex(),
            Definition::Span(span) => span.encoding_id_hex(),
        };
        assert_eq!(id, text(&vector, "encoding_id"), "{name}");
        assert_eq!(
            Definition::from_json(canonical).unwrap(),
            definition,
            "{name}"
        );
    }
    println!("{} encoding vectors checked", paths.len());
}
