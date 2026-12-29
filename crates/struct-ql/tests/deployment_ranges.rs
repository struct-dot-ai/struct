//! A range anchored to a deployment, as each check of a query document reads it: `deployment_ranges.json`
//! holds the hosted API's own answer to each range (`issues`, the lines `validate_condition` lists,
//! and `errors`, what `QueryDoc.model_validate` raises, as the variables' binder lists them), in one
//! installation's words. A caller that looks deployments up gets the same answers in its own words;
//! one that doesn't is refused.

use std::collections::BTreeSet;

use serde_json::{json, Value};
use struct_ql::contract::{QueryDoc, Signal};
use struct_ql::dashboards::variables::{
    bind_query_variables, bind_query_variables_with, BindError, Scalar, Selection, SelectionValue,
};
use struct_ql::errors::{Fail, Refusal};
use struct_ql::model_errors::{query_doc_errors, query_doc_errors_with, Loc};
use struct_ql::scope::Words;
use struct_ql::validate::{
    catalog_lookups, catalog_lookups_with, validate_condition, validate_condition_with, Document,
    LookupKind, NameLookup,
};
use struct_ql::{Json, TextParser};

fn cases() -> Vec<Value> {
    serde_json::from_str(include_str!("deployment_ranges.json")).unwrap()
}

fn document(range: &Value) -> Value {
    json!({
        "kind": "query",
        "result": "scalar",
        "queries": [{"name": "A", "signal": "logs", "aggregation": "count()", "filter": "service.name = $v"}],
        "range": range
    })
}

fn read(document: &Value) -> Json {
    Json::parse(&document.to_string()).unwrap()
}

fn selections() -> Vec<Selection> {
    vec![Selection {
        name: "v".into(),
        field: "service.name".into(),
        multi: false,
        value: SelectionValue::One(Scalar::Str("checkout".into())),
    }]
}

fn refused<T: std::fmt::Debug>(answer: Result<T, Fail>) -> String {
    match answer {
        Err(Fail::Refused(Refusal::Unsupported { feature })) => feature,
        other => panic!("not refused as unsupported: {other:?}"),
    }
}

/// The range alone is under test: a filter without a variable is what a run's check reads.
fn unbound(range: &Value) -> Json {
    let mut document = document(range);
    document["queries"][0]["filter"] = json!("service.name = 'checkout'");
    read(&document)
}

#[test]
fn a_caller_with_a_lookup_checks_each_range_as_the_hosted_api_does() {
    let parser = TextParser::shared();
    let installation = Words::installation();
    let account = Words {
        owner: "customer".into(),
        place: "account".into(),
    };
    let mut valid = 0;
    for case in cases() {
        let range = &case["range"];
        let document = unbound(range);
        let checked =
            validate_condition_with(&document, None, &*parser, Some(&installation)).unwrap();
        assert_eq!(json!(checked.errors), case["issues"], "{range}");
        assert_eq!(checked.ok, case["issues"] == json!([]), "{range}");
        let elsewhere = validate_condition_with(&document, None, &*parser, Some(&account)).unwrap();
        assert_eq!(
            json!(elsewhere.errors).to_string(),
            case["issues"]
                .to_string()
                .replace("the installation's", "the account's"),
            "{range}"
        );
        let errors: Vec<Value> = query_doc_errors_with(&document, Some(&installation))
            .unwrap()
            .iter()
            .map(|error| {
                let loc: Vec<Value> = error
                    .loc
                    .iter()
                    .map(|part| match part {
                        Loc::Key(key) => json!(key),
                        Loc::Index(index) => json!(index),
                    })
                    .collect();
                json!({"type": error.kind, "loc": loc, "msg": error.msg})
            })
            .collect();
        assert_eq!(json!(errors), case["errors"], "{range}");
        assert!(
            catalog_lookups_with(&document, &*parser, Some(&installation))
                .unwrap()
                .is_empty()
        );
        if checked.ok {
            valid += 1;
            let Some(Document::Query(query)) = checked.document else {
                panic!("{range}: no query document")
            };
            assert!(query.range.deployment.is_some(), "{range}");
        }
    }
    assert_eq!(valid, 6);
}

