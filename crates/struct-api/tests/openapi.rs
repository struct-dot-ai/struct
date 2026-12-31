//! The OpenAPI document the server writes about itself agrees with the contract: every served
//! route is in it, and every built route declares the contract's key, body and answers.

use serde_json::{json, Value};
use struct_api::contract::{Contract, Credential, Status};
use struct_api::error::ApiError;
use struct_api::openapi::document;
use struct_api::routes::built;
use struct_api::server::is_built;

fn shape_ref(value: Option<&Value>) -> Option<String> {
    value?
        .get("schema")?
        .get("$ref")?
        .as_str()?
        .rsplit('/')
        .next()
        .map(str::to_owned)
}

#[test]
fn the_document_lists_every_served_route_and_no_other() {
    let contract = Contract::get();
    let doc = document();
    for endpoint in contract.served() {
        let pointer = format!(
            "/paths/{}/{}",
            endpoint.path.replace('~', "~0").replace('/', "~1"),
            endpoint.method.as_str().to_ascii_lowercase()
        );
        let operation = doc.pointer(&pointer);
        let operation = operation
            .unwrap_or_else(|| panic!("{} {} is not documented", endpoint.method, endpoint.path));
        assert_eq!(operation["x-struct-status"], endpoint.status.as_str());
        assert_eq!(
            operation["x-struct-built"],
            Value::Bool(is_built(&endpoint.method, &endpoint.path))
        );
        let credential = endpoint
            .credential
            .expect("a served route has a credential")
            .as_string();
        assert_eq!(operation["x-struct-credential"], Value::String(credential));
    }
    let documented: usize = doc["paths"]
        .as_object()
        .unwrap()
        .values()
        .map(|p| p.as_object().unwrap().len())
        .sum();
    assert_eq!(documented, contract.served().count());
    assert_eq!(doc["servers"][0]["url"], "/api");
}

/// Every served route states its own security, so none that the shapes give the whole document
/// applies to it: an empty list for a route that takes no key, the key scheme for any other.
#[test]
fn every_served_route_states_the_security_of_its_key() {
    let contract = Contract::get();
    let doc = document();
    let mut open = 0;
    for endpoint in contract.served() {
        let pointer = format!(
            "/paths/{}/{}",
            endpoint.path.replace('~', "~0").replace('/', "~1"),
            endpoint.method.as_str().to_ascii_lowercase()
        );
        let expected = if endpoint.credential == Some(Credential::None) {
            open += 1;
            json!([])
        } else {
            json!([{ "StructKey": [] }])
        };
        assert_eq!(
            doc.pointer(&format!("{pointer}/security")),
            Some(&expected),
            "{} {}",
            endpoint.method,
            endpoint.path
        );
    }
    assert!(open > 0, "the contract has routes that take no key");
}

#[test]
fn every_built_route_declares_what_the_contract_says() {
    let contract = Contract::get();
    for route in built() {
        let endpoint = contract
            .endpoints
            .iter()
            .find(|e| e.method == route.method && e.path == route.path)
            .unwrap_or_else(|| {
                panic!(
                    "{} {} is built but not in the contract",
                    route.method, route.path
                )
            });
        let name = format!("{} {}", route.method, route.path);
        assert_eq!(endpoint.status, Status::FirstRelease, "{name}");
        assert_eq!(
            Some(route.declares.credential),
            endpoint.credential,
            "{name}: credential"
        );
        let operation = contract
            .operation(&route.method, route.path)
            .expect("a served route has an operation");
        let body = shape_ref(operation.pointer("/requestBody/content/application~1json"));
        assert_eq!(
            route.declares.body.map(str::to_owned),
            body,
            "{name}: request body"
        );
        for (status, shape) in route.declares.responses {
            let documented = shape_ref(
                operation.pointer(&format!("/responses/{status}/content/application~1json")),
            );
            assert_eq!(
                Some(shape.to_string()),
                documented,
                "{name}: answer {status}"
            );
        }
    }
}

#[test]
fn the_errors_the_contract_documents_are_the_errors_the_server_gives() {
    let documented = |code: &str| {
        Contract::get()
            .errors
            .iter()
            .find(|e| e.body.pointer("/detail/code").and_then(Value::as_str) == Some(code))
            .unwrap_or_else(|| panic!("the contract documents no {code}"))
            .clone()
    };
    for (code, error) in [
        ("api_key_scope_required", ApiError::api_key_scope_required()),
        (
            "observation_configuration_not_permitted",
            ApiError::observation_configuration_not_permitted(),
        ),
        ("request_too_large", ApiError::request_too_large()),
        (
            "not_built_yet",
            ApiError::not_built_yet("GET", "/api/monitors/"),
        ),
        (
            "credential_store_unavailable",
            ApiError::credential_store_unavailable(),
        ),
        ("server_busy", ApiError::server_busy()),
        ("not_available", ApiError::not_available()),
        ("admin_required", ApiError::admin_required()),
        ("csrf_token_invalid", ApiError::csrf_token_invalid()),
    ] {
        let entry = documented(code);
        assert_eq!(entry.status, error.status.as_u16(), "{code}");
        assert_eq!(entry.body, error.body(), "{code}");
    }
    let texts = [
        (401, ApiError::unauthorized()),
        (404, ApiError::not_found()),
        (405, ApiError::method_not_allowed("POST")),
        (500, ApiError::internal()),
        (503, ApiError::timed_out()),
    ];
    for (status, error) in texts {
        let found = Contract::get()
            .errors
            .iter()
            .any(|e| e.status == status && e.body == error.body());
        assert!(found, "the contract does not document {}", error.body());
    }
}
