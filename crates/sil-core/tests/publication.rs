//! Stored definitions are revalidated without allocating new definition/output identities.
use sil_core::{
    compile_artifact, compile_definition, compile_document, parse, prepare_definition, Code,
    ConfigurationIndex, PreparedDefinition, Runtime,
};

fn prepared(definition: &str) -> PreparedDefinition {
    let artifact = compile_definition(&parse(definition.as_bytes()).unwrap(), Runtime::Python)
        .unwrap()
        .new_artifact()
        .unwrap()
        .to_value()
        .to_json();
    prepare_definition(artifact.as_bytes()).unwrap()
}

#[test]
fn indexed_reads_round_trip_and_require_an_explicit_capability() {
    for (runtime, module) in [
        (Runtime::Python, "acme.jobs"),
        (Runtime::Node, "jobs/src/run.js"),
    ] {
        let source = r#"{"target":{"module":"MODULE","symbol":"run"},"at":{"event":"return"},
            "emit":{"metrics":[{"type":"counter","name":"jobs","unit":"1","value":1,
                "when":{"present":{"path":"result[0].id"}}}]}}"#
            .replace("MODULE", module);
        let compile =
            |source: &str| compile_definition(&parse(source.as_bytes()).unwrap(), runtime).unwrap();
        let indexed = compile(&source);
        let quoted = compile(&source.replace("[0]", "['0']"));
        assert_ne!(indexed.content_digest, quoted.content_digest);
        assert!(quoted.requirements.capabilities.is_empty());
        assert_eq!(indexed.requirements.capabilities, ["read:index-step"]);
        let artifact = indexed.new_artifact().unwrap().to_value().to_json();
        assert_eq!(compile_artifact(artifact.as_bytes()).unwrap(), indexed);
        prepare_definition(artifact.as_bytes()).unwrap();
        for invalid in [
            artifact.replace(r#""capabilities":["read:index-step"],"#, ""),
            artifact.replace(r#"["index",0]"#, r#"["index","0"]"#),
            artifact.replace(r#"["index",0]"#, r#"["index",0.0]"#),
        ] {
            assert!(compile_artifact(invalid.as_bytes()).is_err());
            assert!(prepare_definition(invalid.as_bytes()).is_err());
        }
    }
}

#[test]
fn prepared_span_targets_compare_full_strings_beyond_the_diagnostic_excerpt() {
    let prefix = "a".repeat(200);
    let span = |suffix| {
        format!(
            r#"{{"target":{{"module":"m","symbol":"{prefix}{suffix}"}},"start":{{"at":{{"event":"enter"}}}},"end":{{"events":["return","unwind"]}},"emit":{{"span":{{"name":"s","kind":"internal","parent":"current"}}}}}}"#
        )
    };
    let one = prepared(&span("a"));
    let two = prepared(&span("b"));
    let mut index = ConfigurationIndex::default();
    index.check_observation("one", true, &[&one]).unwrap();
    index.check_observation("two", true, &[&two]).unwrap();
    let errors = index.check_observation("three", true, &[&one]).unwrap_err();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, Code::SpanConflict);
    assert_eq!(
        errors[0].path.as_deref(),
        Some("/observations/2/versions/0/definition/target")
    );
    assert!(!errors[0].message.contains(&prefix));
}

#[test]
fn prepared_metrics_compare_full_names_and_units_with_the_original_diagnostic_paths() {
    let prefix = "m".repeat(200);
    let metric = |name, unit, kind| {
        format!(
            r#"{{"type":"{kind}","name":"{prefix}{name}","unit":"{prefix}{unit}","value":{{"field":"n"}}}}"#
        )
    };
    let point = format!(
        r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"capture":{{"n":{{"read":{{"literal":1}},"type":"int"}}}},"emit":{{"metrics":[{}]}}}}"#,
        metric("a", "a", "counter")
    );
    let rule = |name, unit, kind| {
        format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},"end":{{"events":["return","unwind"]}},"on":[{{"at":{{"event":"return"}},"capture":{{"n":{{"read":{{"literal":1}},"type":"int"}}}},"emit":{{"metrics":[{}]}}}}]}}"#,
            metric(name, unit, kind)
        )
    };
    let different_name = rule("b", "b", "histogram");
    for (last, field) in [
        (rule("a", "b", "counter"), "unit"),
        (rule("a", "a", "histogram"), "type"),
    ] {
        let definitions = [&point, &different_name, &last];
        let observations = definitions
            .iter()
            .enumerate()
            .map(|(i, d)| {
                format!(r#"{{"id":"o{i}","description":"d","versions":[{{"definition":{d}}}]}}"#)
            })
            .collect::<Vec<_>>()
            .join(",");
        let document =
            format!(r#"{{"version":"0.1.0","runtime":"python","observations":[{observations}]}}"#);
        let expected = compile_document(document.as_bytes(), |_| {}).unwrap_err();
        let mut index = ConfigurationIndex::default();
        for (i, definition) in definitions.iter().enumerate() {
            let result = index.check_observation(&format!("o{i}"), true, &[&prepared(definition)]);
            if i < 2 {
                result.unwrap();
            } else {
                let errors = result.unwrap_err();
                assert_eq!(errors.len(), 1);
                assert_eq!(errors[0].code, Code::MetricConflict);
                assert_eq!(
                    errors[0].path,
                    Some(format!(
                        "/observations/2/versions/0/definition/on/0/emit/metrics/0/{field}"
                    ))
                );
                assert_eq!(errors[0].path, expected[0].path);
                assert_eq!(errors[0].message, expected[0].message);
            }
        }
    }
}

/// A stored artifact is recompiled for the runtime it requires, so its digest has to cover that
/// runtime: relabelling one for another runtime, or naming none, is refused.
#[test]
fn stored_artifacts_are_rechecked_for_the_runtime_they_require() {
    let definition = parse(
        br#"{"target":{"module":"@acme/agent/src/run.ts","symbol":"run"},"at":{"event":"return"},"emit":{"event":{"name":"e"}}}"#,
    )
    .unwrap();
    let artifact = compile_definition(&definition, Runtime::Node)
        .unwrap()
        .new_artifact()
        .unwrap()
        .to_value()
        .to_json();
    let compiled = compile_artifact(artifact.as_bytes()).unwrap();
    assert_eq!(compiled.runtime, Runtime::Node);
    assert!(prepare_definition(artifact.as_bytes()).is_ok());
    // Relabelled for Python, its Node module is refused before its digest is compared.
    for (from, to, code) in [
        (
            r#""runtime":"node""#,
            r#""runtime":"python""#,
            Code::UnsupportedOnRuntime,
        ),
        (
            r#""runtime":"node""#,
            r#""runtime":"ruby""#,
            Code::UnsupportedOnRuntime,
        ),
        (
            r#""runtime":"node""#,
            r#""runtime":"unknown""#,
            Code::InvalidDefinitionArtifact,
        ),
        (r#","runtime":"node""#, "", Code::InvalidDefinitionArtifact),
    ] {
        assert!(artifact.contains(from));
        let changed = artifact.replace(from, to);
        let problems = compile_artifact(changed.as_bytes()).unwrap_err();
        assert_eq!(problems[0].code, code, "{to}");
        assert!(prepare_definition(changed.as_bytes()).is_err(), "{to}");
    }
    // A Python definition relabelled for Node fails the same way, the other way round.
    let python = parse(
        br#"{"target":{"module":"acme.run","symbol":"run"},"at":{"event":"return"},"emit":{"event":{"name":"e"}}}"#,
    )
    .unwrap();
    let artifact = compile_definition(&python, Runtime::Python)
        .unwrap()
        .new_artifact()
        .unwrap()
        .to_value()
        .to_json()
        .replace(r#""runtime":"python""#, r#""runtime":"node""#);
    let problems = compile_artifact(artifact.as_bytes()).unwrap_err();
    assert_eq!(problems[0].code, Code::UnsupportedOnRuntime);
}

#[test]
fn editing_an_event_name_invalidates_the_stored_digest() {
    let definition = parse(
        br#"{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},"emit":{"event":{"name":"before"}}}"#,
    )
    .unwrap();
    let original = compile_definition(&definition, Runtime::Python).unwrap();
    let artifact = original.new_artifact().unwrap().to_value().to_json();
    assert_eq!(compile_artifact(artifact.as_bytes()).unwrap(), original);
    prepare_definition(artifact.as_bytes()).unwrap();
    let changed = artifact.replace(r#""before""#, r#""after""#);
    assert_ne!(changed, artifact);
    let errors = compile_artifact(changed.as_bytes()).unwrap_err();
    assert_eq!(errors[0].code, Code::InvalidDefinitionArtifact);
    let errors = prepare_definition(changed.as_bytes()).unwrap_err();
    assert_eq!(errors[0].code, Code::InvalidDefinitionArtifact);
}