#[test]
fn a_caller_with_a_lookup_learns_the_custom_names_beside_the_range() {
    let parser = TextParser::shared();
    let mut document = document(&json!({
        "deployment": {"repository": "acme/checkout", "environment": "production"},
        "after": "30m"
    }));
    document["queries"][0]["filter"] =
        json!("service.name = 'checkout' AND order.region = 'eu' AND resource.team = 'payments'");
    let name = |kind, key: &str| NameLookup {
        signal: Signal::Logs,
        kind,
        keys: vec![key.to_owned()],
    };
    let expected = BTreeSet::from([
        name(LookupKind::Attribute, "order.region"),
        name(LookupKind::Resource, "team"),
    ]);
    let asked = catalog_lookups_with(&read(&document), &*parser, Some(&Words::installation()));
    assert_eq!(asked.unwrap(), expected);
    // The names a range without a deployment asks about.
    document["range"] = json!({"last": "30m"});
    let asked = catalog_lookups(&read(&document), &*parser);
    assert_eq!(asked.unwrap(), expected);
}

#[test]
fn a_document_read_directly_takes_no_environment_with_whitespace_at_its_ends() {
    let environment = |text: &str| {
        let range = json!({"deployment": {"repository": "acme/checkout", "environment": text}, "after": "30m"});
        QueryDoc::from_json(&unbound(&range))
            .map(|query| query.range.deployment.unwrap().environment.unwrap())
    };
    // Python's `str.strip` drops U+001C to U+001F, which Rust's `trim` keeps.
    for (text, shown) in [
        ("production\u{1f}", r"'production\x1f'"),
        ("\u{1c}production", r"'\x1cproduction'"),
        ("production ", "'production '"),
        ("\u{a0}production", r"'\xa0production'"),
    ] {
        let refused = environment(text).unwrap_err();
        assert_eq!(refused.path, "range.deployment.environment", "{text:?}");
        assert_eq!(
            refused.problem,
            format!(
                "`environment` {shown} has leading or trailing whitespace; \
                 write the environment as deployments record it, e.g. \"production\""
            )
        );
    }
    for text in ["production", "Production EU", "eu\u{1f}west"] {
        assert_eq!(environment(text).unwrap(), text);
    }
}

#[test]
fn a_caller_with_a_lookup_binds_variables_beside_the_range() {
    let parser = TextParser::shared();
    let words = Words::installation();
    for case in cases() {
        let range = &case["range"];
        let bound = bind_query_variables_with(
            &read(&document(range)),
            &selections(),
            &*parser,
            Some(&words),
        )
        .unwrap();
        match bound {
            Ok(bound) => {
                assert_eq!(case["errors"], json!([]), "{range}");
                assert_eq!(bound.get("range"), Some(&read(range)), "{range}");
                let filter = bound.get("queries").and_then(Json::as_array).unwrap()[0]
                    .get("filter")
                    .and_then(Json::as_str);
                assert_eq!(filter, Some("service.name = 'checkout'"), "{range}");
            }
            Err(BindError::Model(errors)) => {
                assert_eq!(
                    json!(errors.len()),
                    json!(case["errors"].as_array().unwrap().len()),
                    "{range}"
                )
            }
            Err(BindError::Variable(problem)) => panic!("{range}: {problem}"),
        }
    }
}

#[test]
fn a_caller_without_a_lookup_is_refused_every_range_that_names_a_deployment() {
    let parser = TextParser::shared();
    let refusal = "ranges anchored to a deployment: this server records no deployments";
    for case in cases() {
        let range = &case["range"];
        let document = unbound(range);
        if range.get("deployment").is_none() {
            let checked = validate_condition(&document, None, &*parser).unwrap();
            assert_eq!(json!(checked.errors), case["issues"], "{range}");
            continue;
        }
        assert_eq!(
            refused(validate_condition(&document, None, &*parser)),
            refusal
        );
        assert_eq!(refused(catalog_lookups(&document, &*parser)), refusal);
        assert_eq!(refused(query_doc_errors(&document)), refusal);
        assert_eq!(
            refused(bind_query_variables(&document, &selections(), &*parser)),
            refusal
        );
    }
}

#[test]
fn version_0_takes_no_deployment() {
    let mut document = document(&json!({
        "deployment": {"repository": "acme/checkout", "environment": "production"},
        "after": "30m"
    }));
    document["queries"][0]["filter"] = Value::Null;
    document["version"] = json!("struct-condition/0");
    let checked = validate_condition_with(
        &read(&document),
        None,
        &*TextParser::shared(),
        Some(&Words::installation()),
    )
    .unwrap();
    assert_eq!(
        checked.errors,
        ["version: a range anchored to a deployment needs version struct-condition/1; set \"version\": \"struct-condition/1\""]
    );
}
