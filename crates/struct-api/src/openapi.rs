//! The OpenAPI document this server writes about itself, served at `GET /api/openapi.json`.
//!
//! It lists every route of the contract this server serves, built or not (`x-struct-built`), with
//! its contract key (`x-struct-credential`, and `security`, an empty list for a route that takes no
//! key, so no security in the contract's shapes applies to it) and whether it is in the first
//! release (`x-struct-status`). A built route's request body and answers come from what its handler
//! declares; a route not built yet keeps the contract's. The shapes are the contract's: the tests
//! check every built route's declarations against the contract, and every recorded answer against
//! these shapes.

use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use crate::contract::{Contract, Credential};
use crate::server::contract_routes;

const SECURITY_SCHEME: &str = "StructKey";

fn content(shape: &str) -> Value {
    json!({ "application/json": { "schema": { "$ref": format!("#/components/schemas/{shape}") } } })
}

fn build() -> Value {
    let contract = Contract::get();
    let mut document = contract.shapes.clone();
    document["info"] = json!({
        "title": "Struct API",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "The observability API of one Struct installation. Send `Authorization: Bearer <key>`. \
            `STRUCT_API_KEY_ISSUANCE` controls new keys only: `legacy` (default) issues opaque `sk-` API \
            keys and signed `pk-v2.` ingest keys; `signed` issues scoped `sk-v1.` API keys on both routes; \
            `paused` stops creation without disabling existing keys. Only signed API keys with \
            `telemetry:write` and legacy signed ingest keys can send telemetry to `/v1/...`.",
    });
    document["servers"] = json!([{ "url": contract.base_path }]);
    for (endpoint, built) in contract_routes() {
        let pointer = format!(
            "/paths/{}/{}",
            endpoint.path.replace('~', "~0").replace('/', "~1"),
            endpoint.method.as_str().to_ascii_lowercase()
        );
        let Some(operation) = document
            .pointer_mut(&pointer)
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        let credential = endpoint
            .credential
            .or(built.map(|b| b.declares.credential))
            .unwrap_or(Credential::None);
        operation.insert("x-struct-built".into(), Value::Bool(built.is_some()));
        operation.insert(
            "x-struct-credential".into(),
            Value::String(credential.as_string()),
        );
        let description = match (endpoint.method.as_str(), endpoint.path.as_str()) {
            ("POST", "/api-keys/") => Some(
                "Create an API key. The secret is returned once. With `observations:read`, supply \
                 `observationGrants` for selected pairs or, in signed mode, set `observationReads` \
                 to `every_pair` without grants. Removing the last grant never enables all pairs. \
                 Runtime scopes cannot be combined with automation scopes.",
            ),
            ("GET", "/api-keys/") => Some(
                "List scoped keys without secrets. Set `include_ingest=true` to include keys issued \
                 through the ingest route with their effective scopes and Observation read mode. \
                 Use `tokenType` to choose the API or ingest management routes.",
            ),
            ("POST", "/ingest-keys/") => Some(
                "Create an SDK key for telemetry delivery and Observation configuration. Without \
                 grants it reads every pair. In signed mode this creates an API key with \
                 `telemetry:write` and `observations:read` while retaining the ingest response shape.",
            ),
            _ => None,
        };
        if let Some(description) = description {
            operation.insert("description".into(), Value::String(description.into()));
        }
        let security = if credential == Credential::None {
            json!([])
        } else {
            json!([{ SECURITY_SCHEME: [] }])
        };
        operation.insert("security".into(), security);
        if let Some(built) = built {
            match built.declares.body {
                Some(shape) => {
                    operation.insert(
                        "requestBody".into(),
                        json!({ "required": true, "content": content(shape) }),
                    );
                }
                // A form body (the device login's) is the contract's as written.
                None if operation
                    .get("requestBody")
                    .and_then(|body| body.pointer("/content/application~1json"))
                    .is_some() =>
                {
                    operation.remove("requestBody");
                }
                None => {}
            }
            let responses = operation
                .entry("responses")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(responses) = responses.as_object_mut() {
                for (status, shape) in built.declares.responses {
                    responses.insert(
                        status.to_string(),
                        json!({ "description": "Successful Response", "content": content(shape) }),
                    );
                }
            }
        }
    }
    document["components"]["securitySchemes"] = json!({
        SECURITY_SCHEME: {
            "type": "http",
            "scheme": "bearer",
            "description": "An administrator key (`ak-`) or a scoped API key (signed `sk-v1.` or \
                legacy opaque `sk-`). The SDK configuration routes also accept legacy signed ingest \
                keys (`pk-v2.`). See `x-struct-credential` on each operation.",
        }
    });
    document
}

/// The document, built once.
pub fn document() -> &'static Value {
    static DOCUMENT: OnceLock<Value> = OnceLock::new();
    DOCUMENT.get_or_init(build)
}
