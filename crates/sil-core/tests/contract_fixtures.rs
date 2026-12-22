use std::fmt::Write;
use std::fs;
use std::path::Path;

use sil_core::{
    canonical_bytes, check_document, compile_artifact, compile_definition, compile_document, parse,
    prepare_definition, validate_schema, Code, Object, Runtime, Severity, Stage, Value,
};

#[test]
fn checking_and_compiling_agree_on_parse_and_schema_failures() {
    let malformed = br#"{"version":}"#;
    let problem = parse(malformed).unwrap_err();
    assert_eq!(problem.code, Code::InvalidJson);
    let errors = check_document(malformed, |_, _| {}).unwrap_err();
    assert_eq!(errors, [problem]);
    assert_eq!(compile_document(malformed, |_| {}).unwrap_err(), errors);

    let invalid = br#"{"version":"0.1.0","runtime":"python","observations":5}"#;
    let errors = check_document(invalid, |_, _| {}).unwrap_err();
    assert_eq!(errors[0].code, Code::JsonSchema);
    assert_eq!(errors, validate_schema(&parse(invalid).unwrap()));
    assert_eq!(compile_document(invalid, |_| {}).unwrap_err(), errors);
    let non_json = br#"{"version":"0.1.0","runtime":NaN,"observations":[]}"#;
    let errors = check_document(non_json, |_, _| {}).unwrap_err();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, Code::NonJsonNumber);
    assert_eq!(compile_document(non_json, |_| {}).unwrap_err(), errors);
}

#[test]
fn schema_validation_stops_before_the_compilers_name_checks() {
    let document = br#"{
        "version":"0.1.0","runtime":"python",
        "observations":[{"id":"one","description":"one","versions":[{"definition":{
            "target":{"module":"m","symbol":"f"},"at":{"event":"enter"},
            "emit":{"event":{"name":"struct.reserved"}}
        }}]}]
    }"#;
    let valid = std::str::from_utf8(document)
        .unwrap()
        .replace("struct.reserved", "job.started");
    assert_eq!(compile_document(valid.as_bytes(), |_| {}).unwrap(), 1);
    assert_eq!(check_document(document, |_, _| {}).unwrap(), 1);
    let errors = compile_document(document, |_| {}).unwrap_err();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].stage(), Stage::Semantic);
    assert_eq!(errors[0].code, Code::ReservedName);
    assert_eq!(
        errors[0].path.as_deref(),
        Some("/observations/0/versions/0/definition/emit/event/name")
    );
}

fn contracts() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../contracts/sil"))
}

fn rows(path: &str) -> Vec<Value> {
    let bytes = fs::read(contracts().join(path)).unwrap();
    let Value::Array(rows) = parse(&bytes).unwrap() else {
        panic!("expected an array in {path}");
    };
    assert!(!rows.is_empty(), "{path}");
    rows
}

fn object(row: &Value) -> &Object {
    let Value::Object(fields) = row else {
        panic!("expected an object");
    };
    fields
}

fn string<'a>(row: &'a Value, key: &str) -> &'a str {
    let Value::String(text) = object(row).get(key).unwrap() else {
        panic!("expected a string for {key}");
    };
    text
}

#[test]
fn only_compilation_refuses_semantically_invalid_examples() {
    for case in rows("examples/invalid/cases.json") {
        let file = string(&case, "file");
        let stage = string(&case, "stage");
        let input = fs::read(contracts().join("examples/invalid").join(file)).unwrap();
        // Parse failures precede runtime selection.
        if stage != "parse" {
            let document = parse(&input).unwrap();
            if !matches!(string(&document, "runtime"), "python" | "node") {
                continue;
            }
        }

        let checked = check_document(&input, |_, _| {});
        let errors = compile_document(&input, |_| {}).expect_err(file);
        assert!(!errors.is_empty(), "{file}");
        for error in &errors {
            assert_eq!(error.severity(), Severity::Error, "{file}");
            assert_eq!(error.stage().as_str(), stage, "{file}");
            assert_eq!(error.code.as_str(), string(&case, "code"), "{file}");
        }
        if stage == "semantic" {
            checked.expect(file);
        } else {
            assert_eq!(checked.expect_err(file), errors, "{file}");
        }
    }
}

#[test]
fn accepted_examples_survive_publication_and_sdk_loading() {
    for directory in ["valid", "compiler-only", "ruby"] {
        for entry in fs::read_dir(contracts().join("examples").join(directory)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let file = path.to_str().unwrap();
            let input = fs::read(&path).unwrap();
            compile_document(&input, |observation| {
                for version in observation.versions {
                    let definition = version.definition;
                    let saved = definition.new_artifact().expect(file).to_value().to_json();
                    prepare_definition(saved.as_bytes()).expect(file);
                    let loaded = compile_artifact(saved.as_bytes()).expect(file);
                    assert_eq!(loaded.normalized, definition.normalized, "{file}");
                    assert_eq!(loaded.content_digest, definition.content_digest, "{file}");
                }
            })
            .expect(file);
        }
    }
}

