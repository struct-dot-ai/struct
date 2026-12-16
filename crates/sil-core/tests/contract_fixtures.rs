use sil_core::{check_document, compile_document, parse, validate_schema, Code, Stage};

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