#[test]
fn compiled_examples_match_the_warning_manifest() {
    let warnings = rows("examples/warnings.json");
    let mut seen = 0;
    for entry in fs::read_dir(contracts().join("examples/valid")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let file = path.file_name().unwrap().to_str().unwrap();
        let input = fs::read(&path).unwrap();
        let document = parse(&input).unwrap();
        if !matches!(string(&document, "runtime"), "python" | "node") {
            continue;
        }

        let mut expected = Vec::new();
        for row in &warnings {
            if string(row, "file") == file {
                expected.push((string(row, "code"), string(row, "path").to_owned()));
            }
        }
        let mut actual = Vec::new();
        let count = compile_document(&input, |observation| {
            let index = observation.index;
            for (i, version) in observation.versions.into_iter().enumerate() {
                let prefix = format!("/observations/{index}/versions/{i}/definition");
                for warning in version.definition.warnings {
                    assert_eq!(warning.severity(), Severity::Warning, "{file}");
                    let path = format!("{prefix}{}", warning.path.expect(file));
                    actual.push((warning.code.as_str(), path));
                }
            }
        })
        .expect(file);
        let checked = check_document(&input, |_, _| {}).expect(file);
        assert_eq!(checked, count, "{file}");
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected, "{file}");
        seen += actual.len();
    }
    assert!(seen > 0);
}

#[test]
fn compiled_identities_match_the_published_bytes() {
    let mut seen = 0;
    for row in rows("identity/identity-vectors.json") {
        let runtime = match string(&row, "runtime") {
            "python" => Runtime::Python,
            "node" => Runtime::Node,
            "rust" => Runtime::Rust,
            _ => continue,
        };
        let name = string(&row, "name");
        let fields = object(&row);
        let definition = fields.get("definition").unwrap();
        let compiled = compile_definition(definition, runtime).expect(name);
        let digest = string(&row, "content_digest");
        assert_eq!(compiled.content_digest, digest, "{name}");
        let normalized = fields.get("normalized").unwrap();
        assert_eq!(&compiled.normalized, normalized, "{name}");
        if let Some(Value::String(hex)) = fields.get("canonical_hex") {
            let mut encoded = String::new();
            for byte in canonical_bytes(&compiled.normalized) {
                write!(encoded, "{byte:02x}").unwrap();
            }
            assert_eq!(&encoded, hex, "{name}");
            seen += 1;
        }
    }
    assert!(seen > 0);
}

#[test]
fn rust_capture_limits_round_trip_through_stored_artifacts() {
    let bytes =
        fs::read(contracts().join("examples/compiler-only/rust-capture-limits.json")).unwrap();
    let mut compiled = Vec::new();
    let count = compile_document(&bytes, |observation| {
        for version in observation.versions {
            compiled.push((observation.id.clone(), version.definition));
        }
    })
    .unwrap();
    assert_eq!(count, 5);
    assert_eq!(compiled.len(), 5);
    for (id, definition) in &compiled {
        assert_eq!(definition.runtime, Runtime::Rust, "{id}");
        let artifact = definition.new_artifact().unwrap().to_value().to_json();
        assert_eq!(
            &compile_artifact(artifact.as_bytes()).unwrap(),
            definition,
            "{id}"
        );
        prepare_definition(artifact.as_bytes()).unwrap();

        let renamed = artifact.replacen(r#""name":"acme.retry."#, r#""name":"acme.renamed."#, 1);
        assert_ne!(renamed, artifact, "{id}");
        let problems = prepare_definition(renamed.as_bytes()).unwrap_err();
        assert_eq!(problems[0].code, Code::InvalidDefinitionArtifact, "{id}");

        let relabelled = artifact.replace(r#""runtime":"rust""#, r#""runtime":"python""#);
        assert_ne!(relabelled, artifact, "{id}");
        let problems = prepare_definition(relabelled.as_bytes()).unwrap_err();
        assert_eq!(problems[0].code, Code::UnsupportedOnRuntime, "{id}");

        let moved = artifact.replacen(r#""action_path":"/"#, r#""action_path":"/moved/"#, 1);
        assert_ne!(moved, artifact, "{id}");
        assert!(compile_artifact(moved.as_bytes()).is_err(), "{id}");

        assert!(prepare_definition(artifact.as_bytes()).is_ok(), "{id}");
    }
}
